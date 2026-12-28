// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Pure-Rust streaming neural Voice Activity Detector (VAD) built on `earshot`.
//!
//! Accepts arbitrary 16 kHz mono `&[i16]` capture slices (such as 320-sample / 20 ms
//! [`CaptureFrame`](crate::CaptureFrame) payloads), stages them into exact 256-sample (16 ms)
//! frames with zero per-frame heap allocations, and enforces dual neural-probability + RMS
//! energy + sustained-duration gates for:
//!
//! - **Local post-AEC3 barge-in** (`barge_in_min_speech_ms`, `barge_in_min_rms_dbfs`): requires
//!   sustained near/mid-field voice energy so `-55..-57 dBFS` AEC residual echo and brief
//!   kitchen clinks / coughs / baby coos cannot self-trigger barge-in.
//! - **Conversational follow-up extension** (`followup_min_speech_ms`): ignores brief ambient
//!   vocalizations so only sustained human speech slides a follow-up deadline.

use std::fmt;

use crate::Level;

/// Expected input sample rate for [`NeuralVad`] (`16_000` Hz).
pub const VAD_SAMPLE_RATE: u32 = earshot::SAMPLE_RATE as u32;
/// Exact sample count consumed by each `earshot` inference step (`256` samples = 16 ms).
pub const VAD_FRAME_SAMPLES: usize = earshot::FRAME_SIZE;
/// Duration of one `earshot` inference frame in milliseconds (`16` ms at 16 kHz).
pub const VAD_FRAME_MS: u32 = 16;

/// Quiet-room RMS floor (dBFS) below which post-AGC frames are never classified as active human
/// speech, ensuring `-55..-60 dBFS` AEC residual echo (including brief `-45 dBFS` peaks) and room
/// noise floors cannot accumulate speech streaks even if spectral shape resembles voice.
const DEFAULT_VOICE_FLOOR_DBFS: f32 = -42.0;
/// Pre-AGC2 quiet-room RMS floor (dBFS) for `VadConfig::for_wake_gate()`.
/// WHY: `WakeVadGate` feeds raw post-MVDR/CDR pre-AGC2 audio where ThinkSmart View's ambient floor
/// is `-59..-64 dBFS` and idle CDR attenuates by ~6-7 dB (`cdr_avg_gain ≈ 0.45`). At `-42.0 dBFS`,
/// casual 1.5-3 m office speech (`-47..-42 dBFS` pre-AGC, +13..+18 dB SNR) starved `WhisperWake`
/// (`wake_invocations = 0`). `-48.0 dBFS` restores +6 dB (2x distance) in quiet rooms while leaving
/// noisy kitchens (`noise_floor > -50.5 dBFS`) governed identically by `noise_floor + voiced_margin_db`
/// and keeping `-56..-64 dBFS` ambient/echo floors strictly blocked.
const WAKE_GATE_PRE_AGC_VOICE_FLOOR_DBFS: f32 = -48.0;

/// Adaptive ambient noise floor bounds (dBFS) for quiet bedrooms vs noisy `-35 dBFS` kitchens.
const NOISE_FLOOR_MIN_DBFS: f32 = -65.0;
const NOISE_FLOOR_MAX_DBFS: f32 = -30.0;
/// Cold-start noise floor (dBFS) before any non-speech frames arrive, keeping initial voiced
/// gating at `-42.0 dBFS` until a louder room floor is observed.
const NOISE_FLOOR_INITIAL_DBFS: f32 = -55.0;
/// Maximum raw neural speech probability (`prob < 0.25`) eligible to update the ambient noise
/// floor estimator in both directions so human speech never pulls the floor upward.
const NOISE_FLOOR_UPDATE_MAX_PROB: f32 = 0.25;
/// Maximum raw neural speech probability (`prob < 0.40`) eligible for steady upward-only room/hum
/// adaptation while no speech is active, preventing borderline distant speech (`0.40..0.62`) from
/// ratcheting the ambient noise floor upward against itself.
const NOISE_FLOOR_HUM_MAX_PROB: f32 = 0.40;
/// Slow upward EMA factor per 16 ms chunk so ambient room noise converges within ~1 s while
/// brief non-speech transients never spike the floor.
const NOISE_FLOOR_ALPHA_UP: f32 = 0.05;
/// Fast downward EMA factor per 16 ms chunk so the floor recovers rapidly when room noise stops.
const NOISE_FLOOR_ALPHA_DOWN: f32 = 0.15;
/// Slow downward EMA factor (`~8 s`) while music or a video plays.
/// WHY: with the floor frozen, one clatter of dishes lifted it to `-30 dBFS` until the music ended,
/// and only a loud voice next to the display could still open the wake gate.
const NOISE_FLOOR_ALPHA_DOWN_MEDIA: f32 = 0.002;
/// Required SNR margin above the adaptive ambient noise floor for voiced speech and barge-in.
/// `8.0 dB` keeps barge-in immunity above `±5–6 dB` 16 ms pink-noise/AGC crest peaks in `-34 dBFS`
/// noisy kitchens while leaving quiet bedrooms (`max(-32.0, -55 + 8) = -32.0 dBFS`) unchanged.
const ADAPTIVE_VOICED_MARGIN_DB: f32 = 4.5;
const ADAPTIVE_BARGE_IN_MARGIN_DB: f32 = 8.0;

/// Brief unvoiced gap bridged across plosive / stop-consonant closures (3 chunks = 48 ms)
/// inside continuous human speech without merging separate transient clinks or baby coos.
const CONSONANT_BRIDGE_MS: u32 = 48;
/// Wider attenuation-dip bridge (5 chunks = 80 ms) applied ONLY while `earshot` still classifies
/// the frame as active human voice (`chunk_voiced == true`), bridging brief WebRTC AEC3 nonlinear
/// double-talk gain dips below `barge_in_floor` (`-30 dBFS`) while keeping true unvoiced/silent
/// gaps strictly hard-reset at [`CONSONANT_BRIDGE_MS`] (`48 ms`) so baby coos and discontinuous
/// echo bursts can never accumulate across silence.
const AEC_VOICED_DIP_BRIDGE_MS: u32 = 80;

/// Tunable thresholds for [`NeuralVad`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VadConfig {
    /// Neural speech probability threshold (`0.0..=1.0`, default `0.62`).
    pub speech_threshold: f32,
    /// Sustained speech duration (ms) required to trigger local barge-in (default `220` ms).
    pub barge_in_min_speech_ms: u32,
    /// Minimum RMS energy (dBFS) required for barge-in (default `-34.0` dBFS) so residual
    /// speaker echo around `-55..-57 dBFS` can never self-barge-in.
    pub barge_in_min_rms_dbfs: f32,
    /// Sustained speech duration (ms) required to extend a conversational follow-up window
    /// (default `320` ms, rejecting brief toddler vocalizations / clinks).
    pub followup_min_speech_ms: u32,
    /// Trailing hangover duration (ms) keeping [`VadFrameUpdate::voice_active`] true across
    /// brief trailing dips (default `250` ms).
    pub hangover_ms: u32,
    /// Required SNR margin above the adaptive ambient noise floor (dB) for general voiced speech
    /// classification (default `4.5` dB).
    pub voiced_margin_db: f32,
    /// Absolute quiet-room RMS floor (dBFS) below which frames are never classified as voiced
    /// speech (`-42.0` dBFS default for post-AGC2 barge-in/follow-up; `-48.0` dBFS for pre-AGC2
    /// `WakeVadGate`).
    pub voice_floor_dbfs: f32,
}

impl Default for VadConfig {
    fn default() -> Self {
        Self {
            speech_threshold: 0.62,
            barge_in_min_speech_ms: 220,
            barge_in_min_rms_dbfs: -34.0,
            followup_min_speech_ms: 320,
            hangover_ms: 250,
            voiced_margin_db: ADAPTIVE_VOICED_MARGIN_DB,
            voice_floor_dbfs: DEFAULT_VOICE_FLOOR_DBFS,
        }
    }
}

impl VadConfig {
    /// Profile for pre-AGC2 `WakeVadGate` (`hangover_ms = 0`, relaxed `2.5 dB` SNR margin above
    /// ambient floor, and `-48 dBFS` pre-AGC quiet-room floor so casual/mid-field office wakes
    /// open reliably while noisy kitchens remain strictly SNR-gated above their ambient floor).
    pub fn for_wake_gate() -> Self {
        Self {
            hangover_ms: 0,
            voiced_margin_db: 2.5,
            voice_floor_dbfs: WAKE_GATE_PRE_AGC_VOICE_FLOOR_DBFS,
            ..Self::default()
        }
    }
    /// Profile for local post-AEC3 barge-in during Gemini TTS playback (`>= 240 ms`, `>= -30 dBFS`,
    /// `prob >= 0.62`, bridging up to `80 ms` of voiced-only AEC3 double-talk attenuation dips
    /// while hard-resetting unvoiced/silent gaps at `48 ms`): rejects `<= 224 ms` residual TTS
    /// echo bursts, `-31.5 dBFS` echo tails, and baby coos while preserving continuous human
    /// double-talk over noisy `-30 dBFS` kitchens. Paired with the 650 ms grace in `duplex.rs`.
    pub fn for_speaking_barge_in() -> Self {
        Self {
            barge_in_min_speech_ms: 240,
            barge_in_min_rms_dbfs: -30.0,
            ..Self::default()
        }
    }

    /// Profile for local post-AEC3 barge-in during Sound Pack playback (`>= 260 ms`, `>= -30 dBFS`,
    /// matching TTS speaking barge-in strictness so harsh animal/vehicle onsets cannot false-trigger).
    pub fn for_media_barge_in() -> Self {
        Self {
            barge_in_min_speech_ms: 260,
            barge_in_min_rms_dbfs: -30.0,
            ..Self::default()
        }
    }
}

/// Summary returned by [`NeuralVad::feed`] for a single input slice.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct VadFrameUpdate {
    /// Peak raw neural speech probability (`0.0..=1.0`) across the 16 ms chunk(s) processed.
    pub peak_prob: f32,
    /// Smoothed voice activity indicator (including trailing hangover).
    pub voice_active: bool,
    /// Current sustained voiced speech streak in milliseconds.
    pub sustained_speech_ms: u32,
    /// True when sustained near/mid-field voice meets both barge-in duration and RMS gates.
    pub barge_in_triggered: bool,
    /// True when sustained voice meets the follow-up speech extension duration gate.
    pub followup_speech_triggered: bool,
    /// Peak finite chunk RMS energy (dBFS) across the 16 ms chunk(s) processed in this call
    /// (`None` when no 16 ms chunk ran).
    pub peak_rms_dbfs: Option<f32>,
    /// Effective adaptive barge-in RMS threshold (dBFS) evaluated across the 16 ms chunk(s)
    /// processed in this call (`max(barge_in_min_rms_dbfs, noise_floor_dbfs + 8.0 dB)`), or
    /// `None` when no 16 ms chunk ran.
    pub barge_in_threshold_dbfs: Option<f32>,
    /// Peak sustained barge-in-eligible speech streak (ms) reached across the 16 ms chunk(s)
    /// processed in this call (observed before/at any reset).
    pub barge_in_streak_ms: u32,
}

#[derive(Debug, Clone, Copy)]
struct ChunkOutcome {
    prob: f32,
    rms_dbfs: f32,
    barge_in_threshold_dbfs: f32,
    barge_in_streak_ms: u32,
    chunk_voiced: bool,
    barge_in_hit: bool,
    followup_hit: bool,
}

/// Zero-allocation streaming wrapper over `Box<earshot::Detector>`.
pub struct NeuralVad {
    detector: Box<earshot::Detector>,
    cfg: VadConfig,
    pending: [i16; VAD_FRAME_SAMPLES],
    pending_len: usize,
    voice_active: bool,
    last_chunk_voiced: bool,
    hangover_remaining_ms: u32,
    sustained_speech_ms: u32,
    unvoiced_gap_ms: u32,
    barge_in_speech_ms: u32,
    barge_in_gap_ms: u32,
    barge_in_gap_saw_unvoiced: bool,
    noise_floor_dbfs: f32,
}

impl fmt::Debug for NeuralVad {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NeuralVad")
            .field("cfg", &self.cfg)
            .field("pending_len", &self.pending_len)
            .field("voice_active", &self.voice_active)
            .field("hangover_remaining_ms", &self.hangover_remaining_ms)
            .field("sustained_speech_ms", &self.sustained_speech_ms)
            .field("barge_in_speech_ms", &self.barge_in_speech_ms)
            .field("noise_floor_dbfs", &self.noise_floor_dbfs)
            .finish()
    }
}

impl Default for NeuralVad {
    fn default() -> Self {
        Self::new(VadConfig::default())
    }
}

impl NeuralVad {
    /// Allocates the underlying neural detector directly on the heap with `cfg`.
    pub fn new(cfg: VadConfig) -> Self {
        Self {
            detector: earshot::Detector::default_boxed(),
            cfg,
            pending: [0; VAD_FRAME_SAMPLES],
            pending_len: 0,
            voice_active: false,
            last_chunk_voiced: false,
            hangover_remaining_ms: 0,
            sustained_speech_ms: 0,
            unvoiced_gap_ms: 0,
            barge_in_speech_ms: 0,
            barge_in_gap_ms: 0,
            barge_in_gap_saw_unvoiced: false,
            noise_floor_dbfs: NOISE_FLOOR_INITIAL_DBFS,
        }
    }

    /// Returns the active [`VadConfig`].
    pub fn config(&self) -> VadConfig {
        self.cfg
    }

    /// Updates [`VadConfig`] in place without reallocating the detector.
    pub fn set_config(&mut self, cfg: VadConfig) {
        self.cfg = cfg;
    }

    /// Current sustained barge-in-eligible speech streak in milliseconds.
    pub fn barge_in_speech_ms(&self) -> u32 {
        self.barge_in_speech_ms
    }

    /// Instantaneous per-chunk (`256`-sample / `16 ms` at `16 kHz`) voiced speech indicator from the
    /// most recent `feed*` call, without the 250 ms trailing hangover applied to
    /// [`VadFrameUpdate::voice_active`]. When a single `feed*` call processes a partial + full chunk,
    /// this reflects `OR` across the 16 ms chunks processed during that call (`false` if none ran).
    pub fn last_chunk_voiced(&self) -> bool {
        self.last_chunk_voiced
    }

    /// Current adaptive ambient noise floor estimate in dBFS (`[-65.0, -30.0]`).
    pub fn noise_floor_dbfs(&self) -> f32 {
        self.noise_floor_dbfs
    }

    /// Seeds the ambient noise floor estimate (e.g. from the always-on wake-thread VAD upon
    /// entering `Phase::Listening`), clamped strictly within `[-65.0, -30.0]` dBFS.
    pub fn seed_noise_floor_dbfs(&mut self, floor_dbfs: f32) {
        if floor_dbfs.is_finite() {
            self.noise_floor_dbfs = floor_dbfs.clamp(NOISE_FLOOR_MIN_DBFS, NOISE_FLOOR_MAX_DBFS);
        }
    }

    /// Resets detector state, staging buffer, and all speech/hangover counters cleanly while
    /// preserving the learned ambient room noise floor estimate.
    pub fn reset(&mut self) {
        self.detector.reset();
        self.pending_len = 0;
        self.voice_active = false;
        self.last_chunk_voiced = false;
        self.hangover_remaining_ms = 0;
        self.sustained_speech_ms = 0;
        self.unvoiced_gap_ms = 0;
        self.barge_in_speech_ms = 0;
        self.barge_in_gap_ms = 0;
        self.barge_in_gap_saw_unvoiced = false;
    }

    /// Feeds an arbitrary slice of 16 kHz mono PCM16 samples with zero heap allocations.
    pub fn feed(&mut self, samples: &[i16]) -> VadFrameUpdate {
        self.feed_inner(samples, NOISE_FLOOR_ALPHA_DOWN)
    }

    /// Feeds post-AEC3 capture samples during active far-end playback (or its reverb tail),
    /// freezing downward noise-floor adaptation so AEC3's residual echo suppressor squelching
    /// room noise down to `-55..-60 dBFS` cannot erase the true room ambient floor and trigger
    /// false barge-ins when AEC3 releases at turn end.
    pub fn feed_during_playback(&mut self, samples: &[i16]) -> VadFrameUpdate {
        self.feed_inner(samples, 0.0)
    }

    /// Feeds post-AEC3 capture samples while music or a video plays, which can last for hours: the
    /// floor comes back down slowly instead of staying at the loudest noise since playback began.
    pub fn feed_during_media(&mut self, samples: &[i16]) -> VadFrameUpdate {
        self.feed_inner(samples, NOISE_FLOOR_ALPHA_DOWN_MEDIA)
    }

    fn feed_inner(&mut self, mut samples: &[i16], floor_alpha_down: f32) -> VadFrameUpdate {
        let mut peak_prob = 0.0f32;
        let mut any_voice_active = false;
        let mut any_chunk_voiced = false;
        let mut ran_chunk = false;
        let mut barge_in_triggered = false;
        let mut followup_speech_triggered = false;
        let mut peak_rms_dbfs: Option<f32> = None;
        let mut barge_in_threshold_dbfs: Option<f32> = None;
        let mut peak_barge_in_streak_ms: u32 = 0;

        let mut accumulate = |outcome: ChunkOutcome, voice_active: bool| {
            ran_chunk = true;
            any_voice_active |= voice_active;
            any_chunk_voiced |= outcome.chunk_voiced;
            peak_prob = peak_prob.max(outcome.prob);
            barge_in_triggered |= outcome.barge_in_hit;
            followup_speech_triggered |= outcome.followup_hit;
            if outcome.rms_dbfs.is_finite() {
                peak_rms_dbfs = Some(peak_rms_dbfs.map_or(outcome.rms_dbfs, |p| p.max(outcome.rms_dbfs)));
            }
            if outcome.barge_in_threshold_dbfs.is_finite() {
                barge_in_threshold_dbfs = Some(
                    barge_in_threshold_dbfs
                        .map_or(outcome.barge_in_threshold_dbfs, |p| p.max(outcome.barge_in_threshold_dbfs)),
                );
            }
            peak_barge_in_streak_ms = peak_barge_in_streak_ms.max(outcome.barge_in_streak_ms);
        };

        if self.pending_len > 0 && !samples.is_empty() {
            let need = (VAD_FRAME_SAMPLES - self.pending_len).min(samples.len());
            self.pending[self.pending_len..self.pending_len + need]
                .copy_from_slice(&samples[..need]);
            self.pending_len += need;
            samples = &samples[need..];

            if self.pending_len == VAD_FRAME_SAMPLES {
                self.pending_len = 0;
                let chunk = self.pending;
                let outcome = self.process_chunk(&chunk, floor_alpha_down);
                accumulate(outcome, self.voice_active);
            }
        }

        while samples.len() >= VAD_FRAME_SAMPLES {
            let (head, tail) = samples.split_at(VAD_FRAME_SAMPLES);
            let outcome = self.process_chunk(head, floor_alpha_down);
            accumulate(outcome, self.voice_active);
            samples = tail;
        }

        if !samples.is_empty() {
            self.pending[..samples.len()].copy_from_slice(samples);
            self.pending_len = samples.len();
        }
        if ran_chunk {
            self.last_chunk_voiced = any_chunk_voiced;
        }

        VadFrameUpdate {
            peak_prob,
            voice_active: if ran_chunk {
                any_voice_active
            } else {
                self.voice_active
            },
            sustained_speech_ms: self.sustained_speech_ms,
            barge_in_triggered,
            followup_speech_triggered,
            peak_rms_dbfs,
            barge_in_threshold_dbfs,
            barge_in_streak_ms: if ran_chunk {
                peak_barge_in_streak_ms
            } else {
                self.barge_in_speech_ms
            },
        }
    }

    fn process_chunk(&mut self, chunk: &[i16], floor_alpha_down: f32) -> ChunkOutcome {
        let score = self.detector.predict(chunk);
        let prob = score.as_f32();
        let rms_dbfs = Level::of(chunk).rms_dbfs;
        let threshold = self.cfg.speech_threshold.clamp(0.0, 1.0);
        // Update ambient noise floor on unambiguous non-speech (`prob < 0.25`) in both directions
        // (downward at `floor_alpha_down`, `0.0` freezes it during AEC3 playback suppression), AND slow
        // upward-only adaptation on steady below-threshold room/motor hum (`prob < threshold`,
        // `<= -30 dBFS`) while no speech or hangover is active, so 60/120 Hz range-hood / fridge
        // hum never freezes the floor at quiet-bedroom `-55 dBFS`.
        if rms_dbfs.is_finite() {
            let target = rms_dbfs.clamp(NOISE_FLOOR_MIN_DBFS, NOISE_FLOOR_MAX_DBFS);
            let clear_non_speech = prob < NOISE_FLOOR_UPDATE_MAX_PROB;
            let steady_hum_upward = !self.voice_active
                && self.sustained_speech_ms == 0
                && prob < NOISE_FLOOR_HUM_MAX_PROB.min(threshold)
                && rms_dbfs <= NOISE_FLOOR_MAX_DBFS
                && target > self.noise_floor_dbfs;
            if clear_non_speech || steady_hum_upward {
                let alpha = if target < self.noise_floor_dbfs {
                    floor_alpha_down
                } else {
                    NOISE_FLOOR_ALPHA_UP
                };
                self.noise_floor_dbfs = (self.noise_floor_dbfs
                    + alpha * (target - self.noise_floor_dbfs))
                    .clamp(NOISE_FLOOR_MIN_DBFS, NOISE_FLOOR_MAX_DBFS);
            }
        }
        let base_voice_floor = self
            .cfg
            .barge_in_min_rms_dbfs
            .min(self.cfg.voice_floor_dbfs);
        let voiced_floor = base_voice_floor.max(self.noise_floor_dbfs + self.cfg.voiced_margin_db);
        let barge_in_floor = self
            .cfg
            .barge_in_min_rms_dbfs
            .max(self.noise_floor_dbfs + ADAPTIVE_BARGE_IN_MARGIN_DB);

        let chunk_voiced = prob >= threshold && rms_dbfs.is_finite() && rms_dbfs >= voiced_floor;
        let chunk_barge_in = chunk_voiced && rms_dbfs >= barge_in_floor;

        if chunk_voiced {
            self.voice_active = true;
            self.hangover_remaining_ms = self.cfg.hangover_ms;
            self.unvoiced_gap_ms = 0;
            self.sustained_speech_ms = self.sustained_speech_ms.saturating_add(VAD_FRAME_MS);
        } else {
            self.unvoiced_gap_ms = self.unvoiced_gap_ms.saturating_add(VAD_FRAME_MS);
            if self.unvoiced_gap_ms > CONSONANT_BRIDGE_MS {
                self.sustained_speech_ms = 0;
            }
            if self.hangover_remaining_ms > VAD_FRAME_MS {
                self.hangover_remaining_ms -= VAD_FRAME_MS;
                self.voice_active = true;
            } else {
                self.hangover_remaining_ms = 0;
                self.voice_active = false;
            }
        }

        if chunk_barge_in {
            self.barge_in_gap_ms = 0;
            self.barge_in_gap_saw_unvoiced = false;
            self.barge_in_speech_ms = self.barge_in_speech_ms.saturating_add(VAD_FRAME_MS);
        } else {
            self.barge_in_gap_ms = self.barge_in_gap_ms.saturating_add(VAD_FRAME_MS);
            self.barge_in_gap_saw_unvoiced |= !chunk_voiced;
            // Extended 80 ms bridge applies ONLY when every chunk in the gap remained voiced;
            // any gap containing an unvoiced chunk enforces the strict 48 ms consonant bridge.
            let max_gap_ms = if self.barge_in_gap_saw_unvoiced {
                CONSONANT_BRIDGE_MS
            } else {
                AEC_VOICED_DIP_BRIDGE_MS
            };
            if self.barge_in_gap_ms > max_gap_ms {
                self.barge_in_speech_ms = 0;
            }
        }

        let barge_in_hit = chunk_barge_in
            && self.barge_in_speech_ms >= self.cfg.barge_in_min_speech_ms.max(VAD_FRAME_MS);
        let followup_hit = chunk_voiced
            && self.sustained_speech_ms >= self.cfg.followup_min_speech_ms.max(VAD_FRAME_MS);

        ChunkOutcome {
            prob,
            rms_dbfs,
            barge_in_threshold_dbfs: barge_in_floor,
            barge_in_streak_ms: self.barge_in_speech_ms,
            chunk_voiced,
            barge_in_hit,
            followup_hit,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FRAME_SAMPLES;
    use std::f32::consts::TAU;

    /// Deterministic formant-modulated synthetic speech burst at 16 kHz.
    fn synth_voice_burst(duration_ms: usize, target_rms_dbfs: f32) -> Vec<i16> {
        let len = (VAD_SAMPLE_RATE as usize * duration_ms) / 1000;
        let mut raw = Vec::with_capacity(len);
        let mut phase = 0.0f32;
        for i in 0..len {
            let t = i as f32 / VAD_SAMPLE_RATE as f32;
            // Natural pitch contour around 130 Hz with formant harmonics (F1~520 Hz, F2~1450 Hz).
            let f0 = 128.0 + 18.0 * (TAU * 2.4 * t).sin();
            phase += TAU * f0 / VAD_SAMPLE_RATE as f32;
            let mut s = 0.0f32;
            for h in 1..=14 {
                let freq = f0 * h as f32;
                let f1_env = (-((freq - 520.0) / 180.0).powi(2)).exp();
                let f2_env = 0.7 * (-((freq - 1450.0) / 280.0).powi(2)).exp();
                let f3_env = 0.35 * (-((freq - 2500.0) / 350.0).powi(2)).exp();
                let amp = (0.2 + f1_env + f2_env + f3_env) / (h as f32).sqrt();
                s += amp * (phase * h as f32).sin();
            }
            // Syllable amplitude modulation (~4 Hz) so it sounds like active vocalization.
            let syllable = 0.75 + 0.25 * (TAU * 4.0 * t).sin();
            raw.push(s * syllable);
        }
        let rms = (raw.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>()
            / raw.len().max(1) as f64)
            .sqrt() as f32;
        let target_linear = 10.0f32.powf(target_rms_dbfs / 20.0) * 32768.0;
        let scale = if rms > 1e-6 { target_linear / rms } else { 0.0 };
        raw.into_iter()
            .map(|x| (x * scale).round().clamp(-32768.0, 32767.0) as i16)
            .collect()
    }

    fn load_real_speech_fixture() -> Vec<i16> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../quack/fixtures/e2e-okay-alfred-what-time.wav");
        let mut reader = hound::WavReader::open(&path)
            .unwrap_or_else(|e| panic!("failed to open {}: {e}", path.display()));
        reader.samples::<i16>().map(Result::unwrap).collect()
    }

    fn scale_to_dbfs(samples: &[i16], target_dbfs: f32) -> Vec<i16> {
        let cur_db = Level::of(samples).rms_dbfs;
        if !cur_db.is_finite() || cur_db <= -119.0 {
            return vec![0; samples.len()];
        }
        let gain = 10.0f32.powf((target_dbfs - cur_db) / 20.0);
        samples
            .iter()
            .map(|&s| ((s as f32) * gain).round().clamp(-32768.0, 32767.0) as i16)
            .collect()
    }

    #[test]
    fn neural_vad_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<NeuralVad>();
    }

    #[test]
    fn rejects_silence_and_residual_echo_at_minus_55_dbfs() {
        let mut vad = NeuralVad::default();

        // 1. Digital silence (1.2 s in 20 ms CaptureFrame chunks).
        let silence = vec![0i16; FRAME_SAMPLES];
        for _ in 0..60 {
            let upd = vad.feed(&silence);
            assert!(!upd.voice_active);
            assert!(!upd.barge_in_triggered);
            assert!(!upd.followup_speech_triggered);
            assert_eq!(upd.sustained_speech_ms, 0);
        }

        // 2. Active real human speech attenuated to -55 dBFS (simulating AEC3 residual echo).
        let speech = load_real_speech_fixture();
        let active_start = speech
            .windows(FRAME_SAMPLES)
            .position(|w| Level::of(w).rms_dbfs > -24.0)
            .expect("voiced region in speech fixture");
        let active_end = (active_start + VAD_SAMPLE_RATE as usize).min(speech.len());
        let residual_echo = scale_to_dbfs(&speech[active_start..active_end], -55.0);
        let level = Level::of(&residual_echo);
        assert!(
            level.rms_dbfs <= -52.0,
            "residual echo fixture should sit near -55 dBFS, got {:.1}",
            level.rms_dbfs
        );
        for chunk in residual_echo.chunks(FRAME_SAMPLES) {
            let upd = vad.feed(chunk);
            assert!(
                !upd.barge_in_triggered,
                "AEC residual echo at -55 dBFS must NEVER trigger barge-in"
            );
            assert!(
                !upd.followup_speech_triggered,
                "AEC residual echo at -55 dBFS must NEVER trigger follow-up speech"
            );
            assert_eq!(upd.sustained_speech_ms, 0);
        }
    }

    #[test]
    fn rejects_brief_babble_and_clink_bursts_under_180ms() {
        let mut vad = NeuralVad::default();
        let speech = load_real_speech_fixture();
        // Extract a loud 160 ms slice from the active voiced region of real speech.
        let active_start = speech
            .windows(FRAME_SAMPLES)
            .position(|w| Level::of(w).rms_dbfs > -24.0)
            .expect("voiced region in speech fixture");
        let brief_samples = (VAD_SAMPLE_RATE as usize * 160) / 1000;
        let brief_burst = scale_to_dbfs(
            &speech[active_start..active_start + brief_samples],
            -18.0,
        );

        let mut max_sustained = 0u32;
        for chunk in brief_burst.chunks(FRAME_SAMPLES) {
            let upd = vad.feed(chunk);
            max_sustained = max_sustained.max(upd.sustained_speech_ms);
            assert!(
                !upd.barge_in_triggered,
                "160 ms burst must not trigger 220 ms barge-in (sustained={}ms)",
                upd.sustained_speech_ms
            );
            assert!(
                !upd.followup_speech_triggered,
                "160 ms burst must not trigger 320 ms follow-up (sustained={}ms)",
                upd.sustained_speech_ms
            );
        }
        assert!(max_sustained < 220);

        // Follow with 400 ms of silence: streak resets and hangover expires cleanly.
        let silence = vec![0i16; FRAME_SAMPLES];
        let mut last = VadFrameUpdate::default();
        for _ in 0..20 {
            last = vad.feed(&silence);
            assert!(!last.barge_in_triggered);
            assert!(!last.followup_speech_triggered);
        }
        assert_eq!(last.sustained_speech_ms, 0);
        assert!(!last.voice_active);

        // Sharp metallic kitchen clink (short broadband impulse train < 120 ms).
        let mut clink = vec![0i16; (VAD_SAMPLE_RATE as usize * 120) / 1000];
        for (i, s) in clink.iter_mut().enumerate() {
            let decay = (-(i as f32) / 350.0).exp();
            *s = (18_000.0 * decay * (i as f32 * 0.91).sin()) as i16;
        }
        for chunk in clink.chunks(FRAME_SAMPLES) {
            let upd = vad.feed(chunk);
            assert!(!upd.barge_in_triggered);
            assert!(!upd.followup_speech_triggered);
        }
    }

    #[test]
    fn triggers_barge_in_and_followup_on_sustained_speech_and_resets_cleanly() {
        let mut vad = NeuralVad::default();
        let speech = scale_to_dbfs(&load_real_speech_fixture(), -18.0);

        let mut saw_barge_in = false;
        let mut saw_followup = false;
        let mut max_prob = 0.0f32;
        let mut barge_in_at_ms = None;
        let mut followup_at_ms = None;
        for (idx, chunk) in speech.chunks(FRAME_SAMPLES).enumerate() {
            let upd = vad.feed(chunk);
            max_prob = max_prob.max(upd.peak_prob);
            if upd.barge_in_triggered && !saw_barge_in {
                saw_barge_in = true;
                barge_in_at_ms = Some((idx + 1) * 20);
            }
            if upd.followup_speech_triggered && !saw_followup {
                saw_followup = true;
                followup_at_ms = Some((idx + 1) * 20);
            }
        }
        assert!(
            max_prob >= 0.62,
            "expected earshot probability >= 0.62 on speech fixture, got {max_prob:.3}"
        );
        assert!(saw_barge_in, "sustained speech must trigger barge-in");
        assert!(saw_followup, "sustained speech must trigger follow-up speech");
        assert!(
            barge_in_at_ms.unwrap() <= followup_at_ms.unwrap(),
            "barge-in ({barge_in_at_ms:?} ms) should fire at or before follow-up ({followup_at_ms:?} ms)"
        );

        // Synthetic speech-like voice burst (>= 450 ms) also triggers cleanly when streamed
        // in irregular chunk sizes (testing zero-alloc staging buffer across arbitrary boundaries).
        vad.reset();
        let synth = synth_voice_burst(500, -18.0);
        let mut synth_barge = false;
        let mut offset = 0usize;
        let step_sizes = [100usize, 320, 77, 512, 199];
        let mut step_i = 0;
        while offset < synth.len() {
            let step = step_sizes[step_i % step_sizes.len()].min(synth.len() - offset);
            step_i += 1;
            let upd = vad.feed(&synth[offset..offset + step]);
            synth_barge |= upd.barge_in_triggered;
            offset += step;
        }
        assert!(
            synth_barge,
            "sustained 500 ms voice-like burst across irregular chunk sizes must trigger barge-in"
        );

        // Reset clears every counter immediately.
        vad.reset();
        let after = vad.feed(&[0i16; FRAME_SAMPLES]);
        assert!(!after.voice_active);
        assert_eq!(after.sustained_speech_ms, 0);
        assert_eq!(vad.barge_in_speech_ms(), 0);
        assert!(!after.barge_in_triggered);
        assert!(!after.followup_speech_triggered);
    }

    fn synth_pink_noise(duration_ms: usize, seed: u32, target_rms_dbfs: f32) -> Vec<i16> {
        let len = (VAD_SAMPLE_RATE as usize * duration_ms) / 1000;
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

    fn active_real_speech_slice(duration_ms: usize, target_rms_dbfs: f32) -> Vec<i16> {
        let speech = load_real_speech_fixture();
        let active: Vec<i16> = speech
            .chunks_exact(FRAME_SAMPLES)
            .filter(|f| Level::of(f).rms_dbfs >= -35.0)
            .flatten()
            .copied()
            .collect();
        let want = (VAD_SAMPLE_RATE as usize * duration_ms) / 1000;
        let repeated: Vec<i16> = active.into_iter().cycle().take(want).collect();
        scale_to_dbfs(&repeated, target_rms_dbfs)
    }

    #[test]
    fn speaking_barge_in_config_enforces_240ms_and_minus_30_dbfs_echo_margin() {
        let cfg = VadConfig::for_speaking_barge_in();
        assert_eq!(cfg.barge_in_min_speech_ms, 240);
        assert_eq!(cfg.barge_in_min_rms_dbfs, -30.0);
    }

    #[test]
    fn speaking_barge_in_rejects_240ms_tts_echo_burst_and_accepts_sustained_interruption() {
        let mut vad = NeuralVad::new(VadConfig::for_speaking_barge_in());
        // Live ThinkSmart regression: 240 ms residual TTS echo burst at -24 dBFS (prob 0.84..0.97)
        // must NOT self-trigger local speaking barge-in under the 350 ms window.
        let echo_burst_240ms = active_real_speech_slice(240, -24.0);
        for chunk in echo_burst_240ms.chunks_exact(FRAME_SAMPLES) {
            let upd = vad.feed_during_playback(chunk);
            assert!(
                !upd.barge_in_triggered,
                "240 ms residual TTS echo burst must not trigger 350 ms speaking barge-in (sustained={}ms)",
                upd.sustained_speech_ms
            );
        }

        // Low-level -31.5 dBFS residual echo even if sustained 500 ms stays below -30.0 dBFS gate.
        // Normalize each 16 ms inference chunk to exact -31.5 dBFS so no WAV crest exceeds -30.0 dBFS.
        vad.reset();
        let low_echo_raw = active_real_speech_slice(500, -31.5);
        for chunk in low_echo_raw.chunks_exact(VAD_FRAME_SAMPLES) {
            let exact_chunk = scale_to_dbfs(chunk, -31.5);
            let upd = vad.feed_during_playback(&exact_chunk);
            assert!(
                !upd.barge_in_triggered,
                "-31.5 dBFS residual echo must stay below -30.0 dBFS speaking barge-in RMS gate"
            );
        }

        // Genuine sustained human interruption (900 ms at -18 dBFS) still triggers barge-in cleanly.
        vad.reset();
        let human_interrupt = active_real_speech_slice(900, -18.0);
        let mut saw_barge = false;
        for chunk in human_interrupt.chunks_exact(FRAME_SAMPLES) {
            saw_barge |= vad.feed_during_playback(chunk).barge_in_triggered;
        }
        assert!(
            saw_barge,
            "900 ms human interruption at -18 dBFS must trigger 350 ms speaking barge-in"
        );
    }

    #[test]
    fn quiet_bedroom_far_field_confirms_without_raising_noise_floor() {
        let mut vad = NeuralVad::default();

        // 1.5 s of quiet -56 dBFS bedroom pink noise pulls floor down cleanly.
        let bedroom = synth_pink_noise(1500, 0xBED0_0001, -56.0);
        for chunk in bedroom.chunks_exact(FRAME_SAMPLES) {
            let upd = vad.feed(chunk);
            assert!(!upd.voice_active);
            assert!(!upd.followup_speech_triggered);
            assert!(!upd.barge_in_triggered);
        }
        assert!(
            vad.noise_floor_dbfs() <= -53.0 && vad.noise_floor_dbfs() >= -65.0,
            "expected quiet bedroom noise floor near -56 dBFS, got {:.2}",
            vad.noise_floor_dbfs()
        );

        // Quiet far-field speech at -34 dBFS (+8 dB above -42 dBFS floor) confirms cleanly and
        // never pulls the adaptive noise floor upward.
        let far_speech = active_real_speech_slice(1600, -34.0);
        let floor_before = vad.noise_floor_dbfs();
        let mut saw_followup = false;
        for chunk in far_speech.chunks_exact(FRAME_SAMPLES) {
            let upd = vad.feed(chunk);
            saw_followup |= upd.followup_speech_triggered;
        }
        assert!(
            saw_followup,
            "quiet bedroom far-field speech at -34 dBFS must confirm follow-up"
        );
        assert!(
            vad.noise_floor_dbfs() <= floor_before + 1.5,
            "speech must never pull noise floor up ({:.2} -> {:.2})",
            floor_before,
            vad.noise_floor_dbfs()
        );
    }

    #[test]
    fn noisy_minus_35_dbfs_kitchen_floor_rejects_noise_and_detects_speech_in_noise() {
        let mut vad = NeuralVad::new(VadConfig::for_speaking_barge_in());

        // 1. Feed 2.0 s of -35 dBFS noisy kitchen floor -> floor adapts slowly upward near -35 dBFS.
        let kitchen = synth_pink_noise(2000, 0x417C_0002, -35.0);
        for chunk in kitchen.chunks_exact(FRAME_SAMPLES) {
            let upd = vad.feed(chunk);
            assert!(!upd.barge_in_triggered, "-35 dBFS kitchen noise must never trigger barge-in");
            assert!(!upd.followup_speech_triggered, "-35 dBFS kitchen noise must never trigger follow-up");
        }
        assert!(
            vad.noise_floor_dbfs() >= -38.0 && vad.noise_floor_dbfs() <= -30.0,
            "expected adaptive noise floor near -35 dBFS, got {:.2}",
            vad.noise_floor_dbfs()
        );

        // Even a voice-shaped signal sitting at the -35 dBFS ambient floor is rejected because
        // chunk_voiced requires >= max(-42.0, noise_floor_dbfs + 4.5 dB) (~ -30.5 dBFS).
        let floor_voice = synth_voice_burst(500, -35.0);
        for chunk in floor_voice.chunks_exact(FRAME_SAMPLES) {
            let upd = vad.feed(chunk);
            assert!(
                !upd.voice_active && !upd.barge_in_triggered && !upd.followup_speech_triggered,
                "signal at -35 dBFS kitchen floor must be rejected (floor={:.2}, active={}, sust={}ms)",
                vad.noise_floor_dbfs(),
                upd.voice_active,
                upd.sustained_speech_ms
            );
        }

        // 2. Real human speech in -35 dBFS kitchen noise (-21 dBFS speech + -35 dBFS noise)
        //    passes both adaptive voiced and barge-in SNR gates without pulling floor up.
        let speech = active_real_speech_slice(1600, -21.0);
        let noise_bed = synth_pink_noise(1600, 0x417C_0003, -35.0);
        let mixed: Vec<i16> = speech
            .iter()
            .zip(noise_bed.iter())
            .map(|(&s, &n)| (s as i32 + n as i32).clamp(-32768, 32767) as i16)
            .collect();
        let floor_before_speech = vad.noise_floor_dbfs();
        let mut saw_barge = false;
        let mut saw_followup = false;
        for chunk in mixed.chunks_exact(FRAME_SAMPLES) {
            let upd = vad.feed(chunk);
            saw_barge |= upd.barge_in_triggered;
            saw_followup |= upd.followup_speech_triggered;
        }
        assert!(saw_barge, "speech in -35 dBFS kitchen noise must trigger barge-in");
        assert!(saw_followup, "speech in -35 dBFS kitchen noise must confirm follow-up");
        assert!(
            vad.noise_floor_dbfs() <= floor_before_speech + 1.0,
            "speech in noise must not pull noise floor up ({:.2} -> {:.2})",
            floor_before_speech,
            vad.noise_floor_dbfs()
        );

        // 3. Returning to quiet room (-58 dBFS) drops the floor rapidly (fast downward EMA).
        let quiet = synth_pink_noise(800, 0x417C_0004, -58.0);
        for chunk in quiet.chunks_exact(FRAME_SAMPLES) {
            let _ = vad.feed(chunk);
        }
        assert!(
            vad.noise_floor_dbfs() <= -52.0,
            "expected fast downward recovery toward -58 dBFS, got {:.2}",
            vad.noise_floor_dbfs()
        );

        // 4. Explicit ambient seeding survives reset() and raises floor immediately above cold -55 dBFS.
        vad.reset();
        vad.seed_noise_floor_dbfs(-38.0);
        assert!((vad.noise_floor_dbfs() - (-38.0)).abs() < 0.01);
        vad.seed_noise_floor_dbfs(-10.0);
        assert!((vad.noise_floor_dbfs() - (-30.0)).abs() < 0.01);
        vad.seed_noise_floor_dbfs(-90.0);
        assert!((vad.noise_floor_dbfs() - (-65.0)).abs() < 0.01);
    }

    #[test]
    fn feed_accumulates_voice_active_across_dual_16ms_chunks_in_20ms_frame() {
        let mut probe = NeuralVad::new(VadConfig::for_wake_gate());
        assert_eq!(probe.config().hangover_ms, 0);
        let active_speech = active_real_speech_slice(1_000, -18.0);
        let silence = vec![0i16; FRAME_SAMPLES];

        // Find the first 256-sample chunk index where NeuralVad reports voice_active == true
        // with natural stateful earshot context.
        let mut voiced_idx = None;
        for (idx, w) in active_speech.chunks_exact(VAD_FRAME_SAMPLES).enumerate() {
            if probe.feed(w).voice_active {
                voiced_idx = Some(idx);
                break;
            }
        }
        let voiced_idx = voiced_idx.expect("expected at least one voiced 256-sample chunk");
        let prefix_samples = &active_speech[..voiced_idx * VAD_FRAME_SAMPLES + 192];
        let remaining_64 = &active_speech
            [voiced_idx * VAD_FRAME_SAMPLES + 192..(voiced_idx + 1) * VAD_FRAME_SAMPLES];

        let mut vad = NeuralVad::new(VadConfig::for_wake_gate());
        let pre = vad.feed(prefix_samples);
        assert!(!pre.voice_active);

        // Single 20 ms (320-sample) feed runs chunk 1 (completing the voiced 256-sample chunk -> true)
        // AND chunk 2 (256 samples of silence -> self.voice_active = false).
        let mut combined_20ms = Vec::with_capacity(FRAME_SAMPLES);
        combined_20ms.extend_from_slice(remaining_64);
        combined_20ms.extend_from_slice(&silence[..256]);
        assert_eq!(combined_20ms.len(), FRAME_SAMPLES);
        let upd = vad.feed(&combined_20ms);
        assert!(
            upd.voice_active,
            "voice_active must stay true when chunk 1 of a 20 ms frame is voiced and chunk 2 is silent"
        );
    }

    #[test]
    fn kitchen_mains_hum_adapts_floor_upward_without_false_barge_in() {
        let mut vad = NeuralVad::new(VadConfig::for_speaking_barge_in());
        let pink = synth_pink_noise(2_000, 0x417C_6012, -36.0);
        // Superpose 60 Hz + 120 Hz kitchen motor/fridge hum on pink noise at ~ -34 dBFS total.
        let mut hum_kitchen: Vec<i16> = pink
            .iter()
            .enumerate()
            .map(|(i, &p)| {
                let t = i as f32 / VAD_SAMPLE_RATE as f32;
                let hum = (2.0 * std::f32::consts::PI * 60.0 * t).sin() * 0.55
                    + (2.0 * std::f32::consts::PI * 120.0 * t).sin() * 0.30;
                (f32::from(p) + hum * 520.0).clamp(-32768.0, 32767.0) as i16
            })
            .collect();
        // Normalize exact RMS to -34.0 dBFS so the steady floor target is deterministic.
        let rms = (hum_kitchen.iter().map(|&s| (s as f64).powi(2)).sum::<f64>()
            / hum_kitchen.len() as f64)
            .sqrt()
            .max(1.0);
        let gain = 32768.0 * 10f64.powf(-34.0 / 20.0) / rms;
        for s in &mut hum_kitchen {
            *s = (f64::from(*s) * gain).clamp(-32768.0, 32767.0) as i16;
        }
        for chunk in hum_kitchen.chunks_exact(FRAME_SAMPLES) {
            let upd = vad.feed(chunk);
            assert!(
                !upd.barge_in_triggered,
                "steady -34 dBFS kitchen mains hum must never trigger local barge-in"
            );
        }
        assert!(
            vad.noise_floor_dbfs() >= -39.0 && vad.noise_floor_dbfs() <= -30.0,
            "steady -34 dBFS kitchen hum must lift noise_floor_dbfs above cold -55 dBFS, got {:.2}",
            vad.noise_floor_dbfs()
        );

        // During AEC3 playback suppression (`feed_during_playback`), artificially squelched
        // `-58 dBFS` frames must NOT drag the learned kitchen noise floor back down.
        let floor_before_playback = vad.noise_floor_dbfs();
        let aec_squelched = synth_pink_noise(800, 0x417C_6013, -58.0);
        for chunk in aec_squelched.chunks_exact(FRAME_SAMPLES) {
            let _ = vad.feed_during_playback(chunk);
        }
        assert!(
            vad.noise_floor_dbfs() >= floor_before_playback - 0.01,
            "feed_during_playback must freeze downward floor pull ({:.2} -> {:.2})",
            floor_before_playback,
            vad.noise_floor_dbfs()
        );

        // Music can play for hours: there the same quiet lets the floor back down, but not at once,
        // because the stop word's own test measures music against it.
        for chunk in aec_squelched.chunks_exact(FRAME_SAMPLES) {
            let _ = vad.feed_during_media(chunk);
        }
        assert!(
            vad.noise_floor_dbfs() >= floor_before_playback - 4.0,
            "0.8 s of quiet music must not drop the floor yet, got {:.2}",
            vad.noise_floor_dbfs()
        );
        for _ in 0..40 {
            for chunk in aec_squelched.chunks_exact(FRAME_SAMPLES) {
                let _ = vad.feed_during_media(chunk);
            }
        }
        assert!(
            vad.noise_floor_dbfs() <= -52.0,
            "the floor must recover within half a minute of music, got {:.2}",
            vad.noise_floor_dbfs()
        );
    }

    #[test]
    fn adaptive_barge_in_enforces_8db_kitchen_margin_and_accepts_loud_speech() {
        let mut vad_neg = NeuralVad::new(VadConfig::for_speaking_barge_in());
        vad_neg.seed_noise_floor_dbfs(-34.0);
        // +6 dB over -34.0 dBFS floor matches ±5-6 dB 16 ms pink-noise/AGC crest peaks and must be
        // rejected under the 8.0 dB kitchen immunity margin.
        let crest_like = active_real_speech_slice(600, -28.0);
        let mut saw_false_barge = false;
        for chunk in crest_like.chunks_exact(FRAME_SAMPLES) {
            saw_false_barge |= vad_neg.feed_during_playback(chunk).barge_in_triggered;
        }
        assert!(
            !saw_false_barge,
            "-28 dBFS (+6 dB over -34 dBFS floor) must not trigger false barge-in under 8 dB margin"
        );

        let mut vad_pos = NeuralVad::new(VadConfig::for_speaking_barge_in());
        vad_pos.seed_noise_floor_dbfs(-30.0);
        let speech = active_real_speech_slice(1_000, -20.0);
        let mut saw_barge = false;
        for chunk in speech.chunks_exact(FRAME_SAMPLES) {
            saw_barge |= vad_pos.feed_during_playback(chunk).barge_in_triggered;
        }
        assert!(
            saw_barge,
            "-20 dBFS human speech (+10 dB) must trigger barge-in over -30 dBFS noise floor (8 dB margin)"
        );
    }

    #[test]
    fn frame_update_reports_barge_in_rms_threshold_and_streak_telemetry() {
        // 1. Sub-threshold real speech normalized per 16 ms chunk to exact -31.5 dBFS vs -30.0 dBFS
        //    floor: reports finite peak_rms_dbfs near -31.5 dBFS, exact -30.0 dBFS threshold,
        //    zero barge_in_streak_ms, and no trigger.
        let mut sub_vad = NeuralVad::new(VadConfig::for_speaking_barge_in());
        let sub_speech = active_real_speech_slice(500, -31.5);
        let mut sub_peak_rms: Option<f32> = None;
        let mut sub_threshold: Option<f32> = None;
        let mut sub_max_streak = 0u32;
        let mut sub_triggered = false;
        let mut sub_peak_prob = 0.0f32;
        for chunk in sub_speech.chunks_exact(VAD_FRAME_SAMPLES) {
            let exact_chunk = scale_to_dbfs(chunk, -31.5);
            let upd = sub_vad.feed_during_playback(&exact_chunk);
            if let Some(rms) = upd.peak_rms_dbfs {
                sub_peak_rms = Some(sub_peak_rms.map_or(rms, |cur| cur.max(rms)));
            }
            if let Some(thr) = upd.barge_in_threshold_dbfs {
                sub_threshold = Some(thr);
            }
            sub_max_streak = sub_max_streak.max(upd.barge_in_streak_ms);
            sub_peak_prob = sub_peak_prob.max(upd.peak_prob);
            sub_triggered |= upd.barge_in_triggered;
        }
        let sub_peak_rms = sub_peak_rms.expect("expected finite peak_rms_dbfs for sub-threshold speech");
        let sub_threshold =
            sub_threshold.expect("expected finite barge_in_threshold_dbfs for sub-threshold speech");
        assert!(
            (sub_peak_rms - (-31.5)).abs() < 0.25,
            "expected peak_rms_dbfs near -31.5 dBFS, got {sub_peak_rms:.2}"
        );
        assert!(
            (sub_threshold - (-30.0)).abs() < 0.05,
            "expected quiet-room speaking barge_in_threshold_dbfs == -30.0 dBFS, got {sub_threshold:.2}"
        );
        assert_eq!(sub_max_streak, 0, "sub-threshold -31.5 dBFS speech must keep barge_in_streak_ms == 0");
        assert!(!sub_triggered, "sub-threshold -31.5 dBFS speech must not trigger barge-in");
        assert!(sub_peak_prob > 0.0, "expected positive neural speech probability");

        // 2. Above-threshold real speech (-18 dBFS) over seeded -34 dBFS floor -> effective
        //    threshold is max(-30.0, -34.0 + 8.0) = -26.0 dBFS, streak climbs >= 240 ms, triggers.
        let mut loud_vad = NeuralVad::new(VadConfig::for_speaking_barge_in());
        loud_vad.seed_noise_floor_dbfs(-34.0);
        let loud_speech = active_real_speech_slice(1_000, -18.0);
        let mut loud_peak_rms: Option<f32> = None;
        let mut loud_min_thr: Option<f32> = None;
        let mut loud_max_thr: Option<f32> = None;
        let mut loud_max_streak = 0u32;
        let mut loud_triggered = false;
        for frame in loud_speech.chunks_exact(FRAME_SAMPLES) {
            let upd = loud_vad.feed_during_playback(frame);
            if let Some(rms) = upd.peak_rms_dbfs {
                loud_peak_rms = Some(loud_peak_rms.map_or(rms, |cur| cur.max(rms)));
            }
            if let Some(thr) = upd.barge_in_threshold_dbfs {
                loud_min_thr = Some(loud_min_thr.map_or(thr, |cur| cur.min(thr)));
                loud_max_thr = Some(loud_max_thr.map_or(thr, |cur| cur.max(thr)));
            }
            loud_max_streak = loud_max_streak.max(upd.barge_in_streak_ms);
            loud_triggered |= upd.barge_in_triggered;
        }
        let loud_peak_rms = loud_peak_rms.expect("expected finite peak_rms_dbfs for loud speech");
        let loud_min_thr = loud_min_thr.expect("expected min threshold");
        let loud_max_thr = loud_max_thr.expect("expected max threshold");
        assert!(
            loud_peak_rms > -24.0,
            "expected -18 dBFS speech peak_rms_dbfs > -24 dBFS, got {loud_peak_rms:.2}"
        );
        assert!(
            (loud_min_thr - (-26.0)).abs() < 0.05 && loud_max_thr >= loud_min_thr,
            "expected adaptive threshold >= -26.0 dBFS for -34 dBFS floor, got min={loud_min_thr:.2} max={loud_max_thr:.2}"
        );
        assert!(
            loud_max_streak >= 240,
            "expected sustained loud speech barge_in_streak_ms >= 240 ms, got {loud_max_streak}"
        );
        assert!(loud_triggered, "sustained -18 dBFS speech must trigger barge-in");

        // 3. Partial (< 256 samples) feed runs zero chunks -> None RMS/threshold, 0 streak.
        let mut idle_vad = NeuralVad::new(VadConfig::for_speaking_barge_in());
        let partial = idle_vad.feed_during_playback(&[0i16; 64]);
        assert_eq!(partial.peak_rms_dbfs, None);
        assert_eq!(partial.barge_in_threshold_dbfs, None);
        assert_eq!(partial.barge_in_streak_ms, 0);
    }

    #[test]
    fn barge_in_bridges_voiced_aec_dip_while_rejecting_discontinuous_echo_baby_coos_and_media_bypass() {
        let speech = active_real_speech_slice(1_200, -14.0);
        let mut probe = NeuralVad::new(VadConfig::for_speaking_barge_in());
        let mut strong_chunks: Vec<Vec<i16>> = Vec::new();
        for chunk in speech.chunks_exact(VAD_FRAME_SAMPLES) {
            let scaled = scale_to_dbfs(chunk, -14.0);
            let upd = probe.feed_during_playback(&scaled);
            if upd.peak_prob >= 0.90 {
                strong_chunks.push(chunk.to_vec());
            }
        }
        assert!(strong_chunks.len() >= 25);
        let silence_chunk = [0i16; VAD_FRAME_SAMPLES];

        // 1. Positive control: 208 ms loud double-talk (-22 dBFS) + 64 ms voiced AEC3 attenuation
        //    dip (-36 dBFS, chunk_voiced == true, <= 80 ms) + continuation MUST bridge cleanly
        //    and trigger at 240 ms!
        let mut vad = NeuralVad::new(VadConfig::for_speaking_barge_in());
        let mut streak_before_dip = 0u32;
        for chunk in strong_chunks.iter().take(13) {
            let c = scale_to_dbfs(chunk, -22.0);
            let upd = vad.feed_during_playback(&c);
            streak_before_dip = upd.barge_in_streak_ms;
            assert!(!upd.barge_in_triggered);
        }
        assert!(streak_before_dip >= 192);
        for chunk in strong_chunks.iter().skip(13).take(4) {
            let dip = scale_to_dbfs(chunk, -36.0);
            let upd = vad.feed_during_playback(&dip);
            assert!(!upd.barge_in_triggered);
        }
        assert_eq!(
            vad.barge_in_speech_ms(),
            streak_before_dip,
            "64 ms voiced AEC3 attenuation dip must stay inside 80 ms bridge"
        );
        let mut triggered = false;
        for chunk in strong_chunks.iter().skip(17).take(4) {
            let c = scale_to_dbfs(chunk, -22.0);
            triggered |= vad.feed_during_playback(&c).barge_in_triggered;
        }
        assert!(triggered, "voiced 64 ms AEC3 dip + continuation must trigger 240 ms barge-in");

        // 2. Negative control: > 80 ms voiced dip (96 ms = 6 chunks at -36 dBFS) hard-resets to 0.
        vad.reset();
        for chunk in strong_chunks.iter().take(10) {
            let c = scale_to_dbfs(chunk, -22.0);
            assert!(!vad.feed_during_playback(&c).barge_in_triggered);
        }
        for chunk in strong_chunks.iter().skip(10).take(6) {
            let dip = scale_to_dbfs(chunk, -36.0);
            assert!(!vad.feed_during_playback(&dip).barge_in_triggered);
        }
        assert_eq!(vad.barge_in_speech_ms(), 0, "96 ms voiced dip (> 80 ms) must hard-reset to 0");

        // 3. Codex Blocker #1a: two 160 ms bursts at -24 dBFS separated by 112 ms at -55 dBFS
        //    MUST hard-reset across the unvoiced gap and NEVER trigger!
        vad.reset();
        let quiet_55 = synth_pink_noise(112, 0x5555_0001, -55.0);
        for chunk in strong_chunks.iter().take(10) {
            let c = scale_to_dbfs(chunk, -24.0);
            assert!(!vad.feed_during_playback(&c).barge_in_triggered);
        }
        for chunk in quiet_55.chunks_exact(VAD_FRAME_SAMPLES) {
            assert!(!vad.feed_during_playback(chunk).barge_in_triggered);
        }
        assert_eq!(vad.barge_in_speech_ms(), 0);
        for chunk in strong_chunks.iter().skip(10).take(10) {
            let c = scale_to_dbfs(chunk, -24.0);
            assert!(!vad.feed_during_playback(&c).barge_in_triggered);
        }

        // 4. Codex Blocker #1b + R2 misaligned-offset regressions:
        //    (a) Both exact Round 2 misaligned 64 ms silence patterns (20 ms offset chunks 7..24
        //        at -24 dBFS and 40 ms offset chunks 25..42 at -14 dBFS) MUST reject because any
        //        gap containing an unvoiced chunk enforces the strict 48 ms consonant bridge.
        for &(offset_ms, start_idx, target_dbfs) in &[
            (0usize, 7usize, -24.0f32),
            (0usize, 7usize, -14.0f32),
            (20usize, 7usize, -24.0f32),
            (40usize, 25usize, -14.0f32),
        ] {
            if strong_chunks.len() < start_idx + 18 {
                continue;
            }
            vad.reset();
            let mut stream: Vec<i16> = vec![0i16; (VAD_SAMPLE_RATE as usize * offset_ms) / 1000];
            for chunk in strong_chunks.iter().skip(start_idx).take(9) {
                stream.extend_from_slice(&scale_to_dbfs(chunk, target_dbfs));
            }
            stream.extend(std::iter::repeat_n(0i16, (VAD_SAMPLE_RATE as usize * 64) / 1000));
            for chunk in strong_chunks.iter().skip(start_idx + 9).take(9) {
                stream.extend_from_slice(&scale_to_dbfs(chunk, target_dbfs));
            }
            for frame in stream.chunks(FRAME_SAMPLES) {
                assert!(
                    !vad.feed_during_playback(frame).barge_in_triggered,
                    "two 144 ms bursts at {target_dbfs} dBFS (start={start_idx}, offset={offset_ms} ms) separated by 64 ms silence must not trigger"
                );
            }
        }
        //    (b) 80 ms digital silence guarantees >= 4 full unvoiced 16 ms chunks at EVERY phase
        //        offset (0, 4, 8, 12, 20, 40 ms) and MUST reject at both -24 dBFS and -14 dBFS.
        for target_dbfs in [-24.0f32, -14.0] {
            for offset_ms in [0usize, 4, 8, 12, 20, 40] {
                vad.reset();
                let mut stream: Vec<i16> = vec![0i16; (VAD_SAMPLE_RATE as usize * offset_ms) / 1000];
                for chunk in strong_chunks.iter().skip(7).take(9) {
                    stream.extend_from_slice(&scale_to_dbfs(chunk, target_dbfs));
                }
                stream.extend(std::iter::repeat_n(0i16, (VAD_SAMPLE_RATE as usize * 80) / 1000));
                for chunk in strong_chunks.iter().skip(16).take(9) {
                    stream.extend_from_slice(&scale_to_dbfs(chunk, target_dbfs));
                }
                for frame in stream.chunks(FRAME_SAMPLES) {
                    assert!(
                        !vad.feed_during_playback(frame).barge_in_triggered,
                        "two 144 ms bursts at {target_dbfs} dBFS separated by 80 ms silence (offset={offset_ms} ms) must not trigger"
                    );
                }
            }
        }

        // 4b. Mixed voiced + unvoiced gap exceeding 48 ms (e.g. 48 ms voiced dip + 16 ms silence =
        //     64 ms total) MUST hard-reset to 0.
        vad.reset();
        for chunk in strong_chunks.iter().take(10) {
            let c = scale_to_dbfs(chunk, -22.0);
            assert!(!vad.feed_during_playback(&c).barge_in_triggered);
        }
        for chunk in strong_chunks.iter().skip(10).take(3) {
            let dip = scale_to_dbfs(chunk, -36.0);
            assert!(!vad.feed_during_playback(&dip).barge_in_triggered);
        }
        assert!(vad.barge_in_speech_ms() > 0, "48 ms voiced dip stays bridged");
        assert!(!vad.feed_during_playback(&silence_chunk).barge_in_triggered);
        assert_eq!(
            vad.barge_in_speech_ms(),
            0,
            "mixed 48 ms voiced dip + 16 ms unvoiced silence (64 ms > 48 ms) must hard-reset"
        );

        // 5. Codex Blocker #1c: 256 synthetic baby coos matching `train_mww_wakeword.py:763`
        //    MUST produce 0/256 false barge-in triggers!
        let mut baby_fp = 0usize;
        for seed in 0u64..256 {
            vad.reset();
            let mut rng = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let mut next_f32 = || -> f32 {
                rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                ((rng >> 40) as f32) / ((1u64 << 24) as f32)
            };
            let f0_base = 360.0 + 200.0 * next_f32();
            let f0_mod = 40.0 + 80.0 * next_f32();
            let f0_rate = 1.2 + 2.0 * next_f32();
            let syl_rate = 2.5 + 3.0 * next_f32();
            let n = VAD_SAMPLE_RATE as usize * 2; // 2.0 s clip
            let mut ph = 0.0f32;
            let mut ph1 = 0.0f32;
            let mut ph2 = 0.0f32;
            let mut pcm = Vec::with_capacity(n);
            for i in 0..n {
                let t = i as f32 / VAD_SAMPLE_RATE as f32;
                let f0 = f0_base + f0_mod * (TAU * f0_rate * t).sin();
                let f1 = 900.0 + 350.0 * (TAU * 2.4 * t).sin();
                let f2 = 2400.0 + 600.0 * (TAU * 1.9 * t).cos();
                ph += TAU * f0 / VAD_SAMPLE_RATE as f32;
                ph1 += TAU * f1 / VAD_SAMPLE_RATE as f32;
                ph2 += TAU * f2 / VAD_SAMPLE_RATE as f32;
                let syl = (TAU * syl_rate * t).sin().max(0.0).powf(0.7);
                let white = (next_f32() * 2.0 - 1.0) * 0.01;
                let s = ((0.35 * ph.sin() + 0.30 * ph1.sin() + 0.18 * ph2.sin()) * syl * 0.40 + white)
                    .clamp(-0.95, 0.95);
                pcm.push((s * 32767.0).round() as i16);
            }
            let mut hit = false;
            for frame in pcm.chunks_exact(FRAME_SAMPLES) {
                hit |= vad.feed_during_playback(frame).barge_in_triggered;
            }
            if hit {
                baby_fp += 1;
            }
        }
        assert_eq!(baby_fp, 0, "synthetic baby coos must produce 0/256 false barge-ins");

        // 6. Codex Blocker #2: MediaBargeInGuard (260 ms, -30 dBFS) and default (220 ms) MUST
        //    enforce their exact configured duration & RMS floor even on loud -14 dBFS speech.
        let media_cfg = VadConfig::for_media_barge_in();
        assert_eq!(media_cfg.barge_in_min_speech_ms, 260);
        assert!((media_cfg.barge_in_min_rms_dbfs - -30.0).abs() < f32::EPSILON);
        let mut media_vad = NeuralVad::new(media_cfg);
        media_vad.seed_noise_floor_dbfs(-34.0);
        for chunk in strong_chunks.iter().take(15) {
            // 15 chunks = 240 ms < 260 ms media minimum
            let c = scale_to_dbfs(chunk, -14.0);
            assert!(
                !media_vad.feed_during_playback(&c).barge_in_triggered,
                "for_media_barge_in() must enforce full 260 ms even at -14 dBFS"
            );
        }
        // In a seeded -34 dBFS kitchen, effective media barge-in threshold must stay >= -26 dBFS
        // even after AEC3 squelches frames to digital silence during playback.
        media_vad.reset();
        media_vad.seed_noise_floor_dbfs(-34.0);
        for _ in 0..40 {
            let _ = media_vad.feed_during_playback(&silence_chunk);
        }
        assert!(
            (media_vad.noise_floor_dbfs() - -34.0).abs() < 0.01,
            "feed_during_playback must keep seeded -34 dBFS kitchen floor frozen under AEC3 squelch"
        );
        for chunk in strong_chunks.iter().take(20) {
            let sub_kitchen = scale_to_dbfs(chunk, -28.0);
            let upd = media_vad.feed_during_playback(&sub_kitchen);
            assert!(
                !upd.barge_in_triggered,
                "-28 dBFS echo burst below seeded -26 dBFS kitchen media floor must not trigger"
            );
            assert!(
                upd.barge_in_threshold_dbfs.is_some_and(|t| t >= -26.01),
                "expected seeded kitchen media floor >= -26 dBFS, got {:?}",
                upd.barge_in_threshold_dbfs
            );
        }
        let mut default_vad = NeuralVad::default();
        for chunk in strong_chunks.iter().take(13) {
            // 13 chunks = 208 ms < 220 ms default minimum
            let c = scale_to_dbfs(chunk, -14.0);
            assert!(
                !default_vad.feed(&c).barge_in_triggered,
                "VadConfig::default() must enforce full 220 ms even at -14 dBFS"
            );
        }
    }
}
