// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Deterministic 16 kHz virtual acoustic room DSP simulator and acoustic echo metrics.
//!
//! Models the physical speaker-to-microphone acoustic loop for offline `0 dB` voice and AEC3
//! evaluation without emitting physical sound:
//!
//! ```text
//! y(n) = N(x(n - D)) * h(n) + s(n) + v(n)
//! ```
//!
//! where:
//! - `x(n - D)` is the far-end playback delayed by bulk ALSA + acoustic latency `D` (`delay_ms`),
//! - `N(x) = coupling_gain * tanh(drive * x) / tanh(drive)` models micro-speaker soft-clipping
//!   saturation (reducing smoothly to `coupling_gain * x` when `drive <= 1e-4`),
//! - `h(n)` is an energy-normalized (`||h||_2 == 1.0`) deterministic Room Impulse Response (RIR)
//!   composed of the direct chassis path, sparse early reflections, and a seeded velvet-noise
//!   exponentially decaying reverberation tail matching `rt60_ms`,
//! - `s(n)` is optional near-end human speech (double-talk), and
//! - `v(n)` is seeded ambient room / DMIC noise at `noise_dbfs`.

use crate::apm::{FIR3_TAPS, FIR3_TAPS_LEN};
use crate::{CAPTURE_RATE, OUTPUT_CHANNELS};
use serde::{Deserialize, Serialize};
use std::f32::consts::PI;

/// Maximum supported bulk delay offset in milliseconds.
pub const MAX_DELAY_MS: u32 = 1_000;
/// Maximum supported reverberation time (`RT60`) in milliseconds.
pub const MAX_RT60_MS: u32 = 2_000;
/// Maximum causal lag (in 16 kHz samples, 25 ms) searched when aligning AEC3 output to near-end
/// speech in [`double_talk_correlation_and_retention`].
const DOUBLE_TALK_MAX_LAG_SAMPLES: usize = 400;
/// Velvet-noise late reverb grid spacing in 16 kHz samples (6 samples = 0.375 ms, ~2667 pulses/s).
const VELVET_GRID_SAMPLES: usize = 6;
/// `ln(1000)` so `exp(-LN_1000 * t / rt60)` decays by exactly `-60 dB` at `t = rt60`.
const LN_1000: f32 = 6.907_755_4;

/// Converts decibels (amplitude ratio) to a linear gain factor (`10^(db / 20)`).
#[inline]
pub fn db_to_linear(db: f32) -> f32 {
    10.0f32.powf(db / 20.0)
}

/// Acoustic room and micro-speaker profile for [`VirtualAcousticRoom`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VirtualRoomProfile {
    /// Linear speaker-to-microphone coupling gain (e.g. `db_to_linear(-10.0) ≈ 0.3162`).
    pub coupling_gain: f32,
    /// Soft-clipping nonlinearity drive in `coupling_gain * tanh(drive * x) / tanh(drive)`.
    /// Values `<= 1e-4` produce an exact linear response `coupling_gain * x`.
    pub nonlinear_drive: f32,
    /// Bulk ALSA + acoustic propagation delay in milliseconds (`0..=500`).
    pub delay_ms: u32,
    /// Reverberation time (`RT60`, `-60 dB` decay) in milliseconds (`0` = anechoic direct tap).
    pub rt60_ms: u32,
    /// Direct-to-reverberant energy ratio in dB (`10 * log10(E_direct / E_reflections)`).
    pub direct_to_reverb_db: f32,
    /// Ambient room / DMIC noise floor in dBFS (`<= -119.0` disables noise completely).
    pub noise_dbfs: f32,
    /// Deterministic PRNG seed for both RIR synthesis and ambient room noise.
    pub seed: u64,
}

impl VirtualRoomProfile {
    /// Clean linear acoustic room baseline (`-10 dB` coupling, `0.0` drive, `60 ms` delay,
    /// `250 ms` RT60, `-65 dBFS` quiet noise floor).
    pub fn linear_clean() -> Self {
        Self {
            coupling_gain: db_to_linear(-10.0),
            nonlinear_drive: 0.0,
            delay_ms: 60,
            rt60_ms: 250,
            direct_to_reverb_db: 3.0,
            noise_dbfs: -65.0,
            seed: 0x5155_4143_4B01,
        }
    }

    /// ThinkSmart View at ~75% speaker volume in a typical furnished living room / bedroom:
    /// `-10 dB` acoustic coupling, noticeable micro-speaker soft-clipping THD (`drive = 1.8`,
    /// ~10% THD at `-2.5 dBFS` peak), `70 ms` round-trip ALSA+acoustic bulk delay, `250 ms` RT60.
    pub fn thinksmart_75pct() -> Self {
        Self {
            coupling_gain: db_to_linear(-10.0),
            nonlinear_drive: 1.8,
            delay_ms: 70,
            rt60_ms: 250,
            direct_to_reverb_db: 2.5,
            noise_dbfs: -55.0,
            seed: 0x5155_4143_4B75,
        }
    }

    /// Harder ThinkSmart View 75% volume preset for a reverberant kitchen / hard-surface room:
    /// `-10 dB` coupling, `drive = 1.8`, `70 ms` bulk delay, `500 ms` RT60, `0 dB` direct-to-reverb.
    pub fn thinksmart_75pct_reverberant() -> Self {
        Self {
            coupling_gain: db_to_linear(-10.0),
            nonlinear_drive: 1.8,
            delay_ms: 70,
            rt60_ms: 500,
            direct_to_reverb_db: 0.0,
            noise_dbfs: -55.0,
            seed: 0x5155_4143_4B50,
        }
    }

    fn sanitized(mut self) -> Self {
        if !self.coupling_gain.is_finite() || self.coupling_gain < 0.0 {
            self.coupling_gain = db_to_linear(-10.0);
        }
        if !self.nonlinear_drive.is_finite() || self.nonlinear_drive < 0.0 {
            self.nonlinear_drive = 0.0;
        }
        self.delay_ms = self.delay_ms.min(MAX_DELAY_MS);
        self.rt60_ms = self.rt60_ms.min(MAX_RT60_MS);
        if !self.direct_to_reverb_db.is_finite() {
            self.direct_to_reverb_db = 2.5;
        }
        self.direct_to_reverb_db = self.direct_to_reverb_db.clamp(-20.0, 40.0);
        if !self.noise_dbfs.is_finite() {
            self.noise_dbfs = -120.0;
        }
        self.noise_dbfs = self.noise_dbfs.clamp(-120.0, -10.0);
        if self.seed == 0 {
            self.seed = 0x9E37_79B9_7F4A_7C15;
        }
        self
    }
}

impl Default for VirtualRoomProfile {
    fn default() -> Self {
        Self::thinksmart_75pct()
    }
}

/// Deterministic xorshift64 PRNG with quasi-Gaussian helper (zero external crates).
#[derive(Debug, Clone)]
struct Rng64 {
    state: u64,
}

impl Rng64 {
    fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 {
                0x9E37_79B9_7F4A_7C15
            } else {
                seed
            },
        }
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    /// Uniform in `[0.0, 1.0)`.
    #[inline]
    fn next_f32(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / ((1u32 << 24) as f32)
    }

    /// Zero-mean, unit-variance quasi-Gaussian draw (sum of 4 uniforms scaled by `sqrt(3)`).
    #[inline]
    fn next_unit_normal(&mut self) -> f32 {
        let mut sum = 0.0f32;
        for _ in 0..4 {
            sum += self.next_f32() - 0.5;
        }
        sum * 1.732_050_8
    }
}

/// Stateful 48 kHz interleaved stereo (or mono) to 16 kHz mono anti-aliased 3:1 FIR downmixer.
///
/// Reuses the exact 63-tap Kaiser-windowed linear-phase kernel (`fc = 7.7 kHz @ 48 kHz`) from
/// [`crate::Decimator48To16`] so simulated room echo and the production AEC3 reference path share
/// identical passband and group-delay characteristics.
#[derive(Debug, Clone)]
pub struct Downmixer48To16 {
    ring: [f32; FIR3_TAPS_LEN],
    pos: usize,
    phase: usize,
}

impl Default for Downmixer48To16 {
    fn default() -> Self {
        Self::new()
    }
}

impl Downmixer48To16 {
    pub fn new() -> Self {
        Self {
            ring: [0.0; FIR3_TAPS_LEN],
            pos: 0,
            phase: 0,
        }
    }

    pub fn reset(&mut self) {
        self.ring.fill(0.0);
        self.pos = 0;
        self.phase = 0;
    }

    /// Downmixes interleaved 48 kHz `i16` frames (`channels = 1` or `2`) and appends 16 kHz mono
    /// `i16` samples to `out`.
    pub fn push_interleaved(&mut self, interleaved_48k: &[i16], channels: usize, out: &mut Vec<i16>) {
        let ch = channels.max(1);
        for frame in interleaved_48k.chunks_exact(ch) {
            let mono = if ch >= 2 {
                let mut sum = 0.0f32;
                for &s in frame {
                    sum += s as f32;
                }
                sum / (ch as f32 * 32768.0)
            } else {
                frame[0] as f32 / 32768.0
            };
            self.ring[self.pos] = mono;
            self.pos = (self.pos + 1) % FIR3_TAPS_LEN;
            self.phase += 1;
            if self.phase == 3 {
                self.phase = 0;
                let mut acc = 0.0f32;
                for (k, &w) in FIR3_TAPS.iter().enumerate() {
                    acc += self.ring[(self.pos + k) % FIR3_TAPS_LEN] * w;
                }
                out.push(f32_to_i16(acc));
            }
        }
    }

    /// Convenience wrapper for interleaved 48 kHz stereo (`MixBus`) frames returning a newly
    /// allocated 16 kHz mono `Vec<i16>`.
    pub fn process_stereo(&mut self, interleaved_48k_stereo: &[i16]) -> Vec<i16> {
        let mut out = Vec::with_capacity(
            interleaved_48k_stereo.len() / (OUTPUT_CHANNELS as usize * 3) + 1,
        );
        self.push_interleaved(interleaved_48k_stereo, OUTPUT_CHANNELS as usize, &mut out);
        out
    }
}

/// Stateless helper to downmix an interleaved 48 kHz stereo `MixBus` buffer into 16 kHz mono.
pub fn downmix_48k_stereo_to_16k_mono(interleaved_48k_stereo: &[i16]) -> Vec<i16> {
    let mut dm = Downmixer48To16::new();
    dm.process_stereo(interleaved_48k_stereo)
}

/// Deterministic, real-time-capable 16 kHz virtual acoustic room simulator.
#[derive(Debug, Clone)]
pub struct VirtualAcousticRoom {
    profile: VirtualRoomProfile,
    delay_samples: usize,
    inv_tanh_drive: f32,
    noise_rms: f32,
    /// Full dense energy-normalized RIR (`||rir||_2 == 1.0`).
    rir: Vec<f32>,
    /// Compact non-zero `(lag_samples, weight)` taps for fast exact convolution.
    taps: Vec<(usize, f32)>,
    /// Power-of-two ring buffer holding post-nonlinearity far-end history `N(x)`.
    history: Vec<f32>,
    history_mask: usize,
    history_wr: usize,
    noise_rng: Rng64,
    noise_lp: f32,
    downmixer: Downmixer48To16,
    downmix_scratch: Vec<i16>,
}

impl VirtualAcousticRoom {
    /// Builds a deterministic room simulator from `profile`.
    pub fn new(profile: VirtualRoomProfile) -> Self {
        let profile = profile.sanitized();
        let delay_samples = (profile.delay_ms as usize * CAPTURE_RATE as usize) / 1000;
        let inv_tanh_drive = if profile.nonlinear_drive > 1e-4 {
            1.0 / profile.nonlinear_drive.tanh()
        } else {
            1.0
        };
        let noise_rms = if profile.noise_dbfs <= -119.0 {
            0.0
        } else {
            db_to_linear(profile.noise_dbfs)
        };
        let (rir, taps) = build_rir(&profile);
        let min_ring = delay_samples + rir.len() + 1;
        let ring_len = min_ring.next_power_of_two().max(64);
        Self {
            noise_rng: Rng64::new(profile.seed ^ 0xD1B5_4A32_D192_ED03),
            profile,
            delay_samples,
            inv_tanh_drive,
            noise_rms,
            rir,
            taps,
            history: vec![0.0; ring_len],
            history_mask: ring_len - 1,
            history_wr: 0,
            noise_lp: 0.0,
            downmixer: Downmixer48To16::new(),
            downmix_scratch: Vec::new(),
        }
    }

    pub fn profile(&self) -> &VirtualRoomProfile {
        &self.profile
    }

    /// Configured bulk delay in 16 kHz samples.
    pub fn delay_samples(&self) -> usize {
        self.delay_samples
    }

    /// Energy-normalized Room Impulse Response (`sum(h[k]^2) == 1.0`).
    pub fn rir(&self) -> &[f32] {
        &self.rir
    }

    /// Compact non-zero `(lag_samples, weight)` taps used during streaming convolution.
    pub fn rir_taps(&self) -> &[(usize, f32)] {
        &self.taps
    }

    /// Clears all delay/reverb/downmixer state and re-seeds the noise generator.
    pub fn reset(&mut self) {
        self.history.fill(0.0);
        self.history_wr = 0;
        self.noise_lp = 0.0;
        self.noise_rng = Rng64::new(self.profile.seed ^ 0xD1B5_4A32_D192_ED03);
        self.downmixer.reset();
        self.downmix_scratch.clear();
    }

    /// Applies the micro-speaker soft-clipping transfer curve
    /// `N(x) = coupling_gain * tanh(drive * x) / tanh(drive)` to normalized sample `x`.
    #[inline]
    pub fn apply_nonlinearity(&self, x: f32) -> f32 {
        if self.profile.nonlinear_drive > 1e-4 {
            self.profile.coupling_gain * (self.profile.nonlinear_drive * x).tanh() * self.inv_tanh_drive
        } else {
            self.profile.coupling_gain * x
        }
    }

    /// Processes one 16 kHz mono frame through bulk delay, speaker saturation, RIR convolution,
    /// near-end double-talk mixing, and ambient room noise.
    ///
    /// Either slice may be empty (e.g. `&[]` for echo-only or near-end-only); output length is
    /// `far_end_16k.len().max(near_end_16k.len())` with missing tail samples treated as `0`.
    pub fn process_frame(&mut self, far_end_16k: &[i16], near_end_16k: &[i16]) -> Vec<i16> {
        let len = far_end_16k.len().max(near_end_16k.len());
        let mut out = Vec::with_capacity(len);
        self.process_frame_into(far_end_16k, near_end_16k, &mut out);
        out
    }

    /// Zero-allocation variant of [`Self::process_frame`], clearing and filling `out`.
    pub fn process_frame_into(
        &mut self,
        far_end_16k: &[i16],
        near_end_16k: &[i16],
        out: &mut Vec<i16>,
    ) {
        let len = far_end_16k.len().max(near_end_16k.len());
        out.clear();
        out.reserve(len);

        let mask = self.history_mask;
        let bulk = self.delay_samples;
        for i in 0..len {
            let x = far_end_16k.get(i).copied().unwrap_or(0) as f32 / 32768.0;
            let u = self.apply_nonlinearity(x);
            self.history[self.history_wr] = u;

            let base = self.history_wr.wrapping_sub(bulk);
            let mut echo = 0.0f32;
            for &(lag, gain) in &self.taps {
                echo += self.history[base.wrapping_sub(lag) & mask] * gain;
            }
            self.history_wr = (self.history_wr + 1) & mask;

            let near = near_end_16k.get(i).copied().unwrap_or(0) as f32 / 32768.0;
            let noise = if self.noise_rms > 0.0 {
                // Mildly pink-tilted ambient noise + flat MEMS self-noise, normalized to noise_rms.
                let w = self.noise_rng.next_unit_normal();
                self.noise_lp += 0.25 * (w - self.noise_lp);
                // E[(0.7 * lp + 0.55 * w)^2] ≈ 0.49 * (1/7) + 0.3025 + cross ≈ 0.517 -> / 0.72.
                (0.70 * self.noise_lp + 0.55 * w) * (self.noise_rms / 0.72)
            } else {
                0.0
            };
            out.push(f32_to_i16(echo + near + noise));
        }
    }

    /// Convenience streaming entry point for 48 kHz interleaved stereo `MixBus` playback frames.
    ///
    /// Statefully downmixes `far_end_48k_stereo` to 16 kHz mono and runs [`Self::process_frame`].
    pub fn process_frame_48k_stereo(
        &mut self,
        far_end_48k_stereo: &[i16],
        near_end_16k: &[i16],
    ) -> Vec<i16> {
        self.downmix_scratch.clear();
        self.downmixer.push_interleaved(
            far_end_48k_stereo,
            OUTPUT_CHANNELS as usize,
            &mut self.downmix_scratch,
        );
        let far_16k = std::mem::take(&mut self.downmix_scratch);
        let out = self.process_frame(&far_16k, near_end_16k);
        self.downmix_scratch = far_16k;
        out
    }
}

fn build_rir(profile: &VirtualRoomProfile) -> (Vec<f32>, Vec<(usize, f32)>) {
    if profile.rt60_ms == 0 {
        return (vec![1.0], vec![(0, 1.0)]);
    }

    let fs = CAPTURE_RATE as f32;
    let rt60_s = (profile.rt60_ms.max(10) as f32) / 1000.0;
    let len = ((profile.rt60_ms.max(10) as usize * CAPTURE_RATE as usize) / 1000).max(16);
    let mut rir = vec![0.0f32; len];
    let mut rng = Rng64::new(profile.seed ^ 0xA2F1_55E3_9C4B_11D7);

    // 1. Sparse physically-motivated early reflections (tabletop bounce, walls, ceiling, floor).
    const EARLY_REFLECTIONS: &[(f32, f32)] = &[
        (2.2, 0.42),
        (4.8, -0.31),
        (8.5, 0.26),
        (13.2, -0.22),
        (18.7, 0.18),
        (24.5, -0.15),
        (31.0, 0.12),
    ];
    for &(delay_ms, amp) in EARLY_REFLECTIONS {
        let jitter = (rng.next_f32() - 0.5) * 0.4;
        let t_s = ((delay_ms + jitter).max(1.0)) / 1000.0;
        let idx = (t_s * fs).round() as usize;
        if idx >= 1 && idx < len {
            let decay = (-LN_1000 * t_s / rt60_s).exp();
            rir[idx] += amp * decay;
        }
    }

    // 2. Seeded velvet-noise diffuse reverberation tail decaying by -60 dB at t = rt60_s.
    let onset_start = ((12.0 / 1000.0) * fs) as usize;
    let onset_span = ((13.0 / 1000.0) * fs).max(1.0);
    let mut cell = onset_start.max(1);
    while cell < len {
        let span = VELVET_GRID_SAMPLES.min(len - cell);
        let offset = (rng.next_u64() as usize) % span;
        let idx = cell + offset;
        if idx >= 1 && idx < len {
            let t_s = idx as f32 / fs;
            let decay = (-LN_1000 * t_s / rt60_s).exp();
            let onset = ((idx.saturating_sub(onset_start)) as f32 / onset_span).clamp(0.0, 1.0);
            let sample = rng.next_unit_normal() * 0.18 * decay * onset;
            rir[idx] += sample;
        }
        cell += VELVET_GRID_SAMPLES;
    }

    // 3. Enforce configured direct-to-reverberant ratio (DRR) relative to direct tap h[0] = 1.0.
    let refl_energy: f64 = rir[1..].iter().map(|&v| (v as f64) * (v as f64)).sum();
    if refl_energy > 1e-12 {
        let target_refl_energy = 10.0f64.powf(-(profile.direct_to_reverb_db as f64) / 10.0);
        let scale = (target_refl_energy / refl_energy).sqrt() as f32;
        for v in &mut rir[1..] {
            *v *= scale;
        }
    }
    rir[0] = 1.0;

    // 4. Energy-normalize the complete RIR so ||h||_2 == 1.0 and coupling_gain is exact.
    let total_energy: f64 = rir.iter().map(|&v| (v as f64) * (v as f64)).sum();
    let norm = total_energy.sqrt().max(1e-12) as f32;
    for v in &mut rir {
        *v /= norm;
    }

    let taps: Vec<(usize, f32)> = rir
        .iter()
        .enumerate()
        .filter_map(|(i, &v)| (v.abs() > 1e-7).then_some((i, v)))
        .collect();
    (rir, taps)
}

#[inline]
fn f32_to_i16(x: f32) -> i16 {
    (x * 32768.0).round().clamp(-32768.0, 32767.0) as i16
}

/// Computes Echo Return Loss Enhancement (ERLE) in dB:
/// `10 * log10(sum(mic_echo_only^2) / sum(aec_out^2))`.
///
/// Callers should pass post-convergence slices (after skipping AEC3's initial adaptation window).
/// Returns `0.0` when `mic_echo_only` is empty or digital silence; caps at `120.0 dB` when
/// `aec_out` is exact digital silence.
pub fn erle_db(mic_echo_only: &[i16], aec_out: &[i16]) -> f32 {
    let n = mic_echo_only.len().min(aec_out.len());
    if n == 0 {
        return 0.0;
    }
    let in_energy: f64 = mic_echo_only[..n]
        .iter()
        .map(|&s| (s as f64) * (s as f64))
        .sum();
    if in_energy <= 1e-9 {
        return 0.0;
    }
    let out_energy: f64 = aec_out[..n]
        .iter()
        .map(|&s| (s as f64) * (s as f64))
        .sum();
    if out_energy <= 1e-9 {
        return 120.0;
    }
    (10.0 * (in_energy / out_energy).log10()).clamp(-120.0, 120.0) as f32
}

/// Measures near-end double-talk preservation as `(correlation, retention)`:
///
/// - `correlation` (`-1.0..=1.0`): peak normalized Pearson cross-correlation between `near_end`
///   and `aec_out` over a bounded causal processing-latency window (`0..=20 ms`, covering WebRTC
///   AEC3's filterbank latency). High correlation confirms residual echo is well below the
///   near-end voice.
/// - `retention`: least-squares amplitude projection `<near_end, aec_out_aligned> / ||near_end||^2`
///   at the best causal lag. Unlike raw RMS ratio, projection retention cannot be inflated by
///   uncorrelated residual echo and directly measures whether AEC3 preserved (`~0.6..1.0`) or
///   crushed (`~0.0`) the human speaker.
pub fn double_talk_correlation_and_retention(near_end: &[i16], aec_out: &[i16]) -> (f32, f32) {
    let n = near_end.len().min(aec_out.len());
    if n < 32 {
        return (0.0, 0.0);
    }
    let max_lag = DOUBLE_TALK_MAX_LAG_SAMPLES.min(n / 4);
    let cmp_len = n - max_lag;
    let s_slice = &near_end[..cmp_len];

    let s_mean = s_slice.iter().map(|&v| v as f64).sum::<f64>() / cmp_len as f64;
    let s_energy: f64 = s_slice
        .iter()
        .map(|&v| {
            let d = v as f64 - s_mean;
            d * d
        })
        .sum();
    if s_energy <= 1e-6 {
        return (0.0, 0.0);
    }

    let mut best_corr = f64::NEG_INFINITY;
    let mut best_retention = 0.0f64;

    for lag in 0..=max_lag {
        let e_slice = &aec_out[lag..lag + cmp_len];
        let e_mean = e_slice.iter().map(|&v| v as f64).sum::<f64>() / cmp_len as f64;
        let mut cross = 0.0f64;
        let mut e_energy = 0.0f64;
        for (&s, &e) in s_slice.iter().zip(e_slice.iter()) {
            let ds = s as f64 - s_mean;
            let de = e as f64 - e_mean;
            cross += ds * de;
            e_energy += de * de;
        }
        let denom = (s_energy * e_energy).sqrt();
        let corr = if denom > 1e-9 { cross / denom } else { 0.0 };
        if corr > best_corr {
            best_corr = corr;
            best_retention = cross / s_energy;
        }
    }

    if !best_corr.is_finite() {
        (0.0, 0.0)
    } else {
        (best_corr.clamp(-1.0, 1.0) as f32, best_retention as f32)
    }
}

/// Simple 2nd-order resonant bandpass biquad used by deterministic test waveform synthesizers.
#[derive(Debug, Clone, Copy)]
struct Resonator {
    b0: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Resonator {
    fn bandpass(fc_hz: f32, q: f32, fs_hz: f32) -> Self {
        let mut r = Self {
            b0: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            z1: 0.0,
            z2: 0.0,
        };
        r.retune(fc_hz, q, fs_hz);
        r
    }

    fn retune(&mut self, fc_hz: f32, q: f32, fs_hz: f32) {
        let w0 = 2.0 * PI * fc_hz.clamp(60.0, fs_hz * 0.45) / fs_hz;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * q.max(0.5));
        let a0 = 1.0 + alpha;
        // Constant-peak-gain bandpass (peak gain = 1.0 at fc).
        self.b0 = alpha / a0;
        self.b2 = -alpha / a0;
        self.a1 = (-2.0 * cos_w0) / a0;
        self.a2 = (1.0 - alpha) / a0;
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = -self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// Synthesizes deterministic, non-stationary speech-band audio (`150–3500 Hz`) at 16 kHz mono:
/// multi-formant harmonic voice excitation + consonant fricatives + syllabic amplitude envelope.
///
/// Different `seed` values produce uncorrelated speakers with distinct pitch contours, formant
/// trajectories, and syllable timing (ideal for far-end vs near-end double-talk testing).
pub fn synth_speech_band_16k(num_samples: usize, seed: u64, peak: f32) -> Vec<i16> {
    if num_samples == 0 {
        return Vec::new();
    }
    let fs = CAPTURE_RATE as f32;
    let mut rng = Rng64::new(seed ^ 0x5EED_5B01);
    let base_f0 = 125.0 + rng.next_f32() * 95.0; // 125..220 Hz
    let syll_rate = 3.2 + rng.next_f32() * 1.6; // 3.2..4.8 Hz syllables
    let phase_offset = rng.next_f32() * 2.0 * PI;

    let mut f1 = Resonator::bandpass(500.0, 5.0, fs);
    let mut f2 = Resonator::bandpass(1500.0, 6.5, fs);
    let mut f3 = Resonator::bandpass(2650.0, 7.5, fs);
    let mut fric = Resonator::bandpass(2900.0, 2.2, fs);

    // Deterministic vowel formant table (F1, F2, F3 in Hz).
    const VOWELS: &[(f32, f32, f32)] = &[
        (720.0, 1180.0, 2550.0),
        (420.0, 2150.0, 2900.0),
        (530.0, 1780.0, 2580.0),
        (360.0, 920.0, 2350.0),
        (610.0, 1450.0, 2720.0),
    ];

    let mut raw = Vec::with_capacity(num_samples);
    let mut glottal_phase = rng.next_f32();
    let mut prev_pulse = 0.0f32;
    let mut vowel_idx = (rng.next_u64() as usize) % VOWELS.len();
    let mut next_switch = 0usize;
    let mut max_abs = 0.0f32;

    for n in 0..num_samples {
        let t = n as f32 / fs;
        if n >= next_switch {
            vowel_idx = (vowel_idx + 1 + (rng.next_u64() as usize % (VOWELS.len() - 1))) % VOWELS.len();
            let (v1, v2, v3) = VOWELS[vowel_idx];
            f1.retune(v1 + (rng.next_f32() - 0.5) * 60.0, 5.0, fs);
            f2.retune(v2 + (rng.next_f32() - 0.5) * 120.0, 6.5, fs);
            f3.retune(v3 + (rng.next_f32() - 0.5) * 140.0, 7.5, fs);
            next_switch = n + 2_200 + (rng.next_u64() as usize % 2_000); // ~140..265 ms per syllable
        }

        // Smooth prosodic pitch inflection.
        let f0 = base_f0
            * (1.0
                + 0.14 * (2.0 * PI * 0.73 * t + phase_offset).sin()
                + 0.06 * (2.0 * PI * 1.91 * t).cos());
        glottal_phase += f0 / fs;
        if glottal_phase >= 1.0 {
            glottal_phase -= 1.0;
        }

        // Rich band-limited glottal sawtooth + breathy noise so harmonics span 150..3500 Hz.
        let saw = 2.0 * glottal_phase - 1.0;
        let glottal = 0.65 * saw + 0.35 * (saw - prev_pulse);
        prev_pulse = saw;
        let breath = rng.next_unit_normal() * 0.12;
        let excit = glottal + breath;

        // Formant bank + light fricative consonant bursts on syllable edges.
        let voiced = 0.95 * f1.process(excit) + 0.70 * f2.process(excit) + 0.45 * f3.process(excit);
        let syll_wave = (2.0 * PI * syll_rate * t + phase_offset).sin();
        let syll_env = (0.58 + 0.42 * syll_wave).clamp(0.08, 1.0).powf(0.85);
        let onset_burst = ((0.35 - syll_wave.abs()).max(0.0) / 0.35) * 0.30;
        let consonant = fric.process(rng.next_unit_normal()) * onset_burst;

        let y = voiced * syll_env + consonant;
        max_abs = max_abs.max(y.abs());
        raw.push(y);
    }

    let gain = if max_abs > 1e-6 {
        peak.clamp(0.0, 0.99) / max_abs
    } else {
        0.0
    };
    raw.into_iter().map(|y| f32_to_i16(y * gain)).collect()
}

/// Synthesizes deterministic broadband jet / sound-pack playback audio (`120–6500 Hz`) at 16 kHz:
/// shaped stochastic airflow noise + sweeping turbine harmonics + dynamic surge envelope.
pub fn synth_broadband_jet_16k(num_samples: usize, seed: u64, peak: f32) -> Vec<i16> {
    if num_samples == 0 {
        return Vec::new();
    }
    let fs = CAPTURE_RATE as f32;
    let mut rng = Rng64::new(seed ^ 0x4A45_5402);
    let mut hp_prev_x = 0.0f32;
    let mut hp_prev_y = 0.0f32;
    let mut lp1 = 0.0f32;
    let mut lp2 = 0.0f32;
    let mut rumble = 0.0f32;
    let mut turbine_phase = 0.0f32;
    let mut raw = Vec::with_capacity(num_samples);
    let mut max_abs = 0.0f32;

    for n in 0..num_samples {
        let t = n as f32 / fs;
        let white = rng.next_unit_normal();

        // 1-pole DC/sub-120 Hz block + 2-pole ~5.5 kHz air-flow shaping + low rumble layer.
        let hp = 0.955 * (hp_prev_y + white - hp_prev_x);
        hp_prev_x = white;
        hp_prev_y = hp;
        lp1 += 0.68 * (hp - lp1);
        lp2 += 0.68 * (lp1 - lp2);
        rumble += 0.09 * (hp - rumble);

        // Sweeping jet turbine harmonics.
        let freq = 420.0 + 110.0 * (2.0 * PI * 0.45 * t).sin();
        turbine_phase += 2.0 * PI * freq / fs;
        if turbine_phase > 2.0 * PI {
            turbine_phase -= 2.0 * PI;
        }
        let turbine = 0.16 * turbine_phase.sin()
            + 0.10 * (2.0 * turbine_phase).sin()
            + 0.06 * (3.0 * turbine_phase).sin();

        let swell = 0.72 + 0.28 * (2.0 * PI * 0.65 * t).sin();
        let y = (0.70 * lp2 + 0.55 * rumble + turbine) * swell;
        max_abs = max_abs.max(y.abs());
        raw.push(y);
    }

    let gain = if max_abs > 1e-6 {
        peak.clamp(0.0, 0.99) / max_abs
    } else {
        0.0
    };
    raw.into_iter().map(|y| f32_to_i16(y * gain)).collect()
}

/// Deterministic 2-channel 16 kHz kitchen spatial acoustic simulator for Lenovo ThinkSmart View
/// (`d = 0.14 m`, `c = 343 m/s`).
///
/// Generates physically faithful stereo DMIC pairs (`DMIC1` = Left, `DMIC2` = Right) with:
/// - Exact fractional-sample plane-wave propagation `τ(θ) = (d * sin(θ) / c) * 16_000`,
/// - Directional stationary kitchen appliances (e.g. range hood at `-55°`),
/// - 3D isotropic diffuse noise & `RT60` velvet-noise reverberation matching `sinc(2πfd/c)`,
/// - Asymmetric Portrait-mode internal `TAS5782M` speaker echo paths for `AEC3-First` validation.
#[derive(Debug, Clone)]
pub struct VirtualSpatialKitchen {
    pub mic_spacing_m: f32,
    pub speed_of_sound_mps: f32,
}

impl Default for VirtualSpatialKitchen {
    fn default() -> Self {
        Self::thinksmart_kitchen()
    }
}

impl VirtualSpatialKitchen {
    /// Default Lenovo ThinkSmart View kitchen geometry (`d = 0.14 m`, `c = 343 m/s`).
    pub fn thinksmart_kitchen() -> Self {
        Self {
            mic_spacing_m: crate::spatial::DEFAULT_MIC_SPACING_M,
            speed_of_sound_mps: 343.0,
        }
    }

    /// Exact physical inter-mic TDOA in 16 kHz samples for arrival azimuth `azimuth_deg`
    /// (`-90°..=+90°`; positive means `DMIC2` lags `DMIC1`).
    pub fn tdoa_samples_for_deg(&self, azimuth_deg: f32) -> f32 {
        let rad = azimuth_deg.clamp(-90.0, 90.0).to_radians();
        (self.mic_spacing_m * rad.sin() / self.speed_of_sound_mps) * (CAPTURE_RATE as f32)
    }

    /// Fractional-sample sinc delay of a normalized float signal (`delay > 0` delays output).
    pub fn delay_fractional(sig: &[f32], delay_samples: f32) -> Vec<f32> {
        let n = sig.len();
        let mut out = vec![0.0f32; n];
        let half = 6isize;
        for (i, dst) in out.iter_mut().enumerate() {
            let pos = i as f32 - delay_samples;
            if pos < -0.5 || pos >= n as f32 {
                continue;
            }
            let base = pos.floor() as isize;
            let frac = pos - base as f32;
            if frac.abs() < 1e-6 {
                if base >= 0 && (base as usize) < n {
                    *dst = sig[base as usize];
                }
                continue;
            }
            let mut acc = 0.0f32;
            for k in -half..=half {
                let idx = base + k;
                if idx >= 0 && (idx as usize) < n {
                    let x = frac - k as f32;
                    let sinc = if x.abs() < 1e-6 {
                        1.0
                    } else {
                        (PI * x).sin() / (PI * x)
                    };
                    let win = 0.5 + 0.5 * (PI * x / (half as f32 + 1.0)).cos();
                    acc += sig[idx as usize] * sinc * win;
                }
            }
            *dst = acc;
        }
        out
    }

    /// Projects a mono 16 kHz source to stereo `(left, right)` normalized floats at `azimuth_deg`.
    pub fn place_point_source(&self, mono: &[f32], azimuth_deg: f32) -> (Vec<f32>, Vec<f32>) {
        let tau = self.tdoa_samples_for_deg(azimuth_deg);
        let right = Self::delay_fractional(mono, tau);
        (mono.to_vec(), right)
    }

    /// Generates a physically faithful 3D isotropic diffuse broadband noise field (sum of 16
    /// uniformly distributed spherical plane waves obeying `Gamma_n(f) = sinc(2π f d / c)`),
    /// normalized so each channel has RMS `target_rms`.
    pub fn synth_diffuse_noise(
        &self,
        num_samples: usize,
        seed: u64,
        target_rms: f32,
    ) -> (Vec<f32>, Vec<f32>) {
        const NUM_WAVES: usize = 16;
        let tau_max =
            (self.mic_spacing_m / self.speed_of_sound_mps) * (CAPTURE_RATE as f32);
        let mut left = vec![0.0f32; num_samples];
        let mut right = vec![0.0f32; num_samples];
        let mut rng = Rng64::new(seed ^ 0xD1FF_05E1);

        for m in 0..NUM_WAVES {
            // Uniformly spaced cos(theta) in (-1, +1) -> exact 3D isotropic sphere quadrature.
            let u = (2.0 * (m as f32) + 1.0) / (NUM_WAVES as f32) - 1.0;
            let tau = tau_max * u;
            let mut lp = 0.0f32;
            let mut wave = Vec::with_capacity(num_samples);
            for _ in 0..num_samples {
                let w = rng.next_unit_normal();
                lp += 0.35 * (w - lp);
                wave.push(0.55 * lp + 0.65 * w);
            }
            let delayed = Self::delay_fractional(&wave, tau);
            for i in 0..num_samples {
                left[i] += wave[i];
                right[i] += delayed[i];
            }
        }
        let rms = (left.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>()
            / num_samples.max(1) as f64)
            .sqrt() as f32;
        if rms > 1e-9 {
            let g = target_rms / rms;
            for i in 0..num_samples {
                left[i] *= g;
                right[i] *= g;
            }
        }
        (left, right)
    }

    /// Convolves a mono talker through a stereo reverberant tiled-kitchen RIR (`rt60_ms`,
    /// `direct_to_reverb_db`) where the direct wave arrives at `azimuth_deg` and reflections
    /// arrive isotropically around the 3D sphere (matching `Gamma_n(f) = sinc(2π f d / c)`).
    ///
    /// Returns `(left_reverb, right_reverb, direct_left_ref)`.
    pub fn render_reverberant_source(
        &self,
        mono: &[f32],
        azimuth_deg: f32,
        rt60_ms: u32,
        direct_to_reverb_db: f32,
        seed: u64,
    ) -> (Vec<f32>, Vec<f32>, Vec<f32>) {
        let n = mono.len();
        let (dir_l, dir_r) = self.place_point_source(mono, azimuth_deg);

        // Build stereo velvet-noise reverberant reflections arriving from isotropic 3D directions.
        let fs = CAPTURE_RATE as f32;
        let rt60_s = (rt60_ms.max(40) as f32) / 1000.0;
        let rir_len = ((rt60_ms.max(40) as usize * CAPTURE_RATE as usize) / 1000).min(12_000);
        let tau_max =
            (self.mic_spacing_m / self.speed_of_sound_mps) * (CAPTURE_RATE as f32);
        let mut rng = Rng64::new(seed ^ 0x5245_5632);

        // 16 isotropic reflection buckets, each with its own independent velvet-noise tap stream.
        const DIRS: usize = 16;
        let mut rev_l = vec![0.0f32; n];
        let mut rev_r = vec![0.0f32; n];
        let mut dir_taps: Vec<Vec<(usize, f32)>> = vec![Vec::new(); DIRS];

        let start_tap = ((8.0 / 1000.0) * fs) as usize; // >= 8 ms after direct sound
        let grid = 12usize;
        let mut cell = start_tap;
        let mut raw_refl_energy = 0.0f64;
        while cell < rir_len {
            let span = grid.min(rir_len - cell);
            let idx = cell + (rng.next_u64() as usize % span);
            let t_s = idx as f32 / fs;
            let decay = (-LN_1000 * t_s / rt60_s).exp();
            let amp = rng.next_unit_normal() * decay;
            let d_idx = (rng.next_u64() as usize) % DIRS;
            dir_taps[d_idx].push((idx, amp));
            raw_refl_energy += (amp as f64) * (amp as f64);
            cell += grid;
        }

        let target_refl_energy = 10.0f64.powf(-(direct_to_reverb_db as f64) / 10.0);
        let scale = if raw_refl_energy > 1e-12 {
            (target_refl_energy / raw_refl_energy).sqrt() as f32
        } else {
            0.0
        };

        for (d_idx, taps) in dir_taps.iter().enumerate() {
            if taps.is_empty() {
                continue;
            }
            let u = (2.0 * (d_idx as f32) + 1.0) / (DIRS as f32) - 1.0;
            let tau = tau_max * u;
            let mut bucket = vec![0.0f32; n];
            for &(lag, amp) in taps {
                let g = amp * scale;
                for i in lag..n {
                    bucket[i] += mono[i - lag] * g;
                }
            }
            let bucket_r = Self::delay_fractional(&bucket, tau);
            for i in 0..n {
                rev_l[i] += bucket[i];
                rev_r[i] += bucket_r[i];
            }
        }

        // Normalize total RIR energy (direct=1.0 + reverb=target_refl_energy) for stable levels.
        let norm = (1.0 + target_refl_energy).sqrt() as f32;
        let mut out_l = vec![0.0f32; n];
        let mut out_r = vec![0.0f32; n];
        let mut direct_ref = vec![0.0f32; n];
        for i in 0..n {
            direct_ref[i] = dir_l[i] / norm;
            out_l[i] = (dir_l[i] + rev_l[i]) / norm;
            out_r[i] = (dir_r[i] + rev_r[i]) / norm;
        }
        (out_l, out_r, direct_ref)
    }

    /// Synthesizes stationary kitchen range-hood broadband airflow noise with gentle motor hum.
    pub fn synth_range_hood(&self, num_samples: usize, seed: u64, target_rms: f32) -> Vec<f32> {
        let mut rng = Rng64::new(seed ^ 0x484F_4F44);
        let mut hp_x = 0.0f32;
        let mut hp_y = 0.0f32;
        let mut lp1 = 0.0f32;
        let mut lp2 = 0.0f32;
        let mut out = Vec::with_capacity(num_samples);
        let fs = CAPTURE_RATE as f32;
        for i in 0..num_samples {
            let t = i as f32 / fs;
            let w = rng.next_unit_normal();
            // High-pass ~100 Hz + smooth fan turbulence spectrum up to ~5 kHz + subtle 120/240 Hz hum.
            let hp = 0.96 * (hp_y + w - hp_x);
            hp_x = w;
            hp_y = hp;
            lp1 += 0.55 * (hp - lp1);
            lp2 += 0.55 * (lp1 - lp2);
            let hum = 0.06 * (2.0 * PI * 120.0 * t).sin() + 0.04 * (2.0 * PI * 240.0 * t).sin();
            out.push(lp2 + 0.35 * hp + hum);
        }
        let rms = (out.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>()
            / num_samples.max(1) as f64)
            .sqrt() as f32;
        if rms > 1e-9 {
            let g = target_rms / rms;
            for x in &mut out {
                *x *= g;
            }
        }
        out
    }

    /// Renders asymmetric Portrait-mode ThinkSmart View internal speaker echo (`TAS5782M`):
    /// `DMIC1` sits closer to the speaker pedestal (`-10.0 dB` calibrated `thinksmart_75pct`
    /// coupling, `68 ms` delay), while `DMIC2` sits at the top edge (`-13.5 dB` coupling,
    /// `68 ms` + `+6.5` sample physical chassis lag).
    pub fn render_asymmetric_speaker_echo(
        &self,
        far_end_16k: &[i16],
        rt60_ms: u32,
        seed: u64,
    ) -> (Vec<f32>, Vec<f32>) {
        let prof_l = VirtualRoomProfile {
            coupling_gain: db_to_linear(-10.0),
            nonlinear_drive: 1.8,
            delay_ms: 68,
            rt60_ms,
            direct_to_reverb_db: 2.5,
            noise_dbfs: -120.0,
            seed: seed ^ 0x1111_0001,
        };
        let prof_r = VirtualRoomProfile {
            coupling_gain: db_to_linear(-13.5),
            nonlinear_drive: 1.8,
            delay_ms: 68,
            rt60_ms,
            direct_to_reverb_db: 2.5,
            noise_dbfs: -120.0,
            seed: seed ^ 0x2222_0002,
        };
        let mut room_l = VirtualAcousticRoom::new(prof_l);
        let mut room_r = VirtualAcousticRoom::new(prof_r);
        let echo_l_i16 = room_l.process_frame(far_end_16k, &[]);
        let echo_r_raw: Vec<f32> = room_r
            .process_frame(far_end_16k, &[])
            .into_iter()
            .map(|s| s as f32 / 32768.0)
            .collect();
        // Additional +6.5-sample (~0.41 ms) physical spacing lag from bottom speaker to top DMIC2.
        let echo_r = Self::delay_fractional(&echo_r_raw, 6.5);
        let echo_l = echo_l_i16.into_iter().map(|s| s as f32 / 32768.0).collect();
        (echo_l, echo_r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FRAME_SAMPLES;

    #[test]
    fn rir_is_energy_normalized_deterministic_and_decays_to_rt60() {
        for profile in [
            VirtualRoomProfile::linear_clean(),
            VirtualRoomProfile::thinksmart_75pct(),
            VirtualRoomProfile::thinksmart_75pct_reverberant(),
        ] {
            let room_a = VirtualAcousticRoom::new(profile.clone());
            let room_b = VirtualAcousticRoom::new(profile.clone());
            assert_eq!(room_a.rir(), room_b.rir(), "RIR must be bit-deterministic");

            let rir = room_a.rir();
            let energy: f64 = rir.iter().map(|&h| (h as f64) * (h as f64)).sum();
            assert!(
                (energy - 1.0).abs() < 1e-4,
                "RIR must be unit-energy normalized, got {energy}"
            );

            // Tail energy near RT60 must be deeply decayed compared to the direct impulse.
            let tail_start = (rir.len() * 9) / 10;
            let tail_peak = rir[tail_start..]
                .iter()
                .map(|v| v.abs())
                .fold(0.0f32, f32::max);
            let direct = rir[0].abs();
            let decay_db = 20.0 * (tail_peak / direct.max(1e-9)).log10();
            assert!(
                decay_db < -40.0,
                "expected deep RT60 tail decay (<-40 dB vs direct), got {decay_db:.1} dB for rt60={} ms",
                profile.rt60_ms
            );
        }
    }

    #[test]
    fn bulk_delay_shifts_impulse_by_exact_sample_offset() {
        let profile = VirtualRoomProfile {
            coupling_gain: 0.5,
            nonlinear_drive: 0.0,
            delay_ms: 70,
            rt60_ms: 0,
            direct_to_reverb_db: 10.0,
            noise_dbfs: -120.0,
            seed: 7,
        };
        let mut room = VirtualAcousticRoom::new(profile);
        assert_eq!(room.delay_samples(), 1120);

        let mut far = vec![0i16; 1600];
        far[10] = 20_000;
        let mic = room.process_frame(&far, &[]);
        assert_eq!(mic.len(), 1600);
        // Impulse at index 10 + 1120 delay = index 1130 with 0.5 coupling -> 10_000.
        assert_eq!(mic[1130], 10_000);
        assert!(
            mic[..1130].iter().all(|&s| s == 0) && mic[1131..].iter().all(|&s| s == 0),
            "anechoic noiseless impulse must appear only at exact delayed sample"
        );
    }

    #[test]
    fn thinksmart_nonlinearity_introduces_measurable_soft_clipping_thd() {
        let room = VirtualAcousticRoom::new(VirtualRoomProfile::thinksmart_75pct());
        let linear = VirtualAcousticRoom::new(VirtualRoomProfile::linear_clean());

        // Endpoint check: |N(±1.0)| == coupling_gain.
        assert!(
            (room.apply_nonlinearity(1.0) - room.profile().coupling_gain).abs() < 1e-5,
            "normalized tanh curve must map 1.0 -> coupling_gain"
        );
        assert!(
            (linear.apply_nonlinearity(0.5) - linear.profile().coupling_gain * 0.5).abs() < 1e-6,
            "linear preset must have exact linear gain"
        );

        // Measure 3rd + 5th harmonic THD on a 1 kHz sine at 75% peak amplitude (0.75).
        let n = 1600usize; // exact integer cycles of 1000 Hz at 16 kHz (100 cycles)
        let mut fund_re = 0.0f64;
        let mut fund_im = 0.0f64;
        let mut h3_re = 0.0f64;
        let mut h3_im = 0.0f64;
        let mut h5_re = 0.0f64;
        let mut h5_im = 0.0f64;
        for i in 0..n {
            let theta = 2.0 * std::f64::consts::PI * 1000.0 * i as f64 / CAPTURE_RATE as f64;
            let x = (0.75 * theta.sin()) as f32;
            let y = room.apply_nonlinearity(x) as f64;
            fund_re += y * theta.cos();
            fund_im += y * theta.sin();
            h3_re += y * (3.0 * theta).cos();
            h3_im += y * (3.0 * theta).sin();
            h5_re += y * (5.0 * theta).cos();
            h5_im += y * (5.0 * theta).sin();
        }
        let fund = fund_re.hypot(fund_im);
        let h3 = h3_re.hypot(h3_im);
        let h5 = h5_re.hypot(h5_im);
        let thd_pct = 100.0 * h3.hypot(h5) / fund;
        assert!(
            (5.0..=15.0).contains(&thd_pct),
            "expected realistic micro-speaker 5..15% THD at 75% peak, got {thd_pct:.2}%"
        );
    }

    #[test]
    fn downmix_48k_stereo_preserves_speech_and_rejects_aliasing() {
        // 1 kHz stereo tone at 48 kHz should pass cleanly; 11 kHz should be strongly attenuated.
        let mut tone_1k = Vec::with_capacity(4800 * 2);
        let mut tone_11k = Vec::with_capacity(4800 * 2);
        for i in 0..4800 {
            let t = i as f32 / 48_000.0;
            let s1 = ((2.0 * PI * 1_000.0 * t).sin() * 16_000.0) as i16;
            let s11 = ((2.0 * PI * 11_000.0 * t).sin() * 16_000.0) as i16;
            tone_1k.push(s1);
            tone_1k.push(s1);
            tone_11k.push(s11);
            tone_11k.push(s11);
        }
        let out_1k = downmix_48k_stereo_to_16k_mono(&tone_1k);
        let out_11k = downmix_48k_stereo_to_16k_mono(&tone_11k);
        assert_eq!(out_1k.len(), 1600);
        assert_eq!(out_11k.len(), 1600);

        let rms = |xs: &[i16]| -> f32 {
            let e: f64 = xs.iter().map(|&v| (v as f64) * (v as f64)).sum();
            (e / xs.len() as f64).sqrt() as f32
        };
        let pass_rms = rms(&out_1k[100..1500]);
        let stop_rms = rms(&out_11k[100..1500]);
        let rej_db = 20.0 * (pass_rms / stop_rms.max(1.0)).log10();
        assert!(pass_rms > 9_000.0, "1 kHz passband too weak: {pass_rms}");
        assert!(
            rej_db > 25.0,
            "expected > 25 dB anti-alias rejection at 11 kHz, got {rej_db:.1} dB"
        );
    }

    #[test]
    fn streaming_frame_processing_matches_whole_buffer_and_metrics_are_exact() {
        let speech = synth_speech_band_16k(FRAME_SAMPLES * 20, 42, 0.75);
        let jet = synth_broadband_jet_16k(FRAME_SAMPLES * 20, 99, 0.75);

        let mut room_chunked = VirtualAcousticRoom::new(VirtualRoomProfile::thinksmart_75pct());
        let mut room_whole = VirtualAcousticRoom::new(VirtualRoomProfile::thinksmart_75pct());

        let whole = room_whole.process_frame(&speech, &jet);
        let mut chunked = Vec::with_capacity(whole.len());
        for (f, n) in speech.chunks_exact(FRAME_SAMPLES).zip(jet.chunks_exact(FRAME_SAMPLES)) {
            chunked.extend(room_chunked.process_frame(f, n));
        }
        assert_eq!(
            chunked, whole,
            "20 ms frame-by-frame streaming must match single-shot processing bit-for-bit"
        );

        // ERLE sanity: 10x amplitude reduction = +20 dB.
        let atten_10x: Vec<i16> = speech.iter().map(|&s| s / 10).collect();
        let erle = erle_db(&speech, &atten_10x);
        assert!(
            (erle - 20.0).abs() < 0.2,
            "expected ~20 dB ERLE for 10x reduction, got {erle:.2} dB"
        );

        // Double-talk correlation & retention sanity: 64-sample delayed 0.8x near-end speech.
        let mut delayed_80pct = vec![0i16; 64];
        delayed_80pct.extend(speech[..speech.len() - 64].iter().map(|&s| (s as f32 * 0.8) as i16));
        let (corr, retention) = double_talk_correlation_and_retention(&speech, &delayed_80pct);
        assert!(corr > 0.99, "expected >0.99 lag-aligned correlation, got {corr}");
        assert!(
            (retention - 0.8).abs() < 0.02,
            "expected ~0.80 retention, got {retention}"
        );
    }

    fn i16_slice_from_f32(xs: &[f32]) -> Vec<i16> {
        xs.iter().map(|&x| f32_to_i16(x)).collect()
    }

    fn rms_f32(xs: &[f32]) -> f32 {
        (xs.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>() / xs.len().max(1) as f64).sqrt()
            as f32
    }

    /// Computes lag-aligned signal-to-distortion/noise ratio (dB) of `est` relative to `clean_ref`
    /// by finding the causal lag maximizing correlation (within `0..=320` samples) and projecting
    /// `est` onto `clean_ref` (scale-invariant SIR/SNR in dB: `10 log10(r^2 / (1 - r^2))`).
    fn aligned_snr_db(clean_ref: &[i16], est: &[i16]) -> (f32, f32, f32) {
        let (corr, ret) = double_talk_correlation_and_retention(clean_ref, est);
        let r2 = (corr as f64 * corr as f64).clamp(0.0, 0.999_999);
        let snr = 10.0 * (r2 / (1.0 - r2)).log10();
        (snr as f32, corr, ret)
    }

    #[test]
    fn kitchen_gate_1_clean_and_off_axis_speech_distortionless_and_snr_gain() {
        use crate::spatial::{DualMicSpatialProcessor, SpatialConfig};

        let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
        let total = CAPTURE_RATE as usize * 2; // 2.0 s
        let speech_i16 = synth_speech_band_16k(total, 0x1001, 0.55);
        let speech: Vec<f32> = speech_i16.iter().map(|&s| s as f32 / 32768.0).collect();
        let speech_rms = rms_f32(&speech);

        for angle_deg in [-75.0f32, -45.0, 0.0, 25.0, 50.0, 80.0] {
            let (src_l, src_r) = kitchen.place_point_source(&speech, angle_deg);

            // 1a. Clean speech across 0..80 deg must remain distortionless (near_corr >= 0.90).
            let mut proc_clean = DualMicSpatialProcessor::with_config(SpatialConfig::default());
            let clean_l = i16_slice_from_f32(&src_l);
            let clean_r = i16_slice_from_f32(&src_r);
            let mut out_clean = vec![0i16; total];
            for start in (0..total).step_by(FRAME_SAMPLES) {
                proc_clean.process_stereo_16k_into(
                    &clean_l[start..start + FRAME_SAMPLES],
                    &clean_r[start..start + FRAME_SAMPLES],
                    true,
                    false,
                    &mut out_clean[start..start + FRAME_SAMPLES],
                );
            }
            let eval = CAPTURE_RATE as usize / 2;
            let (clean_corr, clean_ret) =
                double_talk_correlation_and_retention(&speech_i16[eval..], &out_clean[eval..]);
            assert!(
                clean_corr >= 0.90,
                "angle={angle_deg}° clean speech must be distortionless (near_corr >= 0.90), got corr={clean_corr:.3} ret={clean_ret:.3}"
            );

            // 1b. Speech + uncorrelated sensor noise (+3 dB per mic): spatial output must beat
            // single-mic Left by >= +2.2 dB across every arrival angle.
            let mut rng = Rng64::new(0x1100 ^ (angle_deg.to_bits() as u64));
            let noise_rms = speech_rms / db_to_linear(3.0);
            let mut noisy_l = Vec::with_capacity(total);
            let mut noisy_r = Vec::with_capacity(total);
            for i in 0..total {
                noisy_l.push(f32_to_i16(src_l[i] + rng.next_unit_normal() * noise_rms));
                noisy_r.push(f32_to_i16(src_r[i] + rng.next_unit_normal() * noise_rms));
            }

            let mut proc_noisy = DualMicSpatialProcessor::with_config(SpatialConfig::default());
            let mut out_noisy = vec![0i16; total];
            for start in (0..total).step_by(FRAME_SAMPLES) {
                proc_noisy.process_stereo_16k_into(
                    &noisy_l[start..start + FRAME_SAMPLES],
                    &noisy_r[start..start + FRAME_SAMPLES],
                    true,
                    false,
                    &mut out_noisy[start..start + FRAME_SAMPLES],
                );
            }
            let (snr_left, _, _) = aligned_snr_db(&speech_i16[eval..], &noisy_l[eval..]);
            let (snr_out, corr_out, _) = aligned_snr_db(&speech_i16[eval..], &out_noisy[eval..]);
            let gain = snr_out - snr_left;
            eprintln!(
                "Kitchen Gate 1 [angle={angle_deg:5.1}°]: clean_corr={clean_corr:.3}, \
                 left_snr={snr_left:.2} dB, spatial_snr={snr_out:.2} dB, gain=+{gain:.2} dB, \
                 tdoa={:.2} (true={:.2})",
                proc_noisy.last_lag_samples(),
                kitchen.tdoa_samples_for_deg(angle_deg)
            );
            assert!(
                gain >= 2.2,
                "angle={angle_deg}°: expected spatial SNR gain >= +2.2 dB over Left, got +{gain:.2} dB (corr={corr_out:.3})"
            );
        }
    }

    #[test]
    fn kitchen_gate_2_directional_range_hood_mvdr_and_80ms_rollback() {
        use crate::spatial::{DualMicSpatialProcessor, SpatialConfig};

        let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
        let idle_len = (CAPTURE_RATE as usize * 12) / 10; // 1.2 s hood-only idle
        let speech_len = (CAPTURE_RATE as usize * 20) / 10; // 2.0 s talker
        let total = idle_len + speech_len;

        let talker_raw = synth_speech_band_16k(speech_len, 0x2002, 0.45);
        let mut talker_full = vec![0.0f32; total];
        for (dst, &s) in talker_full[idle_len..].iter_mut().zip(talker_raw.iter()) {
            *dst = s as f32 / 32768.0;
        }
        let talker_rms = rms_f32(&talker_full[idle_len..]);
        let (talk_l, talk_r) = kitchen.place_point_source(&talker_full, 25.0);

        for input_snr_db in [0.0f32, -3.0] {
            let hood_rms = talker_rms / db_to_linear(input_snr_db);
            let hood = kitchen.synth_range_hood(total, 0x2003 ^ input_snr_db.to_bits() as u64, hood_rms);
            let (hood_l, hood_r) = kitchen.place_point_source(&hood, -55.0);
            // Tiny uncorrelated MEMS self-noise (-58 dBFS) for realism.
            let mut rng = Rng64::new(0x2004);
            let self_noise = db_to_linear(-58.0);
            let mut mic_l = Vec::with_capacity(total);
            let mut mic_r = Vec::with_capacity(total);
            for i in 0..total {
                mic_l.push(f32_to_i16(
                    talk_l[i] + hood_l[i] + rng.next_unit_normal() * self_noise,
                ));
                mic_r.push(f32_to_i16(
                    talk_r[i] + hood_r[i] + rng.next_unit_normal() * self_noise,
                ));
            }

            let run = |cfg: SpatialConfig, vad_delay_samples: usize, use_ext_vad: bool| {
                let mut proc = DualMicSpatialProcessor::with_config(cfg);
                let mut out = vec![0i16; total];
                for start in (0..total).step_by(FRAME_SAMPLES) {
                    let ext_speech = use_ext_vad && start >= idle_len + vad_delay_samples;
                    proc.process_stereo_16k_into(
                        &mic_l[start..start + FRAME_SAMPLES],
                        &mic_r[start..start + FRAME_SAMPLES],
                        ext_speech,
                        false,
                        &mut out[start..start + FRAME_SAMPLES],
                    );
                }
                (out, proc)
            };

            let (out_das, _) = run(SpatialConfig::das_only(), 0, true);
            let (out_mvdr_only, proc_mvdr_only) = run(SpatialConfig::mvdr_only(), 0, true);
            let (out_full, proc_full) = run(SpatialConfig::default(), 0, true);

            // Evaluate settled speech window [idle_len + 0.3s .. total - 0.1s].
            let e0 = idle_len + (CAPTURE_RATE as usize * 3) / 10;
            let e1 = total - CAPTURE_RATE as usize / 10;
            let ref_slice = &talker_raw[e0 - idle_len..e1 - idle_len];

            let (snr_das, corr_das, _) = aligned_snr_db(ref_slice, &out_das[e0..e1]);
            let (snr_mvdr, corr_mvdr, ret_mvdr) = aligned_snr_db(ref_slice, &out_mvdr_only[e0..e1]);
            let (snr_full, corr_full, ret_full) = aligned_snr_db(ref_slice, &out_full[e0..e1]);

            let mvdr_gain = snr_mvdr - snr_das;
            let full_gain = snr_full - snr_das;
            eprintln!(
                "Kitchen Gate 2 [hood -55°, talker +25°, in_snr={input_snr_db:+.0} dB]: \
                 DAS={snr_das:.2} dB (corr={corr_das:.3}), \
                 MVDR={snr_mvdr:.2} dB (+{mvdr_gain:.2} dB, corr={corr_mvdr:.3}, ret={ret_mvdr:.3}, tdoa={:.2}), \
                 MVDR+CDR={snr_full:.2} dB (+{full_gain:.2} dB, corr={corr_full:.3}, ret={ret_full:.3}, supp={:.1} dB)",
                proc_mvdr_only.last_lag_samples(),
                proc_full.telemetry().mvdr_suppression_db,
            );
            assert!(
                mvdr_gain >= 8.0,
                "in_snr={input_snr_db} dB: expected MVDR to beat DAS by >= +8.0 dB, got +{mvdr_gain:.2} dB"
            );
            assert!(
                full_gain >= 8.0,
                "in_snr={input_snr_db} dB: expected MVDR+CDR to beat DAS by >= +8.0 dB, got +{full_gain:.2} dB"
            );
            assert!(
                ret_mvdr >= 0.80 && ret_full >= 0.72,
                "in_snr={input_snr_db} dB: expected distortionless target retention without self-cancellation, got mvdr={ret_mvdr:.3} full={ret_full:.3}"
            );
            let true_talk_tau = kitchen.tdoa_samples_for_deg(25.0);
            assert!(
                (proc_mvdr_only.last_lag_samples() - true_talk_tau).abs() <= 0.8,
                "in_snr={input_snr_db} dB: DOA must lock onto talker ({true_talk_tau:.2}), not hood (-5.35), got {:.2}",
                proc_mvdr_only.last_lag_samples()
            );

            // Explicit 80 ms Pre-Onset Rollback proof on 0 dB case:
            // Delay external VAD by 60 ms (3 x 20 ms frames) with internal onset guard disabled so
            // 60 ms of talker onset genuinely leaks into noise_cov before external VAD fires!
            if input_snr_db == 0.0 {
                let mut cfg_delayed = SpatialConfig::mvdr_only();
                cfg_delayed.internal_onset_guard = false;
                let (out_delayed, proc_delayed) = run(cfg_delayed, FRAME_SAMPLES * 3, true);
                let (snr_delayed, corr_delayed, ret_delayed) =
                    aligned_snr_db(ref_slice, &out_delayed[e0..e1]);
                eprintln!(
                    "Kitchen Gate 2 [80ms rollback proof, 60ms delayed VAD]: rollbacks={}, \
                     snr={snr_delayed:.2} dB (oracle={snr_mvdr:.2} dB), corr={corr_delayed:.3}, ret={ret_delayed:.3}",
                    proc_delayed.rollback_count()
                );
                assert!(
                    proc_delayed.rollback_count() >= 1,
                    "expected 80 ms pre-onset rollback to trigger on delayed VAD speech onset"
                );
                assert!(
                    snr_delayed >= snr_mvdr - 1.0 && ret_delayed >= 0.80 && corr_delayed >= 0.85,
                    "80 ms rollback must prevent target self-cancellation from 60 ms pre-VAD onset: \
                     snr={snr_delayed:.2} vs oracle={snr_mvdr:.2}, corr={corr_delayed:.3}, ret={ret_delayed:.3}"
                );

                // Standalone caller proof (external_speech_active = false, internal guard active).
                let (out_standalone, proc_standalone) = run(SpatialConfig::default(), 0, false);
                let (snr_standalone, corr_standalone, ret_standalone) =
                    aligned_snr_db(ref_slice, &out_standalone[e0..e1]);
                let standalone_gain = snr_standalone - snr_das;
                eprintln!(
                    "Kitchen Gate 2 [standalone internal onset guard, ext_vad=false]: \
                     snr={snr_standalone:.2} dB (+{standalone_gain:.2} dB vs DAS), \
                     corr={corr_standalone:.3}, ret={ret_standalone:.3}, rollbacks={}",
                    proc_standalone.rollback_count()
                );
                assert!(
                    standalone_gain >= 8.0 && ret_standalone >= 0.72,
                    "standalone internal onset guard must still beat DAS by >= +8 dB without external VAD, got +{standalone_gain:.2} dB (ret={ret_standalone:.3})"
                );
            }
        }
    }

    #[test]
    fn kitchen_gate_3_reverberant_tiled_kitchen_cdr_beats_das_and_preserves_speech() {
        use crate::spatial::{DualMicSpatialProcessor, SpatialConfig};

        let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
        let idle_len = CAPTURE_RATE as usize; // 1.0 s diffuse noise idle
        let speech_len = CAPTURE_RATE as usize * 2; // 2.0 s speech
        let total = idle_len + speech_len;

        let talker_i16 = synth_speech_band_16k(speech_len, 0x3003, 0.55);
        let mut talker_full = vec![0.0f32; total];
        for (dst, &s) in talker_full[idle_len..].iter_mut().zip(talker_i16.iter()) {
            *dst = s as f32 / 32768.0;
        }
        // Tiled reverberant kitchen: RT60 = 500 ms, DRR = 0 dB + 3D isotropic diffuse noise (+2 dB SNR).
        let (rev_l, rev_r, direct_ref_f32) =
            kitchen.render_reverberant_source(&talker_full, 20.0, 500, 0.0, 0x3004);
        let direct_rms = rms_f32(&direct_ref_f32[idle_len..]);
        let (diff_l, diff_r) =
            kitchen.synth_diffuse_noise(total, 0x3005, direct_rms / db_to_linear(2.0));

        let mut mic_l = Vec::with_capacity(total);
        let mut mic_r = Vec::with_capacity(total);
        for i in 0..total {
            mic_l.push(f32_to_i16(rev_l[i] + diff_l[i]));
            mic_r.push(f32_to_i16(rev_r[i] + diff_r[i]));
        }
        let direct_ref_i16 = i16_slice_from_f32(&direct_ref_f32);

        let eval_cfg = |cfg: SpatialConfig| -> (f32, f32, f32, f32) {
            let mut proc = DualMicSpatialProcessor::with_config(cfg);
            let mut out = vec![0i16; total];
            for start in (0..total).step_by(FRAME_SAMPLES) {
                let ext_speech = start >= idle_len;
                proc.process_stereo_16k_into(
                    &mic_l[start..start + FRAME_SAMPLES],
                    &mic_r[start..start + FRAME_SAMPLES],
                    ext_speech,
                    false,
                    &mut out[start..start + FRAME_SAMPLES],
                );
            }
            let e0 = idle_len + (CAPTURE_RATE as usize * 2) / 10;
            let e1 = total - CAPTURE_RATE as usize / 10;
            let (snr, corr, ret) = aligned_snr_db(&direct_ref_i16[e0..e1], &out[e0..e1]);
            // Measure residual diffuse noise energy during idle tail [0.4s..0.95s] vs output speech energy.
            let idle_e: f64 = out[6400..15200]
                .iter()
                .map(|&s| (s as f64) * (s as f64))
                .sum::<f64>()
                / 8800.0;
            let sp_e: f64 = out[e0..e1]
                .iter()
                .map(|&s| (s as f64) * (s as f64))
                .sum::<f64>()
                / (e1 - e0) as f64;
            let seg_snr = 10.0 * ((sp_e - idle_e).max(1.0) / idle_e.max(1.0)).log10();
            (snr, corr, ret, seg_snr as f32)
        };

        let (das_snr, das_corr, das_ret, das_seg) = eval_cfg(SpatialConfig::das_only());
        eprintln!(
            "Kitchen Gate 3 [RT60=500ms + diffuse noise] DAS baseline: \
             corr_snr={das_snr:.2} dB, corr={das_corr:.3}, ret={das_ret:.3}, speech/idle_snr={das_seg:.2} dB"
        );

        // Empirical A/B sweep over ASR-safe CDR parameters.
        for &(g_min, mu) in &[
            (0.25f32, 0.85f32),
            (0.28, 0.85),
            (0.30, 0.85),
            (0.32, 0.85),
            (0.35, 0.85),
            (0.32, 1.10),
        ] {
            let mut cfg = SpatialConfig::default();
            cfg.cdr_g_min = g_min;
            cfg.cdr_mu = mu;
            let (s, c, r, seg) = eval_cfg(cfg);
            eprintln!(
                "  CDR A/B [g_min={g_min:.2}, mu={mu:.2}]: corr_snr={s:.2} dB (+{:.2}), \
                 speech/idle_snr={seg:.2} dB (+{:.2} dB vs DAS), corr={c:.3}, ret={r:.3}",
                s - das_snr,
                seg - das_seg
            );
        }

        let (prod_snr, prod_corr, prod_ret, prod_seg) = eval_cfg(SpatialConfig::default());
        let snr_gain = prod_seg - das_seg;
        eprintln!(
            "Kitchen Gate 3 [Production default]: speech/idle_snr gain=+{snr_gain:.2} dB, \
             corr_snr={prod_snr:.2} dB (+{:.2}), corr={prod_corr:.3}, ret={prod_ret:.3}",
            prod_snr - das_snr
        );
        assert!(
            snr_gain >= 3.0,
            "expected Schwarz-Kellermann CDR >= +3.0 dB diffuse SNR/DRR gain over DAS, got +{snr_gain:.2} dB"
        );
        assert!(
            prod_corr >= 0.72,
            "expected reverberant tiled-kitchen speech correlation >= 0.72, got {prod_corr:.3} (ret={prod_ret:.3})"
        );
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn kitchen_gate_4_asymmetric_speaker_aec3_first_double_talk_and_human_tdoa() {
        use crate::apm::{Aec3, AecRefBus, Decimator48To16};
        use crate::spatial::{DualMicSpatialProcessor, SpatialConfig};

        let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
        let total_16k = (CAPTURE_RATE as usize * 45) / 10; // 4.5 s
        let dt_start = (CAPTURE_RATE as usize * 25) / 10; // 2.5 s
        let erle_start = (CAPTURE_RATE as usize * 15) / 10; // 1.5 s
        let dt_len = total_16k - dt_start;

        // 1. Verify idle bypass (0% CPU when AecRefBus is inactive).
        let bus = AecRefBus::new(48_000);
        let mut aec_l = Aec3::new(CAPTURE_RATE).expect("init aec_l");
        let mut aec_r = Aec3::new(CAPTURE_RATE).expect("init aec_r");
        let mut idle_l = vec![123i16; FRAME_SAMPLES];
        let mut idle_r = vec![-456i16; FRAME_SAMPLES];
        let ran_idle =
            Aec3::process_stereo_if_active(&mut aec_l, &mut aec_r, &mut idle_l, &mut idle_r, &bus)
                .expect("idle stereo AEC3");
        assert!(!ran_idle, "stereo AEC3 must bypass at 0% CPU when bus is idle");
        assert_eq!(idle_l[0], 123);
        assert_eq!(idle_r[0], -456);

        // 2. Build 48 kHz far-end playback and feed the exact same decimated 16 kHz stream to both
        // AecRefBus and the virtual speaker (matching real hardware where MixBus drives both DAC
        // and AecRefBus identically, with matched 63-tap Kaiser decimation on DMIC1 & DMIC2).
        let far_seed_16k = synth_speech_band_16k(total_16k, 0xA210, 0.75);
        let mut far_48k_stereo = Vec::with_capacity(total_16k * 3 * 2);
        for i in 0..total_16k {
            let s0 = far_seed_16k[i] as f32;
            let s1 = far_seed_16k.get(i + 1).copied().unwrap_or(far_seed_16k[i]) as f32;
            for k in 0..3 {
                let frac = k as f32 / 3.0;
                let s = (s0 + frac * (s1 - s0)).round().clamp(-32768.0, 32767.0) as i16;
                far_48k_stereo.push(s);
                far_48k_stereo.push(s);
            }
        }
        let mut play_dec = Decimator48To16::new(48_000);
        let mut ref_dec_mirror = Decimator48To16::new(48_000);
        let mut far_16k = Vec::with_capacity(total_16k);
        ref_dec_mirror.push_interleaved_channel_i16(&far_48k_stereo, 2, 0, &mut far_16k);
        far_16k.truncate(total_16k);

        // Asymmetric Portrait ThinkSmart View internal speaker echo (L: -10 dB, R: -13.5 dB + 6.5 samp, 250 ms RT60).
        let (echo_l, echo_r) = kitchen.render_asymmetric_speaker_echo(&far_16k, 250, 0x4002);
        let echo_rms = rms_f32(&echo_l[dt_start..]);

        // Off-axis human barge-in from -45° (tau ≈ -4.62 samples — opposite to the +6.5 speaker!).
        let near_raw = synth_speech_band_16k(dt_len, 0xBEEF_9901, 0.75);
        let near_unit_rms = (near_raw
            .iter()
            .map(|&s| (s as f64 / 32768.0).powi(2))
            .sum::<f64>()
            / dt_len as f64)
            .sqrt() as f32;
        let near_scale = echo_rms / near_unit_rms.max(1e-6);
        let mut near_full = vec![0.0f32; total_16k];
        for (dst, &s) in near_full[dt_start..].iter_mut().zip(near_raw.iter()) {
            *dst = (s as f32 / 32768.0) * near_scale;
        }
        let (near_l, near_r) = kitchen.place_point_source(&near_full, -45.0);
        let near_ref_i16 = i16_slice_from_f32(&near_full);

        // Mild -58 dBFS ambient MEMS floor.
        let mut rng = Rng64::new(0x4004);
        let floor = db_to_linear(-58.0);
        let mut mic_l_all = Vec::with_capacity(total_16k);
        let mut mic_r_all = Vec::with_capacity(total_16k);
        for i in 0..total_16k {
            mic_l_all.push(f32_to_i16(
                echo_l[i] + near_l[i] + rng.next_unit_normal() * floor,
            ));
            mic_r_all.push(f32_to_i16(
                echo_r[i] + near_r[i] + rng.next_unit_normal() * floor,
            ));
        }
        let mic_echo_avg: Vec<i16> = mic_l_all
            .iter()
            .zip(mic_r_all.iter())
            .map(|(&l, &r)| ((l as i32 + r as i32) >> 1) as i16)
            .collect();

        // Run production AEC3-First pipeline:
        //   48k playback -> AecRefBus (popped ONCE) -> (aec_l, aec_r) -> DualMicSpatialProcessor.
        let mut spatial = DualMicSpatialProcessor::with_config(SpatialConfig::default());
        let mut aec_l_all = Vec::with_capacity(total_16k);
        let mut aec_r_all = Vec::with_capacity(total_16k);
        let mut out_all = Vec::with_capacity(total_16k);
        let mut dt_tdoas = Vec::new();
        let mut frame_l = [0i16; FRAME_SAMPLES];
        let mut frame_r = [0i16; FRAME_SAMPLES];
        let mut frame_out = [0i16; FRAME_SAMPLES];

        for (period, start) in (0..total_16k).step_by(FRAME_SAMPLES).enumerate() {
            let p48_start = period * (FRAME_SAMPLES * 3 * 2);
            let p48_end = p48_start + FRAME_SAMPLES * 3 * 2;
            bus.push_playback(
                &far_48k_stereo[p48_start..p48_end],
                2,
                true,
                Some(1920), // 40 ms ALSA playback hint (true acoustic delay is 68 ms)
                &mut play_dec,
            );
            frame_l.copy_from_slice(&mic_l_all[start..start + FRAME_SAMPLES]);
            frame_r.copy_from_slice(&mic_r_all[start..start + FRAME_SAMPLES]);

            let aec_active = Aec3::process_stereo_if_active(
                &mut aec_l,
                &mut aec_r,
                &mut frame_l,
                &mut frame_r,
                &bus,
            )
            .expect("stereo AEC3 active");
            assert!(aec_active);
            let _ = aec_l.aec_stats();
            let _ = aec_r.aec_stats();
            aec_l_all.extend_from_slice(&frame_l);
            aec_r_all.extend_from_slice(&frame_r);

            let ext_speech = start >= dt_start;
            spatial.process_stereo_16k_into(
                &frame_l,
                &frame_r,
                ext_speech,
                aec_active,
                &mut frame_out,
            );
            out_all.extend_from_slice(&frame_out);
            if start >= dt_start + CAPTURE_RATE as usize / 2 {
                dt_tdoas.push(spatial.last_lag_samples());
            }
        }

        let erle = erle_db(&mic_echo_avg[erle_start..dt_start], &out_all[erle_start..dt_start]);
        let (aec_l_corr, aec_l_ret) =
            double_talk_correlation_and_retention(&near_ref_i16[dt_start..], &aec_l_all[dt_start..]);
        let (aec_r_corr, aec_r_ret) =
            double_talk_correlation_and_retention(&near_ref_i16[dt_start..], &aec_r_all[dt_start..]);
        let (near_corr, near_ret) =
            double_talk_correlation_and_retention(&near_ref_i16[dt_start..], &out_all[dt_start..]);
        let mean_dt_tdoa = dt_tdoas.iter().sum::<f32>() / dt_tdoas.len().max(1) as f32;
        let true_human_tdoa = kitchen.tdoa_samples_for_deg(-45.0);
        let max_tdoa_jump = dt_tdoas
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0f32, f32::max);

        eprintln!(
            "Kitchen Gate 4 [AEC3-First asymmetric Portrait speaker + -45° human barge-in]: \
             ERLE={erle:.2} dB, aec_l=({aec_l_corr:.3},{aec_l_ret:.3},conv={},stats={:?}), \
             aec_r=({aec_r_corr:.3},{aec_r_ret:.3},conv={},stats={:?}), \
             spatial near_corr={near_corr:.3}, near_ret={near_ret:.3}, \
             human_tdoa={mean_dt_tdoa:.2} (true={true_human_tdoa:.2}, speaker=+6.50), \
             max_tdoa_jump={max_tdoa_jump:.2}",
            aec_l.is_converged(),
            aec_l.aec_stats(),
            aec_r.is_converged(),
            aec_r.aec_stats(),
        );
        assert!(
            erle >= 20.0,
            "expected AEC3-First pre-beamform ERLE >= 20.0 dB, got {erle:.2} dB"
        );
        assert!(
            near_corr >= 0.70,
            "expected AEC3-First double-talk near_corr >= 0.70, got {near_corr:.3} (ret={near_ret:.3})"
        );
        assert!(
            (mean_dt_tdoa - true_human_tdoa).abs() <= 1.2,
            "GCC-PHAT must track off-axis human talker ({true_human_tdoa:.2}), not asymmetric speaker (+6.50): got {mean_dt_tdoa:.2}"
        );
        assert!(
            max_tdoa_jump < 2.5,
            "expected smooth human TDOA tracking with zero lag-jump spikes, got max_jump={max_tdoa_jump:.2}"
        );

        // A/B comparison against legacy Beamform-Before-AEC3 (pure DAS before mono AEC3) on the
        // exact same asymmetric scene: confirms why AEC3-First is strictly superior (in
        // Beamform-First, the coherent internal speaker pulls GCC-PHAT to +6.5 samples during
        // playback, and steering shifts on barge-in).
        let bus_legacy = AecRefBus::new(48_000);
        let mut play_dec_legacy = Decimator48To16::new(48_000);
        let mut aec_legacy = Aec3::new(CAPTURE_RATE).expect("init legacy aec");
        let mut spatial_legacy = DualMicSpatialProcessor::with_config(SpatialConfig::das_only());
        let mut legacy_out = Vec::with_capacity(total_16k);
        let mut legacy_echo_tdoas = Vec::new();
        for (period, start) in (0..total_16k).step_by(FRAME_SAMPLES).enumerate() {
            let p48_start = period * (FRAME_SAMPLES * 3 * 2);
            let p48_end = p48_start + FRAME_SAMPLES * 3 * 2;
            bus_legacy.push_playback(
                &far_48k_stereo[p48_start..p48_end],
                2,
                true,
                Some(1920),
                &mut play_dec_legacy,
            );
            frame_l.copy_from_slice(&mic_l_all[start..start + FRAME_SAMPLES]);
            frame_r.copy_from_slice(&mic_r_all[start..start + FRAME_SAMPLES]);
            spatial_legacy.process_stereo_16k_into(
                &frame_l,
                &frame_r,
                start >= dt_start,
                false,
                &mut frame_out,
            );
            if start >= erle_start && start < dt_start {
                legacy_echo_tdoas.push(spatial_legacy.last_lag_samples());
            }
            aec_legacy
                .process_if_active(&mut frame_out, &bus_legacy)
                .expect("legacy aec");
            legacy_out.extend_from_slice(&frame_out);
        }
        let legacy_erle =
            erle_db(&mic_echo_avg[erle_start..dt_start], &legacy_out[erle_start..dt_start]);
        let (legacy_corr, legacy_ret) =
            double_talk_correlation_and_retention(&near_ref_i16[dt_start..], &legacy_out[dt_start..]);
        let legacy_echo_tdoa =
            legacy_echo_tdoas.iter().sum::<f32>() / legacy_echo_tdoas.len().max(1) as f32;
        eprintln!(
            "Kitchen Gate 4 [A/B Legacy Beamform-First (DAS before mono AEC3)]: ERLE={legacy_erle:.2} dB, \
             near_corr={legacy_corr:.3}, near_ret={legacy_ret:.3}, \
             playback_tdoa={legacy_echo_tdoa:+.2} (pulled onto +6.50 speaker!)"
        );
        assert!(
            near_corr > legacy_corr,
            "AEC3-First double-talk near_corr ({near_corr:.3}) must beat legacy Beamform-First ({legacy_corr:.3})"
        );
        assert!(
            legacy_echo_tdoa > 3.0,
            "negative control: legacy Beamform-First should get pulled onto the +6.5 internal speaker, got {legacy_echo_tdoa:.2}"
        );
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn kitchen_gate_4b_full_duplex_conversation_hood_plus_tts_plus_moving_talker() {
        use crate::apm::{Aec3, AecRefBus, Decimator48To16};
        use crate::spatial::{DualMicSpatialProcessor, SpatialConfig};

        if !Aec3::is_available() {
            return;
        }

        let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
        let sr = CAPTURE_RATE as usize;
        // Timeline (12.0 s total):
        //   0.0..1.5 s: idle roaring range hood (-55°) -> MVDR learns noise covariance
        //   1.5..4.0 s: Turn 1 conversation talker at -20° (0 dB vs hood)
        //   4.0..6.5 s: Talker walks across kitchen to +45° (65° arc / 6.85-samp swing, 0 dB vs hood)
        //   6.5..9.5 s: Gemini Live TTS plays loudly (+6.5 samp asymmetric Portrait speaker) + hood
        //   9.5..12.0 s: Human barges in from +25° over BOTH roaring hood AND loud Gemini TTS!
        let idle_end = sr * 3 / 2;
        let walk1_end = sr * 4;
        let walk2_end = sr * 13 / 2;
        let tts_only_end = sr * 19 / 2;
        let total = sr * 12;

        // 48 kHz -> 16 kHz matched Gemini Live TTS playback reference (active from 6.5 s onward).
        let tts_len = total - walk2_end;
        let far_raw = synth_speech_band_16k(tts_len, 0xA210, 0.75);
        let mut far_48k_stereo = vec![0i16; total * 3 * 2];
        for i in 0..tts_len {
            let s0 = far_raw[i] as f32;
            let s1 = far_raw[(i + 1).min(tts_len - 1)] as f32;
            let base = (walk2_end + i) * 3 * 2;
            for k in 0..3 {
                let frac = k as f32 / 3.0;
                let v = ((1.0 - frac) * s0 + frac * s1)
                    .round()
                    .clamp(i16::MIN as f32, i16::MAX as f32) as i16;
                far_48k_stereo[base + k * 2] = v;
                far_48k_stereo[base + k * 2 + 1] = v;
            }
        }
        let mut ref_dec = Decimator48To16::new(48_000);
        let mut far_16k = Vec::with_capacity(total);
        for chunk in far_48k_stereo.chunks_exact(FRAME_SAMPLES * 3 * 2) {
            ref_dec.push_interleaved_channel_i16(chunk, 2, 0, &mut far_16k);
        }
        assert_eq!(far_16k.len(), total);

        let (echo_l, echo_r) = kitchen.render_asymmetric_speaker_echo(&far_16k, 250, 0x4B_0002);
        let echo_rms = rms_f32(&echo_l[walk2_end..tts_only_end]);

        // Continuous roaring range hood at -55° (0 dB vs Turn 1/2 speech, ~-7 dB below close
        // chassis speaker echo) + human barge-in at 0 dB vs echo_l (matching Gate 4 double-talk).
        let speech_a_i16 = synth_speech_band_16k(walk1_end - idle_end, 0x4B_1001, 0.14);
        let speech_b_i16 = synth_speech_band_16k(walk2_end - walk1_end, 0x4B_2002, 0.14);
        let barge_raw = synth_speech_band_16k(total - tts_only_end, 0xBEEF_9901, 0.75);
        let speech_a: Vec<f32> = speech_a_i16.iter().map(|&s| s as f32 / 32768.0).collect();
        let speech_b: Vec<f32> = speech_b_i16.iter().map(|&s| s as f32 / 32768.0).collect();
        let barge_unit: Vec<f32> = barge_raw.iter().map(|&s| s as f32 / 32768.0).collect();
        let barge_scale = echo_rms / rms_f32(&barge_unit).max(1e-6);
        let barge_f32: Vec<f32> = barge_unit.iter().map(|&x| x * barge_scale).collect();
        let barge_speech = i16_slice_from_f32(&barge_f32);

        let speech_rms = rms_f32(&speech_a);
        let hood_mono = kitchen.synth_range_hood(total, 0x4B_9001, speech_rms);
        let (hood_l, hood_r) = kitchen.place_point_source(&hood_mono, -55.0);

        let mut near_l = vec![0.0f32; total];
        let mut near_r = vec![0.0f32; total];
        let mut near_ref = vec![0i16; total];
        let (sa_l, sa_r) = kitchen.place_point_source(&speech_a, -20.0);
        for i in 0..speech_a.len() {
            near_l[idle_end + i] = sa_l[i];
            near_r[idle_end + i] = sa_r[i];
            near_ref[idle_end + i] = speech_a_i16[i];
        }
        let (sb_l, sb_r) = kitchen.place_point_source(&speech_b, 45.0);
        for i in 0..speech_b.len() {
            near_l[walk1_end + i] = sb_l[i];
            near_r[walk1_end + i] = sb_r[i];
            near_ref[walk1_end + i] = speech_b_i16[i];
        }
        let (bi_l, bi_r) = kitchen.place_point_source(&barge_f32, 25.0);
        for i in 0..barge_f32.len() {
            near_l[tts_only_end + i] = bi_l[i];
            near_r[tts_only_end + i] = bi_r[i];
            near_ref[tts_only_end + i] = barge_speech[i];
        }

        let mut rng = Rng64::new(0x4B_F100);
        let floor = db_to_linear(-56.0);
        let mut mic_l = Vec::with_capacity(total);
        let mut mic_r = Vec::with_capacity(total);
        for i in 0..total {
            mic_l.push(f32_to_i16(
                hood_l[i] + near_l[i] + echo_l[i] + rng.next_unit_normal() * floor,
            ));
            mic_r.push(f32_to_i16(
                hood_r[i] + near_r[i] + echo_r[i] + rng.next_unit_normal() * floor,
            ));
        }

        let bus = AecRefBus::new(48_000);
        let mut play_dec = Decimator48To16::new(48_000);
        let mut aec_l = Aec3::new(CAPTURE_RATE).expect("init aec_l");
        let mut aec_r = Aec3::new(CAPTURE_RATE).expect("init aec_r");
        let mut spatial = DualMicSpatialProcessor::with_config(SpatialConfig::default());
        let mut das = DualMicSpatialProcessor::with_config(SpatialConfig {
            mvdr_enabled: false,
            cdr_enabled: false,
            ..SpatialConfig::default()
        });

        let mut aec_l_all = Vec::with_capacity(total);
        let mut out_all = Vec::with_capacity(total);
        let mut das_all = Vec::with_capacity(total);
        let mut tdoa_turn1 = Vec::new();
        let mut tdoa_turn2 = Vec::new();
        let mut tdoa_barge = Vec::new();
        let mut frame_l = [0i16; FRAME_SAMPLES];
        let mut frame_r = [0i16; FRAME_SAMPLES];
        let mut frame_out = [0i16; FRAME_SAMPLES];
        let mut frame_das = [0i16; FRAME_SAMPLES];

        for (period, start) in (0..total).step_by(FRAME_SAMPLES).enumerate() {
            let playing = start >= walk2_end;
            if playing {
                let p48_start = period * (FRAME_SAMPLES * 3 * 2);
                let p48_end = p48_start + FRAME_SAMPLES * 3 * 2;
                bus.push_playback(
                    &far_48k_stereo[p48_start..p48_end],
                    2,
                    true,
                    Some(1920),
                    &mut play_dec,
                );
            }
            frame_l.copy_from_slice(&mic_l[start..start + FRAME_SAMPLES]);
            frame_r.copy_from_slice(&mic_r[start..start + FRAME_SAMPLES]);
            let aec_active = Aec3::process_stereo_if_active(
                &mut aec_l,
                &mut aec_r,
                &mut frame_l,
                &mut frame_r,
                &bus,
            )
            .expect("stereo AEC3");
            aec_l_all.extend_from_slice(&frame_l);

            let ext_speech = (start >= idle_end && start < walk2_end) || start >= tts_only_end;
            spatial.process_stereo_16k_into(
                &frame_l,
                &frame_r,
                ext_speech,
                aec_active,
                &mut frame_out,
            );
            das.process_stereo_16k_into(
                &frame_l,
                &frame_r,
                ext_speech,
                aec_active,
                &mut frame_das,
            );
            out_all.extend_from_slice(&frame_out);
            das_all.extend_from_slice(&frame_das);

            if start >= idle_end + sr / 2 && start < walk1_end {
                tdoa_turn1.push(spatial.last_lag_samples());
            } else if start >= walk1_end + sr / 2 && start < walk2_end {
                tdoa_turn2.push(spatial.last_lag_samples());
            } else if start >= tts_only_end + sr / 2 {
                tdoa_barge.push(spatial.last_lag_samples());
            }
        }

        let (snr_das_1, _, _) = aligned_snr_db(&near_ref[idle_end..walk1_end], &das_all[idle_end..walk1_end]);
        let (snr_sp_1, corr_sp_1, _) =
            aligned_snr_db(&near_ref[idle_end..walk1_end], &out_all[idle_end..walk1_end]);
        let (snr_das_2, _, _) = aligned_snr_db(&near_ref[walk1_end..walk2_end], &das_all[walk1_end..walk2_end]);
        let (snr_sp_2, corr_sp_2, _) =
            aligned_snr_db(&near_ref[walk1_end..walk2_end], &out_all[walk1_end..walk2_end]);
        let (aec_l_barge_corr, aec_l_barge_ret) =
            double_talk_correlation_and_retention(&near_ref[tts_only_end..], &aec_l_all[tts_only_end..]);
        let erle_l =
            erle_db(&mic_l[walk2_end + sr..tts_only_end], &aec_l_all[walk2_end + sr..tts_only_end]);
        let (sp_barge_corr, sp_barge_ret) =
            double_talk_correlation_and_retention(&near_ref[tts_only_end..], &out_all[tts_only_end..]);

        let mean = |xs: &[f32]| xs.iter().sum::<f32>() / xs.len().max(1) as f32;
        let t1 = mean(&tdoa_turn1);
        let t2 = mean(&tdoa_turn2);
        let tb = mean(&tdoa_barge);
        let true_t1 = kitchen.tdoa_samples_for_deg(-20.0);
        let true_t2 = kitchen.tdoa_samples_for_deg(45.0);
        let true_tb = kitchen.tdoa_samples_for_deg(25.0);

        eprintln!(
            "Kitchen Gate 4b [Full-Duplex Moving Talker + Roaring Hood -55° + Loud TTS]: \
             turn1(-20°)={snr_sp_1:.2} dB (+{:.2} vs DAS, corr={corr_sp_1:.3}, tdoa={t1:.2}/{true_t1:.2}), \
             walk(+45°)={snr_sp_2:.2} dB (+{:.2} vs DAS, corr={corr_sp_2:.3}, tdoa={t2:.2}/{true_t2:.2}), \
             triple-threat barge(+25°): ERLE_L={erle_l:.2} dB, corr={sp_barge_corr:.3} (vs single-AEC3 {aec_l_barge_corr:.3}), \
             ret={sp_barge_ret:.3} (vs {aec_l_barge_ret:.3}), tdoa={tb:.2}/{true_tb:.2}",
            snr_sp_1 - snr_das_1,
            snr_sp_2 - snr_das_2,
        );

        assert!(
            snr_sp_1 - snr_das_1 >= 10.0 && corr_sp_1 >= 0.90 && (t1 - true_t1).abs() <= 1.0,
            "Turn 1 (-20° vs -55° hood): expected >= +10 dB over DAS, corr>=0.90 & TDOA near {true_t1:.2}, \
             got +{:.2} dB, corr={corr_sp_1:.3}, tdoa={t1:.2}",
            snr_sp_1 - snr_das_1
        );
        assert!(
            snr_sp_2 - snr_das_2 >= 10.0 && corr_sp_2 >= 0.90 && (t2 - true_t2).abs() <= 1.0,
            "Walked talker (+45° vs -55° hood): expected >= +10 dB over DAS, corr>=0.90 & TDOA near {true_t2:.2}, \
             got +{:.2} dB, corr={corr_sp_2:.3}, tdoa={t2:.2}",
            snr_sp_2 - snr_das_2
        );
        assert!(
            erle_l >= 18.0 && sp_barge_corr >= 0.65 && sp_barge_corr > aec_l_barge_corr + 0.04,
            "Triple-threat barge-in (hood + TTS + human) must maintain strong ERLE and beat single-mic AEC3: \
             erle_l={erle_l:.2} dB, sp_corr={sp_barge_corr:.3} vs aec_l={aec_l_barge_corr:.3}"
        );
        assert!(
            sp_barge_ret >= 0.35 && sp_barge_ret > aec_l_barge_ret,
            "Triple-threat barge-in must retain near-end speech better than single-mic AEC3: \
             sp_ret={sp_barge_ret:.3} vs aec_l={aec_l_barge_ret:.3}"
        );
        assert!(
            (tb - true_tb).abs() <= 1.0,
            "Triple-threat barge-in TDOA must stay on +25° human ({true_tb:.2}), not speaker (+6.50) or hood (-5.35): got {tb:.2}"
        );
    }

    #[test]
    fn kitchen_gate_6_latency_and_steady_state_throughput() {
        use crate::spatial::{DualMicSpatialProcessor, SPATIAL_LATENCY_SAMPLES, SPATIAL_SAMPLE_RATE};

        let mut proc = DualMicSpatialProcessor::new();
        let latency_ms =
            (proc.algorithmic_latency_samples() as f32 / SPATIAL_SAMPLE_RATE as f32) * 1000.0;
        assert_eq!(proc.algorithmic_latency_samples(), SPATIAL_LATENCY_SAMPLES);
        assert!(
            latency_ms <= 16.0,
            "algorithmic latency must be <= 16 ms, got {latency_ms:.2} ms"
        );

        let left = synth_speech_band_16k(FRAME_SAMPLES, 0x6001, 0.5);
        let right = synth_speech_band_16k(FRAME_SAMPLES, 0x6002, 0.5);
        let mut out = [0i16; FRAME_SAMPLES];
        let t0 = std::time::Instant::now();
        // Process 1.0 second (50 x 20 ms frames) using strictly stack-allocated slices.
        for _ in 0..50 {
            proc.process_stereo_16k_into(&left, &right, false, false, &mut out);
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "Kitchen Gate 6 [latency={latency_ms:.1} ms]: 1.0 s stereo STFT+MVDR+CDR in {elapsed_ms:.2} ms"
        );
        // Even in unoptimized debug builds, 1.0 s of audio should take well under 500 ms.
        assert!(
            elapsed_ms < 500.0,
            "spatial front-end too slow: 1.0 s took {elapsed_ms:.1} ms"
        );
    }
}
