// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

use std::collections::BTreeMap;
use std::sync::Arc;

use adk_core::Tool;
use adk_tool::FunctionTool;
use serde_json::{Value, json};

use super::context::RuntimeContext;
use super::schema::{FunctionToolSchemaExt, SchemaFunctionTool, tool_err};
use adk_core::{AdkError, ErrorCategory, ErrorComponent};
use chrono::Utc;

use crate::music::MusicTransportAction;

struct ClearPendingHandoffGuard {
    music: Arc<crate::music::MusicService>,
    epoch: u64,
}

impl Drop for ClearPendingHandoffGuard {
    fn drop(&mut self) {
        let _ = self.music.rollback_pending_handoff_if_epoch(self.epoch);
    }
}

fn music_refusal_err(refusal: crate::music::MusicRefusal) -> AdkError {
    let payload = serde_json::to_string(&refusal).unwrap_or_else(|_| refusal.remediation);
    AdkError::new(
        ErrorComponent::Tool,
        ErrorCategory::InvalidInput,
        "quack.tool.music_refusal",
        payload,
    )
}

pub(super) fn register(tools: &mut BTreeMap<String, Arc<dyn Tool>>, ctx: &Arc<RuntimeContext>) {
    let mut add = |tool: SchemaFunctionTool| {
        tools.insert(tool.name().to_string(), Arc::new(tool));
    };

    // 26. youtube.open (open native 30 fps YouTube player / CatTube / mpv_ytdlp viewer)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "youtube.open",
            "Open the YouTube browser/player view optionally prefilled with a search query.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let expected_stop_rev = crate::youtube::current_expected_play_stop_rev()
                        .unwrap_or_else(|| c.youtube.stop_revision());
                    let query = args.get("query").and_then(Value::as_str);
                    let Some((playback, search_ok, results_count, ())) = c
                        .youtube
                        .open_with_search_if_stop_unmodified_and_run(
                            query,
                            expected_stop_rev,
                            || {
                                let _ = c.sounds.stop();
                                let _ = c.music.stop_local();
                                let _ = c.settings.set_active_app("youtube");
                            },
                        )
                        .await
                    else {
                        return Ok(json!({
                            "status": "superseded",
                            "reason": "media.stop",
                        }));
                    };
                    Ok(json!({
                        "playback": playback,
                        "link": c.youtube.link_state(),
                        "search_ok": search_ok,
                        "results_count": results_count,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Optional search query to open YouTube directly on." }
            }
        })));
    }

    // 27. youtube.search (read-only)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "youtube.search",
            "Search YouTube videos returning 16:9 thumbnail metadata.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let expected_stop_rev = crate::youtube::current_expected_play_stop_rev()
                        .unwrap_or_else(|| c.youtube.stop_revision());
                    let query = args
                        .get("query")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    let limit = args
                        .get("limit")
                        .and_then(Value::as_u64)
                        .unwrap_or(crate::youtube::DEFAULT_YOUTUBE_BROWSE_LIMIT as u64)
                        .clamp(1, 20) as usize;
                    let category = args.get("category").and_then(Value::as_str);
                    let Some(videos) = c
                        .youtube
                        .search_category_if_stop_unmodified(
                            query,
                            limit,
                            category,
                            expected_stop_rev,
                        )
                        .await
                        .map_err(tool_err)?
                    else {
                        return Ok(json!({
                            "status": "superseded",
                            "reason": "media.stop",
                            "query": query,
                            "results": [],
                        }));
                    };
                    Ok(json!({
                        "query": query,
                        "results": videos,
                        "playback": c.youtube.playback_state(),
                    }))
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Search query for YouTube videos." },
                "category": { "type": "string", "description": "Browse tab associated with these results." },
                "limit": { "type": "integer", "description": "Maximum number of results (1..20)." }
            },
            "required": ["query"]
        })));
    }

    // 28. youtube.play (single-mixer handoff: stops active Sounds before playing YouTube)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "youtube.play",
            "Play a YouTube video by video_id or search query, stopping any active Sound Pack so one media source owns the speaker.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let expected_stop_rev = crate::youtube::current_expected_play_stop_rev()
                        .unwrap_or_else(|| c.youtube.stop_revision());
                    let video_id = args.get("video_id").and_then(Value::as_str);
                    let query = args.get("query").and_then(Value::as_str);
                    let audio_only = args
                        .get("audio_only")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let Some((playback, (stopped_sound, stopped_music))) = c
                        .youtube
                        .play_if_stop_unmodified_with_audio_only_and_run(
                            video_id,
                            query,
                            expected_stop_rev,
                            audio_only,
                            || {
                            // Advance presentation fence under `YouTubeService::playback` so no
                            // slow in-flight `sounds.play` rehydration or `sounds.remix` can commit
                            // afterward and stop this newly started YouTube video.
                            let _ = c.sessions.begin_presentation();
                            let active_pid = c.sounds.active().map(|p| p.presentation_id);
                            let stopped_sound = c.sounds.stop();
                            if let Some(pid) = active_pid {
                                let _ = c.ambient.stop_if_owner(pid);
                            }
                            let stopped_music = c.music.stop_local();
                            let target_app = if audio_only { "clock" } else { "youtube" };
                            let _ = c.settings.set_active_app(target_app);
                            (stopped_sound, stopped_music)
                        })
                        .await
                        .map_err(tool_err)?
                    else {
                        return Ok(json!({
                            "status": "superseded",
                            "reason": "media.stop",
                        }));
                    };
                    Ok(json!({
                        "status": "playing",
                        "stopped_sound": stopped_sound,
                        "stopped_music": stopped_music,
                        "playback": playback,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "video_id": { "type": "string", "description": "YouTube video ID to play." },
                "query": { "type": "string", "description": "Search query when video_id is omitted." },
                "audio_only": { "type": "boolean", "description": "Start playback in audio-only (listen-only) mode." }
            }
        })));
    }

    // 29. youtube.control (pause, resume, seek, seek_delta, stop, next, previous, autoplay, audio_only, captions, find_moment, continue, transfer)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "youtube.control",
            "Control active YouTube playback (pause, resume, seek, seek_delta, browse, stop, next, previous, toggle_autoplay, autoplay_on, autoplay_off, cancel_autoplay, audio_only, captions, find_moment, continue, transfer).",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let action = args
                        .get("action")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("youtube.control requires action"))?;
                    let normalized = action.trim().to_ascii_lowercase();
                    let query = args
                        .get("query")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    match normalized.as_str() {
                        "audio_only" => {
                            let next_enabled =
                                if let Some(b) = args.get("enabled").and_then(Value::as_bool) {
                                    b
                                } else {
                                    match query.map(|q| q.to_ascii_lowercase()).as_deref() {
                                        Some(
                                            "off" | "false" | "disable" | "video" | "show"
                                            | "show_video" | "כבה" | "וידאו" | "выкл" | "видео",
                                        ) => false,
                                        Some(
                                            "on" | "true" | "enable" | "audio" | "audio_only"
                                            | "הפעל" | "אודיו" | "вкл" | "аудио",
                                        ) => true,
                                        Some("toggle") | None => {
                                            !c.youtube.playback_state().audio_only
                                        }
                                        Some(_) => true,
                                    }
                                };
                            let audio_only = c
                                .youtube
                                .set_audio_only(next_enabled)
                                .map_err(tool_err)?;
                            let active_playback = matches!(
                                c.youtube.playback_state().status,
                                crate::youtube::YouTubeStatus::Playing
                                    | crate::youtube::YouTubeStatus::Paused
                            );
                            let switched_app = if audio_only
                                && active_playback
                                && c.settings.get().active_app == "youtube"
                            {
                                let _ = c.settings.set_active_app("clock");
                                Some("clock")
                            } else if !audio_only
                                && active_playback
                                && c.settings.get().active_app != "youtube"
                            {
                                let _ = c.settings.set_active_app("youtube");
                                Some("youtube")
                            } else {
                                None
                            };
                            log::info!(
                                event = "youtube_audio_only_route",
                                audio_only = audio_only,
                                switched_app = switched_app.unwrap_or("unchanged");
                                "updated YouTube audio-only routing"
                            );
                            Ok(json!({
                                "status": "ok",
                                "action": "audio_only",
                                "audio_only": audio_only,
                            }))
                        }
                        "captions" => {
                            let (enabled, lang) = match query {
                                None => (!c.youtube.playback_state().captions_enabled, None),
                                Some(q) => {
                                    let low = q.to_ascii_lowercase();
                                    match low.as_str() {
                                        "off" | "false" | "disable" | "hide" | "none" | "stop"
                                        | "כבה" | "הסתר" | "ללא" | "выкл" | "скрыть"
                                        | "отключить" => (false, None),
                                        "on" | "true" | "enable" | "show" | "הפעל" | "הצג"
                                        | "вкл" | "показать" => (true, None),
                                        "toggle" => {
                                            (!c.youtube.playback_state().captions_enabled, None)
                                        }
                                        _ => {
                                            let mapped = crate::youtube_enrichment::normalize_caption_lang_input(q)
                                                .unwrap_or_else(|| q.to_string());
                                            (true, Some(mapped))
                                        }
                                    }
                                }
                            };
                            let (captions_enabled, caption_lang) =
                                c.youtube.set_captions(enabled, lang).map_err(tool_err)?;
                            if captions_enabled {
                                let _ = c.youtube.fetch_captions_for_active().await;
                            }
                            Ok(json!({
                                "status": "ok",
                                "action": "captions",
                                "captions_enabled": captions_enabled,
                                "caption_lang": caption_lang,
                            }))
                        }
                        "find_moment" => {
                            let q = query.ok_or_else(|| {
                                tool_err("youtube.control find_moment requires query")
                            })?;
                            if let Some((secs, matched)) = c.youtube.find_moment_secs(q) {
                                c.youtube.seek_to(secs).map_err(tool_err)?;
                                Ok(json!({
                                    "status": "ok",
                                    "action": "find_moment",
                                    "position_secs": secs,
                                    "matched": matched,
                                }))
                            } else {
                                Ok(json!({
                                    "status": "not_found",
                                    "action": "find_moment",
                                }))
                            }
                        }
                        "continue" => {
                            let Some(entry) = c.youtube_history.latest() else {
                                return Err(tool_err("No YouTube watch history to continue."));
                            };
                            let expected_stop_rev =
                                crate::youtube::current_expected_play_stop_rev()
                                    .unwrap_or_else(|| c.youtube.stop_revision());
                            let Some((playback, (stopped_sound, stopped_music))) = c
                                .youtube
                                .play_history_entry_if_stop_unmodified_and_run(
                                    &entry,
                                    expected_stop_rev,
                                    || {
                                        let _ = c.sessions.begin_presentation();
                                        let active_pid =
                                            c.sounds.active().map(|p| p.presentation_id);
                                        let stopped_sound = c.sounds.stop();
                                        if let Some(pid) = active_pid {
                                            let _ = c.ambient.stop_if_owner(pid);
                                        }
                                        let stopped_music = c.music.stop_local();
                                        let target_app = if entry.audio_only {
                                            "clock"
                                        } else {
                                            "youtube"
                                        };
                                        let _ = c.settings.set_active_app(target_app);
                                        (stopped_sound, stopped_music)
                                    },
                                )
                                .map_err(tool_err)?
                            else {
                                return Ok(json!({
                                    "status": "superseded",
                                    "reason": "media.stop",
                                    "action": "continue",
                                }));
                            };
                            Ok(json!({
                                "status": "playing",
                                "action": "continue",
                                "stopped_sound": stopped_sound,
                                "stopped_music": stopped_music,
                                "playback": playback,
                            }))
                        }
                        "transfer" => {
                            let target = args
                                .get("target_room")
                                .or_else(|| args.get("room"))
                                .or_else(|| args.get("peer"))
                                .or_else(|| args.get("query"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .ok_or_else(|| {
                                    tool_err("youtube.control transfer requires target_room")
                                })?;
                            let pb = c.youtube.playback_state();
                            let Some(vid) =
                                pb.video_id.clone().filter(|s| !s.trim().is_empty())
                            else {
                                return Err(tool_err("No active YouTube video to transfer."));
                            };
                            if !matches!(
                                pb.status,
                                crate::youtube::YouTubeStatus::Playing
                                    | crate::youtube::YouTubeStatus::Paused
                            ) {
                                return Err(tool_err("No active YouTube video to transfer."));
                            }
                            let title_str = pb
                                .title
                                .clone()
                                .unwrap_or_else(|| "YouTube Video".to_string());
                            let channel_str = pb.channel.clone().unwrap_or_default();
                            let query_str = if channel_str.trim().is_empty() {
                                title_str.clone()
                            } else {
                                format!("{} {}", title_str.trim(), channel_str.trim())
                            };
                            let payload = crate::family_link::MusicTransferPayload {
                                query: query_str,
                                provider: Some("youtube".to_string()),
                                title: Some(title_str.clone()),
                                artist: (!channel_str.trim().is_empty()).then_some(channel_str),
                                position_ms: pb.position_secs.saturating_mul(1000),
                                source_unit_name: Some(c.family_link.unit_name()),
                                media_kind: Some("youtube".to_string()),
                                video_id: Some(vid),
                                audio_only: pb.audio_only,
                            };
                            let peer = c
                                .family_link
                                .transfer_music_to_peer(target, &payload)
                                .await
                                .map_err(tool_err)?;
                            let _ = c.youtube.stop();
                            Ok(json!({
                                "status": "transferred",
                                "action": "transfer",
                                "transferred": true,
                                "target": peer,
                                "title": title_str,
                                "quiet_ack": true,
                            }))
                        }
                        _ => {
                            let position_secs = args
                                .get("position_secs")
                                .or_else(|| args.get("delta_secs"))
                                .and_then(Value::as_i64);
                            let playback = c
                                .youtube
                                .control(action, position_secs)
                                .map_err(tool_err)?;
                            Ok(json!({
                                "action": action,
                                "playback": playback,
                            }))
                        }
                    }
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": [
                        "pause",
                        "resume",
                        "seek",
                        "seek_delta",
                        "browse",
                        "stop",
                        "next",
                        "previous",
                        "toggle_autoplay",
                        "autoplay_on",
                        "autoplay_off",
                        "cancel_autoplay",
                        "audio_only",
                        "captions",
                        "find_moment",
                        "continue",
                        "transfer"
                    ],
                    "description": "Playback control action."
                },
                "position_secs": {
                    "type": "integer",
                    "description": "Target seek position in seconds (when action is seek) or relative delta seconds (when action is seek_delta)."
                },
                "delta_secs": {
                    "type": "integer",
                    "description": "Relative seek delta in seconds when action is seek_delta."
                },
                "query": {
                    "type": "string",
                    "description": "Optional query/mode for audio_only (off/video), captions (off or ISO-639 language), find_moment search phrase, or transfer room."
                },
                "target_room": {
                    "type": "string",
                    "description": "Target linked SameHome room name for transfer."
                }
            },
            "required": ["action"]
        })));
    }


    // 31. music.providers (read-only list of active music providers, LAN discovery & linked accounts)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "music.providers",
            "List configured music providers (Spotify, YouTube Music, Apple Music, YouTube, plugins), LAN discovery status, default player, and linked household accounts.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    Ok(json!({
                        "default_provider": c.music.default_provider_id(),
                        "default_account": c.music.default_account_name(),
                        "providers": c.music.list_providers(),
                    }))
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 32. music.status (read-only unified Now Playing + lyrics + active provider/account)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "music.status",
            "Read current unified music Now Playing state, active provider, active account, lyrics visibility, and default player.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    Ok(json!({
                        "now_playing": c.music.now_playing(),
                        "default_provider": c.music.default_provider_id(),
                        "default_account": c.music.default_account_name(),
                        "active_challenge": c.music.active_challenge(),
                        "providers": c.music.list_providers(),
                        "speaker_prefs": c.music.speaker_prefs().list(),
                        "sleep_timer": c.ambient.state(),
                    }))
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 33. music.search (search across one or all enabled music providers)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "music.search",
            "Search tracks across a specific music provider (spotify, youtube_music, apple_music, youtube) or all enabled providers.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let query = args
                        .get("query")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("music.search requires query"))?;
                    let provider = args.get("provider").and_then(Value::as_str);
                    let limit = args
                        .get("limit")
                        .and_then(Value::as_u64)
                        .unwrap_or(5)
                        .clamp(1, 20) as usize;
                    let tracks = c
                        .music
                        .search(query, provider, limit)
                        .await
                        .map_err(|e| tool_err(e.to_string()))?;
                    Ok(json!({
                        "query": query,
                        "provider": provider,
                        "tracks": tracks,
                    }))
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Song, artist, album, or mood query."
                },
                "provider": {
                    "type": "string",
                    "description": "Optional provider ID or name (spotify, youtube_music, apple_music, youtube)."
                },
                "limit": {
                    "type": "integer",
                    "description": "Max results (1-20, default 5)."
                }
            },
            "required": ["query"]
        })));
    }

    // 34. music.play (3-tier default player/account routing + single-mixer handoff)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "music.play",
            "Play a song, artist or playlist. Discovery favors tracks the room has not played recently.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let query = args
                        .get("query")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    let provider = args.get("provider").and_then(Value::as_str);
                    let account = args.get("account").and_then(Value::as_str);
                    let discover = args.get("discover").and_then(Value::as_bool) == Some(true);
                    if args.get("query").is_some_and(|q| !q.is_string()) || (!discover && query.is_empty()) {
                        return Err(tool_err("music.play requires a text query unless discovery was requested"));
                    }
                    let recent = if discover {
                        Some(c.voice_memory.recent_room_play_keys().await)
                    } else {
                        None
                    };
                    let speaker_id = if account.is_none() {
                        crate::voice_memory::CURRENT_REQUEST
                            .try_with(|r| r.matched_speaker_id_if_ready())
                            .ok()
                            .flatten()
                    } else {
                        None
                    };
                    let yt_stop_rev = c.youtube.stop_revision();
                    let (track, dispatch, now_playing, ownership) = match c
                        .music
                        .play_with_history_for_speaker_with_handoff(
                            query,
                            provider,
                            account,
                            recent.as_deref(),
                            speaker_id.as_deref(),
                            |my_epoch, stop_epoch, track, dispatch| {
                                let is_youtube_wpe =
                                    track.provider_kind == crate::music::MusicProviderKind::YouTube
                                        && dispatch.mode == "youtube_wpe"
                                        && !track.track_id.trim().is_empty();
                                if is_youtube_wpe {
                                    c.music.stop_fence_epoch() == stop_epoch
                                        && c.music.playback_session_epoch() == my_epoch
                                } else {
                                    // Canonical lock order:
                                    // `music_youtube_stop -> L2 (YouTubeService::playback) -> now_playing -> leaves`
                                    c.stop_youtube_once_for_music_epoch_and_run(
                                        my_epoch,
                                        stop_epoch,
                                        || {
                                            let _ = c.sounds.stop();
                                            let _ = c.ambient.stop();
                                            let _ = c.settings.set_active_app("airplay");
                                            c.music
                                                .clear_pending_handoff_if_epoch_locked(my_epoch);
                                        },
                                    )
                                    .1
                                }
                            },
                        )
                        .await
                    {
                        Ok(res) => res,
                        Err(err) => {
                            if matches!(err, crate::music::MusicError::NoConfidentMatch) {
                                let refusal = err
                                    .to_refusal(None)
                                    .with_candidates(c.music.latest_candidate_summaries());
                                return Err(music_refusal_err(refusal));
                            }
                            return Err(music_refusal_err(err.to_refusal(None)));
                        }
                    };
                    // Single-mixer handoff: stop active Sounds & ambient; YT Music ALWAYS plays
                    // audio-only via the music UI (never YouTube Web TV).
                    match ownership {
                        crate::music::MusicPlayOwnership::Superseded => {
                            return Ok(json!({
                                "ok": false,
                                "superseded": true,
                                "reason": "media.stop",
                            }));
                        }
                        crate::music::MusicPlayOwnership::NotStarted => {
                            log::info!(event = "music_not_started";
                                "The provider returned a recording without starting playback");
                        }
                        crate::music::MusicPlayOwnership::Owned {
                            session_epoch: music_epoch,
                            stop_fence_epoch: stop_epoch,
                        } => {
                            if track.provider_kind == crate::music::MusicProviderKind::YouTube
                                && dispatch.mode == "youtube_wpe"
                                && !track.track_id.trim().is_empty()
                            {
                                let _pending_guard = ClearPendingHandoffGuard {
                                    music: Arc::clone(&c.music),
                                    epoch: music_epoch,
                                };
                                let committed = c
                                    .youtube
                                    .play_if_current_and_run(
                                        Some(&track.track_id),
                                        None,
                                        yt_stop_rev,
                                        |commit| {
                                            c.music.with_session_locked_if_current(
                                                music_epoch,
                                                stop_epoch,
                                                || {
                                                    let pb = commit();
                                                    let _ = c.sounds.stop();
                                                    let _ = c.ambient.stop();
                                                    let _ = c.settings.set_active_app("youtube");
                                                    c.music.clear_pending_handoff_if_epoch_locked(
                                                        music_epoch,
                                                    );
                                                    pb
                                                },
                                            )
                                        },
                                        || {},
                                    )
                                    .await
                                    .map_err(|e| tool_err(format!("YouTube playback failed: {e}")))?;
                                if committed.is_none() {
                                    return Ok(json!({
                                        "ok": false,
                                        "superseded": true,
                                        "reason": "media.stop",
                                    }));
                                }
                            }
                        }
                    }
                    Ok(json!({
                        "track": track,
                        "dispatch": dispatch,
                        "now_playing": now_playing,
                        "quiet_ack": dispatch.started,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "query": { "type": "string" },
                "provider": { "type": "string" },
                "account": { "type": "string" },
                "discover": { "type": "boolean" }
            }
        })));
    }

    // 35. music.control (play, pause, toggle, next, previous, stop, seek)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "music.control",
            "Control active music playback (play, pause, toggle, next, previous, stop, seek).",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let action_str = args
                        .get("action")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("music.control requires action"))?;
                    let provider = args.get("provider").and_then(Value::as_str);
                    let action = match action_str {
                        "play" | "resume" => MusicTransportAction::Play,
                        "pause" => MusicTransportAction::Pause,
                        "toggle" => MusicTransportAction::Toggle,
                        "next" | "skip" => MusicTransportAction::Next,
                        "previous" | "prev" => MusicTransportAction::Previous,
                        "stop" => MusicTransportAction::Stop,
                        "seek" => {
                            let position_ms = if let Some(ms) = args.get("position_ms").and_then(|v| {
                                v.as_u64()
                                    .or_else(|| v.as_i64().map(|n| n.max(0) as u64))
                            }) {
                                ms
                            } else if let Some(delta_secs) =
                                args.get("delta_secs").and_then(Value::as_i64)
                            {
                                let cur = c.music.now_playing();
                                let target = i128::from(cur.position_ms)
                                    .saturating_add(i128::from(delta_secs).saturating_mul(1000))
                                    .max(0) as u64;
                                match cur.duration_ms.filter(|&d| d > 0) {
                                    Some(dur) => target.min(dur),
                                    None => target,
                                }
                            } else if let Some(secs) = args.get("position_secs").and_then(|v| {
                                v.as_u64()
                                    .or_else(|| v.as_i64().map(|n| n.max(0) as u64))
                            }) {
                                secs.saturating_mul(1000)
                            } else {
                                0
                            };
                            MusicTransportAction::Seek { position_ms }
                        }
                        other => return Err(tool_err(format!("unsupported music action '{other}'"))),
                    };
                    let now_playing = c
                        .music
                        .control(action, provider)
                        .await
                        .map_err(|e| tool_err(e.to_string()))?;
                    Ok(json!({
                        "action": action_str,
                        "now_playing": now_playing,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["play", "pause", "toggle", "next", "previous", "stop", "seek"],
                    "description": "Transport action."
                },
                "position_ms": {
                    "type": "integer",
                    "description": "Target position in milliseconds for seek."
                },
                "position_secs": {
                    "type": "integer",
                    "description": "Target position in seconds for seek."
                },
                "delta_secs": {
                    "type": "integer",
                    "description": "Signed relative seek offset in seconds."
                },
                "provider": {
                    "type": "string",
                    "description": "Optional provider ID."
                }
            },
            "required": ["action"]
        })));
    }

    // 36. music.lyrics (show, hide, toggle synced lyrics on the Now Playing screen)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "music.lyrics",
            "Show, hide, or toggle synced lyrics on the Now Playing screen.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let action = args
                        .get("action")
                        .and_then(Value::as_str)
                        .unwrap_or("show");
                    let now_playing = match action {
                        "show" | "open" | "on" => c.music.set_lyrics_visible(true),
                        "hide" | "close" | "off" => c.music.set_lyrics_visible(false),
                        "toggle" => c.music.toggle_lyrics(),
                        other => {
                            return Err(tool_err(format!("unsupported lyrics action '{other}'")));
                        }
                    };
                    let _ = c.settings.set_active_app("airplay");
                    Ok(json!({
                        "lyrics_visible": now_playing.lyrics_visible,
                        "now_playing": now_playing,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["show", "hide", "toggle"],
                    "description": "Whether to show, hide, or toggle synced lyrics."
                }
            }
        })));
    }

    // 37. music.set_default (set default voice player and/or default household account)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "music.set_default",
            "Set the household default music player (e.g. spotify, youtube_music, apple_music) and/or default account for unqualified voice requests.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    if let Some(provider) = args.get("provider").and_then(Value::as_str) {
                        c.music
                            .set_default_provider(provider)
                            .map_err(|e| tool_err(e.to_string()))?;
                    }
                    if let Some(account) = args.get("account").and_then(Value::as_str) {
                        c.music.set_default_account(Some(account.to_string()));
                    }
                    Ok(json!({
                        "default_provider": c.music.default_provider_id(),
                        "default_account": c.music.default_account_name(),
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "provider": {
                    "type": "string",
                    "description": "Default music provider ID or name (spotify, youtube_music, apple_music, youtube)."
                },
                "account": {
                    "type": "string",
                    "description": "Default household account display name or handle."
                }
            }
        })));
    }

    // 38. music.account_link (start least-friction QR/code login for a provider)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "music.account_link",
            "Start frictionless QR-code or device-code login to add a household account to a music provider.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let provider = args
                        .get("provider")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("music.account_link requires provider"))?;
                    let label = args.get("label").and_then(Value::as_str);
                    let challenge = c
                        .music
                        .start_account_link(provider, label, None)
                        .await
                        .map_err(|e| tool_err(e.to_string()))?;
                    Ok(json!({ "challenge": challenge }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "provider": {
                    "type": "string",
                    "description": "Music provider to link (spotify, youtube_music, youtube, apple_music, or plugin ID)."
                },
                "label": {
                    "type": "string",
                    "description": "Optional friendly household member label."
                }
            },
            "required": ["provider"]
        })));
    }

    // 39. music.account_switch (switch active household account or unlink one)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "music.account_switch",
            "Switch the active household account for a music provider, or remove/unlink an account.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let provider_ref = args
                        .get("provider")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let provider = if provider_ref.is_empty() {
                        let def = c
                            .music
                            .default_provider_id()
                            .ok_or_else(|| tool_err("no default music provider"))?;
                        c.music
                            .find_provider(&def)
                            .map_err(|e| tool_err(e.to_string()))?
                    } else {
                        c.music
                            .find_provider(provider_ref)
                            .map_err(|e| tool_err(e.to_string()))?
                    };
                    let account = args
                        .get("account")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("music.account_switch requires account"))?;
                    let remove = args
                        .get("remove")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if remove {
                        let removed = c
                            .music
                            .accounts()
                            .remove(provider.id(), account)
                            .map_err(|e| tool_err(e.to_string()))?;
                        Ok(json!({
                            "provider": provider.id(),
                            "removed": removed,
                            "accounts": c.music.accounts().list_public(),
                        }))
                    } else {
                        let active = c
                            .music
                            .accounts()
                            .switch_active(provider.id(), account)
                            .map_err(|e| tool_err(e.to_string()))?;
                        Ok(json!({
                            "provider": provider.id(),
                            "active_account": active,
                        }))
                    }
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "provider": {
                    "type": "string",
                    "description": "Optional provider ID/name (defaults to default music provider)."
                },
                "account": {
                    "type": "string",
                    "description": "Account display name, handle, or ID."
                },
                "remove": {
                    "type": "boolean",
                    "description": "Set true to unlink/remove the account instead of switching to it."
                }
            },
            "required": ["account"]
        })));
    }

    // 39b. music.account_unlink (owner-only token revocation & cleanup)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "music.account_unlink",
            "Revoke and purge a linked music account and its OAuth tokens from disk and memory.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let provider_ref = args
                        .get("provider")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let provider = if provider_ref.is_empty() {
                        let def = c
                            .music
                            .default_provider_id()
                            .ok_or_else(|| tool_err("no default music provider"))?;
                        c.music
                            .find_provider(&def)
                            .map_err(|e| tool_err(e.to_string()))?
                    } else {
                        c.music
                            .find_provider(provider_ref)
                            .map_err(|e| tool_err(e.to_string()))?
                    };
                    let account = args
                        .get("account")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("music.account_unlink requires account"))?;
                    let removed = c
                        .music
                        .accounts()
                        .remove(provider.id(), account)
                        .map_err(|e| tool_err(e.to_string()))?;
                    c.music.prefetch_cache().invalidate_provider(provider.id());
                    Ok(json!({
                        "provider": provider.id(),
                        "removed": removed,
                        "accounts": c.music.accounts().list_public(),
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "provider": { "type": "string" },
                "account": { "type": "string" }
            },
            "required": ["account"]
        })));
    }

    // 39c. music.speaker_pref (owner-only CAM++ speaker -> preferred music provider/account binding)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "music.speaker_pref",
            "Configure or list device-local speaker-to-music provider/account bindings (strictly isolated from VoiceMemory).",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let action = args
                        .get("action")
                        .and_then(Value::as_str)
                        .unwrap_or("set")
                        .trim()
                        .to_ascii_lowercase();
                    if action == "list" {
                        return Ok(json!({
                            "speaker_prefs": c.music.speaker_prefs().list(),
                        }));
                    }
                    let speaker_id = args
                        .get("speaker_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("music.speaker_pref requires speaker_id"))?;
                    if action == "remove" || action == "clear" {
                        let removed = c
                            .music
                            .speaker_prefs()
                            .remove(speaker_id)
                            .map_err(|e| tool_err(e.to_string()))?;
                        return Ok(json!({
                            "removed": removed,
                            "speaker_prefs": c.music.speaker_prefs().list(),
                        }));
                    }
                    let provider = args
                        .get("provider")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let provider_id = if let Some(p) = provider {
                        Some(
                            c.music
                                .find_provider(p)
                                .map_err(|e| tool_err(e.to_string()))?
                                .id()
                                .to_string(),
                        )
                    } else {
                        None
                    };
                    let account = args
                        .get("account")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let saved = c
                        .music
                        .speaker_prefs()
                        .set(speaker_id, provider_id.as_deref(), account)
                        .map_err(|e| tool_err(e.to_string()))?;
                    Ok(json!({
                        "pref": saved,
                        "speaker_prefs": c.music.speaker_prefs().list(),
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["set", "remove", "clear", "list"] },
                "speaker_id": { "type": "string" },
                "provider": { "type": "string" },
                "account": { "type": "string" }
            }
        })));
    }

    // 39d. music.sleep_timer (quiet 30s log fade + silent stop for active music or ambient)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "music.sleep_timer",
            "Attach, update, or cancel a silent 30s log-fade sleep timer for music playback.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let mins_raw = args
                        .get("sleep_mins")
                        .or_else(|| args.get("duration_mins"))
                        .or_else(|| args.get("minutes"))
                        .or_else(|| args.get("mins"))
                        .and_then(|v| {
                            v.as_u64()
                                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
                        });
                    let sleep_mins = mins_raw.filter(|&m| m > 0).map(|m| m.clamp(1, 720) as u32);
                    let now_ms = Utc::now().timestamp_millis().max(0) as u64;
                    let state = c.ambient.set_sleep_timer(
                        crate::ambient::SleepTarget::Music,
                        sleep_mins,
                        now_ms,
                    );
                    Ok(json!({
                        "sleep_mins": sleep_mins,
                        "sleep_timer": state,
                        "quiet_ack": true,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "sleep_mins": { "type": "integer" },
                "duration_mins": { "type": "integer" },
                "minutes": { "type": "integer" }
            }
        })));
    }

    // 39e. music.transfer (SameHome-scoped room playback handoff via FamilyLink)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "music.transfer",
            "Transfer current playing music to a linked SameHome Quack unit and stop local playback.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let target = args
                        .get("target_room")
                        .or_else(|| args.get("room"))
                        .or_else(|| args.get("peer"))
                        .or_else(|| args.get("target"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("music.transfer requires target_room or peer"))?;
                    let np = c.music.now_playing();
                    if !(np.playing || np.paused) || np.title.trim().is_empty() {
                        return Err(tool_err("No active music track to transfer."));
                    }
                    let query = if np.artist.trim().is_empty() {
                        np.title.clone()
                    } else {
                        format!("{} {}", np.title.trim(), np.artist.trim())
                    };
                    let payload = crate::family_link::MusicTransferPayload {
                        query,
                        provider: np.active_provider_id.clone(),
                        title: Some(np.title.clone()),
                        artist: (!np.artist.is_empty()).then_some(np.artist.clone()),
                        position_ms: np.position_ms,
                        source_unit_name: Some(c.family_link.unit_name()),
                        media_kind: None,
                        video_id: None,
                        audio_only: false,
                    };
                    let peer = c
                        .family_link
                        .transfer_music_to_peer(target, &payload)
                        .await
                        .map_err(tool_err)?;
                    let _ = c.music.stop_local();
                    Ok(json!({
                        "transferred": true,
                        "target": peer,
                        "title": np.title,
                        "quiet_ack": true,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "target_room": { "type": "string" },
                "room": { "type": "string" },
                "peer": { "type": "string" }
            }
        })));
    }

}
