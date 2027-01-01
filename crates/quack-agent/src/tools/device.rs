// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use adk_core::Tool;
use adk_tool::FunctionTool;
use chrono::{Local, Utc};
use serde_json::{Value, json};

use super::context::{RuntimeContext, SpeakerVolumeAction};
use super::schema::{FunctionToolSchemaExt, SchemaFunctionTool, tool_err};
use crate::jobs::JobStatus;
use crate::policy::CallerPrincipal;
use crate::voice_facade::REQUEST_RESTART_TOOL;

pub(super) fn register(tools: &mut BTreeMap<String, Arc<dyn Tool>>, ctx: &Arc<RuntimeContext>) {
    let mut add = |tool: SchemaFunctionTool| {
        tools.insert(tool.name().to_string(), Arc::new(tool));
    };

    let router = Arc::clone(&ctx.system2);
    let memory = crate::voice_memory::definition();
    add(FunctionTool::new(
        "memory",
        memory.description.as_deref().unwrap_or_default(),
        move |_ctx, args| {
            let request = crate::voice_memory::CURRENT_REQUEST.try_with(Arc::clone);
            let router = Arc::clone(&router);
            async move {
                request.map_err(|_| tool_err("An active voice request is required."))?
                    .call(args, &router).await.map_err(tool_err)
            }
        },
    ).with_parameters_schema_value(memory.parameters.unwrap()));

    add(FunctionTool::new(
        REQUEST_RESTART_TOOL,
        "Ask for a touchscreen confirmation to restart Quack.",
        |_tctx, _args| async {
            Ok(json!({
                "status": "touch_confirmation_required",
                "message": "Ask the user to tap Restart on the device. Quack has not restarted.",
            }))
        },
    )
    .with_read_only(true)
    .with_parameters_schema_value(json!({"type": "object", "properties": {}})));

    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "speaker.volume",
            "Set speaker percent, adjust by ten-point steps, mute, unmute or read volume.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let value = args.get("value");
                    let action = match (args["action"].as_str(), value) {
                        (Some("set"), Some(v)) => match v.as_u64() {
                            Some(p @ 0..=100) => SpeakerVolumeAction::SetPercent(p as u8),
                            _ => return Err(tool_err("set requires percent 0..100")),
                        },
                        (Some("adjust"), Some(v)) => match v.as_i64() {
                            Some(n @ (-10..=-1 | 1..=10)) => SpeakerVolumeAction::AdjustLevels(n as i8),
                            _ => return Err(tool_err("adjust requires 1..10 signed steps")),
                        },
                        (Some("mute"), None) => SpeakerVolumeAction::Mute,
                        (Some("unmute"), None) => SpeakerVolumeAction::Unmute,
                        (Some("status"), None) => SpeakerVolumeAction::Status,
                        _ => return Err(tool_err("invalid speaker.volume action or value")),
                    };
                    let handler = c.speaker_volume.read().unwrap().clone()
                        .ok_or_else(|| tool_err("speaker volume unavailable"))?;
                    let (reply, receiver) = tokio::sync::oneshot::channel();
                    handler(action, reply).map_err(tool_err)?;
                    let state = tokio::time::timeout(Duration::from_secs(2), receiver).await
                        .map_err(|_| tool_err("speaker volume timed out"))?
                        .map_err(|_| tool_err("speaker volume request closed"))?
                        .map_err(tool_err)?;
                    Ok(json!({
                        "percent":state.percent, "level":state.percent.div_ceil(10), "muted":state.muted
                    }))
                }
            },
        ).with_parameters_schema_value(json!({
            "type":"object", "properties":{
                "action":{"type":"string","enum":["set","adjust","mute","unmute","status"]},
                "value":{"type":"integer","description":"Percent for set, signed steps for adjust."}
            }, "required":["action"]
        })));
    }

    // 1. device.status
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "device.status",
            "Read current device status (active App, clock face, volume, brightness, mute, timers).",
            move |tctx, _args| {
                let c = c.clone();
                async move {
                    let s = c.settings.get();
                    let jobs = c.jobs.list_visible(
                        None,
                        None,
                        CallerPrincipal::from_user_id(tctx.user_id()).is_maintainer(),
                    );
                    let mut out = json!({
                        "active_app": s.active_app,
                        "clock_face": s.clock_face.as_str(),
                        "accent": s.accent.as_str(),
                        "palette": s.accent.palette_id(),
                        "launcher": s.launcher.as_str(),
                        "volume": s.volume,
                        "brightness": s.brightness,
                        "night_mode": s.night_mode,
                        "focus_mode": s.focus_mode,
                        "muted": s.muted,
                        "revision": s.revision,
                        "active_timers": c.timers.list().len(),
                        "active_sound_decoded_bytes": c.sounds.active_decoded_bytes(),
                        "preloaded_packs_count": c.sounds.preloaded_packs_count(),
                        "active_jobs_count": jobs.active_count,
                        "ready_jobs_count": jobs.ready_count,
                        "home_configured": c.home_configured(),
                        "screensaver": c.screensaver.compact_summary(&s),
                        "linked_units_count": c.family_link.linked_peer_count(),
                    });
                    let now_utc = Utc::now();
                    let cal_next = c.calendar.cached_next(now_utc);
                    if let Some(ev) = cal_next.as_ref() {
                        out["calendar_next"] = serde_json::to_value(ev).unwrap();
                    }
                    if let Some(glance) =
                        c.family_link
                            .clock_glance(now_utc, cal_next.as_ref(), s.focus_mode)
                    {
                        out["family_glance"] = serde_json::to_value(glance).unwrap();
                    }
                    Ok(out)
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

    // 2. device.snapshot (maintainer-only via adk-plugin)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "device.snapshot",
            "Capture a complete structured snapshot of device state, active App, Packs, timers, and session.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let s = c.settings.get();
                    let home_cfg = c.home_configured();
                    let bg = c
                        .characters
                        .effective_stage_background(&s.active_character_id, s.character_visible);
                    let jobs = c.jobs.list(None, None);
                    let mut out = json!({
                        "timestamp": Utc::now().to_rfc3339(),
                        "settings": s,
                        "stage_background": bg,
                        "characters": c.characters.list(
                            &s.active_character_id,
                            s.character_visible,
                            &s.disabled_characters,
                        ),
                        "undo_depth": c.settings.undo_depth(),
                        "apps": c.available_apps(),
                        "home_configured": home_cfg,
                        "timers": c.timers.list(),
                        "active_sound": c.sounds.active(),
                        "active_sound_decoded_bytes": c.sounds.active_decoded_bytes(),
                        "preloaded_packs_count": c.sounds.preloaded_packs_count(),
                        "sounds_packs": c.sounds.list_packs(),
                        "youtube": c.youtube.playback_state(),
                        "screensaver": c.screensaver.compact_summary(&s),
                        "active_jobs_count": jobs.active_count,
                        "ready_jobs_count": jobs.ready_count,
                        "jobs": jobs.jobs,
                        "session": c.sessions.status(),
                    });
                    if let Some(ev) = c.calendar.cached_next(Utc::now()) {
                        out["calendar_next"] = serde_json::to_value(ev).unwrap();
                    }
                    Ok(out)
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

    // 3. device.diagnostics (maintainer-only via adk-plugin)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "device.diagnostics",
            "Read per-turn monotonic ring-buffer traces and transport/AEC/underrun counters.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let limit = args
                        .get("limit")
                        .and_then(Value::as_u64)
                        .unwrap_or(16)
                        .clamp(1, 64) as usize;
                    let diag = c.traces.snapshot(limit);
                    let (requested, radio) = c.music.queue_counts();
                    let cameras_diag = {
                        let cams = c.cameras.lock().unwrap();
                        json!({
                            "count": cams.cameras().count(),
                            "open": cams.is_open(),
                            "layout": cams.layout(),
                            "sources": cams.sources_health(),
                        })
                    };
                    Ok(json!({
                        "diagnostics": diag,
                        "music_queue": {"requested": requested, "radio": radio},
                        "sound_creation": c.sounds_pipeline.creation_stats(),
                        "sound_requests": c.sound_requests.diagnostics(),
                        "picture_creation": c.canvas.picture_stats(),
                        "session": c.sessions.status(),
                        "api_usage": c.api_usage.summary(),
                        "youtube_lounge": c.youtube.lounge_public_status(),
                        "cameras": cameras_diag,
                    }))
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "limit": { "type": "integer", "description": "Maximum recent turns to return (1-64)." }
            }
        })));
    }


    // 10. app.list
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "app.list",
            "List available Quack Apps (omits Home when Home Integration is unconfigured).",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let home_cfg = c.home_configured();
                    Ok(json!({
                        "apps": c.available_apps(),
                        "active_app": c.settings.get().active_app,
                        "home_configured": home_cfg,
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

    // 11. app.open
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "app.open",
            "Open a Quack App screen (clock, sounds, home, youtube, airplay, photos, play, settings, timers, apps, cameras).",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let raw_app = args
                        .get("app")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();
                    if crate::state::retired_character_app(&raw_app) {
                        return Err(tool_err("the character library has been retired"));
                    }
                    let app = match raw_app.as_str() {
                        "games" | "game" => "play".to_string(),
                        _ => raw_app,
                    };
                    let allowed = c.available_apps();
                    if !allowed.contains(&app.as_str()) {
                        return Err(tool_err(format!(
                            "app '{app}' is not available (available: {})",
                            allowed.join(", ")
                        )));
                    }
                    let _ = c.canvas.close();
                    let mut screensaver_started = false;
                    let settings = {
                        // Hold `sound_surface_lock` across presentation-fence advance, sounds close,
                        // ambient teardown, and `set_active_app` so no in-flight remix can interleave.
                        let _surface_guard = c.sound_surface_lock.lock().unwrap();
                        let _ = c.sessions.begin_presentation();
                        let active_sound_pid = c.sounds.active().map(|p| p.presentation_id);
                        let _ = c.sounds.close();
                        if let Some(pid) = active_sound_pid {
                            let _ = c.ambient.stop_if_owner(pid);
                        }
                        if app == "cameras" {
                            c.cameras.lock().unwrap().open(None, None, None).map_err(|err| tool_err(err.to_string()))?;
                        } else if app == "photos" {
                            let has_photos = c
                                .screensaver
                                .list_albums()
                                .is_ok_and(|albs| albs.iter().any(|a| a.enabled && a.photo_count > 0));
                            if has_photos {
                                let s = c.settings.get();
                                let portrait = c.orientation_snapshot().active_stance == "portrait";
                                let slide = c
                                    .screensaver
                                    .start_with_on_this_day(
                                        None,
                                        None,
                                        portrait,
                                        &s.screensaver_style,
                                        &s.screensaver_album_mix,
                                        s.screensaver_on_this_day,
                                    )
                                    .map_err(|err| tool_err(err.to_string()))?;
                                screensaver_started = slide.is_some();
                            }
                        }
                        c.settings.set_active_app(&app).map_err(tool_err)?
                    };
                    if app == "photos" {
                        Ok(json!({
                            "ok": true,
                            "app": "photos",
                            "active_app": settings.active_app,
                            "revision": settings.revision,
                            "screensaver_started": screensaver_started,
                        }))
                    } else {
                        Ok(json!({
                            "active_app": settings.active_app,
                            "revision": settings.revision,
                        }))
                    }
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "app": {
                    "type": "string",
                    "enum": ["clock", "sounds", "home", "youtube", "airplay", "photos", "weather", "play", "settings", "timers", "apps", "cameras"],
                    "description": "App identifier to open."
                }
            },
            "required": ["app"]
        })));
    }

    // 12. media.stop
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "media.stop",
            "Immediately stop active audio/Sounds, YouTube, and Canvas playback (System 1 Stop).",
            move |tctx, _args| {
                let c = c.clone();
                async move {
                    let (stopped_sound, stopped_ambient, stopped_youtube, stopped_music, stopped_canvas) = {
                        // Advance presentation fence under `sound_surface_lock` so even after the
                        // UI clears `media_stop_requested`, a slow in-flight remix cannot commit.
                        let _surface_guard = c.sound_surface_lock.lock().unwrap();
                        let _ = c.sessions.begin_presentation();
                        let stopped_sound = c.sounds.stop();
                        let stopped_ambient = c.ambient.stop();
                        let stopped_youtube = c.youtube.stop();
                        let stopped_music = c.music.stop_local();
                        let stopped_canvas = c.canvas.close();
                        c.media_stop_requested.store(true, Ordering::Release);
                        (
                            stopped_sound,
                            stopped_ambient,
                            stopped_youtube,
                            stopped_music,
                            stopped_canvas,
                        )
                    };
                    let new_turn_id = if CallerPrincipal::from_user_id(tctx.user_id()) == CallerPrincipal::FamilyVoice {
                        // Keep the voice turn alive through its silent tool response.
                        c.sessions.current_turn_id()
                    } else {
                        c.sessions.barge_in()
                    };
                    Ok(json!({
                        "stopped": true,
                        "stopped_sound": stopped_sound,
                        "stopped_ambient": stopped_ambient,
                        "stopped_youtube": stopped_youtube,
                        "stopped_music": stopped_music,
                        "stopped_canvas": stopped_canvas,
                        "active_sound_decoded_bytes": c.sounds.active_decoded_bytes(),
                        "new_turn_id": new_turn_id,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }


    // 31. conversation.end (Gemini wire name `conversation_end`, FamilyVoice)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "conversation.end",
            "End the active voice turn: 'done' on goodbye (clears saved resume token), or 'not_addressed' to exit silently without clearing the resume token on side-talk, baby coos, or false wakes.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let reason = match args.get("reason") {
                        None => "done",
                        Some(Value::String(s)) if s.trim().eq_ignore_ascii_case("done") => "done",
                        Some(Value::String(s)) if s.trim().eq_ignore_ascii_case("not_addressed") => "not_addressed",
                        Some(_) => return Err(tool_err("conversation.end reason must be done or not_addressed")),
                    };
                    let preserve_resume = reason == "not_addressed";
                    let turn_id = c.mark_conversation_ended_with_options(preserve_resume);
                    Ok(json!({
                        "status": "ended",
                        "conversation_ended": true,
                        "preserve_resume": preserve_resume,
                        "resume_token_cleared": !preserve_resume,
                        "turn_id": turn_id,
                        "reason": reason,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "reason": {
                    "type": "string",
                    "enum": ["done", "not_addressed"],
                    "description": "Use 'done' on goodbye/finish, or 'not_addressed' to exit silently on side-talk, baby coos, or false wakes."
                }
            }
        })));
    }

    // 32. clock.now (Gemini wire name `clock_now`, FamilyVoice, read-only)
    {
        add(FunctionTool::new(
            "clock.now",
            "Return the real current local date, time, weekday, and timezone offset on this device.",
            move |_tctx, _args| async move {
                let now = Local::now();
                Ok(json!({
                    "local_iso": now.to_rfc3339(),
                    "date": now.format("%Y-%m-%d").to_string(),
                    "time_24h": now.format("%H:%M").to_string(),
                    "time_12h": now.format("%-I:%M %p").to_string(),
                    "seconds": now.format("%S").to_string(),
                    "weekday": now.format("%A").to_string(),
                    "utc_offset": now.format("%:z").to_string(),
                    "unix_timestamp": now.timestamp(),
                }))
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 24. jobs.list (read-only unified background task progress across sounds.create, character.create, etc.)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "jobs.list",
            "List active and recent background tasks (sounds.create, character.create, etc.) ordered newest-active first.",
            move |tctx, args| {
                let c = c.clone();
                async move {
                    let status = match args.get("status").and_then(Value::as_str) {
                        Some(s) if !s.trim().is_empty() => Some(
                            JobStatus::parse(s)
                                .ok_or_else(|| tool_err(format!("invalid job status '{s}'")))?,
                        ),
                        _ => None,
                    };
                    let kind = args
                        .get("kind")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let maintainer = CallerPrincipal::from_user_id(tctx.user_id()).is_maintainer();
                    let resp = c.jobs.list_visible(status, kind, maintainer);
                    Ok(serde_json::to_value(resp).unwrap())
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "status": {
                    "type": "string",
                    "enum": ["queued", "running", "ready", "failed", "cancelled"],
                    "description": "Optional status filter."
                },
                "kind": {
                    "type": "string",
                    "description": "Optional job kind filter (e.g. sounds.create, character.create)."
                }
            }
        })));
    }

    // 25. jobs.cancel (cancel an active queued/running background task cleanly)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "jobs.cancel",
            "Cancel an active queued or running background job cleanly without harming existing installed Packs.",
            move |tctx, args| {
                let c = c.clone();
                async move {
                    let job_id = args
                        .get("job_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("jobs.cancel requires job_id"))?;
                    let maintainer = CallerPrincipal::from_user_id(tctx.user_id()).is_maintainer();
                    let cancelled = c.jobs.cancel_visible(job_id, maintainer).map_err(tool_err)?;
                    Ok(json!({
                        "job": cancelled,
                        "cancelled": true,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "job_id": { "type": "string", "description": "Job ID to cancel." }
            },
            "required": ["job_id"]
        })));
    }

    // 25b. jobs.dismiss (dismiss a ready/failed/cancelled background task card cleanly)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "jobs.dismiss",
            "Dismiss a finished (ready, failed, or cancelled) background job from the task list.",
            move |tctx, args| {
                let c = c.clone();
                async move {
                    let job_id = args
                        .get("job_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("jobs.dismiss requires job_id"))?;
                    let maintainer = CallerPrincipal::from_user_id(tctx.user_id()).is_maintainer();
                    let dismissed = c.jobs.dismiss_visible(job_id, maintainer).map_err(tool_err)?;
                    Ok(json!({
                        "job": dismissed,
                        "dismissed": true,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "job_id": { "type": "string", "description": "Job ID to dismiss." }
            },
            "required": ["job_id"]
        })));
    }

    // 25c. jobs.clear (clear all finished ready/failed/cancelled background tasks in one call)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "jobs.clear",
            "Clear all finished (ready, failed, or cancelled) background tasks.",
            move |tctx, _args| {
                let c = c.clone();
                async move {
                    let maintainer = CallerPrincipal::from_user_id(tctx.user_id()).is_maintainer();
                    let cleared = c.jobs.clear_finished_visible(maintainer);
                    let remaining = c.jobs.list_visible(None, None, maintainer);
                    Ok(json!({
                        "cleared": cleared,
                        "remaining_count": remaining.jobs.len(),
                        "active_count": remaining.active_count,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

}
