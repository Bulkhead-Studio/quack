// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Provider-agnostic `VoiceInbox` (`WHEN_IDLE` delivery for async jobs & Canvas events).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Notify;

use crate::jobs::JobEvent;
use crate::policy::{check_family_safe, sanitize_json, sanitize_text};
use crate::state::FocusMode;

/// Default coalescing window for rapid Canvas tap/prompt bursts per session.
pub const DEFAULT_PROMPT_DEBOUNCE: Duration = Duration::from_millis(350);

/// Maximum queued job events retained before oldest entries are evicted.
const MAX_PENDING_EVENTS: usize = 32;

/// Latest silent Canvas state snapshot (never wakes or interrupts voice).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanvasStateSnapshot {
    pub session_id: String,
    pub round_id: u64,
    pub payload: Value,
    pub updated_at_ms: u64,
}

/// Deliverable event queued for `WHEN_IDLE` injection into the live voice session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum VoiceInboxEvent {
    JobReady {
        job_id: String,
        kind: String,
        label: String,
        summary: String,
        commands: Vec<String>,
        turn_id: u64,
    },
    JobFailed {
        job_id: String,
        kind: String,
        label: String,
        error: String,
        turn_id: u64,
    },
    CanvasPrompt {
        session_id: String,
        round_id: u64,
        text: String,
        payload: Value,
    },
}

#[derive(Debug, Clone)]
struct PendingCanvasPrompt {
    round_id: u64,
    text: String,
    payload: Value,
    received_at: Instant,
}

#[derive(Default)]
struct InboxState {
    events: VecDeque<VoiceInboxEvent>,
    canvas_prompts: HashMap<String, PendingCanvasPrompt>,
}

impl InboxState {
    fn push_job_event(&mut self, event: VoiceInboxEvent) {
        while self.events.len() >= MAX_PENDING_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }

    fn upsert_canvas_prompt(
        &mut self,
        session_id: String,
        round_id: u64,
        text: String,
        payload: Value,
        now: Instant,
    ) {
        if !self.canvas_prompts.contains_key(&session_id)
            && self.canvas_prompts.len() >= MAX_PENDING_EVENTS
            && let Some(oldest_key) = self
                .canvas_prompts
                .iter()
                .min_by_key(|(_, entry)| entry.received_at)
                .map(|(k, _)| k.clone())
        {
            self.canvas_prompts.remove(&oldest_key);
        }
        self.canvas_prompts.insert(
            session_id,
            PendingCanvasPrompt {
                round_id,
                text,
                payload,
                received_at: now,
            },
        );
    }
}

/// Provider-agnostic `WHEN_IDLE` inbox bridging background jobs and Canvas events to voice.
pub struct VoiceInbox {
    latest_canvas_state: Mutex<Option<CanvasStateSnapshot>>,
    inner: Mutex<InboxState>,
    debounce: Duration,
    notify: Arc<Notify>,
}

impl Default for VoiceInbox {
    fn default() -> Self {
        Self::new()
    }
}

impl VoiceInbox {
    pub fn new() -> Self {
        Self::with_debounce(DEFAULT_PROMPT_DEBOUNCE)
    }

    pub fn with_debounce(debounce: Duration) -> Self {
        Self {
            latest_canvas_state: Mutex::new(None),
            inner: Mutex::new(InboxState::default()),
            debounce,
            notify: Arc::new(Notify::new()),
        }
    }

    /// Record silent Canvas UI state without queuing a voice wakeup or notifying listeners.
    pub fn update_canvas_state(
        &self,
        session_id: impl Into<String>,
        round_id: u64,
        payload: Value,
    ) {
        let snapshot = CanvasStateSnapshot {
            session_id: sanitize_text(&session_id.into(), 128),
            round_id,
            payload: sanitize_json(payload, 512),
            updated_at_ms: now_ms(),
        };
        *self.latest_canvas_state.lock().unwrap() = Some(snapshot);
    }

    pub fn latest_canvas_state(&self) -> Option<CanvasStateSnapshot> {
        self.latest_canvas_state.lock().unwrap().clone()
    }

    pub fn clear_canvas_state(&self) {
        *self.latest_canvas_state.lock().unwrap() = None;
    }

    /// Enqueue a terminal job notification (`Ready` / `Failed`); progress ticks are ignored.
    pub fn push_job_event(&self, event: JobEvent) {
        let inbox_event = match event {
            JobEvent::Ready(rec) => VoiceInboxEvent::JobReady {
                job_id: rec.job_id,
                kind: rec.kind,
                label: rec.label,
                summary: rec.result_ref.unwrap_or(rec.stage),
                commands: Vec::new(),
                turn_id: rec.turn_id,
            },
            JobEvent::Failed(rec) => VoiceInboxEvent::JobFailed {
                job_id: rec.job_id,
                kind: rec.kind,
                label: rec.label,
                error: rec.error.unwrap_or(rec.stage),
                turn_id: rec.turn_id,
            },
            JobEvent::Registered(_) | JobEvent::StageUpdated(_) | JobEvent::Cancelled(_) => return,
        };
        self.push_event(inbox_event);
    }

    /// Enqueue a `VoiceInboxEvent` directly and wake listeners.
    pub fn push_event(&self, event: VoiceInboxEvent) {
        self.push_event_at(event, Instant::now());
    }

    fn push_event_at(&self, event: VoiceInboxEvent, now: Instant) {
        if let VoiceInboxEvent::JobReady { kind, .. } | VoiceInboxEvent::JobFailed { kind, .. } = &event
            && !crate::jobs::household_job(kind)
        {
            return;
        }
        {
            let mut inner = self.inner.lock().unwrap();
            match event {
                VoiceInboxEvent::CanvasPrompt {
                    session_id,
                    round_id,
                    text,
                    payload,
                } => {
                    inner.upsert_canvas_prompt(session_id, round_id, text, payload, now);
                }
                other => inner.push_job_event(other),
            }
        }
        self.notify.notify_one();
    }

    /// Queue a debounced Canvas prompt for `session_id`, coalescing rapid taps.
    pub fn push_canvas_prompt(
        &self,
        session_id: impl Into<String>,
        round_id: u64,
        text: impl Into<String>,
        payload: Value,
    ) {
        self.push_canvas_prompt_at(session_id, round_id, text, payload, Instant::now());
    }

    /// Deterministic timestamp variant of [`Self::push_canvas_prompt`] for tests.
    pub fn push_canvas_prompt_at(
        &self,
        session_id: impl Into<String>,
        round_id: u64,
        text: impl Into<String>,
        payload: Value,
        now: Instant,
    ) {
        self.push_event_at(
            VoiceInboxEvent::CanvasPrompt {
                session_id: session_id.into(),
                round_id,
                text: text.into(),
                payload,
            },
            now,
        );
    }

    pub fn notify_handle(&self) -> Arc<Notify> {
        Arc::clone(&self.notify)
    }

    pub async fn notified(&self) {
        self.notify.notified().await;
    }

    pub fn pending_count(&self) -> usize {
        let inner = self.inner.lock().unwrap();
        inner.events.len() + inner.canvas_prompts.len()
    }

    /// Drain deliverable events when the voice session is idle, respecting Focus mode,
    /// prompt debouncing, stale `turn_id` fencing, sanitization, and family-safety checks.
    pub fn drain_when_idle(
        &self,
        focus: FocusMode,
        active_turn_id: Option<u64>,
    ) -> Option<String> {
        self.drain_when_idle_at(focus, active_turn_id, Instant::now())
    }

    /// Deterministic timestamp variant of [`Self::drain_when_idle`] for tests.
    pub fn drain_when_idle_at(
        &self,
        focus: FocusMode,
        active_turn_id: Option<u64>,
        now: Instant,
    ) -> Option<String> {
        self.drain_matching_canvas(focus, active_turn_id, now, |_, _| true)
    }

    /// Drain only Canvas prompts from the currently open session and round.
    pub fn drain_when_idle_scoped(
        &self,
        focus: FocusMode,
        active_turn_id: Option<u64>,
        active_canvas: Option<(&str, u64)>,
    ) -> Option<String> {
        self.drain_when_idle_scoped_at(focus, active_turn_id, active_canvas, Instant::now())
    }

    pub fn drain_when_idle_scoped_at(
        &self,
        focus: FocusMode,
        active_turn_id: Option<u64>,
        active_canvas: Option<(&str, u64)>,
        now: Instant,
    ) -> Option<String> {
        self.drain_matching_canvas(focus, active_turn_id, now, |session, round| {
            Some((session, round)) == active_canvas
        })
    }

    fn drain_matching_canvas(
        &self,
        focus: FocusMode,
        active_turn_id: Option<u64>,
        now: Instant,
        matches_canvas: impl Fn(&str, u64) -> bool,
    ) -> Option<String> {
        if focus.is_sleep() {
            let mut inner = self.inner.lock().unwrap();
            inner.events.clear();
            inner.canvas_prompts.clear();
            return None;
        }

        let (job_events, ready_prompts) = {
            let mut inner = self.inner.lock().unwrap();
            let job_events: Vec<VoiceInboxEvent> = inner.events.drain(..).collect();

            inner.canvas_prompts.retain(|session, entry| matches_canvas(session, entry.round_id));
            let ready_keys: Vec<String> = inner
                .canvas_prompts
                .iter()
                .filter(|(_, entry)| now.saturating_duration_since(entry.received_at) >= self.debounce)
                .map(|(k, _)| k.clone())
                .collect();

            let mut ready_prompts = Vec::with_capacity(ready_keys.len());
            for key in ready_keys {
                if let Some(entry) = inner.canvas_prompts.remove(&key) {
                    ready_prompts.push((key, entry));
                }
            }
            ready_prompts.sort_by(|a, b| {
                a.1.received_at
                    .cmp(&b.1.received_at)
                    .then_with(|| a.0.cmp(&b.0))
            });

            (job_events, ready_prompts)
        };

        let mut lines = Vec::new();

        for event in job_events {
            match event {
                VoiceInboxEvent::JobReady {
                    kind,
                    label,
                    summary,
                    commands,
                    turn_id,
                    ..
                } => {
                    if is_stale_turn(active_turn_id, turn_id) {
                        continue;
                    }
                    if let Some(line) = format_job_ready(&kind, &label, &summary, &commands) {
                        lines.push(line);
                    }
                }
                VoiceInboxEvent::JobFailed {
                    kind,
                    label,
                    error,
                    turn_id,
                    ..
                } => {
                    if is_stale_turn(active_turn_id, turn_id) {
                        continue;
                    }
                    if let Some(line) = format_job_failed(&kind, &label, &error) {
                        lines.push(line);
                    }
                }
                VoiceInboxEvent::CanvasPrompt {
                    round_id,
                    text,
                    payload,
                    ..
                } => {
                    if let Some(line) = format_canvas_prompt(round_id, &text, payload) {
                        lines.push(line);
                    }
                }
            }
        }

        for (_, prompt) in ready_prompts {
            if let Some(line) = format_canvas_prompt(prompt.round_id, &prompt.text, prompt.payload)
            {
                lines.push(line);
            }
        }

        if lines.is_empty() {
            None
        } else {
            Some(format!("[System Update]\n{}", lines.join("\n")))
        }
    }
}

fn is_stale_turn(active_turn_id: Option<u64>, event_turn_id: u64) -> bool {
    active_turn_id.is_some_and(|cur| event_turn_id != 0 && event_turn_id != cur)
}

fn format_job_ready(
    kind: &str,
    label: &str,
    summary: &str,
    commands: &[String],
) -> Option<String> {
    let kind = sanitize_text(kind.trim(), 256);
    let label = sanitize_text(label.trim(), 256);
    let summary = sanitize_text(summary.trim(), 256);
    let clean_commands: Vec<String> = commands
        .iter()
        .map(|c| sanitize_text(c.trim(), 256))
        .filter(|c| !c.is_empty())
        .collect();

    if check_family_safe(&kind).is_err()
        || check_family_safe(&label).is_err()
        || check_family_safe(&summary).is_err()
        || clean_commands.iter().any(|c| check_family_safe(c).is_err())
    {
        return None;
    }

    let line = if clean_commands.is_empty() {
        format!("- Job ready ({kind}): {label} — {summary}")
    } else {
        format!(
            "- Job ready ({kind}): {label} — {summary} | commands: [{}]",
            clean_commands.join(", ")
        )
    };
    check_family_safe(&line).ok().map(|()| line)
}

fn format_job_failed(kind: &str, label: &str, error: &str) -> Option<String> {
    let kind = sanitize_text(kind.trim(), 256);
    let label = sanitize_text(label.trim(), 256);
    let error = sanitize_text(error.trim(), 256);

    if check_family_safe(&kind).is_err()
        || check_family_safe(&label).is_err()
        || check_family_safe(&error).is_err()
    {
        return None;
    }

    let line = format!("- Job failed ({kind}): {label} — {error}");
    check_family_safe(&line).ok().map(|()| line)
}

fn format_canvas_prompt(round_id: u64, text: &str, payload: Value) -> Option<String> {
    let clean_text = sanitize_text(text.trim(), 256);
    let clean_payload = sanitize_json(payload, 256);

    if check_family_safe(&clean_text).is_err() || check_family_safe_json(&clean_payload).is_err() {
        return None;
    }

    let payload_suffix = if clean_payload.is_null()
        || clean_payload
            .as_object()
            .is_some_and(serde_json::Map::is_empty)
        || clean_payload.as_array().is_some_and(Vec::is_empty)
    {
        String::new()
    } else {
        let preview = sanitize_text(&clean_payload.to_string(), 256);
        if check_family_safe(&preview).is_err() {
            return None;
        }
        format!(" | data: {preview}")
    };

    let line = format!("- Canvas touch (round {round_id}): {clean_text}{payload_suffix}");
    check_family_safe(&line).ok().map(|()| line)
}

fn check_family_safe_json(value: &Value) -> Result<(), &'static str> {
    match value {
        Value::String(s) => check_family_safe(s),
        Value::Array(items) => {
            for item in items {
                check_family_safe_json(item)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for (k, v) in map {
                check_family_safe(k)?;
                check_family_safe_json(v)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{JobRecord, JobStatus};
    use serde_json::json;

    fn sample_record(job_id: &str, status: JobStatus, turn_id: u64) -> JobRecord {
        JobRecord {
            job_id: job_id.to_string(),
            kind: "sounds.create".to_string(),
            label: "Creating ocean waves".to_string(),
            status,
            stage: "Synthesizing".to_string(),
            progress: 0.5,
            result_ref: Some("sounds/ocean-waves".to_string()),
            error: None,
            turn_id,
            created_at_ms: 1000,
            updated_at_ms: 2000,
        }
    }

    #[test]
    fn update_canvas_state_stores_silently_without_queuing_or_waking() {
        let inbox = VoiceInbox::new();
        let notify = inbox.notify_handle();
        let mut notified_fut = std::pin::pin!(notify.notified());

        // Poll once before state update so we can observe if notify_one() fires.
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        assert!(notified_fut.as_mut().poll(&mut cx).is_pending());

        inbox.update_canvas_state(
            "canvas-1",
            3,
            json!({"selected": "card-b\u{E0049}", "count": 2}),
        );

        assert_eq!(inbox.pending_count(), 0);
        assert!(inbox.drain_when_idle(FocusMode::Off, None).is_none());
        assert!(
            notified_fut.as_mut().poll(&mut cx).is_pending(),
            "update_canvas_state must never wake notify"
        );

        let snap = inbox.latest_canvas_state().unwrap();
        assert_eq!(snap.session_id, "canvas-1");
        assert_eq!(snap.round_id, 3);
        assert_eq!(snap.payload["selected"], "card-b");

        inbox.clear_canvas_state();
        assert!(inbox.latest_canvas_state().is_none());
    }

    #[test]
    fn canvas_prompt_debounces_350ms_and_coalesces_same_session() {
        let inbox = VoiceInbox::new();
        let t0 = Instant::now();

        inbox.push_canvas_prompt_at("sess-1", 1, "First tap", json!({"step": 1}), t0);
        inbox.push_canvas_prompt_at(
            "sess-1",
            2,
            "Second tap",
            json!({"step": 2}),
            t0 + Duration::from_millis(100),
        );
        inbox.push_canvas_prompt_at(
            "sess-1",
            3,
            "Final tap",
            json!({"step": 3}),
            t0 + Duration::from_millis(200),
        );

        assert_eq!(inbox.pending_count(), 1);

        // Before 350 ms since last tap (t0 + 200 + 349 = t0 + 549), nothing drains.
        assert!(
            inbox
                .drain_when_idle_at(FocusMode::Off, None, t0 + Duration::from_millis(549))
                .is_none()
        );
        assert_eq!(inbox.pending_count(), 1);

        // At exactly 350 ms since the latest tap (t0 + 550), only the newest tap drains.
        let drained = inbox
            .drain_when_idle_at(FocusMode::Off, None, t0 + Duration::from_millis(550))
            .expect("debounced prompt should drain at >= 350ms");
        assert!(drained.starts_with("[System Update]\n"));
        assert!(drained.contains("Canvas touch (round 3): Final tap"));
        assert!(!drained.contains("First tap"));
        assert!(!drained.contains("Second tap"));
        assert_eq!(inbox.pending_count(), 0);
    }

    #[test]
    fn scoped_drain_discards_stale_and_closed_canvas_prompts_before_debounce() {
        let inbox = VoiceInbox::new();
        let now = Instant::now();
        let ready = now + Duration::from_secs(1);
        inbox.push_canvas_prompt_at("other", 2, "Wrong session", json!({}), now);
        inbox.push_canvas_prompt_at("open", 1, "Wrong round", json!({}), now);
        assert!(inbox.drain_when_idle_scoped_at(FocusMode::Off, None, Some(("open", 2)), now).is_none());
        assert_eq!(inbox.pending_count(), 0);

        inbox.push_canvas_prompt_at("open", 2, "Current answer", json!({}), now);
        let msg = inbox.drain_when_idle_scoped_at(FocusMode::Off, None, Some(("open", 2)), ready).unwrap();
        assert!(msg.contains("Current answer"));
        inbox.push_canvas_prompt_at("open", 2, "Closed canvas", json!({}), now);
        assert!(inbox.drain_when_idle_scoped(FocusMode::Off, None, None).is_none());
        assert_eq!(inbox.pending_count(), 0);
    }

    #[test]
    fn sleep_focus_suppresses_and_clears_wakeups() {
        let inbox = VoiceInbox::new();
        let t0 = Instant::now();

        inbox.push_event(VoiceInboxEvent::JobReady {
            job_id: "j1".to_string(),
            kind: "sounds.create".to_string(),
            label: "Rain".to_string(),
            summary: "Ready to play".to_string(),
            commands: vec!["sounds.play".to_string()],
            turn_id: 5,
        });
        inbox.push_canvas_prompt_at("sess-1", 1, "Tap", json!({}), t0);
        assert_eq!(inbox.pending_count(), 2);

        assert!(
            inbox
                .drain_when_idle_at(FocusMode::Sleep, Some(5), t0 + Duration::from_secs(1))
                .is_none()
        );
        assert_eq!(inbox.pending_count(), 0);
        assert!(
            inbox
                .drain_when_idle_at(FocusMode::Off, Some(5), t0 + Duration::from_secs(2))
                .is_none()
        );
    }

    #[test]
    fn stale_turn_id_is_dropped_while_matching_and_zero_turn_deliver() {
        let inbox = VoiceInbox::new();

        inbox.push_event(VoiceInboxEvent::JobReady {
            job_id: "stale".to_string(),
            kind: "sounds.create".to_string(),
            label: "Stale sound".to_string(),
            summary: "Old turn".to_string(),
            commands: vec![],
            turn_id: 41,
        });
        inbox.push_event(VoiceInboxEvent::JobReady {
            job_id: "current".to_string(),
            kind: "sounds.create".to_string(),
            label: "Current sound".to_string(),
            summary: "Active turn".to_string(),
            commands: vec!["sounds.play".to_string()],
            turn_id: 42,
        });
        inbox.push_event(VoiceInboxEvent::JobFailed {
            job_id: "global".to_string(),
            kind: "character.create".to_string(),
            label: "Owl".to_string(),
            error: "Timed out".to_string(),
            turn_id: 0,
        });

        let drained = inbox
            .drain_when_idle(FocusMode::Off, Some(42))
            .expect("matching and turn_id=0 events should deliver");
        assert!(!drained.contains("Stale sound"));
        assert!(drained.contains("Job ready (sounds.create): Current sound — Active turn | commands: [sounds.play]"));
        assert!(!drained.contains("Owl"));
    }

    #[test]
    fn push_job_event_converts_terminal_ready_failed_and_ignores_others() {
        let inbox = VoiceInbox::new();

        inbox.push_job_event(JobEvent::Registered(sample_record("j1", JobStatus::Queued, 1)));
        inbox.push_job_event(JobEvent::StageUpdated(sample_record(
            "j1",
            JobStatus::Running,
            1,
        )));
        inbox.push_job_event(JobEvent::Cancelled(sample_record(
            "j1",
            JobStatus::Cancelled,
            1,
        )));
        assert_eq!(inbox.pending_count(), 0);

        let mut ready_rec = sample_record("j2", JobStatus::Ready, 2);
        ready_rec.result_ref = Some("sounds/ocean-waves".to_string());
        inbox.push_job_event(JobEvent::Ready(ready_rec));

        let mut failed_rec = sample_record("j3", JobStatus::Failed, 2);
        failed_rec.result_ref = None;
        failed_rec.error = Some("network error".to_string());
        inbox.push_job_event(JobEvent::Failed(failed_rec));

        assert_eq!(inbox.pending_count(), 2);
        let msg = inbox.drain_when_idle(FocusMode::Off, Some(2)).unwrap();
        assert!(msg.contains("Job ready (sounds.create): Creating ocean waves — sounds/ocean-waves"));
        assert!(msg.contains("Job failed (sounds.create): Creating ocean waves — network error"));
    }

    #[test]
    fn sanitization_strips_hidden_controls_and_drops_unsafe_content() {
        let inbox = VoiceInbox::new();
        let t0 = Instant::now();

        let poisoned_label = format!("Safe{} Label\u{202E}\u{200B}", "\u{E0049}\u{E0047}");
        inbox.push_event(VoiceInboxEvent::JobReady {
            job_id: "clean".to_string(),
            kind: "sounds.create".to_string(),
            label: poisoned_label,
            summary: "Ready\u{0007} now".to_string(),
            commands: vec![],
            turn_id: 1,
        });

        inbox.push_event(VoiceInboxEvent::JobReady {
            job_id: "unsafe-job".to_string(),
            kind: "sounds.create".to_string(),
            label: "nude portrait".to_string(),
            summary: "blocked".to_string(),
            commands: vec![],
            turn_id: 1,
        });

        inbox.push_canvas_prompt_at(
            "sess-unsafe",
            1,
            "graphic violence scene",
            json!({}),
            t0,
        );
        inbox.push_canvas_prompt_at(
            "sess-safe",
            2,
            "Choose\u{200B} green\u{E0041} frog",
            json!({"choice": "frog\u{202E}"}),
            t0,
        );

        let drained = inbox
            .drain_when_idle_at(FocusMode::Off, Some(1), t0 + Duration::from_secs(1))
            .unwrap();
        assert!(drained.contains("Safe Label — Ready now"));
        assert!(drained.contains("Canvas touch (round 2): Choose green frog | data: {\"choice\":\"frog\"}"));
        assert!(!drained.contains("nude"));
        assert!(!drained.contains("graphic violence"));
    }
}
