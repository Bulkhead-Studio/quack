// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Unified 16 kHz STFT dual-microphone spatial front-end for Project Quack.
//!
//! Designed for Lenovo ThinkSmart View (`CD-18781Y`, dual PDM MEMS microphones `DMIC1` + `DMIC2`,
//! spacing `d ≈ 0.14 m`, 8× Cortex-A53 ARM64, 2 GB RAM) operating in reverberant, noisy kitchens
//! without heavy neural denoisers:
//!
//! - **Low-latency WOLA STFT:** `NFFT = 256` (`16 ms`), `HOP = 64` (`4 ms`, 75% overlap periodic
//!   sqrt-Hann COLA, `129` bins @ `62.5 Hz`, exact `16.0 ms` chunk-invariant algorithmic latency,
//!   zero steady-state heap allocations).
//! - **Hardware safety invariants:** per-channel 20 Hz DC blocker, dead/clipped single-mic
//!   failover (`LeftFallback` / `RightFallback` at `1.0×` unity gain surviving quiet pauses),
//!   and sustained inverted-polarity warning.
//! - **Sub-sample continuous-phase steering:** speech-band (`300–4500 Hz`) regularized 512-pt
//!   GCC-PHAT + noise-subtracted excess-SNR GCC-PHAT across `±8.0` samples (`±500 µs`), driving
//!   an exact continuous per-bin steering vector `d(k) = [1, exp(-j ω_k τ)]^T`.
//! - **VAD-frozen regularized 2×2 closed-form MVDR with 80 ms pre-onset rollback:** learns
//!   per-bin noise covariance `Φ_nn(k)` strictly during non-speech, non-playback, healthy-array
//!   idle; rolls back `80 ms` (`20` hops) on speech onset to eliminate target self-cancellation;
//!   and enforces frequency-shaped diagonal loading plus an analytic White Noise Gain (WNG) floor.
//! - **Unbiased Schwarz–Kellermann CDR post-filter:** uses physical `d = 0.14 m` isotropic diffuse
//!   coherence `sinc(2πfd/c)` and steered target coherence `exp(+jω_k τ)` for gentle, ASR-safe
//!   dereverberation and diffuse kitchen noise suppression.

use std::f32::consts::PI;

/// Native processing sample rate (`16 kHz`).
pub const SPATIAL_SAMPLE_RATE: u32 = 16_000;
/// STFT frame size (`256` samples = `16 ms` at 16 kHz).
pub const STFT_NFFT: usize = 256;
/// STFT hop size (`64` samples = `4 ms` at 16 kHz, 75% overlap, exact 5 hops per 20 ms frame).
pub const STFT_HOP: usize = 64;
/// Number of unique positive-frequency bins (`NFFT / 2 + 1 = 129`, `62.5 Hz` spacing).
pub const STFT_BINS: usize = STFT_NFFT / 2 + 1;
/// Algorithmic WOLA + streaming hop-buffer latency in 16 kHz samples (`NFFT = 256` = `16.0 ms`).
/// Constant and bit-identical across arbitrary call chunk sizes (`1`, `17`, `64`, `160`, `320`, `513`).
pub const SPATIAL_LATENCY_SAMPLES: usize = STFT_NFFT;
/// Zero-padded GCC-PHAT IFFT size (`512` points -> exact `0.5`-sample lag resolution).
const GCC_NFFT: usize = 512;
/// Maximum physical + margin inter-mic TDOA at 16 kHz (`±8` samples = `±500 µs` for `d = 14 cm`).
pub const MAX_TDOA_SAMPLES: f32 = 8.0;
/// Half-sample lag search radius (`±16` half-samples = `±8.0` samples @ 16 kHz).
const MAX_HALF_LAG: i32 = 16;
/// Speech-band low bin (`312.5 Hz` @ `62.5 Hz`/bin).
const SPEECH_BIN_LO: usize = 5;
/// Speech-band high bin (`4500 Hz` @ `62.5 Hz`/bin).
const SPEECH_BIN_HI: usize = 72;
/// Number of speech-band bins (`68`).
const SPEECH_BAND_BINS: usize = SPEECH_BIN_HI - SPEECH_BIN_LO + 1;
/// Hops per 20 ms analysis update (`320 / 64 = 5`).
const HOPS_PER_UPDATE: usize = 5;
/// Circular covariance rollback ring depth covering `80 ms` (`20 × 4 ms = 80 ms`).
const ROLLBACK_FRAMES: usize = 20;
/// Speed of sound in kitchen air (m/s).
const SPEED_OF_SOUND_MPS: f32 = 343.0;
/// Default ThinkSmart View dual-DMIC physical spacing (`14 cm`).
pub const DEFAULT_MIC_SPACING_M: f32 = 0.14;
/// Per-channel 20 Hz DC blocker pole at 16 kHz (`exp(-2π * 20 / 16000) ≈ 0.9922`).
const DC_BLOCK_R_16K: f32 = 0.9922;
/// Minimum per-channel mean-square energy (`~ -56 dBFS`) for GCC-PHAT steering.
const MIN_STEER_ENERGY: f32 = 2.5e-6;
/// Minimum normalized 68-bin GCC-PHAT peak (strictly above ~0.19 white-noise ceiling) to update TDOA.
const MIN_COHERENCE_UPDATE: f32 = 0.26;
/// Minimum normalized noise-subtracted excess-SNR GCC-PHAT peak to update TDOA over directional noise.
const MIN_SUBTRACTED_COHERENCE_UPDATE: f32 = 0.28;
/// Cross-spectrum EMA factor across 20 ms blocks (triples time-bandwidth product against trough jitter).
const GCC_EMA_ALPHA: f32 = 0.55;
/// Consecutive 20 ms blocks (`0.5 s`) required to latch or clear single-mic fault failover.
const DEAD_HOLD_BLOCKS: u32 = 25;
/// Noise covariance EMA factor per 4 ms hop (`tau ≈ 200 ms`, matching `0.96` at 8 ms hop).
const NOISE_COV_ALPHA: f32 = 0.98;
/// Minimum learned noise-only hops (`~80 ms`) before enabling MVDR and noise-subtracted DOA.
const MIN_NOISE_HOPS_FOR_MVDR: u32 = 20;
/// Internal onset guard hangover (`200 ms` = `50` hops).
const INTERNAL_GUARD_HANGOVER_HOPS: u32 = 50;
/// Continuous low-flux duration (`~1.5 s` = `375` hops) after which a constant new noise floor
/// (e.g. switching on a range hood from silence) releases the internal onset guard.
const STATIONARY_REACQUIRE_HOPS: u32 = 375;
/// Fast coherence PSD EMA (`tau ≈ 28 ms` at 4 ms hop) for Schwarz–Kellermann CDR.
const CDR_PSD_ALPHA: f32 = 0.86;
/// Asymmetric temporal gain smoothing on CDR post-filter (fast attack, smooth release).
const CDR_GAIN_ATTACK_ALPHA: f32 = 0.35;
const CDR_GAIN_RELEASE_ALPHA: f32 = 0.78;
/// Minimum `|Γ_s - Γ_n|^2` before trusting CDR separation (protects `< 250 Hz` warmth).
const CDR_MIN_DENOM_SQ: f32 = 0.06;

/// Health status of the dual-microphone array.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MicArrayHealth {
    /// Both DMIC channels are healthy and steered coherently.
    #[default]
    DualSteered,
    /// Right channel (`DMIC2`) appears dead/stuck; outputting healthy Left (`DMIC1`).
    LeftFallback,
    /// Left channel (`DMIC1`) appears dead/stuck; outputting healthy Right (`DMIC2`).
    RightFallback,
}

impl MicArrayHealth {
    /// Canonical lowercase identifier for zero-PII structured logs and turn traces.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DualSteered => "dual_steered",
            Self::LeftFallback => "left_fallback",
            Self::RightFallback => "right_fallback",
        }
    }
}

/// Configuration for [`DualMicSpatialProcessor`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpatialConfig {
    /// Physical spacing between `DMIC1` and `DMIC2` in meters (default `0.14` m).
    pub mic_spacing_m: f32,
    /// Enable VAD-frozen regularized 2×2 MVDR (when `false`, uses continuous-phase DAS).
    pub mvdr_enabled: bool,
    /// Enable Schwarz–Kellermann unbiased CDR dereverberation post-filter.
    pub cdr_enabled: bool,
    /// Conservative minimum gain floor for the CDR post-filter (`0.25..=1.0`, default `0.32`).
    pub cdr_g_min: f32,
    /// Over-subtraction / aggressiveness scalar `μ` in `CDR / (CDR + μ)` (default `0.85`).
    pub cdr_mu: f32,
    /// Minimum White Noise Gain floor in dB (default `-3.0` dB -> `||w||_2^2 <= 2.0`).
    pub wng_min_db: f32,
    /// Enable internal fast energy / whitened-Mahalanobis speech onset guard (default `true`).
    pub internal_onset_guard: bool,
}

impl Default for SpatialConfig {
    fn default() -> Self {
        Self {
            mic_spacing_m: DEFAULT_MIC_SPACING_M,
            mvdr_enabled: true,
            cdr_enabled: true,
            cdr_g_min: 0.32,
            cdr_mu: 0.85,
            wng_min_db: -3.0,
            internal_onset_guard: true,
        }
    }
}

impl SpatialConfig {
    /// Continuous-phase Delay-and-Sum only (reference baseline for A/B benchmarks).
    pub fn das_only() -> Self {
        Self {
            mvdr_enabled: false,
            cdr_enabled: false,
            ..Self::default()
        }
    }

    /// MVDR without CDR post-filter (for isolating directional nulling vs dereverberation).
    pub fn mvdr_only() -> Self {
        Self {
            mvdr_enabled: true,
            cdr_enabled: false,
            ..Self::default()
        }
    }

    /// Replaces any non-finite (`NaN`/`±Inf`) numeric field with its safe default and clamps all
    /// float parameters to valid physical and numerical bounds so `.clamp()` and downstream DSP
    /// arithmetic can never panic or emit `NaN`s (even when CDR is disabled).
    pub fn sanitized(mut self) -> Self {
        let def = Self::default();
        self.mic_spacing_m = if self.mic_spacing_m.is_finite() {
            self.mic_spacing_m.clamp(0.02, 0.50)
        } else {
            def.mic_spacing_m
        };
        self.wng_min_db = if self.wng_min_db.is_finite() {
            self.wng_min_db.clamp(-12.0, 2.5)
        } else {
            def.wng_min_db
        };
        self.cdr_g_min = if self.cdr_g_min.is_finite() {
            self.cdr_g_min.clamp(0.15, 1.0)
        } else {
            def.cdr_g_min
        };
        self.cdr_mu = if self.cdr_mu.is_finite() {
            self.cdr_mu.clamp(0.05, 2.0)
        } else {
            def.cdr_mu
        };
        self
    }

    fn wng_max_norm_sq(&self) -> f32 {
        let min_db = self.wng_min_db.clamp(-12.0, 2.5);
        10.0f32.powf(-min_db / 10.0).max(0.55)
    }
}

/// Zero-PII telemetry snapshot from [`DualMicSpatialProcessor`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SpatialTelemetry {
    /// Band-limited GCC-PHAT inter-mic directional coherence (`0.0..=1.0`).
    pub coherence: f32,
    /// Smoothed sub-sample inter-mic TDOA in 16 kHz samples (`-8.0..=+8.0`).
    pub tdoa_samples: f32,
    /// Estimated broadband MVDR noise suppression relative to DAS in dB (`>= 0.0`).
    pub mvdr_suppression_db: f32,
    /// Mean speech-band CDR post-filter gain (`cdr_g_min..=1.0`).
    pub cdr_avg_gain: f32,
    /// True when noise-covariance adaptation is currently frozen (speech or playback).
    pub noise_frozen: bool,
    /// Current hardware health state of the dual-mic array.
    pub health: MicArrayHealth,
    /// Learned idle noise-only hops currently backing MVDR covariance (`0` until settled).
    pub noise_hops: u32,
    /// Total `80 ms` pre-onset covariance rollbacks executed on speech transitions.
    pub rollbacks: u64,
    /// True when per-mic playback-gated AEC3 was active for this frame.
    pub aec_active: bool,
}

/// Bounded per-turn rollup tracking peak/worst-case spatial DSP metrics across an entire voice
/// turn so turn completion preserves barge-in AEC3 activity, peak MVDR nulling, TDOA at peak
/// coherence, minimum CDR gain, and hardware failovers even if quiet settles before turn finish.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpatialTurnWindow {
    pub latest: SpatialTelemetry,
    pub peak_mvdr_suppression_db: f32,
    pub peak_coherence: f32,
    pub tdoa_at_peak_coherence: f32,
    pub min_cdr_gain: f32,
    pub aec_active_any: bool,
    pub failover_any: bool,
    pub start_rollbacks: u64,
    pub frames: u64,
}

impl SpatialTurnWindow {
    /// Seeds a new turn rollup window from the first observed [`SpatialTelemetry`] sample.
    pub fn from_telemetry(t: SpatialTelemetry) -> Self {
        Self {
            latest: t,
            peak_mvdr_suppression_db: t.mvdr_suppression_db,
            peak_coherence: t.coherence,
            tdoa_at_peak_coherence: t.tdoa_samples,
            min_cdr_gain: t.cdr_avg_gain,
            aec_active_any: t.aec_active,
            failover_any: t.health != MicArrayHealth::DualSteered,
            start_rollbacks: t.rollbacks,
            frames: 1,
        }
    }

    /// Accumulates one 20 ms [`SpatialTelemetry`] sample into the active turn window.
    pub fn observe(&mut self, t: SpatialTelemetry) {
        self.latest = t;
        if t.mvdr_suppression_db > self.peak_mvdr_suppression_db {
            self.peak_mvdr_suppression_db = t.mvdr_suppression_db;
        }
        if t.coherence >= self.peak_coherence {
            self.peak_coherence = t.coherence;
            self.tdoa_at_peak_coherence = t.tdoa_samples;
        }
        if t.cdr_avg_gain < self.min_cdr_gain {
            self.min_cdr_gain = t.cdr_avg_gain;
        }
        self.aec_active_any |= t.aec_active;
        self.failover_any |= t.health != MicArrayHealth::DualSteered;
        self.frames = self.frames.saturating_add(1);
    }

    /// Additional 80 ms pre-onset covariance rollbacks triggered during this turn window.
    pub fn rollbacks_delta(&self) -> u64 {
        self.latest.rollbacks.saturating_sub(self.start_rollbacks)
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct DcBlocker {
    prev_x: f32,
    prev_y: f32,
    r: f32,
}

impl DcBlocker {
    pub(crate) fn new(sample_rate: u32) -> Self {
        let r = if sample_rate >= 32_000 {
            0.9974
        } else {
            DC_BLOCK_R_16K
        };
        Self {
            prev_x: 0.0,
            prev_y: 0.0,
            r,
        }
    }

    #[inline]
    pub(crate) fn step(&mut self, x: f32) -> f32 {
        let y = x - self.prev_x + self.r * self.prev_y;
        self.prev_x = x;
        self.prev_y = y;
        y
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Cov2x2 {
    r00: f32,
    r11: f32,
    r01_re: f32,
    r01_im: f32,
}

impl Cov2x2 {
    #[inline]
    fn trace(self) -> f32 {
        self.r00 + self.r11
    }
}

/// Precomputed radix-2 twiddle factors and bit-reversal table for zero-trig in-place FFTs.
struct Radix2Fft<const N: usize> {
    bit_rev: Box<[usize; N]>,
    cos_fwd: Box<[f32; N]>,
    sin_fwd: Box<[f32; N]>,
}

impl<const N: usize> Radix2Fft<N> {
    fn new() -> Self {
        assert!(N.is_power_of_two() && N >= 2);
        let mut bit_rev = Box::new([0usize; N]);
        let bits = N.trailing_zeros();
        for i in 0..N {
            bit_rev[i] = i.reverse_bits() >> (usize::BITS - bits);
        }
        let mut cos_fwd = Box::new([0.0f32; N]);
        let mut sin_fwd = Box::new([0.0f32; N]);
        for k in 0..N {
            let ang = -2.0 * PI * (k as f32) / (N as f32);
            let (s, c) = ang.sin_cos();
            cos_fwd[k] = c;
            sin_fwd[k] = s;
        }
        Self {
            bit_rev,
            cos_fwd,
            sin_fwd,
        }
    }

    fn process(&self, buf: &mut [(f32, f32); N], inverse: bool) {
        for i in 0..N {
            let j = self.bit_rev[i];
            if i < j {
                buf.swap(i, j);
            }
        }
        let mut len = 2usize;
        while len <= N {
            let half = len >> 1;
            let stride = N / len;
            let mut i = 0usize;
            while i < N {
                for k in 0..half {
                    let tw_idx = k * stride;
                    let wr = self.cos_fwd[tw_idx];
                    let wi = if inverse {
                        -self.sin_fwd[tw_idx]
                    } else {
                        self.sin_fwd[tw_idx]
                    };
                    let (ur, ui) = buf[i + k];
                    let (vr, vi) = buf[i + k + half];
                    let tr = vr * wr - vi * wi;
                    let ti = vr * wi + vi * wr;
                    buf[i + k] = (ur + tr, ui + ti);
                    buf[i + k + half] = (ur - tr, ui - ti);
                }
                i += len;
            }
            len <<= 1;
        }
        if inverse {
            let inv_n = 1.0 / (N as f32);
            for slot in buf.iter_mut() {
                slot.0 *= inv_n;
                slot.1 *= inv_n;
            }
        }
    }
}

/// Stateful 16 kHz dual-microphone STFT spatial front-end (GCC-PHAT + VAD-frozen 2×2 MVDR
/// with 80 ms pre-onset rollback + Schwarz–Kellermann CDR post-filter).
pub struct DualMicSpatialProcessor {
    cfg: SpatialConfig,
    wng_max_norm_sq: f32,
    // Precomputed tables (allocated once, zero per-frame allocations)
    fft256: Radix2Fft<STFT_NFFT>,
    fft512: Radix2Fft<GCC_NFFT>,
    win_a: [f32; STFT_NFFT],
    win_s: [f32; STFT_NFFT],
    /// Diffuse noise field coherence `sinc(2π f_k d / c)` per bin.
    gamma_diffuse: [f32; STFT_BINS],
    /// Frequency-shaped MVDR diagonal loading factor per bin.
    diag_load_factor: [f32; STFT_BINS],

    // Per-channel DC blockers
    dc0: DcBlocker,
    dc1: DcBlocker,

    // STFT sliding analysis & WOLA synthesis state
    in_l: [f32; STFT_NFFT],
    in_r: [f32; STFT_NFFT],
    ola: [f32; STFT_NFFT],
    hop_l: [f32; STFT_HOP],
    hop_r: [f32; STFT_HOP],
    hop_fill: usize,
    out_fifo: [i16; STFT_HOP],
    out_read: usize,
    out_avail: usize,

    // Fixed scratch buffers (zero heap allocation per hop)
    fft_buf: [(f32, f32); STFT_NFFT],
    gcc_buf: [(f32, f32); GCC_NFFT],
    x0_spec: [(f32, f32); STFT_BINS],
    x1_spec: [(f32, f32); STFT_BINS],
    cdr_gain_raw: [f32; STFT_BINS],
    cdr_gain_smooth: [f32; STFT_BINS],

    // Noise cross-spectral covariance & 80 ms circular pre-onset rollback ring
    noise_cov: [Cov2x2; STFT_BINS],
    cov_ring: Box<[[Cov2x2; STFT_BINS]; ROLLBACK_FRAMES]>,
    cov_ring_hops: [u32; ROLLBACK_FRAMES],
    cov_ring_wr: usize,
    cov_ring_valid: usize,
    noise_hops_learned: u32,
    prev_speech_frozen: bool,

    // Fast smoothed stereo PSD for Schwarz–Kellermann CDR & post-MVDR output PSD
    cdr_psd: [Cov2x2; STFT_BINS],
    post_mvdr_psd: [f32; STFT_BINS],
    noise_is_directional: bool,
    noise_lag: f32,
    has_speech_lag_lock: bool,

    // 20 ms block accumulators + short EMA for noise-subtracted & raw GCC-PHAT DOA + health
    hops_in_block: usize,
    block_e0: f64,
    block_e1: f64,
    block_clip0: usize,
    block_clip1: usize,
    block_samples: usize,
    raw_clip0: usize,
    raw_clip1: usize,
    raw_clip_frames: usize,
    acc_p10: [(f32, f32); SPEECH_BAND_BINS],
    acc_p00: [f32; SPEECH_BAND_BINS],
    acc_p11: [f32; SPEECH_BAND_BINS],
    ema_p10: [(f32, f32); SPEECH_BAND_BINS],
    ema_p00: [f32; SPEECH_BAND_BINS],
    ema_p11: [f32; SPEECH_BAND_BINS],
    ema_initialized: bool,

    // Internal fast speech onset guard (for standalone callers without external VAD)
    base_speech_energy: f32,
    energy_ema_short: f32,
    energy_var_ema: f32,
    whitened_ema: f32,
    internal_speech_hangover: u32,
    internal_high_streak: u32,
    internal_init_hops: u32,
    reacquire_hold_until_mvdr: bool,

    // Steering, health, and telemetry
    smoothed_lag: f32,
    has_lag_lock: bool,
    onset_fast_steer_blocks: u8,
    last_coherence: f32,
    last_mvdr_suppression_db: f32,
    last_cdr_avg_gain: f32,
    last_noise_frozen: bool,
    last_playback_active: bool,
    ch0_dead_streak: u32,
    ch1_dead_streak: u32,
    ch0_healthy_streak: u32,
    ch1_healthy_streak: u32,
    health: MicArrayHealth,
    logged_fallback: bool,
    inverted_polarity_streak: u32,
    polarity_warned: bool,
    rollback_count: u64,
}

impl Default for DualMicSpatialProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl DualMicSpatialProcessor {
    /// Creates a 16 kHz spatial front-end with production kitchen defaults.
    pub fn new() -> Self {
        Self::with_config(SpatialConfig::default())
    }

    /// Creates a 16 kHz spatial front-end with explicit configuration (for A/B benchmarks).
    pub fn with_config(cfg: SpatialConfig) -> Self {
        let cfg = cfg.sanitized();
        let mut win_a = [0.0f32; STFT_NFFT];
        let mut win_s = [0.0f32; STFT_NFFT];
        for n in 0..STFT_NFFT {
            let w = (PI * (n as f32) / (STFT_NFFT as f32)).sin();
            win_a[n] = w;
            // 75% overlap (4 overlapping frames): sum_m sin^2(theta + m*pi/4) == 2.0 exactly.
            win_s[n] = 0.5 * w;
        }

        let mut gamma_diffuse = [0.0f32; STFT_BINS];
        let mut diag_load_factor = [0.0f32; STFT_BINS];
        let d = cfg.mic_spacing_m.clamp(0.02, 0.50);
        for k in 0..STFT_BINS {
            let freq = (k as f32) * (SPATIAL_SAMPLE_RATE as f32) / (STFT_NFFT as f32);
            let x = 2.0 * PI * freq * d / SPEED_OF_SOUND_MPS;
            gamma_diffuse[k] = if x < 1e-4 { 1.0 } else { x.sin() / x };

            // Frequency-shaped diagonal loading: protect sub-400 Hz MEMS self-noise while
            // keeping deep spatial nulls available across the 450..6000 Hz range-hood band.
            diag_load_factor[k] = if freq <= 250.0 {
                0.25
            } else if freq < 450.0 {
                let t = (freq - 250.0) / 200.0;
                0.25 + t * (0.015 - 0.25)
            } else {
                0.015
            };
        }

        Self {
            wng_max_norm_sq: cfg.wng_max_norm_sq(),
            cfg,
            fft256: Radix2Fft::new(),
            fft512: Radix2Fft::new(),
            win_a,
            win_s,
            gamma_diffuse,
            diag_load_factor,
            dc0: DcBlocker::new(SPATIAL_SAMPLE_RATE),
            dc1: DcBlocker::new(SPATIAL_SAMPLE_RATE),
            in_l: [0.0; STFT_NFFT],
            in_r: [0.0; STFT_NFFT],
            ola: [0.0; STFT_NFFT],
            hop_l: [0.0; STFT_HOP],
            hop_r: [0.0; STFT_HOP],
            hop_fill: 0,
            out_fifo: [0; STFT_HOP],
            out_read: 0,
            out_avail: STFT_HOP,
            fft_buf: [(0.0, 0.0); STFT_NFFT],
            gcc_buf: [(0.0, 0.0); GCC_NFFT],
            x0_spec: [(0.0, 0.0); STFT_BINS],
            x1_spec: [(0.0, 0.0); STFT_BINS],
            cdr_gain_raw: [1.0; STFT_BINS],
            cdr_gain_smooth: [1.0; STFT_BINS],
            noise_cov: [Cov2x2::default(); STFT_BINS],
            cov_ring: Box::new([[Cov2x2::default(); STFT_BINS]; ROLLBACK_FRAMES]),
            cov_ring_hops: [0; ROLLBACK_FRAMES],
            cov_ring_wr: 0,
            cov_ring_valid: 0,
            noise_hops_learned: 0,
            prev_speech_frozen: false,
            cdr_psd: [Cov2x2::default(); STFT_BINS],
            post_mvdr_psd: [0.0; STFT_BINS],
            noise_is_directional: false,
            noise_lag: 0.0,
            has_speech_lag_lock: false,
            hops_in_block: 0,
            block_e0: 0.0,
            block_e1: 0.0,
            block_clip0: 0,
            block_clip1: 0,
            block_samples: 0,
            raw_clip0: 0,
            raw_clip1: 0,
            raw_clip_frames: 0,
            acc_p10: [(0.0, 0.0); SPEECH_BAND_BINS],
            acc_p00: [0.0; SPEECH_BAND_BINS],
            acc_p11: [0.0; SPEECH_BAND_BINS],
            ema_p10: [(0.0, 0.0); SPEECH_BAND_BINS],
            ema_p00: [0.0; SPEECH_BAND_BINS],
            ema_p11: [0.0; SPEECH_BAND_BINS],
            ema_initialized: false,
            base_speech_energy: 0.0,
            energy_ema_short: 0.0,
            energy_var_ema: 0.0,
            whitened_ema: 2.0,
            internal_speech_hangover: 0,
            internal_high_streak: 0,
            internal_init_hops: 0,
            reacquire_hold_until_mvdr: false,
            smoothed_lag: 0.0,
            has_lag_lock: false,
            onset_fast_steer_blocks: 0,
            last_coherence: 0.0,
            last_mvdr_suppression_db: 0.0,
            last_cdr_avg_gain: 1.0,
            last_noise_frozen: false,
            last_playback_active: false,
            ch0_dead_streak: 0,
            ch1_dead_streak: 0,
            ch0_healthy_streak: 0,
            ch1_healthy_streak: 0,
            health: MicArrayHealth::DualSteered,
            logged_fallback: false,
            inverted_polarity_streak: 0,
            polarity_warned: false,
            rollback_count: 0,
        }
    }

    pub fn config(&self) -> SpatialConfig {
        self.cfg
    }

    /// Algorithmic processing latency in 16 kHz samples (`256` samples = `16.0 ms`).
    pub const fn algorithmic_latency_samples(&self) -> usize {
        SPATIAL_LATENCY_SAMPLES
    }

    /// Current zero-PII spatial telemetry snapshot.
    pub fn telemetry(&self) -> SpatialTelemetry {
        SpatialTelemetry {
            coherence: self.last_coherence,
            tdoa_samples: self.smoothed_lag,
            mvdr_suppression_db: self.last_mvdr_suppression_db,
            cdr_avg_gain: self.last_cdr_avg_gain,
            noise_frozen: self.last_noise_frozen,
            health: self.health,
            noise_hops: self.noise_hops_learned,
            rollbacks: self.rollback_count,
            aec_active: self.last_playback_active,
        }
    }

    pub fn last_coherence(&self) -> f32 {
        self.last_coherence
    }

    pub fn last_lag_samples(&self) -> f32 {
        self.smoothed_lag
    }

    pub fn health(&self) -> MicArrayHealth {
        self.health
    }

    pub fn inverted_polarity_suspected(&self) -> bool {
        self.polarity_warned
    }

    /// Number of 80 ms pre-onset covariance rollbacks executed (for telemetry/tests).
    pub fn rollback_count(&self) -> u64 {
        self.rollback_count
    }

    /// Number of noise-only hops absorbed into the MVDR covariance estimate.
    pub fn noise_hops_learned(&self) -> u32 {
        self.noise_hops_learned
    }

    /// Records raw pre-decimation (e.g. 48 kHz) per-channel rail-clipping counts so alternating
    /// Nyquist rail faults (`32767 / -32768`) attenuated by the 63-tap Kaiser FIR still trigger
    /// clean single-mic failover.
    pub fn note_raw_clip_counts(&mut self, clip0: usize, clip1: usize, frames: usize) {
        self.raw_clip0 = self.raw_clip0.saturating_add(clip0);
        self.raw_clip1 = self.raw_clip1.saturating_add(clip1);
        self.raw_clip_frames = self.raw_clip_frames.saturating_add(frames);
    }

    /// Zero-allocation stereo 16 kHz processing writing exact `left.len().min(right.len())`
    /// samples into `out` with constant `16.0 ms` (`256`-sample) chunk-invariant algorithmic latency.
    pub fn process_stereo_16k_into(
        &mut self,
        left: &[i16],
        right: &[i16],
        external_speech_active: bool,
        playback_active: bool,
        out: &mut [i16],
    ) {
        let n = left.len().min(right.len()).min(out.len());
        if n > 0 {
            self.last_playback_active = playback_active;
        }
        let mut i = 0usize;

        // Loop invariant: `self.out_avail + self.hop_fill == STFT_HOP` before every sample,
        // guaranteeing bit-identical output and constant 256-sample latency for any chunking.
        while self.hop_fill == 0
            && self.out_read == 0
            && self.out_avail == STFT_HOP
            && i + STFT_HOP <= n
        {
            out[i..i + STFT_HOP].copy_from_slice(&self.out_fifo);
            for j in 0..STFT_HOP {
                let s0 = left[i + j];
                let s1 = right[i + j];
                if s0.unsigned_abs() >= 32_760 {
                    self.block_clip0 += 1;
                }
                if s1.unsigned_abs() >= 32_760 {
                    self.block_clip1 += 1;
                }
                let y0 = self.dc0.step(s0 as f32 / 32768.0);
                let y1 = self.dc1.step(s1 as f32 / 32768.0);
                self.block_e0 += (y0 as f64) * (y0 as f64);
                self.block_e1 += (y1 as f64) * (y1 as f64);
                self.hop_l[j] = y0;
                self.hop_r[j] = y1;
            }
            self.block_samples += STFT_HOP;
            self.process_hop(external_speech_active, playback_active);
            i += STFT_HOP;
        }

        while i < n {
            let s0 = left[i];
            let s1 = right[i];
            if s0.unsigned_abs() >= 32_760 {
                self.block_clip0 += 1;
            }
            if s1.unsigned_abs() >= 32_760 {
                self.block_clip1 += 1;
            }
            let y0 = self.dc0.step(s0 as f32 / 32768.0);
            let y1 = self.dc1.step(s1 as f32 / 32768.0);
            self.block_e0 += (y0 as f64) * (y0 as f64);
            self.block_e1 += (y1 as f64) * (y1 as f64);
            self.block_samples += 1;

            out[i] = self.out_fifo[self.out_read];
            self.out_read += 1;
            self.out_avail -= 1;

            self.hop_l[self.hop_fill] = y0;
            self.hop_r[self.hop_fill] = y1;
            self.hop_fill += 1;

            if self.hop_fill == STFT_HOP {
                self.hop_fill = 0;
                self.process_hop(external_speech_active, playback_active);
            }
            i += 1;
        }
    }

    /// Appends processed 16 kHz mono samples from separate Left and Right 16 kHz channels.
    pub fn process_stereo_16k(
        &mut self,
        left: &[i16],
        right: &[i16],
        external_speech_active: bool,
        playback_active: bool,
        out: &mut Vec<i16>,
    ) {
        let n = left.len().min(right.len());
        let start = out.len();
        out.resize(start + n, 0);
        self.process_stereo_16k_into(
            &left[..n],
            &right[..n],
            external_speech_active,
            playback_active,
            &mut out[start..start + n],
        );
    }

    /// Processes interleaved 16 kHz capture (`channels == 1` or `2`) into `out`.
    pub fn process_interleaved_16k(
        &mut self,
        interleaved: &[i16],
        channels: usize,
        external_speech_active: bool,
        playback_active: bool,
        out: &mut Vec<i16>,
    ) {
        let ch = channels.max(1);
        if ch == 1 {
            out.reserve(interleaved.len());
            for &s in interleaved {
                let y = self.dc0.step(s as f32 / 32768.0);
                out.push(f32_to_i16(y));
            }
            self.last_coherence = 1.0;
            return;
        }
        let frames = interleaved.len() / ch;
        if frames == 0 {
            return;
        }
        self.last_playback_active = playback_active;
        out.reserve(frames);
        let mut i = 0usize;
        while self.hop_fill == 0
            && self.out_read == 0
            && self.out_avail == STFT_HOP
            && i + STFT_HOP <= frames
        {
            out.extend_from_slice(&self.out_fifo);
            for j in 0..STFT_HOP {
                let base = (i + j) * ch;
                let s0 = interleaved[base];
                let s1 = interleaved[base + 1];
                if s0.unsigned_abs() >= 32_760 {
                    self.block_clip0 += 1;
                }
                if s1.unsigned_abs() >= 32_760 {
                    self.block_clip1 += 1;
                }
                let y0 = self.dc0.step(s0 as f32 / 32768.0);
                let y1 = self.dc1.step(s1 as f32 / 32768.0);
                self.block_e0 += (y0 as f64) * (y0 as f64);
                self.block_e1 += (y1 as f64) * (y1 as f64);
                self.hop_l[j] = y0;
                self.hop_r[j] = y1;
            }
            self.block_samples += STFT_HOP;
            self.process_hop(external_speech_active, playback_active);
            i += STFT_HOP;
        }
        for chunk in interleaved[i * ch..].chunks_exact(ch) {
            let s0 = chunk[0];
            let s1 = chunk[1];
            if s0.unsigned_abs() >= 32_760 {
                self.block_clip0 += 1;
            }
            if s1.unsigned_abs() >= 32_760 {
                self.block_clip1 += 1;
            }
            let y0 = self.dc0.step(s0 as f32 / 32768.0);
            let y1 = self.dc1.step(s1 as f32 / 32768.0);
            self.block_e0 += (y0 as f64) * (y0 as f64);
            self.block_e1 += (y1 as f64) * (y1 as f64);
            self.block_samples += 1;

            out.push(self.out_fifo[self.out_read]);
            self.out_read += 1;
            self.out_avail -= 1;

            self.hop_l[self.hop_fill] = y0;
            self.hop_r[self.hop_fill] = y1;
            self.hop_fill += 1;
            if self.hop_fill == STFT_HOP {
                self.hop_fill = 0;
                self.process_hop(external_speech_active, playback_active);
            }
        }
    }

    /// Processes exactly one 64-sample (`4 ms`) STFT hop with zero heap allocations.
    fn process_hop(&mut self, external_speech_active: bool, playback_active: bool) {
        self.last_playback_active = playback_active;
        // 1. Slide 256-sample analysis buffers by 64 samples.
        self.in_l.copy_within(STFT_HOP.., 0);
        self.in_l[STFT_NFFT - STFT_HOP..].copy_from_slice(&self.hop_l);
        self.in_r.copy_within(STFT_HOP.., 0);
        self.in_r[STFT_NFFT - STFT_HOP..].copy_from_slice(&self.hop_r);

        // 2. Pack both real channels into one complex 256-pt FFT: z[n] = w_a[n]*(L[n] + j*R[n]).
        for n in 0..STFT_NFFT {
            let w = self.win_a[n];
            self.fft_buf[n] = (self.in_l[n] * w, self.in_r[n] * w);
        }
        self.fft256.process(&mut self.fft_buf, false);

        // Unpack exact spectra X0[0..=128] and X1[0..=128].
        self.x0_spec[0] = (self.fft_buf[0].0, 0.0);
        self.x1_spec[0] = (self.fft_buf[0].1, 0.0);
        let nyq = STFT_NFFT / 2;
        self.x0_spec[nyq] = (self.fft_buf[nyq].0, 0.0);
        self.x1_spec[nyq] = (self.fft_buf[nyq].1, 0.0);
        for k in 1..nyq {
            let (zkr, zki) = self.fft_buf[k];
            let (zmr, zmi) = self.fft_buf[STFT_NFFT - k];
            self.x0_spec[k] = (0.5 * (zkr + zmr), 0.5 * (zki - zmi));
            self.x1_spec[k] = (0.5 * (zki + zmi), 0.5 * (zmr - zkr));
        }

        // 3. Evaluate internal fast speech-onset guard BEFORE deciding noise update gate.
        let internal_speech = if self.cfg.internal_onset_guard {
            self.update_internal_onset_guard(external_speech_active, playback_active)
        } else {
            false
        };
        let speech_active = external_speech_active || internal_speech;

        // 4. Pre-onset 80 ms covariance rollback on `false -> true` speech transition.
        if speech_active && !self.prev_speech_frozen {
            self.onset_fast_steer_blocks = 4;
            self.ema_initialized = false;
            if self.cov_ring_valid > 0 {
                let restore_idx = if self.cov_ring_valid >= ROLLBACK_FRAMES {
                    self.cov_ring_wr
                } else {
                    0
                };
                self.noise_cov.copy_from_slice(&self.cov_ring[restore_idx]);
                self.noise_hops_learned = self.cov_ring_hops[restore_idx];
                // Invalidate newer speech-contaminated snapshots so a second onset shortly
                // afterward can never restore discarded hops from onset 1.
                self.cov_ring_valid = 0;
                self.cov_ring_wr = 0;
                self.rollback_count = self.rollback_count.saturating_add(1);
            }
        }
        self.prev_speech_frozen = speech_active;

        // 5. Strict noise-only covariance update gate.
        let allow_noise_update =
            !speech_active && !playback_active && self.health == MicArrayHealth::DualSteered;
        self.last_noise_frozen = !allow_noise_update;

        if allow_noise_update {
            let init = self.noise_hops_learned == 0;
            if !init {
                // Snapshot non-zero pre-update covariance and hop count so oldest ring entry is
                // 80 ms earlier.
                self.cov_ring[self.cov_ring_wr].copy_from_slice(&self.noise_cov);
                self.cov_ring_hops[self.cov_ring_wr] = self.noise_hops_learned;
                self.cov_ring_wr = (self.cov_ring_wr + 1) % ROLLBACK_FRAMES;
                if self.cov_ring_valid < ROLLBACK_FRAMES {
                    self.cov_ring_valid += 1;
                }
            }
            let a = if self.noise_hops_learned < 10 {
                (self.noise_hops_learned as f32) / (self.noise_hops_learned as f32 + 1.0)
            } else {
                NOISE_COV_ALPHA
            };
            let b = 1.0 - a;
            for k in 0..STFT_BINS {
                let (x0r, x0i) = self.x0_spec[k];
                let (x1r, x1i) = self.x1_spec[k];
                let p00 = x0r * x0r + x0i * x0i;
                let p11 = x1r * x1r + x1i * x1i;
                // X0 * conj(X1) = (x0r + j*x0i)(x1r - j*x1i)
                let p01_re = x0r * x1r + x0i * x1i;
                let p01_im = x0i * x1r - x0r * x1i;
                let c = &mut self.noise_cov[k];
                if init {
                    c.r00 = p00;
                    c.r11 = p11;
                    c.r01_re = p01_re;
                    c.r01_im = p01_im;
                } else {
                    c.r00 = a * c.r00 + b * p00;
                    c.r11 = a * c.r11 + b * p11;
                    c.r01_re = a * c.r01_re + b * p01_re;
                    c.r01_im = a * c.r01_im + b * p01_im;
                }
            }
            self.noise_hops_learned = self.noise_hops_learned.saturating_add(1);
            if init {
                self.cov_ring[0].copy_from_slice(&self.noise_cov);
                self.cov_ring_hops[0] = self.noise_hops_learned;
                self.cov_ring_wr = 1 % ROLLBACK_FRAMES;
                self.cov_ring_valid = 1;
            }
        }

        // 6. Accumulate 20 ms speech-band cross-spectrum and per-channel PSD for DOA tracking.
        let mvdr_ready = self.cfg.mvdr_enabled
            && self.noise_hops_learned >= MIN_NOISE_HOPS_FOR_MVDR
            && self.health == MicArrayHealth::DualSteered;
        if mvdr_ready
            || (!self.cfg.mvdr_enabled && self.noise_hops_learned >= MIN_NOISE_HOPS_FOR_MVDR)
            || external_speech_active
        {
            self.reacquire_hold_until_mvdr = false;
        }
        for (bi, k) in (SPEECH_BIN_LO..=SPEECH_BIN_HI).enumerate() {
            let (x0r, x0i) = self.x0_spec[k];
            let (x1r, x1i) = self.x1_spec[k];
            // X1 * conj(X0) = (x1r + j*x1i)(x0r - j*x0i)
            self.acc_p10[bi].0 += x1r * x0r + x1i * x0i;
            self.acc_p10[bi].1 += x1i * x0r - x1r * x0i;
            self.acc_p00[bi] += x0r * x0r + x0i * x0i;
            self.acc_p11[bi] += x1r * x1r + x1i * x1i;
        }

        self.hops_in_block += 1;
        if self.hops_in_block >= HOPS_PER_UPDATE {
            self.finish_20ms_block(mvdr_ready, speech_active, playback_active);
        }

        // 7. Update fast stereo PSD for Schwarz–Kellermann CDR post-filter.
        for k in 0..STFT_BINS {
            let (x0r, x0i) = self.x0_spec[k];
            let (x1r, x1i) = self.x1_spec[k];
            let p00 = x0r * x0r + x0i * x0i;
            let p11 = x1r * x1r + x1i * x1i;
            let p01_re = x0r * x1r + x0i * x1i;
            let p01_im = x0i * x1r - x0r * x1i;
            let c = &mut self.cdr_psd[k];
            c.r00 = CDR_PSD_ALPHA * c.r00 + (1.0 - CDR_PSD_ALPHA) * p00;
            c.r11 = CDR_PSD_ALPHA * c.r11 + (1.0 - CDR_PSD_ALPHA) * p11;
            c.r01_re = CDR_PSD_ALPHA * c.r01_re + (1.0 - CDR_PSD_ALPHA) * p01_re;
            c.r01_im = CDR_PSD_ALPHA * c.r01_im + (1.0 - CDR_PSD_ALPHA) * p01_im;
        }

        // 8. Spatial beamforming (continuous-phase MVDR or DAS / single-mic failover) + CDR.
        let (pb_e0, pb_e1) = if playback_active && self.health == MicArrayHealth::DualSteered {
            let mut e0 = 0.0f32;
            let mut e1 = 0.0f32;
            for k in SPEECH_BIN_LO..=SPEECH_BIN_HI {
                let c = self.cdr_psd[k];
                e0 += c.r00;
                e1 += c.r11;
            }
            (e0, e1)
        } else {
            (0.0, 0.0)
        };
        let pb_balanced = !playback_active
            || (pb_e0 > 1e-10
                && pb_e1 > 1e-10
                && pb_e0 >= 0.12 * pb_e1
                && pb_e1 >= 0.12 * pb_e0);
        let use_mvdr = self.cfg.mvdr_enabled
            && self.noise_hops_learned >= MIN_NOISE_HOPS_FOR_MVDR
            && self.health == MicArrayHealth::DualSteered
            && pb_balanced;
        // Bypass CDR while playback/AEC3 is active so independent per-mic AEC3 residual echo
        // suppressors never get double-attenuated during human double-talk barge-in.
        let use_cdr =
            self.cfg.cdr_enabled && !playback_active && self.health == MicArrayHealth::DualSteered;
        let g_min_eff = self.cfg.cdr_g_min.clamp(0.15, 1.0);
        let tau = self.smoothed_lag;

        // During active playback without MVDR, gently weight toward the less AEC3-suppressed
        // channel (bounded +/-3 dB MRC, summing to 1.0 -> exact distortionless steering) so the
        // mic farther from the Portrait speaker pedestal boosts double-talk barge-in clarity.
        let (das_w0, das_w1) = if playback_active && !use_mvdr {
            if pb_e0 > 1e-10 && pb_e1 > 1e-10 {
                let ratio = (pb_e0 / pb_e1).sqrt().clamp(0.55, 1.80);
                let inv = 1.0 / (1.0 + ratio);
                (ratio * inv, inv)
            } else {
                (0.5, 0.5)
            }
        } else {
            (0.5, 0.5)
        };

        let mut das_noise_sum = 0.0f32;
        let mut mvdr_noise_sum = 0.0f32;

        for k in 0..STFT_BINS {
            let (x0r, x0i) = self.x0_spec[k];
            let (x1r, x1i) = self.x1_spec[k];

            match self.health {
                MicArrayHealth::LeftFallback => {
                    self.fft_buf[k] = (x0r, x0i);
                    self.cdr_gain_raw[k] = 1.0;
                }
                MicArrayHealth::RightFallback => {
                    self.fft_buf[k] = (x1r, x1i);
                    self.cdr_gain_raw[k] = 1.0;
                }
                MicArrayHealth::DualSteered => {
                    let omega = 2.0 * PI * (k as f32) / (STFT_NFFT as f32);
                    // d(k) = [1, exp(-j * omega * tau)]^T = [1, dr + j*di]
                    let (sin_wt, cos_wt) = (omega * tau).sin_cos();
                    let dr = cos_wt;
                    let di = -sin_wt;

                    let (w0r, w0i, w1r, w1i) = if use_mvdr {
                        self.compute_mvdr_weights(k, dr, di)
                    } else {
                        (das_w0, 0.0, das_w1 * dr, das_w1 * di)
                    };

                    // Y_out = conj(w0) * X0 + conj(w1) * X1
                    let out_r = (w0r * x0r + w0i * x0i) + (w1r * x1r + w1i * x1i);
                    let out_i = (w0r * x0i - w0i * x0r) + (w1r * x1i - w1i * x1r);
                    self.fft_buf[k] = (out_r, out_i);

                    let mut post_mvdr_xi = 0.0f32;
                    if use_mvdr && (SPEECH_BIN_LO..=SPEECH_BIN_HI).contains(&k) {
                        let cov = self.noise_cov[k];
                        let p_das = (0.25
                            * (cov.r00 + cov.r11 + 2.0 * (cov.r01_re * dr - cov.r01_im * di)))
                            .max(1e-12);
                        let p_mvdr = quad_form_2x2(w0r, w0i, w1r, w1i, cov).max(1e-12);
                        das_noise_sum += p_das;
                        mvdr_noise_sum += p_mvdr;
                        let out_p = out_r * out_r + out_i * out_i;
                        let sm_out_p =
                            CDR_PSD_ALPHA * self.post_mvdr_psd[k] + (1.0 - CDR_PSD_ALPHA) * out_p;
                        self.post_mvdr_psd[k] = sm_out_p;
                        post_mvdr_xi = (sm_out_p / p_mvdr - 1.0).max(0.0);
                    }

                    if use_cdr {
                        // Target coherence Gamma_s = exp(+j * omega * tau) = (cos_wt, +sin_wt).
                        self.cdr_gain_raw[k] = self.compute_cdr_raw_gain(
                            k,
                            cos_wt,
                            sin_wt,
                            use_mvdr && self.noise_is_directional,
                            post_mvdr_xi,
                            g_min_eff,
                        );
                    } else {
                        self.cdr_gain_raw[k] = 1.0;
                    }
                }
            }
        }

        if use_mvdr && das_noise_sum > 1e-10 && mvdr_noise_sum > 1e-12 {
            let supp = (10.0 * (das_noise_sum / mvdr_noise_sum).log10()).clamp(0.0, 30.0);
            self.last_mvdr_suppression_db = 0.85 * self.last_mvdr_suppression_db + 0.15 * supp;
        } else {
            self.last_mvdr_suppression_db *= 0.9;
        }

        // Second pass: 3-bin frequency smoothing + asymmetric temporal smoothing on CDR gain
        // (snaps straight to 1.0 unity on hop 0 when CDR is bypassed for playback or failover).
        let mut cdr_band_sum = 0.0f32;
        for k in 0..STFT_BINS {
            let g = if use_cdr {
                let g_freq = if k >= 1 && k + 1 < STFT_BINS {
                    0.15 * self.cdr_gain_raw[k - 1]
                        + 0.70 * self.cdr_gain_raw[k]
                        + 0.15 * self.cdr_gain_raw[k + 1]
                } else {
                    self.cdr_gain_raw[k]
                };
                let prev = self.cdr_gain_smooth[k];
                let alpha = if g_freq > prev {
                    CDR_GAIN_ATTACK_ALPHA
                } else {
                    CDR_GAIN_RELEASE_ALPHA
                };
                (alpha * prev + (1.0 - alpha) * g_freq).clamp(g_min_eff, 1.0)
            } else {
                1.0
            };
            self.cdr_gain_smooth[k] = g;

            if (SPEECH_BIN_LO..=SPEECH_BIN_HI).contains(&k) {
                cdr_band_sum += g;
            }
            let (re, im) = self.fft_buf[k];
            let (sr, si) = (re * g, im * g);
            if k == 0 || k == nyq {
                self.fft_buf[k] = (sr, 0.0);
            } else {
                self.fft_buf[k] = (sr, si);
                self.fft_buf[STFT_NFFT - k] = (sr, -si);
            }
        }
        self.last_cdr_avg_gain = cdr_band_sum / (SPEECH_BAND_BINS as f32);

        // 9. Inverse 256-pt FFT and exact COLA WOLA synthesis.
        self.fft256.process(&mut self.fft_buf, true);
        for n in 0..STFT_NFFT {
            self.ola[n] += self.fft_buf[n].0 * self.win_s[n];
        }
        for i in 0..STFT_HOP {
            self.out_fifo[i] = f32_to_i16(self.ola[i]);
        }
        self.out_read = 0;
        self.out_avail = STFT_HOP;
        self.ola.copy_within(STFT_HOP.., 0);
        self.ola[STFT_NFFT - STFT_HOP..].fill(0.0);
    }

    /// Computes regularized 2×2 inverse `A = (Φ_nn + εI)^-1` with explicit diagonal loading factor
    /// `load_factor`, returned as `(a00, a11, a01_re, a01_im)`.
    #[inline]
    fn loaded_noise_inverse_with(&self, k: usize, load_factor: f32) -> (f32, f32, f32, f32) {
        let cov = self.noise_cov[k];
        let eps = load_factor * cov.trace() + 1e-10;
        let p00 = cov.r00 + eps;
        let p11 = cov.r11 + eps;
        let p01_re = cov.r01_re;
        let p01_im = cov.r01_im;
        let det = p00 * p11 - (p01_re * p01_re + p01_im * p01_im);
        if det <= 1e-18 * p00 * p11 || !det.is_finite() {
            let inv = 1.0 / (0.5 * (p00 + p11)).max(1e-10);
            return (inv, inv, 0.0, 0.0);
        }
        let inv_det = 1.0 / det;
        (p11 * inv_det, p00 * inv_det, -p01_re * inv_det, -p01_im * inv_det)
    }

    /// Closed-form 2×2 MVDR weights `w = (w0, w1)` with frequency-shaped diagonal loading and
    /// exact analytic White Noise Gain (WNG) guard preserving `w^H d == 1.0`.
    #[inline]
    fn compute_mvdr_weights(&self, k: usize, dr: f32, di: f32) -> (f32, f32, f32, f32) {
        let cov = self.noise_cov[k];
        let tr = cov.trace();
        if tr <= 1e-12 {
            return (0.5, 0.0, 0.5 * dr, 0.5 * di);
        }
        let eps = self.diag_load_factor[k] * tr + 1e-10;
        let p00 = cov.r00 + eps;
        let p11 = cov.r11 + eps;
        let p01_re = cov.r01_re;
        let p01_im = cov.r01_im;
        let det = p00 * p11 - (p01_re * p01_re + p01_im * p01_im);
        if det <= 1e-18 * p00 * p11 || !det.is_finite() {
            return (0.5, 0.0, 0.5 * dr, 0.5 * di);
        }

        // v = adj(Phi_loaded) * d = [[p11, -p01], [-conj(p01), p00]] * [1, dr + j*di]^T
        let v0r = p11 - (p01_re * dr - p01_im * di);
        let v0i = -(p01_re * di + p01_im * dr);
        let v1r = -p01_re + p00 * dr;
        let v1i = p01_im + p00 * di;

        // beta = d^H v (strictly real & positive)
        let beta = v0r + (dr * v1r + di * v1i);
        if beta <= 1e-18 || !beta.is_finite() {
            return (0.5, 0.0, 0.5 * dr, 0.5 * di);
        }
        let inv_beta = 1.0 / beta;
        let mut w0r = v0r * inv_beta;
        let mut w0i = v0i * inv_beta;
        let mut w1r = v1r * inv_beta;
        let mut w1i = v1i * inv_beta;

        // Explicit WNG guard: ||w||_2^2 <= W_max via exact orthogonal blend toward DAS = d/2.
        let norm_sq = w0r * w0r + w0i * w0i + w1r * w1r + w1i * w1i;
        if norm_sq > self.wng_max_norm_sq && norm_sq.is_finite() {
            let lambda = ((self.wng_max_norm_sq - 0.5) / (norm_sq - 0.5).max(1e-9))
                .clamp(0.0, 1.0)
                .sqrt();
            let das0r = 0.5;
            let das1r = 0.5 * dr;
            let das1i = 0.5 * di;
            w0r = das0r + lambda * (w0r - das0r);
            w0i *= lambda;
            w1r = das1r + lambda * (w1r - das1r);
            w1i = das1i + lambda * (w1i - das1i);
        } else if !norm_sq.is_finite() {
            return (0.5, 0.0, 0.5 * dr, 0.5 * di);
        }

        (w0r, w0i, w1r, w1i)
    }

    /// Schwarz & Kellermann (IEEE TASLP 2015) unbiased known-DOA Coherent-to-Diffuse Ratio
    /// post-filter gain for bin `k`, unified cleanly with active MVDR directional nulling.
    #[inline]
    fn compute_cdr_raw_gain(
        &self,
        k: usize,
        gs_re: f32,
        gs_im: f32,
        directional_mvdr_active: bool,
        post_mvdr_xi: f32,
        g_min: f32,
    ) -> f32 {
        let gn = self.gamma_diffuse[k];
        // Delta = Gamma_s - Gamma_n
        let d_re = gs_re - gn;
        let d_im = gs_im;
        let d_sq = d_re * d_re + d_im * d_im;
        if d_sq < CDR_MIN_DENOM_SQ {
            return 1.0;
        }

        let psd = self.cdr_psd[k];
        let denom_mag = (psd.r00 * psd.r11).sqrt() + 1e-12;
        let mut gx_re = psd.r01_re / denom_mag;
        let mut gx_im = psd.r01_im / denom_mag;
        let gx_mag_sq = gx_re * gx_re + gx_im * gx_im;
        if gx_mag_sq > 0.998 {
            let sc = 0.999 / gx_mag_sq.sqrt();
            gx_re *= sc;
            gx_im *= sc;
        }

        // Exact projection of (Gamma_x - Gamma_n) onto (Gamma_s - Gamma_n):
        // alpha = CDR / (CDR + 1)
        let num = (gx_re - gn) * d_re + gx_im * d_im;
        let alpha = (num / d_sq).clamp(0.0, 0.995);
        let cdr_raw = alpha / (1.0 - alpha);

        // When MVDR is nulling a directional stationary interferer (e.g. range hood), raw mic
        // coherence is dominated by that interferer even after MVDR removes it; unify with the
        // temporally smoothed post-MVDR excess SNR across all speech bins so vowel formants stay
        // distortionless while noise-only bins still attenuate cleanly.
        let cdr_eff = if directional_mvdr_active {
            cdr_raw.max(post_mvdr_xi)
        } else {
            cdr_raw
        };

        let mu = self.cfg.cdr_mu.max(0.05);
        (cdr_eff / (cdr_eff + mu)).clamp(g_min, 1.0)
    }

    /// Fast internal speech-onset detector using speech-band energy rise AND whitened Mahalanobis
    /// spatial innovation so standalone `audio` callers freeze `Φ_nn` within 8–12 ms of speech
    /// onset even at `-3 dB` directional hood SNR, while still allowing a newly switched-on
    /// stationary range hood to be learned.
    fn update_internal_onset_guard(
        &mut self,
        external_speech_active: bool,
        playback_active: bool,
    ) -> bool {
        if playback_active {
            self.internal_high_streak = 0;
            return false;
        }

        let mut speech_energy = 0.0f32;
        let mut whitened_sum = 0.0f32;
        // Require >= 40 learned noise hops (~160 ms) and use well-conditioned 10% loading so
        // finite-window STFT jitter on a stationary directional range hood never false-triggers.
        let use_whitened = self.noise_hops_learned >= 40
            && self.health == MicArrayHealth::DualSteered;

        for k in SPEECH_BIN_LO..=SPEECH_BIN_HI {
            let (x0r, x0i) = self.x0_spec[k];
            let (x1r, x1i) = self.x1_spec[k];
            speech_energy += x0r * x0r + x0i * x0i + x1r * x1r + x1i * x1i;
            if use_whitened {
                let (a00, a11, a01_re, a01_im) = self.loaded_noise_inverse_with(k, 0.10);
                let ax1_r = a01_re * x1r - a01_im * x1i;
                let ax1_i = a01_re * x1i + a01_im * x1r;
                let cross = x0r * ax1_r + x0i * ax1_i;
                let maha = (a00 * (x0r * x0r + x0i * x0i)
                    + a11 * (x1r * x1r + x1i * x1i)
                    + 2.0 * cross)
                    .max(0.0);
                whitened_sum += maha;
            }
        }

        if self.internal_init_hops < 12 {
            self.internal_init_hops += 1;
            let k = 1.0 / (self.internal_init_hops as f32);
            self.base_speech_energy = (1.0 - k) * self.base_speech_energy + k * speech_energy;
            self.energy_ema_short = self.base_speech_energy;
            self.whitened_ema = 2.0;
            return false;
        }

        let mean_whitened = if use_whitened {
            whitened_sum / (SPEECH_BAND_BINS as f32)
        } else {
            2.0
        };
        self.whitened_ema = 0.70 * self.whitened_ema + 0.30 * mean_whitened;

        let prev_short = self.energy_ema_short.max(1e-12);
        let rel_diff = ((speech_energy - prev_short) / prev_short).abs().min(3.0);
        self.energy_ema_short = 0.85 * self.energy_ema_short + 0.15 * speech_energy;
        self.energy_var_ema = 0.96 * self.energy_var_ema + 0.04 * rel_diff;

        let energy_jump = speech_energy > (self.base_speech_energy * 2.5).max(1e-4);
        let spatial_innovation =
            use_whitened && self.whitened_ema > 3.6 && speech_energy > 1e-4;
        let triggered = energy_jump || spatial_innovation;

        if triggered && !external_speech_active {
            self.internal_high_streak = self.internal_high_streak.saturating_add(1);
            if self.internal_high_streak >= STATIONARY_REACQUIRE_HOPS
                && self.energy_var_ema < 0.22
            {
                self.base_speech_energy = self.energy_ema_short;
                self.internal_high_streak = 0;
                self.internal_speech_hangover = 0;
                self.noise_hops_learned = 0;
                self.cov_ring_valid = 0;
                self.cov_ring_wr = 0;
                self.noise_is_directional = false;
                self.has_speech_lag_lock = false;
                self.has_lag_lock = false;
                self.smoothed_lag = 0.0;
                self.ema_initialized = false;
                self.reacquire_hold_until_mvdr = true;
                return false;
            }
            self.internal_speech_hangover = INTERNAL_GUARD_HANGOVER_HOPS;
        } else {
            if !triggered {
                self.internal_high_streak = 0;
            }
            self.internal_speech_hangover = self.internal_speech_hangover.saturating_sub(1);
            if !external_speech_active && self.internal_speech_hangover == 0 {
                let alpha = if speech_energy < self.base_speech_energy {
                    0.92
                } else {
                    0.992
                };
                self.base_speech_energy =
                    alpha * self.base_speech_energy + (1.0 - alpha) * speech_energy;
            }
        }

        self.internal_speech_hangover > 0
    }

    /// Runs once every 20 ms (`5` hops): updates array health, polarity detector, and sub-sample
    /// TDOA steering (smoothed 512-pt GCC-PHAT + noise-subtracted excess-SNR GCC-PHAT).
    fn finish_20ms_block(&mut self, mvdr_ready: bool, speech_active: bool, playback_active: bool) {
        let samples = self.block_samples.max(1);
        let ms0 = (self.block_e0 / samples as f64) as f32;
        let ms1 = (self.block_e1 / samples as f64) as f32;
        self.update_health(
            ms0,
            ms1,
            self.block_clip0,
            self.block_clip1,
            samples,
            self.raw_clip0,
            self.raw_clip1,
            self.raw_clip_frames,
        );

        // Normalize 5-hop sum to exact per-hop PSD units matching `noise_cov`, then EMA-smooth.
        let inv_hops = 1.0 / (self.hops_in_block.max(1) as f32);
        let ema_a = if self.ema_initialized {
            GCC_EMA_ALPHA
        } else {
            0.0
        };
        let ema_b = 1.0 - ema_a;
        for bi in 0..SPEECH_BAND_BINS {
            let p10_r = self.acc_p10[bi].0 * inv_hops;
            let p10_i = self.acc_p10[bi].1 * inv_hops;
            let p00 = self.acc_p00[bi] * inv_hops;
            let p11 = self.acc_p11[bi] * inv_hops;
            self.ema_p10[bi] = (
                ema_a * self.ema_p10[bi].0 + ema_b * p10_r,
                ema_a * self.ema_p10[bi].1 + ema_b * p10_i,
            );
            self.ema_p00[bi] = ema_a * self.ema_p00[bi] + ema_b * p00;
            self.ema_p11[bi] = ema_a * self.ema_p11[bi] + ema_b * p11;
        }
        self.ema_initialized = true;

        // Steering-independent check for whether the learned ambient noise field is directional
        // (e.g. range hood / fan: mean speech-band MSC >= 0.45) vs diffuse/uncorrelated (~0.05..0.25).
        if mvdr_ready {
            let mut msc_sum = 0.0f32;
            let mut valid = 0usize;
            for k in SPEECH_BIN_LO..=SPEECH_BIN_HI {
                let c = self.noise_cov[k];
                let den = c.r00 * c.r11;
                if den > 1e-18 {
                    let msc = ((c.r01_re * c.r01_re + c.r01_im * c.r01_im) / den).clamp(0.0, 1.0);
                    msc_sum += msc;
                    valid += 1;
                }
            }
            let mean_noise_msc = if valid > 0 {
                msc_sum / (valid as f32)
            } else {
                0.0
            };
            self.noise_is_directional = mean_noise_msc >= 0.45;
            if self.noise_is_directional {
                let (nl, ncoh) = self.estimate_noise_cov_lag();
                if ncoh >= 0.30 {
                    self.noise_lag = nl;
                }
            }
            // Park idle steering at broadside (0.0) whenever a directional stationary appliance is
            // learned and either no human speech lock exists or the current look direction points
            // straight at the appliance (e.g. after step-on reacquisition or co-located speech).
            if self.noise_is_directional
                && !speech_active
                && (!self.has_speech_lag_lock || (self.smoothed_lag - self.noise_lag).abs() < 1.5)
            {
                self.has_speech_lag_lock = false;
                self.smoothed_lag = 0.0;
            }
        } else {
            self.noise_is_directional = false;
        }

        if self.health == MicArrayHealth::DualSteered
            && ms0 >= MIN_STEER_ENERGY
            && ms1 >= MIN_STEER_ENERGY
        {
            let (raw_lag, raw_coh) = self.estimate_gcc_phat_512(false, false);
            self.last_coherence = raw_coh;

            let mut chosen_lag = None;
            let mut chosen_alpha = 0.25f32;
            if mvdr_ready && self.noise_is_directional {
                // Only steer target DOA during active speech when a stationary directional
                // interferer is present (so stochastic hood surges never hijack steering).
                // During active AEC3 playback, real per-mic RES gains scale observed PSD below
                // pre-playback `noise_cov` while preserving inter-mic phase; use interferer-notched
                // raw GCC-PHAT so unscaled subtraction never oversubtracts and flips phase 180°.
                if speech_active {
                    let (sub_lag, sub_coh) = if playback_active {
                        self.estimate_gcc_phat_512(false, true)
                    } else {
                        self.estimate_gcc_phat_512(true, true)
                    };
                    if sub_coh >= MIN_SUBTRACTED_COHERENCE_UPDATE {
                        let jump = (sub_lag - self.smoothed_lag).abs();
                        chosen_lag = Some(sub_lag);
                        chosen_alpha = if !self.has_speech_lag_lock && sub_coh >= 0.32 {
                            1.0
                        } else if !playback_active && jump > 2.0 && sub_coh >= 0.32 {
                            0.95
                        } else if self.onset_fast_steer_blocks > 0 && sub_coh >= 0.30 {
                            self.onset_fast_steer_blocks -= 1;
                            0.75
                        } else if sub_coh >= 0.48 {
                            0.40
                        } else {
                            0.25
                        };
                        self.has_speech_lag_lock = true;
                    }
                }
            } else if mvdr_ready && speech_active && !playback_active {
                let (sub_lag, sub_coh) = self.estimate_gcc_phat_512(true, false);
                if sub_coh >= MIN_SUBTRACTED_COHERENCE_UPDATE {
                    let jump = (sub_lag - self.smoothed_lag).abs();
                    chosen_lag = Some(sub_lag);
                    chosen_alpha = if !self.has_speech_lag_lock && sub_coh >= 0.35 {
                        1.0
                    } else if !playback_active && jump > 2.0 && sub_coh >= 0.35 {
                        0.95
                    } else if sub_coh >= 0.50 {
                        0.40
                    } else {
                        0.25
                    };
                    self.has_speech_lag_lock = true;
                } else if raw_coh >= MIN_COHERENCE_UPDATE {
                    chosen_lag = Some(raw_lag);
                    chosen_alpha = if !self.has_lag_lock && raw_coh >= 0.35 {
                        1.0
                    } else if raw_coh >= 0.45 {
                        0.45
                    } else {
                        0.25
                    };
                }
            } else if !(self.reacquire_hold_until_mvdr && !speech_active)
                && raw_coh >= MIN_COHERENCE_UPDATE
            {
                let jump = (raw_lag - self.smoothed_lag).abs();
                chosen_lag = Some(raw_lag);
                chosen_alpha = if !self.has_lag_lock && raw_coh >= 0.35 {
                    1.0
                } else if !playback_active && jump > 2.0 && raw_coh >= 0.45 {
                    0.90
                } else if raw_coh >= 0.45 {
                    0.45
                } else {
                    0.25
                };
            }

            if let Some(est_lag) = chosen_lag {
                self.smoothed_lag = ((1.0 - chosen_alpha) * self.smoothed_lag
                    + chosen_alpha * est_lag)
                    .clamp(-MAX_TDOA_SAMPLES, MAX_TDOA_SAMPLES);
                self.has_lag_lock = true;
            }
        } else {
            self.last_coherence *= 0.85;
        }

        // Reset 20 ms block accumulators.
        self.hops_in_block = 0;
        self.block_e0 = 0.0;
        self.block_e1 = 0.0;
        self.block_clip0 = 0;
        self.block_clip1 = 0;
        self.block_samples = 0;
        self.raw_clip0 = 0;
        self.raw_clip1 = 0;
        self.raw_clip_frames = 0;
        self.acc_p10.fill((0.0, 0.0));
        self.acc_p00.fill(0.0);
        self.acc_p11.fill(0.0);
    }

    /// Frequency-domain zero-padded 512-pt regularized speech-band GCC-PHAT (`0.5`-sample grid +
    /// parabolic sub-sample interpolation).
    ///
    /// - When `subtract_noise == false`: runs on EMA-smoothed raw stereo cross-spectrum and drives
    ///   the hardware inverted-polarity detector.
    /// - When `subtract_noise == true`: subtracts the frozen 2×2 stationary noise cross-spectrum
    ///   `Φ_nn,10(k)` and weights bins by excess SNR so a roaring directional range hood (`0 dB`
    ///   or `-3 dB` SNR) cancels completely out of DOA estimation with zero 2-mic rank degeneracy.
    fn estimate_gcc_phat_512(&mut self, subtract_noise: bool, exclude_noise: bool) -> (f32, f32) {
        self.gcc_buf.fill((0.0, 0.0));

        let mut mag_sum = 0.0f32;
        let mut excess_bins = 0usize;
        for bi in 0..SPEECH_BAND_BINS {
            let k = SPEECH_BIN_LO + bi;
            let (re, im) = if subtract_noise {
                let cov = self.noise_cov[k];
                // Phi_nn,10 = conj(Phi_nn,01) = (r01_re, -r01_im)
                (
                    self.ema_p10[bi].0 - cov.r01_re,
                    self.ema_p10[bi].1 + cov.r01_im,
                )
            } else {
                self.ema_p10[bi]
            };
            mag_sum += (re * re + im * im).sqrt();
            if subtract_noise {
                let cov = self.noise_cov[k];
                let p_obs = self.ema_p00[bi] + self.ema_p11[bi];
                let p_n = cov.r00 + cov.r11 + 1e-12;
                if p_obs > p_n * 1.35 {
                    excess_bins += 1;
                }
            }
        }
        if subtract_noise && excess_bins < 6 {
            return (self.smoothed_lag, 0.0);
        }

        let mean_mag = mag_sum / (SPEECH_BAND_BINS as f32);
        let reg = if subtract_noise {
            0.18 * mean_mag + 1e-9
        } else {
            0.45 * mean_mag + 1e-9
        };

        let mut weight_sum = 0.0f32;
        let mut active_bins = 0usize;
        for bi in 0..SPEECH_BAND_BINS {
            let k = SPEECH_BIN_LO + bi;
            let (re, im, snr_w) = if subtract_noise {
                let cov = self.noise_cov[k];
                let p_obs = self.ema_p00[bi] + self.ema_p11[bi];
                let p_n = cov.r00 + cov.r11 + 1e-12;
                let excess = (p_obs / p_n - 1.0).max(0.0);
                if excess <= 0.15 {
                    continue;
                }
                let w = excess / (excess + 0.65);
                (
                    self.ema_p10[bi].0 - cov.r01_re,
                    self.ema_p10[bi].1 + cov.r01_im,
                    w,
                )
            } else {
                // Squared-MSC weighted GCC-PHAT: sharply emphasizes coherent speech formants /
                // tones over uncorrelated inter-formant sensor noise.
                let (re, im) = self.ema_p10[bi];
                let msc = ((re * re + im * im)
                    / (self.ema_p00[bi] * self.ema_p11[bi] + 1e-12))
                    .clamp(0.0, 1.0);
                (re, im, msc * msc)
            };
            let mag = (re * re + im * im).sqrt();
            if mag > 1e-9 {
                let inv = snr_w / (mag + reg);
                let wr = re * inv;
                let wi = im * inv;
                self.gcc_buf[k] = (wr, wi);
                // Hermitian mirror in 512-pt buffer -> 0.5-sample interpolated real IFFT.
                self.gcc_buf[GCC_NFFT - k] = (wr, -wi);
                weight_sum += mag * inv;
                active_bins += 1;
            }
        }
        let min_bins = if subtract_noise { 6 } else { 8 };
        if active_bins < min_bins || weight_sum <= 1e-6 {
            return (self.smoothed_lag, 0.0);
        }

        self.fft512.process(&mut self.gcc_buf, true);

        let norm = (GCC_NFFT as f32) / (2.0 * weight_sum);
        let val_at = |buf: &[(f32, f32); GCC_NFFT], m: i32| -> f32 {
            let idx = if m >= 0 {
                m as usize
            } else {
                (GCC_NFFT as i32 + m) as usize
            };
            buf[idx].0 * norm
        };

        let mut best_m = 0i32;
        let mut best_val = f32::NEG_INFINITY;
        let mut min_val = f32::INFINITY;
        let exclude_noise = exclude_noise && self.noise_is_directional;
        let mut best_other_m = 0i32;
        let mut best_other_val = f32::NEG_INFINITY;
        for m in -MAX_HALF_LAG..=MAX_HALF_LAG {
            let v = val_at(&self.gcc_buf, m);
            if v > best_val {
                best_val = v;
                best_m = m;
            }
            if exclude_noise && ((m as f32) * 0.5 - self.noise_lag).abs() >= 1.5 && v > best_other_val
            {
                // Require a strict local maximum outside the interferer notch so flat shoulders or
                // plateaus on the notch edge never hijack DOA.
                let is_local_max = v > val_at(&self.gcc_buf, m - 1)
                    && v > val_at(&self.gcc_buf, m + 1);
                if is_local_max {
                    best_other_val = v;
                    best_other_m = m;
                }
            }
            if v < min_val {
                min_val = v;
            }
        }
        // Check inverted inter-channel polarity against the un-notched global GCC-PHAT peak BEFORE
        // `exclude_noise` mutates `best_val`/`best_m` across all `(subtract_noise, exclude_noise)`
        // combinations so neither normal MVDR nor playback steering selects an inverted sidelobe.
        if min_val < -0.55 && (-min_val) > best_val.max(0.0) * 1.05 {
            if !subtract_noise && !exclude_noise {
                self.inverted_polarity_streak = self.inverted_polarity_streak.saturating_add(1);
                if self.inverted_polarity_streak >= DEAD_HOLD_BLOCKS && !self.polarity_warned {
                    self.polarity_warned = true;
                    log::warn!(
                        "dual-mic spatial front-end detected sustained inverted inter-channel polarity \
                         (min_corr={:.2}, max_corr={:.2}); inspect DMIC channel wiring",
                        min_val,
                        best_val
                    );
                }
            }
            return (self.smoothed_lag, 0.0);
        } else if !subtract_noise && !exclude_noise {
            self.inverted_polarity_streak = 0;
        }

        // When a stationary directional interferer (e.g. range hood) is present, prefer a genuine
        // strict-local-maximum target peak outside the ±1.5-sample interferer notch so stochastic
        // hood surges or residual shoulders never pull DOA onto the hood, while still allowing a
        // clear co-located/near-hood talker (>1.65x hood broadband power & >=0.42 peak) to steer
        // without self-nulling.
        let mut stayed_outside_notch = false;
        if exclude_noise {
            let allow_colocated = if subtract_noise {
                let mut obs_tot = 0.0f32;
                let mut noise_tot = 0.0f32;
                for bi in 0..SPEECH_BAND_BINS {
                    let c = self.noise_cov[SPEECH_BIN_LO + bi];
                    obs_tot += self.ema_p00[bi] + self.ema_p11[bi];
                    noise_tot += c.r00 + c.r11;
                }
                obs_tot > noise_tot * 1.65
            } else {
                false
            };
            let best_in_notch = ((best_m as f32) * 0.5 - self.noise_lag).abs() < 1.5;
            let best_is_local_max = best_val > val_at(&self.gcc_buf, best_m - 1)
                && best_val > val_at(&self.gcc_buf, best_m + 1);
            let strong_in_notch_talker = allow_colocated
                && best_in_notch
                && best_is_local_max
                && best_val >= 0.42
                && best_val > best_other_val * 1.35;
            if !strong_in_notch_talker {
                if best_other_val >= MIN_SUBTRACTED_COHERENCE_UPDATE {
                    best_m = best_other_m;
                    best_val = best_other_val;
                    stayed_outside_notch = true;
                } else {
                    return (self.smoothed_lag, 0.0);
                }
            }
        }

        let mut frac_m = best_m as f32;
        if best_m > -MAX_HALF_LAG && best_m < MAX_HALF_LAG {
            let y0 = val_at(&self.gcc_buf, best_m - 1);
            let y1 = best_val;
            let y2 = val_at(&self.gcc_buf, best_m + 1);
            let denom = y0 - 2.0 * y1 + y2;
            if denom < -1e-6 {
                let delta = (0.5 * (y0 - y2) / denom).clamp(-0.5, 0.5);
                let cand_lag = (frac_m + delta) * 0.5;
                if !stayed_outside_notch || (cand_lag - self.noise_lag).abs() >= 1.5 {
                    frac_m += delta;
                }
            }
        }
        let lag_samples = (frac_m * 0.5).clamp(-MAX_TDOA_SAMPLES, MAX_TDOA_SAMPLES);
        (lag_samples, best_val.clamp(0.0, 1.0))
    }

    /// Estimates the dominant interferer TDOA directly from `noise_cov` (`Phi_nn,10 = conj(r01)`).
    fn estimate_noise_cov_lag(&mut self) -> (f32, f32) {
        self.gcc_buf.fill((0.0, 0.0));
        let mut weight_sum = 0.0f32;
        for k in SPEECH_BIN_LO..=SPEECH_BIN_HI {
            let c = self.noise_cov[k];
            let re = c.r01_re;
            let im = -c.r01_im;
            let mag = (re * re + im * im).sqrt();
            if mag > 1e-12 {
                let msc = ((re * re + im * im) / (c.r00 * c.r11 + 1e-12)).clamp(0.0, 1.0);
                let inv = msc / (mag + 1e-12);
                self.gcc_buf[k] = (re * inv, im * inv);
                self.gcc_buf[GCC_NFFT - k] = (re * inv, -im * inv);
                weight_sum += mag * inv;
            }
        }
        if weight_sum <= 1e-6 {
            return (0.0, 0.0);
        }
        self.fft512.process(&mut self.gcc_buf, true);
        let norm = (GCC_NFFT as f32) / (2.0 * weight_sum);
        let mut best_m = 0i32;
        let mut best_val = f32::NEG_INFINITY;
        for m in -MAX_HALF_LAG..=MAX_HALF_LAG {
            let idx = if m >= 0 {
                m as usize
            } else {
                (GCC_NFFT as i32 + m) as usize
            };
            let v = self.gcc_buf[idx].0 * norm;
            if v > best_val {
                best_val = v;
                best_m = m;
            }
        }
        ((best_m as f32) * 0.5, best_val.clamp(0.0, 1.0))
    }

    #[allow(clippy::too_many_arguments)]
    fn update_health(
        &mut self,
        ms0: f32,
        ms1: f32,
        clip0: usize,
        clip1: usize,
        frames: usize,
        raw_clip0: usize,
        raw_clip1: usize,
        raw_frames: usize,
    ) {
        let raw_ch0_clipped =
            raw_frames > 0 && raw_clip0 * 4 > raw_frames && raw_clip1 * 10 < raw_frames;
        let raw_ch1_clipped =
            raw_frames > 0 && raw_clip1 * 4 > raw_frames && raw_clip0 * 10 < raw_frames;
        let ch0_clipped = (clip0 * 4 > frames && clip1 * 10 < frames) || raw_ch0_clipped;
        let ch1_clipped = (clip1 * 4 > frames && clip0 * 10 < frames) || raw_ch1_clipped;
        if ms0 <= 3e-6 && ms1 <= 3e-6 && !ch0_clipped && !ch1_clipped {
            return;
        }

        let ch0_bad = (ms0 < 1e-9 && ms1 > 3e-6) || ch0_clipped;
        let ch1_bad = (ms1 < 1e-9 && ms0 > 3e-6) || ch1_clipped;
        let ch0_healthy = ms0 >= 1e-8 && !ch0_clipped;
        let ch1_healthy = ms1 >= 1e-8 && !ch1_clipped;

        if ch0_bad {
            self.ch0_dead_streak = self.ch0_dead_streak.saturating_add(1);
            self.ch0_healthy_streak = 0;
        } else if ch0_healthy {
            self.ch0_dead_streak = 0;
            self.ch0_healthy_streak = self.ch0_healthy_streak.saturating_add(1);
        }
        if ch1_bad {
            self.ch1_dead_streak = self.ch1_dead_streak.saturating_add(1);
            self.ch1_healthy_streak = 0;
        } else if ch1_healthy {
            self.ch1_dead_streak = 0;
            self.ch1_healthy_streak = self.ch1_healthy_streak.saturating_add(1);
        }

        let next = match self.health {
            MicArrayHealth::DualSteered => {
                if self.ch0_dead_streak >= DEAD_HOLD_BLOCKS && self.ch1_dead_streak == 0 {
                    MicArrayHealth::RightFallback
                } else if self.ch1_dead_streak >= DEAD_HOLD_BLOCKS && self.ch0_dead_streak == 0 {
                    MicArrayHealth::LeftFallback
                } else {
                    MicArrayHealth::DualSteered
                }
            }
            MicArrayHealth::RightFallback => {
                if self.ch1_dead_streak >= DEAD_HOLD_BLOCKS
                    && self.ch0_healthy_streak >= DEAD_HOLD_BLOCKS
                {
                    MicArrayHealth::LeftFallback
                } else if self.ch0_healthy_streak >= DEAD_HOLD_BLOCKS && self.ch1_dead_streak == 0 {
                    MicArrayHealth::DualSteered
                } else {
                    MicArrayHealth::RightFallback
                }
            }
            MicArrayHealth::LeftFallback => {
                if self.ch0_dead_streak >= DEAD_HOLD_BLOCKS
                    && self.ch1_healthy_streak >= DEAD_HOLD_BLOCKS
                {
                    MicArrayHealth::RightFallback
                } else if self.ch1_healthy_streak >= DEAD_HOLD_BLOCKS && self.ch0_dead_streak == 0 {
                    MicArrayHealth::DualSteered
                } else {
                    MicArrayHealth::LeftFallback
                }
            }
        };
        if next != self.health {
            self.health = next;
            // Discard any covariance learned across the fault-detection transition window so
            // single-channel dead/clipped garbage never contaminates MVDR upon recovery.
            self.noise_hops_learned = 0;
            self.cov_ring_valid = 0;
            self.cov_ring_wr = 0;
            self.noise_is_directional = false;
            self.has_speech_lag_lock = false;
            self.ema_initialized = false;
            self.reacquire_hold_until_mvdr = false;
            if next != MicArrayHealth::DualSteered && !self.logged_fallback {
                self.logged_fallback = true;
                log::warn!("spatial: microphone channel fault detected; switching to {next:?}");
            } else if next == MicArrayHealth::DualSteered && self.logged_fallback {
                self.logged_fallback = false;
                log::info!("spatial: both microphone channels recovered; resuming DualSteered");
            }
        }
    }
}

/// Evaluates real Hermitian quadratic form `w^H * Phi * w` for 2×2 `Phi`.
#[inline]
fn quad_form_2x2(w0r: f32, w0i: f32, w1r: f32, w1i: f32, phi: Cov2x2) -> f32 {
    let p0 = (w0r * w0r + w0i * w0i) * phi.r00;
    let p1 = (w1r * w1r + w1i * w1i) * phi.r11;
    let rw_r = phi.r01_re * w1r - phi.r01_im * w1i;
    let rw_i = phi.r01_re * w1i + phi.r01_im * w1r;
    let cross = 2.0 * (w0r * rw_r + w0i * rw_i);
    p0 + p1 + cross
}

#[inline]
fn f32_to_i16(x: f32) -> i16 {
    (x * 32768.0).round().clamp(-32768.0, 32767.0) as i16
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtual_room::VirtualSpatialKitchen;

    #[test]
    fn colocated_weak_in_notch_peak_never_bypasses_strength_gate() {
        let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
        let mut proc = DualMicSpatialProcessor::with_config(SpatialConfig::default());
        let hood_mono = kitchen.synth_range_hood(320 * 25, 0xC010_CA7E, 0.04);
        let (hood_l_f, hood_r_f) = kitchen.place_point_source(&hood_mono, -55.0);
        let mut left = [0i16; 320];
        let mut right = [0i16; 320];
        let mut out = [0i16; 320];

        // 1. Learn directional range hood (`noise_is_directional = true`, `noise_lag` ~ -5.5).
        for blk in 0..25 {
            let base = blk * 320;
            for i in 0..320 {
                left[i] = (hood_l_f[base + i] * 32_768.0).round().clamp(-32768.0, 32767.0) as i16;
                right[i] = (hood_r_f[base + i] * 32_768.0).round().clamp(-32768.0, 32767.0) as i16;
            }
            proc.process_stereo_16k_into(&left, &right, false, false, &mut out);
        }
        assert!(proc.noise_is_directional);
        assert!(proc.noise_lag.abs() >= 3.0);

        // 2. Construct observed excess cross-spectrum inside the notch (`noise_lag`) with
        //    `obs_tot > noise_tot * 1.65` (`allow_colocated = true`), zero peak outside the notch,
        //    and weak ~0.35 normalized GCC-PHAT peak inside the notch (46 aligned + 22 opposite-phase
        //    speech bins -> (46 - 22) / 68 = 0.353 < 0.42 threshold). Must be rejected to 0.0.
        proc.smoothed_lag = 0.0;
        for bi in 0..SPEECH_BAND_BINS {
            let k = SPEECH_BIN_LO + bi;
            let cov = proc.noise_cov[k];
            let p_scale = (cov.r00 + cov.r11).max(1e-6);
            proc.ema_p00[bi] = 2.5 * p_scale;
            proc.ema_p11[bi] = 2.5 * p_scale;
            let omega = 2.0 * PI * (k as f32) / (STFT_NFFT as f32);
            let angle = -omega * proc.noise_lag;
            // Alternate +1 / -1 every 3 bins so spatial grating lobes sit at ±85 samples
            // (well outside ±8.0), leaving a clean single in-notch peak at (45 - 23) / 68 ≈ 0.324
            // with zero peaks outside the ±1.5-sample notch.
            let sign = if bi % 3 != 0 { 1.0f32 } else { -1.0f32 };
            let ex_re = sign * p_scale * angle.cos();
            let ex_im = sign * p_scale * angle.sin();
            proc.ema_p10[bi] = (cov.r01_re + ex_re, -cov.r01_im + ex_im);
        }
        let (lag_weak, coh_weak) = proc.estimate_gcc_phat_512(true, true);
        assert_eq!(
            coh_weak, 0.0,
            "weak in-notch peak (<0.42) even with allow_colocated=true must be rejected (got lag={lag_weak:.2}, coh={coh_weak:.3})"
        );
        assert!(
            lag_weak.abs() < 1e-4,
            "rejected weak in-notch peak must keep smoothed_lag=0.0, got {lag_weak:.2}"
        );

        // 3. Positive control: all 68 bins aligned at noise_lag -> strong_in_notch_talker fires.
        for bi in 0..SPEECH_BAND_BINS {
            let k = SPEECH_BIN_LO + bi;
            let cov = proc.noise_cov[k];
            let p_scale = (cov.r00 + cov.r11).max(1e-6);
            let omega = 2.0 * PI * (k as f32) / (STFT_NFFT as f32);
            let angle = -omega * proc.noise_lag;
            let ex_re = p_scale * angle.cos();
            let ex_im = p_scale * angle.sin();
            proc.ema_p10[bi] = (cov.r01_re + ex_re, -cov.r01_im + ex_im);
        }
        let (lag_strong, coh_strong) = proc.estimate_gcc_phat_512(true, true);
        assert!(
            coh_strong >= 0.42 && (lag_strong - proc.noise_lag).abs() < 0.75,
            "strong co-located talker (>1.65x power & >=0.42 coh) must still break out to noise_lag {:.2}, got lag={lag_strong:.2} coh={coh_strong:.3}",
            proc.noise_lag
        );
    }

    #[test]
    fn outside_notch_non_local_max_and_subtracted_inverted_polarity_are_rejected() {
        let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
        let mut proc = DualMicSpatialProcessor::with_config(SpatialConfig::default());
        let hood_mono = kitchen.synth_range_hood(320 * 25, 0xB07C_1234, 0.04);
        let (hood_l_f, hood_r_f) = kitchen.place_point_source(&hood_mono, -55.0);
        let mut left = [0i16; 320];
        let mut right = [0i16; 320];
        let mut out = [0i16; 320];

        // 1. Train directional range hood (`noise_is_directional = true`, `noise_lag` ~ -5.5).
        for blk in 0..25 {
            let base = blk * 320;
            for i in 0..320 {
                left[i] = (hood_l_f[base + i] * 32_768.0).round().clamp(-32768.0, 32767.0) as i16;
                right[i] = (hood_r_f[base + i] * 32_768.0).round().clamp(-32768.0, 32767.0) as i16;
            }
            proc.process_stereo_16k_into(&left, &right, false, false, &mut out);
        }
        assert!(proc.noise_is_directional);

        // 2. Construct excess energy OUTSIDE the notch at boundary lag `+8.0` (`+MAX_HALF_LAG`),
        //    which is not a strict interior local maximum, with `obs_tot > noise_tot * 1.65`.
        //    `best_in_notch` is false, so `strong_in_notch_talker` must NOT bypass `is_local_max`.
        proc.smoothed_lag = 0.0;
        for bi in 0..SPEECH_BAND_BINS {
            let k = SPEECH_BIN_LO + bi;
            let cov = proc.noise_cov[k];
            let p_scale = (cov.r00 + cov.r11).max(1e-6);
            proc.ema_p00[bi] = 3.0 * p_scale;
            proc.ema_p11[bi] = 3.0 * p_scale;
            // Peak beyond `+8.0` at `+8.35` produces a rising boundary slope at `+8.0` with
            // coherence >= 0.42 and zero interior strict local maxima above threshold.
            let omega = 2.0 * PI * (k as f32) / (STFT_NFFT as f32);
            let angle = -omega * 8.35;
            let ex_re = 2.0 * p_scale * angle.cos();
            let ex_im = 2.0 * p_scale * angle.sin();
            proc.ema_p10[bi] = (cov.r01_re + ex_re, -cov.r01_im + ex_im);
        }
        let (lag_raw, coh_raw) = proc.estimate_gcc_phat_512(true, false);
        assert!(
            coh_raw >= 0.42 && lag_raw >= 7.5,
            "boundary setup must reach >=0.42 at +8.0 without notch exclusion (got lag={lag_raw:.2}, coh={coh_raw:.3})"
        );
        proc.smoothed_lag = 0.0;
        let (lag_bnd, coh_bnd) = proc.estimate_gcc_phat_512(true, true);
        assert_eq!(
            coh_bnd, 0.0,
            "outside-notch boundary peak must not bypass local-max filter via strong_in_notch_talker (lag={lag_bnd:.2}, coh={coh_bnd:.3})"
        );

        // 3. Inverted-polarity narrowband excess under subtracted mode `(true, false)` and
        //    `(true, true)` must be rejected without setting `polarity_warned`.
        for bi in 0..SPEECH_BAND_BINS {
            let k = SPEECH_BIN_LO + bi;
            let cov = proc.noise_cov[k];
            let p_scale = (cov.r00 + cov.r11).max(1e-6);
            proc.ema_p00[bi] = 3.0 * p_scale;
            proc.ema_p11[bi] = 3.0 * p_scale;
            if (16..=23).contains(&k) {
                // Opposite-polarity coherent cross-spectrum (`ema_p10 = cov + negative real excess`).
                proc.ema_p10[bi] = (cov.r01_re - 2.0 * p_scale, -cov.r01_im);
            } else {
                proc.ema_p10[bi] = (cov.r01_re, -cov.r01_im);
            }
        }
        for exclude in [false, true] {
            let (lag_pol, coh_pol) = proc.estimate_gcc_phat_512(true, exclude);
            assert_eq!(
                coh_pol, 0.0,
                "subtracted mode (exclude={exclude}) must reject inverted-polarity sidelobe (got lag={lag_pol:.2}, coh={coh_pol:.3})"
            );
        }
        assert!(
            !proc.polarity_warned,
            "subtracted-mode polarity rejection must not trip hardware polarity_warned"
        );
    }
}
