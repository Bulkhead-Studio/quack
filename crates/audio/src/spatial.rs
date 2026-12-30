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
/// Faster noise covariance EMA factor (`tau ≈ 38 ms`) used briefly after warm ambience
/// reacquisition so MVDR adapts smoothly to a shifted kitchen noise field without collapsing.
const NOISE_COV_REACQUIRE_ALPHA: f32 = 0.90;
/// Duration (`120 ms` = `30` hops) of accelerated noise-covariance adaptation after warm reacquire.
const WARM_REACQUIRE_ADAPT_HOPS: u32 = 30;
/// Minimum learned noise-only hops (`~80 ms`) before enabling MVDR and noise-subtracted DOA.
const MIN_NOISE_HOPS_FOR_MVDR: u32 = 20;
/// Internal onset guard hangover (`120 ms` = `30` hops): bridges unvoiced plosive closures
/// across syllables without chaining isolated ambient fluctuations into permanent freeze.
const INTERNAL_GUARD_HANGOVER_HOPS: u32 = 30;
/// Minimum hangover (`48 ms` = `12` hops) for freshly confirmed onsets in high-flux rooms;
/// ramps cleanly up to [`INTERNAL_GUARD_HANGOVER_HOPS`] as sustained speech persists.
const INTERNAL_GUARD_MIN_HANGOVER_HOPS: u32 = 12;
/// Consecutive triggered hops (`8 ms` = `2` hops) required before the internal onset guard
/// latches freeze & 80 ms rollback, rejecting isolated 4 ms broadband room clicks/spikes.
const INTERNAL_ONSET_CONFIRM_HOPS: u32 = 2;
/// Consecutive triggered hops (`24 ms` = `6` hops, `< 1/3` of the `80 ms` rollback ring)
/// required in sustained high-flux rooms (`ambient_var_ema >= 0.40`) before latching freeze &
/// rollback, rejecting brief clatter/water bursts while catching speech onsets cleanly.
const INTERNAL_ONSET_CONFIRM_HIGH_FLUX_HOPS: u32 = 6;
/// Minimum unfrozen noise hops (`32 ms` = `8` hops) in the rollback ring before an internal-only
/// onset trigger executes a rollback (prevents micro-flap rollback churn while external VAD
/// transitions always roll back whenever `cov_ring_valid > 0`).
const INTERNAL_ROLLBACK_MIN_RING_HOPS: usize = 8;
/// Minimum speech-band STFT energy (`~ -50 dBFS` across both mics) before the internal onset guard
/// can freeze noise adaptation, preventing `-55..-60 dBFS` quiet-room MEMS self-noise from
/// tripping false freezes and rollback churn.
const MIN_ONSET_SPEECH_ENERGY: f32 = 0.20;
/// Energy jump multiplier (`+5.8 dB`) above the tracked ambient baseline for internal onset freeze.
const INTERNAL_ENERGY_JUMP_RATIO: f32 = 3.8;
/// Whitened Mahalanobis spatial innovation threshold for internal speech onset detection.
const INTERNAL_SPATIAL_INNOVATION_THRESHOLD: f32 = 3.8;
/// Per-bin Mahalanobis cap so quiet-to-loud transients cannot explode `whitened_ema` and hold
/// noise updates frozen for hundreds of hops after returning to steady state.
const INTERNAL_MAHA_BIN_CAP: f32 = 40.0;
/// Continuous low-flux duration (`~1.5 s` = `375` hops) after which a constant new noise floor
/// (e.g. switching on a range hood from silence) releases the internal onset guard.
const STATIONARY_REACQUIRE_HOPS: u32 = 375;
/// Continuous non-speech moderate-flux duration (`~3.0 s` = `750` hops) after which sustained
/// room ambience (e.g. external TV/music or noisy kitchen bed without external VAD) releases
/// the internal onset guard so MVDR can adapt instead of locking frozen permanently.
const AMBIENCE_REACQUIRE_HOPS: u32 = 750;
/// Sustained non-speech high-flux duration (`~4.0 s` = `1000` hops) after which non-stationary
/// kitchen ambience (`energy_var_ema >= 0.45`, e.g. clatter/water/footsteps without external
/// VAD confirmation) unconditionally triggers warm ambience reacquisition.
const NONSTATIONARY_REACQUIRE_HOPS: u32 = 1_000;
/// Fast coherence PSD EMA (`tau ≈ 28 ms` at 4 ms hop) for Schwarz–Kellermann CDR.
const CDR_PSD_ALPHA: f32 = 0.86;
/// Asymmetric temporal gain smoothing on CDR post-filter (fast attack, smooth release).
const CDR_GAIN_ATTACK_ALPHA: f32 = 0.35;
const CDR_GAIN_RELEASE_ALPHA: f32 = 0.78;
/// Minimum `|Γ_s - Γ_n|^2` before trusting CDR separation (protects `< 250 Hz` warmth).
const CDR_MIN_DENOM_SQ: f32 = 0.06;
/// Sample magnitude threshold (`|s| >= 32_760`, ~`-0.002 dBFS`) counted as rail clipping.
pub(crate) const RAIL_CLIP_THRESHOLD: u16 = 32_760;
/// Minimum active channel RMS (`-50.0 dBFS`) before measuring inter-channel level imbalance so
/// quiet-room MEMS sensor-floor jitter never fabricates mic imbalance.
const IMBALANCE_ACTIVE_RMS_FLOOR_DBFS: f32 = -50.0;

#[inline]
pub(crate) fn dbfs_from_ms(ms: f64) -> f32 {
    if !ms.is_finite() || ms <= 1e-12 {
        -120.0
    } else {
        (10.0 * ms.log10()).clamp(-120.0, 0.0) as f32
    }
}

#[inline]
pub(crate) fn sanitize_dbfs(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(-120.0, 0.0)
    } else {
        -120.0
    }
}

#[inline]
pub(crate) fn sanitize_peak(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Absolute inter-channel capture level imbalance in dB on active frames
/// (`max(ch0, ch1) >= -50.0 dBFS`), returning `0.0` during quiet idle or non-finite inputs.
#[inline]
pub(crate) fn active_imbalance_db(ch0_rms_dbfs: f32, ch1_rms_dbfs: f32) -> f32 {
    if !ch0_rms_dbfs.is_finite() || !ch1_rms_dbfs.is_finite() {
        return 0.0;
    }
    let c0 = ch0_rms_dbfs.clamp(-120.0, 0.0);
    let c1 = ch1_rms_dbfs.clamp(-120.0, 0.0);
    if c0.max(c1) < IMBALANCE_ACTIVE_RMS_FLOOR_DBFS {
        0.0
    } else {
        (c0 - c1).abs().min(120.0)
    }
}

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
            // Disabled by default: Schwarz-Kellermann CDR attenuated coherent speech -5.7..-6.9 dB
            // pre-AGC2 (driving AGC2 onset clipping on live displays), raised 3 m/hood WER by
            // +4.0 pts, and increased ambient wake-gate open duty by 2x-15x. Keep opt-in for A/B.
            cdr_enabled: false,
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
#[derive(Debug, Clone, Copy, PartialEq)]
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
    /// Live WebRTC AEC3 Echo Return Loss Enhancement in dB when AEC3 is active and produced a
    /// finite measurement (`None` while idle or unconverged).
    pub aec_erle_db: Option<f32>,
    /// True when sustained inverted inter-channel polarity was confirmed and ch1 inversion latched.
    pub polarity_inverted: bool,
    /// Capture channel 0 (`DMIC1`/Left) AC RMS level in dBFS (`-120.0..=0.0`, pre-AEC3 in capture).
    pub cap_ch0_rms_dbfs: f32,
    /// Capture channel 1 (`DMIC2`/Right) AC RMS level in dBFS (`-120.0..=0.0`, pre-AEC3 in capture).
    pub cap_ch1_rms_dbfs: f32,
    /// Capture channel 0 (`DMIC1`/Left) raw peak (`0.0..=1.0`, pre-FIR/pre-AEC3 in capture).
    pub cap_ch0_peak: f32,
    /// Capture channel 1 (`DMIC2`/Right) raw peak (`0.0..=1.0`, pre-FIR/pre-AEC3 in capture).
    pub cap_ch1_peak: f32,
    /// Post-processing output RMS level in dBFS (`-120.0..=0.0`; post-AGC2 when enabled, else post-spatial).
    pub out_rms_dbfs: f32,
    /// Post-processing output peak (`0.0..=1.0`; post-AGC2 when enabled, else post-spatial).
    pub out_peak: f32,
    /// Cumulative rail-clipped (`|s| >= 32_760`) capture samples on channel 0 (`DMIC1`/Left).
    pub cap_ch0_clip_samples: u64,
    /// Cumulative rail-clipped (`|s| >= 32_760`) capture samples on channel 1 (`DMIC2`/Right).
    pub cap_ch1_clip_samples: u64,
    /// Cumulative rail-clipped (`|s| >= 32_760`) post-processing output samples (spatial WOLA / AGC2).
    pub post_clip_samples: u64,
}

impl Default for SpatialTelemetry {
    fn default() -> Self {
        Self {
            coherence: 0.0,
            tdoa_samples: 0.0,
            mvdr_suppression_db: 0.0,
            cdr_avg_gain: 0.0,
            noise_frozen: false,
            health: MicArrayHealth::DualSteered,
            noise_hops: 0,
            rollbacks: 0,
            aec_active: false,
            aec_erle_db: None,
            polarity_inverted: false,
            cap_ch0_rms_dbfs: -120.0,
            cap_ch1_rms_dbfs: -120.0,
            cap_ch0_peak: 0.0,
            cap_ch1_peak: 0.0,
            out_rms_dbfs: -120.0,
            out_peak: 0.0,
            cap_ch0_clip_samples: 0,
            cap_ch1_clip_samples: 0,
            post_clip_samples: 0,
        }
    }
}

/// Bounded per-turn rollup tracking peak/worst-case spatial DSP and acoustic level/clipping
/// metrics across an entire voice turn so turn completion preserves barge-in AEC3 activity, peak
/// MVDR nulling, TDOA at peak coherence, minimum CDR gain, hardware failovers, capture/post-DSP
/// clipping deltas, and peak per-channel levels/imbalance even if quiet settles before turn finish.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpatialTurnWindow {
    pub latest: SpatialTelemetry,
    pub peak_mvdr_suppression_db: f32,
    pub peak_coherence: f32,
    pub tdoa_at_peak_coherence: f32,
    pub min_cdr_gain: f32,
    pub aec_active_any: bool,
    pub aec_erle_db: Option<f32>,
    pub failover_any: bool,
    pub start_rollbacks: u64,
    pub frames: u64,
    pub max_cap_ch0_peak: f32,
    pub max_cap_ch1_peak: f32,
    pub max_out_peak: f32,
    pub max_cap_ch0_rms_dbfs: f32,
    pub max_cap_ch1_rms_dbfs: f32,
    pub max_out_rms_dbfs: f32,
    pub max_cap_imbalance_db: f32,
    pub start_cap_ch0_clip_samples: u64,
    pub start_cap_ch1_clip_samples: u64,
    pub start_post_clip_samples: u64,
}

impl SpatialTurnWindow {
    /// Seeds a new turn rollup window from the first observed [`SpatialTelemetry`] sample.
    pub fn from_telemetry(t: SpatialTelemetry) -> Self {
        let ch0_rms = sanitize_dbfs(t.cap_ch0_rms_dbfs);
        let ch1_rms = sanitize_dbfs(t.cap_ch1_rms_dbfs);
        Self {
            latest: t,
            peak_mvdr_suppression_db: t.mvdr_suppression_db,
            peak_coherence: t.coherence,
            tdoa_at_peak_coherence: t.tdoa_samples,
            min_cdr_gain: t.cdr_avg_gain,
            aec_active_any: t.aec_active,
            aec_erle_db: t.aec_erle_db.filter(|v| v.is_finite()),
            failover_any: t.health != MicArrayHealth::DualSteered,
            start_rollbacks: t.rollbacks,
            frames: 1,
            max_cap_ch0_peak: sanitize_peak(t.cap_ch0_peak),
            max_cap_ch1_peak: sanitize_peak(t.cap_ch1_peak),
            max_out_peak: sanitize_peak(t.out_peak),
            max_cap_ch0_rms_dbfs: ch0_rms,
            max_cap_ch1_rms_dbfs: ch1_rms,
            max_out_rms_dbfs: sanitize_dbfs(t.out_rms_dbfs),
            max_cap_imbalance_db: active_imbalance_db(ch0_rms, ch1_rms),
            start_cap_ch0_clip_samples: t.cap_ch0_clip_samples,
            start_cap_ch1_clip_samples: t.cap_ch1_clip_samples,
            start_post_clip_samples: t.post_clip_samples,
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
        if let Some(erle) = t.aec_erle_db.filter(|v| v.is_finite()) {
            self.aec_erle_db = Some(erle);
        }
        self.failover_any |= t.health != MicArrayHealth::DualSteered;
        let ch0_peak = sanitize_peak(t.cap_ch0_peak);
        let ch1_peak = sanitize_peak(t.cap_ch1_peak);
        let out_peak = sanitize_peak(t.out_peak);
        let ch0_rms = sanitize_dbfs(t.cap_ch0_rms_dbfs);
        let ch1_rms = sanitize_dbfs(t.cap_ch1_rms_dbfs);
        let out_rms = sanitize_dbfs(t.out_rms_dbfs);
        if ch0_peak > self.max_cap_ch0_peak {
            self.max_cap_ch0_peak = ch0_peak;
        }
        if ch1_peak > self.max_cap_ch1_peak {
            self.max_cap_ch1_peak = ch1_peak;
        }
        if out_peak > self.max_out_peak {
            self.max_out_peak = out_peak;
        }
        if ch0_rms > self.max_cap_ch0_rms_dbfs {
            self.max_cap_ch0_rms_dbfs = ch0_rms;
        }
        if ch1_rms > self.max_cap_ch1_rms_dbfs {
            self.max_cap_ch1_rms_dbfs = ch1_rms;
        }
        if out_rms > self.max_out_rms_dbfs {
            self.max_out_rms_dbfs = out_rms;
        }
        let imb = active_imbalance_db(ch0_rms, ch1_rms);
        if imb > self.max_cap_imbalance_db {
            self.max_cap_imbalance_db = imb;
        }
        self.frames = self.frames.saturating_add(1);
    }

    /// Additional 80 ms pre-onset covariance rollbacks triggered during this turn window.
    pub fn rollbacks_delta(&self) -> u64 {
        self.latest.rollbacks.saturating_sub(self.start_rollbacks)
    }

    /// Additional channel 0 (`DMIC1`/Left) capture rail-clipped samples during this turn window.
    pub fn cap_ch0_clip_delta(&self) -> u64 {
        self.latest
            .cap_ch0_clip_samples
            .saturating_sub(self.start_cap_ch0_clip_samples)
    }

    /// Additional channel 1 (`DMIC2`/Right) capture rail-clipped samples during this turn window.
    pub fn cap_ch1_clip_delta(&self) -> u64 {
        self.latest
            .cap_ch1_clip_samples
            .saturating_sub(self.start_cap_ch1_clip_samples)
    }

    /// Additional post-processing rail-clipped samples during this turn window.
    pub fn post_clip_delta(&self) -> u64 {
        self.latest
            .post_clip_samples
            .saturating_sub(self.start_post_clip_samples)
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
pub(crate) struct Radix2Fft<const N: usize> {
    bit_rev: Box<[usize; N]>,
    cos_fwd: Box<[f32; N]>,
    sin_fwd: Box<[f32; N]>,
}

impl<const N: usize> Radix2Fft<N> {
    pub(crate) fn new() -> Self {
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

    pub(crate) fn process(&self, buf: &mut [(f32, f32); N], inverse: bool) {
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
    pending_external_rollback: bool,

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
    block_peak0: u16,
    block_peak1: u16,
    block_clip0: usize,
    block_clip1: usize,
    block_out_e: f64,
    block_out_peak: u16,
    block_out_clip: usize,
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
    ambient_var_ema: f32,
    whitened_ema: f32,
    internal_speech_hangover: u32,
    internal_onset_streak: u32,
    internal_high_streak: u32,
    internal_init_hops: u32,
    reacquire_hold_until_mvdr: bool,
    reacquire_adapt_hops: u32,

    // Steering, health, and telemetry
    smoothed_lag: f32,
    has_lag_lock: bool,
    onset_fast_steer_blocks: u8,
    last_coherence: f32,
    last_mvdr_suppression_db: f32,
    last_cdr_avg_gain: f32,
    last_noise_frozen: bool,
    last_playback_active: bool,
    playback_tail_hops: u8,
    ch0_dead_streak: u32,
    ch1_dead_streak: u32,
    ch0_healthy_streak: u32,
    ch1_healthy_streak: u32,
    health: MicArrayHealth,
    logged_fallback: bool,
    inverted_polarity_streak: u32,
    narrowband_polarity_streak: u32,
    in_phase_confidence: u32,
    polarity_warned: bool,
    invert_ch1: bool,
    rollback_count: u64,
    last_cap_ch0_rms_dbfs: f32,
    last_cap_ch1_rms_dbfs: f32,
    last_cap_ch0_peak: f32,
    last_cap_ch1_peak: f32,
    last_out_rms_dbfs: f32,
    last_out_peak: f32,
    cap_ch0_clip_samples: u64,
    cap_ch1_clip_samples: u64,
    post_clip_samples: u64,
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
            pending_external_rollback: false,
            cdr_psd: [Cov2x2::default(); STFT_BINS],
            post_mvdr_psd: [0.0; STFT_BINS],
            noise_is_directional: false,
            noise_lag: 0.0,
            has_speech_lag_lock: false,
            hops_in_block: 0,
            block_e0: 0.0,
            block_e1: 0.0,
            block_peak0: 0,
            block_peak1: 0,
            block_clip0: 0,
            block_clip1: 0,
            block_out_e: 0.0,
            block_out_peak: 0,
            block_out_clip: 0,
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
            ambient_var_ema: 0.0,
            whitened_ema: 2.0,
            internal_speech_hangover: 0,
            internal_onset_streak: 0,
            internal_high_streak: 0,
            internal_init_hops: 0,
            reacquire_hold_until_mvdr: false,
            reacquire_adapt_hops: 0,
            smoothed_lag: 0.0,
            has_lag_lock: false,
            onset_fast_steer_blocks: 0,
            last_coherence: 0.0,
            last_mvdr_suppression_db: 0.0,
            last_cdr_avg_gain: 1.0,
            last_noise_frozen: false,
            last_playback_active: false,
            playback_tail_hops: 0,
            ch0_dead_streak: 0,
            ch1_dead_streak: 0,
            ch0_healthy_streak: 0,
            ch1_healthy_streak: 0,
            health: MicArrayHealth::DualSteered,
            logged_fallback: false,
            inverted_polarity_streak: 0,
            narrowband_polarity_streak: 0,
            in_phase_confidence: 0,
            polarity_warned: false,
            invert_ch1: false,
            rollback_count: 0,
            last_cap_ch0_rms_dbfs: -120.0,
            last_cap_ch1_rms_dbfs: -120.0,
            last_cap_ch0_peak: 0.0,
            last_cap_ch1_peak: 0.0,
            last_out_rms_dbfs: -120.0,
            last_out_peak: 0.0,
            cap_ch0_clip_samples: 0,
            cap_ch1_clip_samples: 0,
            post_clip_samples: 0,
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
            aec_erle_db: None,
            polarity_inverted: self.invert_ch1,
            cap_ch0_rms_dbfs: self.last_cap_ch0_rms_dbfs,
            cap_ch1_rms_dbfs: self.last_cap_ch1_rms_dbfs,
            cap_ch0_peak: self.last_cap_ch0_peak,
            cap_ch1_peak: self.last_cap_ch1_peak,
            out_rms_dbfs: self.last_out_rms_dbfs,
            out_peak: self.last_out_peak,
            cap_ch0_clip_samples: self.cap_ch0_clip_samples,
            cap_ch1_clip_samples: self.cap_ch1_clip_samples,
            post_clip_samples: self.post_clip_samples,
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
        self.polarity_warned || self.invert_ch1
    }

    /// True once sustained inverted inter-channel polarity has been confirmed and channel 1
    /// sign inversion is actively latched before STFT/GCC-PHAT/MVDR.
    pub fn polarity_inverted(&self) -> bool {
        self.invert_ch1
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
                let out_s = self.out_fifo[j];
                let out_a = out_s.unsigned_abs();
                if out_a >= RAIL_CLIP_THRESHOLD {
                    self.block_out_clip += 1;
                }
                if out_a > self.block_out_peak {
                    self.block_out_peak = out_a;
                }
                let out_f = out_s as f64 / 32768.0;
                self.block_out_e += out_f * out_f;

                let s0 = left[i + j];
                let s1 = right[i + j];
                let a0 = s0.unsigned_abs();
                let a1 = s1.unsigned_abs();
                if a0 >= RAIL_CLIP_THRESHOLD {
                    self.block_clip0 += 1;
                }
                if a1 >= RAIL_CLIP_THRESHOLD {
                    self.block_clip1 += 1;
                }
                if a0 > self.block_peak0 {
                    self.block_peak0 = a0;
                }
                if a1 > self.block_peak1 {
                    self.block_peak1 = a1;
                }
                let y0 = self.dc0.step(s0 as f32 / 32768.0);
                let y1_raw = self.dc1.step(s1 as f32 / 32768.0);
                let y1 = if self.invert_ch1 { -y1_raw } else { y1_raw };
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
            let a0 = s0.unsigned_abs();
            let a1 = s1.unsigned_abs();
            if a0 >= RAIL_CLIP_THRESHOLD {
                self.block_clip0 += 1;
            }
            if a1 >= RAIL_CLIP_THRESHOLD {
                self.block_clip1 += 1;
            }
            if a0 > self.block_peak0 {
                self.block_peak0 = a0;
            }
            if a1 > self.block_peak1 {
                self.block_peak1 = a1;
            }
            let y0 = self.dc0.step(s0 as f32 / 32768.0);
            let y1_raw = self.dc1.step(s1 as f32 / 32768.0);
            let y1 = if self.invert_ch1 { -y1_raw } else { y1_raw };
            self.block_e0 += (y0 as f64) * (y0 as f64);
            self.block_e1 += (y1 as f64) * (y1 as f64);
            self.block_samples += 1;

            let out_s = self.out_fifo[self.out_read];
            let out_a = out_s.unsigned_abs();
            if out_a >= RAIL_CLIP_THRESHOLD {
                self.block_out_clip += 1;
            }
            if out_a > self.block_out_peak {
                self.block_out_peak = out_a;
            }
            let out_f = out_s as f64 / 32768.0;
            self.block_out_e += out_f * out_f;
            out[i] = out_s;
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
            let mut e_in = 0.0f64;
            let mut e_out = 0.0f64;
            let mut p_in = 0u16;
            let mut p_out = 0u16;
            let mut c_in = 0u64;
            let mut c_out = 0u64;
            for &s in interleaved {
                let a_in = s.unsigned_abs();
                if a_in >= RAIL_CLIP_THRESHOLD {
                    c_in += 1;
                }
                if a_in > p_in {
                    p_in = a_in;
                }
                let y = self.dc0.step(s as f32 / 32768.0);
                e_in += (y as f64) * (y as f64);
                let o = f32_to_i16(y);
                let a_out = o.unsigned_abs();
                if a_out >= RAIL_CLIP_THRESHOLD {
                    c_out += 1;
                }
                if a_out > p_out {
                    p_out = a_out;
                }
                let of = o as f64 / 32768.0;
                e_out += of * of;
                out.push(o);
            }
            if !interleaved.is_empty() {
                let n_f = interleaved.len() as f64;
                self.last_cap_ch0_rms_dbfs = dbfs_from_ms(e_in / n_f);
                self.last_cap_ch1_rms_dbfs = -120.0;
                self.last_cap_ch0_peak = (p_in as f32 / 32768.0).min(1.0);
                self.last_cap_ch1_peak = 0.0;
                self.last_out_rms_dbfs = dbfs_from_ms(e_out / n_f);
                self.last_out_peak = (p_out as f32 / 32768.0).min(1.0);
                self.cap_ch0_clip_samples = self.cap_ch0_clip_samples.saturating_add(c_in);
                self.post_clip_samples = self.post_clip_samples.saturating_add(c_out);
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
                let out_s = self.out_fifo[j];
                let out_a = out_s.unsigned_abs();
                if out_a >= RAIL_CLIP_THRESHOLD {
                    self.block_out_clip += 1;
                }
                if out_a > self.block_out_peak {
                    self.block_out_peak = out_a;
                }
                let out_f = out_s as f64 / 32768.0;
                self.block_out_e += out_f * out_f;

                let base = (i + j) * ch;
                let s0 = interleaved[base];
                let s1 = interleaved[base + 1];
                let a0 = s0.unsigned_abs();
                let a1 = s1.unsigned_abs();
                if a0 >= RAIL_CLIP_THRESHOLD {
                    self.block_clip0 += 1;
                }
                if a1 >= RAIL_CLIP_THRESHOLD {
                    self.block_clip1 += 1;
                }
                if a0 > self.block_peak0 {
                    self.block_peak0 = a0;
                }
                if a1 > self.block_peak1 {
                    self.block_peak1 = a1;
                }
                let y0 = self.dc0.step(s0 as f32 / 32768.0);
                let y1_raw = self.dc1.step(s1 as f32 / 32768.0);
                let y1 = if self.invert_ch1 { -y1_raw } else { y1_raw };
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
            let a0 = s0.unsigned_abs();
            let a1 = s1.unsigned_abs();
            if a0 >= RAIL_CLIP_THRESHOLD {
                self.block_clip0 += 1;
            }
            if a1 >= RAIL_CLIP_THRESHOLD {
                self.block_clip1 += 1;
            }
            if a0 > self.block_peak0 {
                self.block_peak0 = a0;
            }
            if a1 > self.block_peak1 {
                self.block_peak1 = a1;
            }
            let y0 = self.dc0.step(s0 as f32 / 32768.0);
            let y1_raw = self.dc1.step(s1 as f32 / 32768.0);
            let y1 = if self.invert_ch1 { -y1_raw } else { y1_raw };
            self.block_e0 += (y0 as f64) * (y0 as f64);
            self.block_e1 += (y1 as f64) * (y1 as f64);
            self.block_samples += 1;

            let out_s = self.out_fifo[self.out_read];
            let out_a = out_s.unsigned_abs();
            if out_a >= RAIL_CLIP_THRESHOLD {
                self.block_out_clip += 1;
            }
            if out_a > self.block_out_peak {
                self.block_out_peak = out_a;
            }
            let out_f = out_s as f64 / 32768.0;
            self.block_out_e += out_f * out_f;
            out.push(out_s);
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
        if playback_active {
            // Hold polarity estimation off for 300 ms (75 x 4 ms hops) after playback stops so
            // reverberant speaker decay tails cannot look like inverted DMIC wiring.
            self.playback_tail_hops = 75;
        } else {
            self.playback_tail_hops = self.playback_tail_hops.saturating_sub(1);
        }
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

        // 4. Pre-onset 80 ms covariance rollback on `false -> true` speech transition, or when
        //    external VAD confirms speech after an internal-only transition deferred rollback
        //    due to insufficient unfrozen ring history (`< INTERNAL_ROLLBACK_MIN_RING_HOPS`).
        let newly_frozen = speech_active && !self.prev_speech_frozen;
        if newly_frozen {
            self.onset_fast_steer_blocks = 4;
            self.ema_initialized = false;
        }
        let deferred_external_confirm = external_speech_active && self.pending_external_rollback;
        if newly_frozen || deferred_external_confirm {
            let min_ring = if external_speech_active {
                1
            } else {
                INTERNAL_ROLLBACK_MIN_RING_HOPS
            };
            if self.cov_ring_valid >= min_ring {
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
                self.pending_external_rollback = false;
                self.rollback_count = self.rollback_count.saturating_add(1);
            } else if !external_speech_active && self.cov_ring_valid > 0 {
                self.pending_external_rollback = true;
            }
        }
        if !speech_active {
            self.pending_external_rollback = false;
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
            } else if self.reacquire_adapt_hops > 0 {
                self.reacquire_adapt_hops -= 1;
                NOISE_COV_REACQUIRE_ALPHA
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
            self.internal_onset_streak = 0;
            self.internal_speech_hangover = 0;
            return false;
        }

        let mut speech_energy = 0.0f32;
        let mut whitened_sum = 0.0f32;
        // Require >= 40 learned noise hops (~160 ms) and completed warm-reacquire adaptation,
        // using well-conditioned 10% loading so finite-window STFT jitter on a stationary
        // directional range hood never false-triggers.
        let use_whitened = self.noise_hops_learned >= 40
            && self.reacquire_adapt_hops == 0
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
                    .clamp(0.0, INTERNAL_MAHA_BIN_CAP);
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

        let rel_diff = if speech_energy <= 1e-10 && self.energy_ema_short <= 1e-10 {
            0.0
        } else {
            let prev_short = self.energy_ema_short.max(1e-12);
            ((speech_energy - prev_short) / prev_short).abs().min(3.0)
        };
        self.energy_ema_short = 0.85 * self.energy_ema_short + 0.15 * speech_energy;
        self.energy_var_ema = 0.96 * self.energy_var_ema + 0.04 * rel_diff;

        if external_speech_active {
            // External VAD already owns speech freeze; keep internal counters clean so a long
            // human utterance never trips stationary/ambience reacquisition or lingers afterward.
            self.internal_high_streak = 0;
            self.internal_onset_streak = 0;
            self.internal_speech_hangover = self.internal_speech_hangover.saturating_sub(1);
            return self.internal_speech_hangover > 0;
        }

        // Adapt onset confirmation and margins using the slow, unfrozen-only ambient variability
        // tracker (`ambient_var_ema`): stationary rooms (`< 0.35`) keep exact fast 2-hop / 3.8
        // sensitivity while sustained high-flux kitchens (`>= 0.40`) reject brief clatter impulses
        // without relaxing on sudden speech onset itself.
        let flux_excess = (self.ambient_var_ema - 0.35).max(0.0);
        let high_flux_room = self.ambient_var_ema >= 0.40;
        let confirm_hops = if high_flux_room {
            INTERNAL_ONSET_CONFIRM_HIGH_FLUX_HOPS
        } else {
            INTERNAL_ONSET_CONFIRM_HOPS
        };
        let spatial_thresh =
            (INTERNAL_SPATIAL_INNOVATION_THRESHOLD * (1.0 + flux_excess)).min(5.6);
        let energy_ratio = (INTERNAL_ENERGY_JUMP_RATIO * (1.0 + 0.5 * flux_excess)).min(5.2);

        let energy_jump = speech_energy
            > (self.base_speech_energy * energy_ratio).max(MIN_ONSET_SPEECH_ENERGY);
        let spatial_innovation = use_whitened
            && self.whitened_ema > spatial_thresh
            && speech_energy > MIN_ONSET_SPEECH_ENERGY;
        let triggered = energy_jump || spatial_innovation;

        if triggered {
            self.internal_onset_streak = self.internal_onset_streak.saturating_add(1).min(32);
            if self.internal_onset_streak >= confirm_hops || self.internal_speech_hangover > 0 {
                if high_flux_room {
                    let extra = self.internal_onset_streak.saturating_sub(confirm_hops);
                    let target_hang = INTERNAL_GUARD_MIN_HANGOVER_HOPS
                        .saturating_add(extra.saturating_mul(3))
                        .min(INTERNAL_GUARD_HANGOVER_HOPS);
                    self.internal_speech_hangover = self.internal_speech_hangover.max(target_hang);
                } else {
                    self.internal_speech_hangover = INTERNAL_GUARD_HANGOVER_HOPS;
                }
            }
        } else {
            self.internal_onset_streak = 0;
            self.internal_speech_hangover = self.internal_speech_hangover.saturating_sub(1);
        }

        if self.internal_speech_hangover > 0 {
            self.internal_high_streak = self.internal_high_streak.saturating_add(1);
            let reacquire_stationary = self.internal_high_streak >= STATIONARY_REACQUIRE_HOPS
                && self.energy_var_ema < 0.22;
            let reacquire_ambience = self.internal_high_streak >= AMBIENCE_REACQUIRE_HOPS
                && self.energy_var_ema < 0.45;
            let reacquire_nonstationary =
                self.internal_high_streak >= NONSTATIONARY_REACQUIRE_HOPS;
            if reacquire_stationary || reacquire_ambience || reacquire_nonstationary {
                let cold_step = reacquire_stationary
                    && (self.noise_hops_learned < MIN_NOISE_HOPS_FOR_MVDR
                        || (!self.noise_is_directional
                            && self.energy_ema_short > self.base_speech_energy * 8.0));
                self.base_speech_energy = self.energy_ema_short;
                self.whitened_ema = 2.0;
                self.internal_high_streak = 0;
                self.internal_onset_streak = 0;
                self.internal_speech_hangover = 0;
                self.cov_ring_valid = 0;
                self.cov_ring_wr = 0;
                if cold_step {
                    self.noise_hops_learned = 0;
                    self.noise_is_directional = false;
                    self.has_speech_lag_lock = false;
                    self.has_lag_lock = false;
                    self.smoothed_lag = 0.0;
                    self.ema_initialized = false;
                    self.reacquire_hold_until_mvdr = true;
                    self.reacquire_adapt_hops = 0;
                } else {
                    // Warm ambience reacquisition: keep converged MVDR covariance active instead of
                    // zeroing `noise_hops_learned`, smoothly accelerate covariance adaptation, and
                    // lift `ambient_var_ema` to the measured room flux.
                    self.ambient_var_ema = self.ambient_var_ema.max(self.energy_var_ema.min(1.5));
                    self.reacquire_adapt_hops = WARM_REACQUIRE_ADAPT_HOPS;
                    self.has_speech_lag_lock = false;
                    if self.noise_is_directional {
                        self.smoothed_lag = 0.0;
                    }
                    self.reacquire_hold_until_mvdr = false;
                }
                return false;
            }
        } else {
            // Decay rather than hard-zeroing `internal_high_streak` on brief unfrozen gaps so
            // intermittent high-flux kitchen clatter (>50% frozen duty cycle without external VAD)
            // still reaches bounded ambience reacquisition instead of deadlocking forever.
            self.internal_high_streak = self.internal_high_streak.saturating_sub(1);
            self.ambient_var_ema = 0.992 * self.ambient_var_ema + 0.008 * rel_diff;
            // Symmetric baseline tracking so modulated ambience tracks its true mean instead of
            // drifting down into quiet troughs.
            self.base_speech_energy = 0.985 * self.base_speech_energy + 0.015 * speech_energy;
        }

        self.internal_speech_hangover > 0
    }

    /// Runs once every 20 ms (`5` hops): updates array health, polarity detector, and sub-sample
    /// TDOA steering (smoothed 512-pt GCC-PHAT + noise-subtracted excess-SNR GCC-PHAT).
    fn finish_20ms_block(&mut self, mvdr_ready: bool, speech_active: bool, playback_active: bool) {
        let samples = self.block_samples.max(1);
        let ms0_f64 = self.block_e0 / samples as f64;
        let ms1_f64 = self.block_e1 / samples as f64;
        let ms0 = ms0_f64 as f32;
        let ms1 = ms1_f64 as f32;
        self.last_cap_ch0_rms_dbfs = dbfs_from_ms(ms0_f64);
        self.last_cap_ch1_rms_dbfs = dbfs_from_ms(ms1_f64);
        let eff_clip0 = if self.raw_clip_frames > 0 {
            self.raw_clip0.max(self.block_clip0)
        } else {
            self.block_clip0
        };
        let eff_clip1 = if self.raw_clip_frames > 0 {
            self.raw_clip1.max(self.block_clip1)
        } else {
            self.block_clip1
        };
        self.cap_ch0_clip_samples = self.cap_ch0_clip_samples.saturating_add(eff_clip0 as u64);
        self.cap_ch1_clip_samples = self.cap_ch1_clip_samples.saturating_add(eff_clip1 as u64);
        self.post_clip_samples = self
            .post_clip_samples
            .saturating_add(self.block_out_clip as u64);
        let eff_peak0 = if self.raw_clip0 > 0 {
            self.block_peak0.max(RAIL_CLIP_THRESHOLD)
        } else {
            self.block_peak0
        };
        let eff_peak1 = if self.raw_clip1 > 0 {
            self.block_peak1.max(RAIL_CLIP_THRESHOLD)
        } else {
            self.block_peak1
        };
        self.last_cap_ch0_peak = (eff_peak0 as f32 / 32768.0).min(1.0);
        self.last_cap_ch1_peak = (eff_peak1 as f32 / 32768.0).min(1.0);
        self.last_out_rms_dbfs = dbfs_from_ms(self.block_out_e / samples as f64);
        self.last_out_peak = (self.block_out_peak as f32 / 32768.0).min(1.0);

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
            let was_inverted = self.invert_ch1;
            let (raw_lag, raw_coh) = self.estimate_gcc_phat_512(false, false);
            self.last_coherence = raw_coh;

            let mut chosen_lag = None;
            let mut chosen_alpha = 0.25f32;
            if was_inverted != self.invert_ch1 {
                // Polarity correction just flipped (latched or reverted) and reset covariance/EMA
                // buffers; skip steering on pre-flip cross-spectrum data for this block.
            } else if mvdr_ready && self.noise_is_directional {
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
            } else if !((self.reacquire_hold_until_mvdr || self.reacquire_adapt_hops > 0)
                && !speech_active)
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
            self.inverted_polarity_streak = self.inverted_polarity_streak.saturating_sub(1);
            self.narrowband_polarity_streak = self.narrowband_polarity_streak.saturating_sub(1);
        }

        // Reset 20 ms block accumulators.
        self.hops_in_block = 0;
        self.block_e0 = 0.0;
        self.block_e1 = 0.0;
        self.block_peak0 = 0;
        self.block_peak1 = 0;
        self.block_clip0 = 0;
        self.block_clip1 = 0;
        self.block_out_e = 0.0;
        self.block_out_peak = 0;
        self.block_out_clip = 0;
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
        let mut peak_mag = 0.0f32;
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
            let mag = (re * re + im * im).sqrt();
            mag_sum += mag;
            peak_mag = peak_mag.max(mag);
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
        let coh_bin_mag_floor = (0.04 * peak_mag).max(0.15 * mean_mag).max(1e-7);
        let reg = if subtract_noise {
            0.18 * mean_mag + 1e-9
        } else {
            0.45 * mean_mag + 1e-9
        };

        let mut weight_sum = 0.0f32;
        let mut active_bins = 0usize;
        let mut low_coh_bins = 0usize;
        let mut mid_coh_bins = 0usize;
        let mut high_coh_bins = 0usize;
        let mut coh_p00_sum = 0.0f32;
        let mut coh_p11_sum = 0.0f32;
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
                let bin_mag = (re * re + im * im).sqrt();
                let msc = ((re * re + im * im)
                    / (self.ema_p00[bi] * self.ema_p11[bi] + 1e-12))
                    .clamp(0.0, 1.0);
                // Gate broadband polarity-evidence bins on actual spectral energy relative to
                // the peak/mean bin so scale-invariant MSC on Hann-window leakage of a single
                // narrowband hum tone never masquerades as broadband speech.
                if msc >= 0.45 && bin_mag >= coh_bin_mag_floor {
                    coh_p00_sum += self.ema_p00[bi];
                    coh_p11_sum += self.ema_p11[bi];
                    if k <= 17 {
                        low_coh_bins += 1;
                    } else if k <= 39 {
                        mid_coh_bins += 1;
                    } else {
                        high_coh_bins += 1;
                    }
                }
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
            if !subtract_noise && !exclude_noise {
                self.inverted_polarity_streak = self.inverted_polarity_streak.saturating_sub(1);
                self.narrowband_polarity_streak = self.narrowband_polarity_streak.saturating_sub(1);
            }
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
        //
        // Keep instantaneous inverted-sidelobe rejection at `min_val < -0.55` / `1.05x` across all
        // modes, while gating `invert_ch1` polarity flips behind:
        // 1. Clean non-playback window outside the 300 ms post-playback reverb tail.
        // 2. Deeper negative peak (`min_val <= -0.65`, `> 1.05x` positive peak).
        // 3. Active-level broadband multi-subband support (`>= -42 dBFS` full-band on both mics,
        //    qualifying speech-band RMS `>= -44 dBFS` on both mics via Parseval scaling of
        //    `ema_p00`/`ema_p11`, and `>= 12` coherent bins with `MSC >= 0.45` and
        //    `bin_mag >= (0.04 * peak_mag).max(0.15 * mean_mag).max(1e-7)` spanning `>= 2`
        //    subbands with `>= 3` bins each) so quiet-room `-55..-48 dBFS` idle hum, narrowband
        //    `-36 dBFS` appliance tones, and out-of-band low-frequency hum + quiet anti-phase
        //    noise cannot hijack GCC-PHAT normalization and flip an in-phase array.
        // 4. Decay accumulated polarity streaks on every ineligible block (quiet hum, playback,
        //    reverb grace tail, low-bin blocks) so stale partial evidence expires cleanly instead
        //    of surviving minutes of quiet hum until a single transient arrives.
        // 5. Symmetric reversible toggling with a bounded `in_phase_confidence` counterweight
        //    (`<= 100` blocks = 2.0 s): real inverted hardware latches cleanly on broadband speech,
        //    narrowband inverted sources warn and refuse sidelobe steering without latching, AND
        //    if an in-phase array were ever mis-latched, sustained broadband speech flips
        //    `invert_ch1` back to `false` instead of staying stuck at `coherence = 0.000`.
        const MAX_IN_PHASE_CONFIDENCE: u32 = DEAD_HOLD_BLOCKS * 4;
        const MIN_POLARITY_LATCH_RMS_DBFS: f32 = -42.0;
        const MIN_POLARITY_LATCH_SPEECH_BAND_DBFS: f32 = -44.0;
        // Exact Parseval conversion from one-sided 256-pt `sin(pi*n/256)` windowed DFT PSD sum
        // (`sum(win_a^2) = STFT_NFFT / 2 = 128`) to time-domain mean-square power:
        // `MS = 2 * sum(|X[k]|^2) / (N * sum(w^2)) = 4 / N^2`.
        const PARSEVAL_SPEECH_BAND_SCALE: f32 = 4.0 / ((STFT_NFFT * STFT_NFFT) as f32);
        let clean_polarity_window =
            !subtract_noise && !exclude_noise && !self.last_playback_active && self.playback_tail_hops == 0;
        let active_level = self
            .last_cap_ch0_rms_dbfs
            .min(self.last_cap_ch1_rms_dbfs)
            >= MIN_POLARITY_LATCH_RMS_DBFS;
        let speech_band_coh_ms = coh_p00_sum.min(coh_p11_sum) * PARSEVAL_SPEECH_BAND_SCALE;
        let speech_band_coh_dbfs = 10.0 * speech_band_coh_ms.max(1e-12).log10();
        let speech_band_active = speech_band_coh_dbfs >= MIN_POLARITY_LATCH_SPEECH_BAND_DBFS;
        let subbands_active = usize::from(low_coh_bins >= 3)
            + usize::from(mid_coh_bins >= 3)
            + usize::from(high_coh_bins >= 3);
        let broadband_polarity_evidence = active_level
            && speech_band_active
            && (low_coh_bins + mid_coh_bins + high_coh_bins) >= 12
            && subbands_active >= 2;
        if clean_polarity_window
            && broadband_polarity_evidence
            && best_val >= 0.70
            && best_val >= (-min_val).max(0.0) * 1.5
        {
            self.in_phase_confidence = self
                .in_phase_confidence
                .saturating_add(1)
                .min(MAX_IN_PHASE_CONFIDENCE);
        }
        if min_val < -0.55 && (-min_val) > best_val.max(0.0) * 1.05 {
            if clean_polarity_window && active_level && min_val <= -0.65 {
                if broadband_polarity_evidence {
                    self.narrowband_polarity_streak = 0;
                    if self.in_phase_confidence > 0 {
                        self.in_phase_confidence -= 1;
                        self.inverted_polarity_streak = 0;
                    } else {
                        self.inverted_polarity_streak =
                            self.inverted_polarity_streak.saturating_add(1);
                        if self.inverted_polarity_streak >= DEAD_HOLD_BLOCKS {
                            self.toggle_polarity_inversion(min_val, best_val);
                        }
                    }
                } else {
                    // Narrowband or out-of-band-dominated anti-phase source: NEVER prime the
                    // broadband flip counter (decay gently instead of hard-zeroing so brief
                    // consonant dips inside real broadband speech do not erase accumulated speech
                    // evidence). Only surface a narrowband warning when speech-band energy itself
                    // is active (avoiding false warnings from quiet anti-phase floor under hum).
                    self.inverted_polarity_streak = self.inverted_polarity_streak.saturating_sub(1);
                    if speech_band_active && self.in_phase_confidence == 0 {
                        self.narrowband_polarity_streak =
                            self.narrowband_polarity_streak.saturating_add(1);
                        if self.narrowband_polarity_streak >= DEAD_HOLD_BLOCKS && !self.invert_ch1 {
                            self.polarity_warned = true;
                        }
                    } else {
                        self.narrowband_polarity_streak =
                            self.narrowband_polarity_streak.saturating_sub(1);
                    }
                }
            } else if !subtract_noise && !exclude_noise {
                // Ineligible window (quiet hum, playback active, reverb grace tail, or shallow
                // peak): decay accumulated streaks so stale partial evidence expires cleanly.
                self.inverted_polarity_streak = self.inverted_polarity_streak.saturating_sub(1);
                self.narrowband_polarity_streak = self.narrowband_polarity_streak.saturating_sub(1);
            }
            return (self.smoothed_lag, 0.0);
        } else if !subtract_noise && !exclude_noise {
            if best_val >= 0.45 && best_val > (-min_val).max(0.0) * 1.05 {
                self.inverted_polarity_streak = 0;
                self.narrowband_polarity_streak = 0;
            } else {
                self.inverted_polarity_streak = self.inverted_polarity_streak.saturating_sub(1);
                self.narrowband_polarity_streak = self.narrowband_polarity_streak.saturating_sub(1);
            }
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

    /// Toggles channel-1 polarity inversion once sustained broadband inverted inter-channel
    /// correlation is confirmed (either latching on genuinely inverted DMIC wiring or reverting
    /// a false latch back to in-phase), aligning the active analysis buffer and resetting
    /// noise/covariance/steering state cleanly.
    fn toggle_polarity_inversion(&mut self, min_val: f32, best_val: f32) {
        self.invert_ch1 = !self.invert_ch1;
        self.polarity_warned = self.invert_ch1;
        self.inverted_polarity_streak = 0;
        self.narrowband_polarity_streak = 0;
        self.in_phase_confidence = 0;

        // Flip already-buffered DC-blocked ch1 samples and current-hop spectrum in place so the
        // very next hop and current DAS output are immediately phase-aligned without a DC pop.
        for s in &mut self.in_r {
            *s = -*s;
        }
        for bin in &mut self.x1_spec {
            bin.0 = -bin.0;
            bin.1 = -bin.1;
        }

        // Clean reset of pre-flip noise covariance, rollback ring, CDR PSD, and steering.
        self.noise_cov.fill(Cov2x2::default());
        for frame in self.cov_ring.iter_mut() {
            frame.fill(Cov2x2::default());
        }
        self.cov_ring_hops.fill(0);
        self.cov_ring_wr = 0;
        self.cov_ring_valid = 0;
        self.noise_hops_learned = 0;
        self.prev_speech_frozen = false;
        self.pending_external_rollback = false;
        self.cdr_psd.fill(Cov2x2::default());
        self.post_mvdr_psd.fill(0.0);
        self.cdr_gain_raw.fill(1.0);
        self.cdr_gain_smooth.fill(1.0);
        self.noise_is_directional = false;
        self.noise_lag = 0.0;
        self.has_speech_lag_lock = false;
        self.ema_initialized = false;
        self.ema_p10.fill((0.0, 0.0));
        self.ema_p00.fill(0.0);
        self.ema_p11.fill(0.0);
        self.smoothed_lag = 0.0;
        self.has_lag_lock = false;
        self.onset_fast_steer_blocks = 0;
        self.last_coherence = 0.0;
        self.last_mvdr_suppression_db = 0.0;
        self.last_cdr_avg_gain = 1.0;
        self.internal_high_streak = 0;
        self.internal_onset_streak = 0;
        self.internal_speech_hangover = 0;
        self.ambient_var_ema = 0.0;
        self.reacquire_hold_until_mvdr = false;
        self.reacquire_adapt_hops = 0;
        self.whitened_ema = 2.0;

        log::warn!(
            event = "spatial_polarity_corrected",
            polarity_inverted = self.invert_ch1,
            min_corr = (min_val * 1000.0).round() / 1000.0,
            max_corr = (best_val * 1000.0).round() / 1000.0;
            "dual-mic spatial front-end confirmed sustained broadband inverted inter-channel polarity \
             (min_corr={:.2}, max_corr={:.2}); setting ch1 sign inversion={} and resetting noise covariance",
            min_val,
            best_val,
            self.invert_ch1
        );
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
            self.pending_external_rollback = false;
            self.noise_is_directional = false;
            self.has_speech_lag_lock = false;
            self.ema_initialized = false;
            self.ambient_var_ema = 0.0;
            self.reacquire_hold_until_mvdr = false;
            self.reacquire_adapt_hops = 0;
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

    #[test]
    fn auto_polarity_correction_latches_ch1_flip_and_recovers_coherence_and_mvdr() {
        use crate::virtual_room::synth_speech_band_16k;

        let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
        let mut proc = DualMicSpatialProcessor::with_config(SpatialConfig::default());
        let hood_len = 320 * 100; // 2.0 s directional range hood at -55 deg
        let speech_len = 320 * 60; // 1.2 s talker at +25 deg
        let total = hood_len + speech_len;

        let hood_mono = kitchen.synth_range_hood(total, 0x501A_0001, 0.08);
        let (hood_l, hood_r) = kitchen.place_point_source(&hood_mono, -55.0);
        let talker_i16 = synth_speech_band_16k(speech_len, 0x501A_0002, 0.35);
        let mut talker_full = vec![0.0f32; total];
        for (dst, &s) in talker_full[hood_len..].iter_mut().zip(talker_i16.iter()) {
            *dst = s as f32 / 32_768.0;
        }
        let (talk_l, talk_r) = kitchen.place_point_source(&talker_full, 25.0);

        let mut left = [0i16; 320];
        let mut right = [0i16; 320];
        let mut out = [0i16; 320];

        // Feed inverted-polarity DMIC2 (`ch1 = -(hood_r + talk_r)`) matching ThinkSmart wiring.
        let mut coh_before_latch = 0.0f32;
        let mut peak_coh_after_latch = 0.0f32;
        let mut peak_mvdr_after_latch = 0.0f32;
        for blk in 0..(total / 320) {
            let base = blk * 320;
            for i in 0..320 {
                let l = hood_l[base + i] + talk_l[base + i];
                let r = -(hood_r[base + i] + talk_r[base + i]);
                left[i] = f32_to_i16(l);
                right[i] = f32_to_i16(r);
            }
            let speech = base >= hood_len;
            proc.process_stereo_16k_into(&left, &right, speech, false, &mut out);
            let t = proc.telemetry();
            if blk == 10 {
                assert!(
                    !proc.polarity_inverted(),
                    "polarity inversion must wait for sustained DEAD_HOLD_BLOCKS confirmation"
                );
                coh_before_latch = t.coherence;
            }
            if blk >= 55 && !speech {
                peak_coh_after_latch = peak_coh_after_latch.max(t.coherence);
            }
            if speech && blk >= (hood_len / 320) + 15 {
                peak_mvdr_after_latch = peak_mvdr_after_latch.max(t.mvdr_suppression_db);
            }
        }

        assert_eq!(
            coh_before_latch, 0.0,
            "before auto-polarity latch, inverted DMIC2 must zero raw coherence"
        );
        assert!(
            proc.polarity_inverted()
                && proc.inverted_polarity_suspected()
                && proc.telemetry().polarity_inverted,
            "sustained inverted DMIC2 must latch auto-polarity correction"
        );
        assert!(
            peak_coh_after_latch >= 0.65,
            "coherence must recover cleanly after ch1 sign flip, got {peak_coh_after_latch:.3}"
        );
        assert!(
            peak_mvdr_after_latch >= 4.0,
            "MVDR directional suppression must recover after ch1 sign flip, got {peak_mvdr_after_latch:.2} dB"
        );
        let true_talk_tau = kitchen.tdoa_samples_for_deg(25.0);
        assert!(
            (proc.last_lag_samples() - true_talk_tau).abs() <= 1.2,
            "steered TDOA must track talker ({true_talk_tau:.2}) after ch1 flip, got {:.2}",
            proc.last_lag_samples()
        );
    }

    #[test]
    fn auto_polarity_correction_never_false_triggers_on_in_phase_dual_mic() {
        let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
        let mut proc = DualMicSpatialProcessor::with_config(SpatialConfig::default());
        let hood_mono = kitchen.synth_range_hood(320 * 60, 0x501A_0003, 0.06);
        let (hood_l, hood_r) = kitchen.place_point_source(&hood_mono, -45.0);
        let mut left = [0i16; 320];
        let mut right = [0i16; 320];
        let mut out = [0i16; 320];
        for blk in 0..60 {
            let base = blk * 320;
            for i in 0..320 {
                left[i] = f32_to_i16(hood_l[base + i]);
                right[i] = f32_to_i16(hood_r[base + i]);
            }
            proc.process_stereo_16k_into(&left, &right, false, false, &mut out);
        }
        assert!(
            !proc.polarity_inverted()
                && !proc.inverted_polarity_suspected()
                && !proc.telemetry().polarity_inverted,
            "in-phase dual-mic array must never trip auto-polarity correction"
        );
        assert!(
            proc.last_coherence() >= 0.65,
            "in-phase directional source should keep high coherence, got {:.3}",
            proc.last_coherence()
        );
    }

    #[test]
    fn tonal_reverb_echo_after_in_phase_speech_never_latches_inverted_polarity() {
        let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
        let mut proc = DualMicSpatialProcessor::with_config(SpatialConfig::default());
        // 1. Confirm normal in-phase dual-mic array using directional broadband speech/ambience.
        let src = kitchen.synth_range_hood(320 * 60, 0x501A_0007, 0.08);
        let (l_ok, r_ok) = kitchen.place_point_source(&src, 15.0);
        let mut left = [0i16; 320];
        let mut right = [0i16; 320];
        let mut out = [0i16; 320];
        for blk in 0..60 {
            let base = blk * 320;
            for i in 0..320 {
                left[i] = f32_to_i16(l_ok[base + i]);
                right[i] = f32_to_i16(r_ok[base + i]);
            }
            proc.process_stereo_16k_into(&left, &right, false, false, &mut out);
        }
        assert!(!proc.polarity_inverted());
        assert!(
            proc.in_phase_confidence >= DEAD_HOLD_BLOCKS,
            "sustained in-phase audio must build in_phase_confidence, got {}",
            proc.in_phase_confidence
        );

        // 2. Feed a comb-filtered / tonal echo burst with inverted phase; must NEVER flip polarity.
        let mut phase = 0.0f32;
        for blk in 0..60 {
            for i in 0..320 {
                let tone = (phase * 2.0 * PI * 900.0 / 16_000.0).sin() * 0.25;
                phase += 1.0;
                left[i] = f32_to_i16(tone);
                right[i] = f32_to_i16(-tone);
            }
            proc.process_stereo_16k_into(&left, &right, false, blk < 10, &mut out);
        }
        assert!(
            !proc.polarity_inverted(),
            "tonal/reverb echo after confirmed in-phase speech must never false-latch polarity_inverted"
        );
    }

    #[test]
    fn auto_polarity_correction_latches_inverted_speech_across_angles_and_after_startup_noise() {
        use crate::virtual_room::synth_speech_band_16k;

        let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
        let speech_len = 320 * 200; // 4.0 s
        let speech_i16 = synth_speech_band_16k(speech_len, 0x501A_0011, 0.35);
        let speech_f32: Vec<f32> = speech_i16.iter().map(|&s| s as f32 / 32_768.0).collect();

        for deg in [0.0f32, 15.0, 25.0, 45.0, 60.0, 90.0] {
            let mut proc = DualMicSpatialProcessor::with_config(SpatialConfig::default());
            let (sig_l, sig_r) = kitchen.place_point_source(&speech_f32, deg);
            let mut left = [0i16; 320];
            let mut right = [0i16; 320];
            let mut out = [0i16; 320];
            let mut peak_coh = 0.0f32;
            for blk in 0..200 {
                let base = blk * 320;
                for i in 0..320 {
                    left[i] = f32_to_i16(sig_l[base + i]);
                    right[i] = f32_to_i16(-sig_r[base + i]);
                }
                proc.process_stereo_16k_into(&left, &right, false, false, &mut out);
                if blk >= 120 {
                    peak_coh = peak_coh.max(proc.last_coherence());
                }
            }
            assert!(
                proc.polarity_inverted(),
                "inverted speech at {deg} deg must latch polarity_inverted"
            );
            assert!(
                peak_coh >= 0.85,
                "inverted speech at {deg} deg must recover coherence >= 0.85, got {peak_coh:.3}"
            );
        }

        // Startup 600 ms common-mode noise followed by 3.4 s inverted directional source at -55 deg
        // must drain startup in_phase_confidence and still recover polarity cleanly.
        let mut proc = DualMicSpatialProcessor::with_config(SpatialConfig::default());
        let src = kitchen.synth_range_hood(320 * 200, 0x501A_0012, 0.08);
        let (src_l, src_r) = kitchen.place_point_source(&src, -55.0);
        let cm_noise = kitchen.synth_range_hood(320 * 30, 0x501A_0013, 0.25);
        let mut left = [0i16; 320];
        let mut right = [0i16; 320];
        let mut out = [0i16; 320];
        let mut peak_coh = 0.0f32;
        for blk in 0..200 {
            let base = blk * 320;
            for i in 0..320 {
                let cm = if blk < 30 { cm_noise[base + i] } else { 0.0 };
                left[i] = f32_to_i16(src_l[base + i] + cm);
                right[i] = f32_to_i16(-src_r[base + i] + cm);
            }
            proc.process_stereo_16k_into(&left, &right, false, false, &mut out);
            if blk >= 140 {
                peak_coh = peak_coh.max(proc.last_coherence());
            }
        }
        assert!(
            proc.polarity_inverted(),
            "startup common-mode noise must not permanently block inverted-hardware recovery"
        );
        assert!(
            peak_coh >= 0.85,
            "coherence after startup-noise recovery must reach >= 0.85, got {peak_coh:.3}"
        );
    }

    #[test]
    fn quiet_idle_and_narrowband_antiphase_hum_never_latch_polarity_inversion() {
        use crate::virtual_room::synth_speech_band_16k;

        let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
        let mut proc = DualMicSpatialProcessor::with_config(SpatialConfig::default());
        let mut left = [0i16; 320];
        let mut right = [0i16; 320];
        let mut out = [0i16; 320];

        // 1. Quiet-room ~-52 dBFS anti-phase 500 Hz hum right after boot (`in_phase_confidence == 0`),
        // reproducing quiet post-boot idle anti-phase hum (`min_corr=-0.90, max_corr=-0.06, -53 dBFS`).
        let mut phase = 0.0f32;
        for _blk in 0..150 {
            for i in 0..320 {
                let hum = (phase * 2.0 * PI * 500.0 / 16_000.0).sin() * 0.0035;
                phase += 1.0;
                left[i] = f32_to_i16(hum);
                right[i] = f32_to_i16(-hum);
            }
            proc.process_stereo_16k_into(&left, &right, false, false, &mut out);
        }
        assert!(
            !proc.polarity_inverted(),
            "quiet -52 dBFS idle anti-phase hum must never latch polarity_inverted"
        );

        // 2. Active-level -36 dBFS narrowband 437.5 Hz standing-wave/appliance tone for 5 full
        // seconds (reproducing active-level narrowband appliance hum, `min_corr=-0.76, max_corr=-0.07`).
        for _blk in 0..250 {
            for i in 0..320 {
                let tone = (phase * 2.0 * PI * 437.5 / 16_000.0).sin() * 0.022;
                phase += 1.0;
                left[i] = f32_to_i16(tone);
                right[i] = f32_to_i16(-tone);
            }
            proc.process_stereo_16k_into(&left, &right, false, false, &mut out);
        }
        assert!(
            !proc.polarity_inverted(),
            "sustained narrowband -36 dBFS anti-phase hum must never latch polarity_inverted"
        );

        // 2b. A single 20 ms broadband anti-phase clatter transient immediately after 5 s of
        // narrowband hum must NEVER flip `polarity_inverted` (narrowband hum must not prime the
        // 25-block broadband flip streak).
        let burst = synth_speech_band_16k(320 * 2, 0x501A_001A, 0.25);
        for blk in 0..2 {
            let base = blk * 320;
            for i in 0..320 {
                left[i] = burst[base + i];
                right[i] = burst[base + i].saturating_neg();
            }
            proc.process_stereo_16k_into(&left, &right, false, false, &mut out);
        }
        assert!(
            !proc.polarity_inverted(),
            "narrowband hum must not prime broadband polarity flip streak for a brief transient"
        );

        // 3. Subsequent normal in-phase speech must immediately retain high coherence.
        let speech_i16 = synth_speech_band_16k(320 * 50, 0x501A_0019, 0.35);
        let speech_f32: Vec<f32> = speech_i16.iter().map(|&s| s as f32 / 32_768.0).collect();
        let (sl, sr) = kitchen.place_point_source(&speech_f32, 10.0);
        let mut peak_coh = 0.0f32;
        for blk in 0..50 {
            let base = blk * 320;
            for i in 0..320 {
                left[i] = f32_to_i16(sl[base + i]);
                right[i] = f32_to_i16(sr[base + i]);
            }
            proc.process_stereo_16k_into(&left, &right, true, false, &mut out);
            peak_coh = peak_coh.max(proc.last_coherence());
        }
        assert!(!proc.polarity_inverted());
        assert!(
            peak_coh >= 0.85,
            "in-phase speech coherence must stay >= 0.85 after quiet/narrowband hum, got {peak_coh:.3}"
        );
    }

    #[test]
    fn false_latched_polarity_reverts_cleanly_on_broadband_in_phase_speech() {
        use crate::virtual_room::synth_speech_band_16k;

        let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
        let mut proc = DualMicSpatialProcessor::with_config(SpatialConfig::default());
        // Simulate a stale mis-latched polarity state.
        proc.toggle_polarity_inversion(-0.80, -0.10);
        assert!(proc.polarity_inverted());

        let speech_i16 = synth_speech_band_16k(320 * 120, 0x501A_0021, 0.35);
        let speech_f32: Vec<f32> = speech_i16.iter().map(|&s| s as f32 / 32_768.0).collect();
        let (sl, sr) = kitchen.place_point_source(&speech_f32, 0.0);
        let mut left = [0i16; 320];
        let mut right = [0i16; 320];
        let mut out = [0i16; 320];
        let mut peak_coh_after = 0.0f32;
        for blk in 0..120 {
            let base = blk * 320;
            for i in 0..320 {
                left[i] = f32_to_i16(sl[base + i]);
                right[i] = f32_to_i16(sr[base + i]);
            }
            proc.process_stereo_16k_into(&left, &right, true, false, &mut out);
            if blk >= 60 {
                peak_coh_after = peak_coh_after.max(proc.last_coherence());
            }
        }
        assert!(
            !proc.polarity_inverted(),
            "mis-latched polarity_inverted must revert to false on sustained broadband in-phase speech"
        );
        assert!(
            peak_coh_after >= 0.85,
            "coherence must recover >= 0.85 after polarity revert, got {peak_coh_after:.3}"
        );
    }

    #[test]
    fn out_of_band_hum_plus_quiet_antiphase_broadband_noise_and_stale_streak_never_flip_polarity() {
        use crate::virtual_room::synth_speech_band_16k;

        // 1. Strong in-phase 125 Hz out-of-band appliance tone (~-36 dBFS) + quiet -53 dBFS
        // anti-phase broadband noise inside speech band must NEVER pass the speech-band energy
        // gate and must NEVER latch polarity_inverted (or warn).
        let mut proc = DualMicSpatialProcessor::with_config(SpatialConfig::default());
        let quiet_noise = synth_speech_band_16k(320 * 100, 0x501A_0031, 0.0045);
        let mut left = [0i16; 320];
        let mut right = [0i16; 320];
        let mut out = [0i16; 320];
        let mut phase = 0.0f32;
        for blk in 0..100 {
            let base = blk * 320;
            for i in 0..320 {
                let hum_125hz = (phase * 2.0 * PI * 125.0 / 16_000.0).sin() * 0.022;
                phase += 1.0;
                let n_f = quiet_noise[base + i] as f32 / 32_768.0;
                left[i] = f32_to_i16(hum_125hz + n_f);
                right[i] = f32_to_i16(hum_125hz - n_f);
            }
            proc.process_stereo_16k_into(&left, &right, false, false, &mut out);
        }
        assert!(
            !proc.polarity_inverted(),
            "out-of-band -36 dBFS 125 Hz tone + -53 dBFS anti-phase noise must never latch polarity"
        );
        assert!(
            !proc.inverted_polarity_suspected(),
            "out-of-band hum + quiet noise floor must not raise narrowband polarity warning"
        );

        // 2. Accumulated anti-phase broadband evidence (480 ms = 24 blocks, 1 short of latch)
        // followed by 5 s of -53 dBFS quiet anti-phase hum MUST decay back to 0 so a subsequent
        // 20 ms broadband transient cannot complete a stale flip.
        let mut proc2 = DualMicSpatialProcessor::with_config(SpatialConfig::default());
        let pre_burst = synth_speech_band_16k(320 * 24, 0x501A_0032, 0.25);
        for blk in 0..24 {
            let base = blk * 320;
            for i in 0..320 {
                left[i] = pre_burst[base + i];
                right[i] = pre_burst[base + i].saturating_neg();
            }
            proc2.process_stereo_16k_into(&left, &right, false, false, &mut out);
        }
        assert!(!proc2.polarity_inverted());
        let mut hum_phase = 0.0f32;
        for _blk in 0..250 {
            for i in 0..320 {
                let hum = (hum_phase * 2.0 * PI * 500.0 / 16_000.0).sin() * 0.0032;
                hum_phase += 1.0;
                left[i] = f32_to_i16(hum);
                right[i] = f32_to_i16(-hum);
            }
            proc2.process_stereo_16k_into(&left, &right, false, false, &mut out);
        }
        let final_burst = synth_speech_band_16k(320 * 2, 0x501A_0033, 0.25);
        for blk in 0..2 {
            let base = blk * 320;
            for i in 0..320 {
                left[i] = final_burst[base + i];
                right[i] = final_burst[base + i].saturating_neg();
            }
            proc2.process_stereo_16k_into(&left, &right, false, false, &mut out);
        }
        assert!(
            !proc2.polarity_inverted(),
            "5 s of quiet hum must decay accumulated broadband polarity streak before a later transient"
        );
    }

    #[test]
    fn stationary_room_and_media_ambience_unfreeze_and_adapt_while_speech_onset_freezes() {
        use crate::virtual_room::{db_to_linear, synth_speech_band_16k};

        let make_mod_pink = |len: usize, base_db: f32, mod_db: f32, mod_hz: f32, seed: u64| -> Vec<f32> {
            let mut st = seed;
            let mut next_norm = || -> f32 {
                st ^= st << 13;
                st ^= st >> 7;
                st ^= st << 17;
                let u1 = (((st >> 40) as f32) / ((1u64 << 24) as f32)).max(1e-6);
                st ^= st << 13;
                st ^= st >> 7;
                st ^= st << 17;
                let u2 = ((st >> 40) as f32) / ((1u64 << 24) as f32);
                (-2.0 * u1.ln()).sqrt() * (2.0 * PI * u2).cos()
            };
            let mut b0 = 0.0f32;
            let mut b1 = 0.0f32;
            let mut out = Vec::with_capacity(len);
            for i in 0..len {
                let w = next_norm();
                b0 = 0.99 * b0 + 0.01 * w;
                b1 = 0.90 * b1 + 0.10 * w;
                let p = 0.6 * b0 + 0.3 * b1 + 0.1 * w;
                let env = db_to_linear(
                    base_db + mod_db * (2.0 * PI * mod_hz * (i as f32) / 16_000.0).sin(),
                );
                out.push(p * env * 2.5);
            }
            out
        };

        // 1. Quiet Office room ambience (-55 dBFS pink with ±5 dB slow HVAC modulation, 10 s):
        //    must stay unfrozen (< 20% frozen) with zero rollback churn.
        let mut office = DualMicSpatialProcessor::with_config(SpatialConfig::default());
        let n_office = 16_000 * 10;
        let off_l = make_mod_pink(n_office, -55.0, 5.0, 0.5, 0x0FF1_CE01);
        let off_r = make_mod_pink(n_office, -55.0, 5.0, 0.5, 0x0FF1_CE02);
        let mut left = [0i16; 320];
        let mut right = [0i16; 320];
        let mut out = [0i16; 320];
        let mut office_frozen = 0usize;
        let office_blocks = n_office / 320;
        for blk in 0..office_blocks {
            let base = blk * 320;
            for i in 0..320 {
                left[i] = f32_to_i16(off_l[base + i]);
                right[i] = f32_to_i16(off_r[base + i]);
            }
            office.process_stereo_16k_into(&left, &right, false, false, &mut out);
            if office.telemetry().noise_frozen {
                office_frozen += 1;
            }
        }
        let office_frozen_pct = (office_frozen as f32) * 100.0 / (office_blocks as f32);
        assert!(
            office_frozen_pct < 20.0 && office.rollback_count() <= 2,
            "quiet office ambience must stay unfrozen (<20%) without rollback churn; got frozen={office_frozen_pct:.1}% rollbacks={}",
            office.rollback_count()
        );

        // 2. Continuous directional media/kitchen ambience (-32 dBFS, 10 s):
        //    must stay mostly unfrozen (< 20% frozen) and adapt noise_cov cleanly.
        let mut media_proc = DualMicSpatialProcessor::with_config(SpatialConfig::default());
        let n_media = 16_000 * 10;
        let mut st: u64 = 0x4ED1_A001;
        let mut lp = 0.0f32;
        let mut media_mono = Vec::with_capacity(n_media);
        let media_gain = db_to_linear(-32.0);
        for i in 0..n_media {
            st ^= st << 13;
            st ^= st >> 7;
            st ^= st << 17;
            let w = (((st >> 40) as f32) / ((1u64 << 24) as f32)) * 2.0 - 1.0;
            lp = 0.85 * lp + 0.15 * w;
            let t = i as f32 / 16_000.0;
            let beat = if ((t * 2.0) % 1.0) < 0.18 { 1.0 } else { 0.0 };
            let dyn_env = 0.65 + 0.35 * (2.0 * PI * 0.8 * t).sin();
            let s = dyn_env
                * (lp
                    + 0.6 * beat * (2.0 * PI * 92.0 * t).sin()
                    + 0.35 * (2.0 * PI * 440.0 * t).sin()
                    + 0.25 * (2.0 * PI * 660.0 * t).sin());
            media_mono.push(s * media_gain);
        }
        let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
        let (med_l, med_r) = kitchen.place_point_source(&media_mono, -45.0);
        let mut media_frozen = 0usize;
        let media_blocks = n_media / 320;
        for blk in 0..media_blocks {
            let base = blk * 320;
            for i in 0..320 {
                left[i] = f32_to_i16(med_l[base + i]);
                right[i] = f32_to_i16(med_r[base + i]);
            }
            media_proc.process_stereo_16k_into(&left, &right, false, false, &mut out);
            if media_proc.telemetry().noise_frozen {
                media_frozen += 1;
            }
        }
        let media_frozen_pct = (media_frozen as f32) * 100.0 / (media_blocks as f32);
        assert!(
            media_frozen_pct < 20.0 && media_proc.noise_hops_learned() >= 500,
            "continuous media ambience must unfreeze and adapt (<20% frozen, >=500 hops); got frozen={media_frozen_pct:.1}% hops={} rollbacks={}",
            media_proc.noise_hops_learned(),
            media_proc.rollback_count()
        );

        // 3. True transient near-field speech onset over the learned quiet office room
        //    must still freeze noise adaptation and trigger an 80 ms pre-onset rollback!
        let rb_before = office.rollback_count();
        let speech = synth_speech_band_16k(16_000, 0x59EE_C401, 0.25);
        let mut speech_frozen_blocks = 0usize;
        for chunk in speech.chunks_exact(320) {
            office.process_stereo_16k_into(chunk, chunk, false, false, &mut out);
            if office.telemetry().noise_frozen {
                speech_frozen_blocks += 1;
            }
        }
        assert!(
            office.rollback_count() > rb_before,
            "transient near-field speech onset must trigger 80 ms pre-onset covariance rollback"
        );
        assert!(
            speech_frozen_blocks >= 35,
            "near-field speech must freeze noise covariance across active speech (frozen {speech_frozen_blocks}/50 blocks)"
        );
    }

    #[test]
    fn nonstationary_kitchen_ambience_reacquires_without_rollback_churn_or_mvdr_collapse() {
        use crate::virtual_room::{db_to_linear, synth_speech_band_16k};

        struct TestRng(u64);
        impl TestRng {
            fn next_u64(&mut self) -> u64 {
                let mut x = self.0;
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                self.0 = x;
                x
            }
            fn next_f32(&mut self) -> f32 {
                (self.next_u64() >> 40) as f32 / ((1u32 << 24) as f32)
            }
            fn next_unit_normal(&mut self) -> f32 {
                let mut sum = 0.0f32;
                for _ in 0..4 {
                    sum += self.next_f32() - 0.5;
                }
                sum * 1.732_050_8
            }
        }

        let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
        let n = 16_000 * 20;
        let quiet_n = 16_000;

        // 1. Realistic non-stationary kitchen ambience: 1 s quiet baseline followed by 19 s of
        //    strongly modulated directional airflow (-55 deg, -30 dBFS) + intermittent clatter
        //    impulses pushing `energy_var_ema` solidly into 0.45..0.75 with `external_speech_active=false`.
        let mut hood_mono = kitchen.synth_range_hood(n, 0xCAFE_0001, db_to_linear(-30.0));
        for (i, sample) in hood_mono.iter_mut().enumerate() {
            if i < quiet_n {
                *sample = 0.0;
            } else {
                let t = i as f32 / 16_000.0;
                let m = 0.55
                    + 0.45 * (2.0 * PI * 3.1 * t).sin()
                    + 0.35 * (2.0 * PI * 6.7 * t + 0.8).sin();
                *sample *= (m * 1.35).max(0.25);
            }
        }
        let (hood_l, hood_r) = kitchen.place_point_source(&hood_mono, -55.0);

        let mut rng = TestRng(0xCAFE_0002);
        let q_amp = db_to_linear(-52.0);
        let mut clatter_l: Vec<f32> = (0..n).map(|_| rng.next_unit_normal() * q_amp).collect();
        let mut clatter_r: Vec<f32> = (0..n).map(|_| rng.next_unit_normal() * q_amp).collect();
        let mut pos = quiet_n + 400;
        while pos + 1_200 < n {
            let step = 2_400 + (rng.next_u64() as usize % 3_000);
            let dur = 128 + (rng.next_u64() as usize % 384);
            let amp = db_to_linear(-22.0 + rng.next_f32() * 5.0);
            let tau_i = (rng.next_f32() * 8.0 - 4.0).round() as isize;
            let mut hp_x = 0.0f32;
            let mut hp_y = 0.0f32;
            for j in 0..dur {
                let idx_l = pos + j;
                if idx_l >= n {
                    break;
                }
                let env = (-4.0 * (j as f32) / (dur as f32)).exp();
                let w = rng.next_unit_normal();
                let hp = 0.85 * (hp_y + w - hp_x);
                hp_x = w;
                hp_y = hp;
                let s = hp * env * amp;
                clatter_l[idx_l] += s;
                let idx_r = idx_l as isize + tau_i;
                if idx_r >= 0 && (idx_r as usize) < n {
                    clatter_r[idx_r as usize] += s * 0.9;
                }
            }
            pos += step;
        }

        let kitchen_l: Vec<i16> = (0..n).map(|i| f32_to_i16(hood_l[i] + clatter_l[i])).collect();
        let kitchen_r: Vec<i16> = (0..n).map(|i| f32_to_i16(hood_r[i] + clatter_r[i])).collect();

        let mut proc = DualMicSpatialProcessor::with_config(SpatialConfig::default());
        let mut out = [0i16; 320];
        let total_blocks = n / 320;
        let steady_start = total_blocks / 2;
        let mut steady_frozen = 0usize;
        let mut var_ema_samples = Vec::with_capacity(total_blocks - steady_start);
        let mut mvdr_samples = Vec::with_capacity(total_blocks - steady_start);

        for blk in 0..total_blocks {
            let base = blk * 320;
            proc.process_stereo_16k_into(
                &kitchen_l[base..base + 320],
                &kitchen_r[base..base + 320],
                false,
                false,
                &mut out,
            );
            if blk >= steady_start {
                let t = proc.telemetry();
                if t.noise_frozen {
                    steady_frozen += 1;
                }
                var_ema_samples.push(proc.energy_var_ema);
                mvdr_samples.push(t.mvdr_suppression_db);
            }
        }

        var_ema_samples.sort_by(f32::total_cmp);
        mvdr_samples.sort_by(f32::total_cmp);
        let var_median = var_ema_samples[var_ema_samples.len() / 2];
        let mvdr_median = mvdr_samples[mvdr_samples.len() / 2];
        let steady_blocks = total_blocks - steady_start;
        let frozen_ratio = (steady_frozen as f32) / (steady_blocks as f32);
        let hops = proc.noise_hops_learned();
        let rollbacks = proc.rollback_count();
        let rb_ratio = (rollbacks as f32) / (hops.max(1) as f32);

        assert!(
            (0.45..=0.75).contains(&var_median),
            "fixture must push steady-state energy_var_ema into 0.45..=0.75, got median={var_median:.3}"
        );
        assert!(
            frozen_ratio < 0.25,
            "non-stationary kitchen ambience must stay unfrozen (<25% steady-state), got {:.1}% (hops={hops}, rollbacks={rollbacks})",
            frozen_ratio * 100.0
        );
        assert!(
            hops >= 1_000 && rb_ratio < 0.25,
            "rollback churn must stay bounded (rollbacks/noise_hops < 0.25, hops >= 1000); got rollbacks={rollbacks}, hops={hops}, ratio={rb_ratio:.4}"
        );
        assert!(
            mvdr_median >= 1.5 && proc.telemetry().mvdr_suppression_db >= 1.5,
            "MVDR directional suppression must stay >= 1.5 dB without collapsing; got median={mvdr_median:.2} dB, end={:.2} dB",
            proc.telemetry().mvdr_suppression_db
        );

        // 2. Warm reacquisition continuity: shifting from a steady directional fridge (-40 dBFS)
        //    to louder non-stationary kitchen airflow (-28 dBFS) must adapt without collapsing MVDR.
        let n_shift = 16_000 * 15;
        let mut shift_mono = kitchen.synth_range_hood(n_shift, 0xABCD_0001, 1.0);
        for (i, sample) in shift_mono.iter_mut().enumerate() {
            let t = i as f32 / 16_000.0;
            if i < 16_000 * 3 {
                *sample *= db_to_linear(-40.0);
            } else {
                let m = 0.55
                    + 0.45 * (2.0 * PI * 3.1 * t).sin()
                    + 0.35 * (2.0 * PI * 6.7 * t + 0.8).sin();
                *sample *= db_to_linear(-28.0) * (m * 1.35).max(0.25);
            }
        }
        let (sh_l_f, sh_r_f) = kitchen.place_point_source(&shift_mono, -55.0);
        let sh_l: Vec<i16> = sh_l_f.iter().map(|&x| f32_to_i16(x)).collect();
        let sh_r: Vec<i16> = sh_r_f.iter().map(|&x| f32_to_i16(x)).collect();
        let mut proc_shift = DualMicSpatialProcessor::with_config(SpatialConfig::default());
        let mut reacquired_blk: Option<usize> = None;
        let mut saw_shift_freeze = false;
        let mut min_hops_post_shift = u32::MAX;
        let mut min_mvdr_post_reacquire = f32::INFINITY;
        let mut shift_steady_frozen = 0usize;
        let shift_blocks = n_shift / 320;
        for blk in 0..shift_blocks {
            let base = blk * 320;
            proc_shift.process_stereo_16k_into(
                &sh_l[base..base + 320],
                &sh_r[base..base + 320],
                false,
                false,
                &mut out,
            );
            let t = proc_shift.telemetry();
            if blk >= 150 {
                min_hops_post_shift = min_hops_post_shift.min(t.noise_hops);
                if t.noise_frozen {
                    saw_shift_freeze = true;
                } else if saw_shift_freeze && reacquired_blk.is_none() {
                    reacquired_blk = Some(blk);
                }
                if let Some(rb) = reacquired_blk
                    && blk >= rb + 5
                {
                    min_mvdr_post_reacquire = min_mvdr_post_reacquire.min(t.mvdr_suppression_db);
                }
            }
            if blk >= 400 && t.noise_frozen {
                shift_steady_frozen += 1;
            }
        }
        let shift_frozen_ratio = (shift_steady_frozen as f32) / ((shift_blocks - 400) as f32);
        let rb = reacquired_blk.expect("shifted non-stationary kitchen must warm-reacquire");
        assert!(
            rb <= 400,
            "warm reacquisition must complete within 5 s of shift (blk <= 400), got blk={rb}"
        );
        assert!(
            min_hops_post_shift >= 500,
            "warm ambience reacquisition must preserve learned noise covariance (hops >= 500), got min={min_hops_post_shift}"
        );
        assert!(
            min_mvdr_post_reacquire >= 5.0,
            "warm ambience reacquisition must keep MVDR suppression strong (>= 5.0 dB), got min={min_mvdr_post_reacquire:.2} dB"
        );
        assert!(
            shift_frozen_ratio < 0.25,
            "shifted non-stationary kitchen must stay unfrozen (< 25%), got {:.1}%",
            shift_frozen_ratio * 100.0
        );

        // 3. Paired negative control: real speech onset at +25 deg over the active non-stationary
        //    kitchen must still freeze promptly and trigger an 80 ms pre-onset rollback!
        let rb_before = proc.rollback_count();
        let speech_i16 = synth_speech_band_16k(16_000, 0x59EE_C401, 0.35);
        let speech_f: Vec<f32> = speech_i16.iter().map(|&s| s as f32 / 32_768.0).collect();
        let (sp_l, sp_r) = kitchen.place_point_source(&speech_f, 25.0);
        let mut left = [0i16; 320];
        let mut right = [0i16; 320];
        let mut speech_frozen_blocks = 0usize;
        let mut first_freeze_blk = None;
        for blk in 0..50 {
            let base = blk * 320;
            for i in 0..320 {
                let k_idx = 16_000 * 10 + base + i;
                left[i] = f32_to_i16(kitchen_l[k_idx] as f32 / 32_768.0 + sp_l[base + i]);
                right[i] = f32_to_i16(kitchen_r[k_idx] as f32 / 32_768.0 + sp_r[base + i]);
            }
            proc.process_stereo_16k_into(&left, &right, false, false, &mut out);
            if proc.telemetry().noise_frozen {
                speech_frozen_blocks += 1;
                if first_freeze_blk.is_none() {
                    first_freeze_blk = Some(blk);
                }
            }
        }
        assert!(
            first_freeze_blk.is_some_and(|b| b <= 4),
            "real speech onset over active kitchen must freeze promptly (<= 100 ms), got first_freeze_blk={first_freeze_blk:?}"
        );
        assert!(
            proc.rollback_count() > rb_before,
            "real speech onset over active kitchen must trigger 80 ms pre-onset covariance rollback (before={rb_before}, after={})",
            proc.rollback_count()
        );
        assert!(
            speech_frozen_blocks >= 35,
            "real speech onset must stay frozen across active speech (frozen {speech_frozen_blocks}/50 blocks)"
        );
    }

    #[test]
    fn delayed_external_vad_confirmation_executes_deferred_rollback() {
        let mut p = DualMicSpatialProcessor::default();
        let mut out = [0i16; 320];
        let q = VirtualSpatialKitchen::thinksmart_kitchen().synth_range_hood(26_560, 23, 0.001);
        let q: Vec<i16> = q.into_iter().map(f32_to_i16).collect();
        let s = crate::virtual_room::synth_speech_band_16k(16_000, 0x59EE_C401, 0.25);
        for f in q[..16_000].chunks_exact(320) {
            p.process_stereo_16k_into(f, f, false, false, &mut out);
        }
        for f in s.chunks_exact(320) {
            p.process_stereo_16k_into(f, f, true, false, &mut out);
        }
        assert_eq!(p.rollback_count(), 1);
        for f in q[16_000..26_240].chunks_exact(320) {
            p.process_stereo_16k_into(f, f, true, false, &mut out);
        }
        // Only 1 unfrozen frame (5 hops < INTERNAL_ROLLBACK_MIN_RING_HOPS) separates utterance 1
        // from utterance 2, so the internal onset guard latches before external VAD confirms.
        p.process_stereo_16k_into(&q[26_240..], &q[26_240..], false, false, &mut out);
        for (i, f) in s.chunks_exact(320).enumerate() {
            p.process_stereo_16k_into(f, f, i >= 2, false, &mut out);
        }
        assert_eq!(
            p.rollback_count(),
            2,
            "external VAD confirmation must execute deferred covariance rollback"
        );
    }

    #[test]
    fn digital_silence_does_not_inflate_ambient_flux_or_slow_speech_onset() {
        let mut p = DualMicSpatialProcessor::default();
        let mut out = [0i16; 320];
        let zeros = [0i16; 320];
        // Feed 1.5 s of exact digital silence.
        for _ in 0..75 {
            p.process_stereo_16k_into(&zeros, &zeros, false, false, &mut out);
        }
        assert!(
            p.ambient_var_ema < 0.05,
            "digital silence must not classify as high flux (got ambient_var_ema={:.4})",
            p.ambient_var_ema
        );
        // Immediate speech onset after digital silence must freeze on the first 20 ms frame
        // (2-hop stationary confirmation = 8 ms), not wait 24 ms for high-flux confirmation.
        let s = crate::virtual_room::synth_speech_band_16k(320, 0x59EE_C401, 0.25);
        p.process_stereo_16k_into(&s, &s, false, false, &mut out);
        assert!(
            p.telemetry().noise_frozen,
            "speech onset after digital silence must freeze within first 20 ms frame"
        );
    }

    #[test]
    fn acoustic_telemetry_distinguishes_quiet_clipping_imbalance_noise_and_post_clip() {
        use crate::virtual_room::{db_to_linear, synth_speech_band_16k};

        let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
        let mut out = [0i16; 320];

        // 1. Quiet room negative control (-62 dBFS floor): zero clips, low RMS/peaks, 0 imbalance.
        let mut quiet_proc = DualMicSpatialProcessor::new();
        let mut quiet_win: Option<SpatialTurnWindow> = None;
        let q_l = kitchen.synth_range_hood(320 * 25, 0x0A1E_0001, db_to_linear(-62.0));
        let q_r = kitchen.synth_range_hood(320 * 25, 0x0A1E_0002, db_to_linear(-62.0));
        for blk in 0..25 {
            let base = blk * 320;
            let fl: Vec<i16> = q_l[base..base + 320].iter().map(|&x| f32_to_i16(x)).collect();
            let fr: Vec<i16> = q_r[base..base + 320].iter().map(|&x| f32_to_i16(x)).collect();
            quiet_proc.process_stereo_16k_into(&fl, &fr, false, false, &mut out);
            let t = quiet_proc.telemetry();
            match &mut quiet_win {
                Some(w) => w.observe(t),
                None => quiet_win = Some(SpatialTurnWindow::from_telemetry(t)),
            }
        }
        let qw = quiet_win.unwrap();
        assert_eq!(qw.latest.health, MicArrayHealth::DualSteered);
        assert_eq!(qw.latest.cap_ch0_clip_samples, 0);
        assert_eq!(qw.latest.cap_ch1_clip_samples, 0);
        assert_eq!(qw.latest.post_clip_samples, 0);
        assert!(qw.max_cap_ch0_rms_dbfs <= -52.0, "quiet ch0={}", qw.max_cap_ch0_rms_dbfs);
        assert!(qw.max_cap_ch1_rms_dbfs <= -52.0, "quiet ch1={}", qw.max_cap_ch1_rms_dbfs);
        assert!(qw.max_cap_ch0_peak < 0.03 && qw.max_cap_ch1_peak < 0.03);
        assert_eq!(qw.max_cap_imbalance_db, 0.0);

        // 2. Dual-channel capture overload (+6 dB over full scale on both mics):
        //    both channels report rail clipping while health stays DualSteered, and turn window
        //    preserves peak & clip deltas even after settling back to quiet.
        let mut dual_clip = DualMicSpatialProcessor::new();
        let zeros = [0i16; 320];
        dual_clip.process_stereo_16k_into(&zeros, &zeros, false, false, &mut out);
        let mut clip_win = SpatialTurnWindow::from_telemetry(dual_clip.telemetry());
        for blk in 0..10 {
            let mut fl = [0i16; 320];
            let mut fr = [0i16; 320];
            for i in 0..320 {
                let n = (blk * 320 + i) as f32;
                let v = 2.0 * (2.0 * PI * 620.0 * n / 16_000.0).sin();
                fl[i] = f32_to_i16(v);
                fr[i] = f32_to_i16(v);
            }
            dual_clip.process_stereo_16k_into(&fl, &fr, true, false, &mut out);
            clip_win.observe(dual_clip.telemetry());
        }
        for _ in 0..10 {
            dual_clip.process_stereo_16k_into(&zeros, &zeros, false, false, &mut out);
            clip_win.observe(dual_clip.telemetry());
        }
        assert_eq!(clip_win.latest.health, MicArrayHealth::DualSteered);
        assert!(clip_win.cap_ch0_clip_delta() > 500, "ch0 clips={}", clip_win.cap_ch0_clip_delta());
        assert!(clip_win.cap_ch1_clip_delta() > 500, "ch1 clips={}", clip_win.cap_ch1_clip_delta());
        assert!(clip_win.max_cap_ch0_peak >= 0.999);
        assert!(clip_win.max_cap_ch1_peak >= 0.999);
        assert!(clip_win.latest.cap_ch0_peak < 0.01, "settled frame must be quiet");

        // 3. Stereo one-channel fail (dead right mic) AND partial 15 dB mic occlusion:
        let mut dead_r = DualMicSpatialProcessor::new();
        let mut dead_win: Option<SpatialTurnWindow> = None;
        let speech = synth_speech_band_16k(320 * 35, 0x1010_0001, 0.35);
        for chunk in speech.chunks_exact(320) {
            dead_r.process_stereo_16k_into(chunk, &zeros, true, false, &mut out);
            let t = dead_r.telemetry();
            match &mut dead_win {
                Some(w) => w.observe(t),
                None => dead_win = Some(SpatialTurnWindow::from_telemetry(t)),
            }
        }
        let dw = dead_win.unwrap();
        assert_eq!(dw.latest.health, MicArrayHealth::LeftFallback);
        assert!(dw.failover_any);
        assert!(dw.max_cap_ch0_rms_dbfs > -28.0);
        assert!(dw.max_cap_ch1_rms_dbfs <= -115.0);
        assert!(dw.max_cap_imbalance_db >= 80.0, "imb={}", dw.max_cap_imbalance_db);
        assert_eq!(dw.latest.cap_ch0_clip_samples, 0);
        assert_eq!(dw.latest.cap_ch1_clip_samples, 0);

        let mut imb_proc = DualMicSpatialProcessor::new();
        let mut imb_win: Option<SpatialTurnWindow> = None;
        let atten_15db = db_to_linear(-15.0);
        for chunk in speech.chunks_exact(320).take(25) {
            let right_att: Vec<i16> = chunk
                .iter()
                .map(|&s| ((s as f32) * atten_15db).round() as i16)
                .collect();
            imb_proc.process_stereo_16k_into(chunk, &right_att, true, false, &mut out);
            let t = imb_proc.telemetry();
            match &mut imb_win {
                Some(w) => w.observe(t),
                None => imb_win = Some(SpatialTurnWindow::from_telemetry(t)),
            }
        }
        let iw = imb_win.unwrap();
        assert_eq!(iw.latest.health, MicArrayHealth::DualSteered);
        assert!(
            (13.0..=17.0).contains(&iw.max_cap_imbalance_db),
            "expected ~15 dB partial mic occlusion imbalance, got {:.2} dB",
            iw.max_cap_imbalance_db
        );
        assert_eq!(iw.latest.cap_ch0_clip_samples, 0);
        assert_eq!(iw.latest.cap_ch1_clip_samples, 0);
        assert_eq!(iw.latest.post_clip_samples, 0);

        // 4. Unclipped noisy family room (directional range hood at -24 dBFS):
        //    elevated balanced capture RMS, zero capture/post clips, and MVDR+CDR lowers out RMS.
        let mut noisy_proc = DualMicSpatialProcessor::new();
        let mut noisy_win: Option<SpatialTurnWindow> = None;
        let hood = kitchen.synth_range_hood(320 * 40, 0x400D_0001, db_to_linear(-24.0));
        let (hl, hr) = kitchen.place_point_source(&hood, -55.0);
        for blk in 0..40 {
            let base = blk * 320;
            let fl: Vec<i16> = hl[base..base + 320].iter().map(|&x| f32_to_i16(x)).collect();
            let fr: Vec<i16> = hr[base..base + 320].iter().map(|&x| f32_to_i16(x)).collect();
            noisy_proc.process_stereo_16k_into(&fl, &fr, false, false, &mut out);
            let t = noisy_proc.telemetry();
            match &mut noisy_win {
                Some(w) => w.observe(t),
                None => noisy_win = Some(SpatialTurnWindow::from_telemetry(t)),
            }
        }
        let nw = noisy_win.unwrap();
        assert_eq!(nw.latest.health, MicArrayHealth::DualSteered);
        assert_eq!(nw.latest.cap_ch0_clip_samples, 0);
        assert_eq!(nw.latest.cap_ch1_clip_samples, 0);
        assert_eq!(nw.latest.post_clip_samples, 0);
        assert!(nw.max_cap_imbalance_db < 4.0, "imb={}", nw.max_cap_imbalance_db);
        assert!(
            nw.latest.out_rms_dbfs < nw.latest.cap_ch0_rms_dbfs - 3.0,
            "MVDR+CDR should lower idle hood out_rms ({:.1}) below cap_ch0_rms ({:.1})",
            nw.latest.out_rms_dbfs,
            nw.latest.cap_ch0_rms_dbfs
        );

        // 5. Post-processing WOLA clipping with clean unclipped capture:
        //    train directional MVDR noise covariance on -55 deg hood, then feed hot unclipped
        //    (peak <= 0.90, 0 capture clips) out-of-phase transient so WNG-bounded MVDR weights
        //    (||w||_2 <= sqrt(2)) push WOLA output past rail while capture remains strictly unclipped.
        let mut post_proc = DualMicSpatialProcessor::with_config(SpatialConfig {
            mvdr_enabled: true,
            cdr_enabled: false,
            wng_min_db: -3.0,
            ..SpatialConfig::default()
        });
        for blk in 0..35 {
            let base = blk * 320;
            let fl: Vec<i16> = hl[base..base + 320].iter().map(|&x| f32_to_i16(x)).collect();
            let fr: Vec<i16> = hr[base..base + 320].iter().map(|&x| f32_to_i16(x)).collect();
            post_proc.process_stereo_16k_into(&fl, &fr, false, false, &mut out);
        }
        let mut hot_l = [0i16; 320];
        let mut hot_r = [0i16; 320];
        let mut post_win = SpatialTurnWindow::from_telemetry(post_proc.telemetry());
        for blk in 0..10 {
            for i in 0..320 {
                let n = (blk * 320 + i) as f32;
                let ph = 2.0 * PI * 500.0 * n / 16_000.0;
                // Quadrature hot unclipped stereo (peak 0.88 < rail) maximizes MVDR's
                // WNG-bounded conjugate weight projection (`||w||_2 <= sqrt(2)` -> gain ~1.35x).
                hot_l[i] = f32_to_i16(0.88 * ph.sin());
                hot_r[i] = f32_to_i16(0.88 * ph.cos());
            }
            post_proc.process_stereo_16k_into(&hot_l, &hot_r, true, false, &mut out);
            post_win.observe(post_proc.telemetry());
        }
        let pt = post_proc.telemetry();
        assert_eq!(pt.cap_ch0_clip_samples, 0, "capture ch0 must be unclipped");
        assert_eq!(pt.cap_ch1_clip_samples, 0, "capture ch1 must be unclipped");
        assert!(post_win.max_cap_ch0_peak < 0.92 && post_win.max_cap_ch1_peak < 0.92);
        assert!(
            post_win.post_clip_delta() > 0 && post_win.max_out_peak >= 0.999,
            "expected post-processing WOLA clipping on hot unclipped input, got post_clips={} max_out_peak={}",
            post_win.post_clip_delta(),
            post_win.max_out_peak
        );
    }

    #[test]
    fn spatial_turn_window_sanitizes_nonfinite_and_handles_counter_rollover() {
        let dirty = SpatialTelemetry {
            cap_ch0_rms_dbfs: f32::NAN,
            cap_ch1_rms_dbfs: f32::INFINITY,
            cap_ch0_peak: f32::NAN,
            cap_ch1_peak: f32::NEG_INFINITY,
            out_rms_dbfs: f32::NAN,
            out_peak: 9.0,
            cap_ch0_clip_samples: u64::MAX - 5,
            cap_ch1_clip_samples: 100,
            post_clip_samples: 50,
            ..SpatialTelemetry::default()
        };
        let mut w = SpatialTurnWindow::from_telemetry(dirty);
        assert_eq!(w.max_cap_ch0_rms_dbfs, -120.0);
        assert_eq!(w.max_cap_ch1_rms_dbfs, -120.0);
        assert_eq!(w.max_cap_ch0_peak, 0.0);
        assert_eq!(w.max_cap_ch1_peak, 0.0);
        assert_eq!(w.max_out_peak, 1.0);
        assert_eq!(w.max_cap_imbalance_db, 0.0);

        // Saturating high boundary + simulated counter reset/rollover (latest < start -> delta 0).
        let rolled = SpatialTelemetry {
            cap_ch0_rms_dbfs: -18.0,
            cap_ch1_rms_dbfs: -30.0,
            cap_ch0_peak: 0.5,
            cap_ch1_peak: 0.125,
            out_rms_dbfs: -20.0,
            out_peak: 0.4,
            cap_ch0_clip_samples: u64::MAX,
            cap_ch1_clip_samples: 10,
            post_clip_samples: 5,
            ..SpatialTelemetry::default()
        };
        w.observe(rolled);
        assert_eq!(w.cap_ch0_clip_delta(), 5);
        assert_eq!(w.cap_ch1_clip_delta(), 0, "counter reset must saturate to 0, never underflow");
        assert_eq!(w.post_clip_delta(), 0, "counter reset must saturate to 0, never underflow");
        assert!((w.max_cap_imbalance_db - 12.0).abs() < 1e-4);
    }
}
