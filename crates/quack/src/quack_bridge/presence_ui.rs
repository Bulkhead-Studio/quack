// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Auto-presence sensors, HA signal sync, and room-sensing controls.

use super::*;

impl QuackUiDriver {
    pub(super) fn is_presence_screen_off(&self) -> bool {
        self.presence_ui_screen_off
            .borrow()
            .as_ref()
            .map_or_else(crate::ui::backlight::screen_off, |f| f())
    }

    pub(super) fn is_presence_ringing(&self, phase: crate::core::Phase) -> bool {
        self.presence_ringing_override.unwrap_or_else(|| {
            phase == crate::core::Phase::Ringing
                || self
                    .presence_ui_ringing
                    .borrow()
                    .as_ref()
                    .is_some_and(|f| f())
        })
    }

    pub(super) fn presence_context(
        &self,
        settings: &DeviceSettings,
        phase: crate::core::Phase,
    ) -> PresenceContext {
        #[cfg(feature = "qa")]
        let qa_silent = self.qa.lease.as_ref().is_some_and(|l| !l.audible);
        #[cfg(not(feature = "qa"))]
        let qa_silent = false;
        let pet_only_home = self.controller.roster.lock().unwrap().as_ref().is_some_and(|r| {
            !r.anyone_home()
                && r.entries
                    .iter()
                    .any(|e| e.role == presence::MemberRole::Pet && e.home)
        });
        PresenceContext {
            now: Instant::now(),
            sleep_focus: settings.focus_mode.is_sleep(),
            screen_off: self.is_presence_screen_off(),
            ringing: self.is_presence_ringing(phase),
            media_playing: self.quack_music_active
                || self.controller.runtime.ctx.youtube.playback_state().status == YouTubeStatus::Playing,
            mic_muted: settings.muted || self.controller.is_mic_muted(),
            qa_silent,
            pet_only_home,
        }
    }

    pub(super) fn sync_ha_presence_zones(
        &mut self,
        screen: &impl Screen,
        settings: &DeviceSettings,
        phase: crate::core::Phase,
    ) {
        let entities = self.controller.runtime.ctx.cached_home_entities();
        if entities.is_empty() {
            return;
        }
        let policy = PresencePolicy::from_settings(settings);
        let ctx = self.presence_context(settings, phase);
        let mut emitted = Vec::new();
        for src in &self.controller.presence_config.sources {
            if !src.enabled || src.kind != AutoPresenceSourceKind::HaEntity {
                continue;
            }
            let (Some(entity_id), Some(role)) = (&src.entity_id, src.role) else {
                continue;
            };
            if let Some(ent) = entities.iter().find(|e| e.entity_id == *entity_id) {
                let active = matches!(
                    ent.state.trim().to_ascii_lowercase().as_str(),
                    "on" | "home" | "detected" | "true"
                );
                if self.last_ha_presence_states.get(entity_id).copied() != Some(active) {
                    self.last_ha_presence_states
                        .insert(entity_id.clone(), active);
                    emitted.extend(
                        self.auto_presence
                            .feed(PresenceSignal::HaZone { role, active }, &policy, ctx),
                    );
                }
            }
        }
        if !emitted.is_empty() {
            let _ = self.apply_presence_actions(screen, emitted);
        }
    }

    pub(super) fn apply_presence_actions(
        &mut self,
        screen: &impl Screen,
        actions: Vec<PresenceAction>,
    ) -> Vec<&'static str> {
        let mut names = Vec::with_capacity(actions.len());
        for action in actions {
            match action {
                PresenceAction::WakeScreen { .. } => {
                    names.push("wake_screen");
                    if let Some(f) = self.presence_ui_wake.borrow().as_ref() {
                        f();
                    } else {
                        crate::ui::backlight::set_screen_off(false);
                    }
                    self.presence_wake_requested.store(true, Ordering::Release);
                    let _ = self.core_tx.send(CoreEvent::PresenceWake);
                }
                PresenceAction::SoftSleepScreen { reason } => {
                    names.push("soft_sleep_screen");
                    if let Some(f) = self.presence_ui_sleep.borrow().as_ref() {
                        f(reason);
                    } else {
                        crate::ui::backlight::set_screen_off(true);
                    }
                    self.presence_sleep_requested.store(true, Ordering::Release);
                }
                PresenceAction::SetApproachUi { near, .. } => {
                    names.push("set_approach_ui");
                    if near {
                        let _ = self.core_tx.send(CoreEvent::PresenceWake);
                    }
                }
                PresenceAction::PauseScreensaver(paused) => {
                    names.push("pause_screensaver");
                    if paused && screen.get_quack_screensaver_active() {
                        self.controller.runtime.ctx.screensaver.stop();
                        self.controller.mark_ui_dirty();
                    }
                }
                PresenceAction::SnoozeRinging => {
                    names.push("snooze_ringing");
                    log::info!(
                        event = "presence_wave_action",
                        action = "snooze_ringing";
                        "presence wave snoozed ringing"
                    );
                    let _ = self.core_tx.send(CoreEvent::Ui(UiEvent::Stop));
                }
                PresenceAction::ToggleMediaPause => {
                    names.push("toggle_media_pause");
                    if self.quack_music_active {
                        log::info!(
                            event = "presence_wave_action",
                            action = "toggle_media_pause",
                            target = "music",
                            media_action = "toggle";
                            "presence wave toggled media playback"
                        );
                        self.controller
                            .invoke_touch("music.control", json!({ "action": "toggle" }));
                    } else {
                        let action = match self.controller.runtime.ctx.youtube.playback_state().status {
                            YouTubeStatus::Playing => Some("pause"),
                            YouTubeStatus::Paused => Some("resume"),
                            _ => None,
                        };
                        if let Some(action) = action {
                            log::info!(
                                event = "presence_wave_action",
                                action = "toggle_media_pause",
                                target = "youtube",
                                media_action = action;
                                "presence wave toggled media playback"
                            );
                            self.controller.invoke_touch("youtube.control", json!({ "action": action }));
                        }
                    }
                }
                PresenceAction::SetUltrasonicActive(en) => {
                    names.push("set_ultrasonic_active");
                    if let Some(ref set_fn) = self.presence_ultrasonic_set {
                        set_fn(en);
                    }
                }
                PresenceAction::SetVcnl4200Active(en) => {
                    names.push("set_vcnl4200_active");
                    self.presence_vcnl_active.store(en, Ordering::Release);
                }
            }
        }
        names
    }

    pub(super) fn sync_presence_ui(
        &mut self,
        screen: &impl Screen,
        settings: &DeviceSettings,
        ctx: PresenceContext,
    ) {
        let snap = self.auto_presence.snapshot();

        let vcnl_part = if snap.vcnl_active {
            "VCNL4200 IR · Active"
        } else if settings.presence_auto_wake || settings.presence_wave_gestures {
            "VCNL4200 IR · Ready"
        } else {
            "VCNL4200 IR · Off"
        };
        let ultra_part = if snap.ultrasonic_active {
            let khz = if self.presence_ultrasonic_rate > 0 {
                self.presence_ultrasonic_rate / 1000
            } else {
                48
            };
            format!(" · Ultrasonic {khz} kHz")
        } else if settings.presence_ultrasonic && ctx.qa_silent {
            " · Ultrasonic muted (QA 0 dB)".to_string()
        } else if settings.presence_ultrasonic && ctx.sleep_focus {
            " · Ultrasonic off in Sleep".to_string()
        } else if settings.presence_ultrasonic && ctx.mic_muted {
            " · Ultrasonic paused (Mic off)".to_string()
        } else if settings.presence_ultrasonic {
            " · Ultrasonic paused".to_string()
        } else {
            String::new()
        };

        let view = QuackAutoPresenceView {
            near: snap.approach_ui,
            zone: snap.zone.as_str().to_string(),
            auto_wake: settings.presence_auto_wake,
            dark_sleep: settings.presence_dark_sleep,
            wave_gestures: settings.presence_wave_gestures,
            ultrasonic: settings.presence_ultrasonic,
            ultrasonic_pet_pause: settings.presence_ultrasonic_pet_pause,
            empty_sleep_secs: settings.presence_empty_sleep_secs.clamp(30, 3600) as i32,
            sensor_status: format!("{vcnl_part}{ultra_part}"),
        };
        if self.presence_last_view.as_ref() != Some(&view) {
            screen.set_quack_auto_presence(&view);
            self.presence_last_view = Some(view);
        }
    }

    pub(super) fn poll_presence(&mut self, screen: &impl Screen, phase: crate::core::Phase) {
        let settings = self.controller.runtime.ctx.settings.get();
        let policy = PresencePolicy::from_settings(&settings);
        let ctx = self.presence_context(&settings, phase);
        let mut actions = Vec::new();

        if let Some((seq, lux)) = crate::ui::light::lux()
            && seq != self.last_lux_seq
        {
            self.last_lux_seq = seq;
            actions.extend(
                self.auto_presence
                    .feed(PresenceSignal::AmbientLux(lux), &policy, ctx),
            );
        }
        // Feed chassis motion and touch activity BEFORE VCNL4200 proximity so pickup/rotation
        // or touchscreen taps suppress in-flight wave excursions on the same poll tick.
        let motion_seq = crate::ui::light::motion_activity_seq();
        if motion_seq != self.last_motion_seq {
            self.last_motion_seq = motion_seq;
            actions.extend(
                self.auto_presence
                    .feed(PresenceSignal::DeviceMotion, &policy, ctx),
            );
        }
        let act_seq = crate::ui::screen::user_activity_seq();
        if act_seq != self.last_activity_seq {
            self.last_activity_seq = act_seq;
            actions.extend(
                self.auto_presence
                    .feed(PresenceSignal::UserActivity, &policy, ctx),
            );
        }
        if let Some((seq, raw)) = crate::ui::light::proximity_raw()
            && seq != self.last_prox_seq
        {
            self.last_prox_seq = seq;
            actions.extend(
                self.auto_presence
                    .feed(PresenceSignal::Vcnl4200Raw(raw), &policy, ctx),
            );
        }
        if let Some(obs) = self.presence_ultrasonic_obs.as_ref().and_then(|f| f())
            && obs.frames_processed > self.last_ultrasonic_frames
        {
            self.last_ultrasonic_frames = obs.frames_processed;
            actions.extend(self.auto_presence.feed(
                PresenceSignal::Ultrasonic {
                    detected: obs.detected,
                    near: obs.near,
                    distance_m: obs.distance_m,
                    snr_db: obs.peak_snr_db,
                    approaching: obs.approaching,
                },
                &policy,
                ctx,
            ));
        }
        actions.extend(self.auto_presence.tick(&policy, ctx));
        let _ = self.apply_presence_actions(screen, actions);
        let ctx_after = self.presence_context(&settings, phase);
        self.sync_presence_ui(screen, &settings, ctx_after);
        let snap = self.auto_presence.snapshot();
        if snap.zone != self.last_presence_zone {
            let from = self.last_presence_zone;
            self.last_presence_zone = snap.zone;
            let (local_hour, local_minute, local_date) = local_clock_parts();
            let moment_policy = quack_agent::MomentPolicy {
                morning_weather_enabled: settings.morning_weather_enabled,
                morning_weather_start_hour: settings.morning_weather_start_hour,
                morning_weather_end_hour: settings.morning_weather_end_hour,
                morning_weather_dwell_secs: settings.morning_weather_dwell_secs,
                focus_mode_suppresses: matches!(
                    settings.focus_mode,
                    FocusMode::Sleep | FocusMode::DoNotDisturb
                ),
                on_home_screen: screen.get_page() == "home",
                weather_available: self.controller.runtime.ctx.weather.snapshot().is_some(),
            };
            let (_env, newly_triggered) = self.controller.runtime.ctx.events.publish_with_policy(
                quack_agent::QuackEvent::PresenceZoneChanged {
                    from: from.as_str().into(),
                    to: snap.zone.as_str().into(),
                    source: snap.last_source.map(String::from),
                    distance_m: snap.distance_m,
                    local_hour,
                    local_minute,
                    local_date,
                },
                &moment_policy,
                quack_agent::QuackEventBus::now_epoch_ms(),
            );
            if let Some(moment) = newly_triggered
                && moment.app == "weather"
            {
                let _ = self
                    .controller
                    .runtime
                    .ctx
                    .settings
                    .set_active_app("weather");
                self.last_active_app = "weather".into();
                self.last_app_open_seq = self.controller.runtime.ctx.settings.app_open_seq();
                screen.set_page("weather");
                self.sync_weather_ui(screen);
            }
        }
    }
}
