// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan
//
// Lean, zero-allocation MFCC + Sakoe-Chiba banded cosine DTW wakeword engine, wire-compatible
// with Rustpotter v3/v2 `.rpw` CBOR `WakewordRef` files (algorithm based on GiviMAD/rustpotter,
// Apache-2.0) without `candle-core` / `candle-nn` dependencies or per-frame heap churn.

use std::collections::{HashMap, VecDeque};
use std::f32::consts::PI;
use std::io::BufReader;
use std::path::Path;
use std::sync::Arc;

use rustfft::{Fft, FftPlanner, num_complex::Complex32};
use serde::{Deserialize, Serialize};

use crate::SAMPLE_RATE;

/// Rustpotter internal audio window length: 30 ms at 16 kHz = 480 samples.
pub const RPW_FRAME_SAMPLES: usize = (SAMPLE_RATE as usize * 30) / 1000;
/// Rustpotter internal MFCC frame shift: 10 ms at 16 kHz = 160 samples.
pub const RPW_SHIFT_SAMPLES: usize = (SAMPLE_RATE as usize * 10) / 1000;
/// Standard v3 MFCC vector width (`rustpotter-cli build --mfcc-size 16`).
pub const RPW_DEFAULT_MFCC_SIZE: u16 = 16;
/// Pre-emphasis filter coefficient matching Rustpotter v3.
const PRE_EMPHASIS: f32 = 0.97;
/// Default Sakoe-Chiba warping band width (frames).
pub const RPW_DEFAULT_BAND_SIZE: u16 = 5;
/// Default cosine-DTW sigmoid midpoint matching Rustpotter v3.
pub const RPW_DEFAULT_SCORE_REF: f32 = 0.22;
/// Minimum speech-safe DTW similarity threshold floor: live kitchen chatter scores up to
/// `0.464..0.515`, whereas real household wakes score `>= 0.532`.
pub const RPW_SPEECH_SAFE_THRESHOLD_FLOOR: f32 = 0.52;
/// Minimum speech-safe centroid average-template threshold floor.
pub const RPW_SPEECH_SAFE_AVG_THRESHOLD_FLOOR: f32 = 0.38;
/// Noise floor below which gain normalizer will not boost (-50 dBFS ≈ 0.00316).
const GAIN_SILENCE_FLOOR_RMS: f32 = 0.00316;

/// How individual template DTW scores within one speaker cluster are aggregated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScoreMode {
    Average,
    Max,
    Median,
    P75,
}

/// Built-in MFCC-energy voice activity detector aggressiveness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VadMode {
    Easy,
    Medium,
    Hard,
}

impl VadMode {
    fn multiplier(self) -> f32 {
        match self {
            Self::Easy => 2.0,
            Self::Medium => 2.5,
            Self::Hard => 3.0,
        }
    }
}

/// Rustpotter v3 CBOR `WakewordRef` file format (100% wire-compatible with `rustpotter` 3.0.x).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WakewordRef {
    pub name: String,
    pub avg_features: Option<Vec<Vec<f32>>>,
    pub samples_features: HashMap<String, Vec<Vec<f32>>>,
    pub threshold: Option<f32>,
    pub avg_threshold: Option<f32>,
    pub rms_level: f32,
    pub mfcc_size: u16,
}

/// Legacy Rustpotter v2 `.rpw` CBOR schema for drop-in backward compatibility.
#[derive(Debug, Clone, Deserialize)]
struct WakewordV2 {
    name: String,
    avg_features: Option<Vec<Vec<f32>>>,
    samples_features: HashMap<String, Vec<Vec<f32>>>,
    threshold: Option<f32>,
    avg_threshold: Option<f32>,
    rms_level: f32,
    #[allow(dead_code)]
    enabled: bool,
}

impl TryFrom<WakewordV2> for WakewordRef {
    type Error = String;

    fn try_from(v2: WakewordV2) -> Result<Self, Self::Error> {
        let mfcc_size = v2
            .samples_features
            .values()
            .find_map(|m| m.first().map(|v| v.len() as u16))
            .filter(|&n| n > 0)
            .ok_or_else(|| "v2 wakeword has no MFCC frames".to_string())?;
        Ok(Self {
            name: v2.name,
            avg_features: v2.avg_features,
            samples_features: v2.samples_features,
            threshold: v2.threshold,
            avg_threshold: v2.avg_threshold,
            rms_level: v2.rms_level,
            mfcc_size,
        })
    }
}

impl WakewordRef {
    /// Load a `.rpw` v3 or legacy v2 file from disk.
    pub fn load_from_file(path: &Path) -> Result<Self, String> {
        let bytes =
            std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        Self::load_from_bytes(&bytes)
            .map_err(|e| format!("parse {}: {e}", path.display()))
    }

    /// Load a `.rpw` v3 or legacy v2 CBOR payload from memory.
    pub fn load_from_bytes(bytes: &[u8]) -> Result<Self, String> {
        let rpw = ciborium::de::from_reader::<WakewordRef, _>(BufReader::new(bytes))
            .or_else(|_| {
                ciborium::de::from_reader::<WakewordV2, _>(BufReader::new(bytes))
                    .map_err(|e| e.to_string())
                    .and_then(WakewordRef::try_from)
            })
            .map_err(|e| format!("invalid .rpw CBOR: {e}"))?;
        rpw.validate()?;
        Ok(rpw)
    }

    /// Atomically save as a Rustpotter v3 `.rpw` CBOR file.
    pub fn save_to_file(&self, path: &Path) -> Result<(), String> {
        self.validate()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
        let mut bytes = Vec::with_capacity(24 * 1024);
        ciborium::ser::into_writer(self, &mut bytes).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("rpw.tmp");
        std::fs::write(&tmp, &bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, path)
            .map_err(|e| format!("rename {} -> {}: {e}", tmp.display(), path.display()))
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.samples_features.is_empty() {
            return Err("empty wakeword reference".into());
        }
        if self.mfcc_size == 0 || self.mfcc_size > 64 {
            return Err(format!("invalid mfcc_size {}", self.mfcc_size));
        }
        let dim = self.mfcc_size as usize;
        for (k, frames) in &self.samples_features {
            if frames.len() < 8 {
                return Err(format!("sample '{k}' too short ({} frames)", frames.len()));
            }
            if frames.iter().any(|v| v.len() != dim) {
                return Err(format!("sample '{k}' MFCC dimension mismatch"));
            }
        }
        if let Some(avg) = &self.avg_features
            && (avg.len() < 8 || avg.iter().any(|v| v.len() != dim))
        {
            return Err("avg_features dimension mismatch".into());
        }
        Ok(())
    }

    pub fn max_frames(&self) -> usize {
        self.samples_features
            .values()
            .map(Vec::len)
            .chain(self.avg_features.iter().map(Vec::len))
            .max()
            .unwrap_or(0)
    }

    /// Build a `.rpw` `WakewordRef` directly on-device from trimmed 16 kHz mono PCM16 takes.
    pub fn build_from_pcm_takes(
        name: String,
        takes: &[&[i16]],
        threshold: Option<f32>,
        avg_threshold: Option<f32>,
        mfcc_size: u16,
    ) -> Result<Self, String> {
        if takes.is_empty() {
            return Err("at least one recording take is required".into());
        }
        let mut samples_features = HashMap::with_capacity(takes.len());
        let mut rms_levels = Vec::with_capacity(takes.len());
        for (idx, pcm) in takes.iter().enumerate() {
            let (frames, rms) = extract_normalized_take_mfccs(pcm, mfcc_size)?;
            if frames.len() < 12 {
                return Err(format!("take {} is too short ({} frames)", idx + 1, frames.len()));
            }
            samples_features.insert(format!("take_{}.wav", idx + 1), frames);
            rms_levels.push(rms);
        }
        rms_levels.sort_by(|a, b| a.total_cmp(b));
        let rms_level = rms_levels[rms_levels.len() / 2];
        let avg_features = compute_avg_features(&samples_features);
        let rpw = Self {
            name,
            avg_features,
            samples_features,
            threshold,
            avg_threshold,
            rms_level,
            mfcc_size,
        };
        rpw.validate()?;
        Ok(rpw)
    }
}

/// Cached-FFT, precomputed-DCT, zero-per-frame-allocation MFCC extractor (16 kHz, 30 ms / 10 ms).
pub(crate) struct FastMfccExtractor {
    out_dim: usize,
    fft: Arc<dyn Fft<f32>>,
    hamming: [f32; RPW_FRAME_SAMPLES],
    filter_bank: Vec<Vec<(usize, f32)>>, // sparse non-zero mel weights per bin
    dct_cos: Vec<Vec<f32>>,              // precomputed 2 * cos(pi/N * (n + 0.5) * k)
    // Reusable state & scratch buffers (zero heap alloc during steady-state streaming):
    ring: [f32; RPW_FRAME_SAMPLES],
    ring_filled: usize,
    fft_buf: [Complex32; RPW_FRAME_SAMPLES],
    mag_buf: [f32; RPW_FRAME_SAMPLES / 2],
    log_mel: Vec<f32>,
}

impl FastMfccExtractor {
    pub fn new(mfcc_size: u16) -> Self {
        let out_dim = mfcc_size.max(1) as usize;
        let num_coeffs = out_dim + 1; // c0 is dropped, matching Rustpotter
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(RPW_FRAME_SAMPLES);
        let mut hamming = [0.0f32; RPW_FRAME_SAMPLES];
        let denom = (RPW_FRAME_SAMPLES - 1) as f32;
        for (i, slot) in hamming.iter_mut().enumerate() {
            *slot = 0.54 - 0.46 * (2.0 * PI * (i as f32 / denom)).cos();
        }
        let mag_size = RPW_FRAME_SAMPLES / 2;
        let filter_bank = build_sparse_mel_filterbank(SAMPLE_RATE as usize, mag_size, num_coeffs);
        let pi_over_n = PI / num_coeffs as f32;
        let dct_cos = (1..num_coeffs)
            .map(|k| {
                (0..num_coeffs)
                    .map(|n| 2.0 * (pi_over_n * (n as f32 + 0.5) * k as f32).cos())
                    .collect()
            })
            .collect();
        Self {
            out_dim,
            fft,
            hamming,
            filter_bank,
            dct_cos,
            ring: [0.0; RPW_FRAME_SAMPLES],
            ring_filled: 0,
            fft_buf: [Complex32::new(0.0, 0.0); RPW_FRAME_SAMPLES],
            mag_buf: [0.0; RPW_FRAME_SAMPLES / 2],
            log_mel: vec![0.0; num_coeffs],
        }
    }

    pub fn out_dim(&self) -> usize {
        self.out_dim
    }

    pub fn reset(&mut self) {
        self.ring.fill(0.0);
        self.ring_filled = 0;
    }

    /// Consumes a 30 ms (`480` samples) float frame in three 10 ms shifts, invoking `on_frame`
    /// with each newly extracted `out_dim`-element MFCC slice (zero heap allocations).
    pub fn process_frame_30ms(&mut self, frame: &[f32], mut on_frame: impl FnMut(&[f32])) {
        let mut out = [0.0f32; 64];
        let out_slice = &mut out[..self.out_dim];
        for shift in frame.chunks_exact(RPW_SHIFT_SAMPLES) {
            if self.ring_filled >= RPW_FRAME_SAMPLES {
                self.ring.copy_within(RPW_SHIFT_SAMPLES.., 0);
                let dst = &mut self.ring[RPW_FRAME_SAMPLES - RPW_SHIFT_SAMPLES..];
                pre_emphasis_into(shift, dst);
                self.extract_current_into(out_slice);
                on_frame(out_slice);
            } else {
                let end = (self.ring_filled + RPW_SHIFT_SAMPLES).min(RPW_FRAME_SAMPLES);
                let dst = &mut self.ring[self.ring_filled..end];
                pre_emphasis_into(&shift[..dst.len()], dst);
                self.ring_filled = end;
            }
        }
    }

    fn extract_current_into(&mut self, out: &mut [f32]) {
        for i in 0..RPW_FRAME_SAMPLES {
            self.fft_buf[i] = Complex32::new(self.ring[i] * self.hamming[i], 0.0);
        }
        self.fft.process(&mut self.fft_buf);
        for (i, c) in self.fft_buf.iter().take(RPW_FRAME_SAMPLES / 2).enumerate() {
            // Note: Rustpotter computes mag = sqrt(re^2 + im^2), then mag*mag = re^2 + im^2.
            self.mag_buf[i] = c.re * c.re + c.im * c.im;
        }
        for (i, weights) in self.filter_bank.iter().enumerate() {
            let mut sum = 0.0f32;
            for &(bin, w) in weights {
                sum += self.mag_buf[bin] * w;
            }
            self.log_mel[i] = (sum + f32::MIN_POSITIVE).ln();
        }
        for (k_idx, cos_row) in self.dct_cos.iter().enumerate() {
            let mut acc = 0.0f32;
            for (n, &c) in cos_row.iter().enumerate() {
                acc += self.log_mel[n] * c;
            }
            out[k_idx] = acc;
        }
    }
}

fn pre_emphasis_into(src: &[f32], dst: &mut [f32]) {
    let mut prev = 0.0f32;
    for (d, &cur) in dst.iter_mut().zip(src.iter()) {
        *d = cur - PRE_EMPHASIS * prev;
        prev = cur;
    }
}

fn build_sparse_mel_filterbank(
    sample_rate: usize,
    mag_size: usize,
    num_coeffs: usize,
) -> Vec<Vec<(usize, f32)>> {
    let hz_to_mel = |f: usize| 1127.0 * (1.0 + f as f32 / 700.0).ln();
    let max_mel = hz_to_mel(sample_rate / 2).floor();
    let min_mel = hz_to_mel(0).floor();
    let scale = (1.0f32 + 1000.0 / 700.0).ln() / 1000.0;
    let centres: Vec<usize> = (0..num_coeffs + 2)
        .map(|i| {
            let f = i as f32 * (max_mel - min_mel) / (num_coeffs + 1) as f32 + min_mel;
            let tmp = ((f * scale).exp() - 1.0) / (sample_rate as f32 / 2.0);
            ((0.5 + 700.0 * mag_size as f32 * tmp).floor() as usize).min(mag_size)
        })
        .collect();
    let mut bank = Vec::with_capacity(num_coeffs);
    for i in 0..num_coeffs {
        let begin = centres[i];
        let mid = centres[i + 1];
        let end = centres[i + 2];
        let up = mid.saturating_sub(begin);
        let down = end.saturating_sub(mid);
        let mut weights = Vec::new();
        if up > 0 {
            for k in begin..mid.min(mag_size) {
                let w = (k - begin) as f32 / up as f32;
                if w > 0.0 {
                    weights.push((k, w));
                }
            }
        }
        if down > 0 {
            for k in mid..end.min(mag_size) {
                let w = (end - k) as f32 / down as f32;
                if w > 0.0 {
                    weights.push((k, w));
                }
            }
        }
        bank.push(weights);
    }
    bank
}

/// Floor-gated RMS gain normalizer (prevents amplifying dead room silence).
struct FloorGatedGainNormalizer {
    min_gain: f32,
    max_gain: f32,
    rms_ref: f32,
    rms_sqrt: f32,
    window: VecDeque<f32>,
    window_cap: usize,
}

impl FloorGatedGainNormalizer {
    fn new(min_gain: f32, max_gain: f32) -> Self {
        Self {
            min_gain,
            max_gain,
            rms_ref: f32::NAN,
            rms_sqrt: f32::NAN,
            window: VecDeque::with_capacity(64),
            window_cap: 16,
        }
    }

    fn set_ref(&mut self, rms_ref: f32, window_cap: usize) {
        self.rms_ref = rms_ref;
        self.rms_sqrt = if rms_ref > 0.0 { rms_ref.sqrt() } else { f32::NAN };
        self.window_cap = window_cap.max(1);
        self.window.clear();
    }

    fn reset(&mut self) {
        self.window.clear();
    }

    fn apply(&mut self, signal: &mut [f32], rms: f32) -> f32 {
        if self.rms_ref.is_nan() || rms <= 0.0 {
            return 1.0;
        }
        self.window.push_back(rms);
        while self.window.len() > self.window_cap {
            self.window.pop_front();
        }
        let mean_rms = self.window.iter().sum::<f32>() / self.window.len() as f32;
        if mean_rms < GAIN_SILENCE_FLOOR_RMS {
            return 1.0;
        }
        let mut gain = self.rms_sqrt / mean_rms.sqrt();
        gain = ((gain * 10.0).round() / 10.0).clamp(self.min_gain, self.max_gain);
        if (gain - 1.0).abs() > f32::EPSILON {
            for s in signal.iter_mut() {
                *s = (*s * gain).clamp(-1.0, 1.0);
            }
        }
        gain
    }
}

/// Adaptive MFCC-energy VAD with configurable hang-time (default 150 frames = 1.5 s).
struct MfccVad {
    mode: VadMode,
    window: [f32; 50],
    idx: usize,
    voice_countdown: usize,
    hang_frames: usize,
}

impl MfccVad {
    fn new(mode: VadMode, hang_frames: usize) -> Self {
        Self {
            mode,
            window: [f32::NAN; 50],
            idx: 0,
            voice_countdown: 0,
            hang_frames,
        }
    }

    fn reset(&mut self) {
        self.window.fill(f32::NAN);
        self.idx = 0;
        self.voice_countdown = 0;
    }

    fn is_voice(&mut self, mfcc: &[f32]) -> bool {
        let val = mfcc.iter().map(|v| v.abs()).sum::<f32>() / mfcc.len().max(1) as f32;
        self.window[self.idx] = val;
        self.idx = (self.idx + 1) % self.window.len();
        let min = self
            .window
            .iter()
            .copied()
            .filter(|v| !v.is_nan())
            .fold(f32::INFINITY, f32::min)
            .max(0.01);
        let th = min * self.mode.multiplier();
        let high = self.window.iter().filter(|&&v| !v.is_nan() && v > th).count();
        if high > 10 {
            self.voice_countdown = self.hang_frames;
        }
        if self.voice_countdown > 0 {
            self.voice_countdown -= 1;
            true
        } else {
            false
        }
    }
}

/// Flat row-major normalized MFCC matrix for cache-friendly, zero-alloc DTW.
#[derive(Debug, Clone)]
struct FlatMfccTemplate {
    frames: usize,
    dim: usize,
    data: Vec<f32>,
    /// Precomputed inverse L2 norm per frame (`0.0` if zero-norm) so cosine similarity is 1 dot product.
    inv_norms: Vec<f32>,
}

impl FlatMfccTemplate {
    fn from_nested(nested: &[Vec<f32>], dim: usize) -> Self {
        let frames = nested.len();
        let mut data = Vec::with_capacity(frames * dim);
        let mut inv_norms = Vec::with_capacity(frames);
        for row in nested {
            let mut sq = 0.0f32;
            for &v in row.iter().take(dim) {
                data.push(v);
                sq += v * v;
            }
            let norm = sq.sqrt();
            inv_norms.push(if norm > 0.0 { 1.0 / norm } else { 0.0 });
        }
        Self {
            frames,
            dim,
            data,
            inv_norms,
        }
    }

    #[inline]
    fn row(&self, idx: usize) -> &[f32] {
        let start = idx * self.dim;
        &self.data[start..start + self.dim]
    }
}

/// Zero-allocation rolling 2-row Sakoe-Chiba banded cosine DTW workspace.
pub(crate) struct RollingDtwScratch {
    prev_row: Vec<f32>,
    curr_row: Vec<f32>,
    norm_data: Vec<f32>,
    norm_inv: Vec<f32>,
    dim_sum: Vec<f32>,
}

impl RollingDtwScratch {
    pub fn new(max_frames: usize, dim: usize) -> Self {
        let cap = max_frames.max(16) + 2;
        Self {
            prev_row: vec![f32::INFINITY; cap],
            curr_row: vec![f32::INFINITY; cap],
            norm_data: vec![0.0; cap * dim],
            norm_inv: vec![0.0; cap],
            dim_sum: vec![0.0; dim],
        }
    }

    /// Mean-normalizes the newest `len` frames of `ring` (right-aligned to the phrase end) into
    /// flat scratch buffers (zero alloc). Right-alignment ensures shorter and longer takes in the
    /// same cluster peak at the exact same instant when the user finishes speaking the wake word.
    fn normalize_window(&mut self, ring: &VecDeque<Vec<f32>>, len: usize, dim: usize) {
        let n = len.min(ring.len());
        let start = ring.len().saturating_sub(n);
        if self.norm_data.len() < n * dim {
            self.norm_data.resize(n * dim, 0.0);
        }
        if self.norm_inv.len() < n {
            self.norm_inv.resize(n, 0.0);
        }
        if self.dim_sum.len() < dim {
            self.dim_sum.resize(dim, 0.0);
        }
        self.dim_sum[..dim].fill(0.0);
        for i in 0..n {
            let src = &ring[start + i];
            for j in 0..dim {
                self.dim_sum[j] += src[j];
            }
        }
        let inv_n = if n > 0 { 1.0 / n as f32 } else { 0.0 };
        for s in &mut self.dim_sum[..dim] {
            *s *= inv_n;
        }
        for i in 0..n {
            let src = &ring[start + i];
            let base = i * dim;
            let mut sq = 0.0f32;
            for j in 0..dim {
                let v = src[j] - self.dim_sum[j];
                self.norm_data[base + j] = v;
                sq += v * v;
            }
            let norm = sq.sqrt();
            self.norm_inv[i] = if norm > 0.0 { 1.0 / norm } else { 0.0 };
        }
    }

    /// Rolling 2-row Sakoe-Chiba banded cosine DTW between `tpl` (`m` frames) and the
    /// normalized scratch window (`n` frames). Returns probability in `0.0..=1.0`.
    fn score_against_template(
        &mut self,
        tpl: &FlatMfccTemplate,
        n: usize,
        band: u16,
        score_ref: f32,
    ) -> f32 {
        let m = tpl.frames;
        let dim = tpl.dim;
        if m == 0 || n == 0 {
            return 0.0;
        }
        if self.prev_row.len() < n + 1 {
            self.prev_row.resize(n + 1, f32::INFINITY);
            self.curr_row.resize(n + 1, f32::INFINITY);
        }
        let w = (band as usize).max(m.abs_diff(n));
        self.prev_row[..=n].fill(f32::INFINITY);
        self.prev_row[0] = 0.0;

        for r in 1..=m {
            let c_start = if r > w { (r - w).max(1) } else { 1 };
            let c_end = (r + w).min(n);
            // Reset band boundary cells used by next row.
            self.curr_row[..=n].fill(f32::INFINITY);
            let a_row = tpl.row(r - 1);
            let a_inv = tpl.inv_norms[r - 1];
            for c in c_start..=c_end {
                let b_base = (c - 1) * dim;
                let b_row = &self.norm_data[b_base..b_base + dim];
                let b_inv = self.norm_inv[c - 1];
                let cos = if a_inv == 0.0 || b_inv == 0.0 {
                    0.0
                } else {
                    let mut dot = 0.0f32;
                    for j in 0..dim {
                        dot += a_row[j] * b_row[j];
                    }
                    (dot * a_inv * b_inv).clamp(-1.0, 1.0)
                };
                let cost = 1.0 - cos;
                let best_prev = self.prev_row[c]
                    .min(self.curr_row[c - 1])
                    .min(self.prev_row[c - 1]);
                self.curr_row[c] = cost + best_prev;
            }
            std::mem::swap(&mut self.prev_row, &mut self.curr_row);
        }
        let total_cost = self.prev_row[n];
        if !total_cost.is_finite() {
            return 0.0;
        }
        let norm_cost = total_cost / (m + n) as f32;
        dtw_cost_to_score(norm_cost, score_ref)
    }
}

#[inline]
pub(crate) fn dtw_cost_to_score(norm_cost: f32, score_ref: f32) -> f32 {
    1.0 / (1.0 + ((norm_cost - score_ref) / score_ref).exp())
}

/// One compiled speaker cluster inside a Rustpotter wake slot (all takes from 1 speaker).
struct CompiledCluster {
    avg: Option<FlatMfccTemplate>,
    samples: Vec<FlatMfccTemplate>,
    threshold: Option<f32>,
    avg_threshold: Option<f32>,
    rms_level: f32,
    max_frames: usize,
}

impl CompiledCluster {
    fn from_ref(rpw: &WakewordRef) -> Self {
        let dim = rpw.mfcc_size as usize;
        let avg = rpw
            .avg_features
            .as_ref()
            .map(|f| FlatMfccTemplate::from_nested(f, dim));
        let mut keys: Vec<&String> = rpw.samples_features.keys().collect();
        keys.sort();
        let samples: Vec<FlatMfccTemplate> = keys
            .into_iter()
            .map(|k| FlatMfccTemplate::from_nested(&rpw.samples_features[k], dim))
            .collect();
        let max_frames = samples
            .iter()
            .map(|t| t.frames)
            .chain(avg.iter().map(|t| t.frames))
            .max()
            .unwrap_or(0);
        Self {
            avg,
            samples,
            threshold: rpw.threshold,
            avg_threshold: rpw.avg_threshold,
            rms_level: rpw.rms_level,
            max_frames,
        }
    }

    /// Unclamped `(unified_score, avg_score)` across this cluster's templates for offline
    /// calibration against negative audio (never gated by stored cluster thresholds).
    fn raw_score(
        &self,
        ring: &VecDeque<Vec<f32>>,
        dim: usize,
        band_size: u16,
        score_ref: f32,
        score_mode: ScoreMode,
        scratch: &mut RollingDtwScratch,
        score_buf: &mut Vec<f32>,
    ) -> Option<(f32, f32)> {
        let avg_score = if let Some(avg_tpl) = &self.avg {
            let n = avg_tpl.frames.min(ring.len());
            scratch.normalize_window(ring, n, dim);
            scratch.score_against_template(avg_tpl, n, band_size, score_ref)
        } else {
            0.0
        };
        score_buf.clear();
        for tpl in &self.samples {
            let n = tpl.frames.min(ring.len());
            scratch.normalize_window(ring, n, dim);
            let s = scratch.score_against_template(tpl, n, band_size, score_ref);
            score_buf.push(s);
        }
        if score_buf.is_empty() {
            return None;
        }
        Some((aggregate_scores(score_buf, score_mode), avg_score))
    }

    fn score_detail(
        &self,
        ring: &VecDeque<Vec<f32>>,
        dim: usize,
        default_avg_th: f32,
        default_th: f32,
        sensitivity_delta: f32,
        band_size: u16,
        score_ref: f32,
        score_mode: ScoreMode,
        scratch: &mut RollingDtwScratch,
        score_buf: &mut Vec<f32>,
    ) -> ClusterScoreDetail {
        let avg_th = (self.avg_threshold.unwrap_or(default_avg_th) + sensitivity_delta * 0.5)
            .clamp(0.0, 0.95);
        let th = (self.threshold.unwrap_or(default_th) + sensitivity_delta).clamp(0.25, 0.95);
        let avg_score = if let Some(avg_tpl) = &self.avg
            && avg_th > 0.0
        {
            let n = avg_tpl.frames.min(ring.len());
            scratch.normalize_window(ring, n, dim);
            let s = scratch.score_against_template(avg_tpl, n, band_size, score_ref);
            // Fast-path reject clearly unrelated audio while allowing near-threshold speech
            // through to full template scoring so near-miss telemetry can report it.
            if s < avg_th * 0.72 {
                return ClusterScoreDetail::Below;
            }
            s
        } else {
            1.0
        };
        score_buf.clear();
        for tpl in &self.samples {
            let n = tpl.frames.min(ring.len());
            scratch.normalize_window(ring, n, dim);
            let s = scratch.score_against_template(tpl, n, band_size, score_ref);
            score_buf.push(s);
        }
        if score_buf.is_empty() {
            return ClusterScoreDetail::Below;
        }
        let unified = aggregate_scores(score_buf, score_mode);
        // Tightened centroid blend: allow at most 18% centroid weight (down from 55%) and enforce
        // a strict `unified_floor >= 0.495` (within 0.025 of `th`) so strong far-field centroid
        // agreement (`avg_score > 0.60`, `unified ~ 0.50..0.52`) still detects while weak `0.42..0.49`
        // conversational DTW matches can never be inflated over threshold.
        let effective = if self.avg.is_some() && avg_th > 0.0 && avg_score >= avg_th {
            unified.max(0.18 * avg_score + 0.82 * unified)
        } else {
            unified
        };
        let unified_floor = (th - 0.025).max(0.495).min(th);
        if avg_score >= avg_th && effective >= th && unified >= unified_floor {
            ClusterScoreDetail::Hit {
                score: effective,
                threshold: th,
                avg_score,
                avg_threshold: avg_th,
            }
        } else if effective >= th * 0.78 {
            ClusterScoreDetail::NearMiss {
                score: effective,
                threshold: th,
                avg_score,
                avg_threshold: avg_th,
            }
        } else {
            ClusterScoreDetail::Below
        }
    }
}

enum ClusterScoreDetail {
    Hit {
        score: f32,
        threshold: f32,
        avg_score: f32,
        avg_threshold: f32,
    },
    NearMiss {
        score: f32,
        threshold: f32,
        avg_score: f32,
        avg_threshold: f32,
    },
    Below,
}

fn aggregate_scores(scores: &mut [f32], mode: ScoreMode) -> f32 {
    match mode {
        ScoreMode::Average => scores.iter().sum::<f32>() / scores.len() as f32,
        ScoreMode::Max => scores.iter().copied().fold(0.0f32, f32::max),
        ScoreMode::Median => {
            scores.sort_by(|a, b| a.total_cmp(b));
            percentile_sorted(scores, 50.0)
        }
        ScoreMode::P75 => {
            scores.sort_by(|a, b| a.total_cmp(b));
            percentile_sorted(scores, 75.0)
        }
    }
}

fn percentile_sorted(sorted: &[f32], pct: f32) -> f32 {
    if sorted.len() == 1 {
        return sorted[0];
    }
    let idx = pct / 100.0 * (sorted.len() - 1) as f32;
    let lo = idx.floor() as usize;
    let hi = (lo + 1).min(sorted.len() - 1);
    let frac = idx - lo as f32;
    sorted[lo] * (1.0 - frac) + sorted[hi] * frac
}

/// Configuration for the lean multi-slot Rustpotter spotter.
#[derive(Debug, Clone)]
pub struct RustpotterSpotterConfig {
    pub mfcc_size: u16,
    pub threshold: f32,
    pub avg_threshold: f32,
    pub min_scores: usize,
    pub eager: bool,
    pub score_mode: ScoreMode,
    pub band_size: u16,
    pub score_ref: f32,
    pub vad_mode: Option<VadMode>,
    pub vad_hang_frames: usize,
    pub gain_normalizer: bool,
    pub min_gain: f32,
    pub max_gain: f32,
}

impl Default for RustpotterSpotterConfig {
    fn default() -> Self {
        Self {
            mfcc_size: RPW_DEFAULT_MFCC_SIZE,
            threshold: RPW_SPEECH_SAFE_THRESHOLD_FLOOR,
            avg_threshold: 0.42,
            min_scores: 5,
            eager: false,
            score_mode: ScoreMode::P75,
            band_size: RPW_DEFAULT_BAND_SIZE,
            score_ref: RPW_DEFAULT_SCORE_REF,
            vad_mode: Some(VadMode::Easy),
            vad_hang_frames: 150, // 1.5 s hang (vs upstream 5.0 s)
            // MFCCs with c0 dropped + utterance mean normalization + cosine DTW are already
            // scale-invariant, and capture runs WebRTC AGC2; a rolling time-varying gain
            // normalizer distorts mid-utterance MFCC slopes relative to enrollment takes.
            gain_normalizer: false,
            min_gain: 0.25,
            max_gain: 2.0,
        }
    }
}

/// Detection returned by [`RustpotterSpotter`].
#[derive(Debug, Clone, PartialEq)]
pub struct SpotterHit {
    pub slot_index: usize,
    pub score: f32,
    pub threshold: f32,
    pub counter: usize,
}

/// Peak sub-threshold wake attempt observed in one speech burst (diagnostic telemetry).
#[derive(Debug, Clone, PartialEq)]
pub struct SpotterNearMiss {
    pub slot_index: usize,
    pub score: f32,
    pub threshold: f32,
    pub avg_score: f32,
    pub avg_threshold: f32,
    pub frames: usize,
}

struct SpotterSlot {
    clusters: Vec<CompiledCluster>,
    score_mode: ScoreMode,
}

/// Shared-frontend, zero-allocation multi-wakeword Rustpotter spotter (1..=4 slots).
pub(crate) struct RustpotterSpotter {
    cfg: RustpotterSpotterConfig,
    sensitivity_delta: f32,
    extractor: FastMfccExtractor,
    vad: Option<MfccVad>,
    rms_floor: f32,
    rms_hang: usize,
    gain: Option<FloorGatedGainNormalizer>,
    slots: Vec<SpotterSlot>,
    max_mfcc_frames: usize,
    window: VecDeque<Vec<f32>>,
    free_vecs: Vec<Vec<f32>>,
    partial: Option<SpotterHit>,
    partial_avg: (f32, f32),
    countdown: usize,
    near_active: Option<SpotterNearMiss>,
    near_gap: usize,
    ready_near: Option<SpotterNearMiss>,
    scratch: RollingDtwScratch,
    score_buf: Vec<f32>,
    pcm_accum: Vec<i16>,
    f32_frame: [f32; RPW_FRAME_SAMPLES],
    pub invocations: u64,
}

impl RustpotterSpotter {
    pub fn new(cfg: RustpotterSpotterConfig) -> Self {
        let dim = cfg.mfcc_size.max(1) as usize;
        let vad = cfg.vad_mode.map(|m| MfccVad::new(m, cfg.vad_hang_frames));
        let gain = cfg
            .gain_normalizer
            .then(|| FloorGatedGainNormalizer::new(cfg.min_gain, cfg.max_gain));
        Self {
            extractor: FastMfccExtractor::new(cfg.mfcc_size),
            vad,
            rms_floor: 0.004,
            rms_hang: 0,
            gain,
            slots: Vec::new(),
            max_mfcc_frames: 0,
            window: VecDeque::new(),
            free_vecs: Vec::new(),
            partial: None,
            partial_avg: (0.0, 0.0),
            countdown: 0,
            near_active: None,
            near_gap: 0,
            ready_near: None,
            scratch: RollingDtwScratch::new(220, dim),
            score_buf: Vec::with_capacity(16),
            pcm_accum: Vec::with_capacity(RPW_FRAME_SAMPLES * 2),
            f32_frame: [0.0; RPW_FRAME_SAMPLES],
            cfg,
            sensitivity_delta: 0.0,
            invocations: 0,
        }
    }

    pub fn add_slot(&mut self, clusters: Vec<WakewordRef>) -> Result<usize, String> {
        if clusters.is_empty() {
            return Err("slot has no clusters".into());
        }
        for c in &clusters {
            if c.mfcc_size != self.cfg.mfcc_size {
                return Err(format!(
                    "mfcc_size mismatch: expected {}, got {}",
                    self.cfg.mfcc_size, c.mfcc_size
                ));
            }
        }
        let compiled: Vec<CompiledCluster> = clusters.iter().map(CompiledCluster::from_ref).collect();
        // Use configured score_mode (default P75) when a cluster has >=3 takes, Average for smaller drop-in files.
        let min_takes = compiled.iter().map(|c| c.samples.len()).min().unwrap_or(1);
        let score_mode = if min_takes >= 3 {
            self.cfg.score_mode
        } else {
            ScoreMode::Average
        };
        let slot_idx = self.slots.len();
        self.slots.push(SpotterSlot {
            clusters: compiled,
            score_mode,
        });
        self.recompute_limits();
        Ok(slot_idx)
    }

    pub fn set_sensitivity_delta(&mut self, delta: f32) {
        self.sensitivity_delta = delta;
    }

    pub fn take_near(&mut self) -> Option<SpotterNearMiss> {
        self.ready_near.take()
    }

    pub fn reset(&mut self) {
        self.extractor.reset();
        if let Some(v) = &mut self.vad {
            v.reset();
        }
        self.rms_hang = 0;
        if let Some(g) = &mut self.gain {
            g.reset();
        }
        while let Some(v) = self.window.pop_front() {
            self.free_vecs.push(v);
        }
        self.partial = None;
        self.partial_avg = (0.0, 0.0);
        self.countdown = 0;
        self.near_active = None;
        self.near_gap = 0;
        self.ready_near = None;
        self.pcm_accum.clear();
    }

    fn recompute_limits(&mut self) {
        let mut max_frames = 0usize;
        let mut max_rms = 0.0f32;
        for slot in &self.slots {
            for c in &slot.clusters {
                max_frames = max_frames.max(c.max_frames);
                max_rms = max_rms.max(c.rms_level);
            }
        }
        self.max_mfcc_frames = max_frames;
        let dim = self.extractor.out_dim();
        self.scratch = RollingDtwScratch::new(max_frames.max(32), dim);
        if let Some(g) = &mut self.gain
            && max_rms > 0.0
        {
            g.set_ref(max_rms, (max_frames / 3).max(4));
        }
    }

    /// Feeds arbitrary-length 16 kHz mono PCM16 samples (e.g., 320-sample / 20 ms frames).
    /// Internally frames exact 480-sample / 30 ms chunks for zero-drop MFCC extraction.
    pub fn feed_i16(&mut self, samples: &[i16]) -> Option<SpotterHit> {
        if self.slots.is_empty() || self.max_mfcc_frames == 0 {
            return None;
        }
        self.pcm_accum.extend_from_slice(samples);
        let mut found: Option<SpotterHit> = None;
        let mut consumed = 0usize;
        while self.pcm_accum.len().saturating_sub(consumed) >= RPW_FRAME_SAMPLES {
            let chunk = &self.pcm_accum[consumed..consumed + RPW_FRAME_SAMPLES];
            consumed += RPW_FRAME_SAMPLES;
            for (dst, &s) in self.f32_frame.iter_mut().zip(chunk.iter()) {
                *dst = s as f32 / 32768.0;
            }
            let rms = rms_f32(&self.f32_frame);
            // Time-domain RMS voice activity supplements MFCC spectral-shape VAD (which drops
            // log-energy `c0`), ensuring real far-field/AGC2 speech immediately opens DTW scoring
            // while keeping quiet rooms at 0% DTW CPU.
            if rms > (self.rms_floor * 2.0).max(0.006) {
                self.rms_hang = self.cfg.vad_hang_frames;
                self.rms_floor = (self.rms_floor * 0.995 + rms * 0.005).clamp(0.001, 0.04);
            } else {
                self.rms_floor = (self.rms_floor * 0.96 + rms * 0.04).clamp(0.001, 0.04);
            }
            if let Some(g) = &mut self.gain {
                g.apply(&mut self.f32_frame, rms);
            }
            // Extract 3× 10 ms MFCC slices into local fixed array to satisfy borrow checker.
            let dim = self.extractor.out_dim();
            let mut slices = [[0.0f32; 64]; 4];
            let mut n_slices = 0usize;
            self.extractor.process_frame_30ms(&self.f32_frame, |mfcc| {
                if n_slices < slices.len() {
                    slices[n_slices][..dim].copy_from_slice(mfcc);
                    n_slices += 1;
                }
            });
            for slice in slices.iter().take(n_slices) {
                if let Some(hit) = self.push_mfcc_slice(&slice[..dim]) {
                    found = Some(hit);
                    // `push_mfcc_slice` resets internal buffers on detection; stop consuming.
                    return found;
                }
            }
        }
        let drain_n = consumed.min(self.pcm_accum.len());
        if drain_n > 0 {
            self.pcm_accum.drain(..drain_n);
        }
        found
    }

    fn push_mfcc_slice(&mut self, mfcc: &[f32]) -> Option<SpotterHit> {
        let mfcc_voice = self.vad.as_mut().is_none_or(|v| v.is_voice(mfcc));
        let rms_voice = if self.rms_hang > 0 {
            self.rms_hang -= 1;
            true
        } else {
            false
        };
        let should_run = self.partial.is_some() || mfcc_voice || rms_voice;
        let mut vec = self
            .free_vecs
            .pop()
            .unwrap_or_else(|| Vec::with_capacity(mfcc.len()));
        vec.clear();
        vec.extend_from_slice(mfcc);
        self.window.push_back(vec);

        let mut emitted = None;
        if self.window.len() >= self.max_mfcc_frames {
            if should_run {
                emitted = self.step_detection();
            } else if let Some(nm) = self.near_active.take()
                && nm.frames >= 2
            {
                self.ready_near = Some(nm);
            }
            if let Some(old) = self.window.pop_front() {
                self.free_vecs.push(old);
            }
        }
        emitted
    }

    fn record_near_miss(&mut self, cand: SpotterNearMiss) {
        self.near_gap = 0;
        match &mut self.near_active {
            None => self.near_active = Some(cand),
            Some(prev) => {
                prev.frames = prev.frames.saturating_add(cand.frames);
                if cand.score > prev.score {
                    let frames = prev.frames;
                    *prev = cand;
                    prev.frames = frames;
                }
            }
        }
    }

    fn step_detection(&mut self) -> Option<SpotterHit> {
        self.invocations += 1;
        if self.countdown > 0 {
            self.countdown -= 1;
        }
        if let Some(partial) = &self.partial {
            let done = self.countdown == 0 || (self.cfg.eager && partial.counter >= self.cfg.min_scores);
            if done {
                let hit = self.partial.take().unwrap();
                let (avg_score, avg_threshold) = self.partial_avg;
                self.partial_avg = (0.0, 0.0);
                if hit.counter >= self.cfg.min_scores {
                    self.reset();
                    return Some(hit);
                }
                // Crossed threshold briefly (< min_scores frames): surface as a high-signal near miss.
                self.ready_near = Some(SpotterNearMiss {
                    slot_index: hit.slot_index,
                    score: hit.score,
                    threshold: hit.threshold,
                    avg_score,
                    avg_threshold,
                    frames: hit.counter,
                });
                self.near_active = None;
                self.near_gap = 0;
            }
        }
        let dim = self.extractor.out_dim();
        let mut best: Option<(SpotterHit, f32, f32)> = None;
        let mut best_margin = f32::NEG_INFINITY;
        let mut best_near: Option<SpotterNearMiss> = None;
        let mut best_near_margin = f32::NEG_INFINITY;
        for (slot_index, slot) in self.slots.iter().enumerate() {
            for cluster in &slot.clusters {
                match cluster.score_detail(
                    &self.window,
                    dim,
                    self.cfg.avg_threshold,
                    self.cfg.threshold,
                    self.sensitivity_delta,
                    self.cfg.band_size,
                    self.cfg.score_ref,
                    slot.score_mode,
                    &mut self.scratch,
                    &mut self.score_buf,
                ) {
                    ClusterScoreDetail::Hit {
                        score,
                        threshold,
                        avg_score,
                        avg_threshold,
                    } => {
                        let margin = score - threshold;
                        if margin > best_margin {
                            best_margin = margin;
                            best = Some((
                                SpotterHit {
                                    slot_index,
                                    score,
                                    threshold,
                                    counter: 1,
                                },
                                avg_score,
                                avg_threshold,
                            ));
                        }
                    }
                    ClusterScoreDetail::NearMiss {
                        score,
                        threshold,
                        avg_score,
                        avg_threshold,
                    } => {
                        let margin = score - threshold;
                        if margin > best_near_margin {
                            best_near_margin = margin;
                            best_near = Some(SpotterNearMiss {
                                slot_index,
                                score,
                                threshold,
                                avg_score,
                                avg_threshold,
                                frames: 1,
                            });
                        }
                    }
                    ClusterScoreDetail::Below => {}
                }
            }
        }
        if let Some((mut hit, avg_score, avg_threshold)) = best {
            hit.counter = self.partial.as_ref().map_or(1, |p| p.counter + 1);
            match &mut self.partial {
                None => {
                    self.partial = Some(hit);
                    self.partial_avg = (avg_score, avg_threshold);
                }
                Some(prev) => {
                    if hit.score > prev.score {
                        *prev = hit;
                        self.partial_avg = (avg_score, avg_threshold);
                    } else {
                        prev.counter = hit.counter;
                    }
                }
            }
            self.near_active = None;
            self.near_gap = 0;
            // Settle window after peak match: 60..120 ms (snappy response while still
            // letting the best-scoring alignment win across nearby frames).
            self.countdown = (self.max_mfcc_frames / 5).clamp(6, 12);
        } else if let Some(nm) = best_near {
            self.record_near_miss(nm);
        } else if self.near_active.is_some() {
            self.near_gap += 1;
            if self.near_gap >= 15 {
                self.near_gap = 0;
                if let Some(nm) = self.near_active.take()
                    && nm.frames >= 2
                {
                    self.ready_near = Some(nm);
                }
            }
        }
        None
    }
}

pub(crate) fn rms_f32(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f32 = samples.iter().map(|&s| s * s).sum();
    (sum / samples.len() as f32).sqrt()
}

/// Extracts mean-normalized MFCC frames and median 30 ms RMS from a 16 kHz PCM16 take.
pub(crate) fn extract_normalized_take_mfccs(
    pcm: &[i16],
    mfcc_size: u16,
) -> Result<(Vec<Vec<f32>>, f32), String> {
    if pcm.len() < RPW_FRAME_SAMPLES {
        return Err("audio take shorter than 30 ms".into());
    }
    let mut extractor = FastMfccExtractor::new(mfcc_size);
    let mut frames: Vec<Vec<f32>> = Vec::new();
    let mut rms_levels: Vec<f32> = Vec::new();
    let mut buf = [0.0f32; RPW_FRAME_SAMPLES];
    for chunk in pcm.chunks_exact(RPW_FRAME_SAMPLES) {
        for (d, &s) in buf.iter_mut().zip(chunk.iter()) {
            *d = s as f32 / 32768.0;
        }
        rms_levels.push(rms_f32(&buf));
        extractor.process_frame_30ms(&buf, |mfcc| {
            frames.push(mfcc.to_vec());
        });
    }
    if frames.is_empty() {
        return Err("no MFCC frames extracted".into());
    }
    rms_levels.sort_by(|a, b| a.total_cmp(b));
    let median_rms = rms_levels[rms_levels.len() / 2];
    normalize_nested_in_place(&mut frames);
    Ok((frames, median_rms))
}

fn normalize_nested_in_place(frames: &mut [Vec<f32>]) {
    let n = frames.len();
    if n == 0 {
        return;
    }
    let dim = frames[0].len();
    let mut mean = vec![0.0f32; dim];
    for row in frames.iter() {
        for (m, &v) in mean.iter_mut().zip(row.iter()) {
            *m += v;
        }
    }
    for m in &mut mean {
        *m /= n as f32;
    }
    for row in frames.iter_mut() {
        for (v, &m) in row.iter_mut().zip(mean.iter()) {
            *v -= m;
        }
    }
}

/// Offline build-time DTW path alignment averaging across takes (matches `MfccAverager`).
fn compute_avg_features(
    templates: &HashMap<String, Vec<Vec<f32>>>,
) -> Option<Vec<Vec<f32>>> {
    if templates.len() <= 1 {
        return None;
    }
    let mut list: Vec<(&String, &Vec<Vec<f32>>)> = templates.iter().collect();
    list.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(b.0)));
    let mut origin = list[0].1.clone();
    for &(_, frames) in &list[1..] {
        let path = full_dtw_path(&origin, frames);
        let mut sums: Vec<Vec<f32>> = origin.clone();
        let mut counts: Vec<usize> = vec![1; origin.len()];
        for [x, y] in path {
            for (s, &f) in sums[x].iter_mut().zip(frames[y].iter()) {
                *s += f;
            }
            counts[x] += 1;
        }
        for (row, &cnt) in sums.iter_mut().zip(counts.iter()) {
            let inv = 1.0 / cnt as f32;
            for v in row.iter_mut() {
                *v *= inv;
            }
        }
        origin = sums;
    }
    Some(origin)
}

fn cosine_distance(a: &[f32], b: &[f32]) -> f32 {
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for (&x, &y) in a.iter().zip(b.iter()) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    let mag = (na * nb).sqrt();
    if mag == 0.0 {
        1.0
    } else {
        1.0 - (dot / mag).clamp(-1.0, 1.0)
    }
}

fn full_dtw_path(a: &[Vec<f32>], b: &[Vec<f32>]) -> Vec<[usize; 2]> {
    let m = a.len();
    let n = b.len();
    let mut dp = vec![vec![f32::INFINITY; n]; m];
    dp[0][0] = cosine_distance(&a[0], &b[0]);
    for r in 1..m {
        dp[r][0] = cosine_distance(&a[r], &b[0]) + dp[r - 1][0];
    }
    for c in 1..n {
        dp[0][c] = cosine_distance(&a[0], &b[c]) + dp[0][c - 1];
    }
    for r in 1..m {
        for c in 1..n {
            let cost = cosine_distance(&a[r], &b[c]);
            let best = dp[r - 1][c].min(dp[r][c - 1]).min(dp[r - 1][c - 1]);
            dp[r][c] = cost + best;
        }
    }
    let mut r = m - 1;
    let mut c = n - 1;
    let mut path = Vec::with_capacity(m.max(n));
    path.push([r, c]);
    while r > 0 || c > 0 {
        if r > 0 && c > 0 {
            let ins = dp[r - 1][c];
            let del = dp[r][c - 1];
            let mat = dp[r - 1][c - 1];
            if mat <= ins && mat <= del {
                r -= 1;
                c -= 1;
            } else if ins <= del {
                r -= 1;
            } else {
                c -= 1;
            }
        } else if r > 0 {
            r -= 1;
        } else {
            c -= 1;
        }
        path.push([r, c]);
    }
    path.reverse();
    path
}

/// Computes DTW similarity (`0.0..=1.0`) between two trimmed 16 kHz PCM16 takes for enrollment QC.
pub fn score_take_consistency(take_a: &[i16], take_b: &[i16], mfcc_size: u16) -> Result<f32, String> {
    let (fa, _) = extract_normalized_take_mfccs(take_a, mfcc_size)?;
    let (fb, _) = extract_normalized_take_mfccs(take_b, mfcc_size)?;
    let tpl_a = FlatMfccTemplate::from_nested(&fa, mfcc_size as usize);
    let mut ring: VecDeque<Vec<f32>> = fb.into();
    let n = ring.len();
    let mut scratch = RollingDtwScratch::new(tpl_a.frames.max(n), mfcc_size as usize);
    scratch.normalize_window(&ring, n, mfcc_size as usize);
    let s = scratch.score_against_template(&tpl_a, n, RPW_DEFAULT_BAND_SIZE, RPW_DEFAULT_SCORE_REF);
    ring.clear();
    Ok(s)
}

/// Computes leave-one-out positive DTW scores across the enrolled takes in `rpw`.
/// Each take is scored against the remaining takes using the same banded cosine-DTW and
/// aggregation (`score_mode`) used at runtime.
pub fn leave_one_out_positive_scores(rpw: &WakewordRef, score_mode: ScoreMode) -> Vec<f32> {
    let dim = rpw.mfcc_size as usize;
    let mut keys: Vec<&String> = rpw.samples_features.keys().collect();
    keys.sort();
    if keys.len() < 2 {
        return Vec::new();
    }
    let templates: Vec<FlatMfccTemplate> = keys
        .iter()
        .map(|k| FlatMfccTemplate::from_nested(&rpw.samples_features[*k], dim))
        .collect();
    let max_frames = templates.iter().map(|t| t.frames).max().unwrap_or(0);
    let mut scratch = RollingDtwScratch::new(max_frames.max(32), dim);
    let mut score_buf = Vec::with_capacity(templates.len());
    let mut out = Vec::with_capacity(templates.len());

    for (i, key) in keys.iter().enumerate() {
        let frames = &rpw.samples_features[*key];
        let ring: VecDeque<Vec<f32>> = frames.iter().cloned().collect();
        let n = ring.len();
        scratch.normalize_window(&ring, n, dim);
        score_buf.clear();
        for (j, tpl) in templates.iter().enumerate() {
            if i == j {
                continue;
            }
            let s = scratch.score_against_template(
                tpl,
                n,
                RPW_DEFAULT_BAND_SIZE,
                RPW_DEFAULT_SCORE_REF,
            );
            score_buf.push(s);
        }
        if !score_buf.is_empty() {
            out.push(aggregate_scores(&mut score_buf, score_mode));
        }
    }
    out
}

/// Computes the true peak unclamped negative score of `rpw` across `negative_pcm` and returns
/// `(calibrated_th, calibrated_avg, peak_neg)`.
pub fn calibrate_against_negatives(
    rpw: &WakewordRef,
    negative_pcm: &[i16],
    base_threshold: f32,
    base_avg_threshold: f32,
) -> (f32, f32, f32) {
    let dim = rpw.mfcc_size as usize;
    let cluster = CompiledCluster::from_ref(rpw);
    let score_mode = if cluster.samples.len() >= 3 {
        ScoreMode::P75
    } else {
        ScoreMode::Average
    };
    let mut extractor = FastMfccExtractor::new(rpw.mfcc_size);
    let mut window: VecDeque<Vec<f32>> = VecDeque::with_capacity(cluster.max_frames + 2);
    let mut scratch = RollingDtwScratch::new(cluster.max_frames.max(32), dim);
    let mut score_buf = Vec::with_capacity(cluster.samples.len().max(4));
    let mut f32_frame = [0.0f32; RPW_FRAME_SAMPLES];
    let mut peak_neg = 0.0f32;

    for chunk in negative_pcm.chunks_exact(RPW_FRAME_SAMPLES) {
        for (d, &s) in f32_frame.iter_mut().zip(chunk.iter()) {
            *d = s as f32 / 32768.0;
        }
        let mut slices = [[0.0f32; 64]; 4];
        let mut n_slices = 0usize;
        extractor.process_frame_30ms(&f32_frame, |mfcc| {
            if n_slices < slices.len() {
                slices[n_slices][..dim].copy_from_slice(mfcc);
                n_slices += 1;
            }
        });
        for slice in slices.iter().take(n_slices) {
            window.push_back(slice[..dim].to_vec());
            if window.len() >= cluster.max_frames {
                if let Some((unified, avg_score)) = cluster.raw_score(
                    &window,
                    dim,
                    RPW_DEFAULT_BAND_SIZE,
                    RPW_DEFAULT_SCORE_REF,
                    score_mode,
                    &mut scratch,
                    &mut score_buf,
                ) {
                    let effective = if cluster.avg.is_some() {
                        unified.max(0.18 * avg_score + 0.82 * unified)
                    } else {
                        unified
                    };
                    peak_neg = peak_neg.max(effective);
                }
                window.pop_front();
            }
        }
    }
    let calibrated_th = base_threshold
        .max((peak_neg + 0.11).clamp(RPW_SPEECH_SAFE_THRESHOLD_FLOOR, 0.62))
        .max(RPW_SPEECH_SAFE_THRESHOLD_FLOOR);
    let calibrated_avg = base_avg_threshold
        .max((peak_neg + 0.07).clamp(RPW_SPEECH_SAFE_AVG_THRESHOLD_FLOOR, 0.48))
        .max(RPW_SPEECH_SAFE_AVG_THRESHOLD_FLOOR);
    (calibrated_th, calibrated_avg, peak_neg)
}

/// Calibrates `(threshold, avg_threshold, pos_median, peak_neg)` jointly from negative
/// separation and far-field attenuation margin while enforcing [`RPW_SPEECH_SAFE_THRESHOLD_FLOOR`]
/// (`>= 0.52`) so synthetic negatives can never drop a cluster into conversational false-accept
/// territory (`0.464..0.515`).
pub fn calibrate_cluster_thresholds(
    rpw: &WakewordRef,
    negative_pcm: &[i16],
) -> (f32, f32, f32, f32) {
    let score_mode = if rpw.samples_features.len() >= 3 {
        ScoreMode::P75
    } else {
        ScoreMode::Average
    };
    let (_, _, peak_neg) = calibrate_against_negatives(rpw, negative_pcm, 0.0, 0.0);
    let mut pos_scores = leave_one_out_positive_scores(rpw, score_mode);
    let (pos_med, pos_min) = if pos_scores.is_empty() {
        (0.58, 0.54)
    } else {
        pos_scores.sort_by(|a, b| a.total_cmp(b));
        let med = percentile_sorted(&pos_scores, 50.0);
        let min = pos_scores[0];
        (med, min)
    };
    let safe_floor = (peak_neg + 0.11).clamp(RPW_SPEECH_SAFE_THRESHOLD_FLOOR, 0.62);
    let pos_farfield_target = (pos_min * 0.78)
        .min(pos_med * 0.78)
        .clamp(RPW_SPEECH_SAFE_THRESHOLD_FLOOR, 0.55);
    let threshold = safe_floor
        .max(pos_farfield_target)
        .clamp(RPW_SPEECH_SAFE_THRESHOLD_FLOOR, 0.62);
    let avg_threshold = (threshold - 0.08)
        .max(peak_neg + 0.07)
        .clamp(RPW_SPEECH_SAFE_AVG_THRESHOLD_FLOOR, 0.48);
    (threshold, avg_threshold, pos_med, peak_neg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synth_chirp_phrase(freq_start: f32, freq_end: f32, dur_ms: usize, amp: f32) -> Vec<i16> {
        let n = (SAMPLE_RATE as usize * dur_ms) / 1000;
        let mut out = Vec::with_capacity(n);
        let mut phase = 0.0f32;
        for i in 0..n {
            let t = i as f32 / n as f32;
            let env = (t * PI).sin().powf(0.4);
            // Modulate amplitude in 3 syllable pulses so MFCC trajectory has rich temporal structure.
            let syl = 0.4 + 0.6 * (3.0 * PI * t).sin().abs();
            let f = freq_start + (freq_end - freq_start) * t;
            phase += 2.0 * PI * f / SAMPLE_RATE as f32;
            let s = (phase.sin() + 0.4 * (2.3 * phase).sin()) * 0.7 * env * syl * amp;
            out.push((s * 32767.0).clamp(-32767.0, 32767.0) as i16);
        }
        out
    }

    #[test]
    fn rolling_2row_dtw_matches_full_2d_matrix() {
        let a: Vec<Vec<f32>> = (0..40)
            .map(|i| (0..16).map(|j| ((i * 7 + j * 13) as f32 * 0.17).sin()).collect())
            .collect();
        let b: Vec<Vec<f32>> = (0..38)
            .map(|i| (0..16).map(|j| ((i * 7 + j * 13) as f32 * 0.17 + 0.2).sin()).collect())
            .collect();
        let mut a_norm = a.clone();
        let mut b_norm = b.clone();
        normalize_nested_in_place(&mut a_norm);
        normalize_nested_in_place(&mut b_norm);

        // Reference 2D Sakoe-Chiba banded DTW
        let m = a_norm.len();
        let n = b_norm.len();
        let w = (RPW_DEFAULT_BAND_SIZE as usize).max(m.abs_diff(n));
        let mut dp = vec![vec![f32::INFINITY; n + 1]; m + 1];
        dp[0][0] = 0.0;
        for r in 1..=m {
            let c0 = if r > w { (r - w).max(1) } else { 1 };
            let c1 = (r + w).min(n);
            for c in c0..=c1 {
                let cost = cosine_distance(&a_norm[r - 1], &b_norm[c - 1]);
                dp[r][c] = cost + dp[r - 1][c].min(dp[r][c - 1]).min(dp[r - 1][c - 1]);
            }
        }
        let ref_score = dtw_cost_to_score(dp[m][n] / (m + n) as f32, RPW_DEFAULT_SCORE_REF);

        let tpl = FlatMfccTemplate::from_nested(&a_norm, 16);
        let ring: VecDeque<Vec<f32>> = b.into();
        let mut scratch = RollingDtwScratch::new(64, 16);
        scratch.normalize_window(&ring, n, 16);
        let fast_score = scratch.score_against_template(&tpl, n, RPW_DEFAULT_BAND_SIZE, RPW_DEFAULT_SCORE_REF);
        assert!(
            (ref_score - fast_score).abs() < 1e-5,
            "ref={ref_score} fast={fast_score}"
        );
    }

    #[test]
    fn rpw_cbor_round_trip_and_multi_cluster_detection() {
        let take1 = synth_chirp_phrase(240.0, 920.0, 850, 0.35);
        let take2 = synth_chirp_phrase(250.0, 940.0, 870, 0.30);
        let take3 = synth_chirp_phrase(235.0, 900.0, 830, 0.40);
        let take4 = synth_chirp_phrase(245.0, 930.0, 860, 0.32);

        let rpw = WakewordRef::build_from_pcm_takes(
            "hey_quack".into(),
            &[&take1, &take2, &take3, &take4],
            Some(0.55),
            Some(0.35),
            RPW_DEFAULT_MFCC_SIZE,
        )
        .expect("build rpw");
        let tmp = std::env::temp_dir().join(format!("quack-rpw-test-{}.rpw", std::process::id()));
        rpw.save_to_file(&tmp).expect("save rpw");
        let reloaded = WakewordRef::load_from_file(&tmp).expect("reload rpw");
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(reloaded.name, "hey_quack");
        assert_eq!(reloaded.mfcc_size, 16);
        assert_eq!(reloaded.samples_features.len(), 4);
        assert!(reloaded.avg_features.is_some());

        // Stream silence + positive phrase + silence through spotter in 20 ms (320-sample) chunks.
        let mut spotter = RustpotterSpotter::new(RustpotterSpotterConfig {
            min_scores: 4,
            ..Default::default()
        });
        spotter.add_slot(vec![reloaded]).unwrap();

        let mut stream = vec![0i16; 16_000]; // 1 s silence
        stream.extend_from_slice(&synth_chirp_phrase(242.0, 925.0, 855, 0.28));
        stream.extend(std::iter::repeat_n(0i16, 24_000)); // 1.5 s silence

        let mut detected = None;
        for chunk in stream.chunks(320) {
            if let Some(hit) = spotter.feed_i16(chunk) {
                detected = Some(hit);
                break;
            }
        }
        let hit = detected.expect("expected Rustpotter detection");
        assert_eq!(hit.slot_index, 0);
        assert!(hit.score >= hit.threshold);

        // Distinct acoustic pattern must NOT trigger.
        spotter.reset();
        let mut neg_stream = vec![0i16; 16_000];
        neg_stream.extend_from_slice(&synth_chirp_phrase(2600.0, 600.0, 900, 0.35));
        neg_stream.extend(std::iter::repeat_n(0i16, 24_000));
        let neg_hit = neg_stream.chunks(320).find_map(|c| spotter.feed_i16(c));
        assert!(neg_hit.is_none(), "unexpected false positive: {neg_hit:?}");
    }

    #[test]
    fn calibration_measures_real_negatives_and_loo_positives_and_reports_near_miss() {
        // Variable-length takes (720..880 ms) mirror real household enrollment timing spread.
        let take1 = synth_chirp_phrase(240.0, 920.0, 720, 0.30);
        let take2 = synth_chirp_phrase(250.0, 940.0, 780, 0.28);
        let take3 = synth_chirp_phrase(235.0, 900.0, 860, 0.34);
        let take4 = synth_chirp_phrase(245.0, 930.0, 880, 0.32);

        // Even when the WakewordRef carries a stored threshold=Some(0.55), calibration MUST
        // measure unclamped negative scores (never silently returning peak_neg == 0.000).
        let mut rpw = WakewordRef::build_from_pcm_takes(
            "hey_quack".into(),
            &[&take1, &take2, &take3, &take4],
            Some(0.55),
            Some(0.35),
            RPW_DEFAULT_MFCC_SIZE,
        )
        .unwrap();
        let neg = crate::enroll::synthetic_kitchen_negative_pcm();
        let (th, avg_th, pos_med, peak_neg) = calibrate_cluster_thresholds(&rpw, &neg);
        assert!(
            peak_neg > 0.05,
            "calibration must compute real unclamped negative peak (got {peak_neg})"
        );
        assert!(
            pos_med > 0.50,
            "LOO positive median must reflect real take agreement (got {pos_med})"
        );
        assert!(
            th >= RPW_SPEECH_SAFE_THRESHOLD_FLOOR - 1e-5,
            "threshold {th} must enforce speech-safe floor >= 0.52 (peak_neg={peak_neg})"
        );
        assert!(
            th >= (peak_neg + 0.08).clamp(RPW_SPEECH_SAFE_THRESHOLD_FLOOR, 0.68) - 1e-5,
            "threshold {th} must stay >= peak_neg+0.08 (peak_neg={peak_neg})"
        );
        assert!(avg_th >= 0.38 && avg_th <= 0.48, "avg_th={avg_th}");

        // Default config (min_scores=4, right-aligned window, RMS+Easy VAD) must detect
        // even with mixed take durations (720 ms vs 880 ms).
        rpw.threshold = Some(th);
        rpw.avg_threshold = Some(avg_th);
        let mut spotter = RustpotterSpotter::new(RustpotterSpotterConfig::default());
        spotter.add_slot(vec![rpw.clone()]).unwrap();
        let mut stream = vec![0i16; 16_000];
        stream.extend_from_slice(&synth_chirp_phrase(242.0, 925.0, 810, 0.26));
        stream.extend(std::iter::repeat_n(0i16, 24_000));
        let hit = stream
            .chunks(320)
            .find_map(|c| spotter.feed_i16(c))
            .expect("expected detection with default config");
        assert!(hit.score >= hit.threshold);

        // Raise threshold slightly above the measured peak so the exact same phrase falls into
        // the sub-threshold near-miss band and surfaces once via `take_near()`.
        let mut high = rpw;
        high.threshold = Some((hit.score + 0.06).min(0.95));
        high.avg_threshold = Some(0.30);
        let mut nm_spotter = RustpotterSpotter::new(RustpotterSpotterConfig::default());
        nm_spotter.add_slot(vec![high]).unwrap();
        let mut near = None;
        for chunk in stream.chunks(320) {
            assert!(nm_spotter.feed_i16(chunk).is_none());
            if let Some(n) = nm_spotter.take_near() {
                near = Some(n);
            }
        }
        let near = near.expect("sub-threshold wake attempt must report a near miss");
        assert_eq!(near.slot_index, 0);
        assert!(near.score < near.threshold);
        assert!(near.score >= near.threshold * 0.78);
        assert!(near.frames >= 2);
    }

    fn apply_far_field_degradation(pcm: &[i16], atten_db: f32, speed_ratio: f32) -> Vec<i16> {
        // 1. Slight speed warp via linear interpolation (models natural speech-rate variance).
        let out_len = ((pcm.len() as f32) / speed_ratio).round().max(1.0) as usize;
        let mut warped = Vec::with_capacity(out_len);
        for i in 0..out_len {
            let src = i as f32 * speed_ratio;
            let idx = (src.floor() as usize).min(pcm.len().saturating_sub(1));
            let next = (idx + 1).min(pcm.len().saturating_sub(1));
            let frac = src - idx as f32;
            let s = pcm[idx] as f32 * (1.0 - frac) + pcm[next] as f32 * frac;
            warped.push(s);
        }
        // 2. Early room reflections (15 ms, 32 ms, 55 ms) + attenuation + gentle kitchen floor.
        let gain = 10.0f32.powf(atten_db / 20.0);
        let d1 = (SAMPLE_RATE as usize * 15) / 1000;
        let d2 = (SAMPLE_RATE as usize * 32) / 1000;
        let d3 = (SAMPLE_RATE as usize * 55) / 1000;
        let mut rng: u32 = 0x1357_2468;
        let mut out = Vec::with_capacity(warped.len());
        for i in 0..warped.len() {
            let dry = warped[i];
            let r1 = if i >= d1 { warped[i - d1] * 0.24 } else { 0.0 };
            let r2 = if i >= d2 { warped[i - d2] * 0.14 } else { 0.0 };
            let r3 = if i >= d3 { warped[i - d3] * 0.08 } else { 0.0 };
            rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
            let floor = (((rng >> 16) as i16) as f32 / 32768.0) * 18.0;
            let mixed = (dry + r1 + r2 + r3) * gain + floor;
            out.push(mixed.clamp(-32767.0, 32767.0) as i16);
        }
        out
    }

    #[test]
    fn clean_close_mic_calibration_does_not_overtighten_and_detects_far_field_with_zero_neg_fp() {
        // Verify default spotter settings match far-field tuning invariants.
        let default_cfg = RustpotterSpotterConfig::default();
        assert_eq!(default_cfg.score_mode, ScoreMode::P75);
        assert_eq!(default_cfg.min_scores, 5);
        assert!(!default_cfg.gain_normalizer);

        // 4 very clean, consistent close-mic takes (high LOO pos_med > 0.62, low peak_neg).
        let take1 = synth_chirp_phrase(240.0, 920.0, 820, 0.36);
        let take2 = synth_chirp_phrase(244.0, 928.0, 835, 0.35);
        let take3 = synth_chirp_phrase(238.0, 915.0, 810, 0.38);
        let take4 = synth_chirp_phrase(242.0, 924.0, 828, 0.34);

        // Verify mathematical scale invariance of MFCC extraction under -18 dB attenuation:
        // ln(k^2 * P) = ln(k^2) + ln(P), and DCT-II for k >= 1 annihilates any constant offset.
        let atten_gain = 10.0f32.powf(-18.0 / 20.0);
        let mut ext_orig = FastMfccExtractor::new(RPW_DEFAULT_MFCC_SIZE);
        let mut ext_quiet = FastMfccExtractor::new(RPW_DEFAULT_MFCC_SIZE);
        let mut max_float_err = 0.0f32;
        for chunk in take1.chunks_exact(RPW_FRAME_SAMPLES) {
            let mut f_orig = [0.0f32; RPW_FRAME_SAMPLES];
            let mut f_quiet = [0.0f32; RPW_FRAME_SAMPLES];
            for i in 0..RPW_FRAME_SAMPLES {
                f_orig[i] = chunk[i] as f32 / 32768.0;
                f_quiet[i] = f_orig[i] * atten_gain;
            }
            let mut m_orig = Vec::new();
            let mut m_quiet = Vec::new();
            ext_orig.process_frame_30ms(&f_orig, |v| m_orig.push(v.to_vec()));
            ext_quiet.process_frame_30ms(&f_quiet, |v| m_quiet.push(v.to_vec()));
            for (a, b) in m_orig.iter().zip(m_quiet.iter()) {
                for (&x, &y) in a.iter().zip(b.iter()) {
                    max_float_err = max_float_err.max((x - y).abs());
                }
            }
        }
        assert!(
            max_float_err < 1e-3,
            "MFCCs with c0 dropped must be mathematically scale-invariant under -18 dB (max_err={max_float_err})"
        );

        let take1_minus18db: Vec<i16> = take1
            .iter()
            .map(|&s| ((s as f32 * atten_gain).round()).clamp(-32767.0, 32767.0) as i16)
            .collect();
        let pcm16_consistency =
            score_take_consistency(&take1, &take1_minus18db, RPW_DEFAULT_MFCC_SIZE).unwrap();
        assert!(
            pcm16_consistency > 0.72,
            "quantized -18 dB PCM16 replay must retain high DTW consistency (got {pcm16_consistency:.3})"
        );

        let mut rpw = WakewordRef::build_from_pcm_takes(
            "hey_quack".into(),
            &[&take1, &take2, &take3, &take4],
            None,
            None,
            RPW_DEFAULT_MFCC_SIZE,
        )
        .unwrap();
        let neg = crate::enroll::synthetic_kitchen_negative_pcm();
        let (th, avg_th, pos_med, peak_neg) = calibrate_cluster_thresholds(&rpw, &neg);
        assert!(pos_med > 0.62, "expected clean close-mic pos_med > 0.62, got {pos_med}");
        assert!(
            (RPW_SPEECH_SAFE_THRESHOLD_FLOOR..=0.56).contains(&th),
            "clean close-mic takes must stay within speech-safe 0.52..=0.56 (got th={th:.3}, pos_med={pos_med:.3}, peak_neg={peak_neg:.3})"
        );
        assert!(
            (RPW_SPEECH_SAFE_AVG_THRESHOLD_FLOOR..=0.48).contains(&avg_th),
            "expected calibrated avg_th in 0.38..=0.48, got {avg_th:.3}"
        );

        rpw.threshold = Some(th);
        rpw.avg_threshold = Some(avg_th);
        let mut spotter = RustpotterSpotter::new(RustpotterSpotterConfig::default());
        spotter.add_slot(vec![rpw]).unwrap();

        // Far-field replay: -18 dB attenuation + room reverb + 5% speech-rate warp.
        let far_field = apply_far_field_degradation(&take1, -18.0, 1.05);
        let mut stream = vec![0i16; 16_000];
        stream.extend_from_slice(&far_field);
        stream.extend(std::iter::repeat_n(0i16, 24_000));
        let hit = stream
            .chunks(320)
            .find_map(|c| spotter.feed_i16(c))
            .expect("attenuated (-18 dB) + reverb + speed-warped far-field replay must detect");
        assert!(hit.score >= hit.threshold);

        // Multi-condition synthetic kitchen negative clip must yield ZERO false positives.
        spotter.reset();
        let fp = neg.chunks(320).find_map(|c| spotter.feed_i16(c));
        assert!(
            fp.is_none(),
            "synthetic kitchen negative clip produced false positive: {fp:?} (th={th:.3}, peak_neg={peak_neg:.3})"
        );
    }

    #[test]
    fn real_speech_fixture_far_field_recall_and_negative_rejection() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let train_paths = [
            root.join("fixtures/nabu/okay_nabu_lessac_plain.wav"),
            root.join("fixtures/nabu/okay_nabu_lessac_fast.wav"),
            root.join("fixtures/nabu/okay_nabu_lessac_comma.wav"),
            root.join("fixtures/nabu/okay_nabu_lessac_slow.wav"),
        ];
        let test_path = root.join("fixtures/nabu/okay_nabu_lessac_comma_slow.wav");
        if !train_paths.iter().all(|p| p.is_file()) || !test_path.is_file() {
            return;
        }
        let trim_speech = |raw: &[i16]| -> Vec<i16> {
            let floor = crate::enroll::estimate_ambient_floor_dbfs(&raw[..raw.len().min(3200)]);
            crate::enroll::trim_and_validate_take(raw, floor, None)
                .map(|v| v.pcm)
                .unwrap_or_else(|_| raw.to_vec())
        };
        let takes: Vec<Vec<i16>> = train_paths
            .iter()
            .map(|p| trim_speech(&crate::wav::read_16k(p, Some(0)).unwrap()))
            .collect();
        let slices: Vec<&[i16]> = takes.iter().map(Vec::as_slice).collect();
        let (rpw, th, pos_med, peak_neg) =
            crate::enroll::build_calibrated_cluster("okay_nabu", &slices).unwrap();
        assert!(
            (RPW_SPEECH_SAFE_THRESHOLD_FLOOR..=0.56).contains(&th),
            "real speech calibration must enforce speech-safe 0.52..=0.56 (th={th:.3}, pos_med={pos_med:.3}, peak_neg={peak_neg:.3})"
        );

        let mut spotter = RustpotterSpotter::new(RustpotterSpotterConfig::default());
        spotter.add_slot(vec![rpw]).unwrap();

        // Held-out take degraded to far-field (-18 dB + early reflections).
        let held_out = crate::wav::read_16k(&test_path, Some(0)).unwrap();
        let far_field = apply_far_field_degradation(&held_out, -18.0, 1.0);
        let mut stream = vec![0i16; 16_000];
        stream.extend_from_slice(&far_field);
        stream.extend(std::iter::repeat_n(0i16, 24_000));
        let hit = stream
            .chunks(320)
            .find_map(|c| spotter.feed_i16(c));
        let near = spotter.take_near();
        let hit = hit.unwrap_or_else(|| {
            panic!(
                "held-out far-field real speech utterance must detect (th={th:.3}, pos_med={pos_med:.3}, peak_neg={peak_neg:.3}, near={near:?})"
            )
        });
        assert!(hit.score >= hit.threshold);

        // Zero false positives across synthetic kitchen negative clip and real speech negatives.
        spotter.reset();
        let neg = crate::enroll::synthetic_kitchen_negative_pcm();
        assert!(
            neg.chunks(320).find_map(|c| spotter.feed_i16(c)).is_none(),
            "synthetic kitchen negative clip triggered false positive on real speech model"
        );
        for neg_name in ["fuori1.wav", "fuori2.wav", "fuori3.wav", "ora.wav"] {
            let p = root.join("fixtures/negatives").join(neg_name);
            if !p.is_file() {
                continue;
            }
            spotter.reset();
            let mut neg_audio = vec![0i16; 8_000];
            neg_audio.extend_from_slice(&crate::wav::read_16k(&p, Some(0)).unwrap());
            neg_audio.extend(std::iter::repeat_n(0i16, 16_000));
            let fp = neg_audio.chunks(320).find_map(|c| spotter.feed_i16(c));
            assert!(fp.is_none(), "real negative {neg_name} triggered FP: {fp:?}");
        }
    }

    #[test]
    fn centroid_does_not_inflate_weak_unified_matches_over_threshold() {
        // Construct a synthetic cluster where smoothed `avg` scores high (`> 0.70`) while
        // individual takes (`unified`) sit below `th` — mirroring kitchen chatter where
        // `0.55*avg + 0.45*unified` previously boosted weak `0.42..0.48` matches over threshold.
        let dim = 16usize;
        let frames = 24usize;
        let make_pattern = |phase_shift: f32| -> Vec<Vec<f32>> {
            let mut m: Vec<Vec<f32>> = (0..frames)
                .map(|t| {
                    (0..dim)
                        .map(|j| (t as f32 * 0.31 + j as f32 * 0.73 + phase_shift).sin())
                        .collect()
                })
                .collect();
            normalize_nested_in_place(&mut m);
            m
        };
        let avg = make_pattern(0.0);
        let probe = make_pattern(0.08);
        let mut shifted_take: Vec<Vec<f32>> = (0..frames)
            .map(|t| {
                (0..dim)
                    .map(|j| {
                        let a = (t as f32 * 0.31 + j as f32 * 0.73).sin();
                        let ortho = (t as f32 * 1.13 - j as f32 * 1.91).cos();
                        0.45 * a + 0.89 * ortho
                    })
                    .collect()
            })
            .collect();
        normalize_nested_in_place(&mut shifted_take);

        let mut samples_features = HashMap::new();
        samples_features.insert("take_1.wav".into(), shifted_take.clone());
        samples_features.insert("take_2.wav".into(), shifted_take.clone());
        samples_features.insert("take_3.wav".into(), shifted_take.clone());
        let rpw = WakewordRef {
            name: "centroid_test".into(),
            avg_features: Some(avg),
            samples_features,
            threshold: None,
            avg_threshold: Some(0.42),
            rms_level: 0.1,
            mfcc_size: dim as u16,
        };
        let cluster = CompiledCluster::from_ref(&rpw);
        let ring: VecDeque<Vec<f32>> = probe.into();
        let mut scratch = RollingDtwScratch::new(frames + 4, dim);
        let mut buf = Vec::with_capacity(4);
        let (unified, avg_score) = cluster
            .raw_score(
                &ring,
                dim,
                RPW_DEFAULT_BAND_SIZE,
                RPW_DEFAULT_SCORE_REF,
                ScoreMode::P75,
                &mut scratch,
                &mut buf,
            )
            .unwrap();
        assert!(
            avg_score > unified + 0.05,
            "expected centroid avg_score ({avg_score:.3}) > unified ({unified:.3})"
        );

        // Case 1: `th` sits > 0.025 above `unified` (or `unified < 0.495`) -> MUST NOT hit even
        // when `avg_score` is high!
        let mut c = cluster;
        c.threshold = Some((unified + 0.03).max(RPW_SPEECH_SAFE_THRESHOLD_FLOOR).min(0.90));
        let detail = c.score_detail(
            &ring,
            dim,
            0.42,
            RPW_SPEECH_SAFE_THRESHOLD_FLOOR,
            0.0,
            RPW_DEFAULT_BAND_SIZE,
            RPW_DEFAULT_SCORE_REF,
            ScoreMode::P75,
            &mut scratch,
            &mut buf,
        );
        assert!(
            !matches!(detail, ClusterScoreDetail::Hit { .. }),
            "high avg_score ({avg_score:.3}) must NEVER boost weak unified ({unified:.3}) > 0.025 below th into a Hit"
        );

        // Case 2: `unified >= th` and `avg_score >= avg_th` -> clean Hit reporting tightened effective score.
        let expected_effective = unified.max(0.18 * avg_score + 0.82 * unified);
        c.threshold = Some((unified - 0.01).max(0.25));
        match c.score_detail(
            &ring,
            dim,
            0.42,
            RPW_SPEECH_SAFE_THRESHOLD_FLOOR,
            0.0,
            RPW_DEFAULT_BAND_SIZE,
            RPW_DEFAULT_SCORE_REF,
            ScoreMode::P75,
            &mut scratch,
            &mut buf,
        ) {
            ClusterScoreDetail::Hit { score, .. } => {
                assert!(
                    (score - expected_effective).abs() < 1e-5,
                    "score={score} expected={expected_effective}"
                );
            }
            _ => panic!("expected Hit when unified >= th and avg_score >= avg_th"),
        }
    }
}
