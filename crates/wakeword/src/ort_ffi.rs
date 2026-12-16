// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Safe Rust wrapper over the dynamically loaded ONNX Runtime sessions.

use std::ffi::{CStr, CString};
use std::path::Path;
use std::ptr::NonNull;

#[repr(C)]
struct QuackOrtSessionRaw {
    _private: [u8; 0],
}

#[repr(C)]
struct SpeechModelRaw {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn speech_model_new(
        bytes: *const u8,
        len: usize,
        ort_lib_path: *const std::ffi::c_char,
    ) -> *mut SpeechModelRaw;
    fn speech_model_predict(
        session: *mut SpeechModelRaw,
        frame: *const i16,
        probability: *mut f32,
    ) -> i32;
    fn speech_model_reset(session: *mut SpeechModelRaw);
    fn speech_model_free(session: *mut SpeechModelRaw);
    fn ort_session_new(
        model_path: *const std::ffi::c_char,
        ort_lib_path: *const std::ffi::c_char,
        intra_threads: i32,
    ) -> *mut QuackOrtSessionRaw;
    fn whisper_enc_session_run(
        sess: *mut QuackOrtSessionRaw,
        mel: *const f32,
        num_frames: i64,
        out_hidden: *mut f32,
        out_capacity: usize,
        out_frames: *mut usize,
        out_dims: *mut usize,
    ) -> i32;
    fn ort_last_error() -> *const std::ffi::c_char;
    fn ort_session_free(sess: *mut QuackOrtSessionRaw);
}

/// Owns one recurrent Silero VAD v6.3 stream. Sharing recurrent state across
/// independent streams could join speech on opposite sides of a turn boundary.
pub struct SileroVad(NonNull<SpeechModelRaw>);

// SAFETY: a move transfers sole ownership of a stream. All state access needs &mut self.
unsafe impl Send for SileroVad {}

impl SileroVad {
    pub fn open(ort_lib_path: Option<&Path>) -> Result<Self, String> {
        // SHA-256 f6f4407b41e05e277e7f5cfd9b9ae957b1dfe763c6076a934734c0b448e09b31
        const MODEL: &[u8] = include_bytes!("../../../third_party/silero-vad/silero-vad-6.3.onnx");
        let library = ort_lib_path
            .map(|p| CString::new(p.to_string_lossy().as_bytes()))
            .transpose()
            .map_err(|_| "invalid runtime path")?;
        let path = library.as_ref().map_or(std::ptr::null(), |p| p.as_ptr());
        // SAFETY: the graph is immutable static storage. The optional library
        // name is NUL-terminated and the shim does not keep a pointer to it.
        NonNull::new(unsafe { speech_model_new(MODEL.as_ptr(), MODEL.len(), path) })
            .map(Self)
            .ok_or_else(last_error)
    }

    pub fn predict(&mut self, frame: &[i16; 512]) -> Option<f32> {
        let mut posterior = 0.0;
        // SAFETY: the fixed-size input and one output scalar live through this
        // call. The shim copies the input into its private pre-bound tensors.
        let status =
            unsafe { speech_model_predict(self.0.as_ptr(), frame.as_ptr(), &mut posterior) };
        (status == 0).then_some(posterior)
    }

    pub fn reset(&mut self) {
        // SAFETY: self owns a live stream and no other reference is using it.
        unsafe { speech_model_reset(self.0.as_ptr()) }
    }
}

impl Drop for SileroVad {
    fn drop(&mut self) {
        // SAFETY: the stream is created once in open() and has a single owner.
        unsafe { speech_model_free(self.0.as_ptr()) }
    }
}

fn last_error() -> String {
    // SAFETY: NUL-terminated thread-local buffer owned by `ort_shim.c`.
    unsafe { CStr::from_ptr(ort_last_error()) }
        .to_string_lossy()
        .trim()
        .to_string()
}

/// Owned ONNX Runtime session executing WhisperWake (`tiny-encoder.int8.onnx`) inference.
pub struct OrtSession {
    raw: NonNull<QuackOrtSessionRaw>,
}

// SAFETY: the underlying ORT session handle is owned exclusively by one `OrtSession`
// (or moved to a dedicated worker thread).
unsafe impl Send for OrtSession {}

impl OrtSession {
    /// Opens an ONNX model using dynamically loaded `libonnxruntime`.
    pub fn open(
        model_path: &Path,
        ort_lib_path: Option<&Path>,
        intra_threads: usize,
    ) -> Result<Self, String> {
        let model_c = CString::new(model_path.to_string_lossy().as_bytes())
            .map_err(|_| "model path contains NUL byte".to_string())?;
        let ort_c = match ort_lib_path {
            Some(p) => Some(
                CString::new(p.to_string_lossy().as_bytes())
                    .map_err(|_| "ORT library path contains NUL byte".to_string())?,
            ),
            None => None,
        };
        let ort_ptr = ort_c.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
        let threads = i32::try_from(intra_threads.clamp(1, 8)).unwrap_or(4);
        // SAFETY: valid NUL-terminated C strings.
        let p = unsafe { ort_session_new(model_c.as_ptr(), ort_ptr, threads) };
        NonNull::new(p).map(|raw| Self { raw }).ok_or_else(|| {
            let err = last_error();
            if err.is_empty() {
                "failed to initialize ONNX Runtime session".to_string()
            } else {
                err
            }
        })
    }

    /// Runs one `[1, 80, num_frames]` Whisper Slaney log-mel window (`num_frames` even, `2..=3000`)
    /// through `tiny-encoder.int8.onnx` and writes row-major `[out_frames, out_dims]` concatenated
    /// top-2 layer cross-V representations (`[cv[3], cv[2]]`, `768` dims for Whisper-tiny) into
    /// `out_buf`.
    pub fn run_whisper_enc(
        &mut self,
        mel: &[f32],
        num_frames: usize,
        out_buf: &mut Vec<f32>,
    ) -> Result<(usize, usize), String> {
        if num_frames < 2
            || (num_frames % 2) != 0
            || num_frames > 3000
            || mel.len() < 80 * num_frames
        {
            return Err(format!("invalid Whisper mel shape [80, {num_frames}]"));
        }
        // Whisper-tiny encoder halves time (`Te = num_frames / 2`) with `2 * 384 = 768` dims;
        // reserve up to `1024` dims per frame for generous headroom.
        let needed = (num_frames / 2 + 4) * 1024;
        if out_buf.len() < needed {
            out_buf.resize(needed, 0.0);
        }
        let mut out_frames = 0usize;
        let mut out_dims = 0usize;
        // SAFETY: valid handle, live mel buffer of length >= 80 * num_frames, live output buffer.
        let rc = unsafe {
            whisper_enc_session_run(
                self.raw.as_ptr(),
                mel.as_ptr(),
                num_frames as i64,
                out_buf.as_mut_ptr(),
                out_buf.len(),
                &mut out_frames,
                &mut out_dims,
            )
        };
        if rc != 0 {
            return Err(last_error());
        }
        Ok((out_frames, out_dims))
    }
}

impl Drop for OrtSession {
    fn drop(&mut self) {
        // SAFETY: handle allocated by `ort_session_new` and freed once.
        unsafe { ort_session_free(self.raw.as_ptr()) }
    }
}
