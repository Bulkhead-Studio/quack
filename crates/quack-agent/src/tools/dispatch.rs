// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

use std::sync::Arc;
use std::time::Instant;

use adk_core::{CallbackContext, ToolContext};
use adk_plugin::{AfterToolCallResult, BeforeToolCallResult};
use serde_json::{Value, json};

use super::runtime::QuackRuntime;
use crate::policy::{CallerPrincipal, QuackToolContext};
use crate::trace::ToolTraceEntry;
use crate::voice_facade::resolve_voice_facade_call;

/// Result of one governed tool invocation.
#[derive(Debug, Clone)]
pub struct ToolInvocationResult {
    pub tool: String,
    pub ok: bool,
    pub duration_ms: u64,
    pub output: Value,
}

fn allowlisted_youtube_control_action(raw: Option<&str>) -> Option<&'static str> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "pause" => Some("pause"),
        "resume" => Some("resume"),
        "play" => Some("play"),
        "seek" => Some("seek"),
        "seek_delta" => Some("seek_delta"),
        "stop" => Some("stop"),
        "next" => Some("next"),
        "previous" => Some("previous"),
        "browse" => Some("browse"),
        "toggle_autoplay" => Some("toggle_autoplay"),
        "autoplay_on" => Some("autoplay_on"),
        "autoplay_off" => Some("autoplay_off"),
        "cancel_autoplay" => Some("cancel_autoplay"),
        "audio_only" => Some("audio_only"),
        "captions" => Some("captions"),
        "find_moment" => Some("find_moment"),
        "continue" => Some("continue"),
        "transfer" => Some("transfer"),
        _ => None,
    }
}

fn is_canonical_error_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 48
        && code
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
}

fn sanitized_tool_error_code(tool: &str, output: &Value) -> String {
    let raw_code = output
        .get("code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|c| is_canonical_error_code(c));
    let err_low = output
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();

    if tool == "canvas.show" || tool == "canvas.interact" {
        if err_low.contains("conflicting picture and document") {
            return "canvas.conflicting_picture_request".into();
        }
        if err_low.contains("unknown template_kind") {
            return "canvas.unknown_template".into();
        }
        if err_low.contains("requires either pack_id or non-empty brief") {
            return "canvas.missing_brief".into();
        }
        if err_low.contains("no active board") {
            return "canvas.no_active_board".into();
        }
        if err_low.contains("cameo_character_id requires") {
            return "canvas.cameo_requires_duck_story".into();
        }
        if err_low.contains("quack.focus.sleep_locked") {
            return "quack.focus.sleep_locked".into();
        }
        if err_low.contains("quack.canvas.busy") {
            return "quack.canvas.busy".into();
        }
        if err_low.contains("quack.policy.family_unsafe") || err_low.contains("policy_blocked") {
            return "quack.policy.family_unsafe".into();
        }
        if err_low.contains("visual_unconfigured") {
            return "canvas.visual_unconfigured".into();
        }
        if err_low.contains("visual_busy") {
            return "canvas.visual_busy".into();
        }
        if err_low.contains("not found") || err_low.contains("no such") || err_low.contains("missing") {
            return "canvas.pack_not_found".into();
        }
        if err_low.contains("no matching visible canvas") {
            return "quack.canvas.not_visible".into();
        }
        if err_low.contains("requires command") {
            return "canvas.missing_command".into();
        }
    }

    if let Some(code) = raw_code {
        return code.to_owned();
    }
    "error".into()
}

impl QuackRuntime {
    /// Only registered names and sanitized structural status keys enter diagnostics.
    /// Malformed provider tool names, raw speech, and private memory/family payloads never enter traces.
    pub fn voice_tool_trace(&self, result: &ToolInvocationResult, started_ms: u64) -> ToolTraceEntry {
        let registered = self
            .tools
            .get(&result.tool)
            .map(|tool| tool.name());
        let tool = registered.unwrap_or("unknown").to_owned();
        let (action_summary, status) = match registered {
            Some(
                "sounds.play"
                    | "sounds.ambient"
                    | "sounds.replay"
                    | "sounds.different"
                    | "sounds.create"
                    | "sounds.answer_request"
                    | "sounds.close",
            ) => {
                let st = result
                    .output
                    .get("status")
                    .and_then(Value::as_str)
                    .map(|s| crate::state::normalize_subject(s))
                    .filter(|s| !s.is_empty());
                // Structural action name only — never include subjects/payloads in diagnostic traces.
                let summary = tool.strip_prefix("sounds.").map(str::to_owned);
                (summary, st)
            }
            Some("jobs.list" | "jobs.cancel" | "jobs.dismiss" | "jobs.clear") => {
                let act = tool.strip_prefix("jobs.").map(str::to_owned);
                let st = if result.ok { Some("ok".into()) } else { Some("error".into()) };
                (act, st)
            }
            Some("music.play" | "music.control" | "youtube.play")
                if result.output["superseded"] == true
                    || result.output["status"] == "superseded" =>
            {
                (None, Some("superseded".into()))
            }
            Some("music.play") if result.ok && !crate::duplex::music_play_started(&result.output) => {
                (None, Some("not_started".into()))
            }
            Some("music.play") if !result.ok && result.output["code"] == "no_confident_match" => {
                (None, Some("no_confident_match".into()))
            }
            Some("youtube.control") => {
                let action = allowlisted_youtube_control_action(
                    result.output.get("action").and_then(Value::as_str),
                )
                .map(str::to_owned);
                let status = if result.ok {
                    result
                        .output
                        .get("status")
                        .and_then(Value::as_str)
                        .map(crate::state::normalize_subject)
                        .filter(|s| !s.is_empty() && s.len() <= 32)
                        .or_else(|| Some("ok".into()))
                } else {
                    let err_low = result
                        .output
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let tag = if err_low.contains("no active youtube video") {
                        "no_active_video"
                    } else if err_low.contains("position_secs") {
                        "missing_position"
                    } else if err_low.contains("requires action") {
                        "missing_action"
                    } else if err_low.contains("requires query") {
                        "missing_query"
                    } else if err_low.contains("requires target_room") {
                        "missing_target"
                    } else if err_low.contains("watch history") {
                        "no_history"
                    } else if err_low.contains("policy")
                        || err_low.contains("blocked")
                        || err_low.contains("cap")
                    {
                        "policy_blocked"
                    } else if err_low.contains("unknown") || err_low.contains("unsupported") {
                        "invalid_action"
                    } else if result.output["code"] == "quack.tool.invalid_input" {
                        "invalid_input"
                    } else {
                        "error"
                    };
                    Some(tag.into())
                };
                (action, status)
            }
            Some("web.search") => {
                let status = if result.ok {
                    "ok"
                } else if result.output["code"] == "quack.tool.web_search_depleted" {
                    "credits_depleted"
                } else {
                    "error"
                };
                (Some("search".into()), Some(status.into()))
            }
            Some("screen.act") => {
                let role = result
                    .output
                    .get("role")
                    .and_then(Value::as_str)
                    .filter(|r| {
                        matches!(
                            *r,
                            "button" | "toggle" | "item" | "step" | "slider" | "media" | "close"
                        )
                    })
                    .map(str::to_owned);
                let status = if result.ok {
                    match result.output.get("status").and_then(Value::as_str) {
                        Some("done") => "done",
                        Some("noop") => "noop",
                        Some("confirmation_required") => "confirmation_required",
                        Some("touch_confirmation_required") => "touch_confirmation_required",
                        _ => "ok",
                    }
                } else {
                    match result.output.get("code").and_then(Value::as_str) {
                        Some("quack.screen.stale_generation") => "stale",
                        Some("quack.screen.private_surface") => "private_refused",
                        Some("quack.screen.risk_never") => "risk_never",
                        Some("quack.screen.target_not_found") => "not_found",
                        Some("quack.screen.ambiguous_target") => "ambiguous",
                        _ => "error",
                    }
                };
                (role, Some(status.into()))
            }
            Some("memory" | "family") | None => (None, None),
            Some(_) => {
                let st = result
                    .output
                    .get("status")
                    .and_then(Value::as_str)
                    .map(crate::state::normalize_subject)
                    .filter(|s| !s.is_empty() && s.len() <= 32)
                    .or_else(|| Some(if result.ok { "ok".into() } else { "error".into() }));
                (None, st)
            }
        };
        let error_code = (!result.ok).then(|| sanitized_tool_error_code(&tool, &result.output));
        if let Some(code) = error_code.as_deref() {
            log::warn!(
                event = "quack_tool_failed",
                tool = tool.as_str(),
                error_code = code,
                duration_ms = result.duration_ms;
                "Voice tool call failed"
            );
        }
        ToolTraceEntry {
            tool,
            principal: CallerPrincipal::FamilyVoice.as_str().to_owned(),
            action_summary,
            status,
            error_code,
            started_ms,
            duration_ms: result.duration_ms,
            ok: result.ok,
        }
    }

    /// The live bridge supplies a fresh request capability outside model-controlled arguments.
    pub async fn invoke_for_voice(
        &self,
        request: &Arc<crate::voice_memory::VoiceMemoryRequest>,
        name: &str,
        args: Value,
    ) -> ToolInvocationResult {
        let result = crate::voice_memory::CURRENT_REQUEST.scope(
            Arc::clone(request),
            self.invoke(CallerPrincipal::FamilyVoice, name, args),
        ).await;
        if result.ok && result.tool == "music.play" {
            request.played(&result.output).await;
        }
        result
    }

    /// Invoke any tool through the single `adk-plugin` policy pipeline (`before_tool_call` ->
    /// `Tool::execute` -> `after_tool_call`).
    pub async fn invoke(
        &self,
        principal: CallerPrincipal,
        name: &str,
        args: Value,
    ) -> ToolInvocationResult {
        crate::policy::CURRENT_MCP_SECOND_OPINION_ESCALATED
            .scope(
                std::sync::atomic::AtomicBool::new(false),
                self.invoke_inner(principal, name, args),
            )
            .await
    }

    async fn invoke_inner(
        &self,
        principal: CallerPrincipal,
        name: &str,
        args: Value,
    ) -> ToolInvocationResult {
        let started = Instant::now();
        self.ctx.traces.record_tool_call();

        let (resolved_name, resolved_args) = if principal == CallerPrincipal::FamilyVoice {
            match resolve_voice_facade_call(name, args) {
                Ok(pair) => pair,
                Err(err) => {
                    return ToolInvocationResult {
                        tool: name.to_string(),
                        ok: false,
                        duration_ms: started.elapsed().as_millis() as u64,
                        output: json!({
                            "error": err,
                            "code": "quack.tool.invalid_input",
                        }),
                    };
                }
            }
        } else {
            (name.to_string(), args)
        };

        let Some(tool) = self.resolve_tool(&resolved_name) else {
            return ToolInvocationResult {
                tool: resolved_name,
                ok: false,
                duration_ms: started.elapsed().as_millis() as u64,
                output: json!({ "error": format!("unknown tool '{name}'") }),
            };
        };

        let canonical_name = tool.name().to_string();
        let ctx = Arc::new(QuackToolContext::new(
            principal,
            &canonical_name,
            resolved_args.clone(),
        ));
        let cb_ctx: Arc<dyn CallbackContext> = ctx.clone();

        let final_args = match self
            .plugins
            .run_before_tool_call(tool.clone(), resolved_args, cb_ctx.clone())
            .await
        {
            Ok(BeforeToolCallResult::Continue(a)) => a,
            Ok(BeforeToolCallResult::ShortCircuit(v)) => {
                return ToolInvocationResult {
                    tool: canonical_name,
                    ok: true,
                    duration_ms: started.elapsed().as_millis() as u64,
                    output: v,
                };
            }
            Err(e) => {
                return ToolInvocationResult {
                    tool: canonical_name,
                    ok: false,
                    duration_ms: started.elapsed().as_millis() as u64,
                    output: json!({
                        "error": e.message,
                        "code": e.code,
                        "category": e.category.to_string(),
                    }),
                };
            }
        };

        // ExternalMcp `canvas.interact` must refuse private foreground surfaces just like `screen.act`.
        if principal == CallerPrincipal::ExternalMcp && canonical_name == "canvas.interact" {
            let screen = crate::screen_context::VisibleScreenSnapshot::capture(
                &self.ctx,
                &self.ctx.settings.get(),
            );
            if screen.private {
                return ToolInvocationResult {
                    tool: canonical_name,
                    ok: false,
                    duration_ms: started.elapsed().as_millis() as u64,
                    output: json!({
                        "code": "quack.screen.private_surface",
                        "error": "Refused canvas interaction on private surface (personal_redacted)",
                    }),
                };
            }
        }

        // Recheck foreground after policy awaits. A previous tool receipt is not proof
        // that the board is still installed or visible under the current overlay.
        if principal == CallerPrincipal::FamilyVoice
            && (matches!(canonical_name.as_str(), "canvas.interact" | "canvas.close")
                || (canonical_name == "canvas.show" && final_args["update_current"] == true))
            && self.ctx.live_surface_state().observed.is_some()
        {
            let screen = crate::screen_context::VisibleScreenSnapshot::capture(
                &self.ctx,
                &self.ctx.settings.get(),
            );
            let resume = canonical_name == "canvas.interact" && final_args["command"] == "resume";
            if (resume && screen.resume.is_none())
                || (!resume && screen.canvas.is_none())
                || (!resume
                    && canonical_name != "canvas.close"
                    && self.ctx.canvas.board_revision().is_some()
                    && !screen.board_visible)
            {
                return ToolInvocationResult {
                    tool: canonical_name,
                    ok: false,
                    duration_ms: started.elapsed().as_millis() as u64,
                    output: json!({"code":"quack.canvas.not_visible","error":"No matching visible canvas"}),
                };
            }
        }

        let tool_ctx: Arc<dyn ToolContext> = ctx.clone();
        let (ok, raw_result) = match tool.execute(tool_ctx, final_args.clone()).await {
            Ok(v) => (true, v),
            Err(e) => {
                let structured = if e.code == "quack.tool.music_refusal"
                    && let Ok(refusal) =
                        serde_json::from_str::<crate::music::MusicRefusal>(&e.message)
                {
                    let mut obj = serde_json::to_value(&refusal).unwrap_or_else(|_| json!({}));
                    if let Some(m) = obj.as_object_mut() {
                        m.insert("error".into(), json!(refusal.remediation));
                        m.insert("category".into(), json!(e.category.to_string()));
                    }
                    Some(obj)
                } else {
                    None
                };
                let mut err_obj = structured.unwrap_or_else(|| {
                    json!({
                        "error": e.message,
                        "code": e.code,
                        "category": e.category.to_string(),
                    })
                });
                if canonical_name == "youtube.control"
                    && let Some(action) = allowlisted_youtube_control_action(
                        final_args.get("action").and_then(Value::as_str),
                    )
                    && let Some(map) = err_obj.as_object_mut()
                {
                    map.entry("action".to_string())
                        .or_insert_with(|| json!(action));
                }
                if canonical_name == "screen.act"
                    && e.code == "quack.screen.stale_generation"
                    && let Some(map) = err_obj.as_object_mut()
                {
                    map.insert("stale".into(), json!(true));
                    map.insert(
                        "current_screen_gen".into(),
                        json!(self.ctx.screen_generation()),
                    );
                }
                (false, err_obj)
            }
        };

        let mut final_output = match self
            .plugins
            .run_after_tool_call(tool, &final_args, raw_result.clone(), cb_ctx)
            .await
        {
            Ok(AfterToolCallResult::Continue(v)) => v,
            Err(_) => raw_result,
        };

        if matches!(canonical_name.as_str(), "home.set" | "home.scene")
            || (ok && (canonical_name == "settings.undo"
                || (canonical_name == "settings.patch" && final_args.get("presence_auto_sync").is_some())))
        {
            self.ctx.home_refresh.notify_one();
        }
        if ok {
            if matches!(principal, CallerPrincipal::TouchUi | CallerPrincipal::FamilyVoice)
                && ((canonical_name == "sounds.play" && final_output["status"] == "cache_miss"
                    && final_output["partial_match"] == false)
                    || (canonical_name == "sounds.different" && final_output["status"] == "no_alternate")
                    || (canonical_name == "screen.act" && final_output["result"]["status"] == "no_alternate"))
            {
                self.ctx.sound_requests.offer(&self.ctx, &mut final_output);
            } else if matches!(canonical_name.as_str(),
                "media.stop" | "sounds.close" | "app.open" | "canvas.show" | "music.play" | "youtube.play")
                || (canonical_name == "screen.act" && final_output["status"] == "done")
            {
                self.ctx.sound_requests.clear();
            }
            if canonical_name == "canvas.show"
                && final_args.get("update_current").and_then(Value::as_bool) != Some(true)
            {
                let snap = self.ctx.canvas.snapshot();
                // Launching a new interactive game or canvas takes clean ownership of the screen
                // and speaker so active Music/YouTube/Sounds/Ambient never compete with game clues
                // and the model never needs to pair `media.stop` with `canvas.show`.
                if snap.active {
                    let _ = self.ctx.stop_competing_media_preserving_canvas();
                }
            }
            self.record_screen_moment_for_tool(&canonical_name, &final_output);
        }

        ToolInvocationResult {
            tool: canonical_name,
            ok,
            duration_ms: started.elapsed().as_millis() as u64,
            output: final_output,
        }
    }

    fn record_screen_moment_for_tool(&self, tool: &str, output: &Value) {
        match tool {
            "sounds.play" | "sounds.replay" | "sounds.different" | "sounds.remix" => {
                if let Some(p) = self.ctx.sounds.active() {
                    let photo = if p.image_count > 1 {
                        format!(" (photo {}/{})", p.image_index + 1, p.image_count)
                    } else {
                        String::new()
                    };
                    let variant = p
                        .variant_label
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(|v| format!(" [{v}]"))
                        .unwrap_or_default();
                    self.ctx.events.record_screen_moment(
                        "sounds",
                        format!("Sound Pack {}{variant}{photo}", p.title),
                    );
                }
            }
            "sounds.close" => {
                self.ctx
                    .events
                    .record_screen_moment("clock", "Closed Sound Pack");
            }
            "sounds.ambient" => {
                let amb = self.ctx.ambient.state();
                if amb.active {
                    let label = amb.label.or(amb.preset_id).unwrap_or_else(|| "Ambient".into());
                    self.ctx
                        .events
                        .record_screen_moment("ambient", format!("Ambient soundscape: {label}"));
                } else {
                    self.ctx
                        .events
                        .record_screen_moment("ambient", "Stopped ambient soundscape");
                }
            }
            "app.open" => {
                if let Some(app) = output.get("app").and_then(Value::as_str) {
                    let label = match app {
                        "photos" => "Opened Photo Frame".to_string(),
                        "sounds" => "Opened Sounds Library".to_string(),
                        "play" => "Opened Games".to_string(),
                        "clock" => "Returned to Clock".to_string(),
                        other => format!("Opened {other}"),
                    };
                    self.ctx.events.record_screen_moment(app, label);
                }
            }
            "canvas.show" => {
                let cs = self.ctx.canvas.snapshot();
                if cs.active {
                    self.ctx.events.record_screen_moment(
                        "canvas",
                        format!("Canvas activity: {}", cs.title),
                    );
                }
            }
            "canvas.close" => {
                self.ctx
                    .events
                    .record_screen_moment("clock", "Closed Canvas activity");
            }
            "music.play" | "music.pause" | "music.resume" | "music.stop" => {
                let np = self.ctx.music.now_playing();
                if !np.title.trim().is_empty() {
                    let state = if np.playing && !np.paused {
                        "Playing"
                    } else if np.paused {
                        "Paused"
                    } else {
                        "Stopped"
                    };
                    let artist = if np.artist.trim().is_empty() {
                        String::new()
                    } else {
                        format!(" by {}", np.artist)
                    };
                    self.ctx.events.record_screen_moment(
                        "music",
                        format!("Music ({state}): {}{artist}", np.title),
                    );
                }
            }
            "youtube.play" | "youtube.close" => {
                let yt = self.ctx.youtube.playback_state();
                if let Some(title) = yt.title.as_deref().filter(|t| !t.trim().is_empty())
                    && matches!(yt.status, crate::youtube::YouTubeStatus::Playing | crate::youtube::YouTubeStatus::Paused)
                {
                    self.ctx
                        .events
                        .record_screen_moment("youtube", format!("YouTube: {title}"));
                } else if tool == "youtube.close" {
                    self.ctx
                        .events
                        .record_screen_moment("clock", "Closed YouTube");
                }
            }
            "cameras.open"
            | "cameras.show"
            | "cameras.set_layout"
            | "cameras.select_slot"
            | "cameras.set_audio"
            | "cameras.back"
            | "cameras.set_constant_monitor" => {
                let summary = {
                    let cams = self.ctx.cameras.lock().unwrap();
                    if cams.is_open() {
                        let slots: Vec<String> = cams
                            .active_slots()
                            .map(|c| {
                                if cams.is_unmuted(&c.id) {
                                    format!("{} (unmuted)", c.name)
                                } else {
                                    c.name.clone()
                                }
                            })
                            .collect();
                        Some(format!("Camera Wall: {}", slots.join(", ")))
                    } else {
                        None
                    }
                };
                if let Some(label) = summary {
                    // Dismiss any foreground overlays (Photo Frame, Sounds, Canvas) so voice-opened
                    // cameras appear immediately on screen.
                    let _ = self.ctx.canvas.close();
                    let _ = self.ctx.sounds.close();
                    let _ = self.ctx.screensaver.stop();
                    self.ctx.events.record_screen_moment("cameras", label);
                } else {
                    self.ctx
                        .events
                        .record_screen_moment("clock", "Closed Camera Wall");
                }
            }
            "cameras.close" => {
                self.ctx
                    .events
                    .record_screen_moment("clock", "Closed Camera Wall");
            }
            _ => {}
        }
    }

}
