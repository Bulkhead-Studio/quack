// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Slint touchscreen callback wiring into `QuackRuntime` (`CallerPrincipal::TouchUi`).

use super::*;

impl QuackApplianceController {
    /// Handle tapping the primary action ("Play" / "Open") on a Ready background job card.
    /// For `sounds.create`, immediately plays the installed Sound Pack and dismisses the card.
    pub fn handle_job_action(&self, job_id: &str) {
        let Some(job) = self.runtime.ctx.jobs.get(job_id) else {
            return;
        };
        if job.kind == "sounds.create" {
            let target = job
                .result_ref
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.strip_prefix("sounds/").unwrap_or(s).to_string())
                .or_else(|| {
                    self.runtime
                        .ctx
                        .sounds_pipeline
                        .job_status(job_id)
                        .and_then(|rec| rec.pack_id.or(Some(rec.subject)))
                });
            if let Some(subject) = target
                && !subject.is_empty()
            {
                self.invoke_touch("sounds.play", json!({ "subject": subject }));
            }
            self.invoke_touch("jobs.dismiss", json!({ "job_id": job_id }));
        } else {
            if job.kind.starts_with("canvas") {
                self.invoke_touch("app.open", json!({ "app": "play" }));
            }
            self.invoke_touch("jobs.dismiss", json!({ "job_id": job_id }));
        }
    }

    /// Handle tapping Dismiss on a background job card (or `__clear_all__` for Clear all).
    /// Active/queued jobs call `jobs.cancel`; terminal (Ready/Failed/Cancelled) jobs call `jobs.dismiss`.
    pub fn handle_job_dismiss(&self, job_id: &str) {
        let trimmed = job_id.trim();
        if trimmed.is_empty() || trimmed == "__clear_all__" {
            self.invoke_touch("jobs.clear", json!({}));
            return;
        }
        let is_active = self
            .runtime
            .ctx
            .jobs
            .get(trimmed)
            .is_some_and(|j| j.status.is_active());
        if is_active {
            self.invoke_touch("jobs.cancel", json!({ "job_id": trimmed }));
        } else {
            self.invoke_touch("jobs.dismiss", json!({ "job_id": trimmed }));
        }
    }

    /// Handle tapping Retry on a failed background job card.
    pub fn handle_job_retry(&self, job_id: &str) {
        let trimmed = job_id.trim();
        let sound_rec = self.runtime.ctx.sounds_pipeline.job_status(trimmed);
        self.invoke_touch("jobs.dismiss", json!({ "job_id": trimmed }));
        if let Some(rec) = sound_rec {
            let mut args = serde_json::Map::new();
            args.insert("subject".into(), json!(rec.subject));
            if let Some(q) = rec.qualifier {
                args.insert("qualifier".into(), json!(q));
            }
            self.invoke_touch("sounds.create", serde_json::Value::Object(args));
        }
    }

    fn stop_media_from_screen(&self, screen: &impl Screen) {
        // Timer dismissal belongs to Core. A global media.stop would also close
        // the suspended activity and stop unrelated playback.
        if screen.get_state() != "ringing" {
            self.invoke_touch("media.stop", json!({}));
        }
    }

    /// Bind Slint touchscreen callbacks straight into `QuackRuntime` (`CallerPrincipal::TouchUi`)
    /// so touch, voice, `quackctl`, and MCP share ONE single governed Rust Tool Registry.
    pub fn wire_screen_callbacks(screen: &impl Screen, controller: Arc<QuackApplianceController>) {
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
                if app == "youtube"
                    && c.runtime.ctx.youtube.browse_category() != "Latest played"
                    && c.runtime.ctx.youtube.needs_default_browse()
                    && matches!(c.runtime.ctx.youtube.playback_state().status, YouTubeStatus::Idle | YouTubeStatus::Browsing)
                {
                    c.invoke_touch(
                        "youtube.search",
                        json!({
                            "query": "popular family music kids",
                            "category": "All",
                            "limit": quack_agent::youtube::DEFAULT_YOUTUBE_BROWSE_LIMIT,
                        }),
                    );
                }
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
            screen.on_sounds_category_selected(move |category| {
                c.set_sounds_category(&category);
                let q = c.sounds_library_query();
                let cat = q.category.as_deref().unwrap_or("all");
                c.runtime.ctx.events.record_screen_moment(
                    "sounds",
                    format!("Sounds Library filter: category={cat}"),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_sort_cycled(move || {
                c.cycle_sounds_sort();
                let q = c.sounds_library_query();
                c.runtime.ctx.events.record_screen_moment(
                    "sounds",
                    format!("Sounds Library sort: {}", q.sort.display_label()),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_source_cycled(move || {
                c.cycle_sounds_source();
                let q = c.sounds_library_query();
                c.runtime.ctx.events.record_screen_moment(
                    "sounds",
                    format!("Sounds Library origin: {}", q.source.display_label()),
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
            screen.on_job_action_clicked(move |job_id| {
                c.handle_job_action(&job_id);
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_job_retry_clicked(move |job_id| {
                c.handle_job_retry(&job_id);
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
            screen.on_wake_chime_toggled(move |enabled| {
                c.invoke_touch("settings.patch", json!({ "wake_chime": enabled }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_thinking_chime_toggled(move |enabled| {
                c.invoke_touch("settings.patch", json!({ "thinking_chime": enabled }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_conversation_end_chime_toggled(move |enabled| {
                c.invoke_touch("settings.patch", json!({ "conversation_end_chime": enabled }));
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
                c.trigger_voice_tool_undo();
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_close_receipt(move || c.clear_voice_tool_pill());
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
            screen.on_quack_timer_modified(move |id, action| {
                match action.as_str() {
                    "pause" => c.invoke_touch("timer.pause", json!({ "id": id })),
                    "resume" => c.invoke_touch("timer.resume", json!({ "id": id })),
                    "extend" => c.invoke_touch("timer.add_secs", json!({ "id": id, "delta_secs": 60 })),
                    _ => return,
                };
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_timer_created(move |minutes| {
                c.invoke_touch("timer.set", json!({ "duration_secs": minutes.clamp(1, 1440) * 60 }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_palette_selected(move |palette| {
                c.invoke_touch("settings.patch", json!({ "palette": palette }));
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
            screen.on_home_scene_undo(move |receipt| {
                let _ = c.touch_tx.send(TouchCommand::Scene(home::SceneCommand::Undo(receipt)));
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
                // The feature, Surprise me and grid all select installed packs. A stale
                // card must never turn a deleted pack into a request for a new take.
                if c.runtime.ctx.sounds.get_pack(&pack_id).is_none() {
                    return;
                }
                c.invoke_touch(
                    "sounds.play",
                    json!({ "subject": pack_id, "parent_surface": "sounds", "auto_create": false }),
                );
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
                c.invoke_touch("sounds.close", json!({}));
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
                c.handle_job_dismiss(&job_id);
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_stop_clicked(move |screen| c.stop_media_from_screen(screen));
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
                let action = match entity_id.split_once('.').map(|(domain, _)| domain) {
                    Some("light") => "on_brightness",
                    Some("cover") => "set_position",
                    Some("fan") => "set_percentage",
                    _ => return,
                };
                let value = level.clamp(0, 100).to_string();
                if let Some(payload) = build_home_device_command_payload(&entity_id, action, &value) {
                    c.invoke_touch("home.set", payload);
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
            screen.on_youtube_viewer_clicked(move || {
                c.invoke_touch("app.open", json!({ "app": "youtube" }));
                if c.runtime.ctx.youtube.browse_category() != "Latest played"
                    && c.runtime.ctx.youtube.needs_default_browse()
                    && matches!(
                        c.runtime.ctx.youtube.playback_state().status,
                        YouTubeStatus::Idle | YouTubeStatus::Browsing
                    )
                {
                    c.invoke_touch(
                        "youtube.search",
                        json!({
                            "query": "popular family music kids",
                            "category": "All",
                            "limit": quack_agent::youtube::DEFAULT_YOUTUBE_BROWSE_LIMIT,
                        }),
                    );
                }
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
                c.invoke_touch(
                    "youtube.control",
                    json!({
                        "action": "seek_delta",
                        "position_secs": i64::from(delta),
                    }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_seek_to(move |secs| {
                c.invoke_touch(
                    "youtube.control",
                    json!({ "action": "seek", "position_secs": secs.max(0) }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_next_video(move || {
                c.invoke_touch("youtube.control", json!({ "action": "next" }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_previous_video(move || {
                c.invoke_touch("youtube.control", json!({ "action": "previous" }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_toggle_autoplay(move || {
                c.invoke_touch("youtube.control", json!({ "action": "toggle_autoplay" }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_toggle_audio_only(move || {
                c.invoke_touch("youtube.control", json!({ "action": "audio_only" }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_toggle_captions(move || {
                c.invoke_touch("youtube.control", json!({ "action": "captions" }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_play_up_next(move || {
                c.invoke_touch("youtube.control", json!({ "action": "next" }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_cancel_autoplay(move || {
                c.invoke_touch("youtube.control", json!({ "action": "cancel_autoplay" }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_back_to_browse(move || {
                c.invoke_touch("youtube.control", json!({ "action": "browse" }));
                if c.runtime.ctx.youtube.browse_category() != "Latest played"
                    && c.runtime.ctx.youtube.needs_default_browse()
                {
                    c.invoke_touch(
                        "youtube.search",
                        json!({
                            "query": "popular family music kids",
                            "category": "All",
                            "limit": quack_agent::youtube::DEFAULT_YOUTUBE_BROWSE_LIMIT,
                        }),
                    );
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_category_changed(move |category| {
                // Latest played is local. The search operation commits its rows and category
                // together under the same stop-revision guard as the other browse tabs.
                let query = match category.as_str() {
                    "All" => "popular family music kids",
                    "Latest played" => "",
                    query => query,
                };
                c.invoke_touch("youtube.search", json!({
                    "query": query,
                    "category": category,
                    "limit": quack_agent::youtube::DEFAULT_YOUTUBE_BROWSE_LIMIT,
                }));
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
        screen.on_stop_clicked(move |screen| {
            let _ = tx.send(CoreEvent::Ui(UiEvent::Stop));
            c.stop_media_from_screen(screen);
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
        self.canvas
            .wire_callbacks(screen, Arc::clone(&self.controller));
        {
            let dismissed = Arc::clone(&self.startup_dismissed);
            screen.on_startup_dismissed(move || {
                dismissed.store(true, Ordering::Release);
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
            screen.on_quack_weather_back(move || {
                c.runtime.ctx.weather.clear_presented_snapshot();
                c.runtime.ctx.events.dismiss_moment();
                c.mark_ui_dirty();
            });
        }
        {
            let c = Arc::clone(&self.controller);
            screen.on_airplay_seek(move |ms| {
                let np = c.runtime.ctx.music.now_playing();
                let is_airplay_shadow = np.provider_kind
                    == Some(quack_agent::music::MusicProviderKind::AppleMusic)
                    && np.active_provider_id.as_deref() == Some("apple_music")
                    && (np.source_label == "AirPlay" || np.source_label.starts_with("AirPlay · "));
                if is_airplay_shadow {
                    return;
                }
                let airplay_audio_only = !(np.playing || np.paused)
                    && c.airplay_music
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(crate::airplay::NowPlaying::is_audio_session);
                if airplay_audio_only {
                    return;
                }
                c.invoke_touch(
                    "music.control",
                    json!({ "action": "seek", "position_ms": ms.max(0) }),
                );
            });
        }
        {
            let c = Arc::clone(&self.controller);
            screen.on_airplay_sleep_timer_selected(move |mins| {
                c.invoke_touch("music.sleep_timer", json!({ "sleep_mins": mins.max(0) }));
            });
        }
        {
            let c = Arc::clone(&self.controller);
            screen.on_airplay_transfer_room_selected(move |room| {
                if !room.trim().is_empty() {
                    c.invoke_touch("music.transfer", json!({ "target_room": room }));
                }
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
