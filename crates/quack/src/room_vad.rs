// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Local interruption evidence from post-echo-cancellation frames. Silero runs
//! only on an armed interruption or an unconfirmed follow-up. Ordinary capture,
//! endpointing and idle wake gating retain their timing without the runtime.

use audio::{Level, NeuralVad, VadConfig, VadFrameUpdate};
use wakeword::SileroVad;

const WINDOW: usize = 512;
const WINDOW_MS: u32 = 32;
const MIN_CONFIDENCE: f32 = 0.90;
const FLOOR_DBFS: f32 = -39.0;
const FLOOR_MARGIN_DB: f32 = 8.0;
const FOLLOWUP_FLOOR_DBFS: f32 = -45.0;
const FOLLOWUP_MARGIN_DB: f32 = 4.5;
pub const MIN_SPEECH_MS: u32 = 6 * WINDOW_MS;

/// A delayed confirmation can cut the beginning off a soft request. Keep
/// the previous 560 ms lookback and extend it through connected syllables
/// only. The entire local ring stays below half the steady uplink budget.
pub const FOLLOWUP_RING_FRAMES: usize = 64;
pub fn followup_frames(voiced: impl DoubleEndedIterator<Item = bool>, local: bool) -> usize {
    const USUAL: usize = 28;
    if !local {
        return USUAL;
    }
    (phrase_frames(voiced) + 6).clamp(USUAL, FOLLOWUP_RING_FRAMES)
}

/// Count backwards to the earliest connected syllable. A pause wider than
/// 120 ms separates an earlier sound from the current speech.
pub(crate) fn phrase_frames(voiced: impl DoubleEndedIterator<Item = bool>) -> usize {
    let mut length = 0;
    let mut gap = 0;
    for (i, human) in voiced.rev().enumerate() {
        if human {
            length = i + 1;
            gap = 0;
        } else if length > 0 {
            gap += 1;
            if gap > 6 {
                break;
            }
        }
    }
    length
}

#[derive(Default)]
struct Evidence {
    streak: u32,
    gap: bool,
    voiced: bool,
}

impl Evidence {
    fn observe(&mut self, probability: f32, rms: f32, floor: f32) -> bool {
        self.voiced = probability >= MIN_CONFIDENCE && rms.is_finite() && rms >= floor;
        if self.voiced {
            self.streak = self.streak.saturating_add(WINDOW_MS);
            self.gap = false;
        } else if self.gap {
            self.streak = 0;
        } else {
            self.gap = true;
        }
        self.voiced && self.streak >= MIN_SPEECH_MS
    }
}

struct Stream {
    model: SileroVad,
    pending: [i16; WINDOW],
    used: usize,
    evidence: Evidence,
}

impl Stream {
    fn reset(&mut self) {
        self.model.reset();
        self.evidence = Evidence::default();
        self.pending.fill(0);
        self.used = 0;
    }

    fn feed(
        &mut self,
        mut samples: &[i16],
        floor: f32,
        mut update: VadFrameUpdate,
    ) -> Option<VadFrameUpdate> {
        // Never let a 16 ms first-stage flag interrupt before a full recurrent
        // window. A single missing consonant window can bridge two vowels.
        update.barge_in_triggered = false;
        update.barge_in_threshold_dbfs = Some(floor);
        update.peak_prob = 0.0;
        while !samples.is_empty() {
            let n = samples.len().min(WINDOW - self.used);
            self.pending[self.used..self.used + n].copy_from_slice(&samples[..n]);
            samples = &samples[n..];
            self.used += n;
            if self.used == WINDOW {
                self.used = 0;
                let probability = self.model.predict(&self.pending)?;
                let rms = Level::of(&self.pending).rms_dbfs;
                update.barge_in_triggered |= self.evidence.observe(probability, rms, floor);
                update.peak_prob = update.peak_prob.max(probability);
            }
        }
        update.barge_in_streak_ms = self.evidence.streak;
        Some(update)
    }
}

pub struct RoomVad {
    base: NeuralVad,
    stream: Option<Box<Stream>>,
    extension_ms: u32,
}

impl RoomVad {
    pub fn new(cfg: VadConfig) -> Self {
        let stream = SileroVad::open(None).ok().map(|model| {
            Box::new(Stream {
                model,
                pending: [0; WINDOW],
                used: 0,
                evidence: Evidence::default(),
            })
        });
        let this = Self {
            base: NeuralVad::new(cfg),
            stream,
            extension_ms: cfg.followup_min_speech_ms,
        };
        log::info!(event="quack_interruption_detector", detector=this.detector();
            "Initialized local interruption detector");
        this
    }

    #[cfg(any(test, feature = "qa"))]
    pub fn without_runtime(cfg: VadConfig) -> Self {
        Self {
            base: NeuralVad::new(cfg),
            stream: None,
            extension_ms: cfg.followup_min_speech_ms,
        }
    }

    pub fn is_recurrent(&self) -> bool {
        self.stream.is_some()
    }

    pub fn detector(&self) -> &'static str {
        if self.is_recurrent() {
            "silero_v6_3"
        } else {
            "earshot"
        }
    }

    pub fn reset(&mut self) {
        self.base.reset();
        if let Some(stream) = self.stream.as_mut() {
            stream.reset();
        }
    }

    pub fn feed_armed(&mut self, samples: &[i16], tts: bool) -> VadFrameUpdate {
        self.refine(samples, tts, false)
    }

    /// Guard the very first uplink of a follow-up. The duplex controller owns
    /// the two confirmation durations. After confirmation, the ordinary VAD
    /// has already seen every sample and takes over endpointing immediately.
    pub fn feed_followup(&mut self, samples: &[i16], echo_tail: bool) -> VadFrameUpdate {
        self.refine(samples, echo_tail, true)
    }

    fn refine(&mut self, samples: &[i16], echo: bool, followup: bool) -> VadFrameUpdate {
        let update = if echo {
            self.base.feed_during_playback(samples)
        } else {
            self.base.feed(samples)
        };
        let floor = if followup {
            (self.base.noise_floor_dbfs() + FOLLOWUP_MARGIN_DB).max(FOLLOWUP_FLOOR_DBFS)
        } else {
            (self.base.noise_floor_dbfs() + FLOOR_MARGIN_DB).max(FLOOR_DBFS)
        };
        if let Some(stream) = self.stream.as_mut() {
            if let Some(mut verified) = stream.feed(samples, floor, update) {
                if followup {
                    verified.sustained_speech_ms = stream.evidence.streak;
                    verified.followup_speech_triggered =
                        stream.evidence.streak >= self.extension_ms;
                    verified.barge_in_triggered = false;
                }
                return verified;
            }
            // Fail back once. The first-stage detector has seen every frame,
            // including this one. Never reload a model in the capture loop.
            self.stream = None;
            log::warn!(event="quack_interruption_detector_fallback",detector="earshot";
                "Recurrent speech scoring unavailable");
        }
        update
    }

    pub fn interruption_voiced(&self) -> bool {
        self.stream
            .as_ref()
            .map_or_else(|| self.base.last_chunk_voiced(), |s| s.evidence.voiced)
    }

    /// A lower-cost candidate can preserve an opening consonant in RAM.
    /// Only the sustained high-confidence streak can cause an uplink.
    pub fn followup_candidate(&self) -> bool {
        self.base.last_chunk_voiced() || self.interruption_voiced()
    }

    pub fn barge_in_speech_ms(&self) -> u32 {
        self.stream
            .as_ref()
            .map_or_else(|| self.base.barge_in_speech_ms(), |s| s.evidence.streak)
    }

    // Preserve the listening path separately from active speaker interruption.
    pub fn feed(&mut self, samples: &[i16]) -> VadFrameUpdate {
        self.base.feed(samples)
    }
    pub fn feed_during_playback(&mut self, samples: &[i16]) -> VadFrameUpdate {
        self.base.feed_during_playback(samples)
    }
    pub fn last_chunk_voiced(&self) -> bool {
        self.base.last_chunk_voiced()
    }
    pub fn noise_floor_dbfs(&self) -> f32 {
        self.base.noise_floor_dbfs()
    }
    pub fn seed_noise_floor_dbfs(&mut self, db: f32) {
        self.base.seed_noise_floor_dbfs(db)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_confirmation_keeps_connected_words_without_reviving_an_earlier_aside() {
        let mut samples = [true; 64];
        samples[8..15].fill(false);
        samples[35..41].fill(false);
        assert_eq!(followup_frames(samples.into_iter(), true), 49 + 6);
        assert_eq!(followup_frames(samples.into_iter(), false), 28);
        samples[41] = false;
        assert_eq!(followup_frames(samples.into_iter(), true), 28);
        assert_eq!(followup_frames([false; 64].into_iter(), true), 28);
        assert_eq!(followup_frames([true; 90].into_iter(), true), 64);
    }

    #[test]
    fn one_gap_joins_syllables_but_two_gaps_reset_and_a_loud_bump_never_suffices() {
        let mut evidence = Evidence::default();
        for _ in 0..50 {
            assert!(!evidence.observe(0.1, -8., -35.));
            assert!(!evidence.observe(0.99, -42., -35.));
        }
        for _ in 0..5 {
            assert!(!evidence.observe(0.99, -30., -35.));
        }
        assert!(!evidence.observe(0.0, -30., -35.));
        assert!(!evidence.observe(0.0, -30., -35.));
        assert_eq!(evidence.streak, 0);
        for _ in 0..5 {
            assert!(!evidence.observe(0.99, -30., -35.));
        }
        assert!(!evidence.observe(0.2, -35., -35.));
        assert!(evidence.observe(0.99, -30., -35.));
        assert!(!evidence.observe(0.99, f32::NAN, -35.));
    }
}

#[cfg(all(test, any(feature = "webrtc-system", feature = "webrtc")))]
#[path = "room_vad/acoustic_tests.rs"]
mod acoustic_tests;
