// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Pure-Rust Pulsed FMCW Ultrasonic Sonar DSP engine, `MixBus` probe emitter,
//! and deterministic [`RoomEchoSimulator`].
//!
//! Emits 20 ms Hann-windowed linear FM chirps (`18.5–21.5 kHz`, configurable
//! `17.5–22.0 kHz`) at 6–8% duty cycle (`250 ms` default period) and runs a
//! quadrature I/Q matched-filter Room Impulse Response (RIR) correlator on raw
//! 48 kHz capture frames (`DMIC1 + DMIC2` summed for `+3 dB` SNR).
//!
//! Safety & isolation invariants:
//! - Amplitude is hard-clamped to `[-60.0, -30.0] dBFS`.
//! - Hardware `silent_output` (`qa.lease` `0 dB` gate) completely suppresses
//!   emission and prevents any `AudioTap` contamination.
//! - Emission pauses immediately during active playback and for
//!   [`crate::AEC_REVERB_TAIL_MS`] (`450 ms`) afterward.

use crate::lock;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::f32::consts::PI as PI32;
use std::f64::consts::{FRAC_1_SQRT_2, PI as PI64};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// Ultrasonic DSP sample rate (Hz), matching [`crate::OUTPUT_RATE`].
pub const ULTRASONIC_RATE: u32 = 48_000;
/// Nominal speed of sound in air at ~20 °C (m/s).
pub const SPEED_OF_SOUND_MPS: f32 = 343.0;
/// Minimum allowed chirp amplitude in dBFS.
pub const MIN_AMPLITUDE_DBFS: f32 = -60.0;
/// Maximum allowed chirp amplitude in dBFS (cannot emit loud tones).
pub const MAX_AMPLITUDE_DBFS: f32 = -30.0;
/// High-pass cutoff frequency (Hz) rejecting speech/room noise while passing 18.5–21.5 kHz.
pub const RX_HPF_HZ: f64 = 17_000.0;

/// Configuration for the pulsed FMCW ultrasonic sonar engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UltrasonicConfig {
    /// Chirp start frequency in Hz (default `18_500.0`).
    pub freq_start_hz: f32,
    /// Chirp end frequency in Hz (default `21_500.0`).
    pub freq_end_hz: f32,
    /// Chirp duration in milliseconds (default `20` = 960 samples @ 48 kHz).
    pub chirp_ms: u32,
    /// Pulse repetition interval in milliseconds (default `250` = 8% duty cycle).
    pub interval_ms: u32,
    /// Peak chirp level in dBFS, hard-clamped to `[-60.0, -30.0]` (default `-36.0`).
    pub amplitude_dbfs: f32,
    /// Minimum detection range in meters (default `0.20`).
    pub min_range_m: f32,
    /// Maximum detection range in meters (default `2.00`).
    pub max_range_m: f32,
    /// Threshold in meters for `near == true` (default `1.25`).
    pub near_threshold_m: f32,
    /// Minimum differential peak SNR in dB to count as a hit (default `12.5`, ~4.2σ CFAR).
    pub snr_threshold_db: f32,
    /// Consecutive hits required to enter `detected == true` (default `2`).
    pub confirm_frames: u8,
    /// Hold hysteresis duration in milliseconds after target echo drops (default `4_000`).
    pub hold_ms: u32,
    /// Exponential moving average rate for empty-room baseline updates (default `0.03`).
    pub baseline_alpha: f32,
    /// Whether emission/detection starts active immediately on creation (default `true`;
    /// production `quack` passes `false` so boot emits zero chirps before settings apply).
    pub start_active: bool,
}

impl Default for UltrasonicConfig {
    fn default() -> Self {
        Self {
            freq_start_hz: 18_500.0,
            freq_end_hz: 21_500.0,
            chirp_ms: 20,
            interval_ms: 250,
            amplitude_dbfs: -36.0,
            min_range_m: 0.20,
            max_range_m: 2.00,
            near_threshold_m: 1.25,
            snr_threshold_db: 12.5,
            confirm_frames: 2,
            hold_ms: 4_000,
            baseline_alpha: 0.03,
            start_active: true,
        }
    }
}

impl UltrasonicConfig {
    /// Chirp length in 48 kHz samples.
    pub fn chirp_samples(&self) -> usize {
        ((ULTRASONIC_RATE as u64 * self.chirp_ms.clamp(4, 100) as u64) / 1000).max(16) as usize
    }

    /// Pulse repetition interval in 48 kHz samples.
    pub fn interval_samples(&self) -> usize {
        let chirp = self.chirp_samples() as u64;
        ((ULTRASONIC_RATE as u64 * self.interval_ms.clamp(60, 2_000) as u64) / 1000)
            .max(chirp + 64) as usize
    }

    /// Amplitude in dBFS, hard-clamped to `[-60.0, -30.0]`.
    pub fn clamped_amplitude_dbfs(&self) -> f32 {
        if self.amplitude_dbfs.is_finite() {
            self.amplitude_dbfs
                .clamp(MIN_AMPLITUDE_DBFS, MAX_AMPLITUDE_DBFS)
        } else {
            -36.0
        }
    }

    fn sanitized(&self) -> Self {
        let mut c = self.clone();
        c.freq_start_hz = if c.freq_start_hz.is_finite() {
            c.freq_start_hz.clamp(16_000.0, 22_500.0)
        } else {
            18_500.0
        };
        c.freq_end_hz = if c.freq_end_hz.is_finite() {
            c.freq_end_hz.clamp(16_500.0, 23_000.0)
        } else {
            21_500.0
        };
        if c.freq_end_hz < c.freq_start_hz + 200.0 {
            c.freq_end_hz = (c.freq_start_hz + 500.0).min(23_000.0);
        }
        c.chirp_ms = c.chirp_ms.clamp(4, 100);
        c.interval_ms = c.interval_ms.clamp(60, 2_000);
        c.amplitude_dbfs = c.clamped_amplitude_dbfs();
        c.min_range_m = if c.min_range_m.is_finite() {
            c.min_range_m.clamp(0.10, 4.0)
        } else {
            0.20
        };
        c.max_range_m = if c.max_range_m.is_finite() {
            c.max_range_m.clamp(c.min_range_m + 0.15, 5.0)
        } else {
            2.00
        };
        c.near_threshold_m = if c.near_threshold_m.is_finite() {
            c.near_threshold_m.clamp(c.min_range_m, c.max_range_m)
        } else {
            1.25
        };
        c.snr_threshold_db = if c.snr_threshold_db.is_finite() {
            c.snr_threshold_db.clamp(2.0, 30.0)
        } else {
            8.0
        };
        c.confirm_frames = c.confirm_frames.max(1);
        c.hold_ms = c.hold_ms.clamp(200, 30_000);
        c.baseline_alpha = if c.baseline_alpha.is_finite() {
            c.baseline_alpha.clamp(0.001, 0.5)
        } else {
            0.03
        };
        c
    }
}

/// Latest presence observation produced by [`UltrasonicDetector`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct UltrasonicObservation {
    pub detected: bool,
    pub near: bool,
    pub distance_m: Option<f32>,
    pub peak_snr_db: f32,
    pub direct_peak_dbfs: f32,
    pub noise_floor_dbfs: f32,
    pub approaching: bool,
    pub frames_processed: u64,
}

impl Default for UltrasonicObservation {
    fn default() -> Self {
        Self {
            detected: false,
            near: false,
            distance_m: None,
            peak_snr_db: 0.0,
            direct_peak_dbfs: -120.0,
            noise_floor_dbfs: -120.0,
            approaching: false,
            frames_processed: 0,
        }
    }
}

/// Single 2nd-order Butterworth high-pass biquad section (Direct Form II Transposed).
#[derive(Debug, Clone, Copy)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    fn high_pass(fc_hz: f64, fs_hz: f64, q: f64) -> Self {
        let w0 = 2.0 * PI64 * fc_hz / fs_hz;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + cos_w0) * 0.5) / a0,
            b1: (-(1.0 + cos_w0)) / a0,
            b2: ((1.0 + cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }

    fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }
}

/// Cascaded 4th-order Butterworth high-pass filter (`fc = 17_000 Hz`, `Q = 0.707`, two stages).
///
/// Rejects speech (`300–4000 Hz`) by `> 60 dB` with zero heap allocations.
#[derive(Debug, Clone)]
pub struct HighPass17k {
    stage1: Biquad,
    stage2: Biquad,
}

impl Default for HighPass17k {
    fn default() -> Self {
        Self::new()
    }
}

impl HighPass17k {
    pub fn new() -> Self {
        Self {
            stage1: Biquad::high_pass(RX_HPF_HZ, ULTRASONIC_RATE as f64, FRAC_1_SQRT_2),
            stage2: Biquad::high_pass(RX_HPF_HZ, ULTRASONIC_RATE as f64, FRAC_1_SQRT_2),
        }
    }

    #[inline]
    pub fn process_sample(&mut self, x: f32) -> f32 {
        let s1 = self.stage1.process(x as f64);
        self.stage2.process(s1) as f32
    }

    pub fn process_slice(&mut self, samples: &mut [f32]) {
        for s in samples.iter_mut() {
            *s = self.process_sample(*s);
        }
    }

    pub fn reset(&mut self) {
        self.stage1.reset();
        self.stage2.reset();
    }
}

/// Stateless helper applying the 4th-order `17_000 Hz` high-pass filter to `samples` in place.
pub fn bandpass_18_22k(samples: &mut [f32]) {
    let mut hpf = HighPass17k::new();
    hpf.process_slice(samples);
}

/// Hann-windowed linear FM chirp waveform and unit-energy I/Q matched-filter templates.
#[derive(Debug, Clone)]
pub struct UltrasonicChirp {
    /// Scaled `i16` transmit samples at 48 kHz.
    pub tx_i16: Vec<i16>,
    /// Normalized `f32` transmit samples in `[-1.0, 1.0]`.
    pub tx_f32: Vec<f32>,
    /// Unit-L2-norm in-phase (`sin`) matched-filter template.
    pub template_i: Vec<f32>,
    /// Unit-L2-norm quadrature (`cos`) matched-filter template.
    pub template_q: Vec<f32>,
    /// `sqrt(sum(w_hann^2) * 0.5)` converting matched-filter output magnitude to peak amplitude.
    pub rx_amp_scale: f32,
}

impl UltrasonicChirp {
    /// Builds a Hann-windowed linear FM chirp from `cfg` at 48 kHz.
    pub fn new(cfg: &UltrasonicConfig) -> Self {
        let cfg = cfg.sanitized();
        let n = cfg.chirp_samples();
        let fs = ULTRASONIC_RATE as f64;
        let t_dur = n as f64 / fs;
        let f0 = cfg.freq_start_hz as f64;
        let f1 = cfg.freq_end_hz as f64;
        let k = (f1 - f0) / t_dur;
        let amp_linear = 10f64.powf(cfg.clamped_amplitude_dbfs() as f64 / 20.0);

        let mut raw_i = Vec::with_capacity(n);
        let mut raw_q = Vec::with_capacity(n);
        let mut tx_f32 = Vec::with_capacity(n);
        let mut tx_i16 = Vec::with_capacity(n);
        let mut energy_i = 0.0f64;
        let mut energy_q = 0.0f64;

        for idx in 0..n {
            let w = if n > 1 {
                0.5 * (1.0 - (2.0 * PI64 * idx as f64 / (n - 1) as f64).cos())
            } else {
                1.0
            };
            let t = idx as f64 / fs;
            let phase = 2.0 * PI64 * (f0 * t + 0.5 * k * t * t);
            let si = w * phase.sin();
            let sq = w * phase.cos();
            energy_i += si * si;
            energy_q += sq * sq;
            raw_i.push(si);
            raw_q.push(sq);

            let tx = si * amp_linear;
            tx_f32.push(tx as f32);
            tx_i16.push((tx * 32767.0).round().clamp(-32768.0, 32767.0) as i16);
        }

        let norm_i = energy_i.sqrt().max(1e-12);
        let norm_q = energy_q.sqrt().max(1e-12);
        let template_i = raw_i.into_iter().map(|v| (v / norm_i) as f32).collect();
        let template_q = raw_q.into_iter().map(|v| (v / norm_q) as f32).collect();

        Self {
            tx_i16,
            tx_f32,
            template_i,
            template_q,
            rx_amp_scale: norm_i as f32,
        }
    }

    pub fn len(&self) -> usize {
        self.tx_i16.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tx_i16.is_empty()
    }
}

/// Quadrature I/Q matched-filter RIR engine consuming 48 kHz microphone samples.
pub struct UltrasonicDetector {
    cfg: UltrasonicConfig,
    chirp: UltrasonicChirp,
    hpf: HighPass17k,
    interval_samples: usize,
    lag_min: usize,
    lag_max: usize,
    window_len: usize,
    rx_buf: Vec<f32>,
    baseline: Vec<f32>,
    init_frames: u32,
    confirm_count: u8,
    hold_remaining: u32,
    hold_frames_max: u32,
    recent_distances: VecDeque<f32>,
    observation: UltrasonicObservation,
    /// Reusable scratch buffers to avoid heap allocations per chirp.
    env_scratch: Vec<f32>,
    diff_scratch: Vec<f32>,
    dev_scratch: Vec<f32>,
    sort_scratch: Vec<f32>,
}

impl UltrasonicDetector {
    pub fn new(cfg: UltrasonicConfig) -> Self {
        let cfg = cfg.sanitized();
        let chirp = UltrasonicChirp::new(&cfg);
        let interval_samples = cfg.interval_samples();
        let lag_min = lag_for_distance(cfg.min_range_m).max(1);
        let lag_max = lag_for_distance(cfg.max_range_m).max(lag_min + 1);
        let tail_overlap = chirp.len() + lag_max + 8;
        let window_len = interval_samples + tail_overlap;
        let num_bins = lag_max - lag_min + 1;
        let hold_frames_max =
            ((cfg.hold_ms as u64).div_ceil(cfg.interval_ms.max(1) as u64)).max(1) as u32;

        Self {
            cfg,
            chirp,
            hpf: HighPass17k::new(),
            interval_samples,
            lag_min,
            lag_max,
            window_len,
            rx_buf: Vec::with_capacity(window_len * 2),
            baseline: vec![0.0; num_bins],
            init_frames: 0,
            confirm_count: 0,
            hold_remaining: 0,
            hold_frames_max,
            recent_distances: VecDeque::with_capacity(8),
            observation: UltrasonicObservation::default(),
            env_scratch: vec![0.0; num_bins],
            diff_scratch: vec![0.0; num_bins],
            dev_scratch: vec![0.0; num_bins],
            sort_scratch: vec![0.0; num_bins],
        }
    }

    pub fn config(&self) -> &UltrasonicConfig {
        &self.cfg
    }

    pub fn observation(&self) -> UltrasonicObservation {
        self.observation
    }

    /// Resets calibration, confirmation state, and rolling buffers.
    pub fn reset(&mut self) {
        self.hpf.reset();
        self.rx_buf.clear();
        self.baseline.fill(0.0);
        self.init_frames = 0;
        self.confirm_count = 0;
        self.hold_remaining = 0;
        self.recent_distances.clear();
        self.observation = UltrasonicObservation::default();
    }

    /// Consumes interleaved 48 kHz `i16` capture samples, summing stereo channels
    /// (`DMIC1 + DMIC2`) when `channels >= 2` for `+3 dB` SNR.
    ///
    /// Returns `Some(observation)` whenever a full pulse window completes.
    pub fn push_interleaved(&mut self, interleaved: &[i16], channels: usize) -> Option<UltrasonicObservation> {
        let ch = channels.max(1);
        for frame in interleaved.chunks_exact(ch) {
            let mono = if ch >= 2 {
                (frame[0] as f32 + frame[1] as f32) / (2.0 * 32768.0)
            } else {
                frame[0] as f32 / 32768.0
            };
            let hp = self.hpf.process_sample(mono);
            self.rx_buf.push(hp);
        }
        self.drain_ready_windows()
    }

    /// Consumes mono 48 kHz normalized `f32` samples.
    pub fn push_mono_f32(&mut self, samples: &[f32]) -> Option<UltrasonicObservation> {
        for &s in samples {
            let hp = self.hpf.process_sample(s);
            self.rx_buf.push(hp);
        }
        self.drain_ready_windows()
    }

    fn drain_ready_windows(&mut self) -> Option<UltrasonicObservation> {
        let mut latest = None;
        while self.rx_buf.len() >= self.window_len {
            let obs = self.process_window();
            self.rx_buf.drain(..self.interval_samples);
            latest = Some(obs);
        }
        latest
    }

    #[inline]
    fn correlate_iq(&self, start: usize) -> f32 {
        let n = self.chirp.len();
        let seg = &self.rx_buf[start..start + n];
        let mut acc_i = 0.0f32;
        let mut acc_q = 0.0f32;
        for ((&x, &ti), &tq) in seg
            .iter()
            .zip(self.chirp.template_i.iter())
            .zip(self.chirp.template_q.iter())
        {
            acc_i += x * ti;
            acc_q += x * tq;
        }
        (acc_i * acc_i + acc_q * acc_q).sqrt()
    }

    fn process_window(&mut self) -> UltrasonicObservation {
        self.observation.frames_processed += 1;

        // Coarse stride-4 scan across [0, interval_samples) for the direct speaker->mic peak,
        // followed by stride-1 refinement within +-8 samples.
        let mut coarse_tau = 0usize;
        let mut coarse_best = -1.0f32;
        let mut tau = 0usize;
        while tau < self.interval_samples {
            let e = self.correlate_iq(tau);
            if e > coarse_best {
                coarse_best = e;
                coarse_tau = tau;
            }
            tau += 4;
        }

        let lo = coarse_tau.saturating_sub(8);
        let hi = (coarse_tau + 8).min(self.interval_samples - 1);
        let mut tau_0 = coarse_tau;
        let mut direct_env = coarse_best;
        for t in lo..=hi {
            let e = self.correlate_iq(t);
            if e > direct_env {
                direct_env = e;
                tau_0 = t;
            }
        }

        let direct_amp = direct_env / self.chirp.rx_amp_scale.max(1e-6);
        let direct_peak_dbfs = amp_to_dbfs(direct_amp);
        self.observation.direct_peak_dbfs = direct_peak_dbfs;

        // If speaker is silent/disconnected or capture is dead, hold/decay safely without
        // corrupting the empty-room baseline.
        if direct_peak_dbfs < -85.0 {
            self.confirm_count = 0;
            if self.hold_remaining > 0 {
                self.hold_remaining -= 1;
                if self.hold_remaining == 0 {
                    self.clear_detection();
                }
            }
            return self.observation;
        }

        // Compute echo envelope relative to `tau_0` across [lag_min, lag_max].
        let num_bins = self.lag_max - self.lag_min + 1;
        for idx in 0..num_bins {
            let lag = self.lag_min + idx;
            self.env_scratch[idx] = self.correlate_iq(tau_0 + lag);
        }

        // Initialize baseline over first 3 quiet frames.
        if self.init_frames < 3 {
            self.init_frames += 1;
            let k = self.init_frames as f32;
            for idx in 0..num_bins {
                self.baseline[idx] += (self.env_scratch[idx] - self.baseline[idx]) / k;
            }
            self.observation.detected = false;
            self.observation.near = false;
            self.observation.distance_m = None;
            self.observation.peak_snr_db = 0.0;
            self.observation.approaching = false;
            let nf_env = median_bottom_half(&self.env_scratch, &mut self.sort_scratch);
            self.observation.noise_floor_dbfs =
                amp_to_dbfs(nf_env / self.chirp.rx_amp_scale.max(1e-6));
            return self.observation;
        }

        // Differential echo energy and robust noise-floor estimation.
        for idx in 0..num_bins {
            let diff = self.env_scratch[idx] - self.baseline[idx];
            self.diff_scratch[idx] = diff.max(0.0);
            self.dev_scratch[idx] = diff.abs();
        }

        let dev_floor = rms_bottom_fraction(&self.dev_scratch, 0.70, &mut self.sort_scratch);
        let env_floor = median_bottom_half(&self.env_scratch, &mut self.sort_scratch);
        // Estimate the standard deviation of empty-room `env - baseline` fluctuations:
        // for Rayleigh envelopes, rms(bottom 70% of |diff|) ≈ 0.58 * std_diff.
        let noise_floor = (dev_floor * 1.72)
            .max(env_floor * 0.25)
            .max(direct_env * 1e-4)
            .max(1e-9);
        self.observation.noise_floor_dbfs =
            amp_to_dbfs(noise_floor / self.chirp.rx_amp_scale.max(1e-6));

        let mut peak_idx = 0usize;
        let mut peak_diff = 0.0f32;
        for (idx, &d) in self.diff_scratch.iter().enumerate() {
            if d > peak_diff {
                peak_diff = d;
                peak_idx = idx;
            }
        }

        let peak_snr_db = if peak_diff > 0.0 {
            20.0 * (peak_diff / noise_floor).log10()
        } else {
            -120.0
        };
        self.observation.peak_snr_db = peak_snr_db;

        let raw_hit = peak_snr_db >= self.cfg.snr_threshold_db;
        if raw_hit {
            let dist = distance_for_lag(self.lag_min + peak_idx);
            self.confirm_count = self.confirm_count.saturating_add(1);
            if self.recent_distances.len() >= 6 {
                self.recent_distances.pop_front();
            }
            self.recent_distances.push_back(dist);

            if self.confirm_count >= self.cfg.confirm_frames {
                self.observation.detected = true;
                self.observation.distance_m = Some(dist);
                self.observation.near = dist <= self.cfg.near_threshold_m;
                self.hold_remaining = self.hold_frames_max;
                self.observation.approaching = self.compute_approaching();
            }
        } else {
            self.confirm_count = 0;
            if self.hold_remaining > 0 {
                self.hold_remaining -= 1;
                if self.hold_remaining == 0 {
                    self.clear_detection();
                } else {
                    self.observation.approaching = false;
                }
            } else {
                self.clear_detection();
            }
        }

        // Freeze baseline updates while occupied or during confirmation so a stationary person
        // never adapts into the background.
        if !self.observation.detected && self.confirm_count == 0 {
            let alpha = self.cfg.baseline_alpha;
            for idx in 0..num_bins {
                self.baseline[idx] =
                    (1.0 - alpha) * self.baseline[idx] + alpha * self.env_scratch[idx];
            }
        }

        self.observation
    }

    fn compute_approaching(&self) -> bool {
        if self.recent_distances.len() < 2 {
            return false;
        }
        let newest = *self.recent_distances.back().unwrap_or(&0.0);
        let oldest = *self.recent_distances.front().unwrap_or(&newest);
        (oldest - newest) >= 0.06
    }

    fn clear_detection(&mut self) {
        self.observation.detected = false;
        self.observation.near = false;
        self.observation.distance_m = None;
        self.observation.approaching = false;
        self.recent_distances.clear();
    }
}

/// Bridge between `audio-play` (`MixBus`) and `audio-capture` (`UltrasonicDetector`).
pub(crate) struct UltrasonicShared {
    active: AtomicBool,
    capture_rate: u32,
    tx: Mutex<TxState>,
    rx: Mutex<UltrasonicDetector>,
    latest: Mutex<UltrasonicObservation>,
}

struct TxState {
    chirp: UltrasonicChirp,
    interval_samples: usize,
    sample_in_interval: usize,
    reverb_guard_left: usize,
    was_active: bool,
}

impl TxState {
    fn new(config: UltrasonicConfig) -> Self {
        let config = config.sanitized();
        let chirp = UltrasonicChirp::new(&config);
        let interval_samples = config.interval_samples();
        Self {
            chirp,
            interval_samples,
            sample_in_interval: 0,
            reverb_guard_left: 0,
            was_active: true,
        }
    }
}

impl UltrasonicShared {
    pub fn new(config: UltrasonicConfig, capture_rate: u32) -> Self {
        let start_active = config.start_active;
        let sanitized = config.sanitized();
        Self {
            active: AtomicBool::new(start_active),
            capture_rate,
            tx: Mutex::new(TxState::new(sanitized.clone())),
            rx: Mutex::new(UltrasonicDetector::new(sanitized)),
            latest: Mutex::new(UltrasonicObservation::default()),
        }
    }

    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Release);
        if !active {
            *lock(&self.latest) = UltrasonicObservation::default();
        }
    }

    pub fn observation(&self) -> UltrasonicObservation {
        *lock(&self.latest)
    }

    /// Reconfigures the chirp/detector parameters (used by [`crate::probe::ultrasonic_loop_probe`]).
    pub fn reconfigure(&self, config: UltrasonicConfig) {
        let sanitized = config.sanitized();
        {
            let mut tx = lock(&self.tx);
            *tx = TxState::new(sanitized.clone());
        }
        {
            let mut rx = lock(&self.rx);
            *rx = UltrasonicDetector::new(sanitized);
        }
        *lock(&self.latest) = UltrasonicObservation::default();
    }

    /// Injects Hann-windowed ultrasonic chirps into `out` (interleaved `i16`) when active,
    /// unmuted (`!silent_output`), and outside playback/reverb tail.
    ///
    /// Triple-locked `0 dB` invariant: when `silent_output` is `true`, this never writes to `out`.
    pub fn mix_period(
        &self,
        out: &mut [i16],
        channels: usize,
        sample_rate: u32,
        silent_output: bool,
        playback_busy: bool,
    ) {
        if silent_output {
            let mut tx = lock(&self.tx);
            tx.sample_in_interval = 0;
            return;
        }

        let frames = out.len() / channels.max(1);
        let active = self.active.load(Ordering::Acquire);
        let mut tx = lock(&self.tx);

        if !active || sample_rate != ULTRASONIC_RATE || self.capture_rate != ULTRASONIC_RATE {
            tx.sample_in_interval = 0;
            tx.was_active = false;
            return;
        }
        if !tx.was_active {
            tx.sample_in_interval = 0;
            tx.was_active = true;
        }

        if playback_busy {
            let guard = (ULTRASONIC_RATE as usize * crate::AEC_REVERB_TAIL_MS as usize) / 1000;
            tx.reverb_guard_left = guard;
            tx.sample_in_interval = 0;
            return;
        }

        if tx.reverb_guard_left > 0 {
            if tx.reverb_guard_left >= frames {
                tx.reverb_guard_left -= frames;
                tx.sample_in_interval = 0;
                return;
            } else {
                // Keep alignment clean on period boundaries.
                tx.reverb_guard_left = 0;
                tx.sample_in_interval = 0;
                return;
            }
        }

        let chirp_len = tx.chirp.len();
        let interval = tx.interval_samples;
        for frame in out.chunks_exact_mut(channels.max(1)) {
            let pos = tx.sample_in_interval;
            if pos < chirp_len {
                let s = tx.chirp.tx_i16[pos];
                for sample in frame.iter_mut() {
                    *sample = sample.saturating_add(s);
                }
            }
            tx.sample_in_interval = (pos + 1) % interval;
        }
    }

    /// Consumes raw 48 kHz interleaved capture frames into the detector when active.
    pub fn process_capture_48k(&self, interleaved: &[i16], channels: usize) {
        if !self.active.load(Ordering::Acquire) {
            let mut rx = lock(&self.rx);
            if rx.observation().frames_processed > 0 {
                rx.reset();
            }
            return;
        }
        let mut rx = lock(&self.rx);
        if let Some(obs) = rx.push_interleaved(interleaved, channels) {
            *lock(&self.latest) = obs;
        }
    }
}

/// Deterministic synthetic 48 kHz room acoustics simulator for offline testing and calibration.
#[derive(Debug, Clone)]
pub struct RoomEchoSimulator {
    /// Direct speaker-to-mic chassis coupling gain (e.g. `0.20`).
    pub direct_bleed_gain: f32,
    /// Direct acoustic lag in 48 kHz samples (default `10` ≈ 3.5 cm).
    pub direct_bleed_lag_samples: usize,
    /// Static room reflectors `(distance_m, gain)`.
    pub static_walls: Vec<(f32, f32)>,
    /// Optional moving/standing target `(distance_m, gain)`.
    pub target: Option<(f32, f32)>,
    /// Simulated DMIC ambient noise floor in dBFS (default `-32.0`).
    pub noise_dbfs: f32,
    /// Inject strong `400 Hz + 1200 Hz + 2800 Hz` speech-band interference at `-16 dBFS`.
    pub speech_interference: bool,
    /// Simulated speaker attenuation at ~20 kHz in dB (e.g. `0.0`, `-6.0`, `-12.0`, `-40.0`).
    pub hf_rolloff_db: f32,
    rng_state: u64,
    delay_line: Vec<f32>,
    delay_wr: usize,
    room_lp1: f32,
    room_lp2: f32,
    sample_idx: u64,
}

impl Default for RoomEchoSimulator {
    fn default() -> Self {
        Self {
            direct_bleed_gain: 0.20,
            direct_bleed_lag_samples: 10,
            static_walls: vec![(1.85, 0.03)],
            target: None,
            noise_dbfs: -32.0,
            speech_interference: false,
            hf_rolloff_db: 0.0,
            rng_state: 0x9E37_79B9_7F4A_7C15,
            delay_line: vec![0.0; 2048],
            delay_wr: 0,
            room_lp1: 0.0,
            room_lp2: 0.0,
            sample_idx: 0,
        }
    }
}

impl RoomEchoSimulator {
    /// Creates a simulator with a custom deterministic PRNG seed.
    pub fn with_seed(seed: u64) -> Self {
        Self {
            rng_state: seed.max(1),
            ..Self::default()
        }
    }

    #[inline]
    fn next_unit_noise(&mut self) -> f32 {
        // Sum 4 uniform xorshift64 draws for zero-mean, unit-variance quasi-Gaussian noise.
        let mut sum = 0.0f32;
        for _ in 0..4 {
            let mut x = self.rng_state;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.rng_state = x;
            let u = ((x >> 40) as f32 / ((1u32 << 24) as f32)) - 0.5;
            sum += u;
        }
        sum * 1.732_050_8
    }

    /// Simulates one full `interval_samples` frame containing a chirp at `tx_offset`
    /// and returns 48 kHz mono `i16` microphone samples.
    pub fn render_chirp_interval(
        &mut self,
        chirp: &UltrasonicChirp,
        interval_samples: usize,
        tx_offset: usize,
    ) -> Vec<i16> {
        let mut tx = vec![0.0f32; interval_samples];
        let copy_len = chirp.tx_f32.len().min(interval_samples.saturating_sub(tx_offset));
        tx[tx_offset..tx_offset + copy_len].copy_from_slice(&chirp.tx_f32[..copy_len]);
        self.render_tx(&tx)
    }

    /// Simulates one arbitrary-length normalized `tx` slice through the room and DMIC model.
    pub fn render_tx(&mut self, tx: &[f32]) -> Vec<i16> {
        let mask = self.delay_line.len() - 1;
        let hf_gain = 10f32.powf(self.hf_rolloff_db.min(0.0) / 20.0);
        let noise_rms = 10f32.powf(self.noise_dbfs / 20.0);
        // Real room ambient noise (-32 dBFS total) is strongly low-frequency weighted (HVAC/hum);
        // 2-pole LPF (alpha = 0.12, fc ≈ 1 kHz) models realistic -12 dB/oct roll-off into the
        // 18-22 kHz band, while `thermal_rms` models flat MEMS DMIC self-noise (~-58 dBFS).
        let thermal_rms = 10f32.powf((self.noise_dbfs - 26.0) / 20.0);
        // 2-pole cascade normalization for alpha = 0.12 (empirical RMS gain ≈ 0.178).
        let room_scale = noise_rms / 0.178;
        let speech_scale = 10f32.powf(-16.0 / 20.0) / 0.466_37;

        let mut out = Vec::with_capacity(tx.len());
        for &s in tx {
            self.delay_line[self.delay_wr] = s * hf_gain;

            let direct_idx = self.delay_wr.wrapping_sub(self.direct_bleed_lag_samples) & mask;
            let mut rx = self.delay_line[direct_idx] * self.direct_bleed_gain;

            for &(dist_m, gain) in &self.static_walls {
                let lag = self.direct_bleed_lag_samples + lag_for_distance(dist_m);
                let idx = self.delay_wr.wrapping_sub(lag) & mask;
                rx += self.delay_line[idx] * gain;
            }

            if let Some((dist_m, gain)) = self.target {
                let lag = self.direct_bleed_lag_samples + lag_for_distance(dist_m);
                let idx = self.delay_wr.wrapping_sub(lag) & mask;
                rx += self.delay_line[idx] * gain;
            }

            let n_room = self.next_unit_noise();
            self.room_lp1 += 0.12 * (n_room - self.room_lp1);
            self.room_lp2 += 0.12 * (self.room_lp1 - self.room_lp2);
            let n_thermal = self.next_unit_noise();
            rx += self.room_lp2 * room_scale + n_thermal * thermal_rms;

            if self.speech_interference {
                let t = self.sample_idx as f32 / ULTRASONIC_RATE as f32;
                let speech = 0.50 * (2.0 * PI32 * 400.0 * t).sin()
                    + 0.35 * (2.0 * PI32 * 1200.0 * t).sin()
                    + 0.25 * (2.0 * PI32 * 2800.0 * t).sin();
                rx += speech * speech_scale;
            }

            self.delay_wr = (self.delay_wr + 1) & mask;
            self.sample_idx += 1;
            out.push((rx * 32767.0).round().clamp(-32768.0, 32767.0) as i16);
        }
        out
    }
}

/// Measured acoustic loop SNR for a single 500 Hz sub-band.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubbandProbeResult {
    pub freq_start_hz: f32,
    pub freq_end_hz: f32,
    pub direct_snr_db: f32,
    pub direct_peak_dbfs: f32,
}

/// Full ultrasonic loop calibration report (simulated or hardware).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UltrasonicProbeReport {
    pub supported: bool,
    pub capture_rate_hz: u32,
    pub hf_rolloff_db: f32,
    pub best_freq_start_hz: f32,
    pub best_freq_end_hz: f32,
    pub best_snr_db: f32,
    pub subbands: Vec<SubbandProbeResult>,
    pub reason: String,
}

/// Sweeps `17.5–22.0 kHz` in `500 Hz` steps against `sim`, returning SNR per band,
/// the best contiguous 3 kHz sub-band, and `supported`.
pub fn probe_subbands(
    cfg: &UltrasonicConfig,
    sim: &mut RoomEchoSimulator,
) -> UltrasonicProbeReport {
    let base = cfg.sanitized();
    let mut subbands = Vec::new();
    let mut f = 17_500.0f32;
    while f <= 21_500.0 + 1.0 {
        let mut band_cfg = base.clone();
        band_cfg.freq_start_hz = f;
        band_cfg.freq_end_hz = f + 500.0;
        let chirp = UltrasonicChirp::new(&band_cfg);
        let interval = band_cfg.interval_samples();
        // Transmit two identical chirps separated by `interval` and require periodic lock
        // (|tau_1 - tau_2| <= 4 samples) so random max-of-12k noise peaks never look like signal.
        let mut raw = sim.render_chirp_interval(&chirp, interval, 128);
        raw.extend(sim.render_chirp_interval(&chirp, interval + chirp.len() + 1600, 128));
        let (snr_db, peak_dbfs) = measure_band_direct_snr(&raw, &chirp, interval);
        subbands.push(SubbandProbeResult {
            freq_start_hz: f,
            freq_end_hz: f + 500.0,
            direct_snr_db: snr_db,
            direct_peak_dbfs: peak_dbfs,
        });
        f += 500.0;
    }

    // Best contiguous 3.0 kHz sub-band (6 consecutive 500 Hz slices).
    let mut best_start = base.freq_start_hz;
    let mut best_end = base.freq_end_hz;
    let mut best_snr = -120.0f32;
    if subbands.len() >= 6 {
        for win in subbands.windows(6) {
            let mean_snr = win.iter().map(|b| b.direct_snr_db).sum::<f32>() / 6.0;
            let s_hz = win[0].freq_start_hz;
            let e_hz = win[5].freq_end_hz;
            // Prefer default 18.5-21.5 kHz on near-ties (within 0.5 dB).
            let is_default = (s_hz - 18_500.0).abs() < 1.0;
            if mean_snr > best_snr + if is_default { -0.5 } else { 0.5 } {
                best_snr = mean_snr;
                best_start = s_hz;
                best_end = e_hz;
            }
        }
    }

    // Direct speaker->mic loopback must clear noise by >= 14 dB (beyond Rayleigh max-of-12k floor).
    let min_direct_snr = base.snr_threshold_db.max(14.0);
    let supported = best_snr >= min_direct_snr
        && subbands
            .iter()
            .any(|b| b.freq_start_hz >= best_start && b.freq_end_hz <= best_end && b.direct_peak_dbfs > -78.0);

    let reason = if supported {
        format!(
            "best 3 kHz sub-band {best_start:.0}-{best_end:.0} Hz at {best_snr:.1} dB SNR"
        )
    } else {
        format!(
            "loop SNR {best_snr:.1} dB below {min_direct_snr:.1} dB threshold"
        )
    };

    UltrasonicProbeReport {
        supported,
        capture_rate_hz: ULTRASONIC_RATE,
        hf_rolloff_db: sim.hf_rolloff_db,
        best_freq_start_hz: best_start,
        best_freq_end_hz: best_end,
        best_snr_db: best_snr,
        subbands,
        reason,
    }
}

/// Runs a deterministic offline probe at `hf_rolloff_db` (0 dB = ideal, -40 dB = brick-wall).
pub fn run_simulated_probe(cfg: &UltrasonicConfig, hf_rolloff_db: f32) -> UltrasonicProbeReport {
    let mut sim = RoomEchoSimulator {
        hf_rolloff_db,
        ..RoomEchoSimulator::default()
    };
    probe_subbands(cfg, &mut sim)
}

fn measure_band_direct_snr(
    raw: &[i16],
    chirp: &UltrasonicChirp,
    interval: usize,
) -> (f32, f32) {
    let mut hp = Vec::with_capacity(raw.len());
    let mut hpf = HighPass17k::new();
    for &s in raw {
        hp.push(hpf.process_sample(s as f32 / 32768.0));
    }
    let n = chirp.len();
    let search_end = interval.min(hp.len().saturating_sub(n));
    let correlate = |start: usize| -> f32 {
        let seg = &hp[start..start + n];
        let mut i = 0.0f32;
        let mut q = 0.0f32;
        for ((&x, &ti), &tq) in seg
            .iter()
            .zip(chirp.template_i.iter())
            .zip(chirp.template_q.iter())
        {
            i += x * ti;
            q += x * tq;
        }
        (i * i + q * q).sqrt()
    };

    let mut tau_0 = 0usize;
    let mut best = 0.0f32;
    for t in 0..search_end {
        let e = correlate(t);
        if e > best {
            best = e;
            tau_0 = t;
        }
    }
    // If a second chirp interval is present, verify periodic lock at `tau_0 + interval`
    // (real acoustic loopback repeats at exact period; random noise spikes do not).
    let locked_peak = if tau_0 + interval + n <= hp.len() {
        let lo = (tau_0 + interval).saturating_sub(4);
        let hi = (tau_0 + interval + 4).min(hp.len() - n);
        let mut second_best = 0.0f32;
        for t in lo..=hi {
            second_best = second_best.max(correlate(t));
        }
        best.min(second_best)
    } else {
        best
    };
    let peak_dbfs = amp_to_dbfs(locked_peak / chirp.rx_amp_scale.max(1e-6));

    // Measure quiet far-tail noise floor (lags 700..1500 past tau_0).
    let mut noise_vals = Vec::new();
    let tail_start = tau_0 + 700;
    let tail_end = (tau_0 + 1500).min(hp.len().saturating_sub(n));
    for t in (tail_start..tail_end).step_by(8) {
        noise_vals.push(correlate(t));
    }
    let nf = if noise_vals.is_empty() {
        1e-6
    } else {
        let mut scratch = Vec::new();
        median_bottom_half(&noise_vals, &mut scratch).max(1e-7)
    };
    let snr_db = if locked_peak > 0.0 {
        20.0 * (locked_peak / nf).log10()
    } else {
        -120.0
    };
    (snr_db, peak_dbfs)
}

#[inline]
pub(crate) fn lag_for_distance(distance_m: f32) -> usize {
    ((2.0 * distance_m.max(0.0) * ULTRASONIC_RATE as f32) / SPEED_OF_SOUND_MPS).round() as usize
}

#[inline]
pub(crate) fn distance_for_lag(lag_samples: usize) -> f32 {
    (lag_samples as f32 * SPEED_OF_SOUND_MPS) / (2.0 * ULTRASONIC_RATE as f32)
}

#[inline]
fn amp_to_dbfs(amp: f32) -> f32 {
    if amp <= 1e-6 {
        -120.0
    } else {
        (20.0 * amp.log10()).max(-120.0)
    }
}

fn median_bottom_half(vals: &[f32], scratch: &mut Vec<f32>) -> f32 {
    if vals.is_empty() {
        return 0.0;
    }
    scratch.clear();
    scratch.extend_from_slice(vals);
    scratch.sort_by(|a, b| a.total_cmp(b));
    let mid = scratch.len() / 2;
    scratch[mid]
}

fn rms_bottom_fraction(vals: &[f32], frac: f32, scratch: &mut Vec<f32>) -> f32 {
    if vals.is_empty() {
        return 0.0;
    }
    scratch.clear();
    scratch.extend_from_slice(vals);
    scratch.sort_by(|a, b| a.total_cmp(b));
    let count = ((scratch.len() as f32 * frac).round() as usize)
        .max(1)
        .min(scratch.len());
    let sum_sq: f32 = scratch[..count].iter().map(|&v| v * v).sum();
    (sum_sq / count as f32).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apm::Decimator48To16;

    fn run_sim_frames(
        det: &mut UltrasonicDetector,
        sim: &mut RoomEchoSimulator,
        chirp: &UltrasonicChirp,
        interval: usize,
        frames: usize,
    ) -> Vec<UltrasonicObservation> {
        let mut out = Vec::with_capacity(frames);
        for _ in 0..frames {
            let rx = sim.render_chirp_interval(chirp, interval, 120);
            if let Some(obs) = det.push_interleaved(&rx, 1) {
                out.push(obs);
            }
        }
        // Flush any buffered overlap frame by feeding one silent tail if needed.
        if out.len() < frames {
            let tail = sim.render_tx(&vec![0.0; chirp.len() + 1024]);
            if let Some(obs) = det.push_interleaved(&tail, 1) {
                out.push(obs);
            }
        }
        out
    }

    #[test]
    fn empty_room_with_speech_and_dmic_noise_has_zero_false_positives() {
        let cfg = UltrasonicConfig::default();
        let chirp = UltrasonicChirp::new(&cfg);
        let interval = cfg.interval_samples();
        let mut det = UltrasonicDetector::new(cfg);
        let mut sim = RoomEchoSimulator {
            noise_dbfs: -32.0,
            speech_interference: true,
            target: None,
            ..RoomEchoSimulator::with_seed(42)
        };

        let observations = run_sim_frames(&mut det, &mut sim, &chirp, interval, 32);
        assert!(observations.len() >= 30, "got {} observations", observations.len());
        let false_positives = observations.iter().filter(|o| o.detected).count();
        assert_eq!(
            false_positives, 0,
            "expected 0 false positives, got {false_positives}: {observations:?}"
        );
    }

    #[test]
    fn moving_person_approaching_detects_near_and_accurate_distance() {
        let cfg = UltrasonicConfig::default();
        let chirp = UltrasonicChirp::new(&cfg);
        let interval = cfg.interval_samples();
        let mut det = UltrasonicDetector::new(cfg);
        let mut sim = RoomEchoSimulator {
            noise_dbfs: -32.0,
            speech_interference: true,
            ..RoomEchoSimulator::with_seed(101)
        };

        // Calibrate baseline in empty room (6 chirps).
        let _ = run_sim_frames(&mut det, &mut sim, &chirp, interval, 6);

        // Walk smoothly from 1.80 m down to 0.55 m over 14 chirps.
        let mut last_obs = UltrasonicObservation::default();
        let mut saw_approaching = false;
        let steps = 14;
        for step in 0..steps {
            let d = 1.80 - (1.80 - 0.55) * (step as f32 / (steps - 1) as f32);
            sim.target = Some((d, 0.08));
            let rx = sim.render_chirp_interval(&chirp, interval, 120);
            if let Some(obs) = det.push_interleaved(&rx, 1) {
                last_obs = obs;
                if obs.approaching {
                    saw_approaching = true;
                }
            }
        }
        // Flush overlap with one more frame at 0.55 m.
        sim.target = Some((0.55, 0.08));
        let rx = sim.render_chirp_interval(&chirp, interval, 120);
        if let Some(obs) = det.push_interleaved(&rx, 1) {
            last_obs = obs;
            if obs.approaching {
                saw_approaching = true;
            }
        }

        assert!(last_obs.detected, "expected detected=true: {last_obs:?}");
        assert!(last_obs.near, "expected near=true at 0.55 m: {last_obs:?}");
        assert!(saw_approaching, "expected approaching=true during walk");
        let dist = last_obs.distance_m.expect("distance_m");
        assert!(
            (dist - 0.55).abs() <= 0.15,
            "expected distance within +-0.15 m of 0.55 m, got {dist:.3} m"
        );
    }

    #[test]
    fn stationary_person_stays_detected_for_20_chirps_then_clears_after_hold_ms() {
        let cfg = UltrasonicConfig {
            hold_ms: 1_000,
            interval_ms: 250,
            ..UltrasonicConfig::default()
        };
        let chirp = UltrasonicChirp::new(&cfg);
        let interval = cfg.interval_samples();
        let mut det = UltrasonicDetector::new(cfg);
        let mut sim = RoomEchoSimulator {
            noise_dbfs: -32.0,
            ..RoomEchoSimulator::with_seed(777)
        };

        // Calibrate baseline.
        let _ = run_sim_frames(&mut det, &mut sim, &chirp, interval, 6);

        // Stand still at 0.75 m for 22 chirps.
        sim.target = Some((0.75, 0.08));
        let stand_obs = run_sim_frames(&mut det, &mut sim, &chirp, interval, 22);
        // After confirmation (first 2 frames), every frame must remain detected & near.
        for obs in &stand_obs[2..] {
            assert!(
                obs.detected && obs.near,
                "stationary person must not adapt into baseline: {obs:?}"
            );
            let d = obs.distance_m.expect("distance_m");
            assert!((d - 0.75).abs() <= 0.15, "distance {d}");
        }

        // Person departs; hold_ms (1000 ms = 4 chirps) keeps detection briefly then clears.
        sim.target = None;
        let depart_obs = run_sim_frames(&mut det, &mut sim, &chirp, interval, 10);
        assert!(
            depart_obs[0].detected,
            "hysteresis should hold immediately after departure"
        );
        assert!(
            !depart_obs.last().unwrap().detected,
            "detection must clear after hold_ms expires: {:?}",
            depart_obs.last()
        );
    }

    #[test]
    fn decimator_48_to_16_attenuates_ultrasonic_chirp_by_at_least_35_db() {
        let cfg = UltrasonicConfig {
            amplitude_dbfs: -30.0,
            ..UltrasonicConfig::default()
        };
        let chirp = UltrasonicChirp::new(&cfg);
        // Synthesize full-scale 18.5-21.5 kHz chirp at 48 kHz (peak 32767).
        let full_scale: Vec<i16> = chirp
            .tx_i16
            .iter()
            .map(|&s| {
                let norm = s as f32 / (10f32.powf(-30.0 / 20.0) * 32767.0);
                (norm * 32767.0).round().clamp(-32768.0, 32767.0) as i16
            })
            .collect();

        // Repeat 5 chirps back-to-back to reach steady state.
        let mut input_48k = Vec::with_capacity(full_scale.len() * 5);
        for _ in 0..5 {
            input_48k.extend_from_slice(&full_scale);
        }
        let in_rms = (input_48k.iter().map(|&s| (s as f64 / 32768.0).powi(2)).sum::<f64>()
            / input_48k.len() as f64)
            .sqrt();

        let mut dec = Decimator48To16::new(ULTRASONIC_RATE);
        let mut out_16k = Vec::new();
        dec.push_interleaved(&input_48k, 1, &mut out_16k);
        let out_rms = (out_16k.iter().map(|&s| (s as f64).powi(2)).sum::<f64>()
            / out_16k.len().max(1) as f64)
            .sqrt();

        let atten_db = 20.0 * (in_rms / out_rms.max(1e-12)).log10();
        assert!(
            atten_db >= 35.0,
            "expected >= 35 dB ultrasonic attenuation in 16 kHz voice path, got {atten_db:.2} dB"
        );
    }

    #[test]
    fn simulated_probe_passes_flat_and_rejects_brickwall_rolloff() {
        let cfg = UltrasonicConfig::default();
        let pass = run_simulated_probe(&cfg, 0.0);
        assert!(pass.supported, "0 dB rolloff should be supported: {pass:?}");
        assert_eq!(pass.subbands.len(), 9);
        assert!(pass.best_snr_db >= cfg.snr_threshold_db);

        let fail = run_simulated_probe(&cfg, -40.0);
        assert!(!fail.supported, "-40 dB brick-wall must fail: {fail:?}");
    }
}
