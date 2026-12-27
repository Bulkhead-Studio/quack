// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Lock-free zero-PII wake engine telemetry accumulators and rolling utterance peak RMS ring.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Sentinel quiet-NaN bit pattern representing `None` for atomic `adapt_max_neg_margin` storage.
const NO_MARGIN_BITS: u32 = 0x7fc0_0000;
/// Rolling 1.0 s (50 x 20 ms) utterance peak RMS buffer used by high-confidence bypass so
/// post-word silence (+180..+300 ms after `"Quack"`) never masks the actual wake phrase energy.
const UTTERANCE_RMS_WINDOW_FRAMES: usize = 50;

/// Zero-PII wake engine runtime & online-adaptation health snapshot for `core.rs` / `quackctl health`.
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct WakeTelemetrySnapshot {
    /// Total wake detector evaluations completed across active sessions.
    pub evals_total: u64,
    /// Total `MicMode::Wake` frames during which neural wake dispatch (`WhisperWake`) was active.
    pub eval_frames_total: u64,
    /// Total `MicMode::Wake` frames observed by the wake thread.
    pub wake_frames_total: u64,
    /// Cumulative multi-thread wake CPU time in microseconds across active sessions.
    pub eval_total_cpu_us: u64,
    /// Percentage of `MicMode::Wake` frames with active neural wake dispatch (`0.0..=100.0`).
    pub eval_duty_pct: f32,
    /// Multi-thread wake CPU utilization as `%` of 1 core over `MicMode::Wake` audio duration
    /// (sum of `wake-whisper` coordinator + ONNX Runtime intra-op worker pool threads).
    pub eval_total_cpu_pct: f32,
    /// Confirmed positive-turn embeddings retained across active `WhisperWake` slots.
    pub adapt_pos: u32,
    /// Rejected false-wake embeddings retained across active `WhisperWake` slots.
    pub adapt_fp: u32,
    /// Minimum negative-bank safety margin (`threshold - max_neg_score`) across adapted slots.
    pub adapt_max_neg_margin: Option<f32>,
}

/// Per-interval wake duty & CPU rollup computed by diffing two [`WakeTelemetrySnapshot`]s.
///
/// Prevents process-lifetime cumulative averages from masking burst spikes or smearing a noisy
/// boot window across hours of quiet silence.
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct WakeRollupInterval {
    /// Wake detector evaluations completed during this rollup interval.
    pub evals_delta: u64,
    /// Wake detector evaluation rate during this interval (`None` if `elapsed_secs <= 0` or non-finite).
    pub evals_per_min: Option<f32>,
    /// Percentage of `MicMode::Wake` frames in this interval with active neural wake dispatch.
    pub eval_duty_pct: f32,
    /// Multi-thread wake CPU utilization as `%` of 1 core over this interval's `MicMode::Wake` audio.
    pub eval_total_cpu_pct: f32,
}

impl WakeTelemetrySnapshot {
    /// Computes per-interval wake rollup metrics since an earlier snapshot `prev` over
    /// `elapsed_secs`. Safe across counter resets, zero-frame intervals, and non-finite inputs.
    pub fn interval_since(&self, prev: &Self, elapsed_secs: f32) -> WakeRollupInterval {
        let evals_delta = self.evals_total.saturating_sub(prev.evals_total);
        let delta_eval_frames = self.eval_frames_total.saturating_sub(prev.eval_frames_total);
        let delta_wake_frames = self.wake_frames_total.saturating_sub(prev.wake_frames_total);
        let delta_cpu_us = self.eval_total_cpu_us.saturating_sub(prev.eval_total_cpu_us);

        let eval_duty_pct = if delta_wake_frames == 0 {
            0.0
        } else {
            let pct = ((delta_eval_frames as f64 / delta_wake_frames as f64) * 100.0) as f32;
            if pct.is_finite() {
                pct.clamp(0.0, 100.0)
            } else {
                0.0
            }
        };

        let eval_total_cpu_pct = if delta_wake_frames == 0 {
            0.0
        } else {
            let wake_audio_s = delta_wake_frames as f64 * (audio::FRAME_MS as f64 / 1000.0);
            let cpu_s = delta_cpu_us as f64 / 1_000_000.0;
            let pct = ((cpu_s / wake_audio_s) * 100.0) as f32;
            if pct.is_finite() { pct.max(0.0) } else { 0.0 }
        };

        let evals_per_min = (elapsed_secs.is_finite() && elapsed_secs > 0.0)
            .then(|| evals_delta as f32 / (elapsed_secs / 60.0))
            .filter(|v| v.is_finite());

        WakeRollupInterval {
            evals_delta,
            evals_per_min,
            eval_duty_pct,
            eval_total_cpu_pct,
        }
    }
}

/// Lock-free atomic wake engine telemetry accumulator updated on the wake thread.
pub struct WakeTelemetry {
    evals_total: AtomicU64,
    eval_frames_total: AtomicU64,
    wake_frames_total: AtomicU64,
    eval_total_cpu_us: AtomicU64,
    adapt_pos: AtomicU32,
    adapt_fp: AtomicU32,
    adapt_max_neg_margin_bits: AtomicU32,
}

impl Default for WakeTelemetry {
    fn default() -> Self {
        Self::new()
    }
}

impl WakeTelemetry {
    pub const fn new() -> Self {
        Self {
            evals_total: AtomicU64::new(0),
            eval_frames_total: AtomicU64::new(0),
            wake_frames_total: AtomicU64::new(0),
            eval_total_cpu_us: AtomicU64::new(0),
            adapt_pos: AtomicU32::new(0),
            adapt_fp: AtomicU32::new(0),
            adapt_max_neg_margin_bits: AtomicU32::new(NO_MARGIN_BITS),
        }
    }

    pub fn snapshot(&self) -> WakeTelemetrySnapshot {
        let evals_total = self.evals_total.load(Ordering::Acquire);
        let eval_frames_total = self.eval_frames_total.load(Ordering::Acquire);
        let wake_frames_total = self.wake_frames_total.load(Ordering::Acquire);
        let eval_total_cpu_us = self.eval_total_cpu_us.load(Ordering::Acquire);
        let eval_duty_pct = if wake_frames_total == 0 {
            0.0
        } else {
            ((eval_frames_total as f64 / wake_frames_total as f64) * 100.0) as f32
        };
        let eval_total_cpu_pct = if wake_frames_total == 0 {
            0.0
        } else {
            let wake_audio_s = wake_frames_total as f64 * (audio::FRAME_MS as f64 / 1000.0);
            let cpu_s = eval_total_cpu_us as f64 / 1_000_000.0;
            ((cpu_s / wake_audio_s) * 100.0) as f32
        };
        let margin = f32::from_bits(self.adapt_max_neg_margin_bits.load(Ordering::Acquire));
        WakeTelemetrySnapshot {
            evals_total,
            eval_frames_total,
            wake_frames_total,
            eval_total_cpu_us,
            eval_duty_pct,
            eval_total_cpu_pct,
            adapt_pos: self.adapt_pos.load(Ordering::Acquire),
            adapt_fp: self.adapt_fp.load(Ordering::Acquire),
            adapt_max_neg_margin: margin.is_finite().then_some(margin),
        }
    }

    pub fn reset(&self) {
        self.evals_total.store(0, Ordering::Release);
        self.eval_frames_total.store(0, Ordering::Release);
        self.wake_frames_total.store(0, Ordering::Release);
        self.eval_total_cpu_us.store(0, Ordering::Release);
        self.adapt_pos.store(0, Ordering::Release);
        self.adapt_fp.store(0, Ordering::Release);
        self.adapt_max_neg_margin_bits
            .store(NO_MARGIN_BITS, Ordering::Release);
    }

    pub(crate) fn record_wake_frame(&self, neural_eval_active: bool) {
        self.wake_frames_total.fetch_add(1, Ordering::Relaxed);
        if neural_eval_active {
            self.eval_frames_total.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn add_evals(&self, delta: u64) {
        if delta > 0 {
            self.evals_total.fetch_add(delta, Ordering::Relaxed);
        }
    }

    pub(crate) fn add_eval_cpu_s(&self, delta_s: f64) {
        if delta_s.is_finite() && delta_s > 0.0 {
            let delta_us = (delta_s * 1_000_000.0).round() as u64;
            if delta_us > 0 {
                self.eval_total_cpu_us
                    .fetch_add(delta_us, Ordering::Relaxed);
            }
        }
    }

    pub(crate) fn sync_adaptation(&self, stats: wakeword::WakeAdaptationStats) {
        self.adapt_pos.store(stats.adapt_pos, Ordering::Release);
        self.adapt_fp.store(stats.adapt_fp, Ordering::Release);
        let bits = stats
            .adapt_max_neg_margin
            .filter(|v| v.is_finite())
            .map_or(NO_MARGIN_BITS, f32::to_bits);
        self.adapt_max_neg_margin_bits
            .store(bits, Ordering::Release);
    }
}

pub(crate) static GLOBAL_WAKE_TELEMETRY: WakeTelemetry = WakeTelemetry::new();

/// Returns the process-wide lock-free wake telemetry accumulator updated by `spawn_manager*`.
pub fn global_wake_telemetry() -> &'static WakeTelemetry {
    &GLOBAL_WAKE_TELEMETRY
}

/// Returns a point-in-time zero-PII wake telemetry snapshot for `core.rs` / `quackctl health`.
pub fn wake_telemetry_snapshot() -> WakeTelemetrySnapshot {
    GLOBAL_WAKE_TELEMETRY.snapshot()
}

/// Resets the process-wide wake telemetry accumulator (intended for tests and session restarts).
pub fn reset_global_wake_telemetry() {
    GLOBAL_WAKE_TELEMETRY.reset();
}

pub(crate) struct UtterancePeakRms {
    ring: [f32; UTTERANCE_RMS_WINDOW_FRAMES],
    next: usize,
    len: usize,
}

impl UtterancePeakRms {
    pub(crate) fn new() -> Self {
        Self {
            ring: [f32::NEG_INFINITY; UTTERANCE_RMS_WINDOW_FRAMES],
            next: 0,
            len: 0,
        }
    }

    pub(crate) fn push(&mut self, rms_dbfs: f32) {
        self.ring[self.next] = if rms_dbfs.is_finite() {
            rms_dbfs
        } else {
            f32::NEG_INFINITY
        };
        self.next = (self.next + 1) % UTTERANCE_RMS_WINDOW_FRAMES;
        self.len = (self.len + 1).min(UTTERANCE_RMS_WINDOW_FRAMES);
    }

    pub(crate) fn peak_dbfs(&self) -> f32 {
        self.ring[..self.len]
            .iter()
            .copied()
            .fold(f32::NEG_INFINITY, f32::max)
    }

    pub(crate) fn clear(&mut self) {
        self.ring.fill(f32::NEG_INFINITY);
        self.next = 0;
        self.len = 0;
    }
}
