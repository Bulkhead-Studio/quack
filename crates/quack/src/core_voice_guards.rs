// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Deep `Core` voice-turn guards and alarm tool backend adapter:
//! - [`LocalEosIdleGrace`]: strictly one-shot per duplex epoch bounded grace after locally
//!   confirmed human speech reaches `LOCAL_VAD_EOS_UNVOICED_FRAMES` near `listen_deadline`
//!   (zero replay cost when far from expiry; fails closed when Silero is absent).
//! - [`SilentAckBargeInGuard`]: local `RoomVad` evaluation and onset pre-roll buffering during
//!   `CloseMicPreserveSession` silent-ack closing windows so music bleed never leaves the device
//!   while genuine voice (`"stop"`, `"not that one"`) replays cleanly after `session.interrupt()`.
//! - [`CoreAlarmBackend`] / [`alarm_to_summary`]: `quack_agent::AlarmToolBackend` channel bridge.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use audio::VadFrameUpdate;

use super::{
    Alarm, AlarmToolOp, AlarmToolResp, CaptureFrame, ChanSender, CoreEvent, Phase, phrase_frames,
};

/// Pick the starting frame in a barge-in pre-roll ring to replay on local barge-in:
/// walk backward from the triggering speech frame, bridging short intra-phrase pauses up to
/// 120 ms (6 frames), stopping at any wider non-speech gap so earlier residual echo blips are
/// trimmed off, and backing up 80 ms (4 frames) for consonant onset.
pub(super) fn barge_in_preroll_start_index(preroll: &VecDeque<(CaptureFrame, bool)>) -> usize {
    let voiced = phrase_frames(preroll.iter().map(|(_, speech)| *speech));
    let keep = if voiced == 0 { 20 } else { voiced + 4 };
    preroll.len().saturating_sub(keep)
}

/// Builds a zero-PII `wake_detected` telemetry event from a wake detection and current phase.
pub(super) fn build_wake_detected_event(
    d: &wakeword::WakeDetection,
    safe_id: &str,
    phase: Phase,
) -> quack_agent::trace::WakeTelemetryEvent {
    let snap = crate::wake_thread::wake_telemetry_snapshot();
    let mut ev = quack_agent::trace::WakeTelemetryEvent::new("wake_detected");
    ev.wake_engine = Some(d.engine.as_str().to_string());
    ev.wake_phrase_id = Some(safe_id.to_string());
    ev.wake_mode = Some(if matches!(phase, Phase::Home | Phase::Offline | Phase::Error) {
        "wake".to_string()
    } else {
        "stream".to_string()
    });
    ev.score = Some(d.score);
    ev.threshold = Some(d.threshold);
    ev.adapt_pos = Some(snap.adapt_pos);
    ev.adapt_fp = Some(snap.adapt_fp);
    ev.adapt_max_neg_margin = snap.adapt_max_neg_margin;
    ev
}

/// Short, calm on-screen notice when a live voice turn cannot start due to a missing provider key.
pub(super) fn voice_start_error_notice(err: &str) -> Option<String> {
    if !err.contains("missing voice API key") {
        return None;
    }
    let (article, provider) = if err.contains("'openai'") || err.contains("OPENAI_API_KEY") {
        ("an", "OpenAI")
    } else if err.contains("'anthropic'") || err.contains("ANTHROPIC_API_KEY") {
        ("an", "Anthropic")
    } else if err.contains("'openrouter'") || err.contains("OPENROUTER_API_KEY") {
        ("an", "OpenRouter")
    } else {
        ("a", "Gemini")
    };
    Some(format!(
        "Voice needs {article} {provider} API key — add it in Phone Companion."
    ))
}

/// Short bounded grace window granted ONCE per duplex epoch after locally confirmed human speech
/// reaches local VAD EOS (`LOCAL_VAD_EOS_UNVOICED_FRAMES`) near `listen_deadline`, so
/// `LOCAL_VAD_COMMIT_UNVOICED_FRAMES` (1.0 s) + provider response RTT can finish instead of
/// `quack_followup_idle_timeout` dropping the turn.
pub(super) const LOCAL_EOS_IDLE_GRACE: Duration = Duration::from_millis(2_500);
const LOCAL_EOS_VERIFY_RING_SAMPLES: usize = 24_000;
const SILENT_ACK_PREROLL_FRAMES: usize = 50;

#[derive(Debug, Default)]
pub(super) struct LocalEosIdleGrace {
    deadline: Option<(u64, Instant)>,
    armed_epoch: u64,
    logged_epoch: u64,
    recent_pcm: VecDeque<i16>,
}

impl LocalEosIdleGrace {
    pub(super) fn clear(&mut self) {
        self.deadline = None;
        self.recent_pcm.clear();
    }

    pub(super) fn push_listening_frame(&mut self, samples: &[i16]) {
        self.recent_pcm.extend(samples.iter().copied());
        if self.recent_pcm.len() > LOCAL_EOS_VERIFY_RING_SAMPLES {
            let excess = self.recent_pcm.len() - LOCAL_EOS_VERIFY_RING_SAMPLES;
            self.recent_pcm.drain(..excess);
        }
    }

    pub(super) fn recent_pcm_contiguous(&mut self) -> &[i16] {
        self.recent_pcm.make_contiguous()
    }

    /// Grants at most ONE bounded grace extension per duplex `epoch`, running Silero verification
    /// ONLY when `listen_deadline` is within `LOCAL_EOS_IDLE_GRACE` (zero CPU cost far from
    /// expiry). Always verifies buffered audio through `vad.verify_speech_burst` so missing Silero,
    /// prediction failure, or server-only follow-up activity fail closed.
    pub(super) fn arm_if_confirmed(
        &mut self,
        epoch: u64,
        now: Instant,
        listen_deadline: Option<Instant>,
        media_origin: bool,
        vad: &mut crate::room_vad::RoomVad,
    ) {
        if self.armed_epoch == epoch {
            return;
        }
        let target = now + LOCAL_EOS_IDLE_GRACE;
        if listen_deadline.is_some_and(|d| target <= d) {
            return;
        }
        let pcm = self.recent_pcm.make_contiguous();
        if !vad.verify_speech_burst(pcm, media_origin) {
            return;
        }
        let bounded = listen_deadline.map_or(target, |d| target.min(d + LOCAL_EOS_IDLE_GRACE));
        self.armed_epoch = epoch;
        self.deadline = Some((epoch, bounded));
    }

    pub(super) fn on_speech_resumed(&mut self, listen_expired: bool, refund: bool) {
        if !listen_expired {
            self.deadline = None;
            if refund {
                self.armed_epoch = 0;
            }
        }
    }

    pub(super) fn refund(&mut self) {
        self.deadline = None;
        self.armed_epoch = 0;
    }

    pub(super) fn is_spent_for(&self, epoch: u64) -> bool {
        self.armed_epoch == epoch
    }

    /// Returns `true` if `listen_deadline` expiry should be deferred within the bounded post-EOS
    /// grace window, logging `quack_local_eos_idle_grace_active` once per duplex epoch.
    pub(super) fn should_defer_expiry(
        &mut self,
        epoch: u64,
        now: Instant,
        no_speech_expired: bool,
        locally_confirmed: bool,
        media_origin: bool,
    ) -> bool {
        if no_speech_expired || !locally_confirmed {
            return false;
        }
        let Some((armed_epoch, until)) = self.deadline else {
            return false;
        };
        if armed_epoch != epoch || now >= until {
            return false;
        }
        if self.logged_epoch != epoch {
            self.logged_epoch = epoch;
            log::info!(
                event = "quack_local_eos_idle_grace_active",
                media_origin = media_origin,
                remaining_ms = until.saturating_duration_since(now).as_millis() as u64;
                "Deferring follow-up idle timeout within bounded local-EOS grace"
            );
        }
        true
    }
}

#[derive(Debug, Default)]
pub(super) struct SilentAckBargeInGuard {
    armed: bool,
    preroll: VecDeque<(CaptureFrame, bool)>,
}

impl SilentAckBargeInGuard {
    pub(super) fn clear(&mut self) {
        self.armed = false;
        self.preroll.clear();
    }

    /// Disarms and resets `vad` + buffered onset frames when leaving the silent-ack closing window.
    pub(super) fn disarm_if_needed(&mut self, vad: &mut crate::room_vad::RoomVad) {
        if self.armed {
            self.armed = false;
            self.preroll.clear();
            vad.reset();
        }
    }

    /// Evaluates one post-AEC frame during `Phase::Thinking && handle.is_silent_ack_closing()`
    /// while holding audio locally (zero unconfirmed music bleed sent to the provider).
    /// Returns `Some((update, replay_frames))` when local `RoomVad` confirms a real person
    /// speaking, trimmed to the speech onset so the full command replays after `session.interrupt()`.
    pub(super) fn evaluate(
        &mut self,
        vad: &mut crate::room_vad::RoomVad,
        frame: &CaptureFrame,
        media_active: bool,
        ambient_floor_dbfs: Option<f32>,
    ) -> Option<(VadFrameUpdate, Vec<CaptureFrame>)> {
        if !self.armed {
            self.armed = true;
            self.preroll.clear();
            vad.reset();
            if media_active && let Some(ambient) = ambient_floor_dbfs {
                vad.seed_noise_floor_dbfs(ambient.max(vad.noise_floor_dbfs()));
            }
        }
        let update = if media_active {
            vad.feed_media_barge_in(&frame.samples)
        } else {
            vad.feed_armed(&frame.samples, false)
        };
        if self.preroll.len() >= SILENT_ACK_PREROLL_FRAMES {
            self.preroll.pop_front();
        }
        self.preroll
            .push_back((frame.clone(), vad.interruption_voiced()));
        if update.barge_in_triggered {
            self.armed = false;
            let start_idx = barge_in_preroll_start_index(&self.preroll);
            let replay: Vec<CaptureFrame> = self
                .preroll
                .drain(..)
                .skip(start_idx)
                .map(|(f, _)| f)
                .collect();
            Some((update, replay))
        } else {
            None
        }
    }
}

pub(super) fn alarm_to_summary(a: &Alarm) -> quack_agent::AlarmSummary {
    quack_agent::AlarmSummary {
        id: a.id,
        hour: a.hour,
        minute: a.minute,
        days: a.days,
        on: a.on,
        label: a.label.clone(),
        sunrise_mins: a.sunrise_mins,
        tone: a.tone.clone(),
    }
}

pub(super) struct CoreAlarmBackend {
    pub(super) core_tx: ChanSender<CoreEvent>,
}

impl CoreAlarmBackend {
    fn invoke(&self, op: AlarmToolOp) -> Result<AlarmToolResp, String> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.core_tx
            .send(CoreEvent::AlarmTool(op, tx))
            .map_err(|_| "alarm core unavailable".to_string())?;
        rx.recv()
            .map_err(|_| "alarm core request cancelled".to_string())?
    }
}

impl quack_agent::AlarmToolBackend for CoreAlarmBackend {
    fn list_alarms(&self) -> Vec<quack_agent::AlarmSummary> {
        match self.invoke(AlarmToolOp::List) {
            Ok(AlarmToolResp::List(items)) => items,
            _ => Vec::new(),
        }
    }

    fn set_alarm(
        &self,
        hour: u8,
        minute: u8,
        days: u8,
        label: Option<String>,
        sunrise_mins: u8,
        tone: Option<String>,
    ) -> Result<quack_agent::AlarmSummary, String> {
        match self.invoke(AlarmToolOp::Set {
            hour,
            minute,
            days,
            label,
            sunrise_mins,
            tone,
        })? {
            AlarmToolResp::One(a) => Ok(a),
            AlarmToolResp::List(_) => Err("unexpected alarm response".into()),
        }
    }

    fn toggle_alarm(
        &self,
        target: quack_agent::AlarmTarget,
        enabled: Option<bool>,
    ) -> Result<quack_agent::AlarmSummary, String> {
        match self.invoke(AlarmToolOp::Toggle { target, enabled })? {
            AlarmToolResp::One(a) => Ok(a),
            AlarmToolResp::List(_) => Err("unexpected alarm response".into()),
        }
    }

    fn cancel_alarm(
        &self,
        target: quack_agent::AlarmTarget,
    ) -> Result<quack_agent::AlarmSummary, String> {
        match self.invoke(AlarmToolOp::Cancel { target })? {
            AlarmToolResp::One(a) => Ok(a),
            AlarmToolResp::List(_) => Err("unexpected alarm response".into()),
        }
    }
}
