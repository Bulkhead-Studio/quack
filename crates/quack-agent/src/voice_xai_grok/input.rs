// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Scope independently delivered VAD, ASR and response events to one input.
//! Named items use provider IDs. After an interrupt, anonymous input needs
//! a new endpoint or commit before it can authorize an assistant action.
//! A local interrupt keeps an item the provider opened after the latest response.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

const MAX_TRACKED_INPUT_ITEMS: usize = 64;
const MAX_ITEM_BYTES: usize = 256;
/// Bound incremental ASR completion revisions delivered for the same active `item_id`.
const MAX_DELIVERED_REVISIONS: u8 = 8;
/// Grace window after `speech_stopped`/`committed` when no provider response output has arrived.
const EARLY_FINAL_FALLBACK_DELAY: Duration = Duration::from_millis(1500);
/// Short post-endpoint grace for genuine ASR revisions when provider response output already
/// arrived before `speech_stopped`, bounded well inside `PendingRecognition`'s 800 ms wait.
const POST_RESPONSE_REVISION_GRACE: Duration = Duration::from_millis(150);
const POST_RESPONSE_FALLBACK_BUDGET: Duration =
    Duration::from_millis(crate::voice::room::MAX_RECOGNITION_WAIT_MS.saturating_sub(250));

#[derive(Default, Clone, Copy)]
enum Evidence {
    #[default]
    Any,
    IdOrBoundary,
    Boundary,
}

#[derive(Default)]
struct Input {
    id: Option<String>,
    started: bool,
    stopped: bool,
    committed: bool,
    transcribed: bool,
    provisional: bool,
    early_final: Option<String>,
    response_output_at: Option<Instant>,
    fallback_at: Option<Instant>,
    delivered: bool,
    delivered_text: Option<String>,
    revisions: u8,
    completed: bool,
    required: Evidence,
}

#[derive(Default)]
enum Response {
    #[default]
    Idle,
    Running(u64),
    Interrupted,
}

#[derive(Default)]
pub(super) struct GrokInputAsrState {
    epoch: u64,
    active: Option<Input>,
    superseded_item_ids: VecDeque<String>,
    after_interrupt: Option<Evidence>,
    response: Response,
}

/// Only this closed set of reasons may be logged. No transcript or item ID.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum RejectedFinal {
    Interrupted,
    Oversized,
    Retired,
    OtherItem,
    Delivered,
    Closed,
    MissingBoundary,
}

impl GrokInputAsrState {
    fn stale(&self, id: Option<&str>) -> bool {
        id.is_some_and(|s| {
            s.len() > MAX_ITEM_BYTES || self.superseded_item_ids.iter().any(|old| old == s)
        })
    }

    fn remember(&mut self, id: String) {
        if self.stale(Some(&id)) {
            return;
        }
        if self.superseded_item_ids.len() == MAX_TRACKED_INPUT_ITEMS {
            self.superseded_item_ids.pop_front();
        }
        self.superseded_item_ids.push_back(id);
    }

    fn retire(&mut self, interrupt: bool) -> Evidence {
        let Some(previous) = self.active.take() else {
            return self.after_interrupt.take().unwrap_or(if interrupt {
                Evidence::IdOrBoundary
            } else {
                Evidence::Any
            });
        };
        let unknown = previous.id.is_none() && !previous.transcribed;
        if let Some(id) = previous.id {
            self.remember(id);
        }
        if unknown {
            Evidence::Boundary
        } else if interrupt || !previous.transcribed {
            Evidence::IdOrBoundary
        } else {
            Evidence::Any
        }
    }

    fn open(&mut self, id: Option<&str>, required: Evidence) {
        self.epoch = self.epoch.wrapping_add(1);
        self.after_interrupt = None;
        self.active = Some(Input {
            id: id.map(str::to_owned),
            required,
            ..Input::default()
        });
    }

    pub(super) fn on_speech_started(
        &mut self,
        id: Option<&str>,
        barge: bool,
        speaking: bool,
    ) -> bool {
        if self.stale(id)
            || id.is_some() && self.active.as_ref().and_then(|a| a.id.as_deref()) == id
        {
            return false;
        }
        let underway = speaking || matches!(self.response, Response::Running(_));
        let unknown = self.active.is_none() && underway;
        let required = self.retire(barge);
        if barge && underway {
            self.response = Response::Interrupted;
        }
        self.open(
            id,
            if unknown {
                Evidence::Boundary
            } else {
                required
            },
        );
        self.active.as_mut().expect("started an input").started = true;
        true
    }

    /// True when server VAD has opened an active speech segment (`speech_started`)
    /// that has not yet been closed by `speech_stopped`, `committed`, `delivered`,
    /// or a started response (`response.created`).
    pub(super) fn has_open_speech(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.started && !a.stopped && !a.committed && !a.delivered)
    }

    /// While VAD is open the peer can send several completed snapshots.
    /// The last one survives until the speech boundary, unless a newer
    /// update or an interruption replaces it. Updates alone never qualify.
    pub(super) fn partial(&mut self, id: Option<&str>, text: &str, completed: bool) -> bool {
        if self.stale(id) || self.after_interrupt.is_some() {
            return false;
        }
        let Some(active) = &mut self.active else {
            return false;
        };
        if active.delivered
            || matches!((active.id.as_deref(), id), (Some(a), Some(b)) if a != b)
            || (active.id.is_some() && id.is_none() && !matches!(active.required, Evidence::Any))
        {
            return false;
        }
        if !completed {
            // A live update supersedes any earlier provisional completed snapshot,
            // even after response.created or endpoint; updates alone never qualify.
            active.early_final = None;
            active.fallback_at = None;
        }
        if !active.started || active.stopped || active.committed || active.completed {
            return false;
        }
        active.early_final =
            (completed && !text.is_empty() && text.len() <= 16 * 1024).then(|| text.to_owned());
        if active.early_final.is_some() {
            active.provisional = true;
        }
        true
    }

    /// Output before the final limits recognition wait. Output after the
    /// final rules out a second, locally spoken answer.
    pub(super) fn on_response_output(&mut self) {
        self.on_response_output_at(Instant::now());
    }

    fn on_response_output_at(&mut self, now: Instant) {
        if let Some(active) = self.active.as_mut() {
            let output_at = *active.response_output_at.get_or_insert(now);
            // WHY: a wordless terminal reply after the endpoint cannot carry the held
            // final, and the bridge waits only MAX_RECOGNITION_WAIT_MS for words.
            if let Some(at) = active.fallback_at.as_mut() {
                *at = (*at).min(output_at + POST_RESPONSE_FALLBACK_BUDGET);
            }
        }
    }

    pub(super) fn fallback_at(&self) -> Option<Instant> {
        self.active.as_ref()?.fallback_at
    }

    /// Normally there is a final revision after speech_stopped. A peer that
    /// supplies only an early completion still needs a bounded path to finish.
    pub(super) fn take_early_final(&mut self) -> Option<String> {
        let active = self.active.as_mut()?;
        active.fallback_at.take()?;
        let text = active.early_final.take()?;
        active.provisional = false;
        active.delivered = true;
        active.delivered_text = Some(text.clone());
        Some(text)
    }

    pub(super) fn is_identical_to_delivered(&self, item_id: Option<&str>, text: &str) -> bool {
        let Some(active) = self.active.as_ref() else {
            return false;
        };
        if !active.delivered
            || matches!((active.id.as_deref(), item_id), (Some(a), Some(b)) if a != b)
        {
            return false;
        }
        let next_words = normalized_asr_words(text.trim());
        if next_words.is_empty() {
            return false;
        }
        active
            .delivered_text
            .as_deref()
            .is_some_and(|prev| normalized_asr_words(prev) == next_words)
    }

    pub(super) fn finish_transcription(&mut self, text: &str) {
        if let Some(active) = self.active.as_mut() {
            active.delivered = true;
            active.delivered_text = Some(text.trim().to_owned());
            active.provisional = false;
            active.fallback_at = None;
            active.early_final = None;
        }
    }

    pub(super) fn retract_early_final(&mut self, id: Option<&str>) {
        if self.stale(id) {
            return;
        }
        if let Some(active) = self.active.as_mut()
            && (id.is_none() || active.id.as_deref() == id)
        {
            active.early_final = None;
            active.fallback_at = None;
        }
    }

    pub(super) fn on_speech_stopped(&mut self, id: Option<&str>) -> bool {
        self.boundary_at(id, None, false, Instant::now())
    }

    pub(super) fn on_committed(&mut self, id: Option<&str>, previous: Option<&str>) -> bool {
        self.boundary_at(id, previous, true, Instant::now())
    }

    fn boundary_at(
        &mut self,
        id: Option<&str>,
        previous: Option<&str>,
        commit: bool,
        now: Instant,
    ) -> bool {
        // Validate this event before its back-reference can affect the active turn.
        if self.stale(id) {
            return false;
        }
        if let Some(p) = previous
            && Some(p) != id
            && !self.stale(Some(p))
        {
            self.remember(p.to_owned());
        }
        let mut replace = self.active.is_none();
        if let Some(active) = self.active.as_mut() {
            let seen = if commit {
                active.committed
            } else {
                active.stopped
            };
            if id.is_some() && active.id.as_deref() == id {
                if seen {
                    return false;
                }
            } else {
                replace = (active.id.is_some() && id.is_some())
                    || seen
                    || (active.completed && active.transcribed && !active.provisional);
            }
        }
        if replace {
            self.retire(false);
            self.open(id, Evidence::Any);
        }
        let active = self.active.as_mut().expect("boundary opens an input");
        if active.id.is_none() {
            active.id = id.map(str::to_owned);
        }
        if commit {
            active.committed = true;
        } else {
            active.stopped = true;
        }
        active.required = Evidence::Any;
        if active.early_final.is_some() {
            let target = match active.response_output_at {
                Some(output_at) => {
                    (now + POST_RESPONSE_REVISION_GRACE).min(output_at + POST_RESPONSE_FALLBACK_BUDGET)
                }
                None => now + EARLY_FINAL_FALLBACK_DELAY,
            };
            active.fallback_at = Some(match active.fallback_at {
                Some(existing) => existing.min(target),
                None => target,
            });
        }
        true
    }

    pub(super) fn on_local_interrupt(&mut self, speaking: bool) {
        let underway = speaking || matches!(self.response, Response::Running(_));
        // WHY: provider VAD opened this item after the latest response began, so a
        // late local barge-in confirms the same utterance. Retiring it would drop the
        // user's words while Grok still answers them. Pre-interrupt text stays void.
        if let Some(active) = self.active.as_mut()
            && active.started
            && !(active.stopped || active.committed || active.delivered)
        {
            active.early_final = None;
            active.fallback_at = None;
            if matches!(active.required, Evidence::Any) {
                active.required = Evidence::IdOrBoundary;
            }
            if underway {
                self.response = Response::Interrupted;
            }
            return;
        }
        let unknown = self.active.is_none() && underway;
        let required = self.retire(true);
        self.after_interrupt = Some(if unknown {
            Evidence::Boundary
        } else {
            required
        });
        if underway {
            self.response = Response::Interrupted;
        }
    }

    pub(super) fn on_response_created(&mut self) {
        if let Some(active) = self.active.as_mut() {
            active.started = false;
        }
        self.response = Response::Running(self.epoch);
    }

    pub(super) fn on_response_done(&mut self, aborted: bool, terminal: bool) {
        // A trailing cancellation for the previous response cannot retire the
        // replacement input, even when its transcription has yet to arrive.
        match std::mem::take(&mut self.response) {
            Response::Interrupted => return,
            Response::Running(epoch) if epoch != self.epoch => return,
            _ => {}
        }
        if aborted {
            self.after_interrupt = Some(self.retire(true));
        } else if terminal && let Some(active) = &mut self.active {
            active.completed = true;
        }
    }

    #[cfg(test)]
    pub(super) fn accept_transcription_completed(
        &mut self,
        id: Option<&str>,
    ) -> Result<(), RejectedFinal> {
        self.accept_transcription_completed_text(id, "").map(|_| ())
    }

    /// Accept a `conversation.item.input_audio_transcription.completed` event.
    /// Returns `Ok(false)` on first delivery, or `Ok(true)` when the provider emits a
    /// strict progressive extension of the already-delivered transcript for the exact same
    /// active `item_id` before the turn completes (e.g. `"And what sound does"` ->
    /// `"And what sound does a bus make?"`). Identical duplicates, unrelated replacements
    /// (`"Play a song"` -> `"Set a timer"`), post-turn repeats, and other items stay rejected.
    pub(super) fn accept_transcription_completed_text(
        &mut self,
        id: Option<&str>,
        text: &str,
    ) -> Result<bool, RejectedFinal> {
        if self.after_interrupt.is_some() {
            return Err(RejectedFinal::Interrupted);
        }
        if self.stale(id) {
            return Err(if id.is_some_and(|id| id.len() > MAX_ITEM_BYTES) {
                RejectedFinal::Oversized
            } else {
                RejectedFinal::Retired
            });
        }
        if self.active.is_none() {
            self.open(id, Evidence::Any);
        }
        let active = self.active.as_mut().expect("an input was opened");
        if matches!((active.id.as_deref(), id), (Some(a), Some(b)) if a != b) {
            return Err(RejectedFinal::OtherItem);
        }
        if active.delivered {
            let trimmed = text.trim();
            let same_named_item = id.is_some() && active.id.as_deref() == id;
            // Accept both strict progressive extensions AND in-place morphological/ASR revisions
            // on the exact same active `item_id` (bounded by `MAX_DELIVERED_REVISIONS`, requiring
            // positional lexical continuity > 50% + >= 1 substantive matching word, rejecting
            // identical repeats, shrinkages, and disjoint commands).
            let revises_in_place = active
                .delivered_text
                .as_deref()
                .is_some_and(|prev| is_early_fallback_revision(prev, trimmed));
            let extends_delivered = active
                .delivered_text
                .as_deref()
                .is_some_and(|prev| is_same_item_transcript_extension(prev, trimmed));
            let can_revise = same_named_item
                && !active.completed
                && !matches!(self.response, Response::Interrupted)
                && active.revisions < MAX_DELIVERED_REVISIONS
                && !trimmed.is_empty()
                && (extends_delivered || revises_in_place);
            if can_revise {
                active.revisions = active.revisions.saturating_add(1);
                active.transcribed = true;
                return Ok(true);
            }
            return Err(RejectedFinal::Delivered);
        }
        if active.transcribed && active.completed && !active.provisional {
            return Err(RejectedFinal::Closed);
        }
        match (active.id.as_deref(), id) {
            (None, Some(_)) if matches!(active.required, Evidence::Boundary) => {
                return Err(RejectedFinal::MissingBoundary);
            }
            (None, Some(key)) => active.id = Some(key.to_owned()),
            (_, None) if !matches!(active.required, Evidence::Any) => {
                return Err(RejectedFinal::MissingBoundary);
            }
            _ => {}
        }
        active.transcribed = true;
        Ok(false)
    }
}

fn normalized_asr_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        // Strip Hebrew combining marks while keeping maqaf (U+05BE) and punctuation as separators.
        if matches!(
            ch,
            '\u{0591}'..='\u{05BD}'
                | '\u{05BF}'
                | '\u{05C1}'..='\u{05C2}'
                | '\u{05C4}'..='\u{05C5}'
                | '\u{05C7}'
        ) {
            continue;
        }
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

fn word_revised_in_place(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let max_chars = a.chars().count().max(b.chars().count());
    let min_chars = a.chars().count().min(b.chars().count());
    if min_chars < 3 {
        return false;
    }
    let shared = a
        .chars()
        .zip(b.chars())
        .take_while(|(ca, cb)| ca == cb)
        .count();
    if shared >= 2 && shared * 2 >= max_chars {
        return true;
    }
    if !a.is_ascii() && !b.is_ascii() {
        let a_chars: Vec<char> = a.chars().collect();
        let b_chars: Vec<char> = b.chars().collect();
        if a_chars.len() == b_chars.len() && a_chars.len() >= 4 && a_chars[1..] == b_chars[1..] {
            return true;
        }
        if a_chars.len() == b_chars.len() + 1 && b_chars.len() >= 3 && a_chars[1..] == b_chars[..] {
            return true;
        }
    }
    false
}

/// True when `next` is a genuine post-EOS revision superseding a synthetic `take_early_final()`
/// snapshot on the exact same `item_id`: rejects empty/punctuation-only strings, identical
/// repeats, shortened replacements, and disjoint commands by requiring ordered positional
/// lexical continuity (strict majority of `prev` words matching in place, >= 1 substantive word).
fn is_early_fallback_revision(prev: &str, next: &str) -> bool {
    let prev_words = normalized_asr_words(prev);
    let next_words = normalized_asr_words(next);
    if prev_words.is_empty()
        || next_words.is_empty()
        || next_words == prev_words
        || next_words.len() < prev_words.len()
    {
        return false;
    }
    let mut positional_matches = 0usize;
    let mut substantive_matches = 0usize;
    for (p, n) in prev_words.iter().zip(next_words.iter()) {
        if word_revised_in_place(p, n) {
            positional_matches += 1;
            if p.chars().count() >= 2 {
                substantive_matches += 1;
            }
        }
    }
    positional_matches * 2 > prev_words.len()
        && (substantive_matches >= 1 || prev_words.iter().all(|w| w.chars().count() < 2))
}

/// True only when `next` strictly extends `prev` (appending words and/or completing a
/// truncated final word) on the same provider `item_id`. Rejects identical duplicates,
/// shrinkages, punctuation-only repeats, and disjoint commands.
fn is_same_item_transcript_extension(prev: &str, next: &str) -> bool {
    let prev_words = normalized_asr_words(prev);
    let next_words = normalized_asr_words(next);
    if prev_words.is_empty() || next_words.len() < prev_words.len() || next_words == prev_words {
        return false;
    }
    let last_idx = prev_words.len() - 1;
    if next_words[..last_idx] != prev_words[..last_idx] {
        return false;
    }
    if next_words.len() > prev_words.len() {
        next_words[last_idx].starts_with(&prev_words[last_idx])
    } else {
        next_words[last_idx].starts_with(&prev_words[last_idx])
            && next_words[last_idx].len() > prev_words[last_idx].len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_diagnostics_distinguish_repeated_finals_from_an_unseen_item() {
        let mut input = GrokInputAsrState::default();
        assert!(input.on_speech_stopped(Some("first")));
        input.accept_transcription_completed(Some("first")).unwrap();
        input.finish_transcription("Hello");
        for (item, expected) in [
            ("first", RejectedFinal::Delivered),
            ("second", RejectedFinal::OtherItem),
        ] {
            assert_eq!(
                input.accept_transcription_completed(Some(item)),
                Err(expected)
            );
        }
        assert!(input.on_speech_started(Some("second"), false, false));
        assert_eq!(
            input.accept_transcription_completed(Some("first")),
            Err(RejectedFinal::Retired)
        );
        input
            .accept_transcription_completed(Some("second"))
            .unwrap();
    }

    #[test]
    fn duplicate_or_stale_boundary_cannot_cancel_a_current_response() {
        let mut s = GrokInputAsrState::default();
        assert!(s.on_speech_started(Some("old"), false, false));
        assert!(s.on_speech_stopped(Some("old")));
        assert!(s.on_speech_started(Some("active"), false, false));
        s.on_response_created();
        assert!(!s.on_speech_started(Some("active"), true, true));
        assert!(!s.on_committed(Some("old"), Some("active")));
        assert!(s.accept_transcription_completed(Some("active")).is_ok());
        assert!(s.accept_transcription_completed(Some("old")).is_err());
        assert!(!s.on_speech_started(Some(&"x".repeat(10000)), false, false));
    }

    #[test]
    fn grok_input_asr_state_bounds_history_and_handles_item_ordering_and_repeats() {
        let mut asr = GrokInputAsrState::default();

        // Raw Grok order: ASR arrives before speech_stopped and committed for the same item_id.
        assert!(asr.on_speech_started(Some("i1"), false, false));
        assert!(asr.accept_transcription_completed(Some("i1")).is_ok());
        assert!(asr.on_speech_stopped(Some("i1")));
        assert!(asr.on_committed(Some("i1"), None));
        asr.on_response_created();
        asr.on_response_done(false, true);
        // Duplicate completion after normal turn completion must be rejected.
        assert!(asr.accept_transcription_completed(Some("i1")).is_err());

        // Committed before speech_stopped with repeated item_id + previous_item_id.
        assert!(asr.on_speech_started(Some("i2"), false, false));
        assert!(asr.on_committed(Some("i2"), Some("i1")));
        assert!(asr.on_speech_stopped(Some("i2")));
        // Late out-of-order frames for superseded i1 cannot revive i1.
        assert!(!asr.on_speech_stopped(Some("i1")));
        assert!(!asr.on_committed(Some("i1"), None));
        assert!(!asr.on_speech_started(Some("i1"), false, false));
        assert!(asr.accept_transcription_completed(Some("i1")).is_err());
        // Normal response completion keeps pending ASR for i2 valid.
        asr.on_response_created();
        asr.on_response_done(false, true);
        assert!(asr.accept_transcription_completed(Some("i2")).is_ok());

        // Server barge-in during response: trailing cancelled response.done must NOT invalidate i4.
        assert!(asr.on_speech_started(Some("i3"), false, false));
        assert!(asr.on_speech_stopped(Some("i3")));
        asr.on_response_created();
        assert!(asr.on_speech_started(Some("i4"), true, true));
        asr.on_response_done(true, false);
        assert!(asr.accept_transcription_completed(Some("i3")).is_err());
        assert!(asr.accept_transcription_completed(Some("i4")).is_ok());

        // Bounded superseded history: feeding > 2x cap never exceeds MAX_TRACKED_INPUT_ITEMS,
        // and even evicted old IDs remain rejected while a newer active ID is tracked.
        for idx in 0..(MAX_TRACKED_INPUT_ITEMS * 2) {
            let id = format!("turn_{idx}");
            assert!(asr.on_speech_started(Some(&id), false, false));
            assert!(asr.on_speech_stopped(Some(&id)));
        }
        assert_eq!(asr.superseded_item_ids.len(), MAX_TRACKED_INPUT_ITEMS);
        assert!(asr.accept_transcription_completed(Some("turn_0")).is_err());
        let latest = format!("turn_{}", MAX_TRACKED_INPUT_ITEMS * 2 - 1);
        assert!(asr.accept_transcription_completed(Some(&latest)).is_ok());
    }

    #[test]
    fn speech_revisions_never_survive_retraction_barge_in_or_a_new_item() {
        for cause in ["update", "interrupt", "replacement", "empty", "failed"] {
            let mut s = GrokInputAsrState::default();
            assert!(s.on_speech_started(Some("current"), false, false));
            assert!(s.accept_transcription_completed(Some("current")).is_ok());
            assert!(s.partial(Some("current"), "First", true));
            assert!(!s.partial(Some("unrelated"), "stale", true));
            match cause {
                "update" => assert!(s.partial(Some("current"), "another", false)),
                "interrupt" => s.on_local_interrupt(false),
                "replacement" => assert!(s.on_speech_started(Some("new"), false, false)),
                "empty" => assert!(s.partial(Some("current"), "", true)),
                "failed" => s.retract_early_final(Some("current")),
                _ => unreachable!(),
            }
            assert!(s.take_early_final().is_none(), "{cause}");
        }
    }

    #[test]
    fn local_barge_in_keeps_the_open_provider_item_it_confirms() {
        // Server VAD opened the follow-up before the bridge's local barge-in arrived.
        for early_asr in [true, false] {
            let mut s = GrokInputAsrState::default();
            assert!(s.on_speech_started(Some("prev"), false, false));
            assert!(s.accept_transcription_completed(Some("prev")).is_ok());
            s.finish_transcription("Hello");
            assert!(s.on_speech_stopped(Some("prev")));
            s.on_response_created();
            assert!(s.on_speech_started(Some("next"), true, true));
            assert!(s.accept_transcription_completed(Some("next")).is_ok());
            assert!(s.partial(Some("next"), "Stop", true));
            s.on_local_interrupt(false);
            // A prefix captured before the interrupt never becomes the request.
            assert!(s.take_early_final().is_none());
            assert!(s.accept_transcription_completed(Some("prev")).is_err());
            assert!(s.accept_transcription_completed(None).is_err());
            if early_asr {
                assert!(s.accept_transcription_completed(Some("next")).is_ok());
                assert!(s.partial(Some("next"), "Stop the timer", true));
            }
            assert!(s.on_speech_stopped(Some("next")), "early_asr={early_asr}");
            assert!(s.on_committed(Some("next"), Some("prev")));
            if early_asr {
                assert_eq!(s.take_early_final().as_deref(), Some("Stop the timer"));
            } else {
                assert!(s.take_early_final().is_none());
                assert!(s.accept_transcription_completed(Some("next")).is_ok());
            }
        }

        // Negative control: an item opened before the interrupted response is retired.
        let mut old = GrokInputAsrState::default();
        assert!(old.on_speech_started(Some("old"), false, false));
        old.on_response_created();
        old.on_local_interrupt(true);
        assert!(!old.on_speech_stopped(Some("old")));
        assert!(old.accept_transcription_completed(Some("old")).is_err());

        // Negative control: anonymous input still needs its own endpoint after an interrupt,
        // whether or not the provider VAD reported it as a barge-in.
        for barge in [true, false] {
            let mut anon = GrokInputAsrState::default();
            assert!(anon.on_speech_started(None, false, false));
            assert!(anon.accept_transcription_completed(None).is_ok());
            anon.finish_transcription("Hello");
            assert!(anon.on_speech_stopped(None));
            anon.on_response_created();
            if !barge {
                anon.on_response_done(false, true);
            }
            assert!(anon.on_speech_started(None, barge, barge));
            anon.on_local_interrupt(!barge);
            assert!(
                anon.accept_transcription_completed(None).is_err(),
                "barge={barge}"
            );
            assert!(anon.on_speech_stopped(None));
            assert!(
                anon.accept_transcription_completed(None).is_ok(),
                "barge={barge}"
            );
        }
    }

    #[test]
    fn silent_terminal_reply_after_endpoint_delivers_held_words_inside_recognition_budget() {
        let base = Instant::now();
        let budget = Duration::from_millis(crate::voice::room::MAX_RECOGNITION_WAIT_MS);
        let held = |s: &mut GrokInputAsrState| {
            assert!(s.on_speech_started(Some("q"), false, false));
            assert!(s.accept_transcription_completed(Some("q")).is_ok());
            assert!(s.partial(Some("q"), "Thanks, that's all", true));
            assert!(s.boundary_at(Some("q"), None, false, base));
            assert_eq!(s.fallback_at(), Some(base + EARLY_FINAL_FALLBACK_DELAY));
            s.on_response_created();
        };
        // The bridge holds a wordless TurnComplete for only MAX_RECOGNITION_WAIT_MS.
        for correction in [false, true] {
            let mut s = GrokInputAsrState::default();
            held(&mut s);
            let done_at = base + Duration::from_millis(100);
            s.on_response_done(false, true);
            s.on_response_output_at(done_at);
            let deadline = s.fallback_at().expect("held words stay releasable");
            assert!(deadline > done_at, "a genuine correction still has time");
            assert!(
                deadline < done_at + budget,
                "words must beat the bridge's wait"
            );
            if correction {
                assert!(s.accept_transcription_completed(Some("q")).is_ok());
                assert!(!s.partial(Some("q"), "Thanks, that's all for now", true));
                s.finish_transcription("Hello");
                assert!(s.take_early_final().is_none());
            } else {
                assert_eq!(s.take_early_final().as_deref(), Some("Thanks, that's all"));
            }
        }

        // Negative control: an aborted reply retires the input and releases nothing.
        let mut aborted = GrokInputAsrState::default();
        held(&mut aborted);
        aborted.on_response_done(true, false);
        aborted.on_response_output_at(base + Duration::from_millis(100));
        assert!(aborted.fallback_at().is_none());
        assert!(aborted.take_early_final().is_none());

        // Negative control: a wordless reply before the endpoint never arms a release.
        let mut early = GrokInputAsrState::default();
        assert!(early.on_speech_started(Some("e"), false, false));
        assert!(early.accept_transcription_completed(Some("e")).is_ok());
        assert!(early.partial(Some("e"), "Turn off", true));
        early.on_response_created();
        early.on_response_done(false, true);
        early.on_response_output_at(base);
        assert!(early.fallback_at().is_none());
        assert!(early.take_early_final().is_none());
    }

    #[test]
    fn early_final_after_pre_endpoint_response_beats_recognition_budget_and_allows_revision() {
        let base = Instant::now();

        // 1. Pre-endpoint response followed 20 ms later by speech_stopped arms fallback inside
        //    the 800 ms PendingRecognition budget while still leaving grace for a revision.
        let mut s = GrokInputAsrState::default();
        assert!(s.on_speech_started(Some("t1"), false, false));
        assert!(s.accept_transcription_completed(Some("t1")).is_ok());
        assert!(s.partial(Some("t1"), "Set a timer for two minutes", true));
        s.on_response_created();
        s.on_response_output_at(base);
        // Before endpoint, never act on a pre-endpoint prefix.
        assert!(s.fallback_at().is_none());
        assert!(s.take_early_final().is_none());
        let stopped_at = base + Duration::from_millis(20);
        assert!(s.boundary_at(Some("t1"), None, false, stopped_at));
        let deadline = s.fallback_at().expect("endpoint arms bounded fallback");
        assert!(deadline > stopped_at, "must leave grace for genuine post-endpoint revision");
        assert!(
            deadline < base + Duration::from_millis(crate::voice::room::MAX_RECOGNITION_WAIT_MS),
            "fallback must beat 800 ms PendingRecognition wait"
        );
        assert_eq!(
            s.take_early_final().as_deref(),
            Some("Set a timer for two minutes")
        );
        assert!(s.accept_transcription_completed(Some("t1")).is_err());

        // 2. Late endpoint past the response budget clamps fallback <= now for immediate delivery.
        let mut late = GrokInputAsrState::default();
        assert!(late.on_speech_started(Some("t2"), false, false));
        assert!(late.accept_transcription_completed(Some("t2")).is_ok());
        assert!(late.partial(Some("t2"), "Set a timer", true));
        late.on_response_created();
        late.on_response_output_at(base);
        let late_stop = base + Duration::from_millis(600);
        assert!(late.boundary_at(Some("t2"), None, false, late_stop));
        assert!(late.fallback_at().unwrap() <= late_stop);
        assert_eq!(late.take_early_final().as_deref(), Some("Set a timer"));

        // 3. Genuine post-endpoint revision after a fast terminal response (both ID and no-ID)
        //    remains accepted and supersedes the early snapshot.
        for item_id in [Some("t3"), None] {
            let mut rev = GrokInputAsrState::default();
            assert!(rev.on_speech_started(item_id, false, false));
            assert!(rev.accept_transcription_completed(item_id).is_ok());
            assert!(rev.partial(item_id, "Play a sound of a cow", true));
            rev.on_response_created();
            rev.on_response_output_at(base);
            rev.on_response_done(false, true);
            assert!(rev.boundary_at(item_id, None, false, base + Duration::from_millis(20)));
            assert!(rev.accept_transcription_completed(item_id).is_ok());
            assert!(!rev.partial(item_id, "Play a sound of an owl", true));
            rev.finish_transcription("Hello");
            assert!(rev.take_early_final().is_none());
            assert!(rev.accept_transcription_completed(item_id).is_err());
        }

        // 4. An `.updated` arriving after response.created still retracts the earlier prefix;
        //    `.updated` alone never arms fallback.
        let mut upd = GrokInputAsrState::default();
        assert!(upd.on_speech_started(Some("t4"), false, false));
        assert!(upd.accept_transcription_completed(Some("t4")).is_ok());
        assert!(upd.partial(Some("t4"), "Set a", true));
        upd.on_response_created();
        assert!(!upd.partial(Some("t4"), "Set a timer", false));
        upd.on_response_output_at(base);
        assert!(upd.boundary_at(Some("t4"), None, false, base + Duration::from_millis(20)));
        assert!(upd.fallback_at().is_none());
        assert!(upd.take_early_final().is_none());
    }

    #[test]
    fn same_item_progressive_extensions_are_accepted_while_duplicates_and_disjoint_commands_stay_rejected() {
        let mut s = GrokInputAsrState::default();
        assert!(s.on_speech_started(Some("item_1"), false, false));
        assert!(s.on_speech_stopped(Some("item_1")));
        assert_eq!(
            s.accept_transcription_completed_text(Some("item_1"), "And what sound does"),
            Ok(false)
        );
        s.finish_transcription("And what sound does");

        // Identical or punctuation-only repeat stays rejected as Delivered.
        assert_eq!(
            s.accept_transcription_completed_text(Some("item_1"), "And what sound does."),
            Err(RejectedFinal::Delivered)
        );
        // Unrelated command on the same item_id stays rejected as Delivered.
        assert_eq!(
            s.accept_transcription_completed_text(Some("item_1"), "Set a timer for five minutes"),
            Err(RejectedFinal::Delivered)
        );
        // Other item_id stays rejected as OtherItem.
        assert_eq!(
            s.accept_transcription_completed_text(
                Some("item_2"),
                "And what sound does a bus make?"
            ),
            Err(RejectedFinal::OtherItem)
        );

        // Strict progressive extension on the same item_id is accepted before response.done.
        assert_eq!(
            s.accept_transcription_completed_text(Some("item_1"), "And what sound does a tr"),
            Ok(true)
        );
        s.finish_transcription("And what sound does a tr");
        assert_eq!(
            s.accept_transcription_completed_text(
                Some("item_1"),
                "And what sound does a tractor make?"
            ),
            Ok(true)
        );
        s.finish_transcription("And what sound does a tractor make?");

        // Once the terminal response completes, late extensions are rejected.
        s.on_response_created();
        s.on_response_done(false, true);
        assert_eq!(
            s.accept_transcription_completed_text(
                Some("item_1"),
                "And what sound does a tractor make please?"
            ),
            Err(RejectedFinal::Delivered)
        );
    }

    #[test]
    fn revised_post_eos_final_supersedes_early_fallback_once_while_duplicates_and_post_turn_repeats_stay_rejected() {
        let base = Instant::now();

        // 1. Silent post-EOS fallback stays bounded at EARLY_FINAL_FALLBACK_DELAY (1500 ms), and
        //    a revised Hebrew post-EOS final arriving afterward (e.g. at +2.4 s) supersedes it once.
        let mut slow = GrokInputAsrState::default();
        assert!(slow.on_speech_started(Some("he_slow"), false, false));
        assert!(slow.accept_transcription_completed_text(Some("he_slow"), "תשמיע צליל של אור").is_ok());
        assert!(slow.partial(Some("he_slow"), "תשמיע צליל של אור", true));
        assert!(slow.boundary_at(Some("he_slow"), None, false, base));
        assert_eq!(slow.fallback_at(), Some(base + EARLY_FINAL_FALLBACK_DELAY));
        assert_eq!(
            slow.take_early_final().as_deref(),
            Some("תשמיע צליל של אור")
        );
        assert_eq!(
            slow.accept_transcription_completed_text(Some("he_slow"), "תשמיע צליל של אווז"),
            Ok(true)
        );
        slow.finish_transcription("תשמיע צליל של אווז");

        // 2. When response output releases the provisional snapshot early (`take_early_final`),
        //    Grok's genuine revised non-prefix Hebrew post-EOS final for the same item_id is
        //    accepted once instead of being dropped as RejectedFinal::Delivered.
        let mut s = GrokInputAsrState::default();
        assert!(s.on_speech_started(Some("he_rev"), false, false));
        assert!(s.accept_transcription_completed_text(Some("he_rev"), "תשמיע צליל של אור").is_ok());
        assert!(s.partial(Some("he_rev"), "תשמיע צליל של אור", true));
        assert!(s.boundary_at(Some("he_rev"), None, false, base));
        s.on_response_created();
        assert_eq!(
            s.take_early_final().as_deref(),
            Some("תשמיע צליל של אור")
        );
        // Punctuation-only, shortened, or disjoint replacements BEFORE any correction must stay
        // rejected and must NOT consume the one-shot early-fallback correction allowance.
        for bad in ["...", "תשמיע צליל של אור.", "תשמיע", "שים טיימר לשתי דקות"] {
            assert_eq!(
                s.accept_transcription_completed_text(Some("he_rev"), bad),
                Err(RejectedFinal::Delivered),
                "invalid early-fallback replacement {bad:?} must be rejected"
            );
        }
        // Genuine non-prefix Hebrew morphological revision on the same item_id supersedes once.
        assert_eq!(
            s.accept_transcription_completed_text(Some("he_rev"), "תשמיע צליל של אווז"),
            Ok(true)
        );
        s.finish_transcription("תשמיע צליל של אווז");
        // Disjoint English commands immediately after early fallback ("Play a song" -> "Set a timer",
        // "Stop" -> "Tell me a story", "Set a timer" -> "What time is it?") stay rejected before
        // any successful correction.
        for (early, bad_list) in [
            ("Play a song", &["Set a timer", "...", "Play"][..]),
            ("Stop", &["Tell me a story", "Start", "..."][..]),
            ("Set a timer", &["What time is it?", "Play a song", "Set"][..]),
        ] {
            let mut disjoint = GrokInputAsrState::default();
            assert!(disjoint.on_speech_started(Some("en_disjoint"), false, false));
            assert!(disjoint.accept_transcription_completed_text(Some("en_disjoint"), early).is_ok());
            assert!(disjoint.partial(Some("en_disjoint"), early, true));
            assert!(disjoint.boundary_at(Some("en_disjoint"), None, false, base));
            disjoint.on_response_created();
            assert_eq!(disjoint.take_early_final().as_deref(), Some(early));
            for &bad in bad_list {
                assert_eq!(
                    disjoint.accept_transcription_completed_text(Some("en_disjoint"), bad),
                    Err(RejectedFinal::Delivered),
                    "disjoint/empty/shortened fallback replacement {early:?} -> {bad:?} must stay rejected"
                );
            }
        }
        // A second disjoint replacement after the real final stays rejected.
        assert_eq!(
            s.accept_transcription_completed_text(Some("he_rev"), "שים טיימר לשתי דקות"),
            Err(RejectedFinal::Delivered)
        );
        // Another item_id still rejects as OtherItem.
        assert_eq!(
            s.accept_transcription_completed_text(Some("he_other"), "מה השעה?"),
            Err(RejectedFinal::OtherItem)
        );

        // 3. Working neighbor: once `response.done` completes the turn, even a revised text after
        //    early fallback is rejected.
        let mut done = GrokInputAsrState::default();
        assert!(done.on_speech_started(Some("he_done"), false, false));
        assert!(done.accept_transcription_completed_text(Some("he_done"), "תשמיע צליל של אור").is_ok());
        assert!(done.partial(Some("he_done"), "תשמיע צליל של אור", true));
        assert!(done.boundary_at(Some("he_done"), None, false, base));
        done.on_response_created();
        assert_eq!(done.take_early_final().as_deref(), Some("תשמיע צליל של אור"));
        done.on_response_done(false, true);
        assert_eq!(
            done.accept_transcription_completed_text(Some("he_done"), "תשמיע צליל של אווז"),
            Err(RejectedFinal::Delivered)
        );
    }

    #[test]
    fn same_item_in_place_asr_revision_after_real_completed_is_accepted_while_disjoint_stays_rejected() {
        let mut s = GrokInputAsrState::default();
        assert!(s.on_speech_started(Some("item_rev"), false, false));
        assert!(s.on_speech_stopped(Some("item_rev")));
        // First real provider `completed` event (NOT early fallback).
        assert_eq!(
            s.accept_transcription_completed_text(Some("item_rev"), "תשמיע צליל של אור"),
            Ok(false)
        );
        s.finish_transcription("תשמיע צליל של אור");

        // Identical duplicate, punctuation-only repeat, shrinkage, and disjoint command stay rejected.
        for bad in [
            "תשמיע צליל של אור",
            "תשמיע צליל של אור.",
            "תשמיע צליל",
            "שים טיימר לשתי דקות",
        ] {
            assert_eq!(
                s.accept_transcription_completed_text(Some("item_rev"), bad),
                Err(RejectedFinal::Delivered),
                "bad revision {bad:?} must stay rejected"
            );
        }

        // Genuine same-item in-place Hebrew revision after real completed is accepted!
        assert_eq!(
            s.accept_transcription_completed_text(Some("item_rev"), "תשמיע צליל של אווז"),
            Ok(true)
        );
        s.finish_transcription("תשמיע צליל של אווז");

        // Disjoint command after revision and post-response.done revision still reject cleanly.
        assert_eq!(
            s.accept_transcription_completed_text(Some("item_rev"), "תכבה את האור במטבח"),
            Err(RejectedFinal::Delivered)
        );
        s.on_response_created();
        s.on_response_done(false, true);
        assert_eq!(
            s.accept_transcription_completed_text(Some("item_rev"), "תשמיע צליל של אווזים"),
            Err(RejectedFinal::Delivered)
        );
    }

    #[test]
    fn non_ascii_onset_only_revisions_pass_while_ascii_and_internal_edits_stay_rejected() {
        // Positive non-ASCII onset-only revisions: single-word 1-letter onset substitution
        // (>= 4 chars), removal of one leading letter leaving >= 3 chars, and multi-word Hebrew.
        for (prev, next) in [
            ("חרנף", "קרנף"),
            ("הרנף", "קרנף"),
            ("ספרה", "פרה"),
            ("איזה קול עושה חרנף", "איזה קול עושה קרנף"),
        ] {
            assert!(
                is_early_fallback_revision(prev, next),
                "expected onset-only revision {prev:?} -> {next:?} to pass"
            );
            let mut s = GrokInputAsrState::default();
            assert!(s.on_speech_started(Some("he_onset"), false, false));
            assert!(s.on_speech_stopped(Some("he_onset")));
            assert_eq!(
                s.accept_transcription_completed_text(Some("he_onset"), prev),
                Ok(false)
            );
            s.finish_transcription(prev);
            assert_eq!(
                s.accept_transcription_completed_text(Some("he_onset"), next),
                Ok(true),
                "same-item onset revision {prev:?} -> {next:?} must be accepted"
            );
            s.finish_transcription(next);
        }

        // Negative controls: ASCII 1-letter substitutions, 3-letter non-ASCII substitutions,
        // added leading letters, and non-ASCII internal edits (Russian on -> off) stay rejected.
        for (prev, next) in [
            ("Stop", "Shop"),
            ("Mute", "Cute"),
            ("включи", "выключи"),
            ("включи свет", "выключи свет"),
            ("אור", "שור"),
            ("פרה", "ספרה"),
        ] {
            assert!(
                !is_early_fallback_revision(prev, next),
                "negative control {prev:?} -> {next:?} must stay rejected"
            );
            let mut s = GrokInputAsrState::default();
            assert!(s.on_speech_started(Some("neg_item"), false, false));
            assert!(s.on_speech_stopped(Some("neg_item")));
            assert_eq!(
                s.accept_transcription_completed_text(Some("neg_item"), prev),
                Ok(false)
            );
            s.finish_transcription(prev);
            assert_eq!(
                s.accept_transcription_completed_text(Some("neg_item"), next),
                Err(RejectedFinal::Delivered),
                "negative control {prev:?} -> {next:?} must reject as Delivered"
            );
            assert!(!s.is_identical_to_delivered(Some("neg_item"), next));
        }

        // Identical repeat vs different word drop-log classification (`is_identical_to_delivered`).
        let mut s = GrokInputAsrState::default();
        assert!(s.on_speech_started(Some("he_dup"), false, false));
        assert!(s.on_speech_stopped(Some("he_dup")));
        assert_eq!(
            s.accept_transcription_completed_text(Some("he_dup"), "קרנף"),
            Ok(false)
        );
        s.finish_transcription("קרנף");
        assert_eq!(
            s.accept_transcription_completed_text(Some("he_dup"), "קרנף"),
            Err(RejectedFinal::Delivered)
        );
        assert!(s.is_identical_to_delivered(Some("he_dup"), "קרנף"));
        assert!(s.is_identical_to_delivered(Some("he_dup"), "קרנף."));
        assert!(!s.is_identical_to_delivered(Some("other_item"), "קרנף"));
        assert!(!s.is_identical_to_delivered(Some("he_dup"), "..."));

        assert_eq!(
            s.accept_transcription_completed_text(Some("he_dup"), "דבור"),
            Err(RejectedFinal::Delivered)
        );
        assert!(!s.is_identical_to_delivered(Some("he_dup"), "דבור"));
    }
}
