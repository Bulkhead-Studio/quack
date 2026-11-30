// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Runtime-to-Slint screen projection and enum/view formatting helpers.

use super::*;

impl QuackApplianceController {
    /// Synchronously project the current `QuackRuntime` state onto a Slint `Screen`
    /// (and optional dynamic `CharacterSwitcher`).
    pub fn sync_runtime_to_screen(
        &self,
        screen: &impl Screen,
        char_switcher: Option<&mut CharacterSwitcher>,
    ) {
        let empty = HashMap::new();
        self.sync_runtime_to_screen_with_thumbs(screen, char_switcher, &empty, None, false);
        let ctx = &self.runtime.ctx;
        Self::project_sound_library(
            screen,
            ctx.sounds.list_packs(),
            &HashMap::new(),
            &ctx.locale(),
        );
    }

    /// Project the current `QuackRuntime` state using cached portraits and active Sounds artwork.
    /// Character switches are non-blocking when `async_switch` is true.
    pub(super) fn sync_runtime_to_screen_with_thumbs(
        &self,
        screen: &impl Screen,
        char_switcher: Option<&mut CharacterSwitcher>,
        char_thumbs: &HashMap<String, Image>,
        sound_image: Option<(&str, &Image)>,
        async_switch: bool,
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
        screen.set_clock_face(ui_clock_face);
        screen.set_accent_preset(settings.accent.as_str());
        screen.set_apps_layout(ui_launcher);
        if !async_switch {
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
        let airplay_status = if self.airplay_hls_enabled {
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
        let wake_word_subtitle = format!("{} of {max_wake} active", active_wakes.len());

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
            revision: settings.revision as i32,
            can_undo: undo_depth > 0,
            presence_auto_sync: settings.presence_auto_sync,
        });
        screen.set_airplay_meta(&self.airplay_device_name, self.airplay_hls_enabled);
        screen.set_dial_name(&self.airplay_device_name);

        // 2. Active Character & Character Library (off-by-default on pure #000000).
        let roster = self.roster.lock().unwrap().clone();
        let selected = roster.as_ref().map(|roster| {
            roster.gathering_with_options(
                settings.presence_auto_sync,
                &settings.custom_family_group,
                &settings.disabled_characters,
                self.presence_config.effective_max_members(),
            )
        }).unwrap_or_default();
        let single_member = selected.first().filter(|_| selected.len() == 1);
        let character_id = single_member.map_or(settings.active_character_id.as_str(), |member| member.slug.as_str());
        screen.set_character_id(character_id);
        screen.set_character_scale(
            self.stage_role(roster.as_ref(), character_id).single_stage_scale(),
        );
        if settings.character_visible {
            if let Some(switcher) = char_switcher {
                // On the ordinary Clock the mood stage supplies Sleep/DND and
                // Idle images. A warm re-show can avoid reading secondary
                // images until a legacy screen or a voice turn needs them.
                let hydrate_warm_now = !async_switch
                    || screen.get_page() != "home"
                    || screen.get_state() != "home"
                    || settings.focus_mode != FocusMode::Off
                    || roster.as_ref().is_none_or(|roster| roster.installed_member(character_id).is_none());
                if let Err(err) = switcher.request_switch_with_warm_hydration(
                    screen, character_id, &self.language, hydrate_warm_now,
                ) {
                    log::debug!("character switch: {err}");
                } else if !async_switch && !switcher.is_ready_for(character_id) {
                    let _ = switcher.wait_and_apply(
                        screen,
                        character::State::Idle,
                        Duration::from_secs(3),
                    );
                    switcher.finish_transition(screen);
                }
                screen.set_character_visible(switcher.is_ready());
            } else if let Some(pack) = ctx.characters.get(character_id) {
                screen.set_character_name(&pack.name);
                if let Some((r, g, b)) = parse_hex_rgb(&pack.background) {
                    screen.set_character_background(Color::from_rgb_u8(r, g, b));
                }
                screen.set_character_visible(!async_switch);
            }
        } else {
            let was_visible = screen.get_character_visible();
            screen.set_character_visible(false);
            if let Some(switcher) = char_switcher
                && (was_visible || switcher.has_stage())
            {
                switcher.evict_active(screen);
            }
        }

        let lead_id = settings.effective_lead_character_id().to_string();
        let mut characters = ctx.characters.list_with_lead(
            &settings.active_character_id,
            &lead_id,
            settings.character_visible,
            &settings.disabled_characters,
        );
        characters.sort_by(|a, b| {
            (self.stage_role(roster.as_ref(), &a.id).is_extra(), &a.name, &a.id)
                .cmp(&(self.stage_role(roster.as_ref(), &b.id).is_extra(), &b.name, &b.id))
        });
        let ids: Vec<_> = characters.iter().map(|c| c.id.clone()).collect();
        let depth = self.stage_depth_order(roster.as_ref(), &ids, &settings);
        let char_tiles: Vec<CharacterTileView> = characters
            .into_iter()
            .map(|c| {
                let (r, g, b) = parse_hex_rgb(&c.background).unwrap_or((0x03, 0x05, 0x0d));
                let thumb = char_thumbs.get(&c.id).cloned().unwrap_or_default();
                let family_group_included = if !c.enabled {
                    false
                } else if settings.presence_auto_sync {
                    settings.custom_family_group.contains(&c.id)
                } else if !settings.custom_family_group.is_empty() {
                    settings.custom_family_group.contains(&c.id)
                } else {
                    settings.character_visible && settings.active_character_id == c.id
                };
                let role = self.stage_role(roster.as_ref(), &c.id);
                let profile = quack_agent::character::height_profile(role.as_str()).unwrap();
                let height_cm = self.stage_height(roster.as_ref(), &settings, &c.id, role);
                CharacterTileView {
                    family_group_included,
                    height_cm: height_cm.round() as i32,
                    height_min_cm: i32::from(profile.min_cm),
                    height_max_cm: i32::from(profile.max_cm),
                    depth_index: depth.iter().position(|id| id == &c.id).unwrap_or(0) as i32,
                    id: c.id,
                    name: c.name,
                    bg: Color::from_rgb_u8(r, g, b),
                    thumb,
                    active: c.active,
                    is_lead: c.is_lead,
                    voice_name: c.resolved_voice,
                    enabled: c.enabled,
                    generating: false,
                    stage: String::new(),
                    progress: 1.0,
                    just_settled: false,
                }
            })
            .collect();
        screen.set_character_library_tiles(&char_tiles);

        // 3. Unified JobRegistry -> Clock & Jobs sheet.
        let job_views: Vec<JobCardView> = ctx
            .jobs
            .list(None, None)
            .jobs
            .into_iter()
            .map(|j| {
                let status = job_status_str(j.status).to_string();
                let action_label = if j.status == JobStatus::Ready {
                    match j.kind.as_str() {
                        "sounds.create" => "Play".to_string(),
                        "character.create" => "Meet".to_string(),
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
                    stage: j.stage,
                    progress: j.progress.clamp(0.0, 1.0),
                    action_label,
                    error: j.error.unwrap_or_default(),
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
        if screen.get_youtube_receiver_active() {
            let dial_name = screen.get_youtube_dial_name();
            cards.push(CardView {
                kind: "youtube",
                title: "YouTube on TV".to_string(),
                text: if dial_name.is_empty() {
                    "Tap to return".to_string()
                } else {
                    format!("{dial_name} · Tap to return")
                },
                left: String::new(),
                remaining: 0.0,
                paused: false,
            });
        }
        for t in timers {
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
                paused: false,
            });
            timer_rows.push(TimerLineView {
                id: t.id,
                name: t.label,
                detail: fmt_mmss(t.duration_secs),
                left,
                remaining: fraction,
                paused: false,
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
        if !async_switch {
            self.project_home(screen);
        }

        // 7. YouTubeService playback state.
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
            &fmt_mmss(yt.duration_secs),
            yt_progress,
            yt_paused,
        );

        // 8. Active Sounds overlay, independent of the library page.
        if let Some(active_sound) = ctx.sounds.active() {
            if active_sound.playing {
                // Keep the previous decoded frame visible while the next take's image decodes on
                // the background thread so tapping "Different" (dice) never flashes back to the
                // Sounds Library before showing the next photo.
                let image = if async_switch {
                    sound_image
                        .filter(|(path, img)| *path == active_sound.visual_path && img.size().width > 0)
                        .or_else(|| sound_image.filter(|(_, img)| img.size().width > 0))
                        .map(|(_, image)| image.clone())
                } else {
                    Some(
                        decode_pack_image(Path::new(&active_sound.visual_path), SOUND_ARTWORK_BOUNDS)
                            .map(DecodedRgba::into_image)
                            .unwrap_or_default(),
                    )
                };
                if let Some(image) = image {
                    let locale = ctx.locale();
                    let overlay_subtitle = quack_agent::state::multilingual_subtitle(
                        &active_sound.titles,
                        &active_sound.title,
                        &locale.spoken_languages,
                        &active_sound.subtitle,
                    );
                    screen.set_sounds_pinned(ctx.sounds.is_pack_pinned(&active_sound.pack_id));
                    screen.set_sounds_fullbleed(
                        &active_sound.title,
                        &overlay_subtitle,
                        image,
                        active_sound.generated,
                        "",
                    );
                } else {
                    screen.clear_sounds_fullbleed();
                }
            } else {
                screen.clear_sounds_fullbleed();
            }
        } else {
            screen.clear_sounds_fullbleed();
        }

        // 9. Synced Lyrics 4-line window (Apple Music–style).
        if let Some(ref lyr) = *self.active_lyrics.lock().unwrap() {
            let win = active_lyric_window(&lyr.lyrics.lines, lyr.position_ms);
            screen.set_music_lyrics(
                win.prev_line.as_deref().unwrap_or(""),
                win.current_line.as_deref().unwrap_or(""),
                win.next_line.as_deref().unwrap_or(""),
                win.next_line_2.as_deref().unwrap_or(""),
            );
        } else {
            screen.set_music_lyrics("", "", "", "");
        }
    }
}

pub(super) fn phase_to_character_state(phase: crate::core::Phase) -> character::State {
    match phase {
        crate::core::Phase::Listening => character::State::Listening,
        crate::core::Phase::Thinking => character::State::Thinking,
        crate::core::Phase::Speaking => character::State::Speaking,
        crate::core::Phase::Error => character::State::Error,
        crate::core::Phase::Ringing => character::State::TimerFinished,
        crate::core::Phase::Offline => character::State::Offline,
        crate::core::Phase::Home => character::State::Idle,
    }
}

pub(super) fn quack_app_to_slint_page(app: &str) -> Option<&'static str> {
    match app.trim().to_ascii_lowercase().as_str() {
        "clock" | "home_clock" => Some("home"),
        "apps" | "launcher" => Some("apps"),
        "sounds" | "sounds-library" => Some("sounds-library"),
        "characters" | "character-library" => Some("character-library"),
        "home" | "home-app" => Some("home-app"),
        "youtube" => Some("youtube"),
        "airplay" => Some("airplay"),
        "music" => Some("music"),
        "play" | "quack-play" => Some("play"),
        "photos" => Some("home"),
        "timers" => Some("timers"),
        "settings" | "quack-settings" => Some("quack-settings"),
        "wake-words" | "wake_words" | "wakewords" => Some("wake-words"),
        "weather" => Some("weather"),
        _ => None,
    }
}

pub(super) fn settings_changed_only_volume(previous: &DeviceSettings, next: &DeviceSettings) -> bool {
    let mut with_next_volume = previous.clone();
    with_next_volume.revision = next.revision;
    with_next_volume.volume = next.volume;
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

pub(super) fn job_status_str(status: JobStatus) -> &'static str {
    match status {
        JobStatus::Queued => "queued",
        JobStatus::Running => "running",
        JobStatus::Ready => "ready",
        JobStatus::Failed => "failed",
        JobStatus::Cancelled => "cancelled",
    }
}
