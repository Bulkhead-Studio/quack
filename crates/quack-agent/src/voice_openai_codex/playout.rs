// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! A settled tool and an audible answer have independent lifetimes. A late
//! native handoff may claim a queued answer, but can never repeat the action.
//! The ordered data channel can close before the first unordered Opus packet.

use super::{ASSISTANT_TURN_DONE_DEFER, MUTED_TURN_SPEAK_MAX_WAIT, POST_EOS_RESPONSE_TIMEOUT};
use std::time::Instant;

/// RFC 3550 §5.1 and RFC 7587 §4.1. Opus time advances through a
/// microphone pause. Keep coalesced pre-roll frames contiguous and ignore
/// scheduler jitter, but do not compress an entire answer into a single tick.
#[derive(Default)]
pub(super) struct UplinkClock {
    origin: Option<Instant>,
    frames: u64,
}

impl UplinkClock {
    pub fn next(&mut self, at: Instant) -> u64 {
        let origin = *self.origin.get_or_insert(at);
        let elapsed = at.saturating_duration_since(origin);
        let wall_frames = ((elapsed.as_millis() + 10) / 20) as u64;
        if wall_frames > self.frames.saturating_add(3) {
            self.frames = wall_frames;
        }
        let pts = self.frames.wrapping_mul(super::OPUS_RTP_TICKS_PER_20MS);
        self.frames = self.frames.wrapping_add(1);
        pts
    }
}

#[cfg(test)]
#[test]
fn opus_capture_clock_preserves_pauses_and_never_skips_pre_roll() {
    use std::time::Duration;
    let origin = Instant::now();
    let mut clock = UplinkClock::default();
    let mut stamp = |ms| clock.next(origin + Duration::from_millis(ms));
    // Coalescing, jitter and an idle speaker interval of almost two seconds.
    for (ms, frame) in [
        (0, 0),
        (0, 1),
        (0, 2),
        (61, 3),
        (129, 4),
        (129, 5),
        (2000, 100),
        (2020, 101),
    ] {
        assert_eq!(stamp(ms), frame * 960);
    }
    for i in 0..100 {
        assert_eq!(stamp(2030), (102 + i) * 960);
    }
    assert_eq!(stamp(2040), 202 * 960);
    assert_eq!(stamp(7000), 350 * 960);
}

/// A successful write only means SCTP accepted the text. Never infer that
/// the room has heard it. In particular, do not let a late caption erase a
/// close or let that close retire audio still crossing the other transport.
pub(super) struct Playout {
    sent: Instant,
    expected_caption: Option<String>,
    started: bool,
    early_close: bool,
}

impl Playout {
    pub fn new(now: Instant, spoken: &str) -> Self {
        Self {
            sent: now,
            expected_caption: Some(super::normalize_utterance_key(spoken)),
            started: false,
            early_close: false,
        }
    }

    /// The previous muted answer may still close after this append.
    /// Never promote its unrelated final caption or the same caption twice.
    pub fn accept_final(&mut self, text: &str, streamed: bool) -> bool {
        if streamed {
            self.expected_caption = None;
            return false;
        }
        if self.expected_caption.as_ref().is_some_and(|expected| {
            !expected.is_empty() && *expected == super::normalize_utterance_key(text)
        }) {
            self.expected_caption = None;
            return true;
        }
        false
    }

    pub fn early_close(&self) -> bool {
        self.early_close
    }

    pub fn close(&mut self, now: Instant) -> Instant {
        self.early_close = !self.started;
        let drained = now + ASSISTANT_TURN_DONE_DEFER;
        if self.early_close {
            // This is an upper bound, not a delay on the ordinary audible path.
            drained.max(self.sent + MUTED_TURN_SPEAK_MAX_WAIT)
        } else {
            drained
        }
    }

    pub fn packet(&mut self, now: Instant) -> Option<Instant> {
        self.started = true;
        // Once a close raced ahead of speech, the old deadline is no longer
        // meaningful. Keep the tail, even for a reply longer than the hold.
        self.early_close
            .then(|| (now + ASSISTANT_TURN_DONE_DEFER).min(self.sent + POST_EOS_RESPONSE_TIMEOUT))
    }
}

use std::collections::VecDeque;

const MAX_SEALED_INTERVALS: usize = 16;
const MAX_OBSERVED_INTERVALS: usize = 16;

/// Transcript intervals and finalized user turns share the provider's monotonic
/// session timeline. Only suppress deltas wholly contained in a sealed interval.
/// Untimed packets still use the bridge's existing correction and echo checks.
#[derive(Default)]
pub(super) struct InputTimeline {
    sealed: VecDeque<(u64, u64)>,
    observed: Vec<(u64, u64)>,
}

impl InputTimeline {
    fn interval(value: &serde_json::Value) -> Option<(u64, u64)> {
        let start = value["start_ms"].as_u64()?;
        let end = value["end_ms"].as_u64()?;
        (start < end).then_some((start, end))
    }

    fn push_sealed(&mut self, interval: (u64, u64)) {
        if self.sealed.len() >= MAX_SEALED_INTERVALS {
            self.sealed.pop_front();
        }
        self.sealed.push_back(interval);
    }

    pub fn observe(&mut self, value: &serde_json::Value) {
        let Some((start, end)) = Self::interval(value).or_else(|| Self::interval(&value["item"]))
        else {
            return;
        };
        // Merge ONLY overlapping/adjacent observations so disjoint spans (e.g. speech
        // 100..500 + punctuation 890..900) never bridge and seal an unobserved gap (550..880).
        if let Some(slot) = self
            .observed
            .iter_mut()
            .find(|&&mut (s, e)| start <= e && end >= s)
        {
            slot.0 = slot.0.min(start);
            slot.1 = slot.1.max(end);
        } else {
            if self.observed.len() >= MAX_OBSERVED_INTERVALS {
                self.observed.remove(0);
            }
            self.observed.push((start, end));
        }
    }

    pub fn clear_observed(&mut self) {
        self.observed.clear();
    }

    pub fn seal(&mut self, value: &serde_json::Value) {
        if let Some(interval) = Self::interval(value) {
            self.push_sealed(interval);
            self.observed.clear();
        }
    }

    /// Seal only the observed user-transcript ranges on a native delegation or direct close.
    /// Never extend into unobserved future timestamps or bridge gaps between disjoint deltas,
    /// so delayed correction or withdrawal deltas remain eligible.
    pub fn seal_delegated(&mut self) {
        for (start, end) in std::mem::take(&mut self.observed) {
            if start < end {
                self.push_sealed((start, end));
            }
        }
    }

    pub fn covered(&self, value: &serde_json::Value) -> bool {
        let Some((a, b)) = Self::interval(value).or_else(|| Self::interval(&value["item"])) else {
            return false;
        };
        self.sealed
            .iter()
            .any(|&(start, end)| a >= start && b <= end)
    }

    /// Returns `true` when `value` carries a provider audio interval strictly at or after the
    /// latest sealed turn end, proving it is a fresh utterance rather than a lexical echo.
    pub fn is_fresh_after_sealed(&self, value: &serde_json::Value) -> bool {
        let Some(max_end) = self.sealed.iter().map(|&(_, end)| end).max() else {
            return false;
        };
        Self::interval(value)
            .or_else(|| Self::interval(&value["item"]))
            .is_some_and(|(a, _)| a >= max_end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    #[test]
    fn untimed_or_adjacent_corrections_remain_eligible() {
        let mut input = InputTimeline::default();
        input.seal(&json!({"start_ms":700,"end_ms":1600}));
        assert!(input.covered(&json!({"item":{"start_ms":1400,"end_ms":1600}})));
        assert!(input.covered(&json!({"start_ms":700,"end_ms":1000})));
        for fresh in [
            json!({}),
            json!({"start_ms":1600,"end_ms":1800}),
            json!({"start_ms":1400,"end_ms":1700}),
            json!({"end_ms":1600}),
            json!({"start_ms":1300,"end_ms":1250}),
        ] {
            assert!(!input.covered(&fresh));
        }
    }

    #[test]
    fn only_the_first_matching_final_can_supply_a_missing_caption() {
        let mut answer = Playout::new(Instant::now(), "הנה הצליל.");
        assert!(!answer.accept_final("An old answer", false));
        assert!(answer.accept_final("הנה הצליל!", false));
        assert!(!answer.accept_final("הנה הצליל!", false));
        let mut answer = Playout::new(Instant::now(), "Вот кошка.");
        assert!(!answer.accept_final("Вот кошка.", true));
        assert!(!answer.accept_final("Вот кошка.", false));
    }

    #[test]
    fn a_normal_close_keeps_the_drain_and_a_raced_close_is_finite() {
        let now = Instant::now();
        let mut reply = Playout::new(now, "Here is your answer.");
        assert_eq!(reply.packet(now), None);
        assert_eq!(reply.close(now), now + ASSISTANT_TURN_DONE_DEFER);
        let mut reply = Playout::new(now, "Here is your answer.");
        assert_eq!(reply.close(now), now + MUTED_TURN_SPEAK_MAX_WAIT);
        let delayed = now + Duration::from_millis(380);
        assert_eq!(
            reply.packet(delayed),
            Some(delayed + ASSISTANT_TURN_DONE_DEFER)
        );
        let cap = now + POST_EOS_RESPONSE_TIMEOUT;
        assert_eq!(reply.packet(cap), Some(cap));
    }

    #[test]
    fn multi_turn_sealed_intervals_stay_covered_and_disjoint_repeats_are_fresh() {
        let mut input = InputTimeline::default();
        input.observe(&json!({"start_ms": 500, "end_ms": 1400}));
        // Disjoint trailing punctuation at 1850..1900 must NOT bridge and seal the 1450..1800 gap!
        input.observe(&json!({"start_ms": 1850, "end_ms": 1900}));
        input.seal_delegated();
        assert!(!input.covered(&json!({"start_ms": 1450, "end_ms": 1800})));
        assert!(input.covered(&json!({"start_ms": 500, "end_ms": 1400})));
        assert!(input.covered(&json!({"start_ms": 1850, "end_ms": 1900})));
        // Turn B is strictly after Turn A's sealed end -> fresh repeat!
        let turn_b = json!({"start_ms": 2000, "end_ms": 2800});
        assert!(!input.covered(&turn_b));
        assert!(input.is_fresh_after_sealed(&turn_b));
        input.observe(&turn_b);
        input.seal_delegated();
        // Late fragment from Turn A MUST remain covered even after Turn B sealed!
        assert!(input.covered(&json!({"start_ms": 800, "end_ms": 1200})));
        assert!(input.covered(&json!({"start_ms": 2100, "end_ms": 2700})));
        // Turn C starting after Turn B is fresh again.
        assert!(input.is_fresh_after_sealed(&json!({"start_ms": 3000, "end_ms": 3400})));
        assert!(!input.is_fresh_after_sealed(&json!({"start_ms": 2500, "end_ms": 3100})));
    }
}
