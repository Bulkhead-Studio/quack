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
use crate::board_profile::{BoardAcousticProfile, SpeakerChannelCoupling};
use crate::{CAPTURE_RATE, Error, OUTPUT_CHANNELS};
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
    /// Bulk ALSA + acoustic propagation delay in milliseconds (`0..=1000`).
    pub delay_ms: u32,
    /// Reverberation time (`RT60`, `-60 dB` decay) in milliseconds (`0` = anechoic direct tap).
    pub rt60_ms: u32,
    /// Direct-to-reverberant energy ratio in dB (`10 * log10(E_direct / E_reflections)`).
    pub direct_to_reverb_db: f32,
    /// Ambient room / DMIC noise floor in dBFS (`<= -119.0` disables noise completely).
    pub noise_dbfs: f32,
    /// Deterministic PRNG seed for both RIR synthesis and ambient room noise.
    pub seed: u64,
    /// Optional measured speaker-to-microphone Hardware Transfer Function (`16 kHz` mono)
    /// loaded from `os/boards/<board>/htf.wav`. When present and non-empty, [`VirtualAcousticRoom`]
    /// convolves this energy-normalized measured impulse response instead of synthesizing a
    /// velvet-noise RIR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_htf: Option<Vec<f32>>,
}

impl VirtualRoomProfile {
    /// Loads a preset from `os/boards/<board>/acoustic-profile.json` (plus optional `htf.wav`).
    pub fn from_board(board: &str, preset: Option<&str>) -> Result<Self, Error> {
        BoardAcousticProfile::load_board(board)?.to_room_profile(preset)
    }

    /// Loads the active board preset resolved from `QUACK_BOARD_ACOUSTIC_PROFILE` / `QUACK_BOARD`
    /// (defaulting to `thinksmart-view`).
    pub fn from_env_or_default(preset: Option<&str>) -> Result<Self, Error> {
        BoardAcousticProfile::from_env_or_default()?.to_room_profile(preset)
    }

    /// Attaches a measured speaker-to-mic Hardware Transfer Function (`16 kHz` mono) to this profile.
    pub fn with_measured_htf(mut self, htf: Vec<f32>) -> Self {
        self.measured_htf = Some(htf);
        self
    }

    /// Clean linear CI/offline acoustic room baseline loaded from `os/boards/qemu-virt/acoustic-profile.json`.
    pub fn linear_clean() -> Self {
        BoardAcousticProfile::builtin("qemu-virt")
            .and_then(|b| b.to_room_profile(Some("linear_clean")))
            .expect("built-in qemu-virt acoustic-profile.json must be valid")
    }

    /// Reference ThinkSmart View living-room preset loaded from `os/boards/thinksmart-view/acoustic-profile.json`.
    pub fn thinksmart_75pct() -> Self {
        BoardAcousticProfile::builtin("thinksmart-view")
            .and_then(|b| b.to_room_profile(Some("living_room_75pct")))
            .expect("built-in thinksmart-view acoustic-profile.json must be valid")
    }

    /// Reference ThinkSmart View reverberant kitchen preset loaded from
    /// `os/boards/thinksmart-view/acoustic-profile.json`.
    pub fn thinksmart_75pct_reverberant() -> Self {
        BoardAcousticProfile::builtin("thinksmart-view")
            .and_then(|b| b.to_room_profile(Some("kitchen_reverberant_75pct")))
            .expect("built-in thinksmart-view acoustic-profile.json must be valid")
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
        if let Some(htf) = self.measured_htf.as_mut() {
            let max_len = (MAX_RT60_MS as usize * CAPTURE_RATE as usize) / 1000;
            if htf.len() > max_len {
                htf.truncate(max_len);
            }
            for v in htf.iter_mut() {
                if !v.is_finite() {
                    *v = 0.0;
                }
            }
            let energy: f64 = htf.iter().map(|&v| (v as f64) * (v as f64)).sum();
            if energy <= 1e-12 {
                self.measured_htf = None;
            }
        }
        self
    }
}

impl Default for VirtualRoomProfile {
    fn default() -> Self {
        Self::from_env_or_default(None).unwrap_or_else(|_| Self::thinksmart_75pct())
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
    /// Full dense energy-normalized RIR or measured HTF (`||rir||_2 == 1.0`).
    rir: Vec<f32>,
    /// Reversed `rir` for contiguous slice dot-product convolution on dense measured HTFs.
    rir_rev: Vec<f32>,
    /// Compact non-zero `(lag_samples, weight)` taps for fast sparse convolution.
    taps: Vec<(usize, f32)>,
    /// Whether dense slice convolution is faster than sparse tap indexing for this impulse.
    use_dense_conv: bool,
    /// Whether `rir` came from a measured board `htf.wav` rather than parametric synthesis.
    uses_measured_htf: bool,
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
    /// Builds a deterministic room simulator from `profile` (convolving `profile.measured_htf`
    /// when present, otherwise synthesizing the parametric velvet-noise RIR).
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
        let uses_measured_htf = profile.measured_htf.is_some();
        let (rir, taps) = build_rir(&profile);
        let use_dense_conv = rir.len() > 16 && taps.len() * 3 >= rir.len();
        let rir_rev = if use_dense_conv {
            rir.iter().copied().rev().collect()
        } else {
            Vec::new()
        };
        let min_ring = delay_samples + rir.len() + 1;
        let ring_len = min_ring.next_power_of_two().max(64);
        Self {
            noise_rng: Rng64::new(profile.seed ^ 0xD1B5_4A32_D192_ED03),
            profile,
            delay_samples,
            inv_tanh_drive,
            noise_rms,
            rir,
            rir_rev,
            taps,
            use_dense_conv,
            uses_measured_htf,
            history: vec![0.0; ring_len],
            history_mask: ring_len - 1,
            history_wr: 0,
            noise_lp: 0.0,
            downmixer: Downmixer48To16::new(),
            downmix_scratch: Vec::new(),
        }
    }

    /// Builds a room simulator directly from a loaded [`BoardAcousticProfile`] and optional preset.
    pub fn from_board_profile(
        board: &BoardAcousticProfile,
        preset: Option<&str>,
    ) -> Result<Self, Error> {
        Ok(Self::new(board.to_room_profile(preset)?))
    }

    /// Loads `os/boards/<board>/acoustic-profile.json` (plus optional `htf.wav`) and constructs a simulator.
    pub fn from_board(board: &str, preset: Option<&str>) -> Result<Self, Error> {
        Ok(Self::new(VirtualRoomProfile::from_board(board, preset)?))
    }

    /// Builds a simulator from `QUACK_BOARD_ACOUSTIC_PROFILE` / `QUACK_BOARD` (default `thinksmart-view`).
    pub fn from_env_or_default(preset: Option<&str>) -> Result<Self, Error> {
        Ok(Self::new(VirtualRoomProfile::from_env_or_default(preset)?))
    }

    /// Returns `true` when this room is convolving a measured `htf.wav` impulse response.
    pub fn uses_measured_htf(&self) -> bool {
        self.uses_measured_htf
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
            if self.use_dense_conv {
                // Contiguous two-slice dot product on the power-of-two ring buffer so dense
                // measured HTFs vectorize cleanly without modulo indexing per tap.
                let n_rir = self.rir_rev.len();
                let oldest = base.wrapping_sub(n_rir - 1) & mask;
                let ring_len = self.history.len();
                let first_len = (ring_len - oldest).min(n_rir);
                for (&h_s, &w) in self.history[oldest..oldest + first_len]
                    .iter()
                    .zip(&self.rir_rev[..first_len])
                {
                    echo += h_s * w;
                }
                if first_len < n_rir {
                    let rem = n_rir - first_len;
                    for (&h_s, &w) in self.history[..rem]
                        .iter()
                        .zip(&self.rir_rev[first_len..])
                    {
                        echo += h_s * w;
                    }
                }
            } else {
                for &(lag, gain) in &self.taps {
                    echo += self.history[base.wrapping_sub(lag) & mask] * gain;
                }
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
    if let Some(raw_htf) = profile.measured_htf.as_deref()
        && !raw_htf.is_empty()
    {
        let mut rir = raw_htf.to_vec();
        let total_energy: f64 = rir.iter().map(|&v| (v as f64) * (v as f64)).sum();
        let norm = total_energy.sqrt().max(1e-12) as f32;
        for v in &mut rir {
            *v /= norm;
        }
        // Trim trailing negligible tail (< -140 dB) so short measured HTFs stay fast.
        if let Some(last_nz) = rir.iter().rposition(|&v| v.abs() > 1e-7) {
            rir.truncate(last_nz + 1);
        }
        let taps: Vec<(usize, f32)> = rir
            .iter()
            .enumerate()
            .filter_map(|(i, &v)| (v.abs() > 1e-7).then_some((i, v)))
            .collect();
        return (rir, taps);
    }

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

/// Deterministic 2-channel 16 kHz board-agnostic spatial kitchen acoustic simulator.
///
/// Loads microphone geometry (`mic_spacing_m`, `speed_of_sound_mps`), asymmetric per-channel
/// speaker coupling, nonlinear drive, bulk delay, and optional measured `htf.wav` directly from
/// [`BoardAcousticProfile`] (`os/boards/<board>/acoustic-profile.json`).
#[derive(Debug, Clone)]
pub struct VirtualSpatialKitchen {
    pub mic_spacing_m: f32,
    pub speed_of_sound_mps: f32,
    speaker_channels: [SpeakerChannelCoupling; 2],
    nonlinear_drive: f32,
    delay_ms: u32,
    direct_to_reverb_db: f32,
    measured_htf: Option<Vec<f32>>,
}

impl Default for VirtualSpatialKitchen {
    fn default() -> Self {
        Self::from_env_or_default()
    }
}

impl VirtualSpatialKitchen {
    /// Constructs a spatial kitchen simulator from explicit board acoustic geometry.
    pub(crate) fn from_board_geometry(
        mic_spacing_m: f32,
        speed_of_sound_mps: f32,
        speaker_channels: [SpeakerChannelCoupling; 2],
        nonlinear_drive: f32,
        delay_ms: u32,
        direct_to_reverb_db: f32,
        measured_htf: Option<Vec<f32>>,
    ) -> Self {
        Self {
            mic_spacing_m,
            speed_of_sound_mps,
            speaker_channels,
            nonlinear_drive,
            delay_ms,
            direct_to_reverb_db,
            measured_htf,
        }
    }

    /// Builds a spatial simulator from a loaded [`BoardAcousticProfile`].
    pub fn from_board_profile(board: &BoardAcousticProfile) -> Self {
        board.to_spatial_kitchen()
    }

    /// Loads `os/boards/<board>/acoustic-profile.json` and builds its spatial simulator.
    pub fn from_board(board: &str) -> Result<Self, Error> {
        Ok(BoardAcousticProfile::load_board(board)?.to_spatial_kitchen())
    }

    /// Resolves the spatial simulator from `QUACK_BOARD_ACOUSTIC_PROFILE` / `QUACK_BOARD`
    /// (defaulting to `thinksmart-view`).
    pub fn from_env_or_default() -> Self {
        BoardAcousticProfile::from_env_or_default()
            .map(|b| b.to_spatial_kitchen())
            .unwrap_or_else(|_| Self::thinksmart_kitchen())
    }

    /// Default Lenovo ThinkSmart View kitchen geometry loaded from
    /// `os/boards/thinksmart-view/acoustic-profile.json` (with measured `htf.wav`).
    pub fn thinksmart_kitchen() -> Self {
        BoardAcousticProfile::builtin("thinksmart-view")
            .expect("built-in thinksmart-view acoustic-profile.json must be valid")
            .to_spatial_kitchen()
    }

    /// Reference parametric ThinkSmart View synthetic fixture (`-10.0/-13.5 dB`, `68 ms`,
    /// `+6.5` sample chassis lag, `drive=1.8`, `DRR=2.5 dB`, velvet-noise RIR) used by locked
    /// spatial regression gates where `+25°` human barge-in is cleanly separated from `+6.5` speaker lag.
    pub fn thinksmart_parametric_reference() -> Self {
        Self::from_board_geometry(
            crate::spatial::DEFAULT_MIC_SPACING_M,
            343.0,
            [
                SpeakerChannelCoupling {
                    mic_channel: 0,
                    coupling_db: -10.0,
                    delay_ms: Some(68),
                    extra_delay_samples: 0.0,
                },
                SpeakerChannelCoupling {
                    mic_channel: 1,
                    coupling_db: -13.5,
                    delay_ms: Some(68),
                    extra_delay_samples: 6.5,
                },
            ],
            1.8,
            68,
            2.5,
            None,
        )
    }

    /// Returns `true` when this spatial simulator convolves a measured `htf.wav` impulse response.
    pub fn uses_measured_htf(&self) -> bool {
        self.measured_htf.is_some()
    }

    /// Configured direct-to-reverberant ratio (`dB`) for parametric echo rendering.
    pub fn direct_to_reverb_db(&self) -> f32 {
        self.direct_to_reverb_db
    }

    /// Exact physical inter-mic TDOA in 16 kHz samples for arrival azimuth `azimuth_deg`
    /// (`-90°..=+90°`; positive means `DMIC2` lags `DMIC1`).
    pub fn tdoa_samples_for_deg(&self, azimuth_deg: f32) -> f32 {
        let rad = azimuth_deg.clamp(-90.0, 90.0).to_radians();
        (self.mic_spacing_m * rad.sin() / self.speed_of_sound_mps) * (CAPTURE_RATE as f32)
    }

    /// Configured relative internal speaker arrival lag (`DMIC2 - DMIC1`) in 16 kHz samples.
    pub fn speaker_lag_samples(&self) -> f32 {
        self.speaker_channels[1].extra_delay_samples - self.speaker_channels[0].extra_delay_samples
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

    /// Renders asymmetric internal speaker echo using this board's configured per-channel
    /// speaker-to-mic coupling, extra chassis lag, nonlinear drive, bulk delay, and optional
    /// measured `htf.wav`.
    pub fn render_asymmetric_speaker_echo(
        &self,
        far_end_16k: &[i16],
        rt60_ms: u32,
        seed: u64,
    ) -> (Vec<f32>, Vec<f32>) {
        let ch0 = self.speaker_channels[0];
        let ch1 = self.speaker_channels[1];
        let prof_l = VirtualRoomProfile {
            coupling_gain: db_to_linear(ch0.coupling_db),
            nonlinear_drive: self.nonlinear_drive,
            delay_ms: ch0.delay_ms.unwrap_or(self.delay_ms),
            rt60_ms,
            direct_to_reverb_db: self.direct_to_reverb_db,
            noise_dbfs: -120.0,
            seed: seed ^ 0x1111_0001,
            measured_htf: self.measured_htf.clone(),
        };
        let prof_r = VirtualRoomProfile {
            coupling_gain: db_to_linear(ch1.coupling_db),
            nonlinear_drive: self.nonlinear_drive,
            delay_ms: ch1.delay_ms.unwrap_or(self.delay_ms),
            rt60_ms,
            direct_to_reverb_db: self.direct_to_reverb_db,
            noise_dbfs: -120.0,
            seed: seed ^ 0x2222_0002,
            measured_htf: self.measured_htf.clone(),
        };
        let mut room_l = VirtualAcousticRoom::new(prof_l);
        let mut room_r = VirtualAcousticRoom::new(prof_r);
        let echo_l_raw: Vec<f32> = room_l
            .process_frame(far_end_16k, &[])
            .into_iter()
            .map(|s| s as f32 / 32768.0)
            .collect();
        let echo_r_raw: Vec<f32> = room_r
            .process_frame(far_end_16k, &[])
            .into_iter()
            .map(|s| s as f32 / 32768.0)
            .collect();
        let echo_l = if ch0.extra_delay_samples.abs() > 1e-4 {
            Self::delay_fractional(&echo_l_raw, ch0.extra_delay_samples)
        } else {
            echo_l_raw
        };
        let echo_r = if ch1.extra_delay_samples.abs() > 1e-4 {
            Self::delay_fractional(&echo_r_raw, ch1.extra_delay_samples)
        } else {
            echo_r_raw
        };
        (echo_l, echo_r)
    }
}

#[cfg(test)]
#[path = "virtual_room/tests.rs"]
mod tests;
