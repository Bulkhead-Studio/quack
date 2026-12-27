// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Bit-accurate Whisper 80-bin Slaney log-mel extractor, 5-bin temporal-pyramid window pooling,
//! and FNV-1a binary integrity checksum shared by `.qwake`, `.qnb1`, `.qturn`, and `.qcmd`.

use std::f32::consts::PI;
use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

use crate::fbank::{WINDOW_RMS_DEFAULT_MAX_GAIN, window_rms_normalize};
use crate::SAMPLE_RATE;

/// Whisper log-mel spectrogram constants (`16 kHz`, 25 ms FFT, 10 ms hop, 80 Slaney mel bins).
pub const WHISPER_N_FFT: usize = 400;
pub const WHISPER_HOP_LENGTH: usize = 160;
pub const WHISPER_N_MELS: usize = 80;
pub const WHISPER_PAD: usize = WHISPER_N_FFT / 2;

/// Temporal-pyramid embedding geometry matching offline compiler (`5 bins x 768 dims = 3840`).
pub const WHISPER_PYRAMID_BINS: usize = 5;
pub const WHISPER_HIDDEN_DIMS: usize = 768;
pub const WHISPER_EMBED_DIMS: usize = WHISPER_PYRAMID_BINS * WHISPER_HIDDEN_DIMS;

/// Sliding window geometry (`1.00 s` = 100 mel frames = 50 encoder frames; `200 ms` hop = 10 enc).
pub const WHISPER_WIN_MEL_FRAMES: usize = 100;
pub const WHISPER_WIN_ENC_FRAMES: usize = WHISPER_WIN_MEL_FRAMES / 2;
pub const WHISPER_HOP_ENC_FRAMES: usize = 10;

/// Deterministic 64-bit FNV-1a checksum guarding binary `.qwake`, `.qnb1`, `.qturn`, and `.qcmd` files.
pub(crate) fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Exact Whisper 80-bin Slaney log-mel spectrogram extractor (`16 kHz`, `n_fft=400`, `hop=160`).
pub struct WhisperMelExtractor {
    hann: [f32; WHISPER_N_FFT],
    /// Sparse triangular Slaney mel filterbank weights: `(first_fft_bin, weights)` per mel bin.
    mel_bins: Vec<(usize, Vec<f32>)>,
    fft: Arc<dyn Fft<f32>>,
}

impl Default for WhisperMelExtractor {
    fn default() -> Self {
        Self::new()
    }
}

#[inline]
fn slaney_hz_to_mel(f: f32) -> f32 {
    const F_SP: f32 = 200.0 / 3.0;
    const MIN_LOG_HZ: f32 = 1000.0;
    const MIN_LOG_MEL: f32 = MIN_LOG_HZ / F_SP;
    let logstep = 6.4f32.ln() / 27.0;
    if f >= MIN_LOG_HZ {
        MIN_LOG_MEL + (f.max(1e-10) / MIN_LOG_HZ).ln() / logstep
    } else {
        f / F_SP
    }
}

#[inline]
fn slaney_mel_to_hz(m: f32) -> f32 {
    const F_SP: f32 = 200.0 / 3.0;
    const MIN_LOG_HZ: f32 = 1000.0;
    const MIN_LOG_MEL: f32 = MIN_LOG_HZ / F_SP;
    let logstep = 6.4f32.ln() / 27.0;
    if m >= MIN_LOG_MEL {
        MIN_LOG_HZ * (logstep * (m - MIN_LOG_MEL)).exp()
    } else {
        m * F_SP
    }
}

/// Exact `numpy.pad(..., mode="reflect")` index mapping around array endpoints `0` and `n - 1`.
#[inline]
pub(crate) fn reflect_index(mut pos: i64, n: usize) -> usize {
    if n <= 1 {
        return 0;
    }
    let last = (n - 1) as i64;
    while pos < 0 || pos > last {
        if pos < 0 {
            pos = -pos;
        }
        if pos > last {
            pos = 2 * last - pos;
        }
    }
    pos as usize
}

impl WhisperMelExtractor {
    pub fn new() -> Self {
        let mut hann = [0.0f32; WHISPER_N_FFT];
        for (i, slot) in hann.iter_mut().enumerate() {
            *slot = 0.5 - 0.5 * (2.0 * PI * (i as f32) / (WHISPER_N_FFT as f32)).cos();
        }

        let n_fft_bins = WHISPER_N_FFT / 2 + 1; // 201
        let nyquist = (SAMPLE_RATE as f32) * 0.5;
        let m_lo = slaney_hz_to_mel(0.0);
        let m_hi = slaney_hz_to_mel(nyquist);
        let mut f_pts = [0.0f32; WHISPER_N_MELS + 2];
        for (i, slot) in f_pts.iter_mut().enumerate() {
            let m = m_lo + (m_hi - m_lo) * (i as f32) / ((WHISPER_N_MELS + 1) as f32);
            *slot = slaney_mel_to_hz(m);
        }

        let mut mel_bins = Vec::with_capacity(WHISPER_N_MELS);
        for m in 0..WHISPER_N_MELS {
            let f_l = f_pts[m];
            let f_c = f_pts[m + 1];
            let f_r = f_pts[m + 2];
            let enorm = 2.0 / (f_r - f_l);
            let mut first = None;
            let mut weights = Vec::new();
            for k in 0..n_fft_bins {
                let fk = nyquist * (k as f32) / ((n_fft_bins - 1) as f32);
                let lower = (fk - f_l) / (f_c - f_l);
                let upper = (f_r - fk) / (f_r - f_c);
                let w = lower.min(upper).max(0.0) * enorm;
                if w > 0.0 {
                    if first.is_none() {
                        first = Some(k);
                    }
                    weights.push(w);
                }
            }
            mel_bins.push((first.unwrap_or(0), weights));
        }

        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(WHISPER_N_FFT);
        Self { hann, mel_bins, fft }
    }

    /// Runs window RMS normalization (`target_rms=0.10`, `max_gain=6.0`, `-44 dBFS` speech floor)
    /// and computes exact Whisper `[80, T_even]` row-major Slaney log-mel features.
    /// Returns `(T_even, flat_mel)`.
    pub fn extract_pcm(&self, pcm: &[i16]) -> (usize, Vec<f32>) {
        let norm = window_rms_normalize(pcm, 0.10, WINDOW_RMS_DEFAULT_MAX_GAIN);
        self.extract_f32(&norm)
    }

    /// Computes exact Whisper `[80, T_even]` row-major Slaney log-mel features on float32 audio.
    pub fn extract_f32(&self, samples: &[f32]) -> (usize, Vec<f32>) {
        let n = samples.len();
        if n < 2 {
            return (0, Vec::new());
        }
        let padded_len = n + 2 * WHISPER_PAD;
        if padded_len < WHISPER_N_FFT {
            return (0, Vec::new());
        }
        let raw_frames = (padded_len - WHISPER_N_FFT) / WHISPER_HOP_LENGTH + 1;
        let t_even = (raw_frames & !1).min(600);
        if t_even < 2 {
            return (0, Vec::new());
        }

        let n_bins = WHISPER_N_FFT / 2 + 1;
        let mut fft_buf = [Complex::new(0.0f32, 0.0f32); WHISPER_N_FFT];
        let mut power = [0.0f32; WHISPER_N_FFT / 2 + 1];
        let mut mel = vec![0.0f32; WHISPER_N_MELS * t_even];
        let mut max_log = f32::NEG_INFINITY;

        for t in 0..t_even {
            let start = (t * WHISPER_HOP_LENGTH) as i64 - (WHISPER_PAD as i64);
            for i in 0..WHISPER_N_FFT {
                let s = samples[reflect_index(start + i as i64, n)];
                fft_buf[i] = Complex::new(s * self.hann[i], 0.0);
            }
            self.fft.process(&mut fft_buf);
            for k in 0..n_bins {
                let c = fft_buf[k];
                power[k] = c.re * c.re + c.im * c.im;
            }
            for (m, (first, weights)) in self.mel_bins.iter().enumerate() {
                let mut e = 0.0f32;
                for (j, &w) in weights.iter().enumerate() {
                    e += power[*first + j] * w;
                }
                let ls = e.max(1e-10).log10();
                if ls > max_log {
                    max_log = ls;
                }
                mel[m * t_even + t] = ls;
            }
        }

        let floor = max_log - 8.0;
        for v in &mut mel {
            *v = (v.max(floor) + 4.0) * 0.25;
        }
        (t_even, mel)
    }
}

/// Extracts L2-normalized `n_bins`-bin temporal-pyramid embeddings from row-major encoder hidden
/// frames `[te, hidden_dims]`, sliding `win_enc` windows by `hop_enc` frames.
pub fn extract_pyramid_windows(
    hidden: &[f32],
    te: usize,
    hidden_dims: usize,
    win_enc: usize,
    hop_enc: usize,
    n_bins: usize,
) -> Vec<(usize, usize, Vec<f32>)> {
    if te == 0 || hidden_dims == 0 || n_bins == 0 || hidden.len() < te * hidden_dims {
        return Vec::new();
    }
    let mut bounds: Vec<(usize, usize)> = Vec::new();
    if te <= win_enc {
        bounds.push((0, te));
    } else {
        let mut s = 0;
        while s + win_enc <= te {
            bounds.push((s, s + win_enc));
            s += hop_enc.max(1);
        }
        if bounds.last().is_some_and(|&(_, end)| end < te) {
            bounds.push((te - win_enc, te));
        }
    }

    let embed_dims = n_bins * hidden_dims;
    let mut out = Vec::with_capacity(bounds.len());
    for (s, e) in bounds {
        let n = e - s;
        let mut v = vec![0.0f32; embed_dims];
        for b in 0..n_bins {
            let i0 = (b * n) / n_bins;
            let i1 = (((b + 1) * n) / n_bins).max(i0 + 1).min(n);
            let inv = 1.0 / ((i1 - i0) as f32);
            let dst = &mut v[b * hidden_dims..(b + 1) * hidden_dims];
            for t in i0..i1 {
                let src = &hidden[(s + t) * hidden_dims..(s + t + 1) * hidden_dims];
                for (d_slot, &sv) in dst.iter_mut().zip(src.iter()) {
                    *d_slot += sv;
                }
            }
            for d_slot in dst.iter_mut() {
                *d_slot *= inv;
            }
        }
        let norm = (v.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>()).sqrt() as f32;
        let inv_norm = 1.0 / (norm + 1e-8);
        for x in &mut v {
            *x *= inv_norm;
        }
        out.push((s, e, v));
    }
    out
}
