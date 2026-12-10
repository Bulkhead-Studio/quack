// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Linux appliance adapter over [`quack_agent::duplex::DuplexTurnController`], binding
//! `audio::SourceId` and `audio::VadFrameUpdate` cleanly with zero state-machine duplication.

use std::ops::{Deref, DerefMut};
use std::time::Instant;

use audio::{SourceId, VadFrameUpdate};

pub use quack_agent::duplex::{
    BARGE_IN_NO_SPEECH_TIMEOUT, CONVERSATION_FOLLOWUP_SPEECH_CONFIRM_MS,
    FOLLOWUP_SPEECH_CONFIRM_MS, FollowupPolicy, INITIAL_LISTEN_EXTEND, INITIAL_LISTEN_MAX,
    INITIAL_LISTEN_TIMEOUT, MEDIA_SPEECH_CONFIRM_GRACE, SILENT_ACK_PILL_TTL, ToolTurnOutcome,
    TurnClosurePolicy, VoiceAckMode, WAKE_NO_SPEECH_TIMEOUT, WAKE_SPEECH_CONFIRM_MS,
    classify_turn_closure, classify_voice_ack, classify_voice_ack_for_media,
    receipt_needs_confirmation, should_chime_only_ack,
};

pub type DuplexState = quack_agent::duplex::DuplexState<SourceId>;
pub type DuplexVadAction = quack_agent::duplex::DuplexVadAction<SourceId>;

/// Appliance-bound wrapper over `quack_agent::duplex::DuplexTurnController<audio::SourceId>`.
#[derive(Debug, Clone, Default)]
pub struct DuplexTurnController(quack_agent::duplex::DuplexTurnController<SourceId>);

impl DuplexTurnController {
    pub fn new(policy: FollowupPolicy) -> Self {
        Self(quack_agent::duplex::DuplexTurnController::new(policy))
    }

    /// Evaluates one `audio::VadFrameUpdate` against the shared pure-Rust duplex state machine.
    pub fn on_vad_frame(
        &mut self,
        now: Instant,
        update: VadFrameUpdate,
        aec_enabled: bool,
    ) -> DuplexVadAction {
        let portable = quack_agent::duplex::DuplexVadUpdate {
            peak_prob: update.peak_prob,
            voice_active: update.voice_active,
            sustained_speech_ms: update.sustained_speech_ms,
            barge_in_triggered: update.barge_in_triggered,
            followup_speech_triggered: update.followup_speech_triggered,
        };
        self.0.on_vad_frame(now, portable, aec_enabled)
    }

    #[cfg(all(test, feature = "qa"))]
    pub(crate) fn set_listen_window_for_test(&mut self, started_at: Instant, deadline: Instant) {
        self.0.set_listen_window_for_test(started_at, deadline);
    }

    #[cfg(all(test, feature = "qa"))]
    pub(crate) fn set_no_speech_deadline_for_test(&mut self, no_speech_deadline: Option<Instant>) {
        self.0.set_no_speech_deadline_for_test(no_speech_deadline);
    }

    #[cfg(all(test, feature = "qa"))]
    pub(crate) fn set_speaking_started_at_for_test(&mut self, started_at: Instant) {
        self.0.set_speaking_started_at_for_test(started_at);
    }

    #[cfg(all(test, feature = "qa"))]
    pub(crate) fn set_uplink_unmute_for_test(&mut self, until: Option<Instant>) {
        self.0.set_uplink_unmute_for_test(until);
    }
}

impl Deref for DuplexTurnController {
    type Target = quack_agent::duplex::DuplexTurnController<SourceId>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for DuplexTurnController {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
