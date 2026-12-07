// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Safe Rust wrapper over `src/zipa_shim.c` (`dlopen`-based ONNX Runtime loader for ZIPA CTC).

use std::ffi::{CStr, CString};
use std::path::Path;
use std::ptr::NonNull;

#[repr(C)]
struct ZipaSessionRaw {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn zipa_session_new(
        model_path: *const std::ffi::c_char,
        ort_lib_path: *const std::ffi::c_char,
        intra_threads: i32,
    ) -> *mut ZipaSessionRaw;
    fn zipa_session_run(
        sess: *mut ZipaSessionRaw,
        feats: *const f32,
        num_frames: i64,
        out_log_probs: *mut f32,
        out_capacity: usize,
        out_frames: *mut usize,
        out_vocab: *mut usize,
    ) -> i32;
    fn whisper_enc_session_run(
        sess: *mut ZipaSessionRaw,
        mel: *const f32,
        num_frames: i64,
        out_hidden: *mut f32,
        out_capacity: usize,
        out_frames: *mut usize,
        out_dims: *mut usize,
    ) -> i32;
    fn zipa_last_error() -> *const std::ffi::c_char;
    fn zipa_session_free(sess: *mut ZipaSessionRaw);
}

fn last_error() -> String {
    // SAFETY: NUL-terminated thread-local buffer owned by `zipa_shim.c`.
    unsafe { CStr::from_ptr(zipa_last_error()) }
        .to_string_lossy()
        .trim()
        .to_string()
}

/// Owned ONNX Runtime session executing `zipa-small-crctc-multi-lang` INT8 CTC inference.
pub struct ZipaSession {
    raw: NonNull<ZipaSessionRaw>,
}

// SAFETY: `OrtSession` is owned exclusively by one `ZipaSession` (or moved to a dedicated worker thread).
unsafe impl Send for ZipaSession {}

impl ZipaSession {
    /// Opens a ZIPA ONNX model using dynamically loaded `libonnxruntime`.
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
        let p = unsafe { zipa_session_new(model_c.as_ptr(), ort_ptr, threads) };
        NonNull::new(p)
            .map(|raw| Self { raw })
            .ok_or_else(|| {
                let err = last_error();
                if err.is_empty() {
                    "failed to initialize ZIPA ONNX session".to_string()
                } else {
                    err
                }
            })
    }

    /// Runs one `[num_frames, 80]` Kaldi fbank window and returns `(out_frames, vocab_size)`
    /// writing row-major log-probabilities into `out_buf`.
    pub fn run(
        &mut self,
        feats: &[f32],
        num_frames: usize,
        out_buf: &mut Vec<f32>,
    ) -> Result<(usize, usize), String> {
        if num_frames == 0 || feats.len() < num_frames * 80 {
            return Err("invalid fbank feature slice".to_string());
        }
        // ZIPA subsampling_factor=2, vocab=127; reserve generously for any CTC checkpoint up to 256 tokens.
        let needed = (num_frames + 8) * 256;
        if out_buf.len() < needed {
            out_buf.resize(needed, 0.0);
        }
        let mut out_frames = 0usize;
        let mut out_vocab = 0usize;
        // SAFETY: valid handle, live feature slice and output buffer.
        let rc = unsafe {
            zipa_session_run(
                self.raw.as_ptr(),
                feats.as_ptr(),
                num_frames as i64,
                out_buf.as_mut_ptr(),
                out_buf.len(),
                &mut out_frames,
                &mut out_vocab,
            )
        };
        if rc != 0 {
            return Err(last_error());
        }
        Ok((out_frames, out_vocab))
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
        if num_frames < 2 || (num_frames % 2) != 0 || num_frames > 3000 || mel.len() < 80 * num_frames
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

impl Drop for ZipaSession {
    fn drop(&mut self) {
        // SAFETY: handle allocated by `zipa_session_new` and freed once.
        unsafe { zipa_session_free(self.raw.as_ptr()) }
    }
}
