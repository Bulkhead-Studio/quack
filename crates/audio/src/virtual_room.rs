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
/// Maximum causal lag (in 16 kHz samples, 20 ms) searched when aligning AEC3 output to near-end
/// speech in [`double_talk_correlation_and_retention`].
const DOUBLE_TALK_MAX_LAG_SAMPLES: usize = 320;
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
}
