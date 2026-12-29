// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! When to ask the WhisperWake model: pacing over continuous speech, one look after speech ends,
//! and one more after a near miss.

use crate::whisper_wake::WHISPER_WAKE_WINDOW_SAMPLES;

/// Minimum buffered speech before first evaluation (`0.70 s` = `11,200` samples).
pub(crate) const MIN_DISPATCH_SAMPLES: usize = 11_200;
/// Minimum accumulated active speech (`350 ms` = `5,600` samples) before first periodic dispatch
/// so brief unvoiced coughs/clinks/chatter glitches never waste ONNX inferences.
const MIN_SPEECH_BURST_SAMPLES: usize = 5_600;
/// Minimum accumulated active speech (`300 ms` = `4,800` samples) required to schedule a
/// post-speech tail evaluation.
pub(crate) const MIN_TAIL_SPEECH_SAMPLES: usize = 4_800;
/// Hop between consecutive active-speech evaluations (`200 ms` = `3,200` samples).
const EVAL_HOP_SAMPLES: usize = 3_200;
/// Backed-off eval hop during sustained continuous non-wake chatter (`400 ms` = `6,400` samples),
/// halving ONNX encoder CPU without sacrificing utterance-onset or post-pause recall.
const SUSTAINED_CHATTER_EVAL_HOP_SAMPLES: usize = 6_400;
/// Hop while music or a video plays (`300 ms` = `4,800` samples @ 16 kHz), in every situation.
/// WHY: with the second look after a near miss it hears as many calls as `200 ms`, equally soon, and
/// spends no more CPU on people talking over music than before their voices could open the gate.
const MEDIA_EVAL_HOP_SAMPLES: usize = 4_800;
/// Continuous uninterrupted active-speech duration (`2,500 ms` = `40,000` samples @ 16 kHz)
/// before backing off from 200 ms to 400 ms hop when no near-miss scores occurred recently.
const SUSTAINED_CHATTER_TRIGGER_SAMPLES: usize = 40_000;
/// Score proximity to trigger threshold (`score >= threshold - 0.15`) that immediately holds or
/// restores the full `200 ms` eval hop.
const HOP_BACKOFF_NEAR_MISS_MARGIN: f32 = 0.15;
/// Hold window (`1,500 ms` = `24,000` samples @ 16 kHz) keeping `200 ms` hop active after any
/// near-miss score.
const HOP_BACKOFF_NEAR_MISS_HOLD_SAMPLES: u64 = 24_000;
/// Post-speech settling tail (`120 ms` = `1,920` samples) for final end-of-utterance check.
const POST_SPEECH_TAIL_SAMPLES: usize = 1_920;
/// Extended inter-syllable speech-credit bridge (`280 ms` = `4,480` samples @ 16 kHz) while
/// external media plays so `120–240 ms` AEC3 double-talk dips between `"Hey"` and `"Quack"`
/// preserve accumulated burst credit instead of zeroing `active_speech_samples`.
const MEDIA_INTER_SYLLABLE_BRIDGE_SAMPLES: usize = 4_480;
/// Capped residual burst credit (`150 ms` = `2,400` samples) retained across the media
/// inter-syllable bridge after a tail evaluation fires at `120 ms`, letting a second syllable
/// arriving within `280 ms` reach `MIN_SPEECH_BURST_SAMPLES` while blocking `< 150 ms` blips.
const MEDIA_POST_TAIL_CARRY_SAMPLES: usize = MIN_TAIL_SPEECH_SAMPLES / 2;
/// A score this close below the limit earns one more look over playback, [`RECHECK_DELAY_SAMPLES`]
/// later (and triggers the suppressed-signal second opinion in `whisper_wake.rs`).
/// WHY: the model says yes from about 0.1 s to 0.7 s after "Quack" ends, while the gate follows the
/// voice and stops asking when it stops. A call followed by silence was asked about once, too early.
const NEAR_MISS_MARGIN: f32 = 1.0;
/// Tighter post-speech second-look margin in a quiet room (no playback).
/// WHY: live kitchen telemetry showed `NEAR_MISS_MARGIN = 1.0` firing `second_look` on distant
/// quiet-room chatter misses; keeping `0.45` preserves genuine clipped calls after speech stops
/// while keeping `1.0` over playback where AEC3 double-talk dips depress the first look.
const QUIET_NEAR_MISS_MARGIN: f32 = 0.45;
/// `200 ms` = `3,200` samples @ 16 kHz.
const RECHECK_DELAY_SAMPLES: u64 = 3_200;

/// Whether an evaluation over playback came close enough to check the suppressed AEC3 signal.
pub(crate) fn is_near_miss(margin: f32) -> bool {
    (-NEAR_MISS_MARGIN..0.0).contains(&margin)
}

/// Whether an evaluation came close enough to schedule a second look (`RECHECK_DELAY_SAMPLES` later).
fn is_recheck_near_miss(margin: f32, media_playing: bool) -> bool {
    let band = if media_playing {
        NEAR_MISS_MARGIN
    } else {
        QUIET_NEAR_MISS_MARGIN
    };
    (-band..0.0).contains(&margin)
}

/// Eval-hop backoff for sustained chatter in a room without playback: runs at `200 ms`
/// (`EVAL_HOP_SAMPLES`), backs off to `400 ms` (`SUSTAINED_CHATTER_EVAL_HOP_SAMPLES`) once speech has
/// lasted `2.5 s` with no near miss (`score >= threshold - 0.15`) in the last `1.5 s`, and returns to
/// `200 ms` on any silence gap or near miss. Over music the hop is constant.
#[derive(Debug, Default, Clone, Copy)]
struct ChatterEvalHopController {
    continuous_speech_samples: usize,
    last_near_miss_at_samples: Option<u64>,
}

impl ChatterEvalHopController {
    fn reset(&mut self) {
        self.continuous_speech_samples = 0;
        self.last_near_miss_at_samples = None;
    }

    fn on_eval_result(&mut self, at_samples: u64, best_margin: f32) {
        if best_margin.is_finite() && best_margin >= -HOP_BACKOFF_NEAR_MISS_MARGIN {
            self.last_near_miss_at_samples = Some(at_samples);
        }
    }

    fn on_audio(&mut self, speech_active: bool, n_samples: usize) {
        self.continuous_speech_samples = if speech_active {
            self.continuous_speech_samples.saturating_add(n_samples)
        } else {
            0
        };
    }

    fn current_hop_samples(&self, at_samples: u64, media_playing: bool) -> usize {
        if media_playing {
            return MEDIA_EVAL_HOP_SAMPLES;
        }
        let recent_near_miss = self
            .last_near_miss_at_samples
            .is_some_and(|t| at_samples.saturating_sub(t) < HOP_BACKOFF_NEAR_MISS_HOLD_SAMPLES);
        if self.continuous_speech_samples <= SUSTAINED_CHATTER_TRIGGER_SAMPLES || recent_near_miss {
            EVAL_HOP_SAMPLES
        } else {
            SUSTAINED_CHATTER_EVAL_HOP_SAMPLES
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DispatchRequest {
    None,
    Periodic,
    Tail,
    Recheck,
}

/// Deterministic speech-burst & inter-syllable bridge dispatch gate for [`WhisperWakeGroup`].
#[derive(Debug, Default)]
pub(crate) struct WhisperSpeechDispatchGate {
    active_speech_samples: usize,
    samples_since_eval: usize,
    samples_since_speech_end: usize,
    pending_tail_eval: bool,
    /// When a near miss deserves its second look.
    recheck_at: Option<u64>,
    /// The last evaluation that was itself a second look, so near misses never chain.
    rechecked_at: Option<u64>,
    hop_controller: ChatterEvalHopController,
}

impl WhisperSpeechDispatchGate {
    pub(crate) fn reset(&mut self) {
        self.active_speech_samples = 0;
        self.samples_since_eval = 0;
        self.samples_since_speech_end = 0;
        self.pending_tail_eval = false;
        self.recheck_at = None;
        self.rechecked_at = None;
        self.hop_controller.reset();
    }

    pub(crate) fn reset_hop(&mut self) {
        self.hop_controller.reset();
    }

    pub(crate) fn on_eval_result(&mut self, at_samples: u64, best_margin: f32, media_playing: bool) {
        self.hop_controller.on_eval_result(at_samples, best_margin);
        if !self.was_recheck(at_samples) && is_recheck_near_miss(best_margin, media_playing) {
            self.recheck_at = Some(at_samples + RECHECK_DELAY_SAMPLES);
        }
    }

    /// Whether the evaluation at `at_samples` was the second look after a near miss.
    pub(crate) fn was_recheck(&self, at_samples: u64) -> bool {
        self.rechecked_at == Some(at_samples)
    }

    /// Decides whether this frame should be evaluated, given the voice gate's verdict on it.
    pub(crate) fn plan_step(
        &mut self,
        active: bool,
        n_samples: usize,
        at_end: u64,
        media_playing: bool,
    ) -> DispatchRequest {
        let req = self.plan_speech_step(active, n_samples, at_end, media_playing);
        if req != DispatchRequest::None {
            self.recheck_at = None;
        } else if ((!active && !self.pending_tail_eval) || media_playing)
            && self.recheck_at.is_some_and(|due| at_end >= due)
        {
            // INVARIANT: in a quiet room, `Recheck` only runs after speech (and its `Tail` look)
            // has ended so it can never hijack `ChatterEvalHopController`'s 400 ms chatter backoff.
            return DispatchRequest::Recheck;
        }
        req
    }

    fn plan_speech_step(
        &mut self,
        active: bool,
        n_samples: usize,
        at_end: u64,
        media_playing: bool,
    ) -> DispatchRequest {
        self.samples_since_eval = self.samples_since_eval.saturating_add(n_samples);
        self.hop_controller.on_audio(active, n_samples);
        if active {
            self.samples_since_speech_end = 0;
            self.active_speech_samples = self
                .active_speech_samples
                .saturating_add(n_samples)
                .min(WHISPER_WAKE_WINDOW_SAMPLES);
            if self.active_speech_samples >= MIN_TAIL_SPEECH_SAMPLES {
                self.pending_tail_eval = true;
            }
            let eval_hop = self
                .hop_controller
                .current_hop_samples(at_end, media_playing);
            if self.active_speech_samples >= MIN_SPEECH_BURST_SAMPLES
                && self.samples_since_eval >= eval_hop
            {
                return DispatchRequest::Periodic;
            }
        } else if self.pending_tail_eval {
            self.samples_since_speech_end =
                self.samples_since_speech_end.saturating_add(n_samples);
            if self.samples_since_speech_end >= POST_SPEECH_TAIL_SAMPLES {
                return DispatchRequest::Tail;
            }
        } else {
            self.samples_since_speech_end =
                self.samples_since_speech_end.saturating_add(n_samples);
            let reset_after = if media_playing {
                MEDIA_INTER_SYLLABLE_BRIDGE_SAMPLES
            } else {
                POST_SPEECH_TAIL_SAMPLES
            };
            if self.samples_since_speech_end >= reset_after {
                self.active_speech_samples = 0;
            }
        }
        DispatchRequest::None
    }

    pub(crate) fn complete_step(
        &mut self,
        req: DispatchRequest,
        dispatched: bool,
        at_end: u64,
        media_playing: bool,
    ) {
        if dispatched {
            self.samples_since_eval = 0;
        }
        if req == DispatchRequest::Recheck && dispatched {
            self.recheck_at = None;
            self.rechecked_at = Some(at_end);
        }
        if req == DispatchRequest::Tail
            && (dispatched || self.samples_since_speech_end >= 16_000)
        {
            self.pending_tail_eval = false;
            self.active_speech_samples = if media_playing
                && self.samples_since_speech_end < MEDIA_INTER_SYLLABLE_BRIDGE_SAMPLES
            {
                self.active_speech_samples.min(MEDIA_POST_TAIL_CARRY_SAMPLES)
            } else {
                0
            };
        }
    }

    #[cfg(test)]
    fn step<F>(
        &mut self,
        active: bool,
        n_samples: usize,
        at_end: u64,
        media_playing: bool,
        mut try_dispatch: F,
    ) -> bool
    where
        F: FnMut(u64) -> bool,
    {
        let req = self.plan_step(active, n_samples, at_end, media_playing);
        let dispatched = if req != DispatchRequest::None {
            try_dispatch(at_end)
        } else {
            false
        };
        self.complete_step(req, dispatched, at_end, media_playing);
        dispatched
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chatter_eval_hop_backoff_halves_sustained_low_score_evals_and_restores_on_pause_or_near_miss()
    {
        let mut hop = ChatterEvalHopController::default();
        let frame = 320usize; // 20 ms @ 16 kHz
        let mut at = 0u64;

        // (a) Onset & <= 2.5 s (125 x 20 ms = 40,000 samples) run at full 200 ms hop.
        let mut onset_dispatches = 0usize;
        let mut since_eval = 0usize;
        for _ in 0..125 {
            at += frame as u64;
            since_eval += frame;
            hop.on_audio(true, frame);
            assert_eq!(hop.current_hop_samples(at, false), EVAL_HOP_SAMPLES);
            if since_eval >= hop.current_hop_samples(at, false) {
                onset_dispatches += 1;
                since_eval = 0;
                hop.on_eval_result(at, -0.45);
            }
        }
        assert_eq!(
            onset_dispatches, 12,
            "2.5 s continuous speech at 200 ms hop must dispatch 12 evals"
        );

        // (b) Next 4.0 s (200 x 20 ms) of continuous low-score chatter backs off to 400 ms hop,
        //     cutting eval frequency in half (10 evals vs 20 evals at 200 ms).
        let mut chatter_dispatches = 0usize;
        since_eval = 0;
        for _ in 0..200 {
            at += frame as u64;
            since_eval += frame;
            hop.on_audio(true, frame);
            assert_eq!(
                hop.current_hop_samples(at, false),
                SUSTAINED_CHATTER_EVAL_HOP_SAMPLES
            );
            if since_eval >= hop.current_hop_samples(at, false) {
                chatter_dispatches += 1;
                since_eval = 0;
                hop.on_eval_result(at, -0.35);
            }
        }
        assert_eq!(
            chatter_dispatches, 10,
            "4.0 s sustained low-score chatter must halve evals to 10 (400 ms hop)"
        );

        // (c1) Near-miss (`score >= threshold - 0.15`, i.e. margin = -0.12) immediately restores
        //      200 ms hop for 1.5 s (24,000 samples), then gracefully returns to 400 ms if quiet.
        hop.on_eval_result(at, -0.12);
        assert_eq!(hop.current_hop_samples(at, false), EVAL_HOP_SAMPLES);
        assert_eq!(
            hop.current_hop_samples(at + HOP_BACKOFF_NEAR_MISS_HOLD_SAMPLES - 1, false),
            EVAL_HOP_SAMPLES
        );
        assert_eq!(
            hop.current_hop_samples(at + HOP_BACKOFF_NEAR_MISS_HOLD_SAMPLES, false),
            SUSTAINED_CHATTER_EVAL_HOP_SAMPLES
        );

        // (c2) Any silence gap (`speech_active == false`) immediately restores 200 ms hop for the
        //      next utterance's onset.
        at += HOP_BACKOFF_NEAR_MISS_HOLD_SAMPLES;
        assert_eq!(
            hop.current_hop_samples(at, false),
            SUSTAINED_CHATTER_EVAL_HOP_SAMPLES
        );
        hop.on_audio(false, frame);
        at += frame as u64;
        hop.on_audio(true, frame);
        at += frame as u64;
        assert_eq!(hop.current_hop_samples(at, false), EVAL_HOP_SAMPLES);
    }

    #[test]
    fn whisper_speech_dispatch_gate_bridges_160ms_media_dip_and_suppresses_steady_bleed() {
        let frame = 320usize; // 20 ms @ 16 kHz

        // 1. Media playing: "Hey" (240 ms = 12 frames) -> 160 ms AEC3 dip (8 frames inactive) ->
        //    "Quack" (260 ms = 13 frames) -> 140 ms trailing silence must preserve burst credit
        //    across the 160 ms dip and dispatch both periodic and tail evaluations.
        let mut media_gate = WhisperSpeechDispatchGate::default();
        let mut at = 0u64;
        let mut media_dispatches = 0usize;
        for _ in 0..12 {
            at += frame as u64;
            if media_gate.step(true, frame, at, true, |_| true) {
                media_dispatches += 1;
            }
        }
        assert_eq!(media_dispatches, 0, "240 ms 'Hey' alone is below 350 ms burst floor");
        for _ in 0..8 {
            at += frame as u64;
            if media_gate.step(false, frame, at, true, |_| true) {
                media_dispatches += 1;
            }
        }
        assert_eq!(media_dispatches, 0, "160 ms AEC3 dip must not dispatch prematurely");
        for _ in 0..13 {
            at += frame as u64;
            if media_gate.step(true, frame, at, true, |_| true) {
                media_dispatches += 1;
            }
        }
        assert!(
            media_dispatches >= 1,
            "'Quack' after 160 ms media dip must carry over 'Hey' burst credit and dispatch, got {media_dispatches}"
        );
        let before_tail = media_dispatches;
        for _ in 0..7 {
            at += frame as u64;
            if media_gate.step(false, frame, at, true, |_| true) {
                media_dispatches += 1;
            }
        }
        assert_eq!(
            media_dispatches,
            before_tail + 1,
            "post-speech tail eval must fire once after 'Quack' ends"
        );

        // 2. Pure steady music bleed (inactive gate for 10 s) and isolated 200 ms blips
        //    separated by >= 300 ms inactive bleed must dispatch 0 times.
        let mut bleed_gate = WhisperSpeechDispatchGate::default();
        let mut bleed_dispatches = 0usize;
        for _ in 0..500 {
            at += frame as u64;
            if bleed_gate.step(false, frame, at, true, |_| true) {
                bleed_dispatches += 1;
            }
        }
        for _ in 0..3 {
            for _ in 0..10 {
                at += frame as u64;
                if bleed_gate.step(true, frame, at, true, |_| true) {
                    bleed_dispatches += 1;
                }
            }
            for _ in 0..15 {
                at += frame as u64;
                if bleed_gate.step(false, frame, at, true, |_| true) {
                    bleed_dispatches += 1;
                }
            }
        }
        assert_eq!(
            bleed_dispatches, 0,
            "pure steady bleed and isolated 200 ms blips separated by 300 ms must not dispatch ONNX"
        );

        // 3. Quiet mode preserves the 120 ms reset so short non-media glitches never accumulate.
        let mut quiet_gate = WhisperSpeechDispatchGate::default();
        let mut quiet_dispatches = 0usize;
        for _ in 0..12 {
            at += frame as u64;
            if quiet_gate.step(true, frame, at, false, |_| true) {
                quiet_dispatches += 1;
            }
        }
        for _ in 0..8 {
            at += frame as u64;
            if quiet_gate.step(false, frame, at, false, |_| true) {
                quiet_dispatches += 1;
            }
        }
        for _ in 0..13 {
            at += frame as u64;
            if quiet_gate.step(true, frame, at, false, |_| true) {
                quiet_dispatches += 1;
            }
        }
        assert_eq!(
            quiet_dispatches, 0,
            "quiet mode must keep 120 ms reset on < 300 ms isolated bursts"
        );
    }

    #[test]
    fn hop_over_music_is_constant_and_no_shorter_than_in_a_silent_room() {
        let mut hop = ChatterEvalHopController::default();
        assert!(MEDIA_EVAL_HOP_SAMPLES >= EVAL_HOP_SAMPLES);
        for n in 0..300u64 {
            hop.on_audio(true, 320);
            assert_eq!(hop.current_hop_samples(n * 320, true), MEDIA_EVAL_HOP_SAMPLES);
        }
        assert_eq!(
            hop.current_hop_samples(96_000, false),
            SUSTAINED_CHATTER_EVAL_HOP_SAMPLES,
            "without music, six seconds of chatter are asked about half as often"
        );
    }

    /// 0.8 s of speech, then silence. Returns when the model was asked, scoring each look.
    fn asks_after_speech(media: bool, margin: impl Fn(u64) -> f32) -> Vec<u64> {
        let (frame, mut at, mut asks) = (320usize, 0u64, Vec::new());
        let mut gate = WhisperSpeechDispatchGate::default();
        for n in 0..150 {
            at += frame as u64;
            let mut asked = false;
            gate.step(n < 40, frame, at, media, |_| {
                asked = true;
                true
            });
            if asked {
                asks.push(at);
                gate.on_eval_result(at, margin(at), media);
            }
        }
        asks
    }

    #[test]
    fn near_miss_is_looked_at_once_more_after_the_voice_has_stopped() {
        for media in [false, true] {
            let clear_miss = asks_after_speech(media, |_| -2.5);
            let near_miss = asks_after_speech(media, |_| -0.1);
            assert_eq!(
                near_miss.last(),
                Some(&(clear_miss.last().unwrap() + RECHECK_DELAY_SAMPLES)),
                "one second look 200 ms after the last near miss, and no chain of them (media={media})"
            );
            assert_eq!(near_miss.len(), clear_miss.len() + 1);
            assert_eq!(asks_after_speech(media, |_| 0.4), clear_miss, "a hit needs no second look");
            assert_eq!(asks_after_speech(media, |_| -1.01), clear_miss, "a clear miss stays cheap");
        }
    }

    #[test]
    fn second_look_waits_for_a_busy_worker_and_yields_to_a_regular_one() {
        let mut gate = WhisperSpeechDispatchGate::default();
        gate.on_eval_result(16_000, -0.2, true);
        assert_eq!(gate.plan_step(false, 320, 19_000, true), DispatchRequest::None);
        assert_eq!(gate.plan_step(false, 320, 19_200, true), DispatchRequest::Recheck);
        gate.complete_step(DispatchRequest::Recheck, false, 19_200, true);
        assert_eq!(gate.plan_step(false, 320, 19_520, true), DispatchRequest::Recheck);

        // A regular look falls due at the same moment: one look, not two.
        let mut talking = WhisperSpeechDispatchGate::default();
        let mut at = 0;
        while talking.plan_step(true, 320, at, false) == DispatchRequest::None {
            at += 320;
        }
        talking.complete_step(DispatchRequest::Periodic, true, at, false);
        talking.on_eval_result(at, -0.2, false);
        let looks: Vec<_> = (1..=20)
            .map(|n| {
                let req = talking.plan_step(true, 320, at + n * 320, false);
                talking.complete_step(req, req != DispatchRequest::None, at + n * 320, false);
                req
            })
            .filter(|req| *req != DispatchRequest::None)
            .collect();
        assert_eq!(looks, [DispatchRequest::Periodic; 2]);
    }

    #[test]
    fn quiet_sustained_chatter_backoff_is_not_broken_by_recheck() {
        let mut gate = WhisperSpeechDispatchGate::default();
        let frame = 320usize;
        let mut at = 0u64;

        // First 2.5 s of continuous quiet chatter runs at 200 ms hop.
        for _ in 0..125 {
            at += frame as u64;
            let req = gate.plan_step(true, frame, at, false);
            let dispatched = req != DispatchRequest::None;
            gate.complete_step(req, dispatched, at, false);
            if dispatched {
                gate.on_eval_result(at, -0.35, false);
            }
        }

        // Next 4.0 s of continuous chatter scoring -0.35 (well below -0.15 backoff-restore):
        // must hold 400 ms hop (10 evals) and never fire Recheck to hijack backoff back to 200 ms.
        let mut periodic = 0usize;
        let mut rechecks = 0usize;
        for _ in 0..200 {
            at += frame as u64;
            let req = gate.plan_step(true, frame, at, false);
            let dispatched = req != DispatchRequest::None;
            gate.complete_step(req, dispatched, at, false);
            match req {
                DispatchRequest::Periodic => {
                    periodic += 1;
                    gate.on_eval_result(at, -0.35, false);
                }
                DispatchRequest::Recheck => {
                    rechecks += 1;
                    gate.on_eval_result(at, -0.35, false);
                }
                _ => {}
            }
        }
        assert_eq!(rechecks, 0, "quiet sustained chatter must never fire Recheck");
        assert_eq!(
            periodic, 10,
            "4.0 s sustained quiet chatter scoring -0.35 must stay at 400 ms hop (10 evals), got {periodic}"
        );
    }

    #[test]
    fn quiet_post_speech_recheck_ignores_distant_misses_while_media_keeps_wide_margin() {
        let quiet_clear = asks_after_speech(false, |_| -2.5);
        let quiet_distant = asks_after_speech(false, |_| -0.70);
        let quiet_close = asks_after_speech(false, |_| -0.30);
        let media_clear = asks_after_speech(true, |_| -2.5);
        let media_wide = asks_after_speech(true, |_| -0.70);

        assert_eq!(
            quiet_distant, quiet_clear,
            "quiet-room post-speech -0.70 miss must not trigger an extra second look"
        );
        assert_eq!(
            quiet_close.len(),
            quiet_clear.len() + 1,
            "quiet-room post-speech -0.30 near miss must still get one second look"
        );
        assert_eq!(
            media_wide.len(),
            media_clear.len() + 1,
            "over-media -0.70 near miss must keep its wide second-look margin"
        );
    }
}
