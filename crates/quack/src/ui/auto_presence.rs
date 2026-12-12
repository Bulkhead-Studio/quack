// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Unified 3-zone local auto-presence fusion engine.
//!
//! Pure, deterministic Rust state machine fusing built-in VCNL4200 Active Force IR proximity,
//! opt-in pulsed FMCW ultrasonic sonar, ALS dark-room detection, and optional Home Assistant
//! room/near entities into [`PresenceZone`] (`Away | Room | Near | Wave`) and discrete
//! [`PresenceAction`] commands. Zero Slint/UI thread blocking and zero network I/O.

use std::fmt;
use std::time::{Duration, Instant};

use quack_agent::state::DeviceSettings;
use serde::{Deserialize, Serialize};

/// Declarative source kinds supported by `[[quack.presence.sources]]` (`ARCHITECTURE.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoPresenceSourceKind {
    Vcnl4200,
    Ultrasonic,
    Als,
    HaEntity,
}

/// Role of a Home Assistant presence entity in the 3-zone model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HaPresenceRole {
    Room,
    Near,
}

/// One declarative entry under `[[quack.presence.sources]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AutoPresenceSourceCfg {
    pub kind: AutoPresenceSourceKind,
    pub enabled: bool,
    pub priority: u8,
    pub entity_id: Option<String>,
    pub role: Option<HaPresenceRole>,
}

impl Default for AutoPresenceSourceCfg {
    fn default() -> Self {
        Self {
            kind: AutoPresenceSourceKind::Vcnl4200,
            enabled: true,
            priority: 10,
            entity_id: None,
            role: None,
        }
    }
}

/// Default built-in local sensing sources when no custom TOML table is supplied.
pub fn default_sources() -> Vec<AutoPresenceSourceCfg> {
    vec![
        AutoPresenceSourceCfg {
            kind: AutoPresenceSourceKind::Vcnl4200,
            enabled: true,
            priority: 10,
            entity_id: None,
            role: None,
        },
        AutoPresenceSourceCfg {
            kind: AutoPresenceSourceKind::Ultrasonic,
            enabled: true,
            priority: 20,
            entity_id: None,
            role: None,
        },
        AutoPresenceSourceCfg {
            kind: AutoPresenceSourceKind::Als,
            enabled: true,
            priority: 30,
            entity_id: None,
            role: None,
        },
    ]
}

/// Unified 4-state presence zone across all built-in and external sensors.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum PresenceZone {
    #[default]
    Away,
    Room,
    Near,
    Wave,
}

impl PresenceZone {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Away => "away",
            Self::Room => "room",
            Self::Near => "near",
            Self::Wave => "wave",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "away" => Some(Self::Away),
            "room" => Some(Self::Room),
            "near" => Some(Self::Near),
            "wave" => Some(Self::Wave),
            _ => None,
        }
    }
}

impl fmt::Display for PresenceZone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Discrete event produced by [`Vcnl4200Classifier`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vcnl4200Event {
    Idle,
    Near { delta: u16 },
    Wave { delta: u16 },
}

const WAVE_RISE_WINDOW: Duration = Duration::from_millis(300);
const WAVE_WINDOW: Duration = Duration::from_millis(700);
const WAVE_TOUCH_SUPPRESS: Duration = Duration::from_millis(1500);
const WAVE_MOTION_SUPPRESS: Duration = Duration::from_millis(2500);

/// Adaptive rolling-baseline classifier for 16-bit VCNL4200 Active Force counts.
///
/// Tracks slow cover-glass crosstalk drift while idle and freezes the baseline during active
/// approach or wave gestures so a hovering hand is never absorbed into the baseline.
#[derive(Debug, Clone)]
pub struct Vcnl4200Classifier {
    baseline: Option<f32>,
    near_delta: u16,
    wave_delta: u16,
    near_confirm: u8,
    wave_cooldown: Duration,
    near_streak: u8,
    near_since: Option<Instant>,
    wave_peak: Option<u16>,
    last_wave: Option<Instant>,
}

impl Default for Vcnl4200Classifier {
    fn default() -> Self {
        Self::new()
    }
}

impl Vcnl4200Classifier {
    pub fn new() -> Self {
        Self::with_thresholds(45, 260, 2, Duration::from_millis(1200))
    }

    pub fn with_thresholds(
        near_delta: u16,
        wave_delta: u16,
        near_confirm: u8,
        wave_cooldown: Duration,
    ) -> Self {
        Self {
            baseline: None,
            near_delta,
            wave_delta: wave_delta.max(near_delta),
            near_confirm: near_confirm.max(1),
            wave_cooldown,
            near_streak: 0,
            near_since: None,
            wave_peak: None,
            last_wave: None,
        }
    }

    pub fn baseline(&self) -> Option<f32> {
        self.baseline
    }

    pub fn set_baseline(&mut self, baseline: f32) {
        self.baseline = Some(baseline.max(0.0));
        self.clear_excursion();
    }

    fn clear_excursion(&mut self) {
        self.near_streak = 0;
        self.near_since = None;
        self.wave_peak = None;
    }

    fn feed_suppressed(&mut self, raw: u16) {
        self.clear_excursion();
        let Some(base) = self.baseline else {
            self.baseline = Some(raw as f32);
            return;
        };
        let delta = ((raw as f32) - base).max(0.0).round().min(u16::MAX as f32) as u16;
        if delta < self.near_delta {
            const BASELINE_ALPHA: f32 = 0.05;
            self.baseline = Some(base + (raw as f32 - base) * BASELINE_ALPHA);
        }
    }

    pub fn feed(&mut self, raw: u16, now: Instant) -> Vcnl4200Event {
        let Some(base) = self.baseline else {
            self.baseline = Some(raw as f32);
            return Vcnl4200Event::Idle;
        };

        let delta = ((raw as f32) - base).max(0.0).round().min(u16::MAX as f32) as u16;

        if delta >= self.near_delta {
            let started = *self.near_since.get_or_insert(now);
            self.near_streak = self.near_streak.saturating_add(1);
            if delta >= self.wave_delta {
                if self.wave_peak.is_some()
                    || now.saturating_duration_since(started) <= WAVE_RISE_WINDOW
                {
                    self.wave_peak = Some(self.wave_peak.unwrap_or(0).max(delta));
                }
                self.near_streak = self.near_confirm;
            }
            if self.near_streak >= self.near_confirm {
                return Vcnl4200Event::Near { delta };
            }
            return Vcnl4200Event::Idle;
        }

        let wave = self.wave_peak.filter(|_| {
            self.near_since
                .is_some_and(|start| now.saturating_duration_since(start) <= WAVE_WINDOW)
                && self.last_wave
                    .is_none_or(|prev| now.saturating_duration_since(prev) >= self.wave_cooldown)
        });
        self.clear_excursion();
        // Slow EMA tracks gradual thermal/sunlight cover-glass crosstalk drift while idle.
        const BASELINE_ALPHA: f32 = 0.05;
        self.baseline = Some(base + (raw as f32 - base) * BASELINE_ALPHA);
        if let Some(delta) = wave {
            self.last_wave = Some(now);
            return Vcnl4200Event::Wave { delta };
        }
        Vcnl4200Event::Idle
    }
}

thread_local! {
    static TOUCH_HELD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) fn set_touch_held(held: bool) {
    if TOUCH_HELD.replace(held) && !held {
        super::screen::record_user_activity();
    }
}

/// Sensor or simulator signal fed into [`AutoPresenceEngine`].
#[derive(Debug, Clone, PartialEq)]
pub enum PresenceSignal {
    Vcnl4200Raw(u16),
    Ultrasonic {
        detected: bool,
        near: bool,
        distance_m: Option<f32>,
        snr_db: f32,
        approaching: bool,
    },
    AmbientLux(f32),
    HaZone {
        role: HaPresenceRole,
        active: bool,
    },
    UserActivity,
    DeviceMotion,
    QaOverride(Option<PresenceZone>),
}

/// Household-facing policy mapped from `quack_agent::state::DeviceSettings`.
#[derive(Debug, Clone, PartialEq)]
pub struct PresencePolicy {
    pub auto_wake: bool,
    pub dark_sleep: bool,
    pub wave_gestures: bool,
    pub ultrasonic: bool,
    pub ultrasonic_pet_pause: bool,
    pub empty_sleep_secs: u32,
    pub dark_lux_threshold: f32,
    pub approach_hold_secs: u32,
    pub sleep_peek_secs: u32,
}

impl Default for PresencePolicy {
    fn default() -> Self {
        Self {
            auto_wake: true,
            dark_sleep: false,
            wave_gestures: true,
            ultrasonic: false,
            ultrasonic_pet_pause: true,
            empty_sleep_secs: 300,
            dark_lux_threshold: 1.5,
            approach_hold_secs: 15,
            sleep_peek_secs: 10,
        }
    }
}

impl PresencePolicy {
    pub fn from_settings(settings: &DeviceSettings) -> Self {
        Self {
            auto_wake: settings.presence_auto_wake,
            dark_sleep: settings.presence_dark_sleep,
            wave_gestures: settings.presence_wave_gestures,
            ultrasonic: settings.presence_ultrasonic,
            ultrasonic_pet_pause: settings.presence_ultrasonic_pet_pause,
            empty_sleep_secs: settings.presence_empty_sleep_secs.clamp(30, 3600),
            ..Self::default()
        }
    }
}

/// Live appliance runtime context evaluated on every signal or tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresenceContext {
    pub now: Instant,
    pub sleep_focus: bool,
    pub screen_off: bool,
    pub ringing: bool,
    pub media_playing: bool,
    pub canvas_stay_on: bool,
    pub mic_muted: bool,
    pub qa_silent: bool,
    pub pet_only_home: bool,
}

/// Discrete output action emitted by [`AutoPresenceEngine`] for the UI/audio/backlight layer.
#[derive(Debug, Clone, PartialEq)]
pub enum PresenceAction {
    WakeScreen {
        source: &'static str,
        dim_peek_secs: Option<u32>,
    },
    SoftSleepScreen {
        reason: &'static str,
    },
    SetApproachUi {
        near: bool,
        distance_m: Option<f32>,
        label: String,
    },
    PauseScreensaver(bool),
    SnoozeRinging,
    SetUltrasonicActive(bool),
    SetVcnl4200Active(bool),
}

/// Read-only telemetry snapshot for QA hooks, diagnostics, and UI binding.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AutoPresenceSnapshot {
    pub zone: PresenceZone,
    pub approach_ui: bool,
    pub distance_m: Option<f32>,
    pub last_source: Option<&'static str>,
    pub vcnl_baseline: Option<f32>,
    pub vcnl_active: bool,
    pub ultrasonic_active: bool,
    pub dim_peek_active: bool,
    pub dark_room: bool,
    pub qa_override: Option<PresenceZone>,
}

/// Deterministic 3-zone local presence fusion engine.
pub struct AutoPresenceEngine {
    sources: Vec<AutoPresenceSourceCfg>,
    classifier: Vcnl4200Classifier,
    zone: PresenceZone,
    approach_ui: bool,
    distance_m: Option<f32>,
    last_source: Option<&'static str>,
    vcnl_active: Option<bool>,
    ultrasonic_active: Option<bool>,
    dark_room: bool,
    qa_override: Option<PresenceZone>,
    sleeping: bool,
    created_at: Instant,
    last_activity_at: Instant,
    last_presence_at: Option<Instant>,
    approach_hold_until: Option<Instant>,
    dim_peek_until: Option<Instant>,
    wave_zone_until: Option<Instant>,
    wave_suppressed_until: Option<Instant>,
    vcnl_near: bool,
    ultrasonic_room: bool,
    ultrasonic_near: bool,
    ha_room: bool,
    ha_near: bool,
}

impl AutoPresenceEngine {
    pub fn new(now: Instant) -> Self {
        Self::with_sources(now, default_sources())
    }

    pub fn with_sources(now: Instant, sources: Vec<AutoPresenceSourceCfg>) -> Self {
        Self {
            sources,
            classifier: Vcnl4200Classifier::new(),
            zone: PresenceZone::Away,
            approach_ui: false,
            distance_m: None,
            last_source: None,
            vcnl_active: None,
            ultrasonic_active: None,
            dark_room: false,
            qa_override: None,
            sleeping: false,
            created_at: now,
            last_activity_at: now,
            last_presence_at: None,
            approach_hold_until: None,
            dim_peek_until: None,
            wave_zone_until: None,
            wave_suppressed_until: None,
            vcnl_near: false,
            ultrasonic_room: false,
            ultrasonic_near: false,
            ha_room: false,
            ha_near: false,
        }
    }

    pub fn classifier_mut(&mut self) -> &mut Vcnl4200Classifier {
        &mut self.classifier
    }

    pub fn snapshot(&self) -> AutoPresenceSnapshot {
        AutoPresenceSnapshot {
            zone: self.zone,
            approach_ui: self.approach_ui,
            distance_m: self.distance_m,
            last_source: self.last_source,
            vcnl_baseline: self.classifier.baseline(),
            vcnl_active: self.vcnl_active.unwrap_or(false),
            ultrasonic_active: self.ultrasonic_active.unwrap_or(false),
            dim_peek_active: self.dim_peek_until.is_some(),
            dark_room: self.dark_room,
            qa_override: self.qa_override,
        }
    }

    /// Feed a sensor, activity, or QA override signal and collect resulting [`PresenceAction`]s.
    pub fn feed(
        &mut self,
        signal: PresenceSignal,
        policy: &PresencePolicy,
        ctx: PresenceContext,
    ) -> Vec<PresenceAction> {
        let mut actions = Vec::new();
        self.sync_sensor_gates(policy, ctx, &mut actions);
        self.sync_sleep_focus_guard(ctx, &mut actions);

        match signal {
            PresenceSignal::Vcnl4200Raw(raw) => {
                if self.source_enabled(AutoPresenceSourceKind::Vcnl4200) && self.vcnl_active == Some(true)
                {
                    if TOUCH_HELD.get() || self.wave_suppressed_until.is_some_and(|until| ctx.now < until) {
                        self.classifier.feed_suppressed(raw);
                        self.vcnl_near = false;
                    } else {
                        match self.classifier.feed(raw, ctx.now) {
                            Vcnl4200Event::Idle => {
                                self.vcnl_near = false;
                            }
                            Vcnl4200Event::Near { .. } => {
                                self.vcnl_near = true;
                                self.handle_near("vcnl4200", None, policy, ctx, &mut actions);
                            }
                            Vcnl4200Event::Wave { .. } => {
                                self.vcnl_near = false;
                                self.handle_wave("vcnl4200_wave", policy, ctx, &mut actions);
                            }
                        }
                    }
                }
            }
            PresenceSignal::Ultrasonic {
                detected,
                near,
                distance_m,
                snr_db: _,
                approaching,
            } => {
                if self.source_enabled(AutoPresenceSourceKind::Ultrasonic)
                    && self.ultrasonic_active == Some(true)
                {
                    self.distance_m = if detected { distance_m } else { None };
                    self.ultrasonic_room = detected;
                    self.ultrasonic_near =
                        detected && (near || approaching || distance_m.is_some_and(|d| d <= 0.75));
                    if self.ultrasonic_near {
                        self.handle_near("ultrasonic", distance_m, policy, ctx, &mut actions);
                    } else if detected {
                        self.handle_room("ultrasonic", policy, ctx, &mut actions);
                    }
                }
            }
            PresenceSignal::AmbientLux(lux) => {
                if self.source_enabled(AutoPresenceSourceKind::Als) {
                    self.dark_room = lux < policy.dark_lux_threshold;
                }
            }
            PresenceSignal::HaZone { role, active } => {
                if self.source_enabled(AutoPresenceSourceKind::HaEntity) {
                    match role {
                        HaPresenceRole::Room => {
                            self.ha_room = active;
                            if active {
                                self.handle_room("ha_room", policy, ctx, &mut actions);
                            }
                        }
                        HaPresenceRole::Near => {
                            self.ha_near = active;
                            if active {
                                self.handle_near("ha_near", None, policy, ctx, &mut actions);
                            }
                        }
                    }
                }
            }
            PresenceSignal::UserActivity => {
                self.last_activity_at = ctx.now;
                self.last_presence_at = Some(ctx.now);
                self.last_source = Some("user_activity");
                self.sleeping = false;
                if !ctx.sleep_focus {
                    self.dim_peek_until = None;
                }
                self.suppress_waves_until(ctx.now + WAVE_TOUCH_SUPPRESS);
            }
            PresenceSignal::DeviceMotion => {
                self.suppress_waves_until(ctx.now + WAVE_MOTION_SUPPRESS);
            }
            PresenceSignal::QaOverride(zone) => {
                self.apply_qa_override(zone, policy, ctx, &mut actions);
            }
        }

        self.recompute_zone(ctx.now);
        actions
    }

    /// Periodic time-based evaluation for hold expiry, Sleep dim-peek expiry, and dark/empty sleep.
    pub fn tick(&mut self, policy: &PresencePolicy, ctx: PresenceContext) -> Vec<PresenceAction> {
        let mut actions = Vec::new();
        self.sync_sensor_gates(policy, ctx, &mut actions);
        self.sync_sleep_focus_guard(ctx, &mut actions);

        if let Some(until) = self.dim_peek_until
            && ctx.now >= until
        {
            self.dim_peek_until = None;
            self.sleeping = true;
            actions.push(PresenceAction::SoftSleepScreen {
                reason: "sleep_peek_ended",
            });
        }

        if let Some(until) = self.wave_zone_until
            && ctx.now >= until
        {
            self.wave_zone_until = None;
        }

        if self.approach_ui
            && self.qa_override != Some(PresenceZone::Near)
            && self
                .approach_hold_until
                .is_some_and(|until| ctx.now >= until)
        {
            self.approach_ui = false;
            self.approach_hold_until = None;
            self.distance_m = None;
            actions.push(PresenceAction::SetApproachUi {
                near: false,
                distance_m: None,
                label: String::new(),
            });
        }

        self.recompute_zone(ctx.now);

        let override_active = matches!(
            self.qa_override,
            Some(PresenceZone::Room | PresenceZone::Near | PresenceZone::Wave)
        );
        let occupied_now = self.vcnl_near || self.ultrasonic_room || self.ha_room || self.ha_near;
        // Keep a fresh inactivity deadline for Resume without synthesizing user
        // input, waking a manually slept panel or disabling the wave detector.
        if ctx.canvas_stay_on && !ctx.sleep_focus {
            self.last_activity_at = ctx.now;
        }
        if policy.dark_sleep
            && !self.sleeping
            && !ctx.screen_off
            && !ctx.ringing
            && !ctx.media_playing
            && !override_active
            && !occupied_now
        {
            let timeout_secs = if self.dark_room {
                policy.empty_sleep_secs.min(60)
            } else {
                policy.empty_sleep_secs
            };
            let last_seen = self
                .last_presence_at
                .unwrap_or(self.created_at)
                .max(self.last_activity_at);
            if ctx.now.saturating_duration_since(last_seen)
                >= Duration::from_secs(timeout_secs as u64)
            {
                self.sleeping = true;
                self.zone = PresenceZone::Away;
                if self.approach_ui {
                    self.approach_ui = false;
                    self.approach_hold_until = None;
                }
                self.distance_m = None;
                actions.push(PresenceAction::SetApproachUi {
                    near: false,
                    distance_m: None,
                    label: String::new(),
                });
                actions.push(PresenceAction::PauseScreensaver(true));
                actions.push(PresenceAction::SoftSleepScreen {
                    reason: if self.dark_room {
                        "dark_room"
                    } else {
                        "room_empty"
                    },
                });
            }
        }

        actions
    }

    fn suppress_waves_until(&mut self, until: Instant) {
        self.vcnl_near = false;
        self.classifier.clear_excursion();
        self.wave_suppressed_until = Some(self.wave_suppressed_until.map_or(until, |cur| cur.max(until)));
    }

    fn source_enabled(&self, kind: AutoPresenceSourceKind) -> bool {
        let mut saw_kind = false;
        for src in &self.sources {
            if src.kind == kind {
                saw_kind = true;
                if src.enabled {
                    return true;
                }
            }
        }
        !saw_kind
    }

    fn desired_ultrasonic(&self, policy: &PresencePolicy, ctx: PresenceContext) -> bool {
        self.source_enabled(AutoPresenceSourceKind::Ultrasonic)
            && policy.ultrasonic
            && !ctx.sleep_focus
            && !ctx.qa_silent
            && !ctx.mic_muted
            && !(policy.ultrasonic_pet_pause && ctx.pet_only_home)
    }

    fn desired_vcnl4200(&self, policy: &PresencePolicy, ctx: PresenceContext) -> bool {
        self.source_enabled(AutoPresenceSourceKind::Vcnl4200)
            && ((policy.auto_wake && (ctx.screen_off || !ctx.sleep_focus))
                || (policy.wave_gestures && ctx.ringing))
    }

    fn sync_sensor_gates(
        &mut self,
        policy: &PresencePolicy,
        ctx: PresenceContext,
        actions: &mut Vec<PresenceAction>,
    ) {
        let ultra = self.desired_ultrasonic(policy, ctx);
        if self.ultrasonic_active != Some(ultra) {
            self.ultrasonic_active = Some(ultra);
            if !ultra {
                self.ultrasonic_room = false;
                self.ultrasonic_near = false;
            }
            actions.push(PresenceAction::SetUltrasonicActive(ultra));
        }

        let vcnl = self.desired_vcnl4200(policy, ctx);
        if self.vcnl_active != Some(vcnl) {
            self.vcnl_active = Some(vcnl);
            if !vcnl {
                self.vcnl_near = false;
                self.classifier.clear_excursion();
            }
            actions.push(PresenceAction::SetVcnl4200Active(vcnl));
        }
    }

    fn sync_sleep_focus_guard(
        &mut self,
        ctx: PresenceContext,
        actions: &mut Vec<PresenceAction>,
    ) {
        if ctx.sleep_focus {
            if self.approach_ui {
                self.approach_ui = false;
                self.approach_hold_until = None;
                self.distance_m = None;
                actions.push(PresenceAction::SetApproachUi {
                    near: false,
                    distance_m: None,
                    label: String::new(),
                });
            }
        } else {
            self.dim_peek_until = None;
        }
    }

    fn handle_room(
        &mut self,
        source: &'static str,
        policy: &PresencePolicy,
        ctx: PresenceContext,
        actions: &mut Vec<PresenceAction>,
    ) {
        self.last_presence_at = Some(ctx.now);
        self.last_source = Some(source);
        if ctx.sleep_focus {
            return;
        }
        if policy.auto_wake && (ctx.screen_off || self.sleeping) {
            self.sleeping = false;
            actions.push(PresenceAction::WakeScreen {
                source,
                dim_peek_secs: None,
            });
            actions.push(PresenceAction::PauseScreensaver(false));
        }
    }

    fn handle_near(
        &mut self,
        source: &'static str,
        distance_m: Option<f32>,
        policy: &PresencePolicy,
        ctx: PresenceContext,
        actions: &mut Vec<PresenceAction>,
    ) {
        self.last_presence_at = Some(ctx.now);
        self.last_source = Some(source);
        if let Some(d) = distance_m {
            self.distance_m = Some(d);
        }
        if ctx.sleep_focus {
            return;
        }

        self.approach_hold_until =
            Some(ctx.now + Duration::from_secs(policy.approach_hold_secs as u64));

        if policy.auto_wake && (ctx.screen_off || self.sleeping) {
            self.sleeping = false;
            actions.push(PresenceAction::WakeScreen {
                source,
                dim_peek_secs: None,
            });
            actions.push(PresenceAction::PauseScreensaver(false));
        }

        let label = format_approach_label(self.distance_m);
        if !self.approach_ui || distance_m.is_some() {
            self.approach_ui = true;
            actions.push(PresenceAction::SetApproachUi {
                near: true,
                distance_m: self.distance_m,
                label,
            });
        }
    }

    fn handle_wave(
        &mut self,
        source: &'static str,
        policy: &PresencePolicy,
        ctx: PresenceContext,
        actions: &mut Vec<PresenceAction>,
    ) {
        self.last_presence_at = Some(ctx.now);
        self.last_source = Some(source);
        self.wave_zone_until = Some(ctx.now + Duration::from_millis(1200));

        if ctx.ringing && policy.wave_gestures {
            actions.push(PresenceAction::SnoozeRinging);
            return;
        }
        if ctx.sleep_focus {
            if policy.auto_wake || self.qa_override == Some(PresenceZone::Wave) {
                self.sleeping = false;
                self.dim_peek_until =
                    Some(ctx.now + Duration::from_secs(policy.sleep_peek_secs as u64));
                actions.push(PresenceAction::WakeScreen {
                    source: "wave_peek",
                    dim_peek_secs: Some(policy.sleep_peek_secs),
                });
            }
            return;
        }

        if ctx.screen_off && policy.auto_wake {
            self.sleeping = false;
            actions.push(PresenceAction::WakeScreen {
                source,
                dim_peek_secs: None,
            });
            actions.push(PresenceAction::PauseScreensaver(false));
        } else if policy.auto_wake {
            self.sleeping = false;
            self.approach_ui = true;
            self.approach_hold_until =
                Some(ctx.now + Duration::from_secs(policy.approach_hold_secs as u64));
            actions.push(PresenceAction::WakeScreen {
                source,
                dim_peek_secs: None,
            });
            actions.push(PresenceAction::SetApproachUi {
                near: true,
                distance_m: self.distance_m,
                label: format_approach_label(self.distance_m),
            });
        }
    }

    fn apply_qa_override(
        &mut self,
        override_zone: Option<PresenceZone>,
        policy: &PresencePolicy,
        ctx: PresenceContext,
        actions: &mut Vec<PresenceAction>,
    ) {
        self.qa_override = override_zone;
        let Some(zone) = override_zone else {
            return;
        };
        self.last_source = Some("qa_override");
        match zone {
            PresenceZone::Away => {
                self.sleeping = true;
                self.approach_ui = false;
                self.approach_hold_until = None;
                self.dim_peek_until = None;
                self.wave_zone_until = None;
                self.distance_m = None;
                actions.push(PresenceAction::SetApproachUi {
                    near: false,
                    distance_m: None,
                    label: String::new(),
                });
                actions.push(PresenceAction::PauseScreensaver(true));
                actions.push(PresenceAction::SoftSleepScreen {
                    reason: "qa_override",
                });
            }
            PresenceZone::Room => {
                self.last_presence_at = Some(ctx.now);
                self.wave_zone_until = None;
                self.approach_hold_until = None;
                if self.approach_ui {
                    self.approach_ui = false;
                    self.distance_m = None;
                    actions.push(PresenceAction::SetApproachUi {
                        near: false,
                        distance_m: None,
                        label: String::new(),
                    });
                }
                if !ctx.sleep_focus {
                    self.sleeping = false;
                    actions.push(PresenceAction::WakeScreen {
                        source: "qa_override",
                        dim_peek_secs: None,
                    });
                    actions.push(PresenceAction::PauseScreensaver(false));
                }
            }
            PresenceZone::Near => {
                self.last_presence_at = Some(ctx.now);
                self.wave_zone_until = None;
                if !ctx.sleep_focus {
                    self.sleeping = false;
                    self.approach_ui = true;
                    self.approach_hold_until =
                        Some(ctx.now + Duration::from_secs(policy.approach_hold_secs as u64));
                    actions.push(PresenceAction::WakeScreen {
                        source: "qa_override",
                        dim_peek_secs: None,
                    });
                    actions.push(PresenceAction::PauseScreensaver(false));
                    actions.push(PresenceAction::SetApproachUi {
                        near: true,
                        distance_m: self.distance_m,
                        label: format_approach_label(self.distance_m),
                    });
                }
            }
            PresenceZone::Wave => {
                self.handle_wave("qa_override", policy, ctx, actions);
            }
        }
    }

    fn recompute_zone(&mut self, now: Instant) {
        if let Some(forced) = self.qa_override {
            self.zone = forced;
            return;
        }
        if self.wave_zone_until.is_some_and(|until| now < until) {
            self.zone = PresenceZone::Wave;
            return;
        }
        if self.vcnl_near || self.ultrasonic_near || self.ha_near || self.approach_ui {
            self.zone = PresenceZone::Near;
            return;
        }
        if self.ultrasonic_room || self.ha_room {
            self.zone = PresenceZone::Room;
            return;
        }
        self.zone = PresenceZone::Away;
    }
}

fn format_approach_label(distance_m: Option<f32>) -> String {
    match distance_m {
        Some(d) => format!("Near · {d:.1} m"),
        None => "Near".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_ctx(now: Instant) -> PresenceContext {
        PresenceContext {
            now,
            sleep_focus: false,
            screen_off: false,
            ringing: false,
            media_playing: false,
            canvas_stay_on: false,
            mic_muted: false,
            qa_silent: false,
            pet_only_home: false,
        }
    }

    #[test]
    fn vcnl4200_classifier_absorbs_slow_crosstalk_drift_but_freezes_on_hover_and_wave() {
        let t0 = Instant::now();
        let mut clf = Vcnl4200Classifier::new();

        assert_eq!(clf.feed(120, t0), Vcnl4200Event::Idle);
        // Slow cover-glass drift (+15 counts, below near_delta=45) stays Idle and nudges baseline.
        for i in 1..=10 {
            assert_eq!(
                clf.feed(125 + i, t0 + Duration::from_millis(i as u64 * 100)),
                Vcnl4200Event::Idle
            );
        }
        let base_before_hover = clf.baseline().unwrap();
        assert!(base_before_hover > 120.0 && base_before_hover < 140.0);

        // Hovering hand (+90 counts): requires 2 consecutive samples, then emits Near and freezes baseline.
        assert_eq!(
            clf.feed(220, t0 + Duration::from_secs(2)),
            Vcnl4200Event::Idle
        );
        for i in 1..=15 {
            let ev = clf.feed(220, t0 + Duration::from_secs(2) + Duration::from_millis(i * 100));
            assert!(matches!(ev, Vcnl4200Event::Near { .. }));
        }
        assert_eq!(
            clf.baseline().unwrap(),
            base_before_hover,
            "baseline must freeze during active Near hover"
        );

        // Withdraw from the long hover, then confirm a separate transient gesture.
        clf.feed(base_before_hover.round() as u16, t0 + Duration::from_secs(4));
        let t_wave = t0 + Duration::from_secs(5);
        let clear = base_before_hover.round() as u16;
        assert!(matches!(clf.feed(540, t_wave), Vcnl4200Event::Near { .. }));
        assert!(matches!(
            clf.feed(clear, t_wave + WAVE_WINDOW),
            Vcnl4200Event::Wave { .. }
        ));
        clf.feed(540, t_wave + Duration::from_millis(800));
        assert_eq!(clf.feed(clear, t_wave + Duration::from_millis(900)), Vcnl4200Event::Idle);
        clf.feed(540, t_wave + Duration::from_millis(2_000));
        assert!(matches!(
            clf.feed(clear, t_wave + Duration::from_millis(2_100)),
            Vcnl4200Event::Wave { .. }
        ));
    }

    #[test]
    fn sleep_focus_blocks_room_and_near_wakes_and_disables_ultrasonic() {
        let t0 = Instant::now();
        let mut engine = AutoPresenceEngine::new(t0);
        let mut policy = PresencePolicy::default();
        policy.ultrasonic = true;

        let mut ctx = base_ctx(t0);
        ctx.sleep_focus = true;
        ctx.screen_off = true;

        let actions = engine.feed(
            PresenceSignal::HaZone {
                role: HaPresenceRole::Room,
                active: true,
            },
            &policy,
            ctx,
        );
        assert!(actions.contains(&PresenceAction::SetUltrasonicActive(false)));
        assert!(!actions
            .iter()
            .any(|a| matches!(a, PresenceAction::WakeScreen { .. })));
        assert!(!actions
            .iter()
            .any(|a| matches!(a, PresenceAction::SetApproachUi { near: true, .. })));

        let actions = engine.feed(
            PresenceSignal::HaZone {
                role: HaPresenceRole::Near,
                active: true,
            },
            &policy,
            ctx,
        );
        assert!(!actions
            .iter()
            .any(|a| matches!(a, PresenceAction::WakeScreen { .. })));
        assert!(!actions
            .iter()
            .any(|a| matches!(a, PresenceAction::SetApproachUi { near: true, .. })));
    }

    #[test]
    fn sleep_focus_wave_triggers_dim_peek_that_expires_back_to_soft_sleep() {
        let t0 = Instant::now();
        let mut engine = AutoPresenceEngine::new(t0);
        engine.classifier_mut().set_baseline(100.0);
        let policy = PresencePolicy::default();

        let mut ctx = base_ctx(t0);
        ctx.sleep_focus = true;
        ctx.screen_off = true;

        engine.feed(PresenceSignal::Vcnl4200Raw(500), &policy, ctx);
        ctx.now += Duration::from_millis(150);
        let release = ctx.now;
        let actions = engine.feed(PresenceSignal::Vcnl4200Raw(100), &policy, ctx);
        assert!(actions.contains(&PresenceAction::WakeScreen {
            source: "wave_peek",
            dim_peek_secs: Some(10),
        }));
        assert!(!actions
            .iter()
            .any(|a| matches!(a, PresenceAction::SetApproachUi { near: true, .. })));
        assert!(engine.snapshot().dim_peek_active);

        // Before 10s: stays in dim peek.
        ctx.now = release + Duration::from_secs(9);
        assert!(engine.tick(&policy, ctx).is_empty());

        // At 10s: expires cleanly back to SoftSleepScreen.
        ctx.now = release + Duration::from_secs(10);
        let actions = engine.tick(&policy, ctx);
        assert!(actions.contains(&PresenceAction::SoftSleepScreen {
            reason: "sleep_peek_ended",
        }));
        assert!(!engine.snapshot().dim_peek_active);
    }

    #[test]
    fn walking_up_and_waving_never_pauses_or_stops_playing_media() {
        let t0 = Instant::now();
        let mut engine = AutoPresenceEngine::new(t0);
        let policy = PresencePolicy::default();
        let mut ctx = base_ctx(t0);
        ctx.media_playing = true;

        for (ms, raw) in [
            (0, 100), (100, 155), (250, 225), (550, 450), (650, 100),
            (800, 450), (1_000, 500), (1_500, 500), (2_300, 450), (2_400, 100),
        ] {
            ctx.now = t0 + Duration::from_millis(ms);
            let actions = engine.feed(PresenceSignal::Vcnl4200Raw(raw), &policy, ctx);
            assert!(
                !actions.contains(&PresenceAction::SnoozeRinging),
                "non-ringing media playback must not emit SnoozeRinging at {ms} ms: {actions:?}"
            );
            if raw >= 450 {
                assert_eq!(engine.snapshot().zone, PresenceZone::Near);
            }
        }
    }

    #[test]
    fn wave_routes_to_snooze_when_ringing_and_never_stops_media() {
        let t0 = Instant::now();
        let mut engine = AutoPresenceEngine::new(t0);
        engine.classifier_mut().set_baseline(100.0);
        let policy = PresencePolicy::default();

        let mut ctx = base_ctx(t0);
        ctx.ringing = true;
        let peak = engine.feed(PresenceSignal::Vcnl4200Raw(450), &policy, ctx);
        assert!(!peak.contains(&PresenceAction::SnoozeRinging));
        ctx.now += Duration::from_millis(150);
        let actions = engine.feed(PresenceSignal::Vcnl4200Raw(100), &policy, ctx);
        assert!(actions.contains(&PresenceAction::SnoozeRinging));

        // During media playback (not ringing), waving updates Wave/approach telemetry without
        // pausing or stopping media (nor emitting SnoozeRinging).
        ctx.ringing = false;
        ctx.media_playing = true;
        ctx.now = t0 + Duration::from_secs(2);
        let _ = engine.feed(PresenceSignal::Vcnl4200Raw(180), &policy, ctx);
        ctx.now += Duration::from_millis(250);
        let _ = engine.feed(PresenceSignal::Vcnl4200Raw(450), &policy, ctx);
        ctx.now += Duration::from_millis(250);
        let actions = engine.feed(PresenceSignal::Vcnl4200Raw(100), &policy, ctx);
        assert!(!actions.contains(&PresenceAction::SnoozeRinging));
        assert_eq!(engine.snapshot().zone, PresenceZone::Wave);
        let idle = engine.feed(PresenceSignal::Vcnl4200Raw(100), &policy, ctx);
        assert!(!idle.contains(&PresenceAction::SnoozeRinging));
    }

    #[test]
    fn near_wakes_screen_and_withdrawal_confirms_wave() {
        let t0 = Instant::now();
        let mut engine = AutoPresenceEngine::new(t0);
        engine.classifier_mut().set_baseline(100.0);
        let policy = PresencePolicy::default();

        let mut ctx = base_ctx(t0);
        ctx.screen_off = true;
        let actions = engine.feed(PresenceSignal::Vcnl4200Raw(450), &policy, ctx);
        assert!(actions.contains(&PresenceAction::WakeScreen {
            source: "vcnl4200",
            dim_peek_secs: None,
        }));

        ctx.screen_off = false;
        ctx.now += Duration::from_millis(150);
        let actions = engine.feed(PresenceSignal::Vcnl4200Raw(100), &policy, ctx);
        assert!(actions.contains(&PresenceAction::WakeScreen {
            source: "vcnl4200_wave",
            dim_peek_secs: None,
        }));
        assert!(actions
            .iter()
            .any(|a| matches!(a, PresenceAction::SetApproachUi { near: true, .. })));
    }

    #[test]
    fn ultrasonic_gating_respects_policy_pet_pause_mic_mute_qa_silent_and_sleep() {
        let t0 = Instant::now();
        let mut engine = AutoPresenceEngine::new(t0);
        let mut policy = PresencePolicy::default();
        policy.ultrasonic = false;

        let ctx = base_ctx(t0);
        let actions = engine.tick(&policy, ctx);
        assert!(actions.contains(&PresenceAction::SetUltrasonicActive(false)));

        policy.ultrasonic = true;
        let actions = engine.tick(&policy, ctx);
        assert!(actions.contains(&PresenceAction::SetUltrasonicActive(true)));

        let mut pet_ctx = ctx;
        pet_ctx.pet_only_home = true;
        assert!(engine
            .tick(&policy, pet_ctx)
            .contains(&PresenceAction::SetUltrasonicActive(false)));

        // Disabling pet_pause lets ultrasonic run even when pet_only_home is true.
        policy.ultrasonic_pet_pause = false;
        assert!(engine
            .tick(&policy, pet_ctx)
            .contains(&PresenceAction::SetUltrasonicActive(true)));

        let mut mute_ctx = ctx;
        mute_ctx.mic_muted = true;
        assert!(engine
            .tick(&policy, mute_ctx)
            .contains(&PresenceAction::SetUltrasonicActive(false)));

        // Re-enable before checking QA silence lockout independently.
        assert!(engine
            .tick(&policy, ctx)
            .contains(&PresenceAction::SetUltrasonicActive(true)));

        let mut qa_ctx = ctx;
        qa_ctx.qa_silent = true;
        assert!(engine
            .tick(&policy, qa_ctx)
            .contains(&PresenceAction::SetUltrasonicActive(false)));

        // Re-enable before checking Sleep Focus lockout independently.
        assert!(engine
            .tick(&policy, ctx)
            .contains(&PresenceAction::SetUltrasonicActive(true)));

        let mut sleep_ctx = ctx;
        sleep_ctx.sleep_focus = true;
        assert!(engine
            .tick(&policy, sleep_ctx)
            .contains(&PresenceAction::SetUltrasonicActive(false)));
    }

    #[test]
    fn vcnl4200_stays_off_when_auto_wake_and_wave_gestures_both_disabled() {
        let t0 = Instant::now();
        let mut engine = AutoPresenceEngine::new(t0);
        let mut policy = PresencePolicy::default();
        policy.auto_wake = false;
        policy.wave_gestures = false;

        let mut ctx = base_ctx(t0);
        ctx.ringing = true;
        ctx.screen_off = true;
        let actions = engine.tick(&policy, ctx);
        assert!(actions.contains(&PresenceAction::SetVcnl4200Active(false)));
        assert!(!engine.snapshot().vcnl_active);
    }

    #[test]
    fn dark_room_shortens_empty_sleep_timeout_and_emits_soft_sleep() {
        let t0 = Instant::now();
        let mut engine = AutoPresenceEngine::new(t0);
        let mut policy = PresencePolicy::default();
        policy.dark_sleep = true;
        policy.empty_sleep_secs = 300;

        let mut ctx = base_ctx(t0);
        engine.feed(PresenceSignal::AmbientLux(0.5), &policy, ctx);
        assert!(engine.snapshot().dark_room);

        // Not asleep at 59s.
        ctx.now = t0 + Duration::from_secs(59);
        assert!(!engine
            .tick(&policy, ctx)
            .iter()
            .any(|a| matches!(a, PresenceAction::SoftSleepScreen { .. })));

        // Sleeps at 60s (min(300, 60)) when room is dark.
        ctx.now = t0 + Duration::from_secs(60);
        let actions = engine.tick(&policy, ctx);
        assert!(actions.contains(&PresenceAction::SoftSleepScreen {
            reason: "dark_room",
        }));
        assert!(actions.contains(&PresenceAction::PauseScreensaver(true)));
        assert!(actions
            .iter()
            .any(|a| matches!(a, PresenceAction::SetApproachUi { near: false, .. })));
        assert_eq!(engine.snapshot().zone, PresenceZone::Away);
    }

    #[test]
    fn canvas_stay_on_holds_empty_room_sleep_without_simulating_occupancy() {
        let t0 = Instant::now();
        let mut engine = AutoPresenceEngine::new(t0);
        let policy = PresencePolicy {
            dark_sleep: true,
            empty_sleep_secs: 180,
            ..PresencePolicy::default()
        };
        let mut ctx = base_ctx(t0);
        ctx.canvas_stay_on = true;
        ctx.now = t0 + Duration::from_secs(2700);
        let active = engine.tick(&policy, ctx);
        assert!(
            !active
                .iter()
                .any(|a| matches!(a, PresenceAction::SoftSleepScreen { .. }))
        );
        assert_eq!(engine.snapshot().zone, PresenceZone::Away);
        assert!(engine.snapshot().last_source.is_none());

        // A parked board needs a fresh idle interval for the Resume control.
        ctx.canvas_stay_on = false;
        ctx.now += Duration::from_secs(179);
        assert!(
            !engine
                .tick(&policy, ctx)
                .iter()
                .any(|a| { matches!(a, PresenceAction::SoftSleepScreen { .. }) })
        );
        ctx.now += Duration::from_secs(1);
        assert!(
            engine
                .tick(&policy, ctx)
                .contains(&PresenceAction::SoftSleepScreen {
                    reason: "room_empty",
                })
        );
    }

    #[test]
    fn lit_room_uses_full_empty_sleep_secs_and_never_sleeps_during_media_or_ringing() {
        let t0 = Instant::now();
        let mut engine = AutoPresenceEngine::new(t0);
        let mut policy = PresencePolicy::default();
        policy.dark_sleep = true;
        policy.empty_sleep_secs = 180;

        let mut ctx = base_ctx(t0);
        engine.feed(PresenceSignal::AmbientLux(120.0), &policy, ctx);
        assert!(!engine.snapshot().dark_room);

        // Ringing or media playing suppresses dark/empty sleep even past timeout.
        ctx.now = t0 + Duration::from_secs(200);
        ctx.media_playing = true;
        assert!(!engine
            .tick(&policy, ctx)
            .iter()
            .any(|a| matches!(a, PresenceAction::SoftSleepScreen { .. })));

        // UserActivity refreshes idle timer.
        ctx.media_playing = false;
        engine.feed(PresenceSignal::UserActivity, &policy, ctx);

        ctx.now = t0 + Duration::from_secs(379);
        assert!(!engine
            .tick(&policy, ctx)
            .iter()
            .any(|a| matches!(a, PresenceAction::SoftSleepScreen { .. })));

        ctx.now = t0 + Duration::from_secs(380);
        let actions = engine.tick(&policy, ctx);
        assert!(actions.contains(&PresenceAction::SoftSleepScreen {
            reason: "room_empty",
        }));
    }

    #[test]
    fn ultrasonic_room_vs_near_and_approach_hold_expiry() {
        let t0 = Instant::now();
        let mut engine = AutoPresenceEngine::new(t0);
        let mut policy = PresencePolicy::default();
        policy.ultrasonic = true;
        policy.approach_hold_secs = 15;

        let mut ctx = base_ctx(t0);
        ctx.screen_off = true;
        let actions = engine.feed(
            PresenceSignal::Ultrasonic {
                detected: true,
                near: false,
                distance_m: Some(1.6),
                snr_db: 14.0,
                approaching: false,
            },
            &policy,
            ctx,
        );
        assert_eq!(engine.snapshot().zone, PresenceZone::Room);
        assert!(actions.contains(&PresenceAction::WakeScreen {
            source: "ultrasonic",
            dim_peek_secs: None,
        }));
        assert!(!engine.snapshot().approach_ui);

        ctx.screen_off = false;
        ctx.now = t0 + Duration::from_secs(2);
        let actions = engine.feed(
            PresenceSignal::Ultrasonic {
                detected: true,
                near: true,
                distance_m: Some(0.52),
                snr_db: 18.0,
                approaching: true,
            },
            &policy,
            ctx,
        );
        assert_eq!(engine.snapshot().zone, PresenceZone::Near);
        assert!(engine.snapshot().approach_ui);
        assert!(actions.contains(&PresenceAction::SetApproachUi {
            near: true,
            distance_m: Some(0.52),
            label: "Near · 0.5 m".to_string(),
        }));

        // Ultrasonic target steps back out of room.
        ctx.now = t0 + Duration::from_secs(3);
        engine.feed(
            PresenceSignal::Ultrasonic {
                detected: false,
                near: false,
                distance_m: None,
                snr_db: 0.0,
                approaching: false,
            },
            &policy,
            ctx,
        );
        // Hold keeps approach UI up until 2 + 15 = 17s.
        assert!(engine.snapshot().approach_ui);

        ctx.now = t0 + Duration::from_secs(17);
        let actions = engine.tick(&policy, ctx);
        assert!(!engine.snapshot().approach_ui);
        assert_eq!(engine.snapshot().zone, PresenceZone::Away);
        assert!(actions.contains(&PresenceAction::SetApproachUi {
            near: false,
            distance_m: None,
            label: String::new(),
        }));
    }

    #[test]
    fn qa_override_drives_all_four_zones_deterministically() {
        let t0 = Instant::now();
        let mut engine = AutoPresenceEngine::new(t0);
        let policy = PresencePolicy::default();
        let ctx = base_ctx(t0);

        let a_room = engine.feed(
            PresenceSignal::QaOverride(Some(PresenceZone::Room)),
            &policy,
            ctx,
        );
        assert_eq!(engine.snapshot().zone, PresenceZone::Room);
        assert!(!engine.snapshot().approach_ui);
        assert!(a_room.contains(&PresenceAction::WakeScreen {
            source: "qa_override",
            dim_peek_secs: None,
        }));

        let a_near = engine.feed(
            PresenceSignal::QaOverride(Some(PresenceZone::Near)),
            &policy,
            ctx,
        );
        assert_eq!(engine.snapshot().zone, PresenceZone::Near);
        assert!(engine.snapshot().approach_ui);
        assert!(a_near
            .iter()
            .any(|a| matches!(a, PresenceAction::SetApproachUi { near: true, .. })));

        let a_away = engine.feed(
            PresenceSignal::QaOverride(Some(PresenceZone::Away)),
            &policy,
            ctx,
        );
        assert_eq!(engine.snapshot().zone, PresenceZone::Away);
        assert!(!engine.snapshot().approach_ui);
        assert!(a_away.contains(&PresenceAction::SoftSleepScreen {
            reason: "qa_override",
        }));

        let mut sleep_ctx = ctx;
        sleep_ctx.sleep_focus = true;
        let a_wave = engine.feed(
            PresenceSignal::QaOverride(Some(PresenceZone::Wave)),
            &policy,
            sleep_ctx,
        );
        assert_eq!(engine.snapshot().zone, PresenceZone::Wave);
        assert!(a_wave.contains(&PresenceAction::WakeScreen {
            source: "wave_peek",
            dim_peek_secs: Some(10),
        }));

        engine.feed(PresenceSignal::QaOverride(None), &policy, ctx);
        assert!(engine.snapshot().qa_override.is_none());
    }

    #[test]
    fn declarative_source_cfg_deserializes_and_rejects_unknown_fields() {
        let cfg: AutoPresenceSourceCfg = serde_json::from_str(
            r#"{"kind":"ha_entity","enabled":true,"priority":40,"entity_id":"binary_sensor.kitchen","role":"room"}"#,
        )
        .unwrap();
        assert_eq!(cfg.kind, AutoPresenceSourceKind::HaEntity);
        assert_eq!(cfg.role, Some(HaPresenceRole::Room));

        let bad = serde_json::from_str::<AutoPresenceSourceCfg>(
            r#"{"kind":"vcnl4200","unknown_knob":true}"#,
        );
        assert!(bad.is_err());
    }

    #[test]
    fn policy_from_settings_clamps_empty_sleep_secs() {
        let mut settings = DeviceSettings::default();
        settings.presence_auto_wake = false;
        settings.presence_dark_sleep = true;
        settings.presence_wave_gestures = false;
        settings.presence_ultrasonic = true;
        settings.presence_ultrasonic_pet_pause = false;
        settings.presence_empty_sleep_secs = 5;

        let policy = PresencePolicy::from_settings(&settings);
        assert!(!policy.auto_wake);
        assert!(policy.dark_sleep);
        assert!(!policy.wave_gestures);
        assert!(policy.ultrasonic);
        assert!(!policy.ultrasonic_pet_pause);
        assert_eq!(policy.empty_sleep_secs, 30);
    }

    #[test]
    fn held_contact_blocks_waves_until_release_and_cooldown() {
        let t0 = Instant::now();
        let mut engine = AutoPresenceEngine::new(t0);
        engine.classifier_mut().set_baseline(100.0);
        let mut ctx = base_ctx(t0);
        ctx.ringing = true;
        let policy = PresencePolicy::default();
        set_touch_held(true);
        engine.feed(PresenceSignal::UserActivity, &policy, ctx);
        for (ms, raw) in [(1600, 460), (1850, 100)] {
            ctx.now = t0 + Duration::from_millis(ms);
            assert!(!engine.feed(PresenceSignal::Vcnl4200Raw(raw), &policy, ctx)
                .contains(&PresenceAction::SnoozeRinging));
        }
        set_touch_held(false);
        engine.feed(PresenceSignal::UserActivity, &policy, ctx);
        for (ms, raw, wave) in [(1900, 460, false), (2100, 100, false),
                                (3400, 460, false), (3650, 100, true)] {
            ctx.now = t0 + Duration::from_millis(ms);
            assert_eq!(engine.feed(PresenceSignal::Vcnl4200Raw(raw), &policy, ctx)
                .contains(&PresenceAction::SnoozeRinging), wave);
        }
    }

    #[test]
    fn device_motion_and_touch_suppress_false_wave_snooze() {
        let t0 = Instant::now();
        let mut engine = AutoPresenceEngine::new(t0);
        engine.classifier_mut().set_baseline(100.0);
        let policy = PresencePolicy::default();
        let mut ctx = base_ctx(t0);
        ctx.ringing = true;

        // (a) A VCNL4200 hand/object peak followed by `DeviceMotion` (grabbing/rotating the unit)
        // before withdrawal must clear the in-progress excursion and emit ZERO SnoozeRinging.
        let _ = engine.feed(PresenceSignal::Vcnl4200Raw(460), &policy, ctx);
        ctx.now += Duration::from_millis(120);
        let motion_actions = engine.feed(PresenceSignal::DeviceMotion, &policy, ctx);
        assert!(!motion_actions.contains(&PresenceAction::SnoozeRinging));
        ctx.now += Duration::from_millis(100);
        let withdraw = engine.feed(PresenceSignal::Vcnl4200Raw(100), &policy, ctx);
        assert!(
            !withdraw.contains(&PresenceAction::SnoozeRinging),
            "withdrawal after DeviceMotion must never snooze: {withdraw:?}"
        );

        // (b) A full wave inside the 2.5s DeviceMotion suppression window emits ZERO SnoozeRinging.
        ctx.now += Duration::from_millis(150);
        let _ = engine.feed(PresenceSignal::Vcnl4200Raw(460), &policy, ctx);
        ctx.now += Duration::from_millis(180);
        let blocked_motion_wave = engine.feed(PresenceSignal::Vcnl4200Raw(100), &policy, ctx);
        assert!(!blocked_motion_wave.contains(&PresenceAction::SnoozeRinging));

        // After 2.5s passes, UserActivity starts a 1.5s suppression window blocking touchscreen taps
        // from triggering false wave snoozes.
        ctx.now = t0 + Duration::from_secs(4);
        let _ = engine.feed(PresenceSignal::UserActivity, &policy, ctx);
        ctx.now += Duration::from_millis(100);
        let _ = engine.feed(PresenceSignal::Vcnl4200Raw(460), &policy, ctx);
        ctx.now += Duration::from_millis(180);
        let blocked_touch_wave = engine.feed(PresenceSignal::Vcnl4200Raw(100), &policy, ctx);
        assert!(!blocked_touch_wave.contains(&PresenceAction::SnoozeRinging));

        // (c) Once both suppression windows expire, a stationary wave still snoozes cleanly.
        ctx.now = t0 + Duration::from_secs(8);
        let _ = engine.feed(PresenceSignal::Vcnl4200Raw(460), &policy, ctx);
        ctx.now += Duration::from_millis(180);
        let clean_wave = engine.feed(PresenceSignal::Vcnl4200Raw(100), &policy, ctx);
        assert!(clean_wave.contains(&PresenceAction::SnoozeRinging));

        // (d) Boundary excursion inside touch suppression must never trigger on expiry, nor
        // poison the classifier's 1.2 s wave cooldown against a real subsequent wave.
        let mut eng_boundary = AutoPresenceEngine::new(t0);
        eng_boundary.classifier_mut().set_baseline(100.0);
        let mut bctx = base_ctx(t0);
        bctx.ringing = true;
        let _ = eng_boundary.feed(PresenceSignal::UserActivity, &policy, bctx);
        bctx.now = t0 + Duration::from_millis(1_250);
        let _ = eng_boundary.feed(PresenceSignal::Vcnl4200Raw(460), &policy, bctx);
        bctx.now = t0 + Duration::from_millis(1_500);
        let at_expiry = eng_boundary.feed(PresenceSignal::Vcnl4200Raw(100), &policy, bctx);
        assert!(
            !at_expiry.contains(&PresenceAction::SnoozeRinging),
            "suppressed touch-window excursion must not emit SnoozeRinging at expiry: {at_expiry:?}"
        );

        let mut eng_cooldown = AutoPresenceEngine::new(t0);
        eng_cooldown.classifier_mut().set_baseline(100.0);
        let mut cctx = base_ctx(t0);
        cctx.ringing = true;
        let _ = eng_cooldown.feed(PresenceSignal::UserActivity, &policy, cctx);
        cctx.now = t0 + Duration::from_millis(750);
        let _ = eng_cooldown.feed(PresenceSignal::Vcnl4200Raw(460), &policy, cctx);
        cctx.now = t0 + Duration::from_millis(1_000);
        let suppressed_wave = eng_cooldown.feed(PresenceSignal::Vcnl4200Raw(100), &policy, cctx);
        assert!(!suppressed_wave.contains(&PresenceAction::SnoozeRinging));
        cctx.now = t0 + Duration::from_millis(1_500);
        let _ = eng_cooldown.feed(PresenceSignal::Vcnl4200Raw(460), &policy, cctx);
        cctx.now = t0 + Duration::from_millis(1_750);
        let real_post_touch = eng_cooldown.feed(PresenceSignal::Vcnl4200Raw(100), &policy, cctx);
        assert!(
            real_post_touch.contains(&PresenceAction::SnoozeRinging),
            "suppressed wave must not consume real post-touch wave cooldown: {real_post_touch:?}"
        );
    }
}
