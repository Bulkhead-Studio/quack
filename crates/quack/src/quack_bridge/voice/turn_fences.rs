// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Deep voice-turn fence helpers: atomic silent-ack `CloseMicPreserveSession` interruption &
//! close arbitration with FIFO interrupt-replay barrier, wake-confirmation gating, and fallback
//! local-VAD end-of-speech tracking.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use quack_agent::trace::{ActiveTurnTimer, BargeInSource, TranscriptClass, WakeFeedbackKind};

use super::SPEAKER_LEAD_IN_DBFS;

pub(super) trait SetTraceString {
    fn set_trace_str(&mut self, value: String);
}

impl SetTraceString for String {
    fn set_trace_str(&mut self, value: String) {
        *self = value;
    }
}

impl SetTraceString for Option<String> {
    fn set_trace_str(&mut self, value: String) {
        *self = Some(value);
    }
}

pub(super) trait SetTraceF32 {
    fn set_trace_f32(&mut self, value: f32);
}

impl SetTraceF32 for f32 {
    fn set_trace_f32(&mut self, value: f32) {
        *self = value;
    }
}

impl SetTraceF32 for Option<f32> {
    fn set_trace_f32(&mut self, value: f32) {
        *self = Some(value);
    }
}

pub(super) trait SetTraceTranscriptClass {
    fn set_trace_transcript_class(&mut self, value: TranscriptClass);
}

impl SetTraceTranscriptClass for TranscriptClass {
    fn set_trace_transcript_class(&mut self, value: TranscriptClass) {
        *self = value;
    }
}

impl SetTraceTranscriptClass for Option<TranscriptClass> {
    fn set_trace_transcript_class(&mut self, value: TranscriptClass) {
        *self = Some(value);
    }
}

pub(super) trait SetTraceBargeInSource {
    fn set_trace_barge_in_source(&mut self, value: BargeInSource);
}

impl SetTraceBargeInSource for BargeInSource {
    fn set_trace_barge_in_source(&mut self, value: BargeInSource) {
        *self = value;
    }
}

impl SetTraceBargeInSource for Option<BargeInSource> {
    fn set_trace_barge_in_source(&mut self, value: BargeInSource) {
        *self = Some(value);
    }
}

pub(super) trait SetTraceWakeFeedback {
    fn set_trace_wake_feedback(&mut self, value: WakeFeedbackKind);
}

impl SetTraceWakeFeedback for WakeFeedbackKind {
    fn set_trace_wake_feedback(&mut self, value: WakeFeedbackKind) {
        *self = value;
    }
}

impl SetTraceWakeFeedback for Option<WakeFeedbackKind> {
    fn set_trace_wake_feedback(&mut self, value: WakeFeedbackKind) {
        *self = Some(value);
    }
}

pub(crate) fn should_clear_resume_token_on_exit(
    outcome_ok: bool,
    recognition_transport: bool,
    memory_socket_used: bool,
    cancelled: bool,
    preserve_idle: bool,
    conversation_ended: bool,
    clear_wedged_resume: bool,
    go_away_rotated: bool,
) -> bool {
    (!outcome_ok && !go_away_rotated)
        || recognition_transport
        || memory_socket_used
        || clear_wedged_resume
        || (cancelled && !preserve_idle)
        || (conversation_ended && !preserve_idle)
}

/// Idempotently marks the current provider turn confirmed for online wake-word adaptation,
/// publishing `completed_confirmed_turns` and `wake_outcome=1` immediately so a subsequent
/// interruption, immediate Stop/FalseWake, or `not_addressed` follow-up can never emit
/// `rejected_fp`.
pub(super) fn confirm_turn_wake_once(
    turn_wake_confirmed: &mut bool,
    completed_confirmed_turns_in_session: &mut u32,
    completed_confirmed_turns_bg: &AtomicU32,
    wake_outcome_bg: &AtomicU8,
    timer: &mut ActiveTurnTimer,
) {
    if *turn_wake_confirmed {
        return;
    }
    *turn_wake_confirmed = true;
    *completed_confirmed_turns_in_session = completed_confirmed_turns_in_session.saturating_add(1);
    completed_confirmed_turns_bg.store(*completed_confirmed_turns_in_session, Ordering::Release);
    wake_outcome_bg.store(1, Ordering::Release);
    timer.trace.wake_feedback = Some(WakeFeedbackKind::Confirmed);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SilentAckCloseState {
    Inactive,
    Closing { require_local_gate: bool },
    ClaimedByLocalBargeIn,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CloseClaim {
    /// No local barge-in claimed the window; caller owns terminal close.
    Close,
    /// `Core` already claimed the window via atomic `local_barge_in`; skip close so
    /// `LoopAction::LocalBargeIn` runs and replays the buffered speech onset.
    SkipForLocalBargeIn,
}

/// Atomic state machine shared between the live voice worker and `Core::on_mic` during a
/// `CloseMicPreserveSession` silent-ack closing window (e.g. right after `music.play`).
///
/// Every transition acquires `outbound_fence` first (preserving global lock order) and then the
/// inner state mutex, eliminating races between `SilentAckCloseTimeout`, `PlaybackComplete`,
/// server `VoiceEvent::Interrupted`, playback-derived `InputTranscript`, and `Core::on_mic`
/// local speech barge-in. Also coordinates the FIFO `VoiceUplink::AwaitInterruptBarrier` so
/// replayed onset PCM is sent strictly after `session.interrupt().await` completes.
#[derive(Clone)]
pub(super) struct SilentAckCloseFence {
    outbound_fence: Arc<Mutex<()>>,
    core_local_vad_gated: Arc<AtomicBool>,
    state: Arc<Mutex<SilentAckCloseState>>,
    interrupt_barrier: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
}

impl SilentAckCloseFence {
    pub(super) fn new(outbound_fence: Arc<Mutex<()>>) -> Self {
        Self {
            outbound_fence,
            core_local_vad_gated: Arc::new(AtomicBool::new(false)),
            state: Arc::new(Mutex::new(SilentAckCloseState::Inactive)),
            interrupt_barrier: Arc::new(Mutex::new(None)),
        }
    }

    /// Marks this session as attached to `Core`'s local `RoomVad` from turn creation (t = 0) so
    /// even a transcript arriving before `Core` processes its first frame cannot defeat the fence.
    pub(super) fn enable_core_local_vad_gate(&self) {
        self.core_local_vad_gated.store(true, Ordering::Release);
    }

    pub(super) fn arm(&self, force_local_gate: bool) {
        let _fence = self.outbound_fence.lock().unwrap();
        let mut st = self.state.lock().unwrap();
        if matches!(*st, SilentAckCloseState::Inactive | SilentAckCloseState::Closed) {
            *st = SilentAckCloseState::Closing {
                require_local_gate: force_local_gate
                    || self.core_local_vad_gated.load(Ordering::Acquire),
            };
        }
    }

    /// Clears an idle or un-claimed closing fence. Never drops a `ClaimedByLocalBargeIn` barrier
    /// prematurely (only `should_ignore_interrupt(true)` or `reset_on_exit()` retires a claim).
    pub(super) fn clear(&self) {
        let _fence = self.outbound_fence.lock().unwrap();
        let mut st = self.state.lock().unwrap();
        if !matches!(*st, SilentAckCloseState::ClaimedByLocalBargeIn) {
            *st = SilentAckCloseState::Inactive;
        }
    }

    /// Unconditionally resets fence state and drops any unreleased barrier when the live loop exits.
    pub(super) fn reset_on_exit(&self) {
        let _fence = self.outbound_fence.lock().unwrap();
        *self.state.lock().unwrap() = SilentAckCloseState::Inactive;
        let _ = self.interrupt_barrier.lock().unwrap().take();
    }

    pub(super) fn is_closing(&self) -> bool {
        matches!(
            *self.state.lock().unwrap(),
            SilentAckCloseState::Closing { .. }
        )
    }

    pub(super) fn is_closed(&self) -> bool {
        matches!(*self.state.lock().unwrap(), SilentAckCloseState::Closed)
    }

    /// Atomically claims `ClaimedByLocalBargeIn` under `outbound_fence`, creating a FIFO
    /// interrupt barrier released after `session.interrupt().await` completes and running
    /// `on_claim(barrier_rx)` inside the same critical section.
    pub(super) fn try_claim_local_barge_in(
        &self,
        on_claim: impl FnOnce(tokio::sync::oneshot::Receiver<()>),
    ) -> bool {
        let _fence = self.outbound_fence.lock().unwrap();
        let mut st = self.state.lock().unwrap();
        if matches!(*st, SilentAckCloseState::Closing { .. }) {
            *st = SilentAckCloseState::ClaimedByLocalBargeIn;
            let (tx, rx) = tokio::sync::oneshot::channel();
            *self.interrupt_barrier.lock().unwrap() = Some(tx);
            on_claim(rx);
            true
        } else {
            false
        }
    }

    /// Arms a FIFO interrupt barrier under `outbound_fence` for a non-closing local barge-in
    /// (such as interrupting an in-flight tool during `Phase::Thinking`) so replayed onset PCM
    /// reaches the transport strictly after `session.interrupt().await` finishes.
    pub(super) fn arm_interrupt_barrier(
        &self,
        on_arm: impl FnOnce(tokio::sync::oneshot::Receiver<()>),
    ) {
        let _fence = self.outbound_fence.lock().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        *self.interrupt_barrier.lock().unwrap() = Some(tx);
        on_arm(rx);
    }

    /// Releases the FIFO uplink barrier after `session.interrupt().await` finishes so replayed
    /// barge-in speech onset reaches the transport strictly after cancellation clears stale audio.
    pub(super) fn release_interrupt_barrier(&self) {
        if let Some(tx) = self.interrupt_barrier.lock().unwrap().take() {
            let _ = tx.send(());
        }
    }

    /// Arbitrates terminal close (`SilentAckCloseTimeout` or `PlaybackComplete`) atomically
    /// against `Core` local barge-in.
    pub(super) fn try_claim_close(&self) -> CloseClaim {
        let _fence = self.outbound_fence.lock().unwrap();
        let mut st = self.state.lock().unwrap();
        match *st {
            SilentAckCloseState::Closing { .. } => {
                *st = SilentAckCloseState::Closed;
                CloseClaim::Close
            }
            SilentAckCloseState::ClaimedByLocalBargeIn => CloseClaim::SkipForLocalBargeIn,
            SilentAckCloseState::Inactive | SilentAckCloseState::Closed => CloseClaim::Close,
        }
    }

    /// Arbitrates `VoiceEvent::Interrupted` atomically. Returns `true` when the interrupt must
    /// be ignored (uncorroborated `server_vad` during `Closing`, or duplicate server ack while
    /// `ClaimedByLocalBargeIn` already owns the interruption).
    pub(super) fn should_ignore_interrupt(&self, is_local_barge_in: bool) -> bool {
        let _fence = self.outbound_fence.lock().unwrap();
        let mut st = self.state.lock().unwrap();
        if is_local_barge_in {
            *st = SilentAckCloseState::Inactive;
            return false;
        }
        matches!(
            *st,
            SilentAckCloseState::Closing { .. } | SilentAckCloseState::ClaimedByLocalBargeIn
        )
    }

    /// Returns `true` when an uncorroborated transcript (`InputTranscript` /
    /// `InputTranscriptComplete`) arriving during an armed or locally-claimed silent-ack closing
    /// window must be ignored instead of clearing the close deadline or replay barrier.
    pub(super) fn should_ignore_uncorroborated_transcript(&self) -> bool {
        let _fence = self.outbound_fence.lock().unwrap();
        matches!(
            *self.state.lock().unwrap(),
            SilentAckCloseState::Closing {
                require_local_gate: true
            } | SilentAckCloseState::ClaimedByLocalBargeIn
        )
    }
}

pub(super) fn is_spoken_refusal_or_non_answer(answer: &str) -> bool {
    let lower = answer.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    const REFUSAL_PATTERNS: &[&str] = &[
        "didn't catch",
        "did not catch",
        "couldn't hear",
        "could not hear",
        "couldn't understand",
        "could not understand",
        "don't understand",
        "do not understand",
        "can't understand",
        "cannot understand",
        "say that again",
        "repeat that",
        "only speak",
        "only understand",
        "don't speak that language",
        "not sure what you",
        "לא הבנתי",
        "לא שמעתי",
        "לא קלטתי",
        "не понял",
        "не расслышал",
    ];
    REFUSAL_PATTERNS.iter().any(|pat| lower.contains(pat))
}

pub(super) fn is_turn_confirmable_for_wake(
    input_class: TranscriptClass,
    answer: &str,
    succeeded_domain_tool: bool,
    self_echo_suppressed: bool,
) -> bool {
    if self_echo_suppressed {
        return false;
    }
    if matches!(input_class, TranscriptClass::OutOfHousehold) {
        return false;
    }
    if !succeeded_domain_tool && matches!(input_class, TranscriptClass::Empty) {
        return false;
    }
    if !succeeded_domain_tool && is_spoken_refusal_or_non_answer(answer) {
        return false;
    }
    true
}

/// Fallback local-VAD speech-end detector used on `LiveVoiceTurnHandle::push_capture_frame`
/// whenever `Core` has not explicitly called [`super::LiveVoiceTurnHandle::mark_local_vad_eos`].
/// Detects confirmed speech (`>= 6` frames = `120 ms` above `SPEAKER_LEAD_IN_DBFS`) transitioning
/// into `ListeningAudioGate`'s `PostSpeechGated` comfort-noise/zero floor (`<= -65 dBFS` for
/// `>= 5` consecutive frames = `100 ms`), backdating the local EOS timestamp to the gate edge.
#[derive(Default)]
pub(super) struct LocalVadEosFallback {
    speech_frames: u32,
    gated_silence_frames: u32,
}

impl LocalVadEosFallback {
    const SPEECH_CONFIRM_FRAMES: u32 = 6;
    const GATED_SILENCE_DBFS: f32 = -65.0;
    const GATED_CONFIRM_FRAMES: u32 = 5;
    const GATED_BACKDATE_MS: u64 = 100;

    pub(super) fn reset(&mut self) {
        self.speech_frames = 0;
        self.gated_silence_frames = 0;
    }

    pub(super) fn has_confirmed_speech(&self) -> bool {
        self.speech_frames >= Self::SPEECH_CONFIRM_FRAMES
    }

    /// Observe one 20 ms capture frame; returns `Some(backdate_ms)` on the exact transition into
    /// confirmed post-speech gated silence.
    pub(super) fn observe(&mut self, rms_dbfs: f32) -> Option<u64> {
        if rms_dbfs >= SPEAKER_LEAD_IN_DBFS {
            self.speech_frames = self.speech_frames.saturating_add(1);
            self.gated_silence_frames = 0;
            None
        } else if self.speech_frames >= Self::SPEECH_CONFIRM_FRAMES
            && rms_dbfs <= Self::GATED_SILENCE_DBFS
        {
            self.gated_silence_frames = self.gated_silence_frames.saturating_add(1);
            if self.gated_silence_frames == Self::GATED_CONFIRM_FRAMES {
                Some(Self::GATED_BACKDATE_MS)
            } else {
                None
            }
        } else {
            self.gated_silence_frames = 0;
            None
        }
    }
}
