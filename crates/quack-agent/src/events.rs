// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Central deterministic Event Bus and Ambient Moment Coordinator for Project Quack.
//!
//! Collects normalized appliance events (`PresenceZoneChanged`, `WeatherUpdated`,
//! `FocusModeChanged`, `UserInteracted`, `Custom`) in a bounded ring buffer,
//! broadcasts them to live subscribers, and evaluates calm, silent (`0 dB`)
//! ambient moment policies such as First-Sight Morning Weather.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

/// Broadcast channel capacity for live event subscribers.
pub const EVENT_CHANNEL_CAPACITY: usize = 64;

/// Maximum number of recent events retained in the in-memory ring buffer.
pub const RECENT_EVENTS_CAPACITY: usize = 32;

/// Maximum number of recent screen/media moments retained in the temporal context timeline.
pub const SCREEN_TIMELINE_CAPACITY: usize = 16;

/// Coalesce window (ms) to suppress duplicate consecutive `(surface, summary)` timeline moments.
const SCREEN_MOMENT_COALESCE_MS: u64 = 2_000;

/// Minimum dwell time (ms) before an `"away"` transition auto-dismisses an unengaged moment.
pub const AWAY_DISMISS_GRACE_MS: u64 = 4_000;

/// Default inclusive start hour (local time) for Morning Weather ambient reveals.
pub const DEFAULT_MORNING_WEATHER_START_HOUR: u8 = 5;

/// Default exclusive end hour (local time) for Morning Weather ambient reveals.
pub const DEFAULT_MORNING_WEATHER_END_HOUR: u8 = 11;

/// Default auto-dismiss dwell duration (seconds) for Morning Weather reveals.
pub const DEFAULT_MORNING_WEATHER_DWELL_SECS: u32 = 25;

/// Normalized domain events published across Project Quack subsystems.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum QuackEvent {
    PresenceZoneChanged {
        from: String,
        to: String,
        source: Option<String>,
        distance_m: Option<f32>,
        local_hour: u8,
        local_minute: u8,
        local_date: String,
    },
    WeatherUpdated {
        condition: String,
        temperature_c: f64,
        rain_soon: bool,
        location: String,
    },
    FocusModeChanged {
        from: String,
        to: String,
    },
    UserInteracted {
        surface: String,
    },
    ScreenChanged {
        surface: String,
        summary: String,
    },
    Custom {
        topic: String,
        payload: serde_json::Value,
    },
}

/// One concise non-personal screen or media moment tracked for temporal voice awareness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenMoment {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub surface: String,
    pub summary: String,
}

/// Sequenced and timestamped wrapper around a published [`QuackEvent`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub event: QuackEvent,
}

/// Classification of an ambient visual moment surfaced on the Home screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AmbientMomentKind {
    MorningWeather,
    WeatherAlert { headline: String },
    Custom { id: String, app: String },
}

/// Active or newly triggered ambient moment coordinated for calm visual presentation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmbientMoment {
    pub id: String,
    pub kind: AmbientMomentKind,
    pub app: String,
    pub silent: bool,
    pub reason: String,
    pub auto_dismiss_secs: u32,
    pub triggered_at_ms: u64,
    pub expires_at_ms: u64,
    pub engaged: bool,
}

/// Deterministic policy inputs controlling when ambient moments may appear.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MomentPolicy {
    pub morning_weather_enabled: bool,
    pub morning_weather_start_hour: u8,
    pub morning_weather_end_hour: u8,
    pub morning_weather_dwell_secs: u32,
    pub focus_mode_suppresses: bool,
    pub on_home_screen: bool,
    pub weather_available: bool,
}

impl Default for MomentPolicy {
    fn default() -> Self {
        Self {
            morning_weather_enabled: true,
            morning_weather_start_hour: DEFAULT_MORNING_WEATHER_START_HOUR,
            morning_weather_end_hour: DEFAULT_MORNING_WEATHER_END_HOUR,
            morning_weather_dwell_secs: DEFAULT_MORNING_WEATHER_DWELL_SECS,
            focus_mode_suppresses: false,
            on_home_screen: true,
            weather_available: false,
        }
    }
}

/// Point-in-time diagnostic snapshot of the event bus and ambient coordinator state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventBusSnapshot {
    pub total_published: u64,
    pub recent_events: Vec<EventEnvelope>,
    pub active_moment: Option<AmbientMoment>,
    pub last_morning_weather_date: Option<String>,
}

#[derive(Default)]
struct EventBusInner {
    total_published: u64,
    recent_events: VecDeque<EventEnvelope>,
    screen_timeline: VecDeque<ScreenMoment>,
    active_moment: Option<AmbientMoment>,
    last_morning_weather_date: Option<String>,
}

impl EventBusInner {
    fn record_event(&mut self, event: QuackEvent, timestamp_ms: u64) -> EventEnvelope {
        let seq = self.total_published.saturating_add(1);
        self.total_published = seq;
        let envelope = EventEnvelope {
            seq,
            timestamp_ms,
            event,
        };
        while self.recent_events.len() >= RECENT_EVENTS_CAPACITY {
            self.recent_events.pop_front();
        }
        self.recent_events.push_back(envelope.clone());
        envelope
    }
}

/// Thread-safe central event bus and deterministic ambient moment coordinator.
pub struct QuackEventBus {
    sender: broadcast::Sender<EventEnvelope>,
    inner: Mutex<EventBusInner>,
}

impl Default for QuackEventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for QuackEventBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let snap = self.snapshot();
        f.debug_struct("QuackEventBus")
            .field("total_published", &snap.total_published)
            .field("recent_events_len", &snap.recent_events.len())
            .field("active_moment", &snap.active_moment)
            .field("last_morning_weather_date", &snap.last_morning_weather_date)
            .finish()
    }
}

impl QuackEventBus {
    /// Creates a new [`QuackEventBus`] with a 64-slot broadcast channel and empty history.
    pub fn new() -> Self {
        let (sender, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        Self {
            sender,
            inner: Mutex::new(EventBusInner::default()),
        }
    }

    /// Subscribes to live [`EventEnvelope`] broadcasts.
    pub fn subscribe(&self) -> broadcast::Receiver<EventEnvelope> {
        self.sender.subscribe()
    }

    /// Records an event in the ring buffer (capped at 32) and broadcasts it to subscribers.
    pub fn publish(&self, event: QuackEvent) -> EventEnvelope {
        let envelope = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.record_event(event, Self::now_epoch_ms())
        };
        let _ = self.sender.send(envelope.clone());
        envelope
    }

    /// Records a concise non-personal screen/media moment in the 16-entry `ScreenTimeline`
    /// and broadcasts `QuackEvent::ScreenChanged` so active voice sessions receive silent diffs.
    pub fn record_screen_moment(
        &self,
        surface: impl Into<String>,
        summary: impl Into<String>,
    ) -> Option<ScreenMoment> {
        self.record_screen_moment_at(surface, summary, Self::now_epoch_ms())
    }

    /// Deterministic timestamp variant of [`Self::record_screen_moment`].
    pub fn record_screen_moment_at(
        &self,
        surface: impl Into<String>,
        summary: impl Into<String>,
        now_ms: u64,
    ) -> Option<ScreenMoment> {
        let surface = crate::policy::sanitize_text(surface.into().trim(), 48);
        let summary = crate::policy::redact_live_context_text(summary.into().trim(), 160);
        if surface.is_empty() || summary.is_empty() {
            return None;
        }
        let (moment, envelope) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(last) = inner.screen_timeline.back()
                && last.surface == surface
                && last.summary == summary
                && now_ms.saturating_sub(last.timestamp_ms) < SCREEN_MOMENT_COALESCE_MS
            {
                return None;
            }
            let envelope = inner.record_event(
                QuackEvent::ScreenChanged {
                    surface: surface.clone(),
                    summary: summary.clone(),
                },
                now_ms,
            );
            let moment = ScreenMoment {
                seq: envelope.seq,
                timestamp_ms: now_ms,
                surface,
                summary,
            };
            while inner.screen_timeline.len() >= SCREEN_TIMELINE_CAPACITY {
                inner.screen_timeline.pop_front();
            }
            inner.screen_timeline.push_back(moment.clone());
            (moment, envelope)
        };
        let _ = self.sender.send(envelope);
        Some(moment)
    }

    /// Returns up to `limit` most recent screen/media moments formatted with relative ages
    /// (newest first), e.g. `"12s ago: Sound Pack Tractor (photo 2/4)"`.
    pub fn recent_screen_moments(&self, limit: usize, now_ms: u64) -> Vec<String> {
        if limit == 0 {
            return Vec::new();
        }
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .screen_timeline
            .iter()
            .rev()
            .take(limit.min(SCREEN_TIMELINE_CAPACITY))
            .map(|m| format!("{}: {}", format_relative_age(now_ms, m.timestamp_ms), m.summary))
            .collect()
    }

    /// Records and broadcasts `event`, then evaluates deterministic ambient moment rules.
    pub fn publish_with_policy(
        &self,
        event: QuackEvent,
        policy: &MomentPolicy,
        now_ms: u64,
    ) -> (EventEnvelope, Option<AmbientMoment>) {
        let (envelope, triggered) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let envelope = inner.record_event(event, now_ms);
            let triggered = Self::evaluate_rules(&mut inner, &envelope.event, envelope.seq, policy, now_ms);
            (envelope, triggered)
        };
        let _ = self.sender.send(envelope.clone());
        (envelope, triggered)
    }

    /// Evaluates auto-dismissal on timer tick.
    ///
    /// Returns `true` when an unengaged active moment expired and was cleared.
    pub fn tick(&self, now_ms: u64) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let should_dismiss = matches!(
            inner.active_moment.as_ref(),
            Some(moment) if !moment.engaged && now_ms >= moment.expires_at_ms
        );
        if should_dismiss {
            inner.active_moment = None;
            true
        } else {
            false
        }
    }

    /// Returns a clone of the currently active ambient moment, if any.
    pub fn active_moment(&self) -> Option<AmbientMoment> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.active_moment.clone()
    }

    /// Marks the active ambient moment as engaged so auto-dismiss no longer clears it.
    pub fn engage_moment(&self) -> Option<AmbientMoment> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(moment) = inner.active_moment.as_mut() {
            moment.engaged = true;
            Some(moment.clone())
        } else {
            None
        }
    }

    /// Manually dismisses the active ambient moment, returning `true` if one was active.
    pub fn dismiss_moment(&self) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.active_moment.take().is_some()
    }

    /// Forces a silent Morning Weather moment immediately for QA and manual verification.
    pub fn trigger_morning_weather_now(
        &self,
        local_date: String,
        dwell_secs: u32,
        now_ms: u64,
        reason: &str,
    ) -> AmbientMoment {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let trimmed_reason = reason.trim();
        let moment = AmbientMoment {
            id: format!("morning-weather-{local_date}-manual-{}", inner.total_published),
            kind: AmbientMomentKind::MorningWeather,
            app: "weather".to_string(),
            silent: true,
            reason: if trimmed_reason.is_empty() {
                "manual QA trigger".to_string()
            } else {
                trimmed_reason.to_string()
            },
            auto_dismiss_secs: dwell_secs,
            triggered_at_ms: now_ms,
            expires_at_ms: now_ms.saturating_add(u64::from(dwell_secs).saturating_mul(1_000)),
            engaged: false,
        };
        inner.last_morning_weather_date = Some(local_date);
        inner.active_moment = Some(moment.clone());
        moment
    }

    /// Clears daily ambient history and any active moment for QA/testing resets.
    pub fn reset_daily_history(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.last_morning_weather_date = None;
        inner.active_moment = None;
    }

    /// Returns a point-in-time snapshot of published counts, recent events, and active moment.
    pub fn snapshot(&self) -> EventBusSnapshot {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        EventBusSnapshot {
            total_published: inner.total_published,
            recent_events: inner.recent_events.iter().cloned().collect(),
            active_moment: inner.active_moment.clone(),
            last_morning_weather_date: inner.last_morning_weather_date.clone(),
        }
    }

    /// Current wall-clock Unix timestamp in milliseconds (returns `0` if clock precedes epoch).
    pub fn now_epoch_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    fn evaluate_rules(
        inner: &mut EventBusInner,
        event: &QuackEvent,
        seq: u64,
        policy: &MomentPolicy,
        now_ms: u64,
    ) -> Option<AmbientMoment> {
        match event {
            QuackEvent::FocusModeChanged { to, .. } => {
                if Self::is_suppressing_focus_mode(to) {
                    inner.active_moment = None;
                }
                None
            }
            QuackEvent::PresenceZoneChanged {
                from,
                to,
                local_hour,
                local_minute,
                local_date,
                ..
            } => {
                if Self::is_away_zone(to) {
                    let should_clear = matches!(
                        inner.active_moment.as_ref(),
                        Some(moment)
                            if !moment.engaged
                                && now_ms >= moment.triggered_at_ms.saturating_add(AWAY_DISMISS_GRACE_MS)
                    );
                    if should_clear {
                        inner.active_moment = None;
                    }
                    return None;
                }

                let eligible = policy.morning_weather_enabled
                    && !policy.focus_mode_suppresses
                    && policy.on_home_screen
                    && policy.weather_available
                    && inner.active_moment.is_none()
                    && inner.last_morning_weather_date.as_deref() != Some(local_date.as_str());

                if !eligible {
                    return None;
                }

                let is_arrival_zone = Self::is_room_or_near_zone(to);
                let transitioned = Self::is_away_zone(from) || !from.eq_ignore_ascii_case(to);
                let in_morning_window = *local_hour >= policy.morning_weather_start_hour
                    && *local_hour < policy.morning_weather_end_hour;

                if is_arrival_zone && transitioned && in_morning_window {
                    let moment = AmbientMoment {
                        id: format!("morning-weather-{local_date}-{seq}"),
                        kind: AmbientMomentKind::MorningWeather,
                        app: "weather".to_string(),
                        silent: true,
                        reason: format!(
                            "first morning sight ({from} -> {to} at {local_hour:02}:{local_minute:02} on {local_date})"
                        ),
                        auto_dismiss_secs: policy.morning_weather_dwell_secs,
                        triggered_at_ms: now_ms,
                        expires_at_ms: now_ms.saturating_add(
                            u64::from(policy.morning_weather_dwell_secs).saturating_mul(1_000),
                        ),
                        engaged: false,
                    };
                    inner.last_morning_weather_date = Some(local_date.clone());
                    inner.active_moment = Some(moment.clone());
                    Some(moment)
                } else {
                    None
                }
            }
            QuackEvent::WeatherUpdated { .. }
            | QuackEvent::UserInteracted { .. }
            | QuackEvent::ScreenChanged { .. }
            | QuackEvent::Custom { .. } => None,
        }
    }

    fn is_suppressing_focus_mode(mode: &str) -> bool {
        let normalized = mode.trim();
        normalized.eq_ignore_ascii_case("sleep")
            || normalized.eq_ignore_ascii_case("do_not_disturb")
    }

    fn is_room_or_near_zone(zone: &str) -> bool {
        let normalized = zone.trim();
        normalized.eq_ignore_ascii_case("room") || normalized.eq_ignore_ascii_case("near")
    }

    fn is_away_zone(zone: &str) -> bool {
        zone.trim().eq_ignore_ascii_case("away")
    }
}

fn format_relative_age(now_ms: u64, ts_ms: u64) -> String {
    let delta_secs = now_ms.saturating_sub(ts_ms) / 1_000;
    if delta_secs < 3 {
        "just now".to_string()
    } else if delta_secs < 60 {
        format!("{delta_secs}s ago")
    } else if delta_secs < 3_600 {
        format!("{}m ago", delta_secs / 60)
    } else {
        format!("{}h ago", delta_secs / 3_600)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}

    fn default_ready_policy() -> MomentPolicy {
        MomentPolicy {
            weather_available: true,
            on_home_screen: true,
            focus_mode_suppresses: false,
            ..MomentPolicy::default()
        }
    }

    fn presence_event(
        from: &str,
        to: &str,
        local_hour: u8,
        local_minute: u8,
        local_date: &str,
    ) -> QuackEvent {
        QuackEvent::PresenceZoneChanged {
            from: from.to_string(),
            to: to.to_string(),
            source: Some("mmwave".to_string()),
            distance_m: Some(1.6),
            local_hour,
            local_minute,
            local_date: local_date.to_string(),
        }
    }

    #[test]
    fn event_bus_is_send_and_sync() {
        assert_send_sync::<QuackEventBus>();
    }

    #[test]
    fn first_morning_away_to_room_triggers_silent_morning_weather() {
        let bus = QuackEventBus::new();
        let policy = default_ready_policy();
        let now_ms = 1_700_000_000_000;

        let (envelope, moment) = bus.publish_with_policy(
            presence_event("away", "room", 7, 30, "2026-11-29"),
            &policy,
            now_ms,
        );

        assert_eq!(envelope.seq, 1);
        assert_eq!(envelope.timestamp_ms, now_ms);

        let moment = moment.expect("expected first morning sight to trigger MorningWeather");
        assert_eq!(moment.kind, AmbientMomentKind::MorningWeather);
        assert_eq!(moment.app, "weather");
        assert!(moment.silent);
        assert!(!moment.engaged);
        assert_eq!(moment.auto_dismiss_secs, 25);
        assert_eq!(moment.triggered_at_ms, now_ms);
        assert_eq!(moment.expires_at_ms, now_ms + 25_000);
        assert_eq!(bus.active_moment(), Some(moment));
        assert_eq!(
            bus.snapshot().last_morning_weather_date.as_deref(),
            Some("2026-11-29")
        );
    }

    #[test]
    fn second_away_to_room_same_date_does_not_retrigger() {
        let bus = QuackEventBus::new();
        let policy = default_ready_policy();
        let t0 = 1_700_000_000_000;

        let (_, first) =
            bus.publish_with_policy(presence_event("away", "room", 7, 30, "2026-11-29"), &policy, t0);
        assert!(first.is_some());

        // Dismiss the active moment, then return later the same morning.
        assert!(bus.dismiss_moment());
        assert!(bus.active_moment().is_none());

        let (_, second) = bus.publish_with_policy(
            presence_event("away", "room", 9, 15, "2026-11-29"),
            &policy,
            t0 + 60_000,
        );
        assert!(second.is_none());
        assert!(bus.active_moment().is_none());
    }

    #[test]
    fn next_day_morning_away_to_room_triggers_again() {
        let bus = QuackEventBus::new();
        let policy = default_ready_policy();
        let t0 = 1_700_000_000_000;

        let (_, day1) =
            bus.publish_with_policy(presence_event("away", "room", 8, 0, "2026-11-29"), &policy, t0);
        assert!(day1.is_some());
        assert!(bus.dismiss_moment());

        let (_, day2) = bus.publish_with_policy(
            presence_event("away", "near", 8, 5, "2026-11-30"),
            &policy,
            t0 + 86_400_000,
        );
        let day2 = day2.expect("expected next day morning sight to trigger again");
        assert_eq!(day2.kind, AmbientMomentKind::MorningWeather);
        assert_eq!(
            bus.snapshot().last_morning_weather_date.as_deref(),
            Some("2026-11-30")
        );
    }

    #[test]
    fn outside_morning_window_does_not_trigger() {
        let bus = QuackEventBus::new();
        let policy = default_ready_policy();
        let t0 = 1_700_000_000_000;

        let (_, too_early) =
            bus.publish_with_policy(presence_event("away", "room", 4, 59, "2026-11-29"), &policy, t0);
        assert!(too_early.is_none());

        let (_, end_exclusive) = bus.publish_with_policy(
            presence_event("away", "room", 11, 0, "2026-11-29"),
            &policy,
            t0 + 1_000,
        );
        assert!(end_exclusive.is_none());

        let (_, afternoon) = bus.publish_with_policy(
            presence_event("away", "room", 15, 0, "2026-11-29"),
            &policy,
            t0 + 2_000,
        );
        assert!(afternoon.is_none());
    }

    #[test]
    fn focus_mode_suppression_prevents_trigger() {
        let bus = QuackEventBus::new();
        let mut policy = default_ready_policy();
        policy.focus_mode_suppresses = true;

        let (_, moment) = bus.publish_with_policy(
            presence_event("away", "room", 7, 30, "2026-11-29"),
            &policy,
            1_700_000_000_000,
        );
        assert!(moment.is_none());
        assert!(bus.active_moment().is_none());
    }

    #[test]
    fn off_home_screen_prevents_trigger() {
        let bus = QuackEventBus::new();
        let mut policy = default_ready_policy();
        policy.on_home_screen = false;

        let (_, moment) = bus.publish_with_policy(
            presence_event("away", "room", 7, 30, "2026-11-29"),
            &policy,
            1_700_000_000_000,
        );
        assert!(moment.is_none());
        assert!(bus.active_moment().is_none());
    }

    #[test]
    fn unavailable_weather_prevents_trigger() {
        let bus = QuackEventBus::new();
        let mut policy = default_ready_policy();
        policy.weather_available = false;

        let (_, moment) = bus.publish_with_policy(
            presence_event("away", "room", 7, 30, "2026-11-29"),
            &policy,
            1_700_000_000_000,
        );
        assert!(moment.is_none());
        assert!(bus.active_moment().is_none());
    }

    #[test]
    fn tick_auto_dismisses_unengaged_and_respects_engaged_state() {
        let bus = QuackEventBus::new();
        let policy = default_ready_policy();
        let t0 = 1_700_000_000_000;

        let (_, first) =
            bus.publish_with_policy(presence_event("away", "room", 7, 30, "2026-11-29"), &policy, t0);
        assert!(first.is_some());

        // Before expiry: stays active.
        assert!(!bus.tick(t0 + 24_999));
        assert!(bus.active_moment().is_some());

        // At expiry: auto-dismisses when unengaged.
        assert!(bus.tick(t0 + 25_000));
        assert!(bus.active_moment().is_none());
        assert!(!bus.tick(t0 + 30_000));

        // Reset and trigger again, then engage -> tick must NOT auto-dismiss.
        bus.reset_daily_history();
        let (_, second) = bus.publish_with_policy(
            presence_event("away", "room", 7, 35, "2026-11-29"),
            &policy,
            t0 + 40_000,
        );
        assert!(second.is_some());
        let engaged = bus.engage_moment().expect("moment should be active");
        assert!(engaged.engaged);

        assert!(!bus.tick(t0 + 40_000 + 25_000));
        assert!(!bus.tick(t0 + 40_000 + 1_000_000));
        assert!(bus.active_moment().is_some());
    }

    #[test]
    fn focus_mode_changed_to_sleep_or_dnd_clears_active_moment() {
        let bus = QuackEventBus::new();
        let policy = default_ready_policy();
        let t0 = 1_700_000_000_000;

        // Clears unengaged moment on transition to "sleep".
        let (_, triggered) =
            bus.publish_with_policy(presence_event("away", "room", 8, 0, "2026-11-29"), &policy, t0);
        assert!(triggered.is_some());

        bus.publish_with_policy(
            QuackEvent::FocusModeChanged {
                from: "normal".to_string(),
                to: "sleep".to_string(),
            },
            &policy,
            t0 + 1_000,
        );
        assert!(bus.active_moment().is_none());

        // Also clears engaged moment on transition to "do_not_disturb".
        let manual = bus.trigger_morning_weather_now("2026-11-29".to_string(), 25, t0 + 2_000, "qa");
        assert!(manual.silent);
        assert!(bus.engage_moment().is_some());

        bus.publish_with_policy(
            QuackEvent::FocusModeChanged {
                from: "normal".to_string(),
                to: "do_not_disturb".to_string(),
            },
            &policy,
            t0 + 3_000,
        );
        assert!(bus.active_moment().is_none());
    }

    #[test]
    fn away_transition_clears_unengaged_moment_only_after_grace_period() {
        let bus = QuackEventBus::new();
        let policy = default_ready_policy();
        let t0 = 1_700_000_000_000;

        bus.publish_with_policy(presence_event("away", "room", 8, 0, "2026-11-29"), &policy, t0);
        assert!(bus.active_moment().is_some());

        // Before 4s grace: stays active.
        bus.publish_with_policy(
            presence_event("room", "away", 8, 0, "2026-11-29"),
            &policy,
            t0 + 3_999,
        );
        assert!(bus.active_moment().is_some());

        // At/after 4s grace: clears unengaged moment.
        bus.publish_with_policy(
            presence_event("room", "away", 8, 0, "2026-11-29"),
            &policy,
            t0 + 4_000,
        );
        assert!(bus.active_moment().is_none());
    }

    #[test]
    fn broadcast_subscriber_receives_events_and_ring_buffer_caps_at_32() {
        let bus = QuackEventBus::new();
        let mut rx = bus.subscribe();

        for i in 1..=40_u64 {
            let env = bus.publish(QuackEvent::UserInteracted {
                surface: format!("tap-{i}"),
            });
            assert_eq!(env.seq, i);
        }

        let snap = bus.snapshot();
        assert_eq!(snap.total_published, 40);
        assert_eq!(snap.recent_events.len(), RECENT_EVENTS_CAPACITY);
        assert_eq!(snap.recent_events.first().map(|e| e.seq), Some(9));
        assert_eq!(snap.recent_events.last().map(|e| e.seq), Some(40));

        let mut received = Vec::new();
        while let Ok(env) = rx.try_recv() {
            received.push(env.seq);
        }
        assert_eq!(received.len(), 40);
        assert_eq!(received.first().copied(), Some(1));
        assert_eq!(received.last().copied(), Some(40));
    }

    #[test]
    fn events_and_moments_serialize_with_expected_tags() {
        let event = QuackEvent::WeatherUpdated {
            condition: "partly_cloudy".to_string(),
            temperature_c: 21.5,
            rain_soon: false,
            location: "Example City".to_string(),
        };
        let event_json = serde_json::to_value(&event).expect("serialize QuackEvent");
        assert_eq!(event_json["type"], "weather_updated");

        let kind = AmbientMomentKind::WeatherAlert {
            headline: "Gusty wind".to_string(),
        };
        let kind_json = serde_json::to_value(&kind).expect("serialize AmbientMomentKind");
        assert_eq!(kind_json["kind"], "weather_alert");
    }

    #[test]
    fn screen_timeline_caps_at_16_coalesces_duplicates_and_formats_relative_ages() {
        let bus = QuackEventBus::new();
        let mut rx = bus.subscribe();

        // Coalesce identical consecutive (surface, summary) within 2 s.
        assert!(bus.record_screen_moment_at("sounds", "Sound Pack Tractor (photo 1/4)", 10_000).is_some());
        assert!(bus.record_screen_moment_at("sounds", "Sound Pack Tractor (photo 1/4)", 11_500).is_none());
        assert!(bus.record_screen_moment_at("sounds", "Sound Pack Tractor (photo 2/4)", 11_800).is_some());

        // Fill past SCREEN_TIMELINE_CAPACITY (16) and verify FIFO eviction keeps the newest 16.
        for i in 0..20u64 {
            bus.record_screen_moment_at("apps", format!("Moment {i}"), 20_000 + i * 5_000);
        }
        let newest_ts = 20_000 + 19 * 5_000;
        let moments = bus.recent_screen_moments(20, newest_ts + 12_000);
        assert_eq!(moments.len(), SCREEN_TIMELINE_CAPACITY);
        assert_eq!(moments[0], "12s ago: Moment 19");
        assert_eq!(moments[1], "17s ago: Moment 18");
        assert_eq!(moments.last().unwrap(), "1m ago: Moment 4");

        // Broadcast emitted QuackEvent::ScreenChanged for each non-coalesced moment (2 + 20 = 22).
        let mut count = 0usize;
        while let Ok(env) = rx.try_recv() {
            if matches!(env.event, QuackEvent::ScreenChanged { .. }) {
                count += 1;
            }
        }
        assert_eq!(count, 22);
    }
}
