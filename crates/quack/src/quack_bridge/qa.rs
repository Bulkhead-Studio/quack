// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Silent `0 dB` QA driver lease, snapshots, action execution, path validation, and waiters.

use super::*;

#[cfg(feature = "qa")]
use crate::quack_qa::ScriptedVoice;

#[cfg(feature = "qa")]
type QaVoiceStartAck = tokio::sync::oneshot::Receiver<Result<(), String>>;

impl QuackUiDriver {
    #[cfg(feature = "qa")]
    pub fn qa_snapshot(&self, screen: &impl Screen) -> Value {
        let mut value = screen.qa_snapshot();
        #[cfg(all(target_os = "linux", feature = "gpu"))]
        {
            let stats = i_slint_backend_linuxkms::quack_qa_frame_cpu::snapshot();
            value["kms_submitted_frames"] = json!(stats.submitted_frames);
            value["kms_submitted_rotation"] = json!(stats.submitted_rotation);
        }
        if self.controller.qa_home_fixture.is_some() {
            let roster = self.controller.roster.lock().unwrap();
            value["fixture_atlas_home"] = json!(roster.as_ref()
                .and_then(|roster| roster.entries.iter().find(|entry| entry.entity_id == "person.atlas"))
                .map(|entry| entry.home));
        }
        value["sound_playing"] = json!(self.is_sound_playing());
        value["silent_lease_active"] = json!(self.qa.lease.as_ref().is_some_and(|l| !l.audible));
        value["audio_tap"] = serde_json::to_value(self.player.tap_snapshot()).unwrap_or_else(|_| json!({}));
        value["camera_wall_open"] = json!(self.camera_wall_open);
        {
            let cam_state = self.controller.runtime.ctx.cameras.lock().unwrap();
            value["camera_statuses"] = json!(
                cam_state
                    .cameras()
                    .map(|cam| json!({
                        "id": cam.id,
                        "name": cam.name,
                        "status": cam_state.status(&cam.id).as_str(),
                    }))
                    .collect::<Vec<_>>()
            );
        }
        value["music_active"] = json!(self.quack_music_active);
        value["ha_configured"] = json!(self.controller.runtime.home_configured());
        value["sounds_packs_count"] = json!(self.controller.runtime.ctx.sounds.list_packs().len());
        value["sounds_take_id"] = json!(self.controller.runtime.ctx.sounds.active().map(|s| s.take_id));
        value["spoken_languages"] = json!(self.controller.runtime.ctx.locale().spoken_languages);
        value["companion_port"] = json!(self.controller.companion_port().unwrap_or(0));
        if value["silent_lease_active"] == true && value["screensaver_qr_ready"] == true {
            value["screensaver_qr_fixture_url"] = json!(
                self.controller.runtime.ctx.screensaver.qr_fixture_url()
            );
        }
        let frame = self.controller.runtime.ctx.canvas.snapshot();
        value["canvas_round_id"] = json!(frame.round_id);
        value["canvas_round_index"] = json!(frame.round_index);
        value["canvas_session_id"] = json!(frame.session_id);
        let (started, unavailable, art) = self.canvas.game_audio_stats();
        value["canvas_game_completed"] = json!(frame.completed);
        value["canvas_game_ready"] =
            json!(self.controller.runtime.ctx.canvas.game_revision().is_some());
        value["canvas_last_card"] = json!(frame.latest_ui_state["index"].as_u64());
        value["canvas_clue_starts"] = json!(started);
        value["canvas_clue_unavailable"] = json!(unavailable);
        value["canvas_face_assets"] = json!(art);
        value["canvas_wpe_active"] = json!(self.canvas.wpe_active());
        value["voice_inbox_pending"] = json!(self.controller.runtime.ctx.voice_inbox.pending_count());
        let p_snap = self.auto_presence.snapshot();
        value["screen_off"] = json!(self.is_presence_screen_off());
        value["presence_dim_peek"] = json!(p_snap.dim_peek_active);
        value["presence_vcnl_active"] = json!(p_snap.vcnl_active);
        value["presence_ultrasonic_active"] = json!(p_snap.ultrasonic_active);
        value["presence_dark_room"] = json!(p_snap.dark_room);
        value["presence_distance_m"] = json!(p_snap.distance_m.or(self.qa_distance_override));
        value["accent"] = json!(self.controller.runtime.ctx.settings.get().accent.as_str());
        let ev_snap = self.controller.runtime.ctx.events.snapshot();
        value["ambient_moment"] = json!(ev_snap.active_moment);
        value["events_total"] = json!(ev_snap.total_published);
        value["last_morning_weather_date"] = json!(ev_snap.last_morning_weather_date);
        value
    }

    #[cfg(feature = "qa")]
    pub(super) fn ensure_silent_qa_lease(&mut self, ttl_secs: u64) {
        let ttl = Duration::from_secs(ttl_secs.clamp(10, 600));
        if let Some(lease) = &mut self.qa.lease {
            lease.expires_at = lease.expires_at.max(Instant::now() + ttl);
            if lease.audible || !self.player.tap_snapshot().silent_gate_active {
                lease.audible = false;
                crate::signals::WAKE.store(true, Ordering::Relaxed);
                let seq = {
                    let mut guard = self.controller.qa_silence_lock();
                    *guard += 1;
                    self.player.set_silent_tap(true, 48_000 * 30);
                    *guard
                };
                let _ = self.core_tx.send(CoreEvent::QaSilence {
                    mute: true,
                    tap_frames: 48_000 * 30,
                    seq,
                });
            }
            return;
        }
        let saved = self.controller.runtime.ctx.settings.get();
        crate::signals::WAKE.store(true, Ordering::Relaxed);
        let seq = {
            let mut guard = self.controller.qa_silence_lock();
            *guard += 1;
            self.player.set_silent_tap(true, 48_000 * 30);
            *guard
        };
        let _ = self.core_tx.send(CoreEvent::QaSilence {
            mute: true,
            tap_frames: 48_000 * 30,
            seq,
        });
        self.qa.lease = Some(QaLeaseState {
            audible: false,
            expires_at: Instant::now() + ttl,
            saved_settings: saved,
        });
    }

    #[cfg(feature = "qa")]
    pub(super) fn invoke_qa_restore(&self, tool: &str, args: Value) {
        let res = self
            .controller
            .invoke_sync(CallerPrincipal::MaintainerCli, tool, args);
        if !res.ok {
            log::warn!("qa.lease release {tool} failed: {}", res.output);
        }
    }

    #[cfg(feature = "qa")]
    pub(super) fn release_qa_lease(
        &mut self,
        screen: &impl Screen,
        reply: Option<tokio::sync::oneshot::Sender<Result<Value, String>>>,
    ) {
        let Some(lease) = self.qa.lease.take() else {
            if let Some(reply) = reply {
                let _ = reply.send(Ok(json!({ "released": false, "active": false })));
            }
            return;
        };
        #[cfg(all(target_os = "linux", feature = "gpu"))]
        i_slint_backend_linuxkms::quack_qa_frame_cpu::end_sample();
        // A disconnected client can leave a partially recorded filmstrip.
        self.qa.recording = None;
        self.qa.refs = Default::default();
        self.qa.elements = Vec::new();
        self.qa.youtube_frame = None;
        self.stop_qa_external_media();
        if let Some(voice) = self.qa.voice.take() {
            voice.push(VoiceEvent::TurnComplete);
        }
        if let Err(err) = self.core_tx.send(CoreEvent::Ui(UiEvent::Stop)) {
            log::warn!("qa.lease release UiEvent::Stop send failed: {err}");
        }
        let _ = self.core_tx.send(CoreEvent::QaMirror(None));
        self.invoke_qa_restore("media.stop", json!({}));
        self.invoke_qa_restore("canvas.close", json!({}));
        self.invoke_qa_restore("screensaver.stop", json!({}));
        self.controller.runtime().ctx.screensaver.stop_qr_link_session();
        screen.set_companion_open(false);
        screen.set_quack_presence_setup_open(false);
        self.startup_welcome = None;
        screen.set_startup_welcome(-1.0, 0.0);
        self.presence_ringing_override = None;
        self.qa_distance_override = None;
        {
            let settings = self.controller.runtime.ctx.settings.get();
            let policy = PresencePolicy::from_settings(&settings);
            let ctx = self.presence_context(&settings, self.last_phase);
            let mut emitted = self
                .auto_presence
                .feed(PresenceSignal::QaOverride(None), &policy, ctx);
            emitted.extend(
                self.auto_presence
                    .feed(PresenceSignal::UserActivity, &policy, ctx),
            );
            let _ = self.apply_presence_actions(screen, emitted);
            if let Some(f) = self.presence_ui_wake.borrow().as_ref() {
                f();
            } else {
                crate::ui::backlight::set_screen_off(false);
            }
            let ctx_after = self.presence_context(&settings, self.last_phase);
            self.sync_presence_ui(screen, &settings, ctx_after);
        }
        self.companion.lock().unwrap().clear_qr_pairing();
        if std::mem::take(&mut self.qa.mic_overridden) {
            screen.set_mic_off(false, &self.qa_mic_off_line());
        }
        if std::mem::take(&mut self.qa.date_overridden) {
            if let Some(date) = self.qa_current_date_line() {
                screen.set_date(&date);
            } else {
                screen.set_clock("");
            }
        }
        self.prepare_sound();
        screen.clear_sounds_fullbleed();
        // Drain any in-flight touch slider writes before restoring saved settings so
        // queued drags cannot overwrite the restored volume or brightness afterwards.
        self.controller.flush_touch_queue();
        let s = &lease.saved_settings;
        self.invoke_qa_restore(
            "settings.patch",
            json!({
                "focus_mode": s.focus_mode.as_str(),
                "clock_face": s.clock_face,
                "accent": s.accent.as_str(),
                "launcher": s.launcher,
                "volume": s.volume,
                "muted": s.muted,
                "brightness": s.brightness,
                "screensaver_enabled": s.screensaver_enabled,
                "screensaver_idle_seconds": s.screensaver_idle_seconds,
                "screensaver_slide_seconds": s.screensaver_slide_seconds,
                "screensaver_style": s.screensaver_style,
                "screensaver_album_mix": s.screensaver_album_mix,
                "screensaver_show_clock": s.screensaver_show_clock,
                "screensaver_show_caption": s.screensaver_show_caption,
                "screensaver_on_this_day": s.screensaver_on_this_day,
                "presence_auto_wake": s.presence_auto_wake,
                "presence_dark_sleep": s.presence_dark_sleep,
                "presence_wave_gestures": s.presence_wave_gestures,
                "presence_ultrasonic": s.presence_ultrasonic,
                "presence_ultrasonic_pet_pause": s.presence_ultrasonic_pet_pause,
                "presence_empty_sleep_secs": s.presence_empty_sleep_secs,
                "morning_weather_enabled": s.morning_weather_enabled,
                "wake_chime": s.wake_chime,
                "thinking_chime": s.thinking_chime,
                "conversation_end_chime": s.conversation_end_chime,
            }),
        );
        self.invoke_qa_restore(
            "display.orientation_set",
            json!({ "mode": s.orientation_mode.as_str() }),
        );
        self.invoke_qa_restore("app.open", json!({ "app": s.active_app }));
        let seq = self.controller.bump_qa_silence_seq();
        if let Err(err) = self.core_tx.send(CoreEvent::QaSilence {
            mute: false,
            tap_frames: 0,
            seq,
        }) {
            log::warn!("qa.lease release QaSilence send failed: {err}");
        }
        self.controller.mark_ui_dirty();
        let player = self.player.clone();
        self.controller.tokio_handle().spawn_blocking(move || {
            // Core frees the tap before unmuting. Give it a bounded chance to
            // finish so glibc can return freed capture/audio pages together.
            let deadline = Instant::now() + Duration::from_millis(500);
            while player.is_silent_tap() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            crate::ui::screen::give_back_memory();
            if let Some(reply) = reply {
                let _ = reply.send(Ok(json!({ "released": true, "active": false })));
            }
        });
    }

    #[cfg(feature = "qa")]
    pub(super) fn poll_qa(&mut self, screen: &impl Screen) {
        // 1. Lease watchdog: auto-restore & silence-purge if test client disconnected.
        if self
            .qa
            .lease
            .as_ref()
            .is_some_and(|l| Instant::now() >= l.expires_at)
        {
            log::warn!("qa.lease expired: restoring pre-QA state and releasing silence gate");
            self.release_qa_lease(screen, None);
        }

        if self.qa.youtube_audio_stop_revision.is_some_and(|revision| {
            revision != self.controller.runtime.ctx.youtube.stop_revision()
        }) {
            self.stop_qa_external_media();
        }

        // 2. Step active non-blocking frame-paced Slint gesture (1 step per 20 ms tick).
        if let Some(mut gesture) = self.qa.active_gesture.take() {
            let finished = gesture.step_if_due(screen.window());
            if finished {
                self.qa.last_touch = Some(crate::quack_qa::TouchMark {
                    start: gesture.start,
                    end: gesture.end,
                });
                if let Some(reply) = gesture.reply.take() {
                    let _ = reply.send(Ok(json!({
                        "ok": true,
                        "dispatch": "slint",
                        "action": gesture.action,
                        "start": gesture.start,
                        "end": gesture.end,
                        "snapshot": self.qa_snapshot(screen),
                    })));
                }
            } else {
                self.qa.active_gesture = Some(gesture);
            }
        }

        // 2b. Record page/state transitions into the millisecond QA timeline.
        let cur_page = screen.get_page();
        let cur_state = screen.get_state();
        if cur_page != self.qa.last_timeline_page || cur_state != self.qa.last_timeline_state {
            self.qa.timeline.push(
                "ui_transition",
                json!({
                    "from_page": self.qa.last_timeline_page,
                    "to_page": cur_page,
                    "from_state": self.qa.last_timeline_state,
                    "to_state": cur_state,
                }),
            );
            self.qa.last_timeline_page = cur_page;
            self.qa.last_timeline_state = cur_state;
        }

        // 3. Sample active filmstrip / A/V recording without encoding on the UI thread.
        if let Some(rec) = &mut self.qa.recording
            && rec.frames.len() < rec.max_frames
            && rec.last_capture.elapsed() >= rec.interval
        {
            rec.last_capture = Instant::now();
            if let Ok(buffer) = screen.window().take_snapshot() {
                let snap = screen.qa_snapshot();
                let sounds_fullbleed = snap["sounds_fullbleed"].as_bool().unwrap_or(false);
                let home_on_states = snap["home_tiles"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|t| Some((t["id"].as_str()?.to_string(), t["on"].as_bool()?)))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                rec.frames.push(crate::quack_qa::RecordedFrame {
                    elapsed_ms: rec.started.elapsed().as_millis() as u64,
                    ui_tick_ms: self.qa.last_ui_tick_ms,
                    page: screen.get_page(),
                    state: screen.get_state(),
                    rms_dbfs: self.player.output_level().rms_dbfs,
                    sounds_fullbleed,
                    home_on_states,
                    buffer: if rec.native_res {
                        buffer
                    } else {
                        crate::quack_qa::recording_thumbnail(buffer)
                    },
                });
            }
        }

        // 4. Evaluate non-blocking `qa.wait_for` waiters.
        if !self.qa.waiters.is_empty() {
            let snap = self.qa_snapshot(screen);
            let settled = !screen.window().has_active_animations()
                && self.qa.active_gesture.is_none()
                && screen.is_transitions_settled();
            let now = Instant::now();
            let mut remaining = Vec::with_capacity(self.qa.waiters.len());
            for waiter in self.qa.waiters.drain(..) {
                if waiter.reply.is_closed() {
                    continue;
                }
                if waiter.matches(&snap, settled) {
                    let _ = waiter.reply.send(Ok(json!({
                        "matched": true,
                        "elapsed_ms": waiter.started.elapsed().as_millis() as u64,
                        "snapshot": snap,
                    })));
                } else if now >= waiter.deadline {
                    let _ = waiter.reply.send(Err(format!(
                        "qa.wait_for timed out after {} ms; last snapshot: {}",
                        waiter.started.elapsed().as_millis(),
                        snap
                    )));
                } else {
                    remaining.push(waiter);
                }
            }
            self.qa.waiters = remaining;
        }

        // 5. Drain incoming loopback QA tool requests.
        loop {
            let next_req = self.controller.qa_rx.lock().unwrap().try_recv();
            let Ok(request) = next_req else { break };
            if request.reply.is_closed() {
                continue;
            }
            self.handle_qa_request(screen, request);
        }
    }

    #[cfg(feature = "qa")]
    pub(super) fn handle_qa_request(&mut self, screen: &impl Screen, request: crate::quack_qa::Request) {
        let crate::quack_qa::Request { name, args, reply } = request;
        match name.as_str() {
            "qa.tools_list" => {
                let _ = reply.send(Ok(crate::quack_qa::qa_tool_descriptors()));
            }
            "qa.snapshot" => {
                let _ = reply.send(Ok(self.qa_snapshot(screen)));
            }
            "qa.timeline" => {
                let action = args["action"].as_str().unwrap_or("read");
                match action {
                    "read" => {
                        let events = self.qa.timeline.snapshot();
                        let _ = reply.send(Ok(json!({
                            "ok": true,
                            "count": events.len(),
                            "events": events,
                        })));
                    }
                    "clear" => {
                        self.qa.timeline.reset();
                        self.qa.last_timeline_page = screen.get_page();
                        self.qa.last_timeline_state = screen.get_state();
                        let _ = reply.send(Ok(json!({ "ok": true, "cleared": true })));
                    }
                    other => {
                        let _ = reply.send(Err(format!("unknown qa.timeline action '{other}'")));
                    }
                }
            }
            "qa.audit_layout" => {
                let (mut tree, refs) = screen.qa_ui_tree();
                self.qa.refs = refs;
                self.qa.elements = tree["elements"].as_array().cloned().unwrap_or_default();
                if let Some(obj) = tree.as_object_mut() {
                    obj.insert("page".into(), json!(screen.get_page()));
                    obj.insert("state".into(), json!(screen.get_state()));
                }
                let snap = self.qa_snapshot(screen);
                let screenshot = screen.window().take_snapshot().ok();
                let timeline = self.qa.timeline.clone();
                self.controller.tokio_rt.spawn_blocking(move || {
                    let report = crate::quack_qa::audit_layout(&tree, &snap, screenshot.as_ref());
                    timeline.push(
                        "audit_layout",
                        json!({
                            "page": report["page"],
                            "pass": report["pass"],
                            "summary": report["summary"],
                        }),
                    );
                    let _ = reply.send(Ok(report));
                });
            }
            #[cfg(all(target_os = "linux", feature = "gpu"))]
            "qa.frame_cpu" => {
                use i_slint_backend_linuxkms::quack_qa_frame_cpu as sample;
                let result = if self.qa.lease.is_none() {
                    Err("qa.frame_cpu requires an active QA lease".into())
                } else {
                    match args["action"].as_str() {
                        Some("start") => {
                            sample::begin_sample();
                            Ok(json!({"sampling": true}))
                        }
                        Some("stop") => {
                            let stats = sample::end_sample();
                            let phase_ms = |ns: [u64; sample::PHASE_NAMES.len()]| {
                                sample::PHASE_NAMES.into_iter()
                                    .zip(ns.map(|value| value as f64 / 1_000_000.0))
                                    .collect::<std::collections::BTreeMap<_, _>>()
                            };
                            let result = json!({
                                "rendered_frames": stats.measured_frames,
                                "clock_failures": stats.clock_failures,
                                "max_frame_cpu_ms": stats.max_cpu_ns as f64 / 1_000_000.0,
                                "max_frame_number": stats.max_frame_number,
                                "max_frame_cpu_by_phase_ms": phase_ms(stats.max_frame_cpu_by_phase_ns),
                                "phase_maxima_ms": phase_ms(stats.max_cpu_by_phase_ns),
                                "gbm_framebuffer_hits": stats.gbm_framebuffer_hits,
                                "gbm_framebuffer_adds": stats.gbm_framebuffer_adds,
                            });
                            #[cfg(feature = "qa-render-detail")]
                            let result = {
                                let mut result = result;
                                let project = |detail: sample::RenderDetail| {
                                    let spans: std::collections::BTreeMap<_, _> = sample::RENDER_SPANS.into_iter()
                                        .zip(detail.sample.ns.map(|ns| ns as f64 / 1_000_000.0))
                                        .collect();
                                    let counts: std::collections::BTreeMap<_, _> = sample::RENDER_COUNTERS.into_iter()
                                        .zip(detail.sample.counts)
                                        .collect();
                                    let draw_cpu_by_cursor_callback_ms = detail.draw_cpu_by_cursor_callback_ns.map(|values| {
                                        sample::DRAW_CALLBACK_NAMES.into_iter()
                                            .zip(values.map(|ns| ns as f64 / 1_000_000.0))
                                            .collect::<std::collections::BTreeMap<_, _>>()
                                    });
                                    json!({
                                        "frame": detail.frame,
                                        "submitted_monotonic_ns": detail.submitted_monotonic_ns,
                                        "draw_cpu_ms": detail.draw_ns as f64 / 1_000_000.0,
                                        "draw_cpu_by_cursor_callback_ms": draw_cpu_by_cursor_callback_ms,
                                        "outside_gl_flush_cpu_ms": detail.draw_ns.saturating_sub(detail.sample.ns[0]) as f64 / 1_000_000.0,
                                        "wall_ms": detail.extra.wall_ns as f64 / 1_000_000.0,
                                        "wall_by_phase_ms": phase_ms(detail.extra.wall_by_phase_ns),
                                        "cpu_freq_start_khz": detail.extra.cpu_freq_start_khz,
                                        "cpu_freq_end_khz": detail.extra.cpu_freq_end_khz,
                                        "gpu_freq_start_hz": detail.extra.gpu_freq_start_hz,
                                        "gpu_freq_end_hz": detail.extra.gpu_freq_end_hz,
                                        "proc_delta": {
                                            "minflt": detail.extra.minflt,
                                            "majflt": detail.extra.majflt,
                                            "utime_ticks": detail.extra.utime_ticks,
                                            "stime_ticks": detail.extra.stime_ticks,
                                            "sched_run_ms": detail.extra.sched_run_ns as f64 / 1_000_000.0,
                                            "sched_wait_ms": detail.extra.sched_wait_ns as f64 / 1_000_000.0,
                                            "sched_slices": detail.extra.sched_slices,
                                        },
                                        "slowest_command": {
                                            "index": detail.sample.slowest_cmd.index,
                                            "kind": detail.sample.slowest_cmd.kind_name(),
                                            "shader_type": detail.sample.slowest_cmd.shader_type,
                                            "has_glyph": detail.sample.slowest_cmd.has_glyph,
                                            "has_image": detail.sample.slowest_cmd.has_image,
                                            "verts": detail.sample.slowest_cmd.verts,
                                            "cpu_ms": detail.sample.slowest_cmd.cpu_ns as f64 / 1_000_000.0,
                                        },
                                        "inclusive_cpu_ms": spans,
                                        "counts": counts,
                                        "clock_failures": detail.sample.clock_failures,
                                    })
                                };
                                result["renderer_detail"] = json!({
                                    "first": stats.first_render_details.into_iter().flatten().map(project).collect::<Vec<_>>(),
                                    "peak": stats.peak_render_detail.map(project),
                                    "first_evdev_down_frame": stats.pointer_down_frame,
                                    "first_evdev_move_frame": stats.pointer_move_frame,
                                });
                                result
                            };
                            Ok(result)
                        }
                        _ => Err("qa.frame_cpu expects start or stop".into()),
                    }
                };
                let _ = reply.send(result);
            }
            "qa.lease" => {
                let action = args["action"].as_str().unwrap_or("acquire");
                let ttl = args["ttl_secs"].as_u64().unwrap_or(120).clamp(10, 600);
                let result = match action {
                    "acquire" | "renew" => {
                        let want_audible = args["audible"].as_bool().unwrap_or(false);
                        if want_audible {
                            if let Err(e) = crate::quack_qa::check_audible_permission() {
                                let _ = reply.send(Err(e));
                                return;
                            }
                            let saved = self
                                .qa
                                .lease
                                .take()
                                .map(|l| l.saved_settings)
                                .unwrap_or_else(|| self.controller.runtime.ctx.settings.get());
                            crate::signals::WAKE.store(true, Ordering::Relaxed);
                            let seq = self.controller.bump_qa_silence_seq();
                            let _ = self.core_tx.send(CoreEvent::QaSilence {
                                mute: false,
                                tap_frames: 48_000 * 30,
                                seq,
                            });
                            self.qa.lease = Some(QaLeaseState {
                                audible: true,
                                expires_at: Instant::now() + Duration::from_secs(ttl),
                                saved_settings: saved,
                            });
                        } else {
                            self.ensure_silent_qa_lease(ttl);
                        }
                        Ok(json!({
                            "active": true,
                            "silent_0db": self.qa.lease.as_ref().is_some_and(|l| !l.audible)
                                && self.player.tap_snapshot().silent_gate_active,
                            "ttl_secs": ttl,
                        }))
                    }
                    "release" => {
                        self.release_qa_lease(screen, Some(reply));
                        return;
                    }
                    "status" => Ok(json!({
                        "active": self.qa.lease.is_some(),
                        "silent_0db": self.qa.lease.as_ref().is_some_and(|l| !l.audible)
                            && self.player.tap_snapshot().silent_gate_active,
                        "audio_tap": self.player.tap_snapshot(),
                    })),
                    other => Err(format!("unknown qa.lease action '{other}'")),
                };
                let _ = reply.send(result);
            }
            "qa.ui_tree" => {
                let (mut tree, refs) = screen.qa_ui_tree();
                self.qa.refs = refs;
                self.qa.elements = tree["elements"].as_array().cloned().unwrap_or_default();
                if let Some(obj) = tree.as_object_mut() {
                    obj.insert("page".into(), json!(screen.get_page()));
                    obj.insert("state".into(), json!(screen.get_state()));
                    obj.insert(
                        "screensaver_active".into(),
                        json!(screen.get_quack_screensaver_active()),
                    );
                    obj.insert(
                        "screensaver_setup_open".into(),
                        json!(screen.get_quack_screensaver_setup_open()),
                    );
                    obj.insert(
                        "screensaver_qr_open".into(),
                        json!(screen.get_quack_screensaver_qr_open()),
                    );
                    obj.insert(
                        "companion_open".into(),
                        json!(screen.get_quack_companion_open()),
                    );
                    obj.insert(
                        "companion_port".into(),
                        json!(self.controller.companion_port().unwrap_or(0)),
                    );
                }
                let _ = reply.send(Ok(tree));
            }
            "qa.open_control" => {
                self.ensure_silent_qa_lease(120);
                screen.qa_open_control();
                let _ = reply.send(Ok(json!({})));
            }
            "qa.touch" => {
                let res = serde_json::from_value::<Vec<[f32; 2]>>(args["points"].clone())
                    .map_err(|err| err.to_string())
                    .and_then(|points| {
                        if let (Some(&s), Some(&e)) = (points.first(), points.last()) {
                            self.qa.last_touch = Some(crate::quack_qa::TouchMark { start: s, end: e });
                        }
                        crate::quack_qa::touch(screen.window(), &points)
                    })
                    .map(|()| json!({}));
                let _ = reply.send(res);
            }
            "qa.act" => {
                self.ensure_silent_qa_lease(120);
                self.handle_qa_act(screen, args, reply);
            }
            "qa.wait_for" => {
                let started = Instant::now();
                let deadline = started + qa_wait_duration(&args);
                let waiter = QaWaiter {
                    expected: args,
                    started,
                    deadline,
                    reply,
                };
                let snap = self.qa_snapshot(screen);
                let settled = !screen.window().has_active_animations()
                    && self.qa.active_gesture.is_none()
                    && screen.is_transitions_settled();
                if waiter.matches(&snap, settled) {
                    let _ = waiter.reply.send(Ok(json!({
                        "matched": true,
                        "elapsed_ms": 0,
                        "snapshot": snap,
                    })));
                } else {
                    self.qa.waiters.push(waiter);
                }
            }
            "qa.screenshot" => {
                let buf = match screen.window().take_snapshot() {
                    Ok(b) => b,
                    Err(e) => {
                        let _ = reply.send(Err(format!("take_snapshot: {e}")));
                        return;
                    }
                };
                let snap = self.qa_snapshot(screen);
                let annotate = args["annotate"].as_bool().unwrap_or(false);
                let include_b64 = args["include_base64"].as_bool().unwrap_or(false);
                let save_path = match args["path"].as_str() {
                    Some(raw) => match validate_qa_output_path(Path::new(raw), &self.controller.state_dir) {
                        Ok(p) => Some(p),
                        Err(e) => {
                            let _ = reply.send(Err(e));
                            return;
                        }
                    },
                    None => None,
                };
                let mark = if annotate { self.qa.last_touch } else { None };
                self.controller.tokio_rt.spawn_blocking(move || {
                    let res = crate::quack_qa::encode_owned_png_with_stats(
                        buf,
                        mark,
                        save_path.as_deref(),
                    )
                    .map(|(png_bytes, stats)| {
                        let mut out = json!({
                            "stats": stats,
                            "snapshot": snap,
                        });
                        if let Some(p) = save_path {
                            out["path"] = json!(p.display().to_string());
                        }
                        if include_b64 {
                            out["png_base64"] = json!(crate::quack_qa::base64_encode(&png_bytes));
                        }
                        out
                    });
                    let _ = reply.send(res);
                });
            }
            "qa.record" => {
                let action = args["action"].as_str().unwrap_or("start");
                match action {
                    "start" => {
                        self.ensure_silent_qa_lease(120);
                        let fps = args["fps"].as_u64().unwrap_or(10).clamp(2, 30);
                        let max_frames = args["max_frames"].as_u64().unwrap_or(36).clamp(4, 90) as usize;
                        let interval = Duration::from_millis((1000 / fps).max(20));
                        let mut frames = Vec::with_capacity(max_frames);
                        if let Ok(buffer) = screen.window().take_snapshot() {
                            let snap = screen.qa_snapshot();
                            let sounds_fullbleed = snap["sounds_fullbleed"].as_bool().unwrap_or(false);
                            let home_on_states = snap["home_tiles"]
                                .as_array()
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|t| Some((t["id"].as_str()?.to_string(), t["on"].as_bool()?)))
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default();
                            frames.push(crate::quack_qa::RecordedFrame {
                                elapsed_ms: 0,
                                ui_tick_ms: self.qa.last_ui_tick_ms,
                                page: screen.get_page(),
                                state: screen.get_state(),
                                rms_dbfs: self.player.output_level().rms_dbfs,
                                sounds_fullbleed,
                                home_on_states,
                                buffer: crate::quack_qa::recording_thumbnail(buffer),
                            });
                        }
                        self.qa.recording = Some(QaRecording {
                            started: Instant::now(),
                            last_capture: Instant::now(),
                            interval,
                            max_frames,
                            native_res: false,
                            frames,
                        });
                        let _ = reply.send(Ok(json!({ "recording": true, "fps": fps, "max_frames": max_frames })));
                    }
                    "stop" => {
                        let save_dir = match args["save_dir"].as_str() {
                            Some(raw) => match validate_qa_output_path(Path::new(raw), &self.controller.state_dir) {
                                Ok(p) => Some(p),
                                Err(e) => {
                                    let _ = reply.send(Err(e));
                                    return;
                                }
                            },
                            None => None,
                        };
                        let Some(rec) = self.qa.recording.take() else {
                            let _ = reply.send(Err("no active qa.record session".into()));
                            return;
                        };
                        let include_b64 = args["include_base64"].as_bool().unwrap_or(false);
                        let include_frames_b64 = args["include_frames_base64"].as_bool().unwrap_or(false);
                        let thumb_width = args["thumb_width"].as_u64().unwrap_or(320).clamp(160, 640) as u32;
                        self.controller.tokio_rt.spawn_blocking(move || {
                            let res = crate::quack_qa::encode_filmstrip_with_frames(
                                &rec.frames,
                                save_dir.as_deref(),
                                include_frames_b64,
                                thumb_width,
                            )
                            .map(|(png, mut meta)| {
                                if include_b64 {
                                    meta["filmstrip_png_base64"] = json!(crate::quack_qa::base64_encode(&png));
                                }
                                meta
                            });
                            let _ = reply.send(res);
                        });
                    }
                    other => {
                        let _ = reply.send(Err(format!("unknown qa.record action '{other}'")));
                    }
                }
            }
            "qa.record_av" => {
                let action = args["action"].as_str().unwrap_or("start");
                match action {
                    "start" => {
                        self.ensure_silent_qa_lease(120);
                        if args["clear_tap"].as_bool().unwrap_or(true) {
                            self.player.clear_tap();
                        }
                        if args["clear_timeline"].as_bool().unwrap_or(true) {
                            self.qa.timeline.reset();
                            self.qa.last_timeline_page = screen.get_page();
                            self.qa.last_timeline_state = screen.get_state();
                        }
                        let fps = args["fps"].as_u64().unwrap_or(6).clamp(2, 20);
                        let max_frames =
                            args["max_frames"].as_u64().unwrap_or(180).clamp(4, 360) as usize;
                        let native_res = args["native_res"].as_bool().unwrap_or(true);
                        let interval = Duration::from_millis((1000 / fps).max(20));
                        let mut frames = Vec::with_capacity(max_frames);
                        if let Ok(buffer) = screen.window().take_snapshot() {
                            let snap = screen.qa_snapshot();
                            let sounds_fullbleed =
                                snap["sounds_fullbleed"].as_bool().unwrap_or(false);
                            let home_on_states = snap["home_tiles"]
                                .as_array()
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|t| {
                                            Some((t["id"].as_str()?.to_string(), t["on"].as_bool()?))
                                        })
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default();
                            frames.push(crate::quack_qa::RecordedFrame {
                                elapsed_ms: 0,
                                ui_tick_ms: self.qa.last_ui_tick_ms,
                                page: screen.get_page(),
                                state: screen.get_state(),
                                rms_dbfs: self.player.output_level().rms_dbfs,
                                sounds_fullbleed,
                                home_on_states,
                                buffer: if native_res {
                                    buffer
                                } else {
                                    crate::quack_qa::recording_thumbnail(buffer)
                                },
                            });
                        }
                        self.qa.recording = Some(QaRecording {
                            started: Instant::now(),
                            last_capture: Instant::now(),
                            interval,
                            max_frames,
                            native_res,
                            frames,
                        });
                        let _ = reply.send(Ok(json!({
                            "recording": true,
                            "fps": fps,
                            "max_frames": max_frames,
                            "native_res": native_res,
                        })));
                    }
                    "stop" => {
                        let Some(raw_dir) = args["save_dir"].as_str() else {
                            let _ = reply.send(Err("qa.record_av stop requires save_dir".into()));
                            return;
                        };
                        let save_dir = match validate_qa_output_path(
                            Path::new(raw_dir),
                            &self.controller.state_dir,
                        ) {
                            Ok(p) => p,
                            Err(e) => {
                                let _ = reply.send(Err(e));
                                return;
                            }
                        };
                        let Some(rec) = self.qa.recording.take() else {
                            let _ = reply.send(Err("no active qa.record_av session".into()));
                            return;
                        };
                        let timeline_events = self.qa.timeline.snapshot();
                        let player = self.player.clone();
                        self.controller.tokio_rt.spawn_blocking(move || {
                            let res = (|| -> Result<Value, String> {
                                let av_meta =
                                    crate::quack_qa::encode_av_frames(&rec.frames, &save_dir)?;
                                let audio_tap_wav = save_dir.join("audio_tap.wav");
                                let tap_stats = player
                                    .save_tap_wav(&audio_tap_wav, 0)
                                    .map_err(|e| e.to_string())?;
                                let timeline_jsonl = save_dir.join("timeline.jsonl");
                                {
                                    use std::io::Write;
                                    let file = std::fs::File::create(&timeline_jsonl)
                                        .map_err(|e| format!("{}: {e}", timeline_jsonl.display()))?;
                                    let mut writer = std::io::BufWriter::new(file);
                                    for ev in &timeline_events {
                                        let line = serde_json::to_string(ev)
                                            .map_err(|e| format!("timeline json: {e}"))?;
                                        writeln!(writer, "{line}").map_err(|e| e.to_string())?;
                                    }
                                    writer.flush().map_err(|e| e.to_string())?;
                                }
                                Ok(json!({
                                    "save_dir": save_dir.display().to_string(),
                                    "frames_manifest": av_meta["frames_manifest"],
                                    "audio_tap_wav": audio_tap_wav.display().to_string(),
                                    "timeline_jsonl": timeline_jsonl.display().to_string(),
                                    "frame_count": av_meta["frame_count"],
                                    "duration_ms": av_meta["duration_ms"],
                                    "black_frames": av_meta["black_frames"],
                                    "max_ui_tick_ms": av_meta["max_ui_tick_ms"],
                                    "audio_tap": tap_stats,
                                }))
                            })();
                            let _ = reply.send(res);
                        });
                    }
                    other => {
                        let _ = reply.send(Err(format!("unknown qa.record_av action '{other}'")));
                    }
                }
            }
            "qa.speak_audio" => {
                self.ensure_silent_qa_lease(120);
                self.handle_qa_speak_audio(args, reply);
            }
            "qa.play_external_media" => {
                self.handle_qa_play_external_media(screen, args, reply);
            }
            "qa.audio_tap" => {
                let action = args["action"].as_str().unwrap_or("status");
                match action {
                    "status" => {
                        let _ = reply.send(Ok(serde_json::to_value(self.player.tap_snapshot()).unwrap()));
                    }
                    "clear" => {
                        self.player.clear_tap();
                        let _ = reply.send(Ok(serde_json::to_value(self.player.tap_snapshot()).unwrap()));
                    }
                    "save_wav" => {
                        let Some(path_str) = args["path"].as_str() else {
                            let _ = reply.send(Err("missing path for qa.audio_tap save_wav".into()));
                            return;
                        };
                        let path = match validate_qa_output_path(
                            Path::new(path_str),
                            &self.controller.state_dir,
                        ) {
                            Ok(p) => p,
                            Err(e) => {
                                let _ = reply.send(Err(e));
                                return;
                            }
                        };
                        let max_frames = args["max_frames"].as_u64().unwrap_or(0) as usize;
                        let include_b64 = args["include_base64"].as_bool().unwrap_or(false);
                        let player = self.player.clone();
                        self.controller.tokio_rt.spawn_blocking(move || {
                            let res = player
                                .save_tap_wav(&path, max_frames)
                                .map_err(|e| e.to_string())
                                .and_then(|stats| {
                                    let mut out = json!({
                                        "path": path.display().to_string(),
                                        "stats": stats,
                                    });
                                    if include_b64 {
                                        let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
                                        out["wav_base64"] = json!(crate::quack_qa::base64_encode(&bytes));
                                    }
                                    Ok(out)
                                });
                            let _ = reply.send(res);
                        });
                    }
                    other => {
                        let _ = reply.send(Err(format!("unknown qa.audio_tap action '{other}'")));
                    }
                }
            }
            "qa.stage_fixture" => {
                let result = (|| {
                    let fixture = self.controller.qa_home_fixture.as_ref().ok_or("requires simulator fixtures")?;
                    if !self.qa.lease.as_ref().is_some_and(|lease| !lease.audible) {
                        return Err("requires a silent QA lease".to_string());
                    }
                    let id = args["id"].as_str().ok_or("missing fixture ID")?;
                    let home = args["home"].as_bool().ok_or("missing home flag")?;
                    fixture.set_stage_presence(id, home)?;
                    self.controller.runtime.ctx.home_refresh.notify_one();
                    Ok(json!({"ok": true}))
                })();
                let _ = reply.send(result);
            }
            "qa.voice" => {
                self.ensure_silent_qa_lease(120);
                self.handle_qa_voice_step(args["step"].as_str(), reply);
            }
            "qa.voice_turn" => {
                self.ensure_silent_qa_lease(120);
                self.handle_qa_voice_turn(args, reply);
            }
            "qa.mirror" => {
                let action = args["action"].as_str().unwrap_or("connect");
                match action {
                    "connect" => {
                        let Some(socket_path) = args["socket_path"].as_str().filter(|s| !s.is_empty()) else {
                            let _ = reply.send(Err("qa.mirror connect requires socket_path".into()));
                            return;
                        };
                        let source = args["source"].as_str().unwrap_or("QA iPhone").to_string();
                        self.ensure_silent_qa_lease(120);
                        let _ = self.core_tx.send(CoreEvent::QaMirror(Some((
                            source,
                            PathBuf::from(socket_path),
                        ))));
                        let _ = reply.send(Ok(json!({
                            "connected": true,
                            "socket_path": socket_path,
                        })));
                    }
                    "video-state" => {
                        let state = args["state"].as_str().unwrap_or_default();
                        let Some(crate::airplay::Event::MirrorTransport(transport)) =
                            crate::airplay::parse_video_state(state)
                        else {
                            let _ = reply.send(Err("qa.mirror requires a valid UxPlay video-state payload".into()));
                            return;
                        };
                        self.ensure_silent_qa_lease(120);
                        let _ = self.core_tx.send(CoreEvent::Music(
                            crate::airplay::MusicEvent::MirrorTransport(transport),
                        ));
                        let _ = reply.send(Ok(json!({ "seekable": transport.is_some_and(|v| v.seekable) })));
                    }
                    "disconnect" => {
                        let _ = self.core_tx.send(CoreEvent::QaMirror(None));
                        let _ = reply.send(Ok(json!({ "connected": false })));
                    }
                    other => {
                        let _ = reply.send(Err(format!("unknown qa.mirror action '{other}'")));
                    }
                }
            }
            "qa.music_sim" => {
                let action = args["action"].as_str().unwrap_or("play");
                match action {
                    "play" | "update" => {
                        self.ensure_silent_qa_lease(120);
                        let title = args["title"].as_str().unwrap_or("Golden Hour").to_string();
                        let artist = args["artist"].as_str().unwrap_or("Quack Quartet").to_string();
                        let album = args["album"].as_str().unwrap_or("Midnight Counter").to_string();
                        let position_ms = args["position_ms"].as_u64().unwrap_or(14_000);
                        let playing = !args["paused"].as_bool().unwrap_or(false);
                        let lyrics_open = args["lyrics_open"].as_bool().unwrap_or(true);

                        let cover_dir = &self.controller.state_dir;
                        let _ = std::fs::create_dir_all(cover_dir);
                        let cover_path = cover_dir.join("quack-qa-cover.png");
                        let cover_img = {
                            let (cw, ch) = (240u32, 240u32);
                            let buf = make_qa_gradient_buffer(cw, ch);
                            if let Ok(file) = {
                                let mut opts = std::fs::OpenOptions::new();
                                opts.create(true).write(true).truncate(true);
                                #[cfg(unix)]
                                {
                                    use std::os::unix::fs::OpenOptionsExt;
                                    opts.mode(0o600);
                                }
                                opts.open(&cover_path)
                            } {
                                use image::ImageEncoder;
                                let _ = image::codecs::png::PngEncoder::new(file).write_image(
                                    buf.as_bytes(),
                                    cw,
                                    ch,
                                    image::ExtendedColorType::Rgba8,
                                );
                            }
                            Image::from_rgba8(buf)
                        };

                        let ctx = &self.controller.runtime.ctx;
                        let remote_controls = args["remote_controls"].as_bool().unwrap_or(false);
                        let (provider_id, provider_kind, source_label) = if remote_controls {
                            (
                                "http_qa",
                                quack_agent::music::MusicProviderKind::HttpPlugin,
                                "AirPlay",
                            )
                        } else {
                            (
                                "spotify_qa",
                                quack_agent::music::MusicProviderKind::Spotify,
                                "Spotify",
                            )
                        };
                        ctx.music.ingest_receiver_state(
                            provider_id,
                            provider_kind,
                            source_label,
                            &title,
                            &artist,
                            Some(album.clone()),
                            None,
                            playing,
                            position_ms,
                            Some(210_000),
                            0,
                            quack_agent::music::ClockConfidence::Exact,
                            None,
                        );
                        self.last_music_artwork = None;
                        self.music_cover_rx = None;
                        self.music_cover = Some(cover_img);
                        self.music_cover_dirty = true;
                        self.music_lyrics_rx = None;
                        if args["lyrics_empty"].as_bool() == Some(true) {
                            self.last_lyrics_track = None;
                            *self.controller.active_lyrics.lock().unwrap() = None;
                        } else {
                            self.last_lyrics_track = Some(super::media::LyricsTrack {
                                owner: format!("provider:{provider_id}"),
                                title: title.clone(),
                                artist: artist.clone(),
                                album: album.clone(),
                            });
                            *self.controller.active_lyrics.lock().unwrap() = Some(ActiveLyricsState {
                                lyrics: SyncedLyrics {
                                    synced: true,
                                    duration_secs: Some(210),
                                    lines: vec![
                                        quack_agent::lyrics::LyricLine {
                                            at_ms: 4_000,
                                            text: "Soft amber glow on midnight glass".into(),
                                        },
                                        quack_agent::lyrics::LyricLine {
                                            at_ms: 10_000,
                                            text: "Counting the stars as shadows pass".into(),
                                        },
                                        quack_agent::lyrics::LyricLine {
                                            at_ms: 18_000,
                                            text: "Echoes of rain along the bay".into(),
                                        },
                                        quack_agent::lyrics::LyricLine {
                                            at_ms: 24_000,
                                            text: "Waiting for dawn to light the way".into(),
                                        },
                                    ],
                                    plain_text: None,
                                },
                                position_ms,
                            });
                        }
                        if action == "play" {
                            screen.set_page("airplay");
                        }
                        screen.set_music_lyrics_open(lyrics_open);
                        let clip = Clip::tones(
                            &[(261.63, 450), (329.63, 450), (392.0, 450), (523.25, 500)],
                            50,
                            0.25,
                        );
                        if playing {
                            let _ = self.player.play(&clip);
                        }
                        self.project(screen);
                        let _ = reply.send(Ok(json!({
                            "playing": playing,
                            "title": title,
                            "artist": artist,
                            "album": album,
                            "position_ms": position_ms,
                            "lyrics_open": lyrics_open,
                            "cover_path": cover_path.display().to_string(),
                        })));
                    }
                    "stop" => {
                        self.controller.runtime.ctx.music.stop_local();
                        *self.controller.active_lyrics.lock().unwrap() = None;
                        self.last_lyrics_track = None;
                        self.music_lyrics_rx = None;
                        self.last_music_artwork = None;
                        self.music_cover = None;
                        self.music_cover_rx = None;
                        self.last_music_key = None;
                        self.music_cover_dirty = false;
                        self.quack_music_active = false;
                        screen.set_music_lyrics_open(false);
                        screen.set_music_lyrics_available(false);
                        screen.set_music_lyrics_plain(false, "");
                        screen.set_music(None);
                        screen.set_music_cover(None, false);
                        screen.set_music_lyrics("", "", "", "");
                        self.project(screen);
                        let _ = reply.send(Ok(json!({ "playing": false })));
                    }
                    other => {
                        let _ = reply.send(Err(format!("unknown qa.music_sim action '{other}'")));
                    }
                }
            }
            "qa.youtube_sim" => {
                let action = args["action"].as_str().unwrap_or("start");
                match action {
                    "start" | "browse" => {
                        let start_playing = action == "start";
                        let pb = self.seed_qa_youtube(screen, start_playing, 20, None, None, false);
                        self.project(screen);
                        let _ = reply.send(Ok(json!({
                            "active": true,
                            "playing": start_playing,
                            "browse_count": self.controller.runtime.ctx.youtube.last_results().len(),
                            "position_secs": pb.position_secs,
                            "duration_secs": pb.duration_secs,
                        })));
                    }
                    "stop" => {
                        self.qa.youtube_frame = None;
                        let rev = self.controller.stop_youtube_receiver();
                        self.last_youtube_stop_revision = self.last_youtube_stop_revision.max(rev);
                        self.project(screen);
                        let _ = reply.send(Ok(json!({ "active": false })));
                    }
                    other => {
                        let _ = reply.send(Err(format!("unknown qa.youtube_sim action '{other}'")));
                    }
                }
            }
            "qa.cameras_seed" => {
                let Some(items) = args["cameras"].as_array() else {
                    let _ = reply.send(Err("qa.cameras_seed requires cameras array".into()));
                    return;
                };
                use quack_agent::cameras::{CameraDescriptor, CameraSourceKind, RtspTransport};
                let mut descriptors = Vec::with_capacity(items.len());
                let mut ids = Vec::with_capacity(items.len());
                for (idx, item) in items.iter().enumerate() {
                    let id = item["id"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .unwrap_or_else(|| format!("qa-cam-{}", idx + 1));
                    let name = item["name"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&id)
                        .to_string();
                    let main_url = item["rtsp_url"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .or_else(|| item["hls_url"].as_str().filter(|s| !s.is_empty()))
                        .unwrap_or("")
                        .to_string();
                    let snapshot_url = item["snapshot_url"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(String::from);
                    let source = if main_url.is_empty() && snapshot_url.is_some() {
                        CameraSourceKind::HttpPlugin
                    } else {
                        CameraSourceKind::Go2Rtc
                    };
                    ids.push(id.clone());
                    descriptors.push(CameraDescriptor {
                        id,
                        name,
                        aliases: Vec::new(),
                        main_url,
                        sub_url: None,
                        snapshot_url,
                        rtsp_transport: RtspTransport::default(),
                        has_audio: false,
                        always_on: true,
                        source,
                        room: item["room"].as_str().filter(|s| !s.is_empty()).map(String::from),
                        provider_id: None,
                        external_id: None,
                        source_badge: item["source_badge"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(String::from),
                        fallback_sources: Vec::new(),
                    });
                }
                self.controller
                    .runtime
                    .ctx
                    .cameras
                    .lock()
                    .unwrap()
                    .replace_catalog(descriptors, Vec::new());
                self.controller.mark_ui_dirty();
                self.project_cameras(screen, crate::core::Phase::Home);
                let _ = reply.send(Ok(json!({
                    "seeded": ids.len(),
                    "cameras": ids,
                })));
            }
            "qa.presence" => {
                self.ensure_silent_qa_lease(120);
                let action = args["action"].as_str().unwrap_or("status");
                let settings = self.controller.runtime.ctx.settings.get();
                let policy = PresencePolicy::from_settings(&settings);
                match action {
                    "inject" => {
                        if let Some(ringing) = args["ringing"].as_bool() {
                            self.presence_ringing_override = Some(ringing);
                        }
                        let mut emitted = Vec::new();
                        let ctx = self.presence_context(&settings, self.last_phase);
                        if let Some(lux) = args["lux"].as_f64() {
                            emitted.extend(self.auto_presence.feed(
                                PresenceSignal::AmbientLux(lux as f32),
                                &policy,
                                ctx,
                            ));
                        }
                        if let Some(zone_str) = args["zone"].as_str() {
                            let Some(zone) = PresenceZone::parse(zone_str) else {
                                let _ = reply.send(Err(format!("unknown presence zone '{zone_str}'")));
                                return;
                            };
                            self.qa_distance_override = match zone {
                                PresenceZone::Near | PresenceZone::Room => {
                                    args["distance_m"].as_f64().map(|d| d as f32)
                                }
                                PresenceZone::Away | PresenceZone::Wave => None,
                            };
                            let ctx_z = self.presence_context(&settings, self.last_phase);
                            emitted.extend(self.auto_presence.feed(
                                PresenceSignal::QaOverride(Some(zone)),
                                &policy,
                                ctx_z,
                            ));
                        }
                        let action_names = self.apply_presence_actions(screen, emitted);
                        let ctx_after = self.presence_context(&settings, self.last_phase);
                        self.sync_presence_ui(screen, &settings, ctx_after);
                        let snap = self.qa_snapshot(screen);
                        let _ = reply.send(Ok(json!({
                            "ok": true,
                            "actions": action_names,
                            "snapshot": snap,
                        })));
                    }
                    "reset" => {
                        self.presence_ringing_override = None;
                        self.qa_distance_override = None;
                        let ctx = self.presence_context(&settings, self.last_phase);
                        let mut emitted = self.auto_presence.feed(
                            PresenceSignal::QaOverride(None),
                            &policy,
                            ctx,
                        );
                        emitted.extend(self.auto_presence.feed(
                            PresenceSignal::UserActivity,
                            &policy,
                            ctx,
                        ));
                        let _ = self.apply_presence_actions(screen, emitted);
                        if let Some(f) = self.presence_ui_wake.borrow().as_ref() {
                            f();
                        } else {
                            crate::ui::backlight::set_screen_off(false);
                        }
                        let ctx_after = self.presence_context(&settings, self.last_phase);
                        self.sync_presence_ui(screen, &settings, ctx_after);
                        let snap = self.qa_snapshot(screen);
                        let _ = reply.send(Ok(json!({
                            "ok": true,
                            "snapshot": snap,
                        })));
                    }
                    "status" => {
                        let snap = self.qa_snapshot(screen);
                        let _ = reply.send(Ok(json!({
                            "ok": true,
                            "snapshot": snap,
                            "screen_off": self.is_presence_screen_off(),
                            "ultrasonic_capture_rate": self.presence_ultrasonic_rate,
                        })));
                    }
                    other => {
                        let _ = reply.send(Err(format!("unknown qa.presence action '{other}'")));
                    }
                }
            }
            "qa.startup_overlay" => {
                let t = args["t"].as_f64().unwrap_or(0.65) as f32;
                let rms = args["rms"].as_f64().unwrap_or(0.0) as f32;
                self.startup_welcome = None;
                screen.set_startup_welcome(t, rms);
                let _ = reply.send(Ok(json!({
                    "ok": true,
                    "t": t,
                    "rms": rms,
                    "visible": (0.0..1.24).contains(&t),
                })));
            }
            "qa.weather" => {
                let action = args["action"].as_str().unwrap_or("status");
                match action {
                    "seed" => {
                        self.ensure_silent_qa_lease(120);
                        let condition = args["condition"].as_str().unwrap_or("partlycloudy");
                        let is_day = args["is_day"].as_bool().unwrap_or(true);
                        let mut snap =
                            quack_agent::WeatherSnapshot::demo_for_condition(condition, is_day);
                        if let Some(loc) = args["location"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            snap.location = loc.to_string();
                        }
                        self.controller
                            .runtime
                            .ctx
                            .weather
                            .set_snapshot(snap.clone());
                        self.controller.runtime.ctx.events.publish(
                            quack_agent::QuackEvent::WeatherUpdated {
                                condition: snap.condition.clone(),
                                temperature_c: snap.temperature,
                                rain_soon: snap.rain_expected_soon(),
                                location: snap.location.clone(),
                            },
                        );
                        self.sync_weather_ui(screen);
                        self.controller.mark_ui_dirty();
                        let _ = reply.send(Ok(serde_json::to_value(&snap).unwrap_or_else(|_| json!({}))));
                    }
                    "status" => {
                        let snap = self.controller.runtime.ctx.weather.snapshot();
                        let _ = reply.send(Ok(serde_json::to_value(&snap).unwrap_or(Value::Null)));
                    }
                    other => {
                        let _ = reply.send(Err(format!("unknown qa.weather action '{other}'")));
                    }
                }
            }
            "qa.events" => {
                let action = args["action"].as_str().unwrap_or("status");
                match action {
                    "status" => {
                        let ev_snap = self.controller.runtime.ctx.events.snapshot();
                        let _ = reply.send(Ok(
                            serde_json::to_value(&ev_snap).unwrap_or_else(|_| json!({})),
                        ));
                    }
                    "reset_daily" => {
                        self.ensure_silent_qa_lease(120);
                        self.controller.runtime.ctx.events.reset_daily_history();
                        self.sync_weather_ui(screen);
                        self.controller.mark_ui_dirty();
                        let ev_snap = self.controller.runtime.ctx.events.snapshot();
                        let _ = reply.send(Ok(json!({
                            "ok": true,
                            "snapshot": ev_snap,
                        })));
                    }
                    "simulate_presence" => {
                        self.ensure_silent_qa_lease(120);
                        let from = args["from"].as_str().unwrap_or("away").to_string();
                        let to = args["to"].as_str().unwrap_or("room").to_string();
                        let local_hour = args["local_hour"].as_u64().unwrap_or(7).min(23) as u8;
                        let local_minute =
                            args["local_minute"].as_u64().unwrap_or(30).min(59) as u8;
                        let local_date = args["local_date"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .unwrap_or("2026-11-29")
                            .to_string();
                        let settings = self.controller.runtime.ctx.settings.get();
                        let policy = quack_agent::MomentPolicy {
                            morning_weather_enabled: settings.morning_weather_enabled,
                            morning_weather_start_hour: settings.morning_weather_start_hour,
                            morning_weather_end_hour: settings.morning_weather_end_hour,
                            morning_weather_dwell_secs: settings.morning_weather_dwell_secs,
                            focus_mode_suppresses: matches!(
                                settings.focus_mode,
                                FocusMode::Sleep | FocusMode::DoNotDisturb
                            ),
                            on_home_screen: screen.get_page() == "home",
                            weather_available: self
                                .controller
                                .runtime
                                .ctx
                                .weather
                                .snapshot()
                                .is_some(),
                        };
                        let (_env, triggered) =
                            self.controller.runtime.ctx.events.publish_with_policy(
                                quack_agent::QuackEvent::PresenceZoneChanged {
                                    from,
                                    to,
                                    source: Some("qa".to_string()),
                                    distance_m: args["distance_m"].as_f64().map(|d| d as f32),
                                    local_hour,
                                    local_minute,
                                    local_date,
                                },
                                &policy,
                                quack_agent::QuackEventBus::now_epoch_ms(),
                            );
                        if let Some(ref moment) = triggered {
                            let target_page =
                                quack_app_to_slint_page(&moment.app).unwrap_or(&moment.app);
                            let _ = self
                                .controller
                                .runtime
                                .ctx
                                .settings
                                .set_active_app(&moment.app);
                            self.last_active_app = moment.app.clone();
                            self.last_app_open_seq =
                                self.controller.runtime.ctx.settings.app_open_seq();
                            screen.set_page(target_page);
                        }
                        self.sync_weather_ui(screen);
                        self.controller.mark_ui_dirty();
                        let snap = self.qa_snapshot(screen);
                        let _ = reply.send(Ok(json!({
                            "triggered": triggered,
                            "page": screen.get_page(),
                            "snapshot": snap,
                        })));
                    }
                    "engage" => {
                        self.ensure_silent_qa_lease(120);
                        let engaged = self.controller.runtime.ctx.events.engage_moment();
                        self.sync_weather_ui(screen);
                        self.controller.mark_ui_dirty();
                        let _ = reply.send(Ok(json!({
                            "engaged": engaged.is_some(),
                            "moment": engaged,
                            "snapshot": self.qa_snapshot(screen),
                        })));
                    }
                    "dismiss" => {
                        self.ensure_silent_qa_lease(120);
                        let dismissed = self.controller.runtime.ctx.events.dismiss_moment();
                        if screen.get_page() == "weather" {
                            screen.set_page("home");
                        }
                        self.sync_weather_ui(screen);
                        self.controller.mark_ui_dirty();
                        let _ = reply.send(Ok(json!({
                            "dismissed": dismissed,
                            "page": screen.get_page(),
                            "snapshot": self.qa_snapshot(screen),
                        })));
                    }
                    other => {
                        let _ = reply.send(Err(format!("unknown qa.events action '{other}'")));
                    }
                }
            }
            "qa.mic" => {
                self.ensure_silent_qa_lease(120);
                let muted = args["muted"].as_bool().unwrap_or(true);
                let line = args["line"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| self.qa_mic_off_line());
                screen.set_mic_off(muted, &line);
                self.qa.mic_overridden = muted;
                if let Some(date) = args["date"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    screen.set_date(date);
                    self.qa.date_overridden = true;
                } else if !muted && std::mem::take(&mut self.qa.date_overridden) {
                    if let Some(date) = self.qa_current_date_line() {
                        screen.set_date(&date);
                    } else {
                        screen.set_clock("");
                    }
                }
                self.controller.mark_ui_dirty();
                let _ = reply.send(Ok(json!({
                    "muted": muted,
                    "line": line,
                    "date_overridden": self.qa.date_overridden,
                })));
            }
            _ => {
                let _ = reply.send(Err("unknown QA tool".to_string()));
            }
        }
    }

    #[cfg(feature = "qa")]
    pub(super) fn resolve_qa_target(&mut self, screen: &impl Screen, args: &Value) -> Result<Vec<[f32; 2]>, String> {
        if let Some(pts) = args.get("points") {
            return serde_json::from_value::<Vec<[f32; 2]>>(pts.clone()).map_err(|e| e.to_string());
        }
        if let (Some(from), Some(to)) = (args.get("from"), args.get("to")) {
            let f: [f32; 2] = serde_json::from_value(from.clone()).map_err(|e| e.to_string())?;
            let t: [f32; 2] = serde_json::from_value(to.clone()).map_err(|e| e.to_string())?;
            return Ok(vec![f, t]);
        }
        if let (Some(x), Some(y)) = (args["x"].as_f64(), args["y"].as_f64()) {
            if let (Some(tx), Some(ty)) = (args["to_x"].as_f64(), args["to_y"].as_f64()) {
                return Ok(vec![[x as f32, y as f32], [tx as f32, ty as f32]]);
            }
            return Ok(vec![[x as f32, y as f32]]);
        }
        // Refresh UI tree when looking up semantic `@ref`, `id`, or `label`.
        if self.qa.refs.is_empty() || args.get("id").is_some() || args.get("label").is_some() {
            let (tree, refs) = screen.qa_ui_tree();
            self.qa.refs = refs;
            self.qa.elements = tree["elements"].as_array().cloned().unwrap_or_default();
        }
        let rect = if let Some(r) = args["ref"].as_str() {
            self.qa
                .refs
                .get(r)
                .copied()
                .ok_or_else(|| format!("unknown element ref '{r}'; call qa.ui_tree first"))?
        } else if let Some(want_id) = args["id"].as_str() {
            let needle = want_id.to_ascii_lowercase();
            let found = self.qa.elements.iter().find(|el| {
                el["id"]
                    .as_str()
                    .is_some_and(|id| id.to_ascii_lowercase().contains(&needle))
            });
            let r = found
                .and_then(|el| el["ref"].as_str())
                .and_then(|r| self.qa.refs.get(r).copied());
            r.ok_or_else(|| format!("no visible element matching id '{want_id}'"))?
        } else if let Some(want_label) = args["label"].as_str() {
            let found = find_element_by_label(&self.qa.elements, want_label);
            let r = found
                .and_then(|el| el["ref"].as_str())
                .and_then(|r| self.qa.refs.get(r).copied());
            r.ok_or_else(|| format!("no visible element matching label '{want_label}'"))?
        } else {
            return Err("qa.act requires points, from/to, x/y, ref, id, or label".into());
        };

        let center = [rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5];
        if let Some(to) = args.get("to") {
            let t: [f32; 2] = serde_json::from_value(to.clone()).map_err(|e| e.to_string())?;
            Ok(vec![center, t])
        } else {
            Ok(vec![center])
        }
    }

    #[cfg(feature = "qa")]
    pub(super) fn handle_qa_act(
        &mut self,
        screen: &impl Screen,
        args: Value,
        reply: tokio::sync::oneshot::Sender<Result<Value, String>>,
    ) {
        let action = args["action"].as_str().unwrap_or("tap").to_string();
        if action == "key" {
            let key = args["key"].as_str().unwrap_or("").to_string();
            self.qa.timeline.push("qa_act", json!({ "action": "key", "key": key }));
            self.controller.tokio_rt.spawn_blocking(move || {
                let res = crate::quack_qa::inject_evdev_key(&key)
                    .map(|()| json!({ "ok": true, "dispatch": "evdev", "action": "key", "key": key }));
                let _ = reply.send(res);
            });
            return;
        }
        if action == "standby" {
            let standby = args["standby"].as_bool().unwrap_or(true);
            screen.set_clock_standby(standby);
            let snap = self.qa_snapshot(screen);
            let _ = reply.send(Ok(json!({ "ok": true, "standby": standby, "snapshot": snap })));
            return;
        }

        let points = match self.resolve_qa_target(screen, &args) {
            Ok(p) => p,
            Err(e) => {
                let _ = reply.send(Err(e));
                return;
            }
        };
        let (Some(&start), Some(&end)) = (points.first(), points.last()) else {
            let _ = reply.send(Err("qa.act requires at least one point".into()));
            return;
        };
        let (vw, vh) = crate::quack_qa::logical_viewport(screen.window());
        let duration_ms = args["duration_ms"].as_u64().unwrap_or(240).min(1_200);
        let hold_ms = args["hold_ms"].as_u64().unwrap_or(550).min(3_000);
        let settle_ms = args["settle_ms"].as_u64().unwrap_or(180).min(2_000);
        let dispatch_pref = args["dispatch"].as_str().unwrap_or("slint");
        let use_evdev = dispatch_pref == "evdev"
            || (dispatch_pref == "auto" && crate::ui::touch::find_device().is_some());

        if use_evdev {
            let orient = self.controller.runtime.ctx.orientation_snapshot();
            let rotation_deg = orient.rotation_deg as u32;
            self.qa.last_touch = Some(crate::quack_qa::TouchMark { start, end });
            self.qa.timeline.push(
                "qa_act",
                json!({ "action": action, "dispatch": "evdev", "start": start, "end": end }),
            );
            self.controller.tokio_rt.spawn_blocking(move || {
                let res = crate::quack_qa::inject_evdev_gesture(
                    &action,
                    &points,
                    duration_ms,
                    hold_ms,
                    rotation_deg,
                    vw,
                    vh,
                )
                .map(|dev| {
                    if settle_ms > 0 {
                        std::thread::sleep(Duration::from_millis(settle_ms));
                    }
                    json!({
                        "ok": true,
                        "dispatch": "evdev",
                        "device": dev.display().to_string(),
                        "rotation_deg": rotation_deg,
                        "action": action,
                        "start": start,
                        "end": end,
                    })
                });
                let _ = reply.send(res);
            });
        } else {
            if self.qa.active_gesture.is_some() {
                let _ = reply.send(Err("another paced Slint gesture is still in progress".into()));
                return;
            }
            match crate::quack_qa::PacedGesture::build(
                &action,
                &points,
                duration_ms,
                hold_ms,
                settle_ms,
                vw,
                vh,
                reply,
            ) {
                Ok(gesture) => {
                    self.qa.timeline.push(
                        "qa_act",
                        json!({
                            "action": gesture.action,
                            "dispatch": "slint",
                            "start": gesture.start,
                            "end": gesture.end,
                        }),
                    );
                    self.qa.active_gesture = Some(gesture);
                }
                Err((err, reply)) => {
                    log::warn!("qa.act rejected: {err}");
                    let _ = reply.send(Err(err));
                }
            }
        }
    }

    #[cfg(feature = "qa")]
    fn queue_qa_voice_start(
        &mut self,
        clear_tap: bool,
    ) -> Result<(Arc<ScriptedVoice>, QaVoiceStartAck), String> {
        if self.controller.is_voice_speaking()
            || self.qa.voice.as_ref().is_some_and(|voice| !voice.closed())
        {
            return Err("voice session already active".into());
        }
        let session = Arc::new(ScriptedVoice::default());
        session.push(VoiceEvent::SessionReady);
        let (reply, started) = tokio::sync::oneshot::channel();
        self.core_tx
            .send(CoreEvent::QaVoiceStart {
                session: session.clone(),
                clear_tap,
                reply,
            })
            .map_err(|_| "core stopped before starting scripted voice".to_string())?;
        self.qa.voice = Some(session.clone());
        Ok((session, started))
    }

    #[cfg(feature = "qa")]
    pub(super) fn handle_qa_voice_turn(
        &mut self,
        args: Value,
        mut reply: tokio::sync::oneshot::Sender<Result<Value, String>>,
    ) {
        let (session, started) =
            match self.queue_qa_voice_start(args["clear_tap"].as_bool().unwrap_or(true)) {
                Ok(startup) => startup,
                Err(err) => {
                    let _ = reply.send(Err(err));
                    return;
                }
            };
        let utterance = args["utterance"]
            .as_str()
            .unwrap_or("What time is it?")
            .to_string();
        let answer_text = args["reply"]
            .as_str()
            .unwrap_or("It is 8:45 PM.")
            .to_string();
        let speech_ms = args["speech_ms"].as_u64().unwrap_or(480).clamp(120, 3_500);
        let end_conversation = args["end_conversation"].as_bool().unwrap_or(true);
        let barge_in_stop = args["barge_in_stop"].as_bool().unwrap_or(false);
        let tool_call = args.get("tool_call").cloned();

        self.qa.timeline.push(
            "voice_turn",
            json!({ "utterance": utterance, "barge_in_stop": barge_in_stop }),
        );
        let core_tx = self.core_tx.clone();
        let player = self.player.clone();
        self.controller.tokio_rt.spawn(async move {
            if let Err(err) = wait_for_qa_voice_start(&session, started, &mut reply).await {
                let _ = reply.send(Err(err));
                return;
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
            session.push(VoiceEvent::InputTranscriptComplete(Some(utterance.clone())));
            if let Some(tc) = tool_call
                && let Some(tool_name) = tc["name"].as_str()
            {
                session.push(VoiceEvent::ToolCall {
                    call_id: "qa-voice-tool-1".into(),
                    name: tool_name.to_string(),
                    arguments: tc.get("arguments").cloned().unwrap_or_else(|| json!({})),
                });
                tokio::time::sleep(Duration::from_millis(90)).await;
            }
            session.push(VoiceEvent::OutputTranscript(answer_text.clone()));
            session.push(VoiceEvent::AudioPcm24k(
                crate::quack_qa::synthesize_speech_pcm24k(speech_ms),
            ));

            if barge_in_stop {
                tokio::time::sleep(Duration::from_millis((speech_ms / 2).max(120))).await;
                let _ = core_tx.send(CoreEvent::Ui(UiEvent::Stop));
                tokio::time::sleep(Duration::from_millis(220)).await;
            } else {
                tokio::time::sleep(Duration::from_millis(speech_ms + 160)).await;
                session.push(VoiceEvent::TurnComplete);
                if end_conversation {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    if !session.finish_if_interrupted() {
                        session.push(VoiceEvent::ToolCall {
                            call_id: "qa-voice-end".into(),
                            name: "conversation_end".into(),
                            arguments: json!({ "reason": "done" }),
                        });
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }

            let tap = player.tap_snapshot();
            let _ = reply.send(Ok(json!({
                "utterance": utterance,
                "reply": answer_text,
                "closed": session.closed(),
                "tool_responses": session.responses(),
                "audio_tap": tap,
            })));
        });
    }

    #[cfg(feature = "qa")]
    fn handle_qa_voice_step(
        &mut self,
        step: Option<&str>,
        mut reply: tokio::sync::oneshot::Sender<Result<Value, String>>,
    ) {
        if step == Some("start") {
            match self.queue_qa_voice_start(false) {
                Ok((session, started)) => {
                    self.controller.tokio_rt.spawn(async move {
                        let result = wait_for_qa_voice_start(&session, started, &mut reply).await;
                        let _ = reply.send(result.map(|()| json!({})));
                    });
                }
                Err(err) => {
                    let _ = reply.send(Err(err));
                }
            }
        } else {
            let _ = reply.send(self.qa_voice_step(step));
        }
    }

    #[cfg(feature = "qa")]
    fn qa_voice_step(&mut self, step: Option<&str>) -> Result<Value, String> {
        let voice = self.qa.voice.as_ref().ok_or("start the scripted session first")?;
        if voice.closed() {
            return Err("scripted voice session already closed".into());
        }
        match step {
            Some("thinking") => {
                voice.push(VoiceEvent::InputSpeechEnded);
                voice.push(VoiceEvent::InputTranscriptComplete(Some("What is the time?".into())));
            }
            Some("speaking") => {
                voice.push(VoiceEvent::OutputTranscript("It is 2:30 PM.".into()));
                voice.push(VoiceEvent::AudioPcm24k(vec![0; 4800]));
            }
            Some("finish") => {
                voice.push(VoiceEvent::TurnComplete);
                let _ = self.core_tx.send(CoreEvent::Ui(UiEvent::Stop));
            }
            _ => return Err("unknown QA voice step".into()),
        }
        Ok(json!({}))
    }

    #[cfg(feature = "qa")]
    pub(super) fn handle_qa_speak_audio(
        &mut self,
        args: Value,
        reply: tokio::sync::oneshot::Sender<Result<Value, String>>,
    ) {
        let wav_path = args["wav_path"].as_str().map(str::to_string);
        let wav_base64 = args["wav_base64"].as_str().map(str::to_string);
        if wav_path.is_none() && wav_base64.is_none() {
            let _ = reply.send(Err("qa.speak_audio requires wav_path or wav_base64".into()));
            return;
        }
        let wake_word = args["wake_word"].as_bool().unwrap_or(false);
        let wake_model = args["wake_model"].as_str().map(str::to_string);
        let room_noise = args["room_noise"].as_str().unwrap_or("none").to_string();
        if !matches!(room_noise.as_str(), "none" | "kitchen" | "airplay") {
            let _ = reply.send(Err(format!("unknown qa.speak_audio room_noise '{room_noise}'")));
            return;
        }
        let snr_db = args["snr_db"].as_f64().unwrap_or(12.0) as f32;
        let room_rt60_ms = args["room_rt60_ms"].as_u64().map(|v| v as u32);
        let mode = args["mode"].as_str().unwrap_or("live").to_string();
        if !matches!(mode.as_str(), "live" | "barge_in") {
            let _ = reply.send(Err(format!("unknown qa.speak_audio mode '{mode}'")));
            return;
        }
        let trailing_silence_ms = args["trailing_silence_ms"].as_u64().unwrap_or(1_200).min(10_000);
        let wait_idle_ms = args["wait_idle_ms"].as_u64().unwrap_or(0).min(15_000);

        let state_dir = self.controller.state_dir.clone();
        let character_dir = self.controller.character_dir.clone();
        let wake_detector_cfg = self.controller.wake_detector_cfg.clone();
        let wake_sensitivity = self.controller.wake_sensitivity_level();
        let core_tx = self.core_tx.clone();
        let player = self.player.clone();
        let timeline = self.qa.timeline.clone();
        let voice_speaking = Arc::clone(&self.controller.voice_speaking);

        timeline.push(
            "speak_audio_start",
            json!({
                "wake_word": wake_word,
                "room_noise": room_noise,
                "mode": mode,
                "trailing_silence_ms": trailing_silence_ms,
            }),
        );

        self.controller.tokio_rt.spawn(async move {
            let prep = tokio::task::spawn_blocking(move || -> Result<(Vec<i16>, Option<wakeword::WakeManager>), String> {
                let wav_bytes = if let Some(ref b64) = wav_base64 {
                    crate::quack_qa::base64_decode(b64)?
                } else if let Some(ref raw_path) = wav_path {
                    read_qa_input_file(Path::new(raw_path), 32 * 1024 * 1024)?
                } else {
                    return Err("qa.speak_audio requires wav_path or wav_base64".into());
                };
                let speech_16k = crate::quack_qa::parse_pcm16_wav_to_16k_mono(&wav_bytes)?;
                let room_pcm = crate::quack_qa::apply_qa_room_and_noise(
                    &speech_16k,
                    &room_noise,
                    snr_db,
                    room_rt60_ms,
                );
                let wake_mgr = if wake_word {
                    let meta = resolve_qa_wake_meta(
                        wake_model.as_deref(),
                        &state_dir,
                        &character_dir,
                    )?;
                    let slot = wakeword::WakeSlotSpec {
                        meta,
                        detector_cfg: wake_detector_cfg,
                        sensitivity: wake_sensitivity,
                    };
                    let mgr = wakeword::WakeManager::from_slots(&[slot], Duration::from_secs(2))
                        .map_err(|e| format!("init WakeManager: {e}"))?;
                    Some(mgr)
                } else {
                    None
                };
                Ok((room_pcm, wake_mgr))
            })
            .await;

            let (room_pcm, mut wake_mgr) = match prep {
                Ok(Ok(pair)) => pair,
                Ok(Err(e)) => {
                    let _ = reply.send(Err(e));
                    return;
                }
                Err(e) => {
                    let _ = reply.send(Err(format!("speak_audio prep failed: {e}")));
                    return;
                }
            };

            let mut wake_detected = false;
            let mut wake_score: Option<f32> = None;
            let mut wake_at_ms: Option<u64> = None;
            let mut frames_sent: u64 = 0;
            let mut frame_idx: u64 = 0;

            if let Some(ref mut mgr) = wake_mgr {
                let pre_roll_cap = mgr.recommended_pre_roll_frames().clamp(1, 28);
                let mut recent: std::collections::VecDeque<audio::CaptureFrame> =
                    std::collections::VecDeque::with_capacity(pre_roll_cap + 1);
                for raw_chunk in room_pcm.chunks(audio::FRAME_SAMPLES) {
                    let mut samples = Vec::with_capacity(audio::FRAME_SAMPLES);
                    samples.extend_from_slice(raw_chunk);
                    if samples.len() < audio::FRAME_SAMPLES {
                        samples.resize(audio::FRAME_SAMPLES, 0);
                    }
                    let level = audio::Level::of(&samples);
                    let frame = audio::CaptureFrame {
                        samples: Arc::from(samples),
                        index: frame_idx,
                        level,
                    };
                    frame_idx += 1;

                    if !wake_detected {
                        if recent.len() >= pre_roll_cap {
                            recent.pop_front();
                        }
                        recent.push_back(frame.clone());
                        match mgr.feed(&frame.samples) {
                            Ok(Some(det)) => {
                                wake_detected = true;
                                wake_score = Some(det.score);
                                wake_at_ms = Some(det.at.as_millis() as u64);
                                timeline.push(
                                    "speak_audio_wake",
                                    json!({
                                        "id": det.id,
                                        "score": det.score,
                                        "at_ms": wake_at_ms,
                                    }),
                                );
                                if core_tx.send(CoreEvent::QuackWakeDetected(det)).is_err() {
                                    break;
                                }
                                let mut send_failed = false;
                                for pre in recent.drain(..) {
                                    frames_sent += 1;
                                    if core_tx
                                        .send(CoreEvent::MicFrame {
                                            frame: pre,
                                            wake_preroll: true,
                                        })
                                        .is_err()
                                    {
                                        send_failed = true;
                                        break;
                                    }
                                }
                                if send_failed {
                                    break;
                                }
                            }
                            Ok(None) => {}
                            Err(e) => {
                                let _ = reply.send(Err(format!("WakeManager::feed: {e}")));
                                return;
                            }
                        }
                    } else {
                        frames_sent += 1;
                        if core_tx
                            .send(CoreEvent::MicFrame {
                                frame,
                                wake_preroll: false,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }

                if wake_detected {
                    let silence_chunks = (trailing_silence_ms / 20) as usize;
                    for _ in 0..silence_chunks {
                        let samples = vec![0i16; audio::FRAME_SAMPLES];
                        let level = audio::Level::of(&samples);
                        let frame = audio::CaptureFrame {
                            samples: Arc::from(samples),
                            index: frame_idx,
                            level,
                        };
                        frame_idx += 1;
                        frames_sent += 1;
                        if core_tx
                            .send(CoreEvent::MicFrame {
                                frame,
                                wake_preroll: false,
                            })
                            .is_err()
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            } else {
                if mode != "barge_in" {
                    let _ = core_tx.send(CoreEvent::Ui(UiEvent::Talk));
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
                for raw_chunk in room_pcm.chunks(audio::FRAME_SAMPLES) {
                    let mut samples = Vec::with_capacity(audio::FRAME_SAMPLES);
                    samples.extend_from_slice(raw_chunk);
                    if samples.len() < audio::FRAME_SAMPLES {
                        samples.resize(audio::FRAME_SAMPLES, 0);
                    }
                    let level = audio::Level::of(&samples);
                    let frame = audio::CaptureFrame {
                        samples: Arc::from(samples),
                        index: frame_idx,
                        level,
                    };
                    frame_idx += 1;
                    frames_sent += 1;
                    if core_tx
                        .send(CoreEvent::MicFrame {
                            frame,
                            wake_preroll: false,
                        })
                        .is_err()
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                let silence_chunks = (trailing_silence_ms / 20) as usize;
                for _ in 0..silence_chunks {
                    let samples = vec![0i16; audio::FRAME_SAMPLES];
                    let level = audio::Level::of(&samples);
                    let frame = audio::CaptureFrame {
                        samples: Arc::from(samples),
                        index: frame_idx,
                        level,
                    };
                    frame_idx += 1;
                    frames_sent += 1;
                    if core_tx
                        .send(CoreEvent::MicFrame {
                            frame,
                            wake_preroll: false,
                        })
                        .is_err()
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }

            if wait_idle_ms > 0 {
                let deadline = Instant::now() + Duration::from_millis(wait_idle_ms);
                tokio::time::sleep(Duration::from_millis(50)).await;
                while voice_speaking.load(Ordering::Acquire) && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }

            let tap = player.tap_snapshot();
            timeline.push(
                "speak_audio_done",
                json!({
                    "wake_detected": wake_detected,
                    "frames_sent": frames_sent,
                }),
            );
            let _ = reply.send(Ok(json!({
                "ok": true,
                "wake_detected": wake_detected,
                "wake_score": wake_score,
                "wake_at_ms": wake_at_ms,
                "frames_sent": frames_sent,
                "duration_ms": frames_sent * 20,
                "audio_tap": tap,
            })));
        });
    }

    #[cfg(feature = "qa")]
    pub(super) fn handle_qa_play_external_media(
        &mut self,
        screen: &impl Screen,
        args: Value,
        reply: tokio::sync::oneshot::Sender<Result<Value, String>>,
    ) {
        let action = args["action"].as_str().unwrap_or("status");
        match action {
            "airplay_audio" => {
                self.ensure_silent_qa_lease(120);
                self.stop_qa_external_media();
                let title = args["title"].as_str().unwrap_or("Golden Hour").to_string();
                let artist = args["artist"].as_str().unwrap_or("Quack Quartet").to_string();
                let album = args["album"].as_str().unwrap_or("Midnight Counter").to_string();
                let open_fullscreen = args["open_fullscreen"].as_bool().unwrap_or(true);
                let duration_ms = args["duration_ms"].as_u64().unwrap_or(210_000);

                self.controller.runtime.ctx.music.ingest_receiver_state(
                    "airplay_qa",
                    quack_agent::music::MusicProviderKind::AppleMusic,
                    "AirPlay",
                    &title,
                    &artist,
                    Some(album.clone()),
                    None,
                    true,
                    0,
                    Some(duration_ms),
                    0,
                    quack_agent::music::ClockConfidence::Exact,
                    None,
                );
                self.last_music_artwork = None;
                self.music_cover_rx = None;
                self.music_cover = Some(Image::from_rgba8(make_qa_gradient_buffer(240, 240)));
                self.music_cover_dirty = true;
                let clip = Clip::tones(
                    &[(261.63, 450), (329.63, 450), (392.0, 450), (523.25, 500)],
                    50,
                    0.25,
                );
                self.qa.external_media_source = self.player.play_looping_clip(&clip).ok();
                if open_fullscreen {
                    screen.set_page("airplay");
                }
                self.project(screen);
                self.qa.timeline.push(
                    "play_external_media",
                    json!({ "action": "airplay_audio", "title": title, "artist": artist }),
                );
                let _ = reply.send(Ok(json!({
                    "ok": true,
                    "action": "airplay_audio",
                    "title": title,
                    "artist": artist,
                    "album": album,
                    "loop_source_active": self.qa.external_media_source.is_some(),
                    "audio_tap": self.player.tap_snapshot(),
                })));
            }
            "airplay_video" => {
                self.ensure_silent_qa_lease(120);
                self.stop_qa_external_media();
                let open_fullscreen = args["open_fullscreen"].as_bool().unwrap_or(true);
                let _ = self.core_tx.send(CoreEvent::Music(
                    crate::airplay::MusicEvent::MirrorTransport(Some(crate::airplay::VideoTransport {
                        session: 1,
                        position: 12.0,
                        duration: 180.0,
                        seekable: true,
                        playing: true,
                    })),
                ));
                let clip = Clip::tones(
                    &[(293.66, 450), (369.99, 450), (440.0, 450), (587.33, 500)],
                    50,
                    0.25,
                );
                self.qa.external_media_source = self.player.play_looping_clip(&clip).ok();
                if open_fullscreen {
                    screen.set_page("mirror");
                }
                self.project(screen);
                self.qa.timeline.push(
                    "play_external_media",
                    json!({ "action": "airplay_video" }),
                );
                let _ = reply.send(Ok(json!({
                    "ok": true,
                    "action": "airplay_video",
                    "loop_source_active": self.qa.external_media_source.is_some(),
                    "audio_tap": self.player.tap_snapshot(),
                })));
            }
            "youtube" => {
                let browse_only = args["browse"].as_bool().unwrap_or(false);
                let title = args["title"].as_str();
                let artist = args["artist"].as_str();
                let open_fullscreen = args["open_fullscreen"].as_bool().unwrap_or(true);
                let pb = self.seed_qa_youtube(
                    screen,
                    !browse_only,
                    20,
                    title,
                    artist,
                    open_fullscreen,
                );
                self.project(screen);
                self.qa.timeline.push(
                    "play_external_media",
                    json!({
                        "action": "youtube",
                        "browse": browse_only,
                        "title": pb.title.clone().unwrap_or_default(),
                    }),
                );
                let _ = reply.send(Ok(json!({
                    "ok": true,
                    "action": "youtube",
                    "active": true,
                    "playing": !browse_only,
                    "browse_count": self.controller.runtime.ctx.youtube.last_results().len(),
                    "title": pb.title.unwrap_or_default(),
                    "position_secs": pb.position_secs,
                    "duration_secs": pb.duration_secs,
                    "loop_source_active": self.qa.external_media_source.is_some(),
                    "audio_tap": self.player.tap_snapshot(),
                })));
            }
            "stop" => {
                self.stop_qa_external_media();
                self.qa.youtube_frame = None;
                self.controller.stop_local_music();
                self.controller.set_airplay_music(None);
                self.quack_music_active = false;
                screen.set_music(None);
                screen.set_music_cover(None, false);
                screen.set_music_lyrics_open(false);
                screen.set_music_lyrics_available(false);
                screen.set_music_lyrics_plain(false, "");
                screen.set_music_lyrics("", "", "", "");
                let rev = self.controller.stop_youtube_receiver();
                self.last_youtube_stop_revision = self.last_youtube_stop_revision.max(rev);
                let _ = self.core_tx.send(CoreEvent::QaMirror(None));
                self.project(screen);
                self.qa.timeline.push("play_external_media", json!({ "action": "stop" }));
                let _ = reply.send(Ok(json!({ "ok": true, "action": "stop", "playing": false })));
            }
            "status" => {
                let _ = reply.send(Ok(json!({
                    "ok": true,
                    "music_active": self.quack_music_active,
                    "youtube_active": crate::ui::webview::youtube_active(),
                    "mirror_active": screen.get_mirror_active(),
                    "loop_source_active": self
                        .qa
                        .external_media_source
                        .is_some_and(|id| self.player.is_active(id)),
                    "audio_tap": self.player.tap_snapshot(),
                })));
            }
            other => {
                let _ = reply.send(Err(format!("unknown qa.play_external_media action '{other}'")));
            }
        }
    }

    #[cfg(feature = "qa")]
    fn qa_locale(&self) -> Option<locale::Locale> {
        let lang = self.controller.runtime.ctx.locale().ui_language;
        let candidates = [
            locale::repo_locales(),
            PathBuf::from("/work/locales"),
            PathBuf::from("/usr/share/quack/locales"),
        ];
        for dir in candidates {
            if dir.is_dir()
                && let Ok(loc) = locale::load_or_english(&dir, &lang)
            {
                return Some(loc);
            }
        }
        None
    }

    #[cfg(feature = "qa")]
    fn qa_mic_off_line(&self) -> String {
        self.qa_locale()
            .map(|l| l.text("mic_off_line").to_string())
            .filter(|s| !s.is_empty() && s != "mic_off_line")
            .unwrap_or_else(|| "Microphone off".to_string())
    }

    #[cfg(feature = "qa")]
    fn qa_current_date_line(&self) -> Option<String> {
        let loc = self.qa_locale()?;
        // SAFETY: time(NULL) and localtime_r write only into the zeroed stack `tm`.
        let (wday, day, month) = unsafe {
            let t = libc::time(std::ptr::null_mut());
            let mut tm: libc::tm = std::mem::zeroed();
            libc::localtime_r(&t, &mut tm);
            (
                tm.tm_wday.max(0) as usize,
                tm.tm_mday.max(1) as u32,
                tm.tm_mon.max(0) as usize,
            )
        };
        Some(loc.date(wday, day, month))
    }
}

#[cfg(feature = "qa")]
async fn wait_for_qa_voice_start(
    session: &ScriptedVoice,
    started: QaVoiceStartAck,
    reply: &mut tokio::sync::oneshot::Sender<Result<Value, String>>,
) -> Result<(), String> {
    let result = tokio::select! {
        result = started => result.unwrap_or_else(|_| Err("core stopped before confirming scripted voice".into())),
        _ = reply.closed() => Err("scripted voice request cancelled".into()),
    };
    if result.is_err() {
        let _ = session.close().await;
    }
    result
}

#[cfg(feature = "qa")]
pub(super) fn qa_wait_duration(args: &Value) -> Duration {
    Duration::from_millis(args["timeout_ms"].as_u64().unwrap_or(3_500).clamp(50, 12_000))
}

#[cfg(feature = "qa")]
pub(super) fn qa_reply_timeout(name: &str, args: &Value) -> Duration {
    // Allow the UI to receive work and publish a result after the command's own deadline.
    let dispatch = Duration::from_secs(2);
    match name {
        "qa.wait_for" => qa_wait_duration(args) + dispatch,
        "qa.record" | "qa.record_av" if args["action"] == "stop" => Duration::from_secs(29),
        "qa.screenshot" | "qa.audit_layout" => Duration::from_secs(10),
        "qa.audio_tap" if args["action"] == "save_wav" => Duration::from_secs(10),
        "qa.speak_audio" => Duration::from_secs(45),
        "qa.play_external_media" => Duration::from_secs(5),
        // Evdev can hold for 3 seconds and settle for 2 seconds.
        "qa.act" if args["action"] != "key" => Duration::from_secs(5) + dispatch,
        "qa.voice_turn" => Duration::from_secs(5) + dispatch,
        "qa.weather" | "qa.events" | "qa.mic" => dispatch,
        _ => dispatch,
    }
}

#[cfg(feature = "qa")]
#[derive(Clone)]
pub(super) struct QaTimeline {
    inner: Arc<Mutex<QaTimelineInner>>,
}

#[cfg(feature = "qa")]
struct QaTimelineInner {
    origin: Instant,
    events: std::collections::VecDeque<Value>,
}

#[cfg(feature = "qa")]
impl Default for QaTimeline {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(QaTimelineInner {
                origin: Instant::now(),
                events: std::collections::VecDeque::with_capacity(64),
            })),
        }
    }
}

#[cfg(feature = "qa")]
impl QaTimeline {
    pub(super) fn reset(&self) {
        let mut g = self.inner.lock().unwrap();
        g.origin = Instant::now();
        g.events.clear();
    }

    pub(super) fn push(&self, kind: &str, detail: Value) {
        let mut g = self.inner.lock().unwrap();
        if g.events.len() >= 2048 {
            g.events.pop_front();
        }
        let elapsed_ms = g.origin.elapsed().as_millis() as u64;
        g.events.push_back(json!({
            "elapsed_ms": elapsed_ms,
            "kind": kind,
            "detail": detail,
        }));
    }

    pub(super) fn snapshot(&self) -> Vec<Value> {
        self.inner.lock().unwrap().events.iter().cloned().collect()
    }
}

#[cfg(feature = "qa")]
#[derive(Default)]
pub(super) struct QaDriverState {
    pub(super) voice: Option<Arc<ScriptedVoice>>,
    pub(super) lease: Option<QaLeaseState>,
    pub(super) refs: HashMap<String, [f32; 4]>,
    pub(super) elements: Vec<Value>,
    pub(super) active_gesture: Option<crate::quack_qa::PacedGesture>,
    pub(super) waiters: Vec<QaWaiter>,
    pub(super) recording: Option<QaRecording>,
    pub(super) last_touch: Option<crate::quack_qa::TouchMark>,
    pub(super) last_ui_tick_ms: f64,
    pub(super) mic_overridden: bool,
    pub(super) date_overridden: bool,
    pub(super) timeline: QaTimeline,
    pub(super) last_timeline_page: String,
    pub(super) last_timeline_state: String,
    pub(super) external_media_source: Option<SourceId>,
    youtube_audio_stop_revision: Option<u64>,
    pub(super) youtube_frame: Option<(slint::Image, u32, u32)>,
}

impl QuackUiDriver {
    #[cfg(feature = "qa")]
    fn stop_qa_external_media(&mut self) {
        self.qa.youtube_audio_stop_revision = None;
        if let Some(id) = self.qa.external_media_source.take() {
            self.player.stop(id);
        }
    }

    #[cfg(feature = "qa")]
    pub(super) fn seed_qa_youtube(
        &mut self,
        screen: &impl Screen,
        start_playing: bool,
        position_secs: u64,
        title_override: Option<&str>,
        artist_override: Option<&str>,
        open_fullscreen: bool,
    ) -> quack_agent::youtube::YouTubePlaybackState {
        self.ensure_silent_qa_lease(120);
        self.stop_qa_external_media();
        let mut videos = quack_agent::youtube::FixtureYouTubeProvider::default_videos();
        let active = if start_playing {
            let mut v = videos[1].clone();
            if let Some(t) = title_override.map(str::trim).filter(|s| !s.is_empty()) {
                v.title = t.to_string();
                videos[1].title = t.to_string();
            }
            if let Some(a) = artist_override.map(str::trim).filter(|s| !s.is_empty()) {
                v.channel = a.to_string();
                videos[1].channel = a.to_string();
            }
            v.duration_secs = v.duration_secs.max(180);
            Some((v, position_secs))
        } else {
            None
        };
        let up_next: Vec<_> = videos
            .iter()
            .filter(|v| active.as_ref().is_none_or(|(a, _)| a.video_id != v.video_id))
            .cloned()
            .collect();

        let frame_img = Image::from_rgba8(make_qa_gradient_buffer(640, 360));
        self.qa.youtube_frame = Some((frame_img, 640, 360));

        let youtube = &self.controller.runtime.ctx.youtube;
        youtube.set_browse_category("All");
        let pb = youtube.seed_qa_state(videos, active, up_next);
        self.last_youtube_stop_revision = youtube.stop_revision();
        crate::ui::webview::qa_set_youtube_active(start_playing);
        self.last_youtube_webview_active = start_playing;

        if start_playing {
            let clip = Clip::tones(
                &[(220.0, 450), (277.18, 450), (329.63, 450), (440.0, 500)],
                50,
                0.25,
            );
            self.qa.external_media_source = self.player.play_looping_clip(&clip).ok();
            self.qa.youtube_audio_stop_revision = self.qa.external_media_source.map(|_| self.last_youtube_stop_revision);
        }

        let _ = self.controller.runtime.ctx.settings.set_active_app("youtube");
        if open_fullscreen {
            screen.set_page("youtube");
        }
        pb
    }
}

#[cfg(feature = "qa")]
pub(super) struct QaLeaseState {
    pub(super) audible: bool,
    pub(super) expires_at: Instant,
    pub(super) saved_settings: quack_agent::state::DeviceSettings,
}

#[cfg(feature = "qa")]
pub(super) struct QaRecording {
    pub(super) started: Instant,
    pub(super) last_capture: Instant,
    pub(super) interval: Duration,
    pub(super) max_frames: usize,
    pub(super) native_res: bool,
    pub(super) frames: Vec<crate::quack_qa::RecordedFrame>,
}

#[cfg(feature = "qa")]
pub(super) struct QaWaiter {
    pub(super) expected: Value,
    pub(super) started: Instant,
    pub(super) deadline: Instant,
    pub(super) reply: tokio::sync::oneshot::Sender<Result<Value, String>>,
}

#[cfg(feature = "qa")]
fn value_matches_predicate(actual: Option<&Value>, expected: &Value) -> bool {
    if let Some(pred_obj) = expected.as_object()
        && !pred_obj.is_empty()
        && pred_obj.keys().all(|k| k.starts_with('$'))
    {
        let actual_val = actual.unwrap_or(&Value::Null);
        for (op, target) in pred_obj {
            let ok = match op.as_str() {
                "$ne" => actual_val != target,
                "$gte" => actual_val
                    .as_f64()
                    .zip(target.as_f64())
                    .is_some_and(|(a, b)| a >= b),
                "$lte" => actual_val
                    .as_f64()
                    .zip(target.as_f64())
                    .is_some_and(|(a, b)| a <= b),
                "$contains" => match (actual_val, target) {
                    (Value::String(hay), Value::String(needle)) => hay.contains(needle.as_str()),
                    (Value::Array(arr), item) => arr.contains(item),
                    _ => false,
                },
                "$in" => target
                    .as_array()
                    .is_some_and(|arr| arr.iter().any(|item| item == actual_val)),
                _ => false,
            };
            if !ok {
                return false;
            }
        }
        return true;
    }
    actual == Some(expected)
}

#[cfg(feature = "qa")]
impl QaWaiter {
    pub(super) fn matches(&self, snap: &Value, settled: bool) -> bool {
        let Some(obj) = self.expected.as_object() else {
            return true;
        };
        for (k, v) in obj {
            if k == "timeout_ms" {
                continue;
            }
            if k == "settled" {
                if v.as_bool() == Some(true) && !settled {
                    return false;
                }
                continue;
            }
            if !value_matches_predicate(snap.get(k), v) {
                return false;
            }
        }
        true
    }
}

#[cfg(feature = "qa")]
fn make_qa_gradient_buffer(cw: u32, ch: u32) -> slint::SharedPixelBuffer<slint::Rgba8Pixel> {
    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(cw, ch);
    let pixels = buf.make_mut_slice();
    for y in 0..ch {
        for x in 0..cw {
            let r = (24 + (x * 180 / cw.max(1))) as u8;
            let g = (38 + (y * 140 / ch.max(1))) as u8;
            let b = (72 + ((cw - x) * 90 / cw.max(1))) as u8;
            pixels[(y * cw + x) as usize] = slint::Rgba8Pixel { r, g, b, a: 255 };
        }
    }
    buf
}

#[cfg(feature = "qa")]
fn validate_qa_input_file(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("QA input path must not be empty".into());
    }
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!(
            "QA input path {} must not contain '..'",
            path.display()
        ));
    }
    if !path.is_absolute() {
        return Err(format!(
            "QA input path {} must be absolute",
            path.display()
        ));
    }
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("cannot stat QA input {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "QA input path {} must be a regular non-symlink file",
            path.display()
        ));
    }
    Ok(())
}

#[cfg(feature = "qa")]
fn read_qa_input_file(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    validate_qa_input_file(path)?;
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("cannot stat QA input {}: {e}", path.display()))?;
    if meta.len() > max_bytes {
        return Err(format!(
            "QA input {} exceeds max size ({} bytes)",
            path.display(),
            max_bytes
        ));
    }
    std::fs::read(path).map_err(|e| format!("read QA input {}: {e}", path.display()))
}

#[cfg(feature = "qa")]
fn resolve_qa_wake_meta(
    explicit: Option<&str>,
    state_dir: &Path,
    character_dir: &Path,
) -> Result<wakeword::WakeModelMeta, String> {
    if let Some(raw) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(raw);
        validate_qa_input_file(&p)?;
        if p.extension().and_then(|e| e.to_str()) == Some("qwake") {
            let pack = wakeword::find_whisper_wake_pack(Some(state_dir), Some(character_dir))
                .ok_or_else(|| "WhisperWake pack not found for explicit .qwake probe".to_string())?;
            return wakeword::inspect_qwake_entry(&p, &pack.encoder_path, None, false, true)
                .ok_or_else(|| format!("invalid WhisperWake probe at {}", p.display()));
        }
        return wakeword::inspect_mww_manifest(&p, true)
            .ok_or_else(|| format!("invalid microWakeWord manifest at {}", p.display()));
    }
    let pack = wakeword::find_whisper_wake_pack(Some(state_dir), Some(character_dir))
        .ok_or_else(|| "WhisperWake pack not found (set QUACK_WHISPER_WAKE_PACK)".to_string())?;
    let probe_path = pack.presets_dir.join("hey_quack.qwake");
    wakeword::inspect_qwake_entry(&probe_path, &pack.encoder_path, None, false, true)
        .ok_or_else(|| format!("missing or invalid WhisperWake probe at {}", probe_path.display()))
}

#[cfg(any(test, feature = "qa"))]
pub(super) fn validate_qa_output_path(path: &Path, state_dir: &Path) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Err("QA output path must not be empty".into());
    }
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!(
            "QA output path {} must not contain '..'",
            path.display()
        ));
    }
    if !path.is_absolute() {
        return Err(format!(
            "QA output path {} must be absolute",
            path.display()
        ));
    }
    if path.is_symlink() {
        return Err(format!(
            "QA output path {} must not be a symlink",
            path.display()
        ));
    }

    let mut allowed_roots: Vec<PathBuf> = Vec::new();
    if let Ok(canon) = std::fs::canonicalize(std::env::temp_dir()) {
        allowed_roots.push(canon);
    }
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR")
        && !runtime_dir.is_empty()
        && let Ok(canon) = std::fs::canonicalize(PathBuf::from(runtime_dir))
    {
        allowed_roots.push(canon);
    }
    if let Ok(canon) = std::fs::canonicalize(state_dir) {
        allowed_roots.push(canon);
    }
    if allowed_roots.is_empty() {
        return Err("no valid QA output root directories exist".into());
    }

    let mut existing_ancestor: Option<&Path> = None;
    for anc in path.ancestors() {
        if std::fs::symlink_metadata(anc).is_ok() {
            existing_ancestor = Some(anc);
            break;
        }
    }
    let Some(ancestor) = existing_ancestor else {
        return Err(format!(
            "QA output path {} has no existing ancestor",
            path.display()
        ));
    };
    let canon_ancestor = std::fs::canonicalize(ancestor).map_err(|e| {
        format!(
            "cannot resolve QA output path ancestor {}: {e}",
            ancestor.display()
        )
    })?;
    if !allowed_roots
        .iter()
        .any(|root| canon_ancestor.starts_with(root))
    {
        return Err(format!(
            "QA output path {} is outside allowed scratch/state directories",
            path.display()
        ));
    }

    let suffix = path.strip_prefix(ancestor).map_err(|_| {
        format!(
            "QA output path {} failed ancestor prefix check",
            path.display()
        )
    })?;
    Ok(canon_ancestor.join(suffix))
}

pub(super) fn utc_rfc3339_from_unix(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    // Howard Hinnant's civil-from-days algorithm (exact proleptic Gregorian).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

pub(super) fn utc_now_from_system_time<T: serde::de::DeserializeOwned>() -> T {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let rfc3339 = utc_rfc3339_from_unix(secs);
    serde_json::from_value(Value::String(rfc3339)).expect("valid RFC3339 UTC timestamp")
}

#[cfg(feature = "qa")]
fn find_element_by_label<'a>(elements: &'a [Value], want_label: &str) -> Option<&'a Value> {
    let needle = want_label.to_ascii_lowercase();
    let rank = |el: &Value| -> Option<u8> {
        let label = el["label"].as_str().map(str::to_ascii_lowercase);
        let value = el["value"].as_str().map(str::to_ascii_lowercase);
        let exact = label.as_deref() == Some(needle.as_str())
            || value.as_deref() == Some(needle.as_str());
        let contains = exact
            || label.as_deref().is_some_and(|l| l.contains(&needle))
            || value.as_deref().is_some_and(|v| v.contains(&needle));
        if !contains {
            return None;
        }
        let interactive = el["role"].as_str().is_some_and(|r| {
            matches!(
                r,
                "Button" | "Checkbox" | "Switch" | "Slider" | "Spinbox" | "Tab" | "ListItem"
            )
        }) || el["type"].as_str() == Some("TouchArea");
        Some(match (exact, interactive) {
            (true, true) => 0,
            (true, false) => 1,
            (false, true) => 2,
            (false, false) => 3,
        })
    };
    elements
        .iter()
        .filter_map(|el| rank(el).map(|r| (r, el)))
        .min_by_key(|(r, _)| *r)
        .map(|(_, el)| el)
}

#[cfg(all(test, feature = "qa"))]
mod qa_label_tests {
    use super::find_element_by_label;
    use serde_json::json;

    #[test]
    fn label_lookup_prefers_exact_interactive_control_over_earlier_status_text() {
        let elements = vec![
            json!({"ref": "@e1", "role": "Text", "label": "Focus · Do Not Disturb"}),
            json!({"ref": "@e2", "role": "Button", "label": "Focus"}),
            json!({"ref": "@e3", "role": "Text", "label": "Focus"}),
        ];
        assert_eq!(find_element_by_label(&elements, "Focus").unwrap()["ref"], "@e2");
        assert_eq!(
            find_element_by_label(&elements, "Do Not Disturb").unwrap()["ref"],
            "@e1"
        );
    }

    #[test]
    fn qa_waiter_matches_scalars_and_predicates() {
        let snap = json!({
            "page": "music",
            "state": "speaking",
            "volume": 55,
            "voice_answer": "The kitchen light is now on.",
            "spoken_languages": ["en", "he"],
            "meta": { "nested": 1 }
        });

        let make_waiter = |expected: serde_json::Value| {
            let (tx, _rx) = tokio::sync::oneshot::channel();
            super::QaWaiter {
                expected,
                started: std::time::Instant::now(),
                deadline: std::time::Instant::now(),
                reply: tx,
            }
        };

        // Scalar equality and settled check preserved
        assert!(make_waiter(json!({ "page": "music", "settled": true })).matches(&snap, true));
        assert!(!make_waiter(json!({ "page": "music", "settled": true })).matches(&snap, false));
        assert!(!make_waiter(json!({ "page": "clock" })).matches(&snap, true));

        // $ne
        assert!(make_waiter(json!({ "state": { "$ne": "idle" } })).matches(&snap, true));
        assert!(!make_waiter(json!({ "state": { "$ne": "speaking" } })).matches(&snap, true));

        // $gte and $lte (single and combined)
        assert!(make_waiter(json!({ "volume": { "$gte": 50, "$lte": 60 } })).matches(&snap, true));
        assert!(!make_waiter(json!({ "volume": { "$gte": 60 } })).matches(&snap, true));
        assert!(!make_waiter(json!({ "volume": { "$lte": 50 } })).matches(&snap, true));

        // $contains (string substring and array membership)
        assert!(make_waiter(json!({ "voice_answer": { "$contains": "kitchen light" } })).matches(&snap, true));
        assert!(!make_waiter(json!({ "voice_answer": { "$contains": "bedroom" } })).matches(&snap, true));
        assert!(make_waiter(json!({ "spoken_languages": { "$contains": "he" } })).matches(&snap, true));
        assert!(!make_waiter(json!({ "spoken_languages": { "$contains": "fr" } })).matches(&snap, true));

        // $in
        assert!(make_waiter(json!({ "state": { "$in": ["listening", "speaking"] } })).matches(&snap, true));
        assert!(!make_waiter(json!({ "state": { "$in": ["idle", "thinking"] } })).matches(&snap, true));

        // Non-predicate literal object equality fallback
        assert!(make_waiter(json!({ "meta": { "nested": 1 } })).matches(&snap, true));
        assert!(!make_waiter(json!({ "meta": { "nested": 2 } })).matches(&snap, true));
    }
}

#[cfg(all(test, feature = "qa", feature = "fbdev"))]
mod hardware_voice_portrait_tests {
    use super::*;
    use crate::core::{Core, CoreConfig, Deps, MicControl, MicMode};
    use crate::ui::renderer::{Kind, prepare_fb};

    fn portrait_tray_swipe(window: &slint::Window) {
        crate::quack_qa::touch(window, &[[400.0, 18.0], [400.0, 310.0]]).unwrap();
    }

    #[test]
    fn hardware_canary_scripted_voice_and_portrait_swipe_with_mic_switch_off() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = temp.path().display().to_string();
        config.quack.api_key_env = "QUACK_TEST_HARDWARE_CANARY_MISSING_VOICE_KEY".into();
        let controller = QuackApplianceController::from_config(&config).unwrap();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &prepared.screen;
        screen.set_still(true);
        Screen::set_page(screen, "home");
        Screen::set_state(screen, "home");

        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let player = Player::headless(48_000);
        let mic = Arc::new(MicControl::default());
        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player: player.clone(),
                ui: ui_tx,
                mic: mic.clone(),
                audio: None,
                timers: crate::timers::Timers::in_memory(),
                alarms: crate::alarms::Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            controller.clone(),
            core_tx.clone(),
        );
        let mut driver = QuackUiDriver::new(controller, player.clone(), core_tx);
        core.handle(CoreEvent::MicSwitch { on: false, initial: true });
        assert_eq!(mic.mode(), MicMode::Off);
        assert!(!ui_rx.try_iter().any(|command| command == UiCommand::MicSwitch(false)));

        let (reply, mut response) = tokio::sync::oneshot::channel();
        driver.handle_qa_request(screen, crate::quack_qa::Request {
            name: "qa.voice_turn".into(),
            args: json!({"speech_ms": 520, "end_conversation": true}),
            reply,
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let result = loop {
            while let Ok(event) = core_rx.try_recv() {
                core.handle(event);
            }
            let (pcm, events) = player.render_frames_with_events(960, 2);
            assert!(pcm.iter().all(|sample| *sample == 0), "silent QA leaked PCM");
            assert_eq!(mic.mode(), MicMode::Off);
            for event in events {
                core.handle(CoreEvent::Audio(event));
            }
            match response.try_recv() {
                Ok(result) => break result.unwrap(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                    assert!(Instant::now() < deadline, "the scripted turn did not reply");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("scripted turn response: {err}"),
            }
        };

        // The renderer applies the same MicSwitch command via its timed HUD.
        let showed_mic_hud = ui_rx.try_iter().any(|command| command == UiCommand::MicSwitch(false));
        Screen::set_mic_hud(screen, showed_mic_hud, false, "Microphone off");
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(800, 1280));
        assert!(driver.qa_snapshot(screen)["portrait"] == true);
        portrait_tray_swipe(screen.window());
        let opened_after_voice = driver.qa_snapshot(screen)["control_open"] == true;
        let frames = result["audio_tap"]["nonzero_frames"].as_u64().unwrap();
        assert_eq!(
            (result["closed"].as_bool(), frames > 2000, showed_mic_hud, opened_after_voice),
            (Some(true), true, false, true),
            "scripted voice had {frames} nonzero frames"
        );

        // Negative control: a real Talk press must still show the hardware mute HUD,
        // and that full-screen dialog takes the very same swipe.
        screen.set_control_open(false);
        core.handle(CoreEvent::Ui(UiEvent::Talk));
        assert_eq!(mic.mode(), MicMode::Off);
        assert!(ui_rx.try_iter().any(|command| command == UiCommand::MicSwitch(false)));
        Screen::set_mic_hud(screen, true, false, "Microphone off");
        portrait_tray_swipe(screen.window());
        assert!(driver.qa_snapshot(screen)["control_open"] == false);
    }
}
