// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Runtime-to-Slint screen projection and enum/view formatting helpers.

use super::*;

impl QuackApplianceController {
    /// Project the current runtime state onto a Slint screen.
    pub fn sync_runtime_to_screen(&self, screen: &impl Screen) {
        self.project_runtime_to_screen(screen, None, false);
        let ctx = &self.runtime.ctx;
        let query = self.sounds_library_query();
        Self::project_sound_library(
            screen,
            ctx.sounds.list_packs(),
            &HashMap::new(),
            &ctx.locale(),
            &query,
        );
    }

    pub(super) fn project_runtime_to_screen(
        &self,
        screen: &impl Screen,
        sound_image: Option<(&str, &Image)>,
        live_driver: bool,
    ) {
        let ctx = &self.runtime.ctx;
        let settings = ctx.settings.get();
        let undo_depth = ctx.settings.undo_depth();
        let ha_configured = self.runtime.home_configured();

        // 1. Settings, clock face, launcher mode (Grid-only), Focus, volume, and Quack Settings page.
        let ui_clock_face = clock_face_to_ui(settings.clock_face);
        let ui_launcher = "grid";
        let focus = settings.focus_mode;

        screen.set_ha_configured(ha_configured);
        screen.set_cameras_available(ctx.cameras.lock().unwrap().has_cameras());
        screen.set_clock_face(ui_clock_face);
        screen.set_accent_preset(settings.accent.as_str());
        screen.set_palette(settings.accent.palette_id());
        screen.set_ui_language(&quack_agent::state::normalize_lang_tag(&ctx.locale().ui_language));
        screen.set_apps_layout(ui_launcher);
        if !live_driver {
            screen.set_night(focus.is_sleep(), "", false);
            screen.set_dnd(focus.is_quiet(), crate::ui::focus_line(focus));
        }
        screen.set_volume_level(settings.volume);

        let cal_status = if ctx.calendar.is_linked() {
            "Linked"
        } else {
            "Not linked"
        };
        let ha_status = if !ha_configured {
            "Not configured"
        } else if ctx.home_refresh_failed() {
            "Offline"
        } else if ctx.has_home_snapshot() {
            "Connected"
        } else {
            "Connecting"
        };
        // A sender may announce itself before the first audio or video frame.
        let connecting = self.airplay_music.lock().unwrap().as_ref()
            .is_some_and(|session| !session.source.is_empty() && !session.is_audio_session());
        let airplay_status = if connecting && !screen.get_mirror_active() {
            "Connecting"
        } else if self.airplay_hls_enabled {
            "HLS ready"
        } else {
            "Off"
        };

        let wake_models = self.available_wake_models();
        let active_wakes = self.active_wake_models();
        let max_wake = self
            .wake_cfg
            .max_active
            .clamp(1, wakeword::MAX_ACTIVE_WAKE_WORDS);
        let wake_word_label = crate::wake_models::format_active_wake_summary(&active_wakes);
        let wake_word_switchable = true;
        let wake_word_subtitle = if active_wakes.is_empty() {
            "Tap to record".to_string()
        } else {
            format!("{} of {max_wake} active", active_wakes.len())
        };

        let active_ids: std::collections::HashSet<&str> =
            active_wakes.iter().map(|m| m.id.as_str()).collect();
        let wake_items: Vec<WakeWordItemView> = wake_models
            .iter()
            .map(|m| WakeWordItemView {
                id: m.id.clone(),
                phrase: m.phrase.clone(),
                subtitle: m.household_subtitle(),
                active: active_ids.contains(m.id.as_str()),
                user_recorded: m.user_recorded,
                can_add_voice: m.user_recorded && m.voice_clusters < wakeword::MAX_VOICE_CLUSTERS,
                read_only: m.read_only,
            })
            .collect();
        screen.set_wake_words_page(&WakeWordsPageView {
            items: wake_items,
            active_count: active_wakes.len() as i32,
            max_active: max_wake as i32,
            sensitivity: self.wake_sensitivity_level().as_str().to_string(),
            wake_chime: self.wake_chime(),
            thinking_chime: settings.thinking_chime,
            conversation_end_chime: settings.conversation_end_chime,
            toast: self.active_wake_toast(),
        });

        if let Some(enroll) = self.wake_enroll_controller() {
            let snap = enroll.snapshot();
            screen.set_wake_enroll(&WakeEnrollView {
                open: snap.open,
                step: snap.step,
                phase: snap.phase,
                phrase: snap.phrase,
                status_title: snap.status_title,
                feedback: snap.feedback,
                feedback_error: snap.feedback_is_error,
                takes_done: snap.takes_done,
                takes_total: snap.takes_total,
                voice_clusters: snap.voice_clusters,
                can_add_voice: snap.can_add_voice,
                test_hits: snap.test_hits,
                heard_flash: snap.heard_flash,
                can_save: snap.can_save,
                selected_preset: snap.selected_preset_index,
                custom_selected: snap.custom_selected,
                presets: snap
                    .presets
                    .into_iter()
                    .map(|p| WakePresetItemView {
                        language_code: p.language_code,
                        language_label: p.language_label,
                        phrase: p.phrase,
                    })
                    .collect(),
                wave: snap.wave,
            });
        } else {
            screen.set_wake_enroll(&WakeEnrollView::default());
        }
        let orientation_snap = ctx.orientation_snapshot();
        let ui_lang_norm = quack_agent::state::normalize_lang_tag(&ctx.locale().ui_language);
        let usage_snap = ctx.api_usage.summary();
        let api_usage_summary = usage_snap.format_on_device_line(&ui_lang_norm);
        let api_usage_has_budget = usage_snap.monthly_budget_usd.is_some();
        let api_usage_budget_progress = usage_snap
            .budget_used_ratio
            .map(|r| r.clamp(0.0, 1.0) as f32)
            .unwrap_or(0.0);
        let api_usage_over_budget = usage_snap.is_over_budget();
        screen.set_quack_settings(&QuackSettingsView {
            clock_face: ui_clock_face.to_string(),
            apps_layout: ui_launcher.to_string(),
            speech_pace: speech_pace_label(settings.speech_pace).to_string(),
            volume: settings.volume as i32,
            brightness: settings.brightness as i32,
            focus_mode: focus,
            focus_subtitle: if !self.focus_config.ha_entity.trim().is_empty() {
                "Synced with Home".into()
            } else {
                String::new()
            },
            wake_word_label,
            wake_word_subtitle,
            wake_word_switchable,
            orientation_mode: settings.orientation_mode,
            orientation_sensor_available: orientation_snap.sensor_available,
            ha_status: ha_status.to_string(),
            calendar_status: cal_status.to_string(),
            airplay_status: airplay_status.to_string(),
            api_usage_summary,
            api_usage_has_budget,
            api_usage_budget_progress,
            api_usage_over_budget,
            revision: settings.revision as i32,
            can_undo: undo_depth > 0,
        });
        screen.set_airplay_meta(&self.airplay_device_name, self.airplay_hls_enabled);
        screen.set_dial_name(&self.airplay_device_name);
        let yt_tv_code = if ctx.youtube_policy.should_block_external_receivers() {
            String::new()
        } else {
            let from_lounge = {
                let guard = self.youtube_lounge.lock().unwrap();
                guard.as_ref().and_then(|l| l.pairing_code())
            };
            from_lounge
                .or_else(|| ctx.youtube.lounge_public_status().pairing_code)
                .unwrap_or_default()
        };
        screen.set_youtube_tv_code(&yt_tv_code);

        screen.set_character_visible(false);

        // 3. Unified JobRegistry -> Clock, Control Tray & Jobs sheet (deduped by Ready result_ref).
        let mut seen_ready_refs = std::collections::HashSet::new();
        let job_views: Vec<JobCardView> = ctx
            .jobs
            .list(None, None)
            .jobs
            .into_iter()
            .filter(|job| job.kind != "character.create")
            .filter(|job| {
                if job.status == JobStatus::Ready
                    && let Some(ref r) = job.result_ref
                    && !r.trim().is_empty()
                {
                    seen_ready_refs.insert((job.kind.clone(), r.trim().to_ascii_lowercase()))
                } else {
                    true
                }
            })
            .map(|j| {
                let status = job_status_str(j.status).to_string();
                let failure = (j.kind == "sounds.create" && j.status == JobStatus::Failed)
                    .then(|| sound_failure_message(j.error.as_deref(), &ui_lang_norm));
                let action_label = if j.status == JobStatus::Ready {
                    match j.kind.as_str() {
                        "sounds.create" => "Play".to_string(),
                        _ => "Open".to_string(),
                    }
                } else {
                    String::new()
                };
                JobCardView {
                    id: j.job_id,
                    kind: j.kind,
                    label: j.label,
                    status,
                    stage: failure.map(str::to_owned).unwrap_or(j.stage),
                    progress: j.progress.clamp(0.0, 1.0),
                    action_label,
                    error: failure.map(str::to_owned).or(j.error).unwrap_or_default(),
                }
            })
            .collect();
        screen.set_jobs(&job_views);

        // 4. Active Media + Timers -> Clock CardView rows + Timers page rows.
        let timers = ctx.timers.list();
        let mut cards = Vec::with_capacity(timers.len() + 3);
        let mut timer_rows = Vec::with_capacity(timers.len());
        if screen.get_mirror_active() && screen.get_page() != crate::ui::mirror::PAGE {
            let source = screen.get_mirror_source();
            cards.push(CardView {
                kind: "mirror",
                title: "AirPlay video".to_string(),
                text: if source.is_empty() {
                    "Tap to return".to_string()
                } else {
                    format!("{source} · Tap to return")
                },
                left: String::new(),
                remaining: 0.0,
                paused: false,
            });
        }
        // Enforce Kids Mode / bedtime / daily-cap mid-stream across active Music & YouTube.
        let _ = ctx.music.tick_active_policy_budget_now();
        let _ = ctx.youtube.enforce_active_policy();

        // The Clock card below reads the current playback title.
        let yt = ctx.youtube.playback_state();
        let yt_playing = matches!(yt.status, YouTubeStatus::Playing | YouTubeStatus::Paused);
        let yt_paused = yt.status == YouTubeStatus::Paused;
        let yt_progress = if yt.duration_secs > 0 {
            (yt.position_secs as f32 / yt.duration_secs as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        screen.set_youtube_playback(
            yt_playing,
            Image::default(),
            yt.title.as_deref().unwrap_or(""),
            yt.channel.as_deref().unwrap_or(""),
            &fmt_mmss(yt.position_secs),
            &fmt_optional_duration(yt.duration_secs),
            yt_progress,
            yt_paused,
        );
        if yt_playing {
            let yt_player = self.youtube_player.lock().unwrap().clone();
            if let Some(yt_player) = yt_player {
                yt_player.sync_audio_only(yt.audio_only);
            }
        }
        screen.set_youtube_audio_only(yt.audio_only);
        let yt_kids_block = ctx.youtube_policy.blocked_reason(yt.audio_only, false);
        screen.set_youtube_kids_blocked(
            yt_kids_block.is_some(),
            yt_kids_block.as_deref().unwrap_or(""),
        );
        let caption_text = if yt.captions_enabled && yt_playing {
            ctx.youtube
                .active_caption_line(yt.position_secs.saturating_mul(1_000))
                .map(|line| format_youtube_caption_text(&line))
                .unwrap_or_default()
        } else {
            String::new()
        };
        screen.set_youtube_captions(yt.captions_enabled, &caption_text);
        self.project_youtube_scrubber_markers(screen, &yt, yt_playing, live_driver);

        if screen.get_youtube_receiver_active() {
            let detail = screen.youtube_card_detail();
            cards.push(CardView {
                kind: "youtube",
                title: "YouTube on TV".to_string(),
                text: if detail.is_empty() {
                    "Tap to return".to_string()
                } else {
                    format!("{detail} · Tap to return")
                },
                left: String::new(),
                remaining: 0.0,
                paused: false,
            });
        }
        for t in timers {
            let paused = t.is_paused();
            let rem_secs = t.remaining_secs();
            let fraction = if t.duration_secs > 0 {
                (rem_secs as f32 / t.duration_secs as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let left = fmt_mmss(rem_secs);
            cards.push(CardView {
                kind: "timer",
                title: t.label.clone(),
                text: String::new(),
                left: left.clone(),
                remaining: fraction,
                paused,
            });
            timer_rows.push(TimerLineView {
                id: t.id,
                name: t.label,
                detail: if paused {
                    match ui_lang_norm.as_str() {
                        "he" => "מושהה",
                        "ru" => "Приостановлено",
                        _ => "Paused",
                    }.to_string()
                } else {
                    let end = crate::ui::screen::local_hm(t.fires_at.timestamp()).0;
                    match ui_lang_norm.as_str() {
                        "he" => format!("מסתיים בשעה {end}"),
                        "ru" => format!("До {end}"),
                        _ => format!("Ends at {end}"),
                    }
                },
                left,
                remaining: fraction,
                paused,
            });
        }
        if screen.get_music_active() && !screen.get_mirror_active() {
            let title = screen.get_music_title();
            let artist = screen.get_music_artist();
            let source = screen.get_music_source();
            let detail = if artist.is_empty() {
                source
            } else if source.is_empty() {
                artist
            } else {
                format!("{artist} · {source}")
            };
            cards.push(CardView {
                kind: "music",
                title,
                text: detail,
                left: String::new(),
                remaining: 0.0,
                paused: screen.get_music_paused(),
            });
        }
        cards.truncate(crate::ui::cards::MAX_CARDS);
        screen.set_cards(&cards);
        screen.set_quack_timer_rows(&timer_rows);
        let core_timer_rows = screen.get_timer_rows_vec();
        let (timer_glance_text, timer_glance_urgent) =
            crate::ui::format_active_timer_glance(&core_timer_rows, &timer_rows);
        screen.set_active_timer_glance(&timer_glance_text, timer_glance_urgent);

        let (pill_text, pill_ok, pill_can_undo) = self.voice_tool_pill_snapshot();
        screen.set_voice_tool_pill(&pill_text, pill_ok, pill_can_undo);

        // 5. Clock Family / Calendar Glance (notes in Off, today's celebrations, calendar next-event,
        // upcoming celebrations; suppressed in Sleep focus) + linked unit count for Companion overlay.
        let cal_next = ctx.calendar.cached_next_now();
        let glance = ctx.family_link.clock_glance(
            utc_now_from_system_time(),
            cal_next.as_ref(),
            settings.focus_mode,
        );
        if let Some(g) = glance {
            *self.active_glance_note_id.lock().unwrap() = g.note_id;
            screen.set_calendar_glance_typed(true, &g.kind, &g.title, &g.when_label);
        } else {
            *self.active_glance_note_id.lock().unwrap() = None;
            screen.set_calendar_glance_typed(false, "calendar", "", "");
        }
        screen.set_companion_linked_count(ctx.family_link.linked_peer_count() as i32);

        // Home models are only needed while the app is open.
        if !live_driver {
            self.project_home(screen);
        }

        // 8. Active Sounds overlay, independent of the library page.
        let prompt = ctx.sound_requests.prompt(ctx.sessions.current_presentation_id());
        screen.set_sound_request(prompt.as_ref());
        let pending_first_sound = live_driver && screen.get_sounds_pending_handoff();
        let overlay_image = ctx.sounds.active().filter(|s| s.playing).and_then(|active| {
            if live_driver {
                match sound_image.filter(|(_, img)| img.size().width > 0) {
                    Some((path, image)) if path == active.visual_path => {
                        Some((active, Some(image.clone())))
                    }
                    // Keep the previous animal's complete full-bleed photo, title, and framing
                    // intact while the next animal's image decodes on the background thread.
                    Some(_) => Some((active, None)),
                    // Hold pending first artwork while decoding so voice hands off cleanly without flashing.
                    None if pending_first_sound => Some((active, None)),
                    None => None,
                }
            } else {
                let image = decode_pack_image(Path::new(&active.visual_path), SOUND_ARTWORK_BOUNDS)
                    .map(DecodedRgba::into_image)
                    .unwrap_or_default();
                Some((active, Some(image)))
            }
        });
        match overlay_image {
            Some((active_sound, Some(image))) => {
                let locale = ctx.locale();
                let overlay_subtitle = quack_agent::state::multilingual_subtitle(
                    &active_sound.titles,
                    &active_sound.title,
                    &locale.spoken_languages,
                    &active_sound.subtitle,
                );
                let active_create_toast = job_views.iter()
                    .find(|job| job.kind == "sounds.create" && matches!(job.status.as_str(), "queued" | "running"))
                    .map(|job| localize_create_toast(&job.label, &locale.ui_language))
                    .unwrap_or_default();
                let visual_key = format!(
                    "{}|{}|{}",
                    active_sound.pack_id, active_sound.take_id, active_sound.visual_path
                );
                let already_showing = screen.is_sounds_overlay_active();
                screen.set_sounds_pinned(ctx.sounds.is_pack_pinned(&active_sound.pack_id));
                screen.set_sounds_framing(active_sound.focal_x, active_sound.focal_y);
                if !already_showing {
                    screen.set_sounds_visual_key(&visual_key);
                }
                screen.set_sounds_fullbleed(
                    &active_sound.title,
                    &overlay_subtitle,
                    image,
                    active_sound.generated,
                    &active_create_toast,
                );
                if already_showing {
                    screen.set_sounds_visual_key(&visual_key);
                }
            }
            Some((_, None)) => {}
            None => screen.clear_sounds_fullbleed(),
        }

        // 9. Lyrics projection: synced 4-line window (Apple Music–style) or static plain-text pane.
        if let Some(ref lyr) = *self.active_lyrics.lock().unwrap() {
            if lyr.lyrics.synced {
                screen.set_music_lyrics_available(true);
                screen.set_music_lyrics_plain(false, "");
                let win = active_lyric_window(&lyr.lyrics.lines, lyr.position_ms);
                screen.set_music_lyrics(
                    win.prev_line.as_deref().unwrap_or(""),
                    win.current_line.as_deref().unwrap_or(""),
                    win.next_line.as_deref().unwrap_or(""),
                    win.next_line_2.as_deref().unwrap_or(""),
                );
            } else {
                let plain = lyr.lyrics.plain_text.as_deref().unwrap_or("");
                let has_plain = !plain.trim().is_empty();
                screen.set_music_lyrics_available(has_plain);
                screen.set_music_lyrics("", "", "", "");
                screen.set_music_lyrics_plain(has_plain, if has_plain { plain } else { "" });
            }
        } else {
            screen.set_music_lyrics_available(false);
            screen.set_music_lyrics_plain(false, "");
            screen.set_music_lyrics("", "", "", "");
        }
    }

    fn project_youtube_scrubber_markers(
        &self,
        screen: &impl Screen,
        yt: &quack_agent::youtube::YouTubePlaybackState,
        yt_playing: bool,
        live_driver: bool,
    ) {
        if !live_driver {
            let (chapter_ratios, sponsor_bands) = compute_youtube_scrubber_markers(yt, yt_playing);
            screen.set_youtube_scrubber_markers(&chapter_ratios, &sponsor_bands);
            return;
        }
        let controller_ptr = std::ptr::from_ref(self) as usize;
        let screen_ptr = std::ptr::from_ref(screen) as usize;
        let next_markers = YT_SCRUBBER_MARKER_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            if cache.matches(controller_ptr, screen_ptr, yt_playing, yt) {
                return None;
            }
            cache.update(controller_ptr, screen_ptr, yt_playing, yt);
            Some(compute_youtube_scrubber_markers(yt, yt_playing))
        });
        if let Some((chapter_ratios, sponsor_bands)) = next_markers {
            screen.set_youtube_scrubber_markers(&chapter_ratios, &sponsor_bands);
        }
    }
}

#[derive(Default)]
struct YouTubeScrubberMarkerCache {
    initialized: bool,
    controller_ptr: usize,
    screen_ptr: usize,
    playing: bool,
    video_id: Option<String>,
    duration_secs: u64,
    chapter_starts: Vec<u64>,
    sponsor_spans: Vec<(u64, u64)>,
}

impl YouTubeScrubberMarkerCache {
    fn matches(
        &self,
        controller_ptr: usize,
        screen_ptr: usize,
        playing: bool,
        yt: &quack_agent::youtube::YouTubePlaybackState,
    ) -> bool {
        if !self.initialized
            || self.controller_ptr != controller_ptr
            || self.screen_ptr != screen_ptr
            || self.playing != playing
            || self.video_id != yt.video_id
            || self.duration_secs != yt.duration_secs
        {
            return false;
        }
        if !playing || yt.duration_secs == 0 {
            return self.chapter_starts.is_empty() && self.sponsor_spans.is_empty();
        }
        let chapters_match = self.chapter_starts.iter().copied().eq(
            yt.chapters
                .iter()
                .map(|c| c.start_secs)
                .filter(|&s| s > 0 && s < yt.duration_secs),
        );
        if !chapters_match {
            return false;
        }
        self.sponsor_spans.iter().copied().eq(
            yt.sponsor_segments
                .iter()
                .filter(|s| s.category == "sponsor" && s.end_secs > s.start_secs)
                .map(|s| (s.start_secs, s.end_secs)),
        )
    }

    fn update(
        &mut self,
        controller_ptr: usize,
        screen_ptr: usize,
        playing: bool,
        yt: &quack_agent::youtube::YouTubePlaybackState,
    ) {
        self.initialized = true;
        self.controller_ptr = controller_ptr;
        self.screen_ptr = screen_ptr;
        self.playing = playing;
        self.video_id = yt.video_id.clone();
        self.duration_secs = yt.duration_secs;
        self.chapter_starts.clear();
        self.sponsor_spans.clear();
        if playing && yt.duration_secs > 0 {
            self.chapter_starts.extend(
                yt.chapters
                    .iter()
                    .map(|c| c.start_secs)
                    .filter(|&s| s > 0 && s < yt.duration_secs),
            );
            self.sponsor_spans.extend(
                yt.sponsor_segments
                    .iter()
                    .filter(|s| s.category == "sponsor" && s.end_secs > s.start_secs)
                    .map(|s| (s.start_secs, s.end_secs)),
            );
        }
    }
}

thread_local! {
    static YT_SCRUBBER_MARKER_CACHE: std::cell::RefCell<YouTubeScrubberMarkerCache> =
        std::cell::RefCell::new(YouTubeScrubberMarkerCache::default());
}

fn compute_youtube_scrubber_markers(
    yt: &quack_agent::youtube::YouTubePlaybackState,
    yt_playing: bool,
) -> (Vec<f32>, Vec<(f32, f32)>) {
    if !yt_playing || yt.duration_secs == 0 {
        return (Vec::new(), Vec::new());
    }
    let dur = yt.duration_secs as f32;
    let chapter_ratios: Vec<f32> = yt
        .chapters
        .iter()
        .filter_map(|ch| {
            if ch.start_secs == 0 || ch.start_secs >= yt.duration_secs {
                return None;
            }
            let ratio = (ch.start_secs as f32 / dur).clamp(0.0, 1.0);
            (ratio > 0.0 && ratio < 1.0).then_some(ratio)
        })
        .collect();
    let sponsor_bands: Vec<(f32, f32)> = yt
        .sponsor_segments
        .iter()
        .filter_map(|seg| {
            if seg.category != "sponsor" || seg.end_secs <= seg.start_secs {
                return None;
            }
            let start = (seg.start_secs as f32 / dur).clamp(0.0, 1.0);
            let end = (seg.end_secs as f32 / dur).clamp(0.0, 1.0);
            (end > start).then_some((start, end))
        })
        .collect();
    (chapter_ratios, sponsor_bands)
}

fn format_youtube_caption_text(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if !trimmed.contains('\n') {
        return wrap_rtl_isolate(trimmed);
    }
    trimmed
        .lines()
        .map(|line| wrap_rtl_isolate(line.trim()))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn quack_app_to_slint_page(app: &str) -> Option<&'static str> {
    match app.trim().to_ascii_lowercase().as_str() {
        "clock" | "home_clock" => Some("home"),
        "apps" | "launcher" => Some("apps"),
        "sounds" | "sounds-library" | "quack-sounds" => Some("sounds-library"),
        "home" | "home-app" | "quack-home" | "casa" => Some("home-app"),
        "youtube" | "quack-youtube" => Some("youtube"),
        "airplay" | "music" | "quack-airplay" => Some("airplay"),
        "play" | "quack-play" => Some("play"),
        "timers" => Some("timers"),
        "settings" | "quack-settings" => Some("quack-settings"),
        "wake-words" | "wake_words" | "wakewords" => Some("wake-words"),
        "weather" => Some("weather"),
        "cameras" | "camera" => Some("cameras"),
        "mirror" | "airplay-mirror" => Some("mirror"),
        "chat" => Some("chat"),
        _ => None,
    }
}

/// Inverse mapping from live Slint page routes back to canonical `active_app` labels
/// so touch navigation always updates the voice model's `# Live Device State`.
pub(super) fn slint_page_to_quack_app(page: &str) -> &'static str {
    match page.trim().to_ascii_lowercase().as_str() {
        "home" | "" => "clock",
        "apps" | "quack-apps" | "launcher" => "apps",
        "sounds-library" | "quack-sounds" | "sounds" => "sounds",
        "home-app" | "quack-home" | "casa" | "ha" => "home",
        "youtube" | "quack-youtube" => "youtube",
        "airplay" | "quack-airplay" | "music" => "music",
        "play" | "quack-play" => "play",
        "timers" => "timers",
        "quack-settings" | "settings" | "screen" | "setup" => "settings",
        "wake-words" | "wake_words" => "wake-words",
        "weather" => "weather",
        "cameras" | "camera" => "cameras",
        "photos" | "photo" => "photos",
        "mirror" => "mirror",
        "chat" => "chat",
        _ => "clock",
    }
}

pub(super) fn settings_changed_only_volume(previous: &DeviceSettings, next: &DeviceSettings) -> bool {
    let mut with_next_volume = previous.clone();
    with_next_volume.revision = next.revision;
    with_next_volume.volume = next.volume;
    with_next_volume.muted = next.muted;
    with_next_volume == *next
}

pub(super) fn clock_face_to_ui(face: ClockFace) -> &'static str {
    match face {
        ClockFace::Flip => "flip",
        ClockFace::MintLight => "minimal",
        ClockFace::Analog => "analog",
        ClockFace::Night => "night",
    }
}

pub(super) fn localize_create_toast(job_label: &str, ui_language: &str) -> String {
    let clean = job_label.replace('"', "");
    let trimmed = clean.trim();
    let lang = quack_agent::state::normalize_lang_tag(ui_language);
    let localized = if let Some(subject) = trimmed.strip_prefix("Creating ") {
        match lang.as_str() {
            "he" => format!("יוצר {subject}"),
            "ru" => format!("Создаю {subject}"),
            _ => trimmed.to_string(),
        }
    } else if let Some(subject) = trimmed.strip_prefix("Adding new take for ") {
        match lang.as_str() {
            "he" => format!("מוסיף גרסה ל{subject}"),
            "ru" => format!("Добавляю вариант: {subject}"),
            _ => trimmed.to_string(),
        }
    } else {
        trimmed.to_string()
    };
    if localized.ends_with('…') || localized.ends_with("...") {
        localized
    } else {
        format!("{localized}…")
    }
}

/// Only short, fixed descriptions belong in the clock and Jobs sheet.
fn sound_failure_message(raw: Option<&str>, lang: &str) -> &'static str {
    use quack_agent::sounds_pipeline::SoundCreateFailure::{self, *};
    let [en, he, ru] = match raw.and_then(SoundCreateFailure::from_job_error) {
        Some(VisualCreditsDepleted) => ["Image credits used up", "נגמרה המכסה ליצירת תמונות", "Лимит изображений исчерпан"],
        Some(VisualUnavailable | VisualRejected) => ["No suitable image", "לא נמצאה תמונה מתאימה", "Нет подходящего изображения"],
        Some(AudioNotFound | AudioUnavailable) => ["No matching sound", "לא נמצא צליל מתאים", "Нет подходящего звука"],
        Some(PolicyBlocked) => ["Blocked by family settings", "נחסם בהגדרות המשפחה", "Ограничено настройками семьи"],
        Some(TimedOut | RateLimited | NetworkError) => ["Service busy. Try later.", "השירות עמוס, נסו שוב מאוחר יותר", "Повторите попытку позже"],
        Some(StorageLimit) => ["Not enough space", "אין מספיק מקום", "Недостаточно места"],
        _ => ["Couldn’t create sound", "לא ניתן ליצור את הצליל", "Не удалось создать звук"],
    };
    match lang {
        "he" => he,
        "ru" => ru,
        _ => en,
    }
}

pub(super) fn job_status_str(status: JobStatus) -> &'static str {
    match status {
        JobStatus::Queued => "queued",
        JobStatus::Running => "running",
        JobStatus::Ready => "ready",
        JobStatus::Failed => "failed",
        JobStatus::Cancelled => "cancelled",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound_create_failure_is_readable_and_never_exposes_provider_detail() {
        for (language, marker) in [("en", "credits"), ("he", "מכסה"), ("ru", "Лимит")] {
            let notice = sound_failure_message(Some("visual_credits_depleted"), language);
            assert!(notice.contains(marker));
            assert!(!notice.contains('_'));
            assert_eq!(sound_failure_message(Some("PRIVATE BODY"), language),
                       sound_failure_message(None, language));
        }
    }

    #[test]
    fn formats_youtube_captions_with_rtl_isolation_per_line() {
        assert_eq!(format_youtube_caption_text("Hello world"), "Hello world");
        assert_eq!(
            format_youtube_caption_text("שלום עולם"),
            "\u{2067}שלום עולם\u{2069}"
        );
        assert_eq!(
            format_youtube_caption_text("שלום עולם\nלילה טוב"),
            "\u{2067}שלום עולם\u{2069}\n\u{2067}לילה טוב\u{2069}"
        );
        assert_eq!(format_youtube_caption_text("   "), "");
    }
}
