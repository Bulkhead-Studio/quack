// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Auto-presence engine polling, HA presence sync, and multi-character family stage choreography.

use super::*;

impl QuackApplianceController {
    pub(super) fn stage_role(&self, roster: Option<&PresenceRoster>, id: &str) -> presence::MemberRole {
        roster.and_then(|roster| roster.installed_member(id))
            .map_or_else(|| self.presence_config.role_for_kit(id), |member| member.role)
    }

    pub(super) fn stage_height(
        &self,
        roster: Option<&PresenceRoster>,
        settings: &DeviceSettings,
        id: &str,
        role: presence::MemberRole,
    ) -> f32 {
        let profile = quack_agent::character::height_profile(role.as_str()).unwrap();
        settings.character_heights_cm.get(id).map(|&cm| f32::from(cm))
            .or_else(|| roster.and_then(|roster| roster.configured_member_height_cm(id)))
            .or_else(|| self.presence_config.height_cm_for(id))
            .or_else(|| roster.and_then(|roster| roster.kit_height_cm(id)))
            .unwrap_or(f32::from(profile.default_cm))
            .clamp(f32::from(profile.min_cm), f32::from(profile.max_cm))
    }

    pub(super) fn stage_depth_order(
        &self,
        roster: Option<&PresenceRoster>,
        ids: &[String],
        settings: &DeviceSettings,
    ) -> Vec<String> {
        let order = if settings.character_order.is_empty() {
            &self.presence_config.order
        } else {
            &settings.character_order
        };
        let heights = ids.iter().map(|id| {
            let role = self.stage_role(roster, id);
            (id.clone(), self.stage_height(roster, settings, id, role))
        }).collect();
        presence::effective_depth_order(ids, |id| self.stage_role(roster, id), &heights, order)
    }
}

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
            media_playing: self.quack_music_active,
            mic_muted: settings.muted,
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
                PresenceAction::SetApproachUi { .. } => {
                    names.push("set_approach_ui");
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
                    let _ = self.core_tx.send(CoreEvent::Ui(UiEvent::Stop));
                }
                PresenceAction::ToggleMediaPause => {
                    names.push("toggle_media_pause");
                    if self.quack_music_active {
                        self.controller
                            .invoke_touch("music.control", json!({ "action": "toggle" }));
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
        let distance_m = snap.distance_m.or(self.qa_distance_override);
        let (glance_label, glance_action) = if snap.approach_ui {
            let timers = self.controller.runtime.ctx.timers.list();
            if ctx.ringing {
                ("Timer ringing".to_string(), "Stop".to_string())
            } else if let Some(first) = timers.first() {
                let label = if timers.len() == 1 {
                    format!("{} · {}", first.label, fmt_mmss(first.remaining_secs()))
                } else {
                    format!(
                        "{} timers · {} left",
                        timers.len(),
                        fmt_mmss(first.remaining_secs())
                    )
                };
                (label, "Timers".to_string())
            } else if self.quack_music_active {
                let np = self.controller.runtime.ctx.music.now_playing();
                let label = if np.artist.is_empty() {
                    np.title
                } else {
                    format!("{} · {}", np.title, np.artist)
                };
                (label, "Home".to_string())
            } else {
                let label = match distance_m {
                    Some(d) => format!("Near · {d:.1} m"),
                    None => "Near".to_string(),
                };
                (label, "Home".to_string())
            }
        } else {
            (String::new(), String::new())
        };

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
            glance_label,
            glance_action,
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
        if let Some((seq, raw)) = crate::ui::light::proximity_raw()
            && seq != self.last_prox_seq
        {
            self.last_prox_seq = seq;
            actions.extend(
                self.auto_presence
                    .feed(PresenceSignal::Vcnl4200Raw(raw), &policy, ctx),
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
                screen.set_page("weather");
                self.sync_weather_ui(screen);
            }
        }
    }

    pub(super) fn project_gathering(&mut self, screen: &impl Screen) {
        let settings = self.controller.runtime.ctx.settings.get();
        let config = &self.controller.presence_config;
        let roster = self.controller.roster.lock().unwrap().clone();
        let mood = match settings.focus_mode {
            FocusMode::Sleep => StageMood::Sleep,
            FocusMode::DoNotDisturb => StageMood::Dnd,
            FocusMode::Off => match self.last_state {
                character::State::Listening | character::State::Thinking | character::State::Speaking => StageMood::Voice,
                _ if screen.stage_music_playing() => StageMood::Music,
                _ => StageMood::Idle,
            },
        };
        self.stage_mood = mood;

        let Some(loader) = self.gathering_loader.as_mut() else {
            return;
        };
        let max_members = config.effective_max_members();
        let mut members = roster
            .as_ref()
            .filter(|_| settings.character_visible)
            .map(|roster| {
                let mut selected = roster.gathering_with_options(
                    settings.presence_auto_sync,
                    &settings.custom_family_group,
                    &settings.disabled_characters,
                    max_members,
                );
                // The classic single character handles live voice poses and
                // conversation animations when there is no gathering.
                if selected.is_empty() && mood != StageMood::Voice {
                    selected.extend(roster.installed_member(&settings.active_character_id).cloned());
                }
                if selected.len() == 1 && mood == StageMood::Voice {
                    selected.clear();
                }
                selected
            })
            .unwrap_or_default();
        let order = if settings.character_order.is_empty() { &config.order } else { &settings.character_order };
        let heights: HashMap<_, _> = members.iter().map(|member| {
            (member.slug.clone(), self.controller.stage_height(roster.as_ref(), &settings, &member.slug, member.role))
        }).collect();
        presence::sort_back_to_front(&mut members, order, &heights);
        let pose = mood.pose_state();
        loader.request_with_state(&members, pose, max_members);
        if !loader.all_ready_state(&members, pose, max_members) {
            return;
        }
        members.retain(|member| loader.peek_state(member, pose).is_some());
        let size = screen.window().size();
        let portrait = size.width > 0 && size.height > 0 && size.width < size.height;
        let slots = presence::layout_members_with_heights_in(
            &members,
            portrait,
            pose,
            |member| loader.peek_state(member, pose).map(|sprite| sprite.aspect()),
            |member| heights.get(&member.slug).copied(),
            |member| roster.as_ref().map_or(1.0, |roster| roster.kit_sleep_scale(&member.slug)),
        );
        let mut next = members
            .iter()
            .zip(slots)
            .filter_map(|(member, slot)| {
                let sprite = loader.peek_state(member, pose)?;
                Some(crate::ui::FamilySpriteView {
                    id: member.slug.clone(),
                    name: member.name.clone(),
                    image: sprite.image.clone(),
                    slot,
                    leaving: false,
                })
            })
            .collect::<Vec<_>>();

        if settings.character_visible && matches!(mood, StageMood::Idle | StageMood::Music) {
            let exiting_now = self
                .family_sprites
                .iter()
                .any(|prior| !prior.leaving && !next.iter().any(|sprite| sprite.id == prior.id));
            if exiting_now {
                self.gathering_exit = Some(Instant::now() + Duration::from_millis(320));
            }
            if self
                .gathering_exit
                .is_some_and(|until| Instant::now() < until)
            {
                for prior in &self.family_sprites {
                    if !next.iter().any(|sprite| sprite.id == prior.id) {
                        next.push(crate::ui::FamilySpriteView {
                            leaving: true,
                            ..prior.clone()
                        });
                    }
                }
            }
        }
        if self.stage_pose != pose || self.family_sprites
            .iter()
            .map(|sprite| (&sprite.id, sprite.slot, sprite.leaving))
            .ne(next
                .iter()
                .map(|sprite| (&sprite.id, sprite.slot, sprite.leaving)))
        {
            screen.set_family_stage(&next);
            #[cfg(all(feature = "qa", target_os = "linux", feature = "gpu"))]
            {
                // Record the KMS serial at projection time, before rendering
                // can submit a frame with the newly decoded character.
                use i_slint_backend_linuxkms::quack_qa_frame_cpu as kms;
                self.qa.kms_stage_projection = if let [member] = members.as_slice() {
                    loader.peek_state(member, pose).map(|sprite| {
                        let before_frame = kms::snapshot().submitted_frames;
                        kms::arm_submission_probe();
                        QaKmsStageProjection {
                            id: member.slug.clone(),
                            before_frame,
                            published_at: Instant::now(),
                            decode: sprite.decode_timing,
                        }
                    })
                } else {
                    None
                };
            }
            self.family_sprites = next;
            self.stage_motion_revision = None;
        }
        self.stage_pose = pose;
        self.stage_members = members;
    }

    pub(super) fn poll_stage_motion(&mut self, screen: &impl Screen) {
        let tapped = screen.take_stage_tap();
        let Some(director) = self.stage_director.as_mut() else {
            return;
        };
        let settings = self.controller.runtime.ctx.settings.get();
        if screen.get_page() != "home" || screen.get_control_open() || !settings.character_visible {
            if self.stage_visible {
                self.stage_visible = false;
                director.clear();
                screen.update_family_motion(&[]);
                self.stage_motion_revision = None;
            }
            return;
        }
        self.stage_visible = true;
        let now = Instant::now();
        let speaker = if self.last_state == character::State::Speaking {
            self.stage_members.iter()
                .find(|member| member.slug == settings.active_character_id)
                .or_else(|| self.stage_members.first())
                .map(|member| member.slug.as_str())
        } else {
            None
        };
        director.set_voice_state(self.last_state);
        director.set_rig_audio_rms(screen.wave_rms());
        director.sync(now, self.stage_mood, &self.stage_members, speaker);
        if let Some(id) = tapped {
            director.tap_member_now(now, &id);
        }
        director.poll(now);
        let revision = director.motion_revision();
        if self.stage_motion_revision == Some(revision) {
            return;
        }
        let sprites = self.stage_members.iter().enumerate().map(|(index, member)| {
            let clip = director.member_motion_image(&member.slug).cloned();
            (member.slug.clone(), director.member_motion(now, member, index), clip)
        }).collect::<Vec<_>>();
        screen.update_family_motion(&sprites);
        self.stage_motion_revision = Some(revision);
    }
}
