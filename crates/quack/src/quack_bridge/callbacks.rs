// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Slint touchscreen callback wiring into `QuackRuntime` (`CallerPrincipal::TouchUi`).

use super::*;

impl QuackApplianceController {
    /// Bind Slint touchscreen callbacks straight into `QuackRuntime` (`CallerPrincipal::TouchUi`)
    /// so touch, voice, `quackctl`, and MCP share ONE single governed Rust Tool Registry.
    pub fn wire_screen_callbacks(screen: &impl Screen, controller: Arc<QuackApplianceController>) {
        {
            let c = Arc::clone(&controller);
            screen.on_character_visible_changed(move |visible| {
                c.invoke_touch("settings.patch", json!({ "character_visible": visible }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_presence_auto_sync_changed(move |enabled| {
                c.invoke_touch("settings.patch", json!({ "presence_auto_sync": enabled }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_character_depth_move(move |id, rank| {
                let settings = c.runtime.ctx.settings.get();
                let mut ids = c.runtime.ctx.characters.list(
                    &settings.active_character_id,
                    settings.character_visible,
                    &settings.disabled_characters,
                ).into_iter().map(|kit| kit.id).collect::<Vec<_>>();
                ids.sort();
                let roster = c.roster.lock().unwrap();
                let mut order = c.stage_depth_order(roster.as_ref(), &ids, &settings);
                if let Some(index) = order.iter().position(|member| member == &id) {
                    order.remove(index);
                    order.insert((rank.max(0) as usize).min(order.len()), id);
                    c.invoke_touch("settings.patch", json!({ "character_order": order }));
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_character_height_changed(move |id, cm| {
                c.invoke_touch("settings.patch", json!({ "character_heights_cm": [{ "id": id, "cm": cm }] }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_family_group_toggled(move |id, included| {
                c.invoke_touch(
                    "settings.patch",
                    json!({ "family_group_member": { "id": id, "included": included } }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_character_lead_selected(move |id| {
                c.invoke_touch("settings.patch", json!({ "lead_character_id": id }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_character_switch_requested(move |id| {
                c.invoke_touch("character.set", json!({ "id": id }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_character_enabled_toggled(move |id, enabled| {
                c.invoke_touch(
                    "character.set_enabled",
                    json!({ "id": id, "enabled": enabled }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_apps_layout_changed(move |layout| {
                c.invoke_touch("settings.patch", json!({ "launcher": layout }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_app_opened(move |app| {
                c.invoke_touch("app.open", json!({ "app": app }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_pin_toggled(move |pack_id| {
                let currently_pinned = c
                    .runtime()
                    .ctx
                    .sounds
                    .get_pack(&pack_id)
                    .is_some_and(|p| p.pinned);
                c.invoke_touch(
                    "sounds.pin",
                    json!({ "canonical_id": pack_id, "pinned": !currently_pinned }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_active_pin_toggled(move || {
                if let Some(sound) = c.runtime.ctx.sounds.active()
                    && let Some(pack) = c.runtime.ctx.sounds.get_pack(&sound.pack_id)
                {
                    c.invoke_touch("sounds.pin", json!({
                        "canonical_id": pack.id, "pinned": !pack.pinned
                    }));
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_focus_changed(move |mode| c.invoke_touch("focus.set", json!({ "mode": mode })));
        }
        {
            let c = Arc::clone(&controller);
            screen.on_calendar_glance_dismissed(move || {
                let note_id = c.active_glance_note_id.lock().unwrap().take();
                if let Some(id) = note_id {
                    match c.runtime.ctx.family_link.dismiss_note(&id) {
                        Ok(_) => c.mark_ui_dirty(),
                        Err(err) => log::warn!("quack: dismiss family note: {err}"),
                    }
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_orientation_mode_changed(move |mode| {
                c.invoke_touch("display.orientation_set", json!({ "mode": mode }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_rotation_lock_toggled(move || {
                let current_mode = c.runtime.ctx.settings.get().orientation_mode;
                let next = if current_mode == quack_agent::state::OrientationMode::Auto {
                    let stance = c.runtime.ctx.orientation_snapshot().active_stance;
                    if stance == "portrait" {
                        "portrait"
                    } else {
                        "landscape"
                    }
                } else {
                    "auto"
                };
                c.invoke_touch("display.orientation_set", json!({ "mode": next }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_again(move || {
                c.invoke_touch("sounds.replay", json!({}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_different(move || {
                c.invoke_touch("sounds.different", json!({}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_stop(move || c.invoke_touch("sounds.close", json!({"return_to_library": true})));
        }
        {
            let c = Arc::clone(&controller);
            screen.on_job_cancel_clicked(move |job_id| {
                c.invoke_touch("jobs.cancel", json!({ "job_id": job_id }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_settings_undo(move || {
                c.invoke_touch("settings.undo", json!({}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_wake_word_cycled(move || {
                c.cycle_wake_word();
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_word_toggled(move |id, enable| {
                c.toggle_wake_word(&id, enable);
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_sensitivity_selected(move |level| {
                c.invoke_touch("wake.set_sensitivity", json!({ "level": level }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_word_deleted(move |id| {
                c.invoke_touch("wake.delete", json!({ "id": id }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_record_new_clicked(move || {
                if let Some(enroll) = c.wake_enroll_controller() {
                    let langs = c.runtime.ctx.locale().spoken_languages;
                    enroll.open(langs, None, None);
                } else {
                    c.set_wake_toast("Microphone recorder unavailable in this mode", 3);
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_word_add_voice_clicked(move |id| {
                if let Some(enroll) = c.wake_enroll_controller() {
                    let target = c
                        .available_wake_models()
                        .into_iter()
                        .find(|m| m.id.eq_ignore_ascii_case(&id));
                    if let Some(model) = target {
                        let langs = c.runtime.ctx.locale().spoken_languages;
                        enroll.open_add_voice(langs, model.to_wake_meta());
                    }
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_enroll_preset_selected(move |idx| {
                if let Some(enroll) = c.wake_enroll_controller()
                    && idx >= 0
                {
                    enroll.select_preset(idx as usize);
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_enroll_custom_clicked(move || {
                if let Some(enroll) = c.wake_enroll_controller() {
                    enroll.select_custom(None, None);
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_enroll_start_clicked(move || {
                if let Some(enroll) = c.wake_enroll_controller() {
                    enroll.start_recording();
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_enroll_add_voice_clicked(move || {
                if let Some(enroll) = c.wake_enroll_controller() {
                    enroll.add_another_voice();
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_enroll_rerecord_clicked(move || {
                if let Some(enroll) = c.wake_enroll_controller() {
                    enroll.re_record();
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_enroll_save_clicked(move || {
                if let Some(enroll) = c.wake_enroll_controller() {
                    enroll.save();
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_enroll_cancel_clicked(move || {
                if let Some(enroll) = c.wake_enroll_controller() {
                    enroll.cancel();
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_voice_tool_undo(move || {
                c.invoke_touch("settings.undo", json!({}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_clock_face_changed(move |face| {
                c.invoke_touch("settings.patch", json!({ "clock_face": face }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_volume_changed(move |vol| {
                c.invoke_touch("settings.patch", json!({ "volume": vol.clamp(0, 100) }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_brightness_changed(move |b| {
                c.invoke_touch("settings.patch", json!({ "brightness": b.clamp(0, 100) }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_timer_cancel(move |id| {
                c.invoke_touch("timer.cancel", json!({ "id": id }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_home_tile_toggled(move |entity_id| {
                c.invoke_touch(
                    "home.set",
                    json!({ "entity_id": entity_id, "action": "toggle" }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_home_sheet_opened(move |entity_id| {
                *c.active_home_sheet.lock().unwrap() = Some(entity_id);
                c.mark_ui_dirty();
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_home_sheet_closed(move || {
                *c.active_home_sheet.lock().unwrap() = None;
                c.mark_ui_dirty();
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_home_device_command(move |entity_id, action, arg| {
                if let Some(payload) = build_home_device_command_payload(&entity_id, &action, &arg) {
                    c.invoke_touch("home.set", payload);
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_home_scene_clicked(move |scene_id| {
                c.invoke_touch("home.scene", json!({ "scene_id": scene_id }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_stop(move || {
                c.invoke_touch("youtube.control", json!({ "action": "stop" }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_pack_opened(move |pack_id| {
                c.invoke_touch("sounds.play", json!({ "subject": pack_id }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_clicked(move || {
                c.invoke_touch("app.open", json!({ "app": "sounds" }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_back(move || {
                c.invoke_touch("sounds.close", json!({"return_to_library": true}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_video_clicked(move |video_id| {
                c.invoke_touch("youtube.play", json!({ "video_id": video_id }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_job_dismiss_clicked(move |job_id| {
                c.invoke_touch("jobs.cancel", json!({ "job_id": job_id }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_stop_clicked(move || {
                c.invoke_touch("media.stop", json!({}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_home_room_selected(move || c.mark_ui_dirty());
        }
        {
            let c = Arc::clone(&controller);
            screen.on_home_retry(move || c.runtime.ctx.home_refresh.notify_one());
        }
        {
            let c = Arc::clone(&controller);
            screen.on_home_level_changed(move |entity_id, level| {
                let pct = level.clamp(0, 100);
                if entity_id.starts_with("light.") {
                    c.invoke_touch(
                        "home.set",
                        json!({
                            "entity_id": entity_id, "action": "on",
                            "brightness_pct": pct
                        }),
                    );
                } else if entity_id.starts_with("cover.") {
                    c.invoke_touch(
                        "home.set",
                        json!({
                            "entity_id": entity_id, "action": "set_position",
                            "position": pct
                        }),
                    );
                } else if entity_id.starts_with("fan.") {
                    if pct == 0 {
                        c.invoke_touch("home.set", json!({ "entity_id": entity_id, "action": "off" }));
                    } else {
                        c.invoke_touch(
                            "home.set",
                            json!({
                                "entity_id": entity_id, "action": "set_percentage",
                                "percentage": pct
                            }),
                        );
                    }
                }
            });
        }
        if let Some(entity_id) = controller.presence_config.guest_entity.clone() {
            let c = Arc::clone(&controller);
            screen.on_home_guest_changed(move |guest| {
                c.invoke_touch("home.set", json!({
                    "entity_id": entity_id, "action": if guest { "on" } else { "off" }
                }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_camera_allow_changed(move |allow| {
                if let Some(camera) = &c.camera
                    && !camera.set_allow_camera(allow)
                {
                    eprintln!("quack: camera privacy worker stopped");
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_link_clicked(move || {
                c.cancel_youtube_pairing();
                let yt = Arc::clone(&c.runtime.ctx.youtube);
                let dirty = c.ui_dirty.clone();
                let task = c.tokio_rt.spawn(async move {
                    let mut state = yt.start_pairing().await;
                    loop {
                        dirty.mark();
                        match state {
                            Ok(YouTubeLinkState::PendingCode { .. }) => {
                                tokio::time::sleep(Duration::from_secs(5)).await;
                                if !matches!(yt.link_state(), YouTubeLinkState::PendingCode { .. })
                                {
                                    break;
                                }
                                state = yt.poll_device_link().await;
                            }
                            Ok(_) => break,
                            Err(err) => {
                                eprintln!("quack: YouTube pairing: {err}");
                                break;
                            }
                        }
                    }
                });
                *c.youtube_pairing.lock().unwrap() = Some(task);
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_viewer_clicked(move || {
                // Slow WPE YouTube web viewer removed: keep focus on native playback & Cast/TV linking.
                c.cancel_youtube_pairing();
                c.mark_ui_dirty();
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_link_cancelled(move || {
                c.cancel_youtube_pairing();
                c.mark_ui_dirty();
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_back(move || {
                c.cancel_youtube_pairing();
                c.invoke_touch("youtube.control", json!({ "action": "stop" }));
                c.invoke_touch("app.open", json!({ "app": "clock" }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_toggle_play(move || {
                let action = match c.runtime.ctx.youtube.playback_state().status {
                    YouTubeStatus::Paused => "resume",
                    _ => "pause",
                };
                c.invoke_touch("youtube.control", json!({ "action": action }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_seek(move |delta| {
                let pos = c.runtime.ctx.youtube.playback_state().position_secs as i64;
                c.invoke_touch(
                    "youtube.control",
                    json!({
                        "action": "seek", "position_secs": (pos + i64::from(delta)).max(0)
                    }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_category_changed(move |category| {
                let query = if category == "All" { "" } else { &category };
                c.invoke_touch("youtube.open", json!({ "query": query }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_presence_open_setup(move || {
                c.mark_ui_dirty();
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_presence_setup_closed(move || {
                c.mark_ui_dirty();
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_presence_auto_wake_changed(move |enabled| {
                c.invoke_touch("settings.patch", json!({ "presence_auto_wake": enabled }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_presence_dark_sleep_changed(move |enabled| {
                c.invoke_touch("settings.patch", json!({ "presence_dark_sleep": enabled }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_presence_wave_gestures_changed(move |enabled| {
                c.invoke_touch("settings.patch", json!({ "presence_wave_gestures": enabled }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_presence_ultrasonic_changed(move |enabled| {
                c.invoke_touch("settings.patch", json!({ "presence_ultrasonic": enabled }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_presence_ultrasonic_pet_pause_changed(move |enabled| {
                c.invoke_touch(
                    "settings.patch",
                    json!({ "presence_ultrasonic_pet_pause": enabled }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_presence_empty_sleep_secs_changed(move |secs| {
                c.invoke_touch(
                    "settings.patch",
                    json!({ "presence_empty_sleep_secs": secs.clamp(30, 3600) }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_presence_glance_action_clicked(move || {
                if !c.runtime.ctx.timers.list().is_empty() {
                    c.invoke_touch("app.open", json!({ "app": "timers" }));
                } else {
                    c.invoke_touch("app.open", json!({ "app": "home" }));
                }
            });
        }
    }
}

impl QuackUiDriver {
    /// Binds all Project Quack Slint callbacks AFTER `Ui::new` (`ui.wire`), chaining
    /// `on_stop_clicked` so tapping Stop halts both active direct voice and active Sounds audio.
    pub fn wire_callbacks(&self, screen: &impl Screen) {
        screen.set_quack_character_managed(true);
        QuackApplianceController::wire_screen_callbacks(screen, Arc::clone(&self.controller));
        let c = Arc::clone(&self.controller);
        screen.on_camera_action(move |action, slot, name| {
            use quack_agent::cameras::{CameraAudioMode, CameraError, CameraLayout};
            let mut state = c.runtime.ctx.cameras.lock().unwrap();
            let id = state.active_slots().nth(slot.max(0) as usize).map(|cam| cam.id.clone());
            let result = match action.as_str() {
                "back" => { state.back(); Ok(()) }
                "layout" => CameraLayout::try_from(slot as u8).and_then(|layout| state.set_layout(layout)),
                "select" => state.select_slot(slot as usize, &name),
                "focus" => id.ok_or(CameraError::NotVisible).and_then(|id| state.show(&id, None)),
                "solo" => id.ok_or(CameraError::NotVisible).and_then(|id| {
                    let mode = if state.is_unmuted(&id) { CameraAudioMode::Mute } else { CameraAudioMode::Solo };
                    state.set_audio(Some(&id), mode)
                }),
                "mix" => id.ok_or(CameraError::NotVisible).and_then(|id| state.toggle_mix(&id)),
                "retry" | "touch" => {
                    if let Some(id) = id {
                        c.camera_touch.lock().unwrap().insert(id, action == "retry");
                    }
                    Ok(())
                }
                "monitor" => { state.set_constant_monitor(slot != 0); Ok(()) }
                "preset_open" => state.open_preset(&name),
                "preset_pin" => state.pin_current_view(None).map(|_| ()),
                "preset_delete" => state.delete_preset(&name),
                "refresh" => {
                    drop(state);
                    let agg = c.runtime.ctx.camera_aggregator.read().unwrap().clone();
                    if let Some(agg) = agg {
                        let ctx = Arc::clone(&c.runtime.ctx);
                        let dirty = c.ui_dirty.clone();
                        c.tokio_rt.spawn(async move {
                            let (merged, health) = agg.refresh_all().await;
                            ctx.cameras.lock().unwrap().replace_catalog(merged, health);
                            dirty.mark();
                        });
                    }
                    return;
                }
                _ => return,
            };
            if let Err(err) = result {
                log::debug!("camera wall action: {err}");
            }
        });
        let c = Arc::clone(&self.controller);
        let tx = self.core_tx.clone();
        screen.on_stop_clicked(move || {
            let _ = tx.send(CoreEvent::Ui(UiEvent::Stop));
            c.invoke_touch("media.stop", json!({}));
        });
        screensaver_ui::wire_screensaver_callbacks(
            screen,
            Arc::clone(&self.controller),
            self.screensaver.worker_tx(),
            self.screensaver.qr_stop_flag(),
            self.screensaver.style_dirty_flag(),
            self.screensaver.manual_scrub_flag(),
            self.screensaver.undo_toast_flag(),
        );
        crate::companion_ui::CompanionUiState::wire_callbacks(&self.companion, screen);
        canvas_ui::CanvasUiState::wire_callbacks(screen, Arc::clone(&self.controller));
        {
            let dismissed = Arc::clone(&self.startup_dismissed);
            screen.on_startup_dismissed(move || {
                dismissed.store(true, Ordering::Release);
            });
        }
        {
            let c = Arc::clone(&self.controller);
            let tx = self.core_tx.clone();
            let ringing_fn = std::rc::Rc::clone(&self.presence_ui_ringing);
            screen.on_quack_presence_glance_action_clicked(move || {
                let ringing = ringing_fn.borrow().as_ref().is_some_and(|f| f());
                if ringing {
                    let _ = tx.send(CoreEvent::Ui(UiEvent::Stop));
                } else if !c.runtime.ctx.timers.list().is_empty() {
                    c.invoke_touch("app.open", json!({ "app": "timers" }));
                } else {
                    c.invoke_touch("app.open", json!({ "app": "home" }));
                }
            });
        }
        {
            let c = Arc::clone(&self.controller);
            screen.on_quack_weather_engaged(move || {
                c.runtime.ctx.events.engage_moment();
                c.mark_ui_dirty();
            });
        }
        {
            let c = Arc::clone(&self.controller);
            let s = screen.clone_handle();
            screen.on_quack_weather_back(move || {
                c.runtime.ctx.weather.clear_presented_snapshot();
                c.runtime.ctx.events.dismiss_moment();
                c.invoke_touch("app.open", json!({ "app": "clock" }));
                s.set_page("home");
                c.mark_ui_dirty();
            });
        }
    }

    /// Apply manual brightness to the backlight in the same callback as the drag.
    pub fn wire_brightness<S: Screen + 'static>(&self, ui: &std::rc::Rc<crate::ui::screen::Ui<S>>) {
        let weak = std::rc::Rc::downgrade(ui);
        let controller = Arc::clone(&self.controller);
        ui.screen.on_quack_brightness_changed(move |percent| {
            let percent = percent.clamp(5, 100) as u8;
            if let Some(ui) = weak.upgrade() {
                ui.set_brightness_immediate(percent);
            }
            controller.invoke_touch("settings.patch", json!({"brightness": percent}));
        });
        {
            let weak = std::rc::Rc::downgrade(ui);
            *self.presence_ui_wake.borrow_mut() = Some(Box::new(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.wake_presence();
                }
            }));
        }
        {
            let weak = std::rc::Rc::downgrade(ui);
            *self.presence_ui_sleep.borrow_mut() = Some(Box::new(move |reason: &str| {
                if let Some(ui) = weak.upgrade() {
                    ui.screen_off_presence(reason);
                }
            }));
        }
        {
            let weak = std::rc::Rc::downgrade(ui);
            *self.presence_ui_ringing.borrow_mut() = Some(Box::new(move || {
                weak.upgrade().is_some_and(|ui| ui.is_ringing())
            }));
        }
        {
            let weak = std::rc::Rc::downgrade(ui);
            *self.presence_ui_screen_off.borrow_mut() = Some(Box::new(move || {
                weak.upgrade()
                    .map_or_else(crate::ui::backlight::screen_off, |ui| ui.is_screen_off())
            }));
        }
        {
            let weak = std::rc::Rc::downgrade(ui);
            *self.presence_ui_snooze.borrow_mut() = Some(Box::new(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.snooze_or_stop_ringing();
                }
            }));
        }
    }
}
