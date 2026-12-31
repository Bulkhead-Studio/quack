// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! WebRTC audio processing on capture (features `webrtc` / `webrtc-system`):
//!
//! - [`Agc`]: adaptive digital gain (AGC2) on 10 ms mono f32 frames.
//! - [`Aec3`] + [`AecRefBus`]: playback-gated 16 kHz WebRTC AEC3-only.
//!   The playback thread taps the post-mix output (decimated 48→16 kHz) together with
//!   `Playback::delay_frames()` only while playback is active or within the 450 ms room
//!   reverb tail ([`AEC_REVERB_TAIL_MS`]). When silent past the reverb tail, neither the
//!   decimator nor AEC3 runs (0% CPU), while the `Processor` instance stays allocated so
//!   its learned echo path stays warm without cold resets.

use crate::CAPTURE_RATE;
use crate::resample::{Quality, StreamResampler};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};

/// Reverb tail duration (ms) during which AEC3 stays active after playback falls silent.
pub const AEC_REVERB_TAIL_MS: u32 = 450;
/// 10 ms frame length at 16 kHz (WebRTC APM frame size).
pub const AEC_FRAME_SAMPLES: usize = (CAPTURE_RATE / 100) as usize;
/// Number of 10 ms frames covering [`AEC_REVERB_TAIL_MS`].
const TAIL_FRAMES_10MS: u32 = AEC_REVERB_TAIL_MS / 10;
/// Maximum queued 16 kHz reference samples (40 ms = two 20 ms periods).
/// Kept strictly below ALSA's 80 ms playback buffer so thread scheduling jitter can never
/// push the reference stream behind the acoustic echo (non-causal negative delay).
const MAX_REF_SAMPLES: usize = AEC_FRAME_SAMPLES * 4;

/// Feature-independent snapshot of WebRTC AEC3 internal metrics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct AecStats {
    pub echo_return_loss_db: Option<f64>,
    pub echo_return_loss_enhancement_db: Option<f64>,
    pub residual_echo_likelihood: Option<f64>,
    pub residual_echo_likelihood_recent_max: Option<f64>,
    pub delay_ms: Option<u32>,
}

/// Lightweight 48→16 kHz (3:1) anti-aliased FIR decimator with general-rate fallback.
///
/// Only runs when [`AecRefBus`] is active (0% CPU during silence).
pub struct Decimator48To16 {
    kind: DecimatorKind,
}

enum DecimatorKind {
    /// Exact 3:1 linear-phase 63-tap Kaiser FIR (`fc = 7.7 kHz @ 48 kHz`, `β = 6.5`, unity DC gain):
    /// `<0.02 dB` ripple through 6 kHz, `-1.22 dB @ 7 kHz`, `-69.6 dB @ 10 kHz`, `-88 dB @ 18.5 kHz`.
    Fir3x {
        ring: [f32; FIR3_TAPS_LEN],
        pos: usize,
        phase: usize,
    },
    /// Same rate (16 kHz): direct passthrough.
    Passthrough,
    /// Arbitrary output rate (e.g. simulator cpal at 44.1 kHz).
    Resampler(StreamResampler),
}

pub(crate) const FIR3_TAPS_LEN: usize = 63;

// Kaiser-windowed (beta = 6.5) 63-tap symmetric linear-phase 3:1 low-pass filter
// (fc = 7.7 kHz @ 48 kHz, exact unity DC sum = 1.0000000).
// Replaces the legacy 15-tap FIR (-0.62 dB DC, -7.13 dB @ 6 kHz, -12.99 dB @ 7.5 kHz,
// -18.4 dB aliasing @ 8.5 kHz) with flat speech-consonant passband and >69 dB stopband.
pub(crate) const FIR3_TAPS: [f32; FIR3_TAPS_LEN] = [
    -0.00001636, -0.00016524, -0.00023810, 0.00002308, 0.00055336, 0.00077235, 0.00007739,
    -0.00125956, -0.00186652, -0.00046514, 0.00234799, 0.00382338, 0.00143815, -0.00382461,
    -0.00702245, -0.00345468, 0.00561712, 0.01197744, 0.00723538, -0.00757151, -0.01955745,
    -0.01409121, 0.00946924, 0.03180075, 0.02720013, -0.01106364, -0.05575529, -0.05883755,
    0.01212765, 0.14189047, 0.26839960, 0.32087165, 0.26839960, 0.14189047, 0.01212765,
    -0.05883755, -0.05575529, -0.01106364, 0.02720013, 0.03180075, 0.00946924, -0.01409121,
    -0.01955745, -0.00757151, 0.00723538, 0.01197744, 0.00561712, -0.00345468, -0.00702245,
    -0.00382461, 0.00143815, 0.00382338, 0.00234799, -0.00046514, -0.00186652, -0.00125956,
    0.00007739, 0.00077235, 0.00055336, 0.00002308, -0.00023810, -0.00016524, -0.00001636,
];

impl Decimator48To16 {
    pub fn new(from_rate: u32) -> Self {
        let kind = if from_rate == CAPTURE_RATE * 3 {
            DecimatorKind::Fir3x {
                ring: [0.0; FIR3_TAPS_LEN],
                pos: 0,
                phase: 0,
            }
        } else if from_rate == CAPTURE_RATE {
            DecimatorKind::Passthrough
        } else {
            DecimatorKind::Resampler(StreamResampler::new(from_rate, CAPTURE_RATE, Quality::Sinc))
        };
        Self { kind }
    }

    /// Decimates channel 0 of interleaved `i16` frames into normalized `[-1.0, 1.0]`
    /// 16 kHz mono `f32` samples appended to `out`.
    pub fn push_interleaved(&mut self, interleaved: &[i16], channels: usize, out: &mut Vec<f32>) {
        self.push_interleaved_channel(interleaved, channels, 0, out);
    }

    /// Decimates `channel_idx` of interleaved `i16` frames into normalized `[-1.0, 1.0]`
    /// 16 kHz mono `f32` samples appended to `out`.
    pub fn push_interleaved_channel(
        &mut self,
        interleaved: &[i16],
        channels: usize,
        channel_idx: usize,
        out: &mut Vec<f32>,
    ) {
        let ch = channels.max(1);
        let idx = channel_idx.min(ch - 1);
        match &mut self.kind {
            DecimatorKind::Fir3x { ring, pos, phase } => {
                for frame in interleaved.chunks_exact(ch) {
                    ring[*pos] = frame[idx] as f32 / 32768.0;
                    *pos = (*pos + 1) % FIR3_TAPS_LEN;
                    *phase += 1;
                    if *phase == 3 {
                        *phase = 0;
                        let mut acc = 0.0f32;
                        for (k, &w) in FIR3_TAPS.iter().enumerate() {
                            acc += ring[(*pos + k) % FIR3_TAPS_LEN] * w;
                        }
                        out.push(acc);
                    }
                }
            }
            DecimatorKind::Passthrough => {
                out.extend(
                    interleaved
                        .chunks_exact(ch)
                        .map(|frame| frame[idx] as f32 / 32768.0),
                );
            }
            DecimatorKind::Resampler(rs) => {
                let mono: Vec<f32> = interleaved
                    .chunks_exact(ch)
                    .map(|frame| frame[idx] as f32 / 32768.0)
                    .collect();
                rs.push(&mono);
                let avail = rs.available();
                if avail > 0 {
                    let start = out.len();
                    out.resize(start + avail, 0.0);
                    rs.pop(&mut out[start..]);
                }
            }
        }
    }

    /// Decimates `channel_idx` of interleaved `i16` frames directly into 16 kHz `i16` samples
    /// appended to `out` (zero intermediate `Vec<f32>` on the 48->16 kHz FIR path).
    pub fn push_interleaved_channel_i16(
        &mut self,
        interleaved: &[i16],
        channels: usize,
        channel_idx: usize,
        out: &mut Vec<i16>,
    ) {
        let ch = channels.max(1);
        let idx = channel_idx.min(ch - 1);
        match &mut self.kind {
            DecimatorKind::Fir3x { ring, pos, phase } => {
                out.reserve(interleaved.len() / (ch * 3) + 1);
                for frame in interleaved.chunks_exact(ch) {
                    ring[*pos] = frame[idx] as f32 / 32768.0;
                    *pos = (*pos + 1) % FIR3_TAPS_LEN;
                    *phase += 1;
                    if *phase == 3 {
                        *phase = 0;
                        let mut acc = 0.0f32;
                        for (k, &w) in FIR3_TAPS.iter().enumerate() {
                            acc += ring[(*pos + k) % FIR3_TAPS_LEN] * w;
                        }
                        out.push((acc * 32768.0).round().clamp(-32768.0, 32767.0) as i16);
                    }
                }
            }
            DecimatorKind::Passthrough => {
                out.extend(interleaved.chunks_exact(ch).map(|frame| frame[idx]));
            }
            DecimatorKind::Resampler(_) => {
                let mut tmp = Vec::new();
                self.push_interleaved_channel(interleaved, channels, channel_idx, &mut tmp);
                out.extend(
                    tmp.iter()
                        .map(|&s| (s * 32768.0).round().clamp(-32768.0, 32767.0) as i16),
                );
            }
        }
    }
}

/// Shared lock-light far-end reference bus between `audio-play` and `audio-capture`.
pub struct AecRefBus {
    output_rate: u32,
    /// Remaining 10 ms frames of playback + 450 ms reverb tail; 0 = gate closed (0% CPU).
    tail_remaining_10ms: AtomicU32,
    /// Latest measured playback delay in milliseconds (from `Playback::delay_frames()`).
    delay_ms: AtomicI32,
    queue: Mutex<VecDeque<f32>>,
}

impl AecRefBus {
    pub fn new(output_rate: u32) -> Self {
        Self {
            output_rate: output_rate.max(1),
            tail_remaining_10ms: AtomicU32::new(0),
            delay_ms: AtomicI32::new(0),
            queue: Mutex::new(VecDeque::with_capacity(MAX_REF_SAMPLES)),
        }
    }

    /// Fast atomic check: true during playback or within the 450 ms reverb tail.
    pub fn is_active(&self) -> bool {
        self.tail_remaining_10ms.load(Ordering::Acquire) > 0
    }

    /// Remaining reverb tail in 10 ms frames (0 when idle).
    pub fn tail_frames_remaining(&self) -> u32 {
        self.tail_remaining_10ms.load(Ordering::Relaxed)
    }

    /// Latest playback delay estimate in milliseconds.
    pub fn delay_ms(&self) -> u16 {
        self.delay_ms.load(Ordering::Relaxed).clamp(0, 500) as u16
    }

    /// Taps one rendered playback period on the playback thread.
    ///
    /// When `active` is false and the 450 ms reverb tail has already expired, returns
    /// immediately without decimating or locking (0% CPU when silent).
    pub fn push_playback(
        &self,
        interleaved: &[i16],
        channels: usize,
        active: bool,
        delay_frames: Option<i64>,
        decimator: &mut Decimator48To16,
    ) {
        let was_idle = self.tail_remaining_10ms.load(Ordering::Acquire) == 0;
        if !active && was_idle {
            return;
        }

        if let Some(frames) = delay_frames {
            let ms = ((frames.max(0) as u64 * 1000) / self.output_rate as u64).min(500) as i32;
            self.delay_ms.store(ms, Ordering::Relaxed);
        }

        let mut decimated = Vec::with_capacity(interleaved.len() / channels.max(1) / 3 + 4);
        decimator.push_interleaved(interleaved, channels, &mut decimated);

        let frames_10ms = (decimated.len() / AEC_FRAME_SAMPLES).max(1) as u32;
        if !decimated.is_empty() {
            let mut q = crate::lock(&self.queue);
            if active && was_idle {
                // Flush any stale unread tail from a previous burst before starting fresh.
                q.clear();
            }
            q.extend(decimated);
            if q.len() > MAX_REF_SAMPLES {
                let excess = q.len() - MAX_REF_SAMPLES;
                q.drain(..excess);
            }
        }

        if active {
            // Open the capture gate only after fresh reference samples are queued so capture
            // never opens on an empty queue and injects false zeros at speech onset.
            self.tail_remaining_10ms
                .store(TAIL_FRAMES_10MS, Ordering::Release);
        } else {
            // Count down the 450 ms reverb tail; once 0, close the gate and clear any residual
            // tail samples so repeated short bursts never accumulate queue lag.
            let mut closed = false;
            let mut cur = self.tail_remaining_10ms.load(Ordering::Acquire);
            while cur > 0 {
                let next = cur.saturating_sub(frames_10ms);
                match self.tail_remaining_10ms.compare_exchange_weak(
                    cur,
                    next,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        closed = next == 0;
                        break;
                    }
                    Err(actual) => cur = actual,
                }
            }
            if closed {
                crate::lock(&self.queue).clear();
            }
        }
    }

    /// Pops one 10 ms (160-sample) far-end frame (zero-filled on drain) and returns delay (ms).
    // WHY: consumed by Aec3 only when `webrtc` or `webrtc-system` feature is enabled.
    #[allow(dead_code)]
    pub fn pop_render_frame(&self, dst: &mut [f32; AEC_FRAME_SAMPLES]) -> u16 {
        let mut q = crate::lock(&self.queue);
        let extra_samples = q.len().saturating_sub(AEC_FRAME_SAMPLES * 2);
        let extra_ms = ((extra_samples * 1000) / CAPTURE_RATE as usize) as u16;
        if q.len() >= AEC_FRAME_SAMPLES {
            for d in dst.iter_mut() {
                *d = q.pop_front().unwrap_or(0.0);
            }
        } else {
            let n = q.len();
            for d in dst[..n].iter_mut() {
                *d = q.pop_front().unwrap_or(0.0);
            }
            dst[n..].fill(0.0);
        }
        self.delay_ms().saturating_sub(extra_ms)
    }
}

#[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
mod imp {
    use super::{AEC_FRAME_SAMPLES, AecRefBus, AecStats, CAPTURE_RATE, TAIL_FRAMES_10MS};
    use crate::aec_shadow::AecDoubleTalkShadow;
    use crate::stats::AecShadowStats;
    use crate::{Error, MicArrayHealth, OverPlayback};
    use webrtc_audio_processing::Processor;
    use webrtc_audio_processing::config::{
        AdaptiveDigital, Config, EchoCanceller, GainController, GainController2,
        NoiseSuppression, NoiseSuppressionLevel,
    };

    pub struct Agc {
        p: Processor,
        frame: Vec<f32>,
    }

    impl Agc {
        /// Calibrated for fixed high-gain hardware DMICs (e.g. ThinkSmart View ALSA UCM
        /// `+31 dB` digital capture gain):
        /// - `initial_gain_db = 2.0` + `headroom_db = 6.0` prevents close/desk speech
        ///   (`-12..-6 dBFS`) from slamming into the limiter or clipping consonants.
        /// - `max_gain_db = 14.0` + `max_gain_change_db_per_second = 9.0` lifts quiet/far-field
        ///   speech (`-32..-24 dBFS`) cleanly within a single short command without pumping
        ///   `-40 dBFS` room hiss into speech-VAD range.
        /// - `max_output_noise_level_dbfs = -38.0` guarantees stationary `-40 dBFS` room noise
        ///   stays well below `-33 dBFS` (`<= -38 dBFS` steady state) with zero false VAD triggers.
        /// - Keeps WebRTC `noise_suppression = None`: empirical A/B testing showed
        ///   `NoiseSuppressionLevel::Low` (which force-enables WebRTC HPF) attenuates speech
        ///   (`-0.77 dB`), drops `layer_a2_double_talk` correlation (`0.716 -> 0.626 < 0.65`), and
        ///   degrades `hey_quack.tflite` recall (`97.7% -> 94.3%`).
        pub fn new(rate: u32) -> Result<Self, Error> {
            Self::new_with_noise_suppression(rate, false)
        }

        pub(super) fn new_with_noise_suppression(rate: u32, low_ns: bool) -> Result<Self, Error> {
            let p = Processor::new(rate).map_err(|e| Error::Device(format!("webrtc: {e}")))?;
            p.set_config(Config {
                noise_suppression: low_ns.then_some(NoiseSuppression {
                    level: NoiseSuppressionLevel::Low,
                    analyze_linear_aec_output: false,
                }),
                gain_controller: Some(GainController::GainController2(GainController2 {
                    adaptive_digital: Some(AdaptiveDigital {
                        // Lower max_gain_db (14 -> 10 dB) caps quiet-room post-AGC2 noise floor
                        // lift (~-46 vs ~-42 dBFS) while preserving >= +4 dB quiet / >= +2 dB
                        // noisy far-field speech lift (with CDR off eliminating pre-AGC2 speech drop).
                        headroom_db: 6.0,
                        max_gain_db: 10.0,
                        initial_gain_db: 2.0,
                        max_gain_change_db_per_second: 9.0,
                        max_output_noise_level_dbfs: -38.0,
                    }),
                    ..Default::default()
                })),
                ..Default::default()
            });
            let n = p.num_samples_per_frame();
            Ok(Self {
                p,
                frame: vec![0.0; n],
            })
        }

        /// Processes a capture frame in place (its length must be a multiple of 10 ms).
        pub fn process(&mut self, samples: &mut [i16]) -> Result<(), Error> {
            let n = self.frame.len();
            for chunk in samples.chunks_exact_mut(n) {
                for (f, &s) in self.frame.iter_mut().zip(chunk.iter()) {
                    *f = s as f32 / 32768.0;
                }
                self.p
                    .process_capture_frame([self.frame.as_mut_slice()])
                    .map_err(|e| Error::Device(format!("webrtc capture: {e}")))?;
                for (s, &f) in chunk.iter_mut().zip(self.frame.iter()) {
                    *s = (f * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
                }
            }
            Ok(())
        }
    }

    /// Maximum duration (10 ms frames = 300 ms) of an isolated cold click/tick burst that resets
    /// a cold AEC3 filter once silent.
    const COLD_CHIME_MAX_BURST_FRAMES_10MS: u32 = 30;
    /// Cumulative active broadband (non-tonal) playback frames (10 ms each = 1.35 s broadband,
    /// ~1.9–2.1 s real speech) required before AEC3 is considered permanently converged and
    /// cold-leak correlation suppression is disabled (covering Turn-1 initial-phase echo leaks).
    const COLD_CONVERGENCE_TOTAL_FRAMES_10MS: u32 = 135;
    /// Silent far-end frames (10 ms each) after an unconverged cold chime burst before resetting
    /// AEC3 back to its clean initial state (250 ms).
    const COLD_BURST_SILENCE_RESET_FRAMES_10MS: u32 = 25;
    /// Normalized far-end RMS threshold (~ -46 dBFS) marking an active playback frame.
    const FAR_ACTIVE_RMS_THRESH: f32 = 0.005;
    /// Normalized autocorrelation threshold (lags 8..=64, 250 Hz..2 kHz) identifying a strongly
    /// periodic/tonal frame (system chimes like 721 ms `wake.wav` score ~0.85–0.90 on ~100% of
    /// frames, whereas real English/Hebrew/Russian speech scores <=0.64 on <=38% of frames).
    const TONAL_AUTOCORR_THRESH: f32 = 0.72;
    /// Far-end history window (200 ms at 16 kHz) kept ONLY while AEC3 is still cold-converging so
    /// we can catch WebRTC AEC3's initial-phase `DominantNearendDetection` false-triggers that
    /// dump un-cancelled raw echo on Turn 1 without harming converged AEC3 or double-talk barge-in.
    const COLD_FAR_HIST_SAMPLES: usize = (CAPTURE_RATE as usize * 200) / 1000;
    /// Minimum post-AEC3 20 ms RMS (~ -36.5 dBFS) before checking cold echo-leak correlation.
    const COLD_LEAK_RMS_THRESH: f32 = 0.015;
    /// Peak delay-aligned normalized cross-correlation above which a loud cold post-AEC3 frame is
    /// dominated by un-cancelled direct speaker echo (pure echo scores 0.68..0.96 vs 0.12..0.55
    /// for active double-talk human barge-in speech).
    const COLD_LEAK_CORR_THRESH: f32 = 0.64;
    /// Stricter cross-correlation + ERL-consistency guard kept active after AEC3 convergence so
    /// sudden +20 dB ducked-music-to-TTS jumps into nonlinear micro-speaker saturation cannot dump
    /// raw echo (`far >= -28 dBFS`, `y <= 0.85 * far`, `corr = 0.79..0.92`) into local barge-in
    /// VAD, while leaving uncorrelated human double-talk and speech over ducked music untouched.
    const WARM_LEAK_CORR_THRESH: f32 = 0.78;
    /// Minimum far-end 20 ms RMS (~ -28 dBFS) for warm-phase echo-leak suppression (ducked music
    /// at -30 dBFS cannot produce a -20 dBFS echo leak).
    const WARM_LEAK_FAR_RMS_THRESH: f32 = 0.04;
    /// Attenuation factor (-26 dB) applied to frames flagged as un-cancelled echo leaks.
    const COLD_LEAK_ATTENUATION: f32 = 0.05;

    fn is_periodic_tonal_frame(frame: &[f32; AEC_FRAME_SAMPLES], energy: f32) -> bool {
        if energy <= 1e-9 {
            return false;
        }
        let inv_e = 1.0 / energy;
        for lag in 8..=64 {
            let mut dot = 0.0f32;
            let n = AEC_FRAME_SAMPLES - lag;
            for i in 0..n {
                dot += frame[i] * frame[i + lag];
            }
            if (dot * inv_e).abs() > TONAL_AUTOCORR_THRESH {
                return true;
            }
        }
        false
    }

    /// Playback-gated 16 kHz WebRTC AEC3-only processor (no NS, no AGC).
    ///
    /// Stays allocated across silent intervals once converged so its adaptive echo path remains
    /// warm without cold resets, while consuming 0% CPU when `bus.is_active()` is false.
    pub struct Aec3 {
        rate: u32,
        p: Processor,
        ref_frame: [f32; AEC_FRAME_SAMPLES],
        cap_frame: [f32; AEC_FRAME_SAMPLES],
        last_delay_ms: Option<u16>,
        converged: bool,
        total_broadband_frames: u32,
        burst_active_frames: u32,
        burst_tonal_frames: u32,
        silent_after_burst_frames: u32,
        direct_tail_remaining_10ms: u32,
        cold_far_hist: Vec<f32>,
        cold_cap_prev: [f32; AEC_FRAME_SAMPLES],
        cold_leak_hold_10ms: u8,
        has_active_render: bool,
        shadow: AecDoubleTalkShadow,
    }

    impl Aec3 {
        /// Returns `true` when compiled with WebRTC AEC3 (`webrtc` or `webrtc-system` feature).
        pub const fn is_available() -> bool {
            true
        }

        fn aec_config(stream_delay_ms: Option<u16>) -> Config {
            Config {
                echo_canceller: Some(EchoCanceller::Full { stream_delay_ms }),
                ..Default::default()
            }
        }

        fn build_processor(rate: u32) -> Result<Processor, Error> {
            let p = Processor::new(rate).map_err(|e| Error::Device(format!("webrtc aec3: {e}")))?;
            if p.num_samples_per_frame() != AEC_FRAME_SAMPLES {
                return Err(Error::Unsupported(format!(
                    "webrtc aec3 expects 16 kHz (160 samples/10 ms), got {}",
                    p.num_samples_per_frame()
                )));
            }
            p.set_config(Self::aec_config(None));
            Ok(p)
        }

        pub fn new(rate: u32) -> Result<Self, Error> {
            let p = Self::build_processor(rate)?;
            Ok(Self {
                rate,
                p,
                ref_frame: [0.0; AEC_FRAME_SAMPLES],
                cap_frame: [0.0; AEC_FRAME_SAMPLES],
                last_delay_ms: None,
                converged: false,
                total_broadband_frames: 0,
                burst_active_frames: 0,
                burst_tonal_frames: 0,
                silent_after_burst_frames: 0,
                direct_tail_remaining_10ms: 0,
                cold_far_hist: vec![0.0; COLD_FAR_HIST_SAMPLES],
                cold_cap_prev: [0.0; AEC_FRAME_SAMPLES],
                cold_leak_hold_10ms: 0,
                has_active_render: false,
                shadow: AecDoubleTalkShadow::new(),
            })
        }

        fn reset_cold(&mut self) -> Result<(), Error> {
            self.p = Self::build_processor(self.rate)?;
            self.last_delay_ms = None;
            self.burst_active_frames = 0;
            self.burst_tonal_frames = 0;
            self.silent_after_burst_frames = 0;
            // Direct capture still has a physical room tail after the filter is rebuilt.
            self.cold_far_hist.fill(0.0);
            self.cold_cap_prev.fill(0.0);
            self.cold_leak_hold_10ms = 0;
            self.has_active_render = false;
            self.shadow.reset();
            Ok(())
        }

        fn mark_converged(&mut self) {
            self.converged = true;
            // Keep the 12.8 KB far-end history ring active at `WARM_LEAK_CORR_THRESH` to catch
            // sudden post-ducking (+20 dB) nonlinear speaker echo bursts without touching double-talk.
            self.cold_leak_hold_10ms = 0;
        }

        fn push_cold_far_hist(&mut self) {
            let keep = COLD_FAR_HIST_SAMPLES - AEC_FRAME_SAMPLES;
            self.cold_far_hist.copy_within(AEC_FRAME_SAMPLES.., 0);
            self.cold_far_hist[keep..].copy_from_slice(&self.ref_frame);
        }

        /// Suppresses un-cancelled speaker echo leaks when WebRTC AEC3's `DominantNearendDetection`
        /// false-triggers during cold initial phase (`COLD_LEAK_CORR_THRESH = 0.64`) or after a
        /// sudden +20 dB post-ducking TTS onset (`WARM_LEAK_CORR_THRESH = 0.72`).
        fn suppress_cold_unconverged_echo_leak(&mut self) -> bool {
            let corr_thresh = if self.converged {
                WARM_LEAK_CORR_THRESH
            } else {
                COLD_LEAK_CORR_THRESH
            };
            let raw_post = self.cap_frame;
            let mut cap_win = [0.0f32; AEC_FRAME_SAMPLES * 2];
            cap_win[..AEC_FRAME_SAMPLES].copy_from_slice(&self.cold_cap_prev);
            cap_win[AEC_FRAME_SAMPLES..].copy_from_slice(&raw_post);
            self.cold_cap_prev = raw_post;

            let y_sq: f32 = cap_win.iter().map(|&s| s * s).sum();
            let y_rms = (y_sq / cap_win.len() as f32).sqrt();
            if y_rms >= COLD_LEAK_RMS_THRESH {
                let win = cap_win.len();
                let max_lag = self.cold_far_hist.len().saturating_sub(win);
                let (lo, hi, step) = if let Some(d_ms) = self.last_delay_ms {
                    let center = (d_ms as usize) * 16;
                    let radius = 24 * 16; // +/- 24 ms around known room/ALSA delay
                    (
                        center.saturating_sub(radius).min(max_lag),
                        (center + radius).min(max_lag),
                        2usize,
                    )
                } else {
                    (0usize, max_lag, 4usize)
                };
                // Subsample dot product by 2 (160 taps per lag) for ~0.02 ms overhead.
                // Check amplitude/ERL qualification per lag rather than only at argmax correlation,
                // so a quiet tonal far-end alias cannot mask a real converged-loudspeaker echo lag.
                let y_sub_sq: f32 = cap_win.iter().step_by(2).map(|&s| s * s).sum();
                let mut matched_echo = false;
                if y_sub_sq > 1e-8 {
                    let y_norm = y_sub_sq.sqrt();
                    let end = self.cold_far_hist.len();
                    let mut lag = lo;
                    while lag <= hi {
                        let start = end - win - lag;
                        let x = &self.cold_far_hist[start..start + win];
                        let mut x_sq = 0.0f32;
                        let mut dot = 0.0f32;
                        let mut k = 0usize;
                        while k < win {
                            let xv = x[k];
                            let yv = cap_win[k];
                            x_sq += xv * xv;
                            dot += xv * yv;
                            k += 2;
                        }
                        if x_sq > 1e-6 {
                            let c = (dot / (x_sq.sqrt() * y_norm)).abs();
                            let x_rms = (x_sq / (win / 2) as f32).sqrt();
                            let erl_ok = !self.converged
                                || (x_rms >= WARM_LEAK_FAR_RMS_THRESH && y_rms <= x_rms * 0.85);
                            if c >= corr_thresh && erl_ok {
                                matched_echo = true;
                                break;
                            }
                        }
                        lag += step;
                    }
                }
                if matched_echo {
                    self.cold_leak_hold_10ms = 2;
                }
            }
            if self.cold_leak_hold_10ms > 0 {
                self.cold_leak_hold_10ms -= 1;
                for s in &mut self.cap_frame {
                    *s *= COLD_LEAK_ATTENUATION;
                }
                return true;
            }
            false
        }

        fn finish_cold_burst_on_silence(&mut self) -> Result<(), Error> {
            self.shadow.on_playback_idle();
            if self.converged || self.burst_active_frames == 0 {
                return Ok(());
            }
            let mostly_tonal = self.burst_tonal_frames.saturating_mul(10)
                >= self.burst_active_frames.saturating_mul(6);
            if self.total_broadband_frames == 0
                && (self.burst_active_frames <= COLD_CHIME_MAX_BURST_FRAMES_10MS || mostly_tonal)
            {
                // Periodic chimes (e.g. 721 ms `wake.wav`, `bell.wav`, `cues::wake`) alias a cold
                // AEC3 delay estimator onto a bogus lag; reset back to clean initial state so
                // Turn 1 speech converges immediately with zero un-cancelled echo burst.
                self.reset_cold()?;
            } else {
                let broadband = self
                    .burst_active_frames
                    .saturating_sub(self.burst_tonal_frames);
                self.total_broadband_frames =
                    self.total_broadband_frames.saturating_add(broadband);
                self.burst_active_frames = 0;
                self.burst_tonal_frames = 0;
                self.silent_after_burst_frames = 0;
                if self.total_broadband_frames >= COLD_CONVERGENCE_TOTAL_FRAMES_10MS {
                    self.mark_converged();
                }
            }
            Ok(())
        }

        fn track_cold_burst_frame(&mut self) -> Result<(), Error> {
            if self.converged {
                return Ok(());
            }
            let sum_sq: f32 = self.ref_frame.iter().map(|&x| x * x).sum();
            let far_rms = (sum_sq / AEC_FRAME_SAMPLES as f32).sqrt();
            if far_rms >= FAR_ACTIVE_RMS_THRESH {
                self.burst_active_frames = self.burst_active_frames.saturating_add(1);
                if is_periodic_tonal_frame(&self.ref_frame, sum_sq) {
                    self.burst_tonal_frames = self.burst_tonal_frames.saturating_add(1);
                }
                self.silent_after_burst_frames = 0;
                let burst_broadband = self
                    .burst_active_frames
                    .saturating_sub(self.burst_tonal_frames);
                if self.total_broadband_frames.saturating_add(burst_broadband)
                    >= COLD_CONVERGENCE_TOTAL_FRAMES_10MS
                {
                    self.mark_converged();
                }
            } else if self.burst_active_frames > 0 {
                self.silent_after_burst_frames = self.silent_after_burst_frames.saturating_add(1);
                if self.silent_after_burst_frames >= COLD_BURST_SILENCE_RESET_FRAMES_10MS {
                    self.finish_cold_burst_on_silence()?;
                }
            }
            Ok(())
        }

        fn maybe_update_stream_delay(&mut self, stream_delay_ms: Option<u16>) {
            let needs_update = match (self.last_delay_ms, stream_delay_ms) {
                (None, None) => false,
                (Some(prev), Some(next)) => prev.abs_diff(next) >= 5,
                _ => true,
            };
            if needs_update {
                self.p.set_config(Self::aec_config(stream_delay_ms));
                self.last_delay_ms = stream_delay_ms;
            }
        }

        /// On a dead-cold filter before any active playback has started, suppress sub-threshold
        /// leading breath/noise (`< -46 dBFS`) on the render reference so WebRTC AEC3 does not
        /// start its initial-phase countdown hundreds of milliseconds before real speech begins.
        fn gate_cold_leading_render_noise(&mut self) {
            if self.converged || self.burst_active_frames > 0 || self.total_broadband_frames > 0 {
                return;
            }
            let sum_sq: f32 = self.ref_frame.iter().map(|&x| x * x).sum();
            let far_rms = (sum_sq / AEC_FRAME_SAMPLES as f32).sqrt();
            if far_rms < FAR_ACTIVE_RMS_THRESH {
                self.ref_frame.fill(0.0);
            }
        }

        /// Runs one 10 ms AEC3 step given a pre-popped far-end reference frame and delay hint.
        fn process_10ms_ref(
            &mut self,
            ref_frame: &[f32; AEC_FRAME_SAMPLES],
            cap_chunk: &mut [i16],
            stream_delay_ms: Option<u16>,
        ) -> Result<(), Error> {
            self.ref_frame = *ref_frame;
            self.maybe_update_stream_delay(stream_delay_ms);
            self.gate_cold_leading_render_noise();
            self.push_cold_far_hist();
            self.p
                .analyze_render_frame([self.ref_frame.as_slice()])
                .map_err(|e| Error::Device(format!("webrtc aec3 render: {e}")))?;
            if self.ref_frame.iter().any(|&s| s != 0.0) {
                self.has_active_render = true;
            }
            for (f, &s) in self.cap_frame.iter_mut().zip(cap_chunk.iter()) {
                *f = s as f32 / 32768.0;
            }
            let raw_cap = self.cap_frame;
            self.p
                .process_capture_frame([self.cap_frame.as_mut_slice()])
                .map_err(|e| Error::Device(format!("webrtc aec3 capture: {e}")))?;
            let leak_suppressed = self.suppress_cold_unconverged_echo_leak();
            self.shadow.process_10ms(&self.ref_frame, &raw_cap, &mut self.cap_frame, stream_delay_ms, leak_suppressed);
            for (s, &f) in cap_chunk.iter_mut().zip(self.cap_frame.iter()) {
                *s = (f * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
            }
            self.track_cold_burst_frame()?;
            Ok(())
        }

        /// Runs AEC3 in place if and only if playback (or its 450 ms reverb tail) is active.
        /// Returns `Ok(true)` when AEC3 processed the frame, `Ok(false)` when bypassed at 0% CPU.
        pub fn process_if_active(
            &mut self,
            samples: &mut [i16],
            bus: &AecRefBus,
        ) -> Result<bool, Error> {
            self.shadow.begin_frame();
            if !bus.is_active() {
                self.finish_cold_burst_on_silence()?;
                return Ok(false);
            }
            let mut ref_frame = [0.0f32; AEC_FRAME_SAMPLES];
            for chunk in samples.chunks_exact_mut(AEC_FRAME_SAMPLES) {
                let delay_ms = bus.pop_render_frame(&mut ref_frame);
                self.process_10ms_ref(&ref_frame, chunk, Some(delay_ms))?;
            }
            Ok(true)
        }

        /// Runs a stereo pair of playback-gated 16 kHz AEC3 processors (`DMIC1` + `DMIC2`)
        /// sharing one [`AecRefBus`]: pops each 10 ms render frame **once** and feeds the
        /// identical reference frame and delay hint to both channels before spatial processing.
        ///
        /// Returns `Ok(true)` when AEC3 ran, `Ok(false)` when bypassed at `0%` CPU while silent.
        pub fn process_stereo_if_active(
            aec_l: &mut Self,
            aec_r: &mut Self,
            left: &mut [i16],
            right: &mut [i16],
            bus: &AecRefBus,
        ) -> Result<bool, Error> {
            aec_l.shadow.begin_frame();
            aec_r.shadow.begin_frame();
            if !bus.is_active() {
                aec_l.finish_cold_burst_on_silence()?;
                aec_r.finish_cold_burst_on_silence()?;
                return Ok(false);
            }
            if left.len() != right.len() || left.len() % AEC_FRAME_SAMPLES != 0 {
                return Err(Error::Unsupported(format!(
                    "stereo webrtc aec3 expects equal-length multiples of {AEC_FRAME_SAMPLES} samples, got left={} right={}",
                    left.len(),
                    right.len()
                )));
            }
            let mut ref_frame = [0.0f32; AEC_FRAME_SAMPLES];
            for (l_chunk, r_chunk) in left
                .chunks_exact_mut(AEC_FRAME_SAMPLES)
                .zip(right.chunks_exact_mut(AEC_FRAME_SAMPLES))
            {
                let delay_ms = bus.pop_render_frame(&mut ref_frame);
                aec_l.process_10ms_ref(&ref_frame, l_chunk, Some(delay_ms))?;
                aec_r.process_10ms_ref(&ref_frame, r_chunk, Some(delay_ms))?;
            }
            Ok(true)
        }

        /// Directly processes matching 16 kHz mono far-end render and near-end capture frames in
        /// place (for offline / in-process acoustic loop harnesses such as [`crate::VirtualAcousticRoom`]).
        ///
        /// Both slices must have equal length that is a multiple of [`AEC_FRAME_SAMPLES`] (160).
        pub fn process_frame(
            &mut self,
            far_end_16k: &[i16],
            capture_16k: &mut [i16],
            stream_delay_ms: Option<u16>,
        ) -> Result<(), Error> {
            if far_end_16k.len() != capture_16k.len()
                || far_end_16k.len() % AEC_FRAME_SAMPLES != 0
            {
                return Err(Error::Unsupported(format!(
                    "webrtc aec3 expects equal-length multiples of {AEC_FRAME_SAMPLES} samples, got far={} cap={}",
                    far_end_16k.len(),
                    capture_16k.len()
                )));
            }
            self.shadow.begin_frame();
            for (far_chunk, cap_chunk) in far_end_16k
                .chunks_exact(AEC_FRAME_SAMPLES)
                .zip(capture_16k.chunks_exact_mut(AEC_FRAME_SAMPLES))
            {
                // Match the hardware bus's idle bypass after the last render and reverb tail.
                if far_chunk.iter().any(|&s| s != 0) {
                    self.direct_tail_remaining_10ms = TAIL_FRAMES_10MS;
                } else if self.direct_tail_remaining_10ms > 0 {
                    self.direct_tail_remaining_10ms -= 1;
                } else {
                    self.finish_cold_burst_on_silence()?;
                    self.shadow.linear.extend_from_slice(cap_chunk);
                    self.shadow.playback.extend_from_slice(far_chunk);
                    continue;
                }
                let ref_frame = std::array::from_fn(|i| far_chunk[i] as f32 / 32768.0);
                self.process_10ms_ref(&ref_frame, cap_chunk, stream_delay_ms)?;
            }
            Ok(())
        }

        /// The latest processed frame for the wake model; `None` while the canceller is idle.
        pub fn over_playback(&self) -> Option<OverPlayback> {
            (!self.shadow.linear.is_empty()).then(|| OverPlayback {
                linear: self.shadow.linear.as_slice().into(),
                playback: self.shadow.playback.as_slice().into(),
            })
        }

        /// The same, from the live microphone that hears the least playback; `right` remembers which.
        pub fn stereo_over_playback(l: &Self, r: &Self, health: MicArrayHealth, right: &mut bool) -> Option<OverPlayback> {
            *right = AecDoubleTalkShadow::prefer_right(&l.shadow, &r.shadow, health, *right);
            if *right { r.over_playback() } else { l.over_playback() }
        }

        /// Feature-independent snapshot of WebRTC AEC3 internal metrics.
        ///
        /// Note: WebRTC APM buffers statistics in a 1-slot queue (discarding newer updates until
        /// read), so callers inspecting live converged metrics should poll periodically during
        /// processing.
        pub fn aec_stats(&self) -> AecStats {
            let st = self.p.get_stats();
            AecStats {
                echo_return_loss_db: st.echo_return_loss,
                echo_return_loss_enhancement_db: st.echo_return_loss_enhancement,
                residual_echo_likelihood: st.residual_echo_likelihood,
                residual_echo_likelihood_recent_max: st.residual_echo_likelihood_recent_max,
                delay_ms: st.delay_ms,
            }
        }

        /// Returns the finite WebRTC AEC3 Echo Return Loss Enhancement (ERLE) in dB, or `None`
        /// when AEC3 has not yet processed active playback render or returned no finite ERLE.
        pub fn erle_db(&self) -> Option<f32> {
            if !self.has_active_render {
                return None;
            }
            self.aec_stats()
                .echo_return_loss_enhancement_db
                .filter(|v| v.is_finite())
                .map(|v| v as f32)
        }

        /// Combines left/right stereo AEC3 ERLE readings into one finite dB value (mean when both
        /// channels are finite, single finite channel otherwise, `None` when neither is finite).
        pub fn combine_erle_db(left: Option<f32>, right: Option<f32>) -> Option<f32> {
            match (
                left.filter(|v| v.is_finite()),
                right.filter(|v| v.is_finite()),
            ) {
                (Some(l), Some(r)) => Some((l + r) * 0.5),
                (Some(l), None) => Some(l),
                (None, Some(r)) => Some(r),
                (None, None) => None,
            }
        }

        /// Zero-allocation snapshot of linear double-talk shadow counters for off-RT telemetry.
        pub fn shadow_stats(&self) -> AecShadowStats {
            self.shadow.stats()
        }

        #[cfg(test)]
        pub fn stats(&self) -> webrtc_audio_processing::Stats {
            self.p.get_stats()
        }

        /// True once AEC3 has observed enough broadband playback to lock its delay/filter
        /// permanently (`>= 1.35 s` non-tonal playback). Used to hold the hands-free wake chime
        /// while AEC3 is still cold so early speech is never clamped by cold-echo suppression.
        pub fn is_converged(&self) -> bool {
            self.converged
        }
    }

    #[test]
    fn direct_tail_survives_cold_tonal_reset() {
        let mut aec = Aec3::new(16_000).unwrap();
        let tone = std::array::from_fn::<_, AEC_FRAME_SAMPLES, _>(|i| {
            if i % 16 < 8 { 4000i16 } else { -4000i16 }
        });
        let silence = [0; AEC_FRAME_SAMPLES];
        let mut capture = silence;
        aec.process_frame(&tone, &mut capture, None).unwrap();
        assert_eq!(aec.burst_active_frames, 1);
        for _ in 0..COLD_BURST_SILENCE_RESET_FRAMES_10MS {
            aec.process_frame(&silence, &mut capture, None).unwrap();
        }
        assert_eq!(aec.burst_active_frames, 0);
        assert_eq!(aec.direct_tail_remaining_10ms,
            TAIL_FRAMES_10MS - COLD_BURST_SILENCE_RESET_FRAMES_10MS);
    }

    #[test]
    fn warm_echo_guard_qualifies_valid_lag_despite_quiet_tonal_alias() {
        let mut aec = Aec3::new(CAPTURE_RATE).unwrap();
        aec.mark_converged();
        aec.last_delay_ms = None;

        // Place a loud qualifying far-end burst at lag=64 samples (above WARM_LEAK_FAR_RMS_THRESH=0.04,
        // with non-zero distortion so corr ~= 0.95 >= WARM_LEAK_CORR_THRESH=0.78) and a completely
        // disjoint quiet sub-threshold pure replica at lag=480 samples (rms < 0.04, corr = 1.00)
        // that would win argmax correlation first if ERL/amplitude qualification ran afterward.
        let win = AEC_FRAME_SAMPLES * 2;
        let n = aec.cold_far_hist.len();
        assert!(n >= win + 480);
        aec.cold_far_hist.fill(0.0);
        for i in 0..win {
            let phase = 2.0 * std::f32::consts::PI * 630.0 * (i as f32) / 16000.0;
            let harmonic = 2.0 * std::f32::consts::PI * 1890.0 * (i as f32) / 16000.0;
            aec.cold_far_hist[n - win - 64 + i] = 0.25 * phase.sin() + 0.08 * harmonic.sin();
        }
        for i in 0..win {
            let phase = 2.0 * std::f32::consts::PI * 630.0 * (i as f32) / 16000.0;
            aec.cold_far_hist[n - win - 480 + i] = 0.015 * phase.sin();
        }
        for i in 0..AEC_FRAME_SAMPLES {
            let phase = 2.0 * std::f32::consts::PI * 630.0 * (i as f32) / 16000.0;
            aec.cold_cap_prev[i] = 0.12 * phase.sin();
        }
        for i in 0..AEC_FRAME_SAMPLES {
            let phase = 2.0 * std::f32::consts::PI * 630.0 * ((i + AEC_FRAME_SAMPLES) as f32) / 16000.0;
            aec.cap_frame[i] = 0.12 * phase.sin();
        }
        aec.suppress_cold_unconverged_echo_leak();
        assert!(
            aec.cold_leak_hold_10ms > 0,
            "warm echo guard must suppress when an amplitude-qualified echo lag matches even if a sub-threshold lag has higher correlation"
        );
    }

    #[test]
    fn aec3_erle_db_is_none_before_playback_and_finite_with_echo_reference() {
        use crate::virtual_room::{VirtualAcousticRoom, VirtualRoomProfile, synth_speech_band_16k};

        let mut aec = Aec3::new(CAPTURE_RATE).expect("init WebRTC AEC3");
        // Fresh/unprocessed AEC3 must never emit a bogus ERLE reading.
        assert_eq!(aec.erle_db(), None);

        // Silent frames (zero render) must keep ERLE at None.
        let silence = [0i16; AEC_FRAME_SAMPLES];
        let mut cap_silent = silence;
        aec.process_frame(&silence, &mut cap_silent, Some(40))
            .expect("process silent frame");
        assert_eq!(aec.erle_db(), None);

        // Active playback with acoustic room echo reference must produce a finite ERLE reading.
        let total = CAPTURE_RATE as usize * 4;
        let far = synth_speech_band_16k(total, 0xA201, 0.75);
        let mut room = VirtualAcousticRoom::new(VirtualRoomProfile::linear_clean());
        let mut last_erle: Option<f32> = None;
        let mut peak_erle = f32::NEG_INFINITY;
        for far_chunk in far.chunks_exact(AEC_FRAME_SAMPLES) {
            let mut mic = room.process_frame(far_chunk, &[]);
            aec.process_frame(far_chunk, &mut mic, Some(40))
                .expect("process active playback frame");
            if let Some(erle) = aec.erle_db() {
                assert!(erle.is_finite(), "ERLE must be finite, got {erle}");
                last_erle = Some(erle);
                peak_erle = peak_erle.max(erle);
            }
        }
        let erle = last_erle.expect("expected finite AEC3 ERLE during active playback with echo");
        assert!(
            erle > 0.0 && peak_erle >= 5.0,
            "expected positive converged AEC3 ERLE (peak >= 5.0 dB) during active playback, got last={erle:.2} dB peak={peak_erle:.2} dB"
        );

        assert_eq!(Aec3::combine_erle_db(Some(12.0), Some(16.0)), Some(14.0));
        assert_eq!(Aec3::combine_erle_db(Some(11.5), None), Some(11.5));
        assert_eq!(Aec3::combine_erle_db(Some(f32::NAN), Some(9.0)), Some(9.0));
        assert_eq!(Aec3::combine_erle_db(Some(f32::INFINITY), None), None);
    }

}

#[cfg(not(any(feature = "webrtc", feature = "webrtc-system")))]
mod imp {
    use super::{AecRefBus, AecStats};
    use crate::{Error, MicArrayHealth, OverPlayback};

    /// Stand-in without the webrtc features: creating it fails with `Error::Feature`.
    pub enum Agc {}

    impl Agc {
        pub fn new(_rate: u32) -> Result<Self, Error> {
            Err(Error::Feature("webrtc"))
        }

        pub fn process(&mut self, _samples: &mut [i16]) -> Result<(), Error> {
            match *self {}
        }
    }

    /// Stand-in without the webrtc features: creating it fails with `Error::Feature`.
    pub struct Aec3(std::convert::Infallible);

    impl Aec3 {
        /// Returns `false` when compiled without `webrtc` or `webrtc-system`.
        pub const fn is_available() -> bool {
            false
        }

        pub fn new(_rate: u32) -> Result<Self, Error> {
            Err(Error::Feature("webrtc"))
        }

        pub fn process_if_active(
            &mut self,
            _samples: &mut [i16],
            _bus: &AecRefBus,
        ) -> Result<bool, Error> {
            match self.0 {}
        }

        pub fn process_stereo_if_active(
            aec_l: &mut Self,
            _aec_r: &mut Self,
            _left: &mut [i16],
            _right: &mut [i16],
            _bus: &AecRefBus,
        ) -> Result<bool, Error> {
            match aec_l.0 {}
        }

        pub fn process_frame(
            &mut self,
            _far_end_16k: &[i16],
            _capture_16k: &mut [i16],
            _stream_delay_ms: Option<u16>,
        ) -> Result<(), Error> {
            match self.0 {}
        }

        pub fn over_playback(&self) -> Option<OverPlayback> {
            match self.0 {}
        }

        pub fn stereo_over_playback(l: &Self, _: &Self, _: MicArrayHealth, _: &mut bool) -> Option<OverPlayback> {
            match l.0 {}
        }

        pub fn aec_stats(&self) -> AecStats {
            match self.0 {}
        }

        pub fn erle_db(&self) -> Option<f32> {
            match self.0 {}
        }

        pub fn is_converged(&self) -> bool {
            match self.0 {}
        }

        pub fn combine_erle_db(_left: Option<f32>, _right: Option<f32>) -> Option<f32> {
            None
        }

        pub fn shadow_stats(&self) -> crate::stats::AecShadowStats {
            crate::stats::AecShadowStats::default()
        }
    }
}

pub use imp::{Aec3, Agc};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aec_gate_stays_closed_when_silent_and_holds_450ms_reverb_tail() {
        let bus = AecRefBus::new(48_000);
        let mut dec = Decimator48To16::new(48_000);
        // 20 ms stereo period at 48 kHz = 960 stereo frames = 1920 i16 samples.
        let silent = vec![0i16; 960 * 2];
        let loud = vec![12_000i16; 960 * 2];

        // Idle start: gate is closed and silent periods do zero work.
        assert!(!bus.is_active());
        bus.push_playback(&silent, 2, false, Some(1920), &mut dec);
        assert!(!bus.is_active());
        assert_eq!(bus.delay_ms(), 0, "skipped work when silent");

        // Active playback opens gate with 450 ms tail (45 x 10 ms) and records delay (40 ms).
        bus.push_playback(&loud, 2, true, Some(1920), &mut dec);
        assert!(bus.is_active());
        assert_eq!(bus.tail_frames_remaining(), 45);
        assert_eq!(bus.delay_ms(), 40);

        // Drain the two 10 ms decimated reference frames (320 samples from 960 frames @ 48 kHz).
        let mut rf = [0.0f32; AEC_FRAME_SAMPLES];
        let delay = bus.pop_render_frame(&mut rf);
        assert_eq!(delay, 40);
        let max_amp = rf.iter().map(|v| v.abs()).fold(0.0f32, f32::max);
        assert!(
            max_amp > 0.25,
            "expected decimated playback reference, got {max_amp}"
        );

        // 22 silent 20 ms periods = 440 ms -> still open (10 ms left in 450 ms tail).
        for _ in 0..22 {
            bus.push_playback(&silent, 2, false, Some(1920), &mut dec);
        }
        assert!(bus.is_active());
        assert_eq!(bus.tail_frames_remaining(), 1);

        // One more 20 ms silent period crosses 450 ms -> gate closes cleanly (0% CPU).
        bus.push_playback(&silent, 2, false, Some(1920), &mut dec);
        assert!(!bus.is_active());
        assert_eq!(bus.tail_frames_remaining(), 0);
    }

    #[test]
    fn fir_decimator_preserves_dc_and_attenuates_aliasing_tone() {
        let mut dec = Decimator48To16::new(48_000);
        // 10 kHz tone at 48 kHz (above 8 kHz Nyquist of 16 kHz) should be attenuated.
        let mut tone_10k = Vec::with_capacity(4800 * 2);
        for i in 0..4800 {
            let s = ((2.0 * std::f32::consts::PI * 10_000.0 * i as f32 / 48_000.0).sin() * 16_000.0)
                as i16;
            tone_10k.push(s);
            tone_10k.push(s);
        }
        let mut out = Vec::new();
        dec.push_interleaved(&tone_10k, 2, &mut out);
        assert_eq!(out.len(), 1600);
        let rms = (out[100..1500].iter().map(|s| s * s).sum::<f32>() / 1400.0).sqrt();
        assert!(rms < 0.08, "expected 10 kHz alias suppression, rms={rms}");
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn webrtc_aec3_cancels_playback_echo_and_bypasses_when_silent() {
        let bus = AecRefBus::new(48_000);
        let mut dec = Decimator48To16::new(48_000);
        let mut aec = Aec3::new(CAPTURE_RATE).expect("init WebRTC AEC3");

        // 1. When silent (gate closed), AEC3 is bypassed cleanly at 0% CPU.
        let mut quiet_cap = vec![123i16; 320];
        let processed = aec.process_if_active(&mut quiet_cap, &bus).unwrap();
        assert!(!processed, "AEC3 must stay bypassed when playback gate is closed");
        assert_eq!(quiet_cap[0], 123);

        // 2. Drive 2.5 seconds of realistic broadband speech-band far-end audio (band-limited
        // at 48 kHz via 1-pole low-pass so 3:1 decimation has zero aliasing) + acoustic echo on
        // capture (20 ms delay, 0.5x coupling) and verify AEC3 converges and strongly cancels echo.
        let mut rng: u32 = 0x1234_5678;
        let mut lp1 = 0.0f32;
        let mut lp2 = 0.0f32;
        let mut echo_delay = VecDeque::from(vec![0i16; 320]); // 20 ms @ 16 kHz
        let mut input_energy_tail = 0.0f64;
        let mut output_energy_tail = 0.0f64;

        for period in 0..125 {
            // Synthesize 20 ms stereo @ 48 kHz (960 stereo frames), speech-band (< 3.5 kHz).
            let mut play_48k = Vec::with_capacity(960 * 2);
            let mut play_16k = Vec::with_capacity(320);
            for i in 0..960 {
                rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                let white = ((rng >> 16) as i16) as f32 / 32768.0;
                // 2-pole low-pass @ ~2.5 kHz (fc << 8 kHz Nyquist -> clean 3:1 decimation).
                lp1 += 0.28 * (white - lp1);
                lp2 += 0.28 * (lp1 - lp2);
                let s = (lp2 * 45_000.0).clamp(-24_000.0, 24_000.0) as i16;
                play_48k.push(s);
                play_48k.push(s);
                if i % 3 == 0 {
                    play_16k.push(s);
                }
            }
            bus.push_playback(&play_48k, 2, true, Some(960), &mut dec);

            // Microphone hears delayed echo of far-end playback.
            let mut mic_frame = Vec::with_capacity(320);
            for &s in &play_16k {
                echo_delay.push_back((s as f32 * 0.5) as i16);
                mic_frame.push(echo_delay.pop_front().unwrap_or(0));
            }
            let in_e: f64 = mic_frame.iter().map(|&x| (x as f64) * (x as f64)).sum();
            let ran = aec.process_if_active(&mut mic_frame, &bus).unwrap();
            assert!(ran, "AEC3 must run while playback is active");
            let out_e: f64 = mic_frame.iter().map(|&x| (x as f64) * (x as f64)).sum();

            // Measure converged ERLE over the last 0.8 seconds (periods 85..125).
            if period >= 85 {
                input_energy_tail += in_e;
                output_energy_tail += out_e;
            }
        }
        let erle_db = 10.0 * (input_energy_tail / output_energy_tail.max(1.0)).log10();
        let stats = aec.stats();
        eprintln!("AEC3 test (20ms/20ms): erle_db={erle_db:.2} dB, stats={stats:?}");
        assert!(
            erle_db > 15.0,
            "expected WebRTC AEC3 echo attenuation > 15 dB, got {erle_db:.2} dB (stats={stats:?})"
        );
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn webrtc_aec3_converges_when_true_acoustic_delay_exceeds_playback_hint() {
        // On real ALSA hardware, Playback::delay_frames() reports playback buffer latency (~40 ms),
        // while capture ALSA buffering + acoustics add another ~40 ms (true delay ~80 ms).
        let bus = AecRefBus::new(48_000);
        let mut dec = Decimator48To16::new(48_000);
        let mut aec = Aec3::new(CAPTURE_RATE).expect("init WebRTC AEC3");

        let mut rng: u32 = 0xCAFE_BABEu32;
        let mut lp1 = 0.0f32;
        let mut lp2 = 0.0f32;
        let mut echo_delay = VecDeque::from(vec![0i16; 1280]); // 80 ms true round-trip delay
        let mut in_tail = 0.0f64;
        let mut out_tail = 0.0f64;

        for period in 0..150 {
            let mut play_48k = Vec::with_capacity(960 * 2);
            let mut play_16k = Vec::with_capacity(320);
            for i in 0..960 {
                rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                let white = ((rng >> 16) as i16) as f32 / 32768.0;
                lp1 += 0.28 * (white - lp1);
                lp2 += 0.28 * (lp1 - lp2);
                let s = (lp2 * 45_000.0).clamp(-24_000.0, 24_000.0) as i16;
                play_48k.push(s);
                play_48k.push(s);
                if i % 3 == 0 {
                    play_16k.push(s);
                }
            }
            // Report only 40 ms playback delay while true echo arrives at 80 ms.
            bus.push_playback(&play_48k, 2, true, Some(1920), &mut dec);
            let mut mic_frame = Vec::with_capacity(320);
            for &s in &play_16k {
                echo_delay.push_back((s as f32 * 0.5) as i16);
                mic_frame.push(echo_delay.pop_front().unwrap_or(0));
            }
            let in_e: f64 = mic_frame.iter().map(|&x| (x as f64) * (x as f64)).sum();
            aec.process_if_active(&mut mic_frame, &bus).unwrap();
            let out_e: f64 = mic_frame.iter().map(|&x| (x as f64) * (x as f64)).sum();
            if period >= 100 {
                in_tail += in_e;
                out_tail += out_e;
            }
        }
        let erle_db = 10.0 * (in_tail / out_tail.max(1.0)).log10();
        eprintln!("AEC3 test (80ms true / 40ms hint): erle_db={erle_db:.2} dB, stats={:?}", aec.stats());
        assert!(
            erle_db > 15.0,
            "expected WebRTC AEC3 echo attenuation > 15 dB with 40ms unmeasured capture latency, got {erle_db:.2} dB"
        );
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    fn run_virtual_room_aec3(
        profile: crate::virtual_room::VirtualRoomProfile,
        far_end_16k: &[i16],
        near_end_16k: &[i16],
        stream_delay_ms: Option<u16>,
        zero_render_ref: bool,
    ) -> (Vec<i16>, Vec<i16>, AecStats) {
        use crate::FRAME_SAMPLES;
        use crate::virtual_room::VirtualAcousticRoom;

        let mut room = VirtualAcousticRoom::new(profile);
        let mut aec = Aec3::new(CAPTURE_RATE).expect("init WebRTC AEC3");
        let n = far_end_16k.len();
        let mut mic_raw_all = Vec::with_capacity(n);
        let mut aec_out_all = Vec::with_capacity(n);
        let silence = vec![0i16; FRAME_SAMPLES];

        for (idx, far_frame) in far_end_16k.chunks_exact(FRAME_SAMPLES).enumerate() {
            let offset = idx * FRAME_SAMPLES;
            let near_frame = if offset + FRAME_SAMPLES <= near_end_16k.len() {
                &near_end_16k[offset..offset + FRAME_SAMPLES]
            } else {
                &[]
            };
            let mut mic_frame = room.process_frame(far_frame, near_frame);
            mic_raw_all.extend_from_slice(&mic_frame);
            let ref_frame = if zero_render_ref {
                &silence[..]
            } else {
                far_frame
            };
            aec.process_frame(ref_frame, &mut mic_frame, stream_delay_ms)
                .expect("process AEC3 frame");
            let _ = aec.aec_stats();
            aec_out_all.extend_from_slice(&mic_frame);
        }
        (mic_raw_all, aec_out_all, aec.aec_stats())
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn layer_a2_linear_rir_baseline_meets_erle_target() {
        use crate::virtual_room::{VirtualRoomProfile, erle_db, synth_speech_band_16k};

        // 4.0 s speech-band far-end (150-3500 Hz) through linear RIR (rt60=250 ms, delay=60 ms).
        let total = CAPTURE_RATE as usize * 4;
        let conv = CAPTURE_RATE as usize * 2;
        let far = synth_speech_band_16k(total, 0xA201, 0.75);
        let profile = VirtualRoomProfile::linear_clean();
        assert_eq!(profile.rt60_ms, 250);
        assert_eq!(profile.delay_ms, 60);

        let (mic_raw, aec_out, stats) = run_virtual_room_aec3(profile, &far, &[], Some(40), false);
        let erle = erle_db(&mic_raw[conv..], &aec_out[conv..]);
        let lin_erle = stats.echo_return_loss_enhancement_db.unwrap_or(0.0);
        let est_delay = stats.delay_ms.unwrap_or(0);

        eprintln!(
            "Layer A2 Test 1 [linear_clean rt60=250ms delay=60ms speech]: erle_db={erle:.2} dB, \
             lin_erle_db={lin_erle:.2} dB, est_delay_ms={est_delay}, stats={stats:?}"
        );
        assert!(
            erle >= 18.0,
            "expected linear RIR baseline ERLE >= 18.0 dB, got {erle:.2} dB (stats={stats:?})"
        );
        assert!(
            lin_erle >= 8.0,
            "expected converged AEC3 linear ERLE >= 8.0 dB, got {lin_erle:.2} dB"
        );
        assert!(
            (48..=68).contains(&est_delay),
            "expected AEC3 delay lock near 60 ms (48..=68 ms), got {est_delay} ms"
        );
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn layer_a2_thinksmart_75pct_nonlinear_rir_speech_and_jet_erle() {
        use crate::virtual_room::{
            VirtualRoomProfile, erle_db, synth_broadband_jet_16k, synth_speech_band_16k,
        };

        let total = CAPTURE_RATE as usize * 4;
        let conv = CAPTURE_RATE as usize * 2;
        let speech = synth_speech_band_16k(total, 0xA202, 0.75);
        let jet = synth_broadband_jet_16k(total, 0xA203, 0.75);

        let (m_250_sp, o_250_sp, st_250_sp) = run_virtual_room_aec3(
            VirtualRoomProfile::thinksmart_75pct(),
            &speech,
            &[],
            Some(40),
            false,
        );
        let erle_250_sp = erle_db(&m_250_sp[conv..], &o_250_sp[conv..]);
        let lin_250_sp = st_250_sp.echo_return_loss_enhancement_db.unwrap_or(0.0);

        let (m_250_jet, o_250_jet, st_250_jet) = run_virtual_room_aec3(
            VirtualRoomProfile::thinksmart_75pct(),
            &jet,
            &[],
            Some(40),
            false,
        );
        let erle_250_jet = erle_db(&m_250_jet[conv..], &o_250_jet[conv..]);
        let lin_250_jet = st_250_jet.echo_return_loss_enhancement_db.unwrap_or(0.0);

        let (m_500_sp, o_500_sp, st_500_sp) = run_virtual_room_aec3(
            VirtualRoomProfile::thinksmart_75pct_reverberant(),
            &speech,
            &[],
            Some(40),
            false,
        );
        let erle_500_sp = erle_db(&m_500_sp[conv..], &o_500_sp[conv..]);
        let lin_500_sp = st_500_sp.echo_return_loss_enhancement_db.unwrap_or(0.0);

        let (m_500_jet, o_500_jet, st_500_jet) = run_virtual_room_aec3(
            VirtualRoomProfile::thinksmart_75pct_reverberant(),
            &jet,
            &[],
            Some(40),
            false,
        );
        let erle_500_jet = erle_db(&m_500_jet[conv..], &o_500_jet[conv..]);
        let lin_500_jet = st_500_jet.echo_return_loss_enhancement_db.unwrap_or(0.0);

        eprintln!(
            "Layer A2 Test 2 [thinksmart_75pct rt60=250ms speech]: erle_db={erle_250_sp:.2} dB, \
             lin_erle_db={lin_250_sp:.2} dB, stats={st_250_sp:?}"
        );
        eprintln!(
            "Layer A2 Test 2 [thinksmart_75pct rt60=250ms jet   ]: erle_db={erle_250_jet:.2} dB, \
             lin_erle_db={lin_250_jet:.2} dB, stats={st_250_jet:?}"
        );
        eprintln!(
            "Layer A2 Test 2 [thinksmart_75pct rt60=500ms speech]: erle_db={erle_500_sp:.2} dB, \
             lin_erle_db={lin_500_sp:.2} dB, stats={st_500_sp:?}"
        );
        eprintln!(
            "Layer A2 Test 2 [thinksmart_75pct rt60=500ms jet   ]: erle_db={erle_500_jet:.2} dB, \
             lin_erle_db={lin_500_jet:.2} dB, stats={st_500_jet:?}"
        );

        // Total post-suppressor ERLE floors (250 ms target >= 12 dB; 500 ms >= 12 dB).
        assert!(
            erle_250_sp >= 12.0,
            "expected thinksmart_75pct (250 ms) speech ERLE >= 12.0 dB, got {erle_250_sp:.2} dB"
        );
        assert!(
            erle_250_jet >= 12.0,
            "expected thinksmart_75pct (250 ms) broadband jet ERLE >= 12.0 dB, got {erle_250_jet:.2} dB"
        );
        assert!(
            erle_500_sp >= 12.0,
            "expected thinksmart_75pct_reverberant (500 ms) speech ERLE >= 12.0 dB, got {erle_500_sp:.2} dB"
        );
        assert!(
            erle_500_jet >= 12.0,
            "expected thinksmart_75pct_reverberant (500 ms) jet ERLE >= 12.0 dB, got {erle_500_jet:.2} dB"
        );

        // Also enforce genuine linear adaptive filter convergence (prevents blind-mute false passes).
        assert!(
            lin_250_sp >= 6.0 && lin_250_jet >= 6.0,
            "expected linear filter ERLE >= 6.0 dB on 250 ms room (speech={lin_250_sp:.2}, jet={lin_250_jet:.2})"
        );
        assert!(
            lin_500_sp >= 4.0 && lin_500_jet >= 4.0,
            "expected linear filter ERLE >= 4.0 dB on 500 ms room (speech={lin_500_sp:.2}, jet={lin_500_jet:.2})"
        );
        for (label, st) in [
            ("250ms speech", st_250_sp),
            ("250ms jet", st_250_jet),
            ("500ms speech", st_500_sp),
            ("500ms jet", st_500_jet),
        ] {
            let d = st.delay_ms.unwrap_or(0);
            assert!(
                (56..=76).contains(&d),
                "expected AEC3 delay lock near 70 ms for {label}, got {d} ms"
            );
        }
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn layer_a2_double_talk_preserves_near_end_speech_under_nonlinear_echo() {
        use crate::virtual_room::{
            VirtualAcousticRoom, VirtualRoomProfile, double_talk_correlation_and_retention, erle_db,
            synth_speech_band_16k,
        };

        // 0.0-2.5 s: far-end only (convergence + echo-only verification in 1.5-2.5 s).
        // 2.5-4.5 s: double-talk with independent near-end human utterance calibrated to SER = 0 dB.
        let total = CAPTURE_RATE as usize * 4 + CAPTURE_RATE as usize / 2; // 4.5 s
        let dt_start = (CAPTURE_RATE as usize * 5) / 2; // 2.5 s
        let erle_start = (CAPTURE_RATE as usize * 3) / 2; // 1.5 s
        let dt_len = total - dt_start;

        let far = synth_speech_band_16k(total, 0xA210, 0.75);
        let profile = VirtualRoomProfile::thinksmart_75pct();

        // Measure exact echo-only signal over the double-talk window so near-end SER = 0.0 dB.
        let echo_only = VirtualAcousticRoom::new(profile.clone()).process_frame(&far, &[]);
        let echo_rms = (echo_only[dt_start..]
            .iter()
            .map(|&s| (s as f64) * (s as f64))
            .sum::<f64>()
            / dt_len as f64)
            .sqrt();

        let near_unit = synth_speech_band_16k(dt_len, 0xBEEF_9901, 0.75);
        let near_unit_rms = (near_unit
            .iter()
            .map(|&s| (s as f64) * (s as f64))
            .sum::<f64>()
            / dt_len as f64)
            .sqrt()
            .max(1.0);
        let near_scale = echo_rms / near_unit_rms;

        let mut near_all = vec![0i16; total];
        for (dst, &s) in near_all[dt_start..].iter_mut().zip(near_unit.iter()) {
            *dst = (s as f64 * near_scale).round().clamp(-32768.0, 32767.0) as i16;
        }

        let (mic_raw, aec_out, stats) =
            run_virtual_room_aec3(profile, &far, &near_all, Some(40), false);

        let pre_dt_erle = erle_db(&mic_raw[erle_start..dt_start], &aec_out[erle_start..dt_start]);
        let (raw_near_corr, raw_near_ret) =
            double_talk_correlation_and_retention(&near_all[dt_start..], &mic_raw[dt_start..]);
        let (aec_near_corr, aec_near_ret) =
            double_talk_correlation_and_retention(&near_all[dt_start..], &aec_out[dt_start..]);
        let (raw_echo_corr, raw_echo_ret) =
            double_talk_correlation_and_retention(&echo_only[dt_start..], &mic_raw[dt_start..]);
        let (aec_echo_corr, aec_echo_ret) =
            double_talk_correlation_and_retention(&echo_only[dt_start..], &aec_out[dt_start..]);
        let dt_ser_gain_db =
            20.0 * ((aec_near_ret.max(1e-5)) / (aec_echo_ret.abs().max(1e-5))).log10();

        eprintln!(
            "Layer A2 Test 3 [double-talk SER=0dB]: pre_dt_erle={pre_dt_erle:.2} dB, \
             raw_near=({raw_near_corr:.3},{raw_near_ret:.3}), raw_echo=({raw_echo_corr:.3},{raw_echo_ret:.3}), \
             aec_near=({aec_near_corr:.3},{aec_near_ret:.3}), aec_echo=({aec_echo_corr:.3},{aec_echo_ret:.3}), \
             dt_ser_out={dt_ser_gain_db:.2} dB, stats={stats:?}"
        );

        assert!(
            pre_dt_erle >= 12.0,
            "expected pre-double-talk echo ERLE >= 12.0 dB, got {pre_dt_erle:.2} dB"
        );
        // Echo component must be strongly suppressed during active double-talk.
        assert!(
            aec_echo_ret.abs() < 0.20,
            "expected far-end echo projection to drop below 0.20 during double-talk, got {aec_echo_ret:.3}"
        );
        // Near-end human voice must stay strongly correlated and clearly preserved (not muted).
        assert!(
            aec_near_corr >= 0.65,
            "expected near-end correlation >= 0.65 during double-talk, got {aec_near_corr:.3}"
        );
        assert!(
            aec_near_ret >= 0.35,
            "expected near-end speech retention >= 0.35 during double-talk, got {aec_near_ret:.3}"
        );
        assert!(
            dt_ser_gain_db >= 10.0,
            "expected output SER during double-talk >= +10 dB (from 0 dB input), got {dt_ser_gain_db:.2} dB"
        );
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn layer_a2_negative_control_misaligned_delay_and_zero_ref_collapse_erle() {
        use crate::virtual_room::{
            VirtualAcousticRoom, VirtualRoomProfile, double_talk_correlation_and_retention, erle_db,
            synth_speech_band_16k,
        };

        let total = CAPTURE_RATE as usize * 4;
        let conv = CAPTURE_RATE as usize * 2;
        let far = synth_speech_band_16k(total, 0xA220, 0.75);

        // Negative control A: zeroed / disconnected render reference -> ERLE must collapse (< 3 dB).
        let (mic_zero, out_zero, st_zero) = run_virtual_room_aec3(
            VirtualRoomProfile::thinksmart_75pct(),
            &far,
            &[],
            Some(40),
            true,
        );
        let erle_zero = erle_db(&mic_zero[conv..], &out_zero[conv..]);
        let lin_zero = st_zero.echo_return_loss_enhancement_db.unwrap_or(0.0);

        // Negative control B: bulk delay outside WebRTC AEC3's ~512 ms internal delay search
        // window (650 ms) on realistic bursty speech phrases (400 ms speech + 700 ms pause) vs
        // aligned 70 ms positive control on the exact same signal.
        let period = (CAPTURE_RATE as usize * 11) / 10; // 1.1 s
        let burst = (CAPTURE_RATE as usize * 4) / 10; // 0.4 s
        let base_speech = synth_speech_band_16k(period * 4, 0xA299, 0.75);
        let mut bursty = vec![0i16; period * 4];
        for p in 0..4 {
            let s0 = p * period;
            bursty[s0..s0 + burst].copy_from_slice(&base_speech[s0..s0 + burst]);
        }
        let conv_b = period * 2;

        let (m_ok, o_ok, st_ok) = run_virtual_room_aec3(
            VirtualRoomProfile::thinksmart_75pct(),
            &bursty,
            &[],
            Some(40),
            false,
        );
        let erle_bursty_aligned = erle_db(&m_ok[conv_b..], &o_ok[conv_b..]);
        let lin_bursty_aligned = st_ok.echo_return_loss_enhancement_db.unwrap_or(0.0);

        let mut misaligned_650 = VirtualRoomProfile::thinksmart_75pct();
        misaligned_650.delay_ms = 650;
        let (m_bad, o_bad, st_bad) =
            run_virtual_room_aec3(misaligned_650.clone(), &bursty, &[], Some(40), false);
        let erle_bursty_misaligned = erle_db(&m_bad[conv_b..], &o_bad[conv_b..]);
        let lin_bursty_misaligned = st_bad.echo_return_loss_enhancement_db.unwrap_or(0.0);

        // Negative control C: continuous speech at misaligned 650 ms during double-talk proves
        // unconverged AEC3 collapses linear ERLE and crushes near-end speech (contrast Test 3).
        let dt_start = CAPTURE_RATE as usize * 2;
        let dt_len = total - dt_start;
        let echo_bad = VirtualAcousticRoom::new(misaligned_650.clone()).process_frame(&far, &[]);
        let echo_rms = (echo_bad[dt_start..]
            .iter()
            .map(|&s| (s as f64) * (s as f64))
            .sum::<f64>()
            / dt_len as f64)
            .sqrt();
        let near_unit = synth_speech_band_16k(dt_len, 0xBEEF_9902, 0.75);
        let near_rms = (near_unit
            .iter()
            .map(|&s| (s as f64) * (s as f64))
            .sum::<f64>()
            / dt_len as f64)
            .sqrt()
            .max(1.0);
        let mut near_all = vec![0i16; total];
        for (dst, &s) in near_all[dt_start..].iter_mut().zip(near_unit.iter()) {
            *dst = (s as f64 * (echo_rms / near_rms))
                .round()
                .clamp(-32768.0, 32767.0) as i16;
        }
        let (_, out_dt_bad, st_dt_bad) =
            run_virtual_room_aec3(misaligned_650, &far, &near_all, Some(40), false);
        let (dt_bad_corr, dt_bad_ret) =
            double_talk_correlation_and_retention(&near_all[dt_start..], &out_dt_bad[dt_start..]);
        let lin_dt_bad = st_dt_bad.echo_return_loss_enhancement_db.unwrap_or(0.0);

        eprintln!(
            "Layer A2 Test 4 [negative controls]: \
             zero_ref=(erle={erle_zero:.2} dB, lin={lin_zero:.2} dB), \
             bursty_aligned_70ms=(erle={erle_bursty_aligned:.2} dB, lin={lin_bursty_aligned:.2} dB, delay={:?}), \
             bursty_misaligned_650ms=(erle={erle_bursty_misaligned:.2} dB, lin={lin_bursty_misaligned:.2} dB, delay={:?}), \
             dt_misaligned_650ms=(corr={dt_bad_corr:.3}, ret={dt_bad_ret:.3}, lin={lin_dt_bad:.2} dB)",
            st_ok.delay_ms, st_bad.delay_ms
        );

        assert!(
            erle_zero < 3.0 && lin_zero < 1.0,
            "negative control (zeroed render ref) must collapse ERLE < 3 dB, got erle={erle_zero:.2} dB lin={lin_zero:.2} dB"
        );
        assert!(
            erle_bursty_aligned >= 15.0 && lin_bursty_aligned >= 5.0,
            "aligned 70 ms bursty control must cancel echo cleanly, got erle={erle_bursty_aligned:.2} dB lin={lin_bursty_aligned:.2} dB"
        );
        assert!(
            erle_bursty_misaligned < 3.0 && lin_bursty_misaligned < 1.0,
            "negative control (650 ms bulk delay outside AEC3 search) must collapse ERLE < 3 dB, got erle={erle_bursty_misaligned:.2} dB lin={lin_bursty_misaligned:.2} dB"
        );
        assert!(
            lin_dt_bad < 1.0 && dt_bad_ret < 0.10,
            "negative control (misaligned 650 ms double-talk) must show unconverged failure, got lin={lin_dt_bad:.2} dB ret={dt_bad_ret:.3}"
        );
    }

    #[test]
    fn aec_bus_never_accumulates_stale_queue_across_multiple_bursts() {
        let bus = AecRefBus::new(48_000);
        let mut dec = Decimator48To16::new(48_000);
        let silent = vec![0i16; 960 * 2];
        let loud = vec![10_000i16; 960 * 2];
        let mut rf = [0.0f32; AEC_FRAME_SAMPLES];

        // Simulate 15 short playback bursts (UI taps, wake chimes, short replies) separated by
        // silence longer than the 450 ms reverb tail. Every burst must drain cleanly so stale
        // samples never accumulate in the reference queue.
        for _burst in 0..15 {
            for _ in 0..5 {
                bus.push_playback(&loud, 2, true, Some(3840), &mut dec);
                if bus.is_active() {
                    bus.pop_render_frame(&mut rf);
                    bus.pop_render_frame(&mut rf);
                }
            }
            for _ in 0..30 {
                bus.push_playback(&silent, 2, false, Some(3840), &mut dec);
                if bus.is_active() {
                    bus.pop_render_frame(&mut rf);
                    bus.pop_render_frame(&mut rf);
                }
            }
            assert!(!bus.is_active());
        }

        // Start a fresh burst with a recognizable marker sample: capture must observe it
        // immediately, NOT 200 ms later behind stale unread samples from previous bursts.
        let marker = vec![16_000i16; 960 * 2];
        bus.push_playback(&marker, 2, true, Some(3840), &mut dec);
        assert!(bus.is_active());
        let delay = bus.pop_render_frame(&mut rf);
        let max_amp = rf.iter().map(|v| v.abs()).fold(0.0f32, f32::max);
        assert!(
            max_amp > 0.3,
            "stale reference queue delayed fresh playback burst (max_amp={max_amp}, delay={delay}ms)"
        );
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn webrtc_aec3_cancels_echo_after_many_prior_playback_bursts() {
        // Reproduces Unit 01's exact failure mode: after 12 prior short playback bursts
        // (taps/chimes/replies) separated by idle gaps, ALSA playback has 80 ms delay (3840 frames)
        // and capture adds 20 ms (100 ms true acoustic round-trip delay). AEC3 must still stay
        // strictly causal and achieve > 15 dB ERLE.
        let bus = AecRefBus::new(48_000);
        let mut dec = Decimator48To16::new(48_000);
        let mut aec = Aec3::new(CAPTURE_RATE).expect("init WebRTC AEC3");
        let silent_48k = vec![0i16; 960 * 2];
        let chime_48k = vec![8_000i16; 960 * 2];

        for _burst in 0..12 {
            for _ in 0..5 {
                bus.push_playback(&chime_48k, 2, true, Some(3840), &mut dec);
                let mut cap = vec![0i16; 320];
                aec.process_if_active(&mut cap, &bus).unwrap();
            }
            for _ in 0..30 {
                bus.push_playback(&silent_48k, 2, false, Some(3840), &mut dec);
                let mut cap = vec![0i16; 320];
                aec.process_if_active(&mut cap, &bus).unwrap();
            }
        }

        let mut rng: u32 = 0x51A5_7EEDu32;
        let mut lp1 = 0.0f32;
        let mut lp2 = 0.0f32;
        let mut echo_delay = VecDeque::from(vec![0i16; 1600]); // 100 ms true round-trip delay
        let mut in_tail = 0.0f64;
        let mut out_tail = 0.0f64;

        for period in 0..150 {
            let mut play_48k = Vec::with_capacity(960 * 2);
            let mut play_16k = Vec::with_capacity(320);
            for i in 0..960 {
                rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                let white = ((rng >> 16) as i16) as f32 / 32768.0;
                lp1 += 0.28 * (white - lp1);
                lp2 += 0.28 * (lp1 - lp2);
                let s = (lp2 * 45_000.0).clamp(-24_000.0, 24_000.0) as i16;
                play_48k.push(s);
                play_48k.push(s);
                if i % 3 == 0 {
                    play_16k.push(s);
                }
            }
            bus.push_playback(&play_48k, 2, true, Some(3840), &mut dec);
            let mut mic_frame = Vec::with_capacity(320);
            for &s in &play_16k {
                echo_delay.push_back((s as f32 * 0.5) as i16);
                mic_frame.push(echo_delay.pop_front().unwrap_or(0));
            }
            let in_e: f64 = mic_frame.iter().map(|&x| (x as f64) * (x as f64)).sum();
            aec.process_if_active(&mut mic_frame, &bus).unwrap();
            let out_e: f64 = mic_frame.iter().map(|&x| (x as f64) * (x as f64)).sum();
            if period >= 100 {
                in_tail += in_e;
                out_tail += out_e;
            }
        }
        let erle_db = 10.0 * (in_tail / out_tail.max(1.0)).log10();
        eprintln!(
            "AEC3 post-12-bursts test (100ms true / 80ms ALSA): erle_db={erle_db:.2} dB, stats={:?}",
            aec.stats()
        );
        assert!(
            erle_db > 15.0,
            "expected WebRTC AEC3 > 15 dB ERLE after 12 prior playback bursts, got {erle_db:.2} dB"
        );
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn cold_aec3_3_5s_near_end_speech_before_turn1_preserves_initial_convergence() {
        use crate::{Agc, ChannelPick, Downmixer48To16, Level, NeuralVad, VadConfig};
        use crate::virtual_room::{VirtualAcousticRoom, VirtualRoomProfile};

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let wake = crate::Clip::from_wav(&root.join("../quack/assets/system-cues/wake.wav")).unwrap();
        let mut chime = Vec::new();
        Downmixer48To16::new().push_interleaved(&wake.samples, 1, &mut chime);
        let (speech, rate) = crate::wav::read_mono(&root.join("../quack/fixtures/e2e-okay-alfred-what-time.wav"), ChannelPick::Average).unwrap();
        assert_eq!(rate, CAPTURE_RATE);
        // The real-speech fixture starts with several seconds of room tone.
        let speech: Vec<i16> = speech.chunks_exact(320)
            .skip_while(|frame| Level::of(frame).rms_dbfs < -35.0)
            .take(175).flatten().copied().collect();
        assert_eq!(speech.len(), 175 * 320);
        let mut room = VirtualAcousticRoom::new(VirtualRoomProfile::thinksmart_75pct());
        let delay = Some(room.profile().delay_ms as u16);
        let mut aec = Aec3::new(rate).unwrap();
        let mut agc = Agc::new(rate).unwrap();
        let mut vad = NeuralVad::new(VadConfig::for_speaking_barge_in());
        for frame in chime.chunks(320) {
            let mut far = [0; 320];
            far[..frame.len()].copy_from_slice(frame);
            let mut mic = room.process_frame(&far, &[]);
            aec.process_frame(&far, &mut mic, delay).unwrap();
            agc.process(&mut mic).unwrap();
        }
        let mut bypassed = true;
        for (i, near) in speech.chunks_exact(320).cycle().take(175).enumerate() {
            let far = [0; 320];
            let raw = room.process_frame(&far, near);
            let mut mic = raw.clone();
            aec.process_frame(&far, &mut mic, delay).unwrap();
            if i >= 23 {
                bypassed &= mic == raw;
            }
            agc.process(&mut mic).unwrap();
        }
        let mut false_barge = false;
        let mut residual = Vec::new();
        // Match the roughly -16 dBFS first-reply recording in the closed-loop replay.
        let gain = 10.0_f32.powf((-16.0 - Level::of(&speech).rms_dbfs) / 20.0);
        let playback: Vec<_> = speech.iter().map(|&s| (f32::from(s) * gain).round() as i16).collect();
        for (i, far) in playback.chunks_exact(320).take(100).enumerate() {
            let mut mic = room.process_frame(far, &[]);
            aec.process_frame(far, &mut mic, delay).unwrap();
            if i >= 50 {
                residual.extend_from_slice(&mic);
            }
            agc.process(&mut mic).unwrap();
            let update = vad.feed(&mic);
            false_barge |= i >= 18 && update.barge_in_triggered;
        }
        let dbfs = Level::of(&residual).rms_dbfs;
        eprintln!("near end bypassed={bypassed}, false barge={false_barge}, residual={dbfs:.2} dBFS");
        assert!(bypassed && !false_barge && dbfs < -48.0,
            "near end bypassed={bypassed}, false barge={false_barge}, residual={dbfs:.2} dBFS");
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn cold_wake_chime_does_not_poison_aec3_delay_or_leak_echo() {
        use crate::vad::{NeuralVad, VadConfig};
        use crate::virtual_room::{
            Downmixer48To16, VirtualAcousticRoom, VirtualRoomProfile, synth_speech_band_16k,
        };

        let real_wake = {
            let clip = crate::Clip::from_wav(std::path::Path::new(
                concat!(env!("CARGO_MANIFEST_DIR"), "/../quack/assets/system-cues/wake.wav")
            )).unwrap();
            let mut dm = Downmixer48To16::new();
            let mut out = Vec::new();
            dm.push_interleaved(&clip.samples, 1, &mut out);
            out
        };
        let zero_far = vec![0i16; 320];
        let speech = synth_speech_band_16k(CAPTURE_RATE as usize * 2 + 8_000, 0xCAFE_1234, 0.55);
        let mut room = VirtualAcousticRoom::new(VirtualRoomProfile::thinksmart_75pct());
        let mut aec = Aec3::new(CAPTURE_RATE).unwrap();
        let mut agc = Agc::new(CAPTURE_RATE).unwrap();
        let mut vad = NeuralVad::new(VadConfig::for_speaking_barge_in());

        // 1. Cold boot wake chime (`cues::wake`, 220 ms pure-tone 660 -> 880 Hz) + 1.5 s silence.
        for chunk in real_wake.chunks(320) {
            let mut pad = chunk.to_vec();
            pad.resize(320, 0);
            let mut mic = room.process_frame(&pad, &[]);
            aec.process_frame(&pad, &mut mic, Some(40)).unwrap();
            agc.process(&mut mic).unwrap();
        }
        for _ in 0..75 {
            let mut mic = room.process_frame(&zero_far, &[]);
            aec.process_frame(&zero_far, &mut mic, Some(40)).unwrap();
            agc.process(&mut mic).unwrap();
        }
        assert!(
            !aec.is_converged(),
            "220 ms wake chime must not mark cold AEC3 converged"
        );

        // 2. Turn 1 broadband speech reply must lock cleanly with zero echo leak or false barge-in.
        let mut leak_frames = 0usize;
        let mut barge_hits = 0usize;
        for (i, chunk) in speech.chunks_exact(320).enumerate() {
            let mut mic = room.process_frame(chunk, &[]);
            aec.process_frame(chunk, &mut mic, Some(40)).unwrap();
            let aec_db = crate::Level::of(&mic).rms_dbfs;
            if aec_db > -35.0 {
                leak_frames += 1;
            }
            agc.process(&mut mic).unwrap();
            let u = vad.feed(&mic);
            if i * 20 >= 350 && u.barge_in_triggered {
                barge_hits += 1;
            }
        }
        assert!(
            aec.is_converged(),
            "2.5 s Turn 1 speech must mark AEC3 permanently converged"
        );
        assert_eq!(leak_frames, 0, "Turn 1 leaked {leak_frames} frames > -35 dBFS after wake chime");
        assert_eq!(barge_hits, 0, "Turn 1 echo triggered {barge_hits} false local barge-ins");

        // 3. Subsequent wake chime on already-converged AEC3 must preserve convergence with 0 leaks.
        for chunk in real_wake.chunks(320) {
            let mut pad = chunk.to_vec();
            pad.resize(320, 0);
            let mut mic = room.process_frame(&pad, &[]);
            aec.process_frame(&pad, &mut mic, Some(40)).unwrap();
            agc.process(&mut mic).unwrap();
        }
        for _ in 0..75 {
            let mut mic = room.process_frame(&zero_far, &[]);
            aec.process_frame(&zero_far, &mut mic, Some(40)).unwrap();
            agc.process(&mut mic).unwrap();
        }
        assert!(aec.is_converged(), "warm AEC3 must stay converged across later wake chimes");
        vad.reset();
        let mut turn2_leaks = 0usize;
        let mut turn2_hits = 0usize;
        for (i, chunk) in speech.chunks_exact(320).enumerate() {
            let mut mic = room.process_frame(chunk, &[]);
            aec.process_frame(chunk, &mut mic, Some(40)).unwrap();
            if crate::Level::of(&mic).rms_dbfs > -35.0 {
                turn2_leaks += 1;
            }
            agc.process(&mut mic).unwrap();
            let u = vad.feed(&mic);
            if i * 20 >= 350 && u.barge_in_triggered {
                turn2_hits += 1;
            }
        }
        assert_eq!(turn2_leaks, 0, "Turn 2 leaked {turn2_leaks} frames > -35 dBFS after warm chime");
        assert_eq!(turn2_hits, 0, "Turn 2 echo triggered {turn2_hits} false local barge-ins");
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn agc2_preconditioned_quiet_talker_caps_idle_floor_lift_without_pumping() {
        use crate::virtual_room::synth_speech_band_16k;

        // Precondition AGC2 with 12 s of quiet (-42 dBFS) talker so adaptive digital gain
        // actually ramps up to its full ceiling (`max_gain_db: 10.0`), then measure the idle
        // room floor on -56 dBFS noise. At `max_gain_db = 14.0`, the ramped gain lifts idle
        // noise above -43 dBFS; at `10.0 dB`, idle stays <= -44 dBFS while far-field speech
        // still receives +10 dB lift.
        let mut agc = Agc::new(CAPTURE_RATE).unwrap();
        let quiet_talker = synth_speech_band_16k(CAPTURE_RATE as usize * 12, 0x2026_1230, 0.018);
        for chunk in quiet_talker.chunks_exact(320) {
            let mut frame = chunk.to_vec();
            agc.process(&mut frame).unwrap();
        }
        let mut lcg: u64 = 0x2026_1230_cafe_0001;
        let mut idle_rms_sum = 0.0f64;
        let mut idle_frames = 0usize;
        for i in 0..50 {
            let mut frame: Vec<i16> = (0..320)
                .map(|_| {
                    lcg = lcg.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    let u = (((lcg >> 40) as f32) / ((1u64 << 24) as f32)) * 2.0 - 1.0;
                    (u * 90.0).round() as i16 // ~ -56 dBFS
                })
                .collect();
            agc.process(&mut frame).unwrap();
            if i >= 5 && i < 30 {
                idle_rms_sum += crate::Level::of(&frame).rms_dbfs as f64;
                idle_frames += 1;
            }
        }
        let idle_mean = (idle_rms_sum / idle_frames as f64) as f32;
        assert!(
            idle_mean <= -44.0,
            "preconditioned AGC2 (`max_gain_db=10.0`) must keep -56 dBFS idle floor <= -44 dBFS (14 dB ceiling pumps to ~-42 dBFS), got {idle_mean:.1} dBFS"
        );
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn warm_wake_chime_preserves_near_end_speech_within_6db() {
        use crate::virtual_room::{
            Downmixer48To16, VirtualAcousticRoom, VirtualRoomProfile, synth_speech_band_16k,
        };

        let real_wake = {
            let clip = crate::Clip::from_wav(std::path::Path::new(
                concat!(env!("CARGO_MANIFEST_DIR"), "/../quack/assets/system-cues/wake.wav")
            )).unwrap();
            let mut dm = Downmixer48To16::new();
            let mut out = Vec::new();
            dm.push_interleaved(&clip.samples, 1, &mut out);
            out
        };
        let warmup_far = synth_speech_band_16k(CAPTURE_RATE as usize * 3, 0xCAFE_5555, 0.55);
        let near_speech = synth_speech_band_16k(real_wake.len() + 320, 0xB00B_1234, 0.14);
        let mut room = VirtualAcousticRoom::new(VirtualRoomProfile::thinksmart_75pct());
        let mut aec = Aec3::new(CAPTURE_RATE).unwrap();

        // Warm AEC3 up first with broadband playback.
        for chunk in warmup_far.chunks_exact(320) {
            let mut mic = room.process_frame(chunk, &[]);
            aec.process_frame(chunk, &mut mic, Some(40)).unwrap();
        }
        assert!(aec.is_converged(), "AEC3 must be converged before testing warm chime");

        // Now speak concurrently with wake.wav on warm AEC3: output must preserve near speech
        // within [-6.0, +3.5] dB (two-sided, rejecting uncancelled chime echo) AND maintain high
        // waveform correlation (r >= 0.70, rejecting frame-muting or echo-dominated output).
        let mut near_all = Vec::with_capacity(real_wake.len());
        let mut out_all = Vec::with_capacity(real_wake.len());
        for (i, chunk) in real_wake.chunks(320).enumerate() {
            let mut far = chunk.to_vec();
            far.resize(320, 0);
            let near = &near_speech[i * 320..(i + 1) * 320];
            let mut mic = room.process_frame(&far, near);
            aec.process_frame(&far, &mut mic, Some(40)).unwrap();
            near_all.extend(near.iter().map(|&s| s as f64));
            out_all.extend(mic.iter().map(|&s| s as f64));
        }
        let in_sq: f64 = near_all.iter().map(|&x| x * x).sum();
        let out_sq: f64 = out_all.iter().map(|&x| x * x).sum();
        let gain_db = 10.0 * (out_sq.max(1.0) / in_sq.max(1.0)).log10();
        assert!(
            (-6.0..=3.5).contains(&gain_db),
            "warm wake chime output gain must stay in [-6.0, +3.5] dB relative to near speech (got {gain_db:+.2} dB)"
        );
        // Normalized cross-correlation across small AEC3 framing lag (0..=160 samples).
        let mut best_corr = 0.0f64;
        for lag in 0..=160usize {
            let n = near_all.len().saturating_sub(lag);
            if n < 320 {
                continue;
            }
            let (mut num, mut a2, mut b2) = (0.0f64, 0.0f64, 0.0f64);
            for k in 0..n {
                let a = near_all[k];
                let b = out_all[k + lag];
                num += a * b;
                a2 += a * a;
                b2 += b * b;
            }
            let r = num / (a2.sqrt() * b2.sqrt()).max(1e-9);
            if r > best_corr {
                best_corr = r;
            }
        }
        assert!(
            best_corr >= 0.70,
            "warm wake chime AEC3 output must correlate strongly with near speech (r={best_corr:.3} < 0.70)"
        );
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn warm_thinking_chime_rejects_echo_and_preserves_stop() {
        use crate::virtual_room::{
            Downmixer48To16, VirtualRoomProfile, double_talk_correlation_and_retention, erle_db,
            synth_speech_band_16k,
        };
        use crate::{ChannelPick, Clip, FRAME_SAMPLES, Level};

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../quack");
        let cue = Clip::from_wav(&root.join("assets/system-cues/thinking.wav")).unwrap();
        let (stop, rate) =
            crate::wav::read_mono(&root.join("fixtures/e2e-stop-en.wav"), ChannelPick::Average)
                .unwrap();
        assert_eq!(rate, CAPTURE_RATE);
        let second = rate as usize;
        // Warm AEC3 with a reply, then replay both pulses of the thinking cue after a
        // quiet gap. Only the repeat four seconds later overlaps the spoken command.
        let mut far = synth_speech_band_16k(3 * second, 0xCAFE_5555, 0.55);
        let first = far.len() + 3 * second / 2;
        let repeat = first + 4 * second;
        for at in [first, repeat] {
            far.resize(at, 0);
            Downmixer48To16::new().push_interleaved(&cue.samples, 1, &mut far);
        }
        let window = second / 2; // Include the delayed echo and speech tail.
        far.resize(repeat + window, 0);
        let onset = stop.iter().position(|s| s.unsigned_abs() > 500).unwrap();
        let start = onset.saturating_sub(FRAME_SAMPLES);
        let mut near = vec![0; repeat];
        near.extend(stop[start..start + window].iter().map(|s| s / 2));
        let (raw, out, _) = run_virtual_room_aec3(
            VirtualRoomProfile::thinksmart_75pct(),
            &far,
            &near,
            Some(40),
            false,
        );

        let echo = &out[first..first + window];
        let erle = erle_db(&raw[first..first + window], echo);
        let residual = Level::of(echo).rms_dbfs;
        let (corr, retention) =
            double_talk_correlation_and_retention(&near[repeat..], &out[repeat..]);
        eprintln!(
            "thinking cue ERLE={erle:.1} dB, residual={residual:.1} dBFS, stop correlation={corr:.3}, retention={retention:.3}"
        );
        assert!(
            erle >= 10.0 && residual < -45.0,
            "thinking cue leaked into the mic"
        );
        assert!(
            corr >= 0.70 && retention >= 0.50,
            "thinking cue masked the spoken stop"
        );
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn cold_aec3_breath_gate_suppresses_turn1_without_losing_double_talk() {
        use crate::virtual_room::{
            VirtualAcousticRoom, VirtualRoomProfile, synth_speech_band_16k,
        };
        use crate::{NeuralVad, VadConfig};

        // 360 ms of -48 dBFS leading TTS breath noise followed by 2.4 s of broadband speech.
        let mut turn1 = vec![0i16; 360 * 16];
        let mut lcg: u32 = 0xCAFE_BABE;
        for s in &mut turn1 {
            lcg = lcg.wrapping_mul(1664525).wrapping_add(1013904223);
            *s = ((lcg >> 16) as i16) / 140; // ~ -48 dBFS breath
        }
        turn1.extend_from_slice(&synth_speech_band_16k(2400 * 16, 0xFACE_0101, 0.55));

        let mut room = VirtualAcousticRoom::new(VirtualRoomProfile::thinksmart_75pct());
        let mut aec = Aec3::new(CAPTURE_RATE).unwrap();
        let mut agc = Agc::new(CAPTURE_RATE).unwrap();
        let mut vad = NeuralVad::new(VadConfig::for_speaking_barge_in());
        let mut leak_frames = 0usize;
        let mut false_barge_hits = 0usize;

        for (i, chunk) in turn1.chunks_exact(320).enumerate() {
            let mut mic = room.process_frame(chunk, &[]);
            aec.process_frame(chunk, &mut mic, Some(40)).unwrap();
            if crate::Level::of(&mic).rms_dbfs > -35.0 {
                leak_frames += 1;
            }
            agc.process(&mut mic).unwrap();
            if i * 20 >= 350 && vad.feed(&mic).barge_in_triggered {
                false_barge_hits += 1;
            }
        }
        assert_eq!(
            leak_frames, 0,
            "cold Turn 1 with leading -48 dBFS breath leaked {leak_frames} frames > -35 dBFS"
        );
        assert_eq!(
            false_barge_hits, 0,
            "cold Turn 1 echo triggered {false_barge_hits} false barge-ins"
        );

        // Double-talk speech at SER = 0 dB after convergence must still pass cleanly.
        let near_speech = synth_speech_band_16k(1200 * 16, 0xBEEF_0202, 0.45);
        let far_speech = synth_speech_band_16k(1200 * 16, 0xCAFE_0303, 0.55);
        let mut dt_max_db = -120.0f32;
        for (f, n) in far_speech.chunks_exact(320).zip(near_speech.chunks_exact(320)) {
            let mut mic = room.process_frame(f, n);
            aec.process_frame(f, &mut mic, Some(40)).unwrap();
            dt_max_db = dt_max_db.max(crate::Level::of(&mic).rms_dbfs);
        }
        assert!(
            dt_max_db > -25.0,
            "double-talk speech must remain strong after AEC3 (got {dt_max_db:.1} dBFS)"
        );
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    fn synth_pink_noise_16k(len: usize, seed: u32, target_rms_dbfs: f32) -> Vec<i16> {
        // Paul Kellet's pink noise filter (deterministic LCG white -> 1/f room noise).
        let mut lcg = seed;
        let (mut b0, mut b1, mut b2, mut b3, mut b4, mut b5, mut b6) =
            (0.0f64, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        let mut raw = Vec::with_capacity(len);
        for _ in 0..len {
            lcg = lcg.wrapping_mul(1664525).wrapping_add(1013904223);
            let white = (((lcg >> 16) as i16) as f64) / 32768.0;
            b0 = 0.99886 * b0 + white * 0.0555179;
            b1 = 0.99332 * b1 + white * 0.0750759;
            b2 = 0.96900 * b2 + white * 0.1538520;
            b3 = 0.86650 * b3 + white * 0.3104856;
            b4 = 0.55000 * b4 + white * 0.5329522;
            b5 = -0.7616 * b5 - white * 0.0168980;
            let pink = b0 + b1 + b2 + b3 + b4 + b5 + b6 + white * 0.5362;
            b6 = white * 0.115926;
            raw.push(pink);
        }
        let rms = (raw.iter().map(|&x| x * x).sum::<f64>() / raw.len().max(1) as f64).sqrt();
        let target_lin = 10.0f64.powf(target_rms_dbfs as f64 / 20.0) * 32768.0;
        let scale = if rms > 1e-9 { target_lin / rms } else { 0.0 };
        raw.into_iter()
            .map(|x| (x * scale).round().clamp(-32768.0, 32767.0) as i16)
            .collect()
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    fn synth_white_noise_16k(len: usize, seed: u32, target_rms_dbfs: f32) -> Vec<i16> {
        let mut lcg = seed;
        let mut raw = Vec::with_capacity(len);
        for _ in 0..len {
            lcg = lcg.wrapping_mul(1664525).wrapping_add(1013904223);
            raw.push((((lcg >> 16) as i16) as f64) / 32768.0);
        }
        let rms = (raw.iter().map(|&x| x * x).sum::<f64>() / raw.len().max(1) as f64).sqrt();
        let target_lin = 10.0f64.powf(target_rms_dbfs as f64 / 20.0) * 32768.0;
        let scale = if rms > 1e-9 { target_lin / rms } else { 0.0 };
        raw.into_iter()
            .map(|x| (x * scale).round().clamp(-32768.0, 32767.0) as i16)
            .collect()
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    fn load_active_speech_fixture(target_rms_dbfs: f32, num_frames_20ms: usize) -> Vec<i16> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let (raw, rate) = crate::wav::read_mono(
            &root.join("../quack/fixtures/e2e-okay-alfred-what-time.wav"),
            crate::ChannelPick::Average,
        )
        .unwrap();
        assert_eq!(rate, CAPTURE_RATE);
        // Keep active voiced speech frames (dropping long multi-second silences inside the
        // E2E fixture) and cycle to the requested duration so tail measurements cover speech.
        let phrase: Vec<&[i16]> = raw
            .chunks_exact(320)
            .filter(|f| crate::Level::of(f).rms_dbfs >= -35.0)
            .collect();
        assert!(!phrase.is_empty(), "fixture must contain active speech frames");
        let active: Vec<i16> = phrase
            .iter()
            .cycle()
            .take(num_frames_20ms)
            .flat_map(|f| f.iter().copied())
            .collect();
        let cur_db = crate::Level::of(&active).rms_dbfs;
        let gain = 10.0f32.powf((target_rms_dbfs - cur_db) / 20.0);
        active
            .into_iter()
            .map(|s| ((s as f32) * gain).round().clamp(-32768.0, 32767.0) as i16)
            .collect()
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn agc_close_speech_at_minus_10_dbfs_never_clips_or_distorts() {
        // 1. Real close-desk speech at -10 dBFS RMS (modeling +31 dB ThinkSmart DMIC capture).
        // Peak-limited to -3 dBFS input so the source itself is clean and unclipped.
        let raw_speech = load_active_speech_fixture(-10.0, 100); // 2.0 s
        let max_in = raw_speech.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        // Normalize gently if any single speech peak is already near full scale.
        let scale = if max_in > 23_000 {
            23_000.0 / max_in as f32
        } else {
            1.0
        };
        let input: Vec<i16> = raw_speech
            .iter()
            .map(|&s| ((s as f32) * scale).round() as i16)
            .collect();
        let in_db = crate::Level::of(&input).rms_dbfs;

        let mut agc = Agc::new(CAPTURE_RATE).unwrap();
        let mut output = input.clone();
        for chunk in output.chunks_exact_mut(320) {
            agc.process(chunk).unwrap();
        }
        let max_abs = output.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        let clipped = output.iter().filter(|&&s| s.unsigned_abs() >= 32_000).count();
        let out_db = crate::Level::of(&output).rms_dbfs;

        // 2. Pure 1 kHz sine at -10 dBFS RMS to quantify harmonic distortion (THD) on onset.
        let mut agc_tone = Agc::new(CAPTURE_RATE).unwrap();
        let tone_len = CAPTURE_RATE as usize; // 1.0 s
        let amp = 10.0f64.powf(-10.0 / 20.0) * 32768.0 * std::f64::consts::SQRT_2;
        let mut tone: Vec<i16> = (0..tone_len)
            .map(|i| {
                let t = i as f64 / CAPTURE_RATE as f64;
                (amp * (2.0 * std::f64::consts::PI * 1000.0 * t).sin()).round() as i16
            })
            .collect();
        for chunk in tone.chunks_exact_mut(320) {
            agc_tone.process(chunk).unwrap();
        }
        let tone_max_abs = tone.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        // Compute fundamental (1 kHz) vs residual energy over 100..500 ms (exact integer cycles).
        let seg = &tone[1600..8000];
        let n = seg.len() as f64;
        let mut re = 0.0f64;
        let mut im = 0.0f64;
        let mut total_e = 0.0f64;
        for (k, &s) in seg.iter().enumerate() {
            let x = s as f64;
            let phase = 2.0 * std::f64::consts::PI * 1000.0 * (k as f64) / CAPTURE_RATE as f64;
            re += x * phase.cos();
            im += x * phase.sin();
            total_e += x * x;
        }
        let fund_e = 2.0 * (re * re + im * im) / n;
        let dist_e = (total_e - fund_e).max(0.0);
        let thd_pct = 100.0 * (dist_e / fund_e.max(1.0)).sqrt();

        eprintln!(
            "AGC close speech: in={in_db:.2} dBFS -> out={out_db:.2} dBFS, max_abs={max_abs}, \
             clipped={clipped}; 1kHz -10 dBFS tone: max_abs={tone_max_abs}, THD={thd_pct:.2}%"
        );

        assert!(
            max_abs < 32_000 && clipped == 0,
            "close -10 dBFS speech must never clip through Agc (max_abs={max_abs}, clipped={clipped})"
        );
        assert!(
            tone_max_abs < 32_000,
            "-10 dBFS tone must never clip through Agc (tone_max_abs={tone_max_abs})"
        );
        assert!(
            thd_pct < 5.0,
            "-10 dBFS tone THD must remain low (<5%), got {thd_pct:.2}%"
        );
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn agc_keeps_minus_40_dbfs_room_noise_quiet_while_lifting_minus_26_dbfs_far_field_speech() {
        use crate::{NeuralVad, VadConfig};

        // A. 3 seconds of steady -40 dBFS pink room noise (modeling +31 dB TX1=115 office floor).
        let pink = synth_pink_noise_16k(CAPTURE_RATE as usize * 3, 0x1010_2020, -40.0);
        let mut agc_pink = Agc::new(CAPTURE_RATE).unwrap();
        let mut vad_pink = NeuralVad::new(VadConfig::default());
        let mut pink_out = pink.clone();
        let mut pink_confirm_hits = 0usize;
        let mut pink_max_sustained = 0u32;
        for chunk in pink_out.chunks_exact_mut(320) {
            agc_pink.process(chunk).unwrap();
            let u = vad_pink.feed(chunk);
            pink_max_sustained = pink_max_sustained.max(u.sustained_speech_ms);
            if u.followup_speech_triggered || u.sustained_speech_ms >= 260 {
                pink_confirm_hits += 1;
            }
        }
        let pink_out_db = crate::Level::of(&pink_out).rms_dbfs;

        // B. 3 seconds of steady -40 dBFS white room noise.
        let white = synth_white_noise_16k(CAPTURE_RATE as usize * 3, 0x3030_4040, -40.0);
        let mut agc_white = Agc::new(CAPTURE_RATE).unwrap();
        let mut vad_white = NeuralVad::new(VadConfig::default());
        let mut white_out = white.clone();
        let mut white_confirm_hits = 0usize;
        for chunk in white_out.chunks_exact_mut(320) {
            agc_white.process(chunk).unwrap();
            let u = vad_white.feed(chunk);
            if u.followup_speech_triggered || u.sustained_speech_ms >= 260 {
                white_confirm_hits += 1;
            }
        }
        let white_out_db = crate::Level::of(&white_out).rms_dbfs;

        // C. Far-field -26 dBFS real human speech (with a realistic 300 ms quiet-room lead-in
        //    at -48 dBFS + 3.0 s of speech) lifts cleanly and confirms earshot VAD, followed
        //    immediately by 3 s of -40 dBFS pink room noise (post-turn follow-up window).
        let far_speech = load_active_speech_fixture(-26.0, 150); // 3.0 s
        let far_in_db = crate::Level::of(&far_speech).rms_dbfs;
        let mut agc_far = Agc::new(CAPTURE_RATE).unwrap();
        let mut vad_far = NeuralVad::new(VadConfig::default());
        let mut lead_in = synth_pink_noise_16k(CAPTURE_RATE as usize * 3 / 10, 0x4242_0001, -48.0);
        for chunk in lead_in.chunks_exact_mut(320) {
            agc_far.process(chunk).unwrap();
        }
        let mut far_out = far_speech.clone();
        let mut far_confirmed = false;
        for chunk in far_out.chunks_exact_mut(320) {
            agc_far.process(chunk).unwrap();
            let u = vad_far.feed(chunk);
            if u.followup_speech_triggered || u.sustained_speech_ms >= 260 {
                far_confirmed = true;
            }
        }
        // Measure lifted level over the final 1.0 s once adaptive gain has ramped in.
        let tail_start = far_speech.len() - CAPTURE_RATE as usize;
        let far_tail_in_db = crate::Level::of(&far_speech[tail_start..]).rms_dbfs;
        let far_tail_out_db = crate::Level::of(&far_out[tail_start..]).rms_dbfs;

        // Also verify far-field -26 dBFS speech mixed with realistic -40 dBFS office noise floor
        // lifts cleanly without pushing room noise above -33 dBFS.
        let mut agc_noisy_far = Agc::new(CAPTURE_RATE).unwrap();
        let mut vad_noisy_far = NeuralVad::new(VadConfig::default());
        let mut office_lead = synth_pink_noise_16k(CAPTURE_RATE as usize, 0x4242_0002, -40.0);
        for chunk in office_lead.chunks_exact_mut(320) {
            agc_noisy_far.process(chunk).unwrap();
            let u = vad_noisy_far.feed(chunk);
            assert!(
                !u.followup_speech_triggered && u.sustained_speech_ms < 260,
                "office -40 dBFS lead-in must not false-trigger VAD"
            );
        }
        let office_bed = synth_pink_noise_16k(far_speech.len(), 0x4242_0003, -40.0);
        let mut noisy_far: Vec<i16> = far_speech
            .iter()
            .zip(office_bed.iter())
            .map(|(&s, &n)| (s as i32 + n as i32).clamp(-32768, 32767) as i16)
            .collect();
        let mut noisy_far_confirmed = false;
        for chunk in noisy_far.chunks_exact_mut(320) {
            agc_noisy_far.process(chunk).unwrap();
            let u = vad_noisy_far.feed(chunk);
            if u.followup_speech_triggered || u.sustained_speech_ms >= 260 {
                noisy_far_confirmed = true;
            }
        }
        let noisy_far_tail_db = crate::Level::of(&noisy_far[tail_start..]).rms_dbfs;

        // Now transition directly into 3 s of -40 dBFS pink room noise on the SAME warm Agc!
        vad_noisy_far.reset();
        let mut post_noise = synth_pink_noise_16k(CAPTURE_RATE as usize * 3, 0x5050_6060, -40.0);
        let mut post_confirm_hits = 0usize;
        for chunk in post_noise.chunks_exact_mut(320) {
            agc_noisy_far.process(chunk).unwrap();
            let u = vad_noisy_far.feed(chunk);
            if u.followup_speech_triggered || u.sustained_speech_ms >= 260 {
                post_confirm_hits += 1;
            }
        }
        let post_noise_db = crate::Level::of(&post_noise).rms_dbfs;

        eprintln!(
            "AGC room noise & far-field: pink(-40)->{pink_out_db:.2} dBFS (hits={pink_confirm_hits}, max_ms={pink_max_sustained}), \
             white(-40)->{white_out_db:.2} dBFS (hits={white_confirm_hits}), \
             far_speech_quiet_room({far_in_db:.2}, tail {far_tail_in_db:.2}->{far_tail_out_db:.2} dBFS, confirmed={far_confirmed}), \
             far_speech_in_-40_room(tail {noisy_far_tail_db:.2} dBFS, confirmed={noisy_far_confirmed}), \
             post_speech_pink(-40)->{post_noise_db:.2} dBFS (hits={post_confirm_hits})"
        );

        assert!(
            pink_out_db <= -33.0,
            "-40 dBFS pink room noise must stay <= -33.0 dBFS after Agc, got {pink_out_db:.2} dBFS"
        );
        assert_eq!(
            pink_confirm_hits, 0,
            "-40 dBFS pink room noise triggered {pink_confirm_hits} false VAD speech confirmations"
        );
        assert!(
            white_out_db <= -33.0,
            "-40 dBFS white room noise must stay <= -33.0 dBFS after Agc, got {white_out_db:.2} dBFS"
        );
        assert_eq!(
            white_confirm_hits, 0,
            "-40 dBFS white room noise triggered {white_confirm_hits} false VAD speech confirmations"
        );
        assert!(
            far_confirmed && noisy_far_confirmed,
            "-26 dBFS far-field human speech must confirm earshot VAD after Agc (quiet={far_confirmed}, noisy={noisy_far_confirmed})"
        );
        assert!(
            far_tail_out_db >= far_tail_in_db + 4.0 && far_tail_out_db <= -10.0,
            "-26 dBFS far-field speech should lift cleanly (+>=4 dB, <=-10 dBFS), got {far_tail_in_db:.2} -> {far_tail_out_db:.2} dBFS"
        );
        assert!(
            noisy_far_tail_db >= far_tail_in_db + 2.0,
            "-26 dBFS far-field speech in -40 dBFS room should still lift cleanly (+>=2.0 dB), got {far_tail_in_db:.2} -> {noisy_far_tail_db:.2} dBFS"
        );
        assert!(
            post_noise_db <= -33.0 && post_confirm_hits == 0,
            "post-speech -40 dBFS pink room noise must stay <= -33 dBFS with 0 false VAD confirmations, got {post_noise_db:.2} dBFS (hits={post_confirm_hits})"
        );
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn cold_turn1_dominant_nearend_echo_leak_is_suppressed_without_blocking_double_talk() {
        use crate::virtual_room::{VirtualAcousticRoom, VirtualRoomProfile};
        use crate::{ChannelPick, Level, NeuralVad, VadConfig};

        // Construct a Turn-1-shaped real-speech playback clip with a brief inter-word dip
        // (`140 ms` loud speech -> `60 ms` pause -> `750 ms` loud speech at `-13 dBFS`), matching
        // the exact prosody that triggers WebRTC AEC3's initial-phase DominantNearendDetector
        // false-positive around `t = 660 ms` on a dead-cold filter.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let (raw_speech, rate) = crate::wav::read_mono(
            &root.join("../quack/fixtures/e2e-okay-alfred-what-time.wav"),
            ChannelPick::Average,
        )
        .unwrap();
        assert_eq!(rate, CAPTURE_RATE);
        let active: Vec<i16> = raw_speech
            .chunks_exact(320)
            .skip_while(|f| Level::of(f).rms_dbfs < -35.0)
            .take(80)
            .flatten()
            .copied()
            .collect();
        let active_db = Level::of(&active).rms_dbfs;
        let scale = 10.0f32.powf((-13.0 - active_db) / 20.0);
        let scaled: Vec<i16> = active
            .iter()
            .map(|&s| (f32::from(s) * scale).round().clamp(-32768.0, 32767.0) as i16)
            .collect();

        let mut turn1_far = vec![0i16; 100 * 16]; // 100 ms lead-in
        turn1_far.extend_from_slice(&scaled[..140 * 16]);
        turn1_far.extend_from_slice(&vec![0i16; 60 * 16]);
        turn1_far.extend_from_slice(&scaled[200 * 16..950 * 16]);
        turn1_far.extend_from_slice(&vec![0i16; 150 * 16]);

        // 1. Pure cold Turn-1 echo must NOT trigger local speaking barge-in.
        let mut room = VirtualAcousticRoom::new(VirtualRoomProfile::thinksmart_75pct());
        let delay = Some(room.profile().delay_ms as u16);
        let mut aec = Aec3::new(CAPTURE_RATE).unwrap();
        let mut agc = Agc::new(CAPTURE_RATE).unwrap();
        let mut vad = NeuralVad::new(VadConfig::for_speaking_barge_in());
        let mut false_barge_hits = 0usize;
        for (i, chunk) in turn1_far.chunks_exact(320).enumerate() {
            let mut mic = room.process_frame(chunk, &[]);
            aec.process_frame(chunk, &mut mic, delay).unwrap();
            agc.process(&mut mic).unwrap();
            if i * 20 >= 350 && vad.feed(&mic).barge_in_triggered {
                false_barge_hits += 1;
            }
        }
        assert_eq!(
            false_barge_hits, 0,
            "cold Turn-1 echo leak triggered {false_barge_hits} false speaking barge-ins"
        );

        // 2. Uncorrelated human double-talk speech at -20 dBFS during active playback must still
        //    pass cleanly through cold AEC3 + AGC2 and trigger local speaking barge-in.
        let mut room_dt = VirtualAcousticRoom::new(VirtualRoomProfile::thinksmart_75pct());
        let mut aec_dt = Aec3::new(CAPTURE_RATE).unwrap();
        let mut agc_dt = Agc::new(CAPTURE_RATE).unwrap();
        let mut vad_dt = NeuralVad::new(VadConfig::for_speaking_barge_in());
        // Extract active speech frames (> -32 dBFS) in reverse order so they are completely
        // uncorrelated with `turn1_far` and span >= 600 ms of continuous human voice.
        let active_near_frames: Vec<[i16; 320]> = raw_speech
            .chunks_exact(320)
            .filter(|f| Level::of(f).rms_dbfs > -32.0)
            .map(|f| {
                let mut arr = [0i16; 320];
                arr.copy_from_slice(f);
                arr
            })
            .collect();
        let near_raw: Vec<i16> = active_near_frames
            .iter()
            .rev()
            .cycle()
            .take(50) // 1.0 s continuous active human voice
            .flatten()
            .copied()
            .collect();
        let near_scale = 10.0f32.powf((-18.0 - Level::of(&near_raw).rms_dbfs) / 20.0);
        let near_speech: Vec<i16> = near_raw
            .iter()
            .map(|&s| (f32::from(s) * near_scale).round().clamp(-32768.0, 32767.0) as i16)
            .collect();
        let mut long_far = turn1_far.clone();
        long_far.extend_from_slice(&scaled[..600 * 16]);
        let mut dt_barge_triggered = false;
        let mut dt_max_sustained = 0u32;
        for (i, chunk) in long_far.chunks_exact(320).enumerate() {
            let t_ms = i * 20;
            let near_slice = if t_ms >= 500 {
                let off = (t_ms - 500) * 16;
                if off + 320 <= near_speech.len() {
                    &near_speech[off..off + 320]
                } else {
                    &[]
                }
            } else {
                &[]
            };
            let mut mic = room_dt.process_frame(chunk, near_slice);
            aec_dt.process_frame(chunk, &mut mic, delay).unwrap();
            agc_dt.process(&mut mic).unwrap();
            if t_ms >= 350 {
                let u = vad_dt.feed(&mic);
                dt_max_sustained = dt_max_sustained.max(u.sustained_speech_ms);
                if u.barge_in_triggered {
                    dt_barge_triggered = true;
                }
            }
        }
        assert!(
            dt_barge_triggered,
            "cold-phase echo-leak guard must preserve genuine human double-talk barge-in (max_sustained={dt_max_sustained}ms)"
        );
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn ab_benchmark_noise_suppression_low_vs_none() {
        use crate::virtual_room::{
            VirtualAcousticRoom, VirtualRoomProfile, double_talk_correlation_and_retention,
            erle_db, synth_speech_band_16k,
        };
        use crate::{ChannelPick, Level, NeuralVad, VadConfig};

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let (raw_speech, rate) = crate::wav::read_mono(
            &root.join("../quack/fixtures/e2e-okay-alfred-what-time.wav"),
            ChannelPick::Average,
        )
        .unwrap();
        assert_eq!(rate, CAPTURE_RATE);

        let scale_to = |pcm: &[i16], target_db: f32| -> Vec<i16> {
            let cur = Level::of(pcm).rms_dbfs;
            let gain = 10.0f32.powf((target_db - cur) / 20.0);
            pcm.iter()
                .map(|&s| (f32::from(s) * gain).round().clamp(-32768.0, 32767.0) as i16)
                .collect()
        };

        // Warm-up noise + active real human speech at close (-12 dBFS) and far (-26 dBFS).
        let active_speech = load_active_speech_fixture(-26.0, 125); // 2.5 s active speech
        let close_speech = scale_to(&active_speech, -12.0);
        let far_speech = scale_to(&active_speech, -26.0);
        let quiet_lead = synth_pink_noise_16k(CAPTURE_RATE as usize, 0xAB01_0001, -52.0);
        let kitchen_bed_34 = synth_pink_noise_16k(far_speech.len(), 0xAB01_0002, -34.0);
        let kitchen_lead_34 = synth_pink_noise_16k(CAPTURE_RATE as usize * 3, 0xAB01_0003, -34.0);

        let mut none_dt_corr = 0.0f32;
        let mut none_close_corr = 0.0f32;
        let mut low_dt_corr = 0.0f32;
        let mut low_close_corr = 0.0f32;

        for (label, low_ns) in [("NS=None", false), ("NS=Low", true)] {
            // Metric 1a: Close real human speech (-12 dBFS after 1.0 s quiet room lead-in).
            let mut agc_close = Agc::new_with_noise_suppression(CAPTURE_RATE, low_ns).unwrap();
            let mut vad_close = NeuralVad::new(VadConfig::default());
            let mut lead = quiet_lead.clone();
            for c in lead.chunks_exact_mut(320) {
                agc_close.process(c).unwrap();
                vad_close.feed(c);
            }
            let mut out_close = close_speech.clone();
            let mut close_confirmed_ms = None;
            for (i, c) in out_close.chunks_exact_mut(320).enumerate() {
                agc_close.process(c).unwrap();
                let u = vad_close.feed(c);
                if close_confirmed_ms.is_none() && u.followup_speech_triggered {
                    close_confirmed_ms = Some((i + 1) * 20);
                }
            }
            let close_in_db = Level::of(&close_speech).rms_dbfs;
            let close_out_db = Level::of(&out_close).rms_dbfs;
            let (close_corr, close_ret) =
                double_talk_correlation_and_retention(&close_speech, &out_close);

            // Metric 1b: Far real human speech (-26 dBFS after 1.0 s quiet room lead-in).
            let mut agc_far = Agc::new_with_noise_suppression(CAPTURE_RATE, low_ns).unwrap();
            let mut vad_far = NeuralVad::new(VadConfig::default());
            let mut lead_f = quiet_lead.clone();
            for c in lead_f.chunks_exact_mut(320) {
                agc_far.process(c).unwrap();
                vad_far.feed(c);
            }
            let mut out_far = far_speech.clone();
            let mut far_confirmed_ms = None;
            for (i, c) in out_far.chunks_exact_mut(320).enumerate() {
                agc_far.process(c).unwrap();
                let u = vad_far.feed(c);
                if far_confirmed_ms.is_none() && u.followup_speech_triggered {
                    far_confirmed_ms = Some((i + 1) * 20);
                }
            }
            let tail = out_far.len() - CAPTURE_RATE as usize;
            let far_tail_in_db = Level::of(&far_speech[tail..]).rms_dbfs;
            let far_tail_out_db = Level::of(&out_far[tail..]).rms_dbfs;
            let (far_corr, far_ret) =
                double_talk_correlation_and_retention(&far_speech, &out_far);

            // Metric 2: -34 dBFS kitchen noise alone (3.0 s) + -24 dBFS speech in -34 dBFS kitchen noise.
            let mut agc_noise = Agc::new_with_noise_suppression(CAPTURE_RATE, low_ns).unwrap();
            let mut vad_noise = NeuralVad::new(VadConfig::for_speaking_barge_in());
            let mut noise_out = kitchen_lead_34.clone();
            let mut noise_hits = 0usize;
            let mut noise_max_sust = 0u32;
            for c in noise_out.chunks_exact_mut(320) {
                agc_noise.process(c).unwrap();
                let u = vad_noise.feed(c);
                noise_max_sust = noise_max_sust.max(u.sustained_speech_ms);
                if u.barge_in_triggered || u.followup_speech_triggered {
                    noise_hits += 1;
                }
            }
            let noise_steady_db = Level::of(&noise_out[CAPTURE_RATE as usize..]).rms_dbfs;

            let speech_24 = scale_to(&active_speech, -24.0);
            let mut noisy_speech: Vec<i16> = speech_24
                .iter()
                .zip(kitchen_bed_34.iter())
                .map(|(&s, &n)| (s as i32 + n as i32).clamp(-32768, 32767) as i16)
                .collect();
            let mut sin_confirmed_ms = None;
            let mut sin_barge_ms = None;
            for (i, c) in noisy_speech.chunks_exact_mut(320).enumerate() {
                agc_noise.process(c).unwrap();
                let u = vad_noise.feed(c);
                if sin_barge_ms.is_none() && u.barge_in_triggered {
                    sin_barge_ms = Some((i + 1) * 20);
                }
                if sin_confirmed_ms.is_none() && u.followup_speech_triggered {
                    sin_confirmed_ms = Some((i + 1) * 20);
                }
            }
            let (sin_corr, sin_ret) =
                double_talk_correlation_and_retention(&speech_24, &noisy_speech);
            let sin_tail_db = Level::of(&noisy_speech[tail..]).rms_dbfs;

            // Metric 3a: layer_a2_double_talk (Aec3 -> Agc(NS))
            let total = CAPTURE_RATE as usize * 4 + CAPTURE_RATE as usize / 2;
            let dt_start = (CAPTURE_RATE as usize * 5) / 2;
            let erle_start = (CAPTURE_RATE as usize * 3) / 2;
            let dt_len = total - dt_start;
            let far = synth_speech_band_16k(total, 0xA210, 0.75);
            let profile = VirtualRoomProfile::thinksmart_75pct();
            let echo_only = VirtualAcousticRoom::new(profile.clone()).process_frame(&far, &[]);
            let echo_rms = (echo_only[dt_start..]
                .iter()
                .map(|&s| f64::from(s) * f64::from(s))
                .sum::<f64>()
                / dt_len as f64)
                .sqrt();
            let near_unit = synth_speech_band_16k(dt_len, 0xBEEF_9901, 0.75);
            let near_unit_rms = (near_unit
                .iter()
                .map(|&s| f64::from(s) * f64::from(s))
                .sum::<f64>()
                / dt_len as f64)
                .sqrt()
                .max(1.0);
            let near_scale = echo_rms / near_unit_rms;
            let mut near_all = vec![0i16; total];
            for (dst, &s) in near_all[dt_start..].iter_mut().zip(near_unit.iter()) {
                *dst = (f64::from(s) * near_scale).round().clamp(-32768.0, 32767.0) as i16;
            }
            let mut room = VirtualAcousticRoom::new(profile);
            let mut aec = Aec3::new(CAPTURE_RATE).unwrap();
            let mut agc_dt = Agc::new_with_noise_suppression(CAPTURE_RATE, low_ns).unwrap();
            let mut mic_raw_all = Vec::with_capacity(total);
            let mut post_all = Vec::with_capacity(total);
            for (far_f, near_f) in far.chunks_exact(320).zip(near_all.chunks_exact(320)) {
                let mut mic = room.process_frame(far_f, near_f);
                mic_raw_all.extend_from_slice(&mic);
                aec.process_frame(far_f, &mut mic, Some(40)).unwrap();
                agc_dt.process(&mut mic).unwrap();
                post_all.extend_from_slice(&mic);
            }
            let pre_dt_erle = erle_db(&mic_raw_all[erle_start..dt_start], &post_all[erle_start..dt_start]);
            let (dt_near_corr, dt_near_ret) =
                double_talk_correlation_and_retention(&near_all[dt_start..], &post_all[dt_start..]);
            let (_, dt_echo_ret) =
                double_talk_correlation_and_retention(&echo_only[dt_start..], &post_all[dt_start..]);
            let dt_ser_db = 20.0 * (dt_near_ret.max(1e-5) / dt_echo_ret.abs().max(1e-5)).log10();

            // Metric 3b: real-speech cold Turn-1 double-talk barge-in latency
            let active_turn1: Vec<i16> = raw_speech
                .chunks_exact(320)
                .skip_while(|f| Level::of(f).rms_dbfs < -35.0)
                .take(80)
                .flatten()
                .copied()
                .collect();
            let scaled_t1 = scale_to(&active_turn1, -13.0);
            let mut turn1_far = vec![0i16; 100 * 16];
            turn1_far.extend_from_slice(&scaled_t1[..140 * 16]);
            turn1_far.extend_from_slice(&vec![0i16; 60 * 16]);
            turn1_far.extend_from_slice(&scaled_t1[200 * 16..950 * 16]);
            turn1_far.extend_from_slice(&vec![0i16; 150 * 16]);
            turn1_far.extend_from_slice(&scaled_t1[..600 * 16]);
            let active_near_frames: Vec<[i16; 320]> = raw_speech
                .chunks_exact(320)
                .filter(|f| Level::of(f).rms_dbfs > -32.0)
                .map(|f| {
                    let mut arr = [0i16; 320];
                    arr.copy_from_slice(f);
                    arr
                })
                .collect();
            let near_raw: Vec<i16> = active_near_frames
                .iter()
                .rev()
                .cycle()
                .take(50)
                .flatten()
                .copied()
                .collect();
            let near_speech_dt = scale_to(&near_raw, -18.0);
            let mut room_t1 = VirtualAcousticRoom::new(VirtualRoomProfile::thinksmart_75pct());
            let mut aec_t1 = Aec3::new(CAPTURE_RATE).unwrap();
            let mut agc_t1 = Agc::new_with_noise_suppression(CAPTURE_RATE, low_ns).unwrap();
            let mut vad_t1 = NeuralVad::new(VadConfig::for_speaking_barge_in());
            let mut t1_barge_at = None;
            let mut t1_max_sust = 0u32;
            for (i, chunk) in turn1_far.chunks_exact(320).enumerate() {
                let t_ms = i * 20;
                let near_slice = if t_ms >= 500 {
                    let off = (t_ms - 500) * 16;
                    if off + 320 <= near_speech_dt.len() {
                        &near_speech_dt[off..off + 320]
                    } else {
                        &[]
                    }
                } else {
                    &[]
                };
                let mut mic = room_t1.process_frame(chunk, near_slice);
                aec_t1.process_frame(chunk, &mut mic, Some(40)).unwrap();
                agc_t1.process(&mut mic).unwrap();
                if t_ms >= 350 {
                    let u = vad_t1.feed(&mic);
                    t1_max_sust = t1_max_sust.max(u.sustained_speech_ms);
                    if u.barge_in_triggered && t1_barge_at.is_none() {
                        t1_barge_at = Some(t_ms - 500);
                    }
                }
            }

            if low_ns {
                low_dt_corr = dt_near_corr;
                low_close_corr = close_corr;
            } else {
                none_dt_corr = dt_near_corr;
                none_close_corr = close_corr;
            }

            eprintln!(
                "AB [{label}] | close({close_in_db:.1}->{close_out_db:.1} dBFS, corr={close_corr:.3}, ret={close_ret:.3}, vad={close_confirmed_ms:?}ms) \
                 | far({far_tail_in_db:.1}->{far_tail_out_db:.1} dBFS, corr={far_corr:.3}, ret={far_ret:.3}, vad={far_confirmed_ms:?}ms) \
                 | noise34(out={noise_steady_db:.2} dBFS, hits={noise_hits}, max_sust={noise_max_sust}ms) \
                 | sin24_in_34(tail={sin_tail_db:.2} dBFS, corr={sin_corr:.3}, ret={sin_ret:.3}, barge={sin_barge_ms:?}ms, vad={sin_confirmed_ms:?}ms) \
                 | dt_a2(pre_erle={pre_dt_erle:.2}, near_corr={dt_near_corr:.3}, near_ret={dt_near_ret:.3}, echo_ret={dt_echo_ret:.3}, ser={dt_ser_db:.2}dB) \
                 | cold_t1_dt(barge_after_onset={t1_barge_at:?}ms, max_sust={t1_max_sust}ms)"
            );
        }

        // Empirical gate: NS=None preserves double-talk correlation >= 0.65 and avoids speech
        // waveform degradation compared to NS=Low (which force-enables WebRTC HPF).
        assert!(
            none_dt_corr >= 0.65 && none_dt_corr > low_dt_corr,
            "NS=None must pass double-talk corr >= 0.65 and beat NS=Low ({none_dt_corr:.3} vs {low_dt_corr:.3})"
        );
        assert!(
            none_close_corr > 0.99 && none_close_corr > low_close_corr,
            "NS=None must preserve clean speech waveform without attenuation ({none_close_corr:.3} vs {low_close_corr:.3})"
        );
    }

    #[test]
    fn decimator_63_tap_kaiser_has_unity_dc_flat_speech_passband_and_deep_stopband() {
        let sum: f64 = FIR3_TAPS.iter().map(|&t| t as f64).sum();
        assert!((sum - 1.0).abs() < 1e-5, "DC gain sum={sum}");

        let mag_db = |freq_hz: f64| -> f64 {
            let w = 2.0 * std::f64::consts::PI * freq_hz / 48_000.0;
            let (mut re, mut im) = (0.0f64, 0.0f64);
            for (n, &h) in FIR3_TAPS.iter().enumerate() {
                let ang = w * (n as f64);
                re += (h as f64) * ang.cos();
                im -= (h as f64) * ang.sin();
            }
            20.0 * (re.hypot(im).max(1e-12)).log10()
        };

        // Passband flat through 6 kHz (restores +7.1 dB @ 6 kHz vs legacy 15-tap FIR)
        assert!(mag_db(0.0).abs() < 0.01);
        assert!(mag_db(4_000.0).abs() < 0.05);
        assert!(mag_db(6_000.0).abs() < 0.05);
        assert!(mag_db(7_000.0) > -1.5);
        // Deep stopband >= 65 dB at 10 kHz and >= 85 dB in the 18.5 kHz ultrasonic band
        assert!(mag_db(10_000.0) < -65.0, "10 kHz = {:.2} dB", mag_db(10_000.0));
        assert!(mag_db(18_500.0) < -85.0, "18.5 kHz = {:.2} dB", mag_db(18_500.0));
    }
}
