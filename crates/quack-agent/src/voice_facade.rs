// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Consolidated Voice Facade (~18 tools) mapped onto canonical `QuackRuntime` tools.
//!
//! Reduces Gemini Live `setup.tools` wire declarations from ~45 granular tools (~19+ KB)
//! down to 18 domain-consolidated tools (17 without Home Assistant) under `6,500` bytes
//! while keeping canonical `QuackRuntime` tools, `CallerPrincipal::FamilyVoice` policy
//! enforcement, and `"confirmed"` stripping intact.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::tools::QuackRuntime;

/// Tool/function declaration for Realtime voice sessions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    /// Tool name.
    pub name: String,
    /// Tool description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// JSON Schema for parameters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameters: Option<Value>,
}

impl ToolDefinition {
    /// Create a new tool definition.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: None,
            parameters: None,
        }
    }

    /// Set the tool description.
    pub fn with_description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    /// Set the parameters schema.
    pub fn with_parameters(mut self, schema: Value) -> Self {
        self.parameters = Some(schema);
        self
    }
}

/// Hard upper bound on compact `functionDeclarations` JSON wire bytes for the Voice Facade.
pub const MAX_FACADE_SCHEMA_BYTES: usize = 6_400;

/// Hard upper bound on declared Voice Facade tool count (consolidated onto `screen_act`).
pub const MAX_FACADE_TOOL_COUNT: usize = 20;

/// Wire-footprint metrics for a set of Realtime `ToolDefinition` declarations.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoiceToolMetrics {
    pub tool_count: usize,
    pub schema_bytes: usize,
    pub estimated_tokens: usize,
}

/// Measure the exact compact JSON wire size of `functionDeclarations` for `defs`.
pub fn measure_tool_definitions(defs: &[ToolDefinition]) -> VoiceToolMetrics {
    let decls: Vec<Value> = defs
        .iter()
        .map(|t| {
            let mut obj = Map::new();
            obj.insert("name".into(), Value::String(t.name.clone()));
            if let Some(ref desc) = t.description {
                obj.insert("description".into(), Value::String(desc.clone()));
            }
            if let Some(ref params) = t.parameters {
                obj.insert("parameters".into(), params.clone());
            }
            Value::Object(obj)
        })
        .collect();
    let schema_bytes = serde_json::to_vec(&decls).map(|b| b.len()).unwrap_or(0);
    VoiceToolMetrics {
        tool_count: defs.len(),
        schema_bytes,
        estimated_tokens: schema_bytes.div_ceil(4),
    }
}

/// Build the consolidated Gemini Live `ToolDefinition` list (up to 20 with HA + web_search + memory).
///
/// All parameter schemas strictly conform to Gemini Live's JSON Schema subset (no `oneOf`,
/// `anyOf`, `allOf`, `additionalProperties`, `$schema`, or `default`; `enum` only on strings).
pub fn voice_facade_tool_definitions(runtime: &QuackRuntime) -> Vec<ToolDefinition> {
    let mut spoken_langs = runtime.ctx.locale().normalized().spoken_languages;
    spoken_langs.truncate(crate::state::MAX_SPOKEN_LANGUAGES);
    let mut defs = Vec::with_capacity(MAX_FACADE_TOOL_COUNT);

    defs.push(
        ToolDefinition::new("sounds")
            .with_description("Sounds")
            .with_parameters(json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["play", "search", "ambient", "remix", "replay", "different", "close", "create"] },
                    "subject": { "type": "string" },
                    "qualifier": { "type": "string" },
                    "category": { "type": "string" },
                    "ambient_bed": { "type": "string" },
                    "sleep_mins": { "type": "integer" },
                    "lang": { "type": "string", "enum": spoken_langs, "description": "ISO lang." }
                },
                "required": ["action"]
            })),
    );

    if runtime.music_configured() {
        defs.push(
            ToolDefinition::new("music")
                .with_description("Music; restart=seek(0)")
                .with_parameters(json!({
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["play", "discover", "pause", "resume", "next", "previous", "seek", "stop", "lyrics", "sleep_timer", "transfer"] },
                        "query": { "type": "string" },
                        "provider": { "type": "string" },
                        "account": { "type": "string" },
                        "sleep_mins": { "type": "integer" },
                        "target_room": { "type": "string" },
                        "position_secs": { "type": "integer" },
                        "delta_secs": { "type": "integer" }
                    },
                    "required": ["action"]
                })),
        );
    }

    if runtime.youtube_configured() {
        defs.push(
            ToolDefinition::new("youtube")
                .with_description("YT")
                .with_parameters(json!({
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["play", "search", "pause", "resume", "next", "previous", "seek", "close", "audio_only", "captions", "find_moment", "continue", "transfer"] },
                        "query": { "type": "string" },
                        "video_id": { "type": "string" },
                        "position_secs": { "type": "integer" },
                        "delta_secs": { "type": "integer" }
                    },
                    "required": ["action"]
                })),
        );
    }

    defs.push(
        ToolDefinition::new("cameras")
            .with_description("Cams")
            .with_parameters(json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["show", "open", "slot", "mute", "unmute", "solo", "stay_on", "auto_dim", "list", "back", "refresh", "close"] },
                    "camera": { "type": "string" },
                    "layout": { "type": "integer" },
                    "slot": { "type": "integer" },
                    "audio": { "type": "boolean" }
                },
                "required": ["action"]
            })),
    );

    defs.push(
        ToolDefinition::new("photos")
            .with_description("Personal photo library; no generic")
            .with_parameters(json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["show", "hide", "undo", "next", "previous", "close"] },
                    "album": { "type": "string" },
                    "mode": { "type": "string", "enum": ["memories", "diptych", "classic"] }
                },
                "required": ["action"]
            })),
    );

    if runtime.home_configured() {
        defs.push(
            ToolDefinition::new("home_control")
                .with_description("Home")
                .with_parameters(json!({
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["set", "scene", "list", "get"] },
                        "entity_id": { "type": "string" },
                        "command": {
                            "type": "string",
                            "enum": ["on", "off", "toggle", "set_temperature", "set_percentage", "set_position", "set_hvac_mode"]
                        },
                        "value": { "type": "string" },
                        "scene": { "type": "string" }
                    },
                    "required": ["action"]
                })),
        );
    }

    defs.push(
        ToolDefinition::new("timer")
            .with_description("Timer")
            .with_parameters(json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["set", "list", "cancel", "pause", "resume", "add_secs", "alarm_set", "alarm_list", "alarm_toggle", "alarm_cancel"] },
                    "duration_secs": { "type": "integer" },
                    "label": { "type": "string" },
                    "id": { "type": "string" },
                    "time": { "type": "string" },
                    "days": { "type": "string" },
                    "sunrise_mins": { "type": "integer" },
                    "tone": { "type": "string" },
                    "enabled": { "type": "boolean" }
                },
                "required": ["action"]
            })),
    );

    defs.push(
        ToolDefinition::new("device_control")
            .with_description("Device; restart=ui")
            .with_parameters(json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["volume", "brightness", "focus", "status", "undo", "add_language", "remove_language", "request_restart"] },
                    "level": { "type": "integer", "description": "1-10/0-100" },
                    "mode": {
                        "type": "string",
                        "enum": ["off", "do_not_disturb", "sleep", "percent", "min", "max", "up", "down", "mute", "unmute", "status"]
                    },
                    "value": { "type": "string", "description": "ISO" },
                    "count": { "type": "integer" }
                },
                "required": ["action"]
            })),
    );

    defs.push(
        ToolDefinition::new("app_open")
            .with_description("Screen if asked; never music/home_control fallback")
            .with_parameters(json!({
                "type": "object",
                "properties": {
                    "app": {
                        "type": "string",
                        "enum": ["clock", "apps", "sounds", "home", "youtube", "airplay", "photos", "cameras", "weather", "games", "settings", "timers"]
                    }
                },
                "required": ["app"]
            })),
    );

    defs.push(
        ToolDefinition::new("weather")
            .with_description("Wx")
            .with_parameters(json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["get", "show", "set_location"] },
                    "location": { "type": "string" }
                }
            })),
    );

    if runtime.web_search_configured() {
        defs.push(
            ToolDefinition::new("web_search")
                .with_description("Web")
                .with_parameters(json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "lang": { "type": "string" }
                    },
                    "required": ["query"]
                })),
        );
    }

    defs.push(
        ToolDefinition::new("media_stop")
            .with_description("Stop")
            .with_parameters(json!({ "type": "object", "properties": {} })),
    );

    defs.push(
        ToolDefinition::new("clock_now")
            .with_description("Time")
            .with_parameters(json!({ "type": "object", "properties": {} })),
    );

    defs.push(
        ToolDefinition::new("calendar_next")
            .with_description("Cal")
            .with_parameters(json!({ "type": "object", "properties": {} })),
    );

    defs.push(
        ToolDefinition::new("jobs")
            .with_description("Jobs")
            .with_parameters(json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "cancel", "dismiss", "clear"] },
                    "job_id": { "type": "string" }
                },
                "required": ["action"]
            })),
    );

    defs.push(
        ToolDefinition::new("canvas_show")
            .with_description("Canvas")
            .with_parameters(json!({
                "type": "object",
                "properties": {
                    "brief": { "type": "string" },
                    "tier": { "type": "string", "enum": ["auto", "template", "creative", "photo", "image"] },
                    "template": { "type": "string", "enum": ["choice_quiz", "memory_grid", "spotlight_story", "board"] },
                    "pack_id": { "type": "string" },
                    "category": { "type": "string" },
                    "cameo_character_id": { "type": "string" },
                    "lang": { "type": "string", "enum": spoken_langs },
                    "update_current": { "type": "boolean" }
                },
                "required": ["brief"]
            })),
    );

    defs.push(
        ToolDefinition::new("screen_act")
            .with_description("Act [e1..e16]")
            .with_parameters(json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "action": { "type": "string", "enum": ["activate", "toggle", "set", "close", "patch"] },
                    "value": { "type": "string" },
                    "screen_gen": { "type": "integer" }
                },
                "required": ["id"]
            })),
    );

    defs.push(
        ToolDefinition::new("family")
            .with_description("Family")
            .with_parameters(json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["upcoming", "today", "add_birthday", "send_note", "dismiss_note", "status"] },
                    "window_days": { "type": "integer" },
                    "person": { "type": "string" },
                    "title": { "type": "string" },
                    "month": { "type": "integer" },
                    "day": { "type": "integer" },
                    "year": { "type": "integer" },
                    "share_with_linked": { "type": "boolean" },
                    "peer": { "type": "string" },
                    "text": { "type": "string" },
                    "note_id": { "type": "string" }
                },
                "required": ["action"]
            })),
    );

    defs.push(
        ToolDefinition::new("conversation_end")
            .with_description("End (alone on noise)")
            .with_parameters(json!({
                "type": "object",
                "properties": {
                    "reason": { "type": "string", "enum": ["done", "not_addressed"] }
                }
            })),
    );

    if runtime.ctx.voice_memory.enabled() {
        defs.push(crate::voice_memory::definition());
    } else if runtime.ctx.voice_memory.room_listening() {
        defs.push(crate::voice_memory::room_definition());
    }
    defs
}

fn non_empty_str<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn copy_opt_str(dst: &mut Map<String, Value>, src: &Map<String, Value>, key: &str) {
    if let Some(v) = non_empty_str(src, key) {
        dst.insert(key.to_string(), Value::String(v.to_string()));
    }
}

fn strip_confirmed(mut val: Value) -> Value {
    crate::policy::strip_confirmed_keys(&mut val);
    val
}

fn strip_smuggled_confirmed(mut val: Value) -> Value {
    fn clean_obj(v: &mut Value) {
        match v {
            Value::Object(map) => {
                map.retain(|k, _| {
                    k == "confirmed"
                        || !crate::policy::sanitize_text(k, 128)
                            .trim()
                            .eq_ignore_ascii_case("confirmed")
                });
                for child in map.values_mut() {
                    clean_obj(child);
                }
            }
            Value::Array(items) => {
                for item in items {
                    clean_obj(item);
                }
            }
            _ => {}
        }
    }
    clean_obj(&mut val);
    val
}

fn as_object_clean(args: Value) -> Result<Map<String, Value>, String> {
    match strip_confirmed(args) {
        Value::Object(map) => Ok(map),
        Value::Null => Ok(Map::new()),
        _ => Err("tool arguments must be a JSON object".into()),
    }
}

fn require_action(obj: &Map<String, Value>, tool: &str) -> Result<String, String> {
    non_empty_str(obj, "action")
        .map(|s| s.to_ascii_lowercase())
        .ok_or_else(|| format!("{tool} requires action"))
}

fn parse_i64_value(val: &Value) -> Option<i64> {
    val.as_i64()
        .or_else(|| val.as_u64().and_then(|u| i64::try_from(u).ok()))
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

fn parse_f64_value(val: &Value) -> Option<f64> {
    val.as_f64()
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        .filter(|n| n.is_finite())
}

/// The live appliance may turn this result into a native confirmation prompt.
pub const REQUEST_RESTART_TOOL: &str = "device.request_restart";

/// Resolve a consolidated Voice Facade tool call `(name, args)` into the canonical
/// `(canonical_tool_name, canonical_args)` pair expected by `QuackRuntime::invoke`.
///
/// Security invariant: `"confirmed"` is always stripped from any facade-mapped arguments so a
/// voice model cannot self-confirm `Gate::Confirm` actions. Any non-facade tool name (e.g.
/// `"sounds.play"`, `"sounds_play"`, `"home.set"`, `"canvas.show"`) passes through unchanged.
pub fn resolve_voice_facade_call(name: &str, args: Value) -> Result<(String, Value), String> {
    match name {
        "sounds" => {
            let obj = as_object_clean(args)?;
            let action = require_action(&obj, "sounds")?;
            match action.as_str() {
                "play" | "create" => {
                    let subject = non_empty_str(&obj, "subject")
                        .ok_or_else(|| format!("sounds {action} requires subject"))?;
                    let mut out = Map::new();
                    out.insert("subject".into(), json!(subject));
                    copy_opt_str(&mut out, &obj, "qualifier");
                    copy_opt_str(&mut out, &obj, "lang");
                    if action == "play" {
                        copy_opt_str(&mut out, &obj, "ambient_bed");
                    }
                    Ok((format!("sounds.{action}"), Value::Object(out)))
                }
                "remix" => {
                    let mut out = Map::new();
                    let subj = non_empty_str(&obj, "subject");
                    let qual = non_empty_str(&obj, "qualifier")
                        .or_else(|| non_empty_str(&obj, "instruction"));
                    match (subj, qual) {
                        (Some(s), Some(inst)) => {
                            out.insert("subject".into(), json!(s));
                            out.insert("instruction".into(), json!(inst));
                        }
                        (None, Some(inst)) => {
                            out.insert("instruction".into(), json!(inst));
                        }
                        (Some(inst), None) => {
                            out.insert("instruction".into(), json!(inst));
                        }
                        (None, None) => {
                            return Err("sounds remix requires qualifier or instruction".to_string());
                        }
                    }
                    copy_opt_str(&mut out, &obj, "lang");
                    Ok(("sounds.remix".into(), Value::Object(out)))
                }
                "search" => {
                    let mut out = Map::new();
                    if let Some(q) = non_empty_str(&obj, "subject")
                        .or_else(|| non_empty_str(&obj, "query"))
                    {
                        out.insert("query".into(), json!(q));
                    }
                    copy_opt_str(&mut out, &obj, "category");
                    copy_opt_str(&mut out, &obj, "sort");
                    copy_opt_str(&mut out, &obj, "source");
                    Ok(("sounds.search".into(), Value::Object(out)))
                }
                "ambient" => {
                    let subject = non_empty_str(&obj, "subject")
                        .or_else(|| non_empty_str(&obj, "sound"))
                        .ok_or_else(|| "sounds ambient requires subject".to_string())?;
                    let mut out = Map::new();
                    out.insert("subject".into(), json!(subject));
                    if let Some(mins) = obj.get("sleep_mins").and_then(parse_i64_value)
                        && mins > 0
                    {
                        out.insert("sleep_mins".into(), json!(mins));
                    }
                    Ok(("sounds.ambient".into(), Value::Object(out)))
                }
                "replay" => Ok(("sounds.replay".into(), json!({}))),
                "different" => {
                    let mut out = Map::new();
                    copy_opt_str(&mut out, &obj, "lang");
                    Ok(("sounds.different".into(), Value::Object(out)))
                }
                "close" => Ok(("sounds.close".into(), json!({}))),
                other => Err(format!("unsupported sounds action '{other}'")),
            }
        }
        "music" => {
            let obj = as_object_clean(args)?;
            let action = require_action(&obj, "music")?;
            match action.as_str() {
                "play" | "discover" => {
                    if obj.get("query").is_some_and(|q| !q.is_string()) {
                        return Err("music query must be text".into());
                    }
                    if action == "play" && non_empty_str(&obj, "query").is_none() {
                        return Err("Music play needs a target. Use discover only for an open music request.".into());
                    }
                    let mut out = Map::new();
                    copy_opt_str(&mut out, &obj, "query");
                    copy_opt_str(&mut out, &obj, "provider");
                    copy_opt_str(&mut out, &obj, "account");
                    if action == "discover" {
                        out.insert("discover".into(), Value::Bool(true));
                    }
                    Ok(("music.play".into(), Value::Object(out)))
                }
                "pause" | "resume" | "next" | "previous" | "stop" => {
                    let mut out = Map::new();
                    out.insert("action".into(), json!(action));
                    copy_opt_str(&mut out, &obj, "provider");
                    Ok(("music.control".into(), Value::Object(out)))
                }
                "seek" => {
                    let pos = obj.get("position_secs").and_then(parse_i64_value);
                    let delta = obj.get("delta_secs").and_then(parse_i64_value);
                    if let Some(p) = pos
                        && p < 0
                    {
                        return Err("music seek position_secs must be >= 0".into());
                    }
                    let mut out = Map::new();
                    out.insert("action".into(), json!("seek"));
                    if let Some(p) = pos {
                        out.insert("position_secs".into(), json!(p as u64));
                    }
                    if let Some(d) = delta {
                        out.insert("delta_secs".into(), json!(d));
                    }
                    if pos.is_none() && delta.is_none() {
                        out.insert("position_secs".into(), json!(0));
                    }
                    copy_opt_str(&mut out, &obj, "provider");
                    Ok(("music.control".into(), Value::Object(out)))
                }
                "lyrics" => {
                    let lyrics_action = match non_empty_str(&obj, "query")
                        .map(|q| q.to_ascii_lowercase())
                        .as_deref()
                    {
                        Some("show") => "show",
                        Some("hide") => "hide",
                        Some("toggle") => "toggle",
                        _ => "toggle",
                    };
                    Ok((
                        "music.lyrics".into(),
                        json!({ "action": lyrics_action }),
                    ))
                }
                "sleep_timer" => {
                    let mut out = Map::new();
                    if let Some(mins) = obj.get("sleep_mins").and_then(parse_i64_value) {
                        out.insert("sleep_mins".into(), json!(mins));
                    }
                    Ok(("music.sleep_timer".into(), Value::Object(out)))
                }
                "transfer" => {
                    let target = non_empty_str(&obj, "target_room")
                        .or_else(|| non_empty_str(&obj, "query"))
                        .ok_or_else(|| "music transfer requires target_room".to_string())?;
                    Ok(("music.transfer".into(), json!({ "target_room": target })))
                }
                other => Err(format!("unsupported music action '{other}'")),
            }
        }
        "youtube" => {
            let obj = as_object_clean(args)?;
            let action = require_action(&obj, "youtube")?;
            match action.as_str() {
                "play" => {
                    let mut out = Map::new();
                    copy_opt_str(&mut out, &obj, "video_id");
                    copy_opt_str(&mut out, &obj, "query");
                    Ok(("youtube.play".into(), Value::Object(out)))
                }
                "search" => {
                    let query = non_empty_str(&obj, "query")
                        .ok_or_else(|| "youtube search requires query".to_string())?;
                    Ok(("youtube.search".into(), json!({ "query": query })))
                }
                "pause" | "resume" | "next" | "previous" => {
                    Ok(("youtube.control".into(), json!({ "action": action })))
                }
                "seek" => {
                    if let Some(delta) = obj.get("delta_secs").and_then(parse_i64_value) {
                        Ok((
                            "youtube.control".into(),
                            json!({ "action": "seek_delta", "position_secs": delta }),
                        ))
                    } else if let Some(pos) = obj.get("position_secs").and_then(parse_i64_value) {
                        Ok((
                            "youtube.control".into(),
                            json!({ "action": "seek", "position_secs": pos }),
                        ))
                    } else {
                        Err("youtube seek requires position_secs or delta_secs".to_string())
                    }
                }
                "close" => Ok(("youtube.control".into(), json!({ "action": "stop" }))),
                "audio_only" => {
                    let mut out = Map::new();
                    out.insert("action".into(), json!("audio_only"));
                    copy_opt_str(&mut out, &obj, "query");
                    Ok(("youtube.control".into(), Value::Object(out)))
                }
                "captions" => {
                    let mut out = Map::new();
                    out.insert("action".into(), json!("captions"));
                    copy_opt_str(&mut out, &obj, "query");
                    Ok(("youtube.control".into(), Value::Object(out)))
                }
                "find_moment" => {
                    let query = non_empty_str(&obj, "query")
                        .ok_or_else(|| "youtube find_moment requires query".to_string())?;
                    Ok((
                        "youtube.control".into(),
                        json!({ "action": "find_moment", "query": query }),
                    ))
                }
                "continue" => Ok(("youtube.control".into(), json!({ "action": "continue" }))),
                "transfer" => {
                    let target = non_empty_str(&obj, "target_room")
                        .or_else(|| non_empty_str(&obj, "query"))
                        .ok_or_else(|| "youtube transfer requires target_room".to_string())?;
                    Ok((
                        "youtube.control".into(),
                        json!({ "action": "transfer", "target_room": target }),
                    ))
                }
                other => Err(format!("unsupported youtube action '{other}'")),
            }
        }
        "cameras" => {
            let obj = as_object_clean(args)?;
            let action = require_action(&obj, "cameras")?;
            let camera = non_empty_str(&obj, "camera");
            let mut cameras_arr: Option<Vec<String>> = obj
                .get("cameras")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| {
                            v.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        })
                        .collect::<Vec<_>>()
                })
                .filter(|v| !v.is_empty());
            if cameras_arr.is_none()
                && let Some(cam_str) = camera
            {
                let parts: Vec<String> = cam_str
                    .split([',', '+'])
                    .flat_map(|seg| seg.split(" and "))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
                if parts.len() > 1 {
                    cameras_arr = Some(parts);
                }
            }
            let layout = obj.get("layout").and_then(parse_i64_value);
            let slot = obj.get("slot").and_then(parse_i64_value);
            let audio_bool = obj.get("audio").and_then(Value::as_bool);
            let audio_list: Option<Vec<String>> = obj
                .get("audio")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
                        .collect::<Vec<_>>()
                });
            let preset = non_empty_str(&obj, "preset");
            match action.as_str() {
                "show" => {
                    if let Some(cams) = cameras_arr.as_ref().filter(|v| v.len() > 1) {
                        let mut out = Map::new();
                        out.insert("cameras".into(), json!(cams));
                        if let Some(l) = layout {
                            out.insert("layout".into(), json!(l));
                        }
                        if let Some(list) = audio_list {
                            out.insert("audio".into(), json!(list));
                        } else if let Some(a) = audio_bool {
                            out.insert("audio_all".into(), json!(a));
                        }
                        Ok(("cameras.open".into(), Value::Object(out)))
                    } else if let Some(cam) = camera.or_else(|| {
                        cameras_arr
                            .as_ref()
                            .and_then(|v| v.first().map(String::as_str))
                    }) {
                        let mut out = Map::new();
                        out.insert("camera".into(), json!(cam));
                        if let Some(a) = audio_bool {
                            out.insert("audio".into(), json!(a));
                        }
                        Ok(("cameras.show".into(), Value::Object(out)))
                    } else {
                        let mut out = Map::new();
                        if let Some(p) = preset {
                            out.insert("preset".into(), json!(p));
                        }
                        if let Some(l) = layout {
                            out.insert("layout".into(), json!(l));
                        }
                        if let Some(list) = audio_list {
                            out.insert("audio".into(), json!(list));
                        } else if let Some(a) = audio_bool {
                            out.insert("audio_all".into(), json!(a));
                        }
                        Ok(("cameras.open".into(), Value::Object(out)))
                    }
                }
                "open" => {
                    let mut out = Map::new();
                    if let Some(p) = preset {
                        out.insert("preset".into(), json!(p));
                    }
                    if let Some(l) = layout {
                        out.insert("layout".into(), json!(l));
                    }
                    if let Some(cams) = cameras_arr {
                        out.insert("cameras".into(), json!(cams));
                    } else if let Some(cam) = camera {
                        out.insert("cameras".into(), json!([cam]));
                    }
                    if let Some(list) = audio_list {
                        out.insert("audio".into(), json!(list));
                    } else if let Some(a) = audio_bool {
                        out.insert("audio_all".into(), json!(a));
                    }
                    Ok(("cameras.open".into(), Value::Object(out)))
                }
                "layout" | "set_layout" => {
                    let l = layout
                        .ok_or_else(|| "cameras layout requires layout (1-4)".to_string())?;
                    Ok(("cameras.set_layout".into(), json!({ "layout": l })))
                }
                "slot" | "select_slot" => {
                    let s = slot
                        .ok_or_else(|| "cameras slot requires slot (1-4)".to_string())?;
                    let cam = camera
                        .ok_or_else(|| "cameras slot requires camera".to_string())?;
                    Ok(("cameras.select_slot".into(), json!({ "slot": s, "camera": cam })))
                }
                "mute" | "mute_all" => {
                    if let Some(cam) = camera {
                        Ok((
                            "cameras.set_audio".into(),
                            json!({ "camera": cam, "mode": "mute" }),
                        ))
                    } else {
                        Ok(("cameras.set_audio".into(), json!({ "mode": "mute_all" })))
                    }
                }
                "unmute" | "unmute_all" => {
                    let mut out = Map::new();
                    if let Some(cam) = camera {
                        out.insert("camera".into(), json!(cam));
                    }
                    out.insert("mode".into(), json!("unmute"));
                    Ok(("cameras.set_audio".into(), Value::Object(out)))
                }
                "solo" => {
                    let mut out = Map::new();
                    if let Some(cam) = camera {
                        out.insert("camera".into(), json!(cam));
                    }
                    out.insert("mode".into(), json!("solo"));
                    Ok(("cameras.set_audio".into(), Value::Object(out)))
                }
                "stay_on" | "constant_on" => Ok((
                    "cameras.set_constant_monitor".into(),
                    json!({ "enabled": true }),
                )),
                "auto_dim" | "constant_off" => Ok((
                    "cameras.set_constant_monitor".into(),
                    json!({ "enabled": false }),
                )),
                "monitor" | "constant_monitor" => {
                    let enabled = obj
                        .get("enabled")
                        .and_then(Value::as_bool)
                        .or(audio_bool)
                        .unwrap_or(true);
                    Ok((
                        "cameras.set_constant_monitor".into(),
                        json!({ "enabled": enabled }),
                    ))
                }
                "list" => Ok(("cameras.list".into(), json!({}))),
                "back" => Ok(("cameras.back".into(), json!({}))),
                "refresh" => Ok(("cameras.refresh".into(), json!({}))),
                "close" => Ok(("cameras.close".into(), json!({}))),
                other => Err(format!("unsupported cameras action '{other}'")),
            }
        }
        "photos" => {
            let obj = as_object_clean(args)?;
            let action = require_action(&obj, "photos")?;
            match action.as_str() {
                "show" | "start" => {
                    let mut out = Map::new();
                    out.insert("action".into(), json!("start"));
                    copy_opt_str(&mut out, &obj, "album");
                    if let Some(style) = non_empty_str(&obj, "mode")
                        .or_else(|| non_empty_str(&obj, "style"))
                    {
                        out.insert("style".into(), json!(style));
                    }
                    Ok(("photos".into(), Value::Object(out)))
                }
                "hide" => {
                    let mut out = Map::new();
                    out.insert("action".into(), json!("hide"));
                    copy_opt_str(&mut out, &obj, "slot");
                    copy_opt_str(&mut out, &obj, "person");
                    Ok(("photos".into(), Value::Object(out)))
                }
                "undo" | "unhide_last" => {
                    let mut out = Map::new();
                    out.insert("action".into(), json!("unhide_last"));
                    copy_opt_str(&mut out, &obj, "person");
                    Ok(("photos".into(), Value::Object(out)))
                }
                "next" => Ok(("photos".into(), json!({ "action": "next" }))),
                "previous" | "prev" => Ok(("photos".into(), json!({ "action": "prev" }))),
                "close" | "stop" => Ok(("photos".into(), json!({ "action": "stop" }))),
                "pause" | "resume" | "restore_hidden" | "set_style" | "on_this_day" | "status" => {
                    let mut out = obj;
                    out.insert("action".into(), json!(action));
                    if !out.contains_key("style")
                        && let Some(mode) = out.remove("mode")
                    {
                        out.insert("style".into(), mode);
                    }
                    Ok(("photos".into(), Value::Object(out)))
                }
                other => Err(format!("unsupported photos action '{other}'")),
            }
        }
        "home_control" => {
            let obj = as_object_clean(args)?;
            let action = require_action(&obj, "home_control")?;
            match action.as_str() {
                "set" => {
                    let entity_id = non_empty_str(&obj, "entity_id")
                        .ok_or_else(|| "home_control set requires entity_id".to_string())?;
                    let command = non_empty_str(&obj, "command")
                        .ok_or_else(|| "home_control set requires command".to_string())?;
                    let mut out = Map::new();
                    out.insert("entity_id".into(), json!(entity_id));
                    out.insert("action".into(), json!(command));
                    if let Some(raw_val) = obj.get("value").filter(|v| !v.is_null()) {
                        match command {
                            "set_temperature" => {
                                if let Some(t) = parse_f64_value(raw_val) {
                                    out.insert("temperature".into(), json!(t));
                                }
                            }
                            "set_percentage" => {
                                if let Some(p) = parse_i64_value(raw_val) {
                                    out.insert("percentage".into(), json!(p));
                                }
                            }
                            "set_position" => {
                                if let Some(p) = parse_i64_value(raw_val) {
                                    out.insert("position".into(), json!(p));
                                }
                            }
                            "set_hvac_mode" => {
                                if let Some(s) = raw_val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                                    out.insert("hvac_mode".into(), json!(s));
                                }
                            }
                            "set_fan_mode" => {
                                if let Some(s) = raw_val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                                    out.insert("fan_mode".into(), json!(s));
                                }
                            }
                            "set_swing_mode" => {
                                if let Some(s) = raw_val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                                    out.insert("swing_mode".into(), json!(s));
                                }
                            }
                            _ => {
                                if entity_id.starts_with("light.")
                                    && let Some(pct) = parse_i64_value(raw_val)
                                {
                                    out.insert("brightness_pct".into(), json!(pct));
                                }
                            }
                        }
                    }
                    Ok(("home.set".into(), Value::Object(out)))
                }
                "scene" => {
                    let scene_id = non_empty_str(&obj, "scene")
                        .or_else(|| non_empty_str(&obj, "entity_id"))
                        .ok_or_else(|| "home_control scene requires scene or entity_id".to_string())?;
                    Ok(("home.scene".into(), json!({ "scene_id": scene_id })))
                }
                "list" => Ok(("home.list".into(), json!({}))),
                "get" => {
                    let entity_id = non_empty_str(&obj, "entity_id")
                        .ok_or_else(|| "home_control get requires entity_id".to_string())?;
                    Ok(("home.get".into(), json!({ "entity_id": entity_id })))
                }
                other => Err(format!("unsupported home_control action '{other}'")),
            }
        }
        "timer" => {
            let obj = as_object_clean(args)?;
            let action = require_action(&obj, "timer")?;
            match action.as_str() {
                "set" => {
                    let secs = obj
                        .get("duration_secs")
                        .and_then(parse_i64_value)
                        .ok_or_else(|| "timer set requires duration_secs".to_string())?;
                    let mut out = Map::new();
                    out.insert("duration_secs".into(), json!(secs));
                    copy_opt_str(&mut out, &obj, "label");
                    Ok(("timer.set".into(), Value::Object(out)))
                }
                "list" => Ok(("timer.list".into(), json!({}))),
                "cancel" => {
                    let id = non_empty_str(&obj, "id")
                        .or_else(|| non_empty_str(&obj, "label"))
                        .ok_or_else(|| "timer cancel requires id or label".to_string())?;
                    Ok(("timer.cancel".into(), json!({ "id": id })))
                }
                "pause" => {
                    let id = non_empty_str(&obj, "id")
                        .or_else(|| non_empty_str(&obj, "label"))
                        .ok_or_else(|| "timer pause requires id or label".to_string())?;
                    Ok(("timer.pause".into(), json!({ "id": id })))
                }
                "resume" => {
                    let id = non_empty_str(&obj, "id")
                        .or_else(|| non_empty_str(&obj, "label"))
                        .ok_or_else(|| "timer resume requires id or label".to_string())?;
                    Ok(("timer.resume".into(), json!({ "id": id })))
                }
                "add_secs" => {
                    let id = non_empty_str(&obj, "id")
                        .or_else(|| non_empty_str(&obj, "label"))
                        .ok_or_else(|| "timer add_secs requires id or label".to_string())?;
                    let delta = obj
                        .get("duration_secs")
                        .or_else(|| obj.get("delta_secs"))
                        .and_then(parse_i64_value)
                        .ok_or_else(|| "timer add_secs requires duration_secs".to_string())?;
                    Ok((
                        "timer.add_secs".into(),
                        json!({ "id": id, "delta_secs": delta }),
                    ))
                }
                "alarm_set" => {
                    let time = non_empty_str(&obj, "time")
                        .ok_or_else(|| "timer alarm_set requires time".to_string())?;
                    let mut out = Map::new();
                    out.insert("time".into(), json!(time));
                    copy_opt_str(&mut out, &obj, "days");
                    copy_opt_str(&mut out, &obj, "label");
                    copy_opt_str(&mut out, &obj, "tone");
                    if let Some(s) = obj.get("sunrise_mins").and_then(parse_i64_value) {
                        out.insert("sunrise_mins".into(), json!(s));
                    }
                    Ok(("alarm.set".into(), Value::Object(out)))
                }
                "alarm_list" => Ok(("alarm.list".into(), json!({}))),
                "alarm_toggle" | "alarm_cancel" => {
                    // Preserve all supplied selectors, including a numeric list result.
                    let mut out = Map::new();
                    for field in ["id", "time", "label"] {
                        if let Some(value) = obj.get(field)
                            && !value.is_null()
                            && !value.as_str().is_some_and(|s| s.trim().is_empty())
                        {
                            // A lone clock time has always used the granular ID slot.
                            let key = if field == "time"
                                && !obj.contains_key("id")
                                && value.as_str().is_some_and(|s| s.contains(':'))
                            {
                                "id"
                            } else {
                                field
                            };
                            out.insert(key.into(), value.clone());
                        }
                    }
                    if out.is_empty() {
                        return Err(format!("timer {action} requires id, time, or label"));
                    }
                    if action == "alarm_toggle" {
                        if let Some(enabled) = obj.get("enabled").filter(|v| !v.is_null()) {
                            out.insert("enabled".into(), enabled.clone());
                        }
                        Ok(("alarm.toggle".into(), Value::Object(out)))
                    } else {
                        Ok(("alarm.cancel".into(), Value::Object(out)))
                    }
                }
                other => Err(format!("unsupported timer action '{other}'")),
            }
        }
        "character" => {
            let obj = as_object_clean(args)?;
            let action = require_action(&obj, "character")?;
            match action.as_str() {
                "set" => {
                    let id = non_empty_str(&obj, "id")
                        .or_else(|| non_empty_str(&obj, "name"))
                        .ok_or_else(|| "character set requires id or name".to_string())?;
                    let mut out = Map::new();
                    out.insert("id".into(), json!(id));
                    if let Some(vis) = obj.get("visible").and_then(Value::as_bool) {
                        out.insert("visible".into(), json!(vis));
                    }
                    Ok(("character.set".into(), Value::Object(out)))
                }
                "list" => Ok(("character.list".into(), json!({}))),
                "create" => {
                    let char_name = non_empty_str(&obj, "name")
                        .or_else(|| non_empty_str(&obj, "id"))
                        .ok_or_else(|| "character create requires name".to_string())?;
                    let mut out = Map::new();
                    out.insert("name".into(), json!(char_name));
                    copy_opt_str(&mut out, &obj, "id");
                    copy_opt_str(&mut out, &obj, "prompt");
                    Ok(("character.create".into(), Value::Object(out)))
                }
                other => Err(format!("unsupported character action '{other}'")),
            }
        }
        "device_control" => {
            let obj = as_object_clean(args)?;
            let action = require_action(&obj, "device_control")?;
            match action.as_str() {
                "volume" => {
                    let mode = obj.get("mode").map_or(Some("level"), Value::as_str);
                    let level = obj.get("level");
                    let count = obj.get("count");
                    let args = match (mode, level, count) {
                        (Some("level"), Some(v), None) => match v.as_i64() {
                            Some(n @ 1..=10) => json!({"action":"set","value":n * 10}),
                            Some(n @ 11..=100) => json!({"action":"set","value":n}),
                            _ => return Err("volume level must be 1..10 or 11..100 percent".into()),
                        },
                        (Some("percent"), Some(v), None) if matches!(v.as_u64(), Some(0..=100)) =>
                            json!({"action":"set","value":v}),
                        (Some("min"), None, None) => json!({"action":"set","value":10}),
                        (Some("max"), None, None) => json!({"action":"set","value":100}),
                        (Some(direction @ ("up" | "down")), None, count) => {
                            let steps = count.map_or(Some(1), Value::as_i64)
                                .filter(|n| (1..=10).contains(n))
                                .ok_or("volume count must be 1..10")?;
                            let delta = if direction == "down" { -steps } else { steps };
                            json!({"action":"adjust","value":delta})
                        }
                        (Some(action @ ("mute" | "unmute" | "status")), None, None) => json!({"action":action}),
                        _ => return Err("invalid volume mode, level or count".into()),
                    };
                    Ok(("speaker.volume".into(), args))
                }
                "brightness" => {
                    let level = obj
                        .get("level")
                        .and_then(parse_i64_value)
                        .ok_or_else(|| "device_control brightness requires level".to_string())?;
                    Ok(("settings.patch".into(), json!({ "brightness": level })))
                }
                "focus" => {
                    let mode = non_empty_str(&obj, "mode")
                        .ok_or_else(|| "device_control focus requires mode".to_string())?;
                    Ok(("focus.set".into(), json!({ "mode": mode })))
                }
                "orientation" => {
                    let mode = non_empty_str(&obj, "orientation")
                        .or_else(|| non_empty_str(&obj, "mode"))
                        .ok_or_else(|| "device_control orientation requires orientation".to_string())?;
                    Ok(("display.orientation_set".into(), json!({ "mode": mode })))
                }
                "status" => Ok(("device.status".into(), json!({}))),
                "undo" => Ok(("settings.undo".into(), json!({}))),
                "add_language" | "remove_language" => {
                    let raw = non_empty_str(&obj, "value")
                        .or_else(|| non_empty_str(&obj, "language"))
                        .or_else(|| non_empty_str(&obj, "lang"))
                        .or_else(|| non_empty_str(&obj, "mode"))
                        .ok_or_else(|| {
                            format!("device_control {action} requires an ISO-639-1 language value")
                        })?;
                    let code = crate::state::normalize_lang_tag(raw);
                    if code.len() < 2
                        || code.len() > 3
                        || !code.chars().all(|c| c.is_ascii_alphabetic())
                    {
                        return Err(format!("invalid ISO-639-1 language code '{raw}'"));
                    }
                    let key = if action == "add_language" {
                        "add_spoken_language"
                    } else {
                        "remove_spoken_language"
                    };
                    Ok(("settings.patch".into(), json!({ key: code })))
                }
                "request_restart" => Ok((REQUEST_RESTART_TOOL.into(), json!({}))),
                other => Err(format!("unsupported device_control action '{other}'")),
            }
        }
        "app_open" => {
            let mut obj = as_object_clean(args)?;
            if non_empty_str(&obj, "app") == Some("games") {
                obj.insert("app".into(), json!("play"));
            }
            Ok(("app.open".into(), Value::Object(obj)))
        }
        "weather" => {
            let obj = as_object_clean(args)?;
            let action = non_empty_str(&obj, "action")
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_else(|| "show".to_string());
            let location = non_empty_str(&obj, "location");
            match action.as_str() {
                "get" => {
                    let mut out = Map::new();
                    if let Some(loc) = location {
                        out.insert("location".into(), Value::String(loc.to_string()));
                    }
                    Ok(("weather.get".into(), Value::Object(out)))
                }
                "show" => {
                    let mut out = Map::new();
                    if let Some(loc) = location {
                        out.insert("location".into(), Value::String(loc.to_string()));
                    }
                    Ok(("weather.show".into(), Value::Object(out)))
                }
                "set_location" => {
                    let loc = location.ok_or_else(|| {
                        "weather set_location requires location".to_string()
                    })?;
                    Ok(("weather.set_location".into(), json!({ "location": loc })))
                }
                other => Err(format!("unsupported weather action '{other}'")),
            }
        }
        "web_search" => {
            let obj = as_object_clean(args)?;
            let query = non_empty_str(&obj, "query")
                .ok_or_else(|| "web_search requires query".to_string())?;
            let mut out = Map::new();
            out.insert("query".into(), json!(query));
            copy_opt_str(&mut out, &obj, "lang");
            Ok(("web.search".into(), Value::Object(out)))
        }
        "media_stop" => Ok(("media.stop".into(), json!({}))),
        "clock_now" => Ok(("clock.now".into(), json!({}))),
        "calendar_next" => Ok(("calendar.next".into(), json!({}))),
        "jobs" => {
            let obj = as_object_clean(args)?;
            let action = require_action(&obj, "jobs")?;
            match action.as_str() {
                "list" => Ok(("jobs.list".into(), json!({}))),
                "cancel" => {
                    let job_id = non_empty_str(&obj, "job_id")
                        .ok_or_else(|| "jobs cancel requires job_id".to_string())?;
                    Ok(("jobs.cancel".into(), json!({ "job_id": job_id })))
                }
                "dismiss" => {
                    let job_id = non_empty_str(&obj, "job_id")
                        .ok_or_else(|| "jobs dismiss requires job_id".to_string())?;
                    Ok(("jobs.dismiss".into(), json!({ "job_id": job_id })))
                }
                "clear" => Ok(("jobs.clear".into(), json!({}))),
                other => Err(format!("unsupported jobs action '{other}'")),
            }
        }
        "canvas_show" => {
            let mut clean = strip_confirmed(args);
            if let Some(obj) = clean.as_object_mut() {
                if let Some(tier) = obj.get("tier").and_then(Value::as_str)
                    && tier.eq_ignore_ascii_case("creative")
                    && !obj.contains_key("creative")
                {
                    obj.insert("creative".into(), json!(true));
                }
                if let Some(tmpl) = obj
                    .get("template")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| Value::String(s.to_owned()))
                    && !obj.contains_key("template_kind")
                {
                    obj.insert("template_kind".into(), tmpl);
                }
            }
            Ok(("canvas.show".into(), clean))
        }
        "screen_act" => {
            let obj = as_object_clean(args)?;
            let id = non_empty_str(&obj, "id")
                .ok_or_else(|| "screen_act requires id".to_string())?;
            let mut out = Map::new();
            out.insert("id".into(), json!(id));
            if let Some(action) = non_empty_str(&obj, "action") {
                let norm = action.to_ascii_lowercase();
                if !matches!(norm.as_str(), "activate" | "toggle" | "set" | "close" | "patch") {
                    return Err(format!("unsupported screen_act action '{action}'"));
                }
                out.insert("action".into(), json!(norm));
            }
            copy_opt_str(&mut out, &obj, "value");
            if let Some(screen_gen) = obj.get("screen_gen").and_then(parse_i64_value) {
                if screen_gen < 0 {
                    return Err("screen_act screen_gen must be >= 0".into());
                }
                out.insert("screen_gen".into(), json!(screen_gen as u64));
            }
            Ok(("screen.act".into(), Value::Object(out)))
        }
        "family" => Ok(("family".into(), strip_confirmed(args))),
        "memory" => Ok(("memory".into(), strip_confirmed(args))),
        "conversation_end" => {
            let obj = as_object_clean(args)?;
            let mut out = Map::new();
            if obj.contains_key("reason") {
                let reason = non_empty_str(&obj, "reason")
                    .ok_or_else(|| "conversation_end reason must be done or not_addressed".to_string())?;
                out.insert("reason".into(), json!(reason.to_ascii_lowercase()));
            }
            Ok(("conversation.end".into(), Value::Object(out)))
        }
        other => Ok((other.to_string(), strip_smuggled_confirmed(args))),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tempfile::tempdir;

    use super::*;
    use crate::cameras::CameraDescriptor;
    use crate::policy::CallerPrincipal;
    use crate::sounds_pipeline::encode_solid_png;
    use crate::state::{HomeEntity, MockHomeAdapter};
    use crate::tools::QuackRuntimeConfig;

    fn build_full_test_runtime_with_web_search(
        dir: &std::path::Path,
        web_search_enabled: bool,
    ) -> Arc<QuackRuntime> {
        let chars_dir = dir.join("characters");
        let alfred_dir = chars_dir.join("alfred");
        std::fs::create_dir_all(alfred_dir.join("poses")).unwrap();
        std::fs::write(
            alfred_dir.join("character.toml"),
            "format = 1\nid = \"alfred\"\nname = \"Alfred\"\n[colors]\nbackground = \"#03050d\"\n",
        )
        .unwrap();
        std::fs::write(
            alfred_dir.join("poses/idle.png"),
            encode_solid_png(64, 64, [3, 5, 13]).unwrap(),
        )
        .unwrap();

        let mock_ha = MockHomeAdapter::sample_household();
        mock_ha.upsert_entity(HomeEntity {
            entity_id: "climate.living_room".into(),
            domain: "climate".into(),
            friendly_name: "Living Room AC".into(),
            device_class: String::new(),
            state: "off".into(),
            attributes: json!({
                "temperature": 22.0,
                "hvac_modes": ["off", "cool", "heat"],
                "fan_mode": "auto",
                "swing_mode": "off"
            }),
        });
        mock_ha.upsert_entity(HomeEntity {
            entity_id: "fan.bedroom".into(),
            domain: "fan".into(),
            friendly_name: "Bedroom Fan".into(),
            device_class: String::new(),
            state: "off".into(),
            attributes: json!({ "percentage": 0 }),
        });

        let mut cfg = QuackRuntimeConfig::new(dir.join("runtime"));
        cfg.characters_dir = Some(chars_dir);
        cfg.screensaver_demo_fixtures = true;
        cfg.allow_media_fixtures = true;
        if web_search_enabled {
            cfg.web_search_provider = Some(Arc::new(crate::web_search::FixtureWebSearchProvider::single(
                "Mount Everest is 8,849 meters tall.",
                vec![crate::web_search::WebSearchSource {
                    title: "Everest".into(),
                    url: "https://example.org/everest".into(),
                }],
            )));
        } else {
            cfg.web_search.enabled = false;
        }
        cfg.home_adapter = Some(Arc::new(mock_ha));
        cfg.safety.allowed_ha_entities = [
            "light.kitchen",
            "climate.living_room",
            "fan.bedroom",
            "cover.living_room_shutter",
            "scene.movie_night",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        cfg.cameras = vec![CameraDescriptor {
            id: "porch".into(),
            name: "Porch".into(),
            aliases: vec!["front".into()],
            main_url: "rtsp://camera.example/porch".into(),
            sub_url: None,
            snapshot_url: None,
            rtsp_transport: Default::default(),
            has_audio: true,
            always_on: true,
            source: Default::default(),
            room: Some("Porch".into()),
            provider_id: None,
            external_id: None,
            source_badge: None,
            fallback_sources: Vec::new(),
        }];
        let runtime = QuackRuntime::new(cfg).unwrap();
        crate::eval::install_fixture_speaker(&runtime);
        runtime
    }

    fn build_full_test_runtime(dir: &std::path::Path) -> Arc<QuackRuntime> {
        build_full_test_runtime_with_web_search(dir, false)
    }

    fn check_gemini_live_schema(tool: &str, path: &str, schema: &Value) {
        let obj = schema
            .as_object()
            .unwrap_or_else(|| panic!("{tool}.{path}: schema must be a JSON object"));
        for forbidden in [
            "oneOf",
            "anyOf",
            "allOf",
            "additionalProperties",
            "$schema",
            "default",
        ] {
            assert!(
                !obj.contains_key(forbidden),
                "{tool}.{path}: Gemini Live rejects JSON Schema keyword '{forbidden}'"
            );
        }
        let ty = obj
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{tool}.{path}: missing string 'type'"));
        assert!(
            matches!(
                ty,
                "object" | "string" | "integer" | "number" | "boolean" | "array"
            ),
            "{tool}.{path}: invalid Gemini Live schema type '{ty}'"
        );
        if let Some(enum_vals) = obj.get("enum") {
            assert_eq!(
                ty, "string",
                "{tool}.{path}: Gemini Live Schema.enum requires type='string', got '{ty}'"
            );
            let arr = enum_vals
                .as_array()
                .unwrap_or_else(|| panic!("{tool}.{path}: enum must be an array"));
            assert!(!arr.is_empty(), "{tool}.{path}: enum must not be empty");
            for (i, item) in arr.iter().enumerate() {
                assert!(
                    item.is_string(),
                    "{tool}.{path}.enum[{i}]: Gemini Live Schema.enum only accepts TYPE_STRING, got {item}"
                );
            }
        }
        if ty == "array" {
            let items = obj
                .get("items")
                .unwrap_or_else(|| panic!("{tool}.{path}: array schema must define 'items'"));
            check_gemini_live_schema(tool, &format!("{path}[]"), items);
        }
        if let Some(props) = obj.get("properties").and_then(Value::as_object) {
            for (k, v) in props {
                check_gemini_live_schema(tool, &format!("{path}.{k}"), v);
            }
        }
    }

    #[test]
    fn speaker_volume_contract() {
        let resolve = |mut args: Value| {
            args["action"] = json!("volume");
            resolve_voice_facade_call("device_control", args)
        };
        for (args, canonical) in [
            (json!({"level":7}), json!({"action":"set","value":70})),
            (json!({"level":60}), json!({"action":"set","value":60})),
            (json!({"mode":"percent","level":7}), json!({"action":"set","value":7})),
            (json!({"mode":"percent","level":0}), json!({"action":"set","value":0})),
            (json!({"mode":"min"}), json!({"action":"set","value":10})),
            (json!({"mode":"max"}), json!({"action":"set","value":100})),
            (json!({"mode":"down","count":2}), json!({"action":"adjust","value":-2})),
            (json!({"mode":"up"}), json!({"action":"adjust","value":1})),
        ] {
            assert_eq!(resolve(args).unwrap(), ("speaker.volume".into(), canonical));
        }
        for mode in ["mute", "unmute", "status"] {
            assert_eq!(resolve(json!({"mode":mode})).unwrap().1, json!({"action":mode}));
        }
        for invalid in [
            json!({}), json!({"level":0}), json!({"level":101}), json!({"level":7.5}),
            json!({"mode":"percent","level":-1}), json!({"mode":"mac"}),
            json!({"mode":"up","count":0}), json!({"mode":"down","count":11}),
            json!({"mode":"mute","level":7}), json!({"mode":"max","count":2}),
        ] {
            assert!(resolve(invalid.clone()).is_err(), "{invalid}");
        }
    }

    #[tokio::test]
    async fn speaker_volume_reports_acknowledged_state() {
        let dir = tempdir().unwrap();
        let runtime = build_full_test_runtime(dir.path());
        for (args, percent, level, muted) in [
            (json!({"action":"set","value":70}), 70, 7, false),
            (json!({"action":"adjust","value":-2}), 50, 5, false),
            (json!({"action":"mute"}), 50, 5, true),
            (json!({"action":"status"}), 50, 5, true),
            (json!({"action":"unmute"}), 50, 5, false),
        ] {
            let result = runtime.invoke(CallerPrincipal::FamilyVoice, "speaker.volume", args).await;
            assert!(result.ok, "{}", result.output);
            assert_eq!(result.output, json!({"percent":percent,"level":level,"muted":muted}));
        }
        for bad in [json!({"action":"set","value":101}), json!({"action":"adjust","value":-11})] {
            assert!(!runtime.invoke(CallerPrincipal::FamilyVoice, "speaker.volume", bad).await.ok);
        }
    }

    #[test]
    fn music_discovery_routes_separately_from_explicit_play() {
        for args in [
            json!({"action":"play"}),
            json!({"action":"play","query":" "}),
            json!({"action":"discover","query":42}),
        ] {
            assert!(resolve_voice_facade_call("music", args).is_err());
        }
        let (tool, discovery) = resolve_voice_facade_call(
            "music",
            json!({
                "action": "discover",
                "provider": "spotify",
            }),
        )
        .unwrap();
        assert_eq!(tool, "music.play");
        assert_eq!(
            discovery,
            json!({ "provider": "spotify", "discover": true })
        );

        let (tool, explicit) = resolve_voice_facade_call(
            "music",
            json!({
                "action": "play",
                "query": "Exact track",
                "discover": true,
            }),
        )
        .unwrap();
        assert_eq!(tool, "music.play");
        assert_eq!(explicit, json!({ "query": "Exact track" }));
    }

    #[test]
    fn canvas_show_declares_and_forwards_sound_quiz_categories() {
        let dir = tempdir().unwrap();
        let rt = build_full_test_runtime(dir.path());
        let schema = voice_facade_tool_definitions(&rt)
            .into_iter()
            .find(|d| d.name == "canvas_show")
            .unwrap()
            .parameters
            .unwrap();
        assert_eq!(schema["properties"]["category"]["type"], "string");
        for category in ["mixed", "animals", "vehicles", "instruments"] {
            let args = json!({
                "brief": "Guess the Sound", "pack_id": crate::canvas::BUILTIN_GUESS_SOUND_ID,
                "lang": "en", "category": category
            });
            assert_eq!(
                resolve_voice_facade_call("canvas_show", args.clone()).unwrap(),
                ("canvas.show".into(), args)
            );
        }
    }

    #[test]
    fn opted_in_voice_memory_stays_within_wire_budget() {
        let dir = tempdir().unwrap();
        crate::backup::write_file_atomic_durable(
            &dir.path().join("runtime/voice-learning-consent"),
            b"enabled",
            0o600,
        )
        .unwrap();
        let rt = build_full_test_runtime(dir.path());
        rt.ctx.set_locale(crate::state::LocaleConfig {
            ui_language: "en".into(),
            spoken_languages: vec!["en".into(), "he".into(), "ru".into(), "ar".into()],
            follow_spoken_language: true,
        });
        let defs = voice_facade_tool_definitions(&rt);
        assert!(defs.iter().any(|d| d.name == "memory"));
        let bytes = measure_tool_definitions(&defs).schema_bytes;
        assert!(
            bytes <= MAX_FACADE_SCHEMA_BYTES,
            "consented multilingual household sent {bytes} schema bytes"
        );
        eprintln!(
            "VoiceFacade schema_bytes (full HA+media+voice_memory+4 langs): {bytes} / {MAX_FACADE_SCHEMA_BYTES}"
        );
    }

    #[test]
    fn facade_tool_count_bytes_reduction_and_gemini_schema_compliance() {
        let dir = tempdir().unwrap();

        let mut cfg_no_ha = QuackRuntimeConfig::new(dir.path().join("no_ha"));
        cfg_no_ha.web_search.enabled = false;
        let rt_no_ha = QuackRuntime::new(cfg_no_ha).unwrap();
        let defs_no_ha = voice_facade_tool_definitions(&rt_no_ha);
        assert_eq!(defs_no_ha.len(), 15);
        assert!(!defs_no_ha.iter().any(|d| d.name == "character"));
        assert!(!defs_no_ha.iter().any(|d| d.name == "home_control"));
        assert!(!defs_no_ha.iter().any(|d| d.name == "youtube"));
        assert!(!defs_no_ha.iter().any(|d| d.name == "music"));
        assert!(!defs_no_ha.iter().any(|d| d.name == "web_search"));
        assert!(!defs_no_ha.iter().any(|d| d.name == "canvas_interact"));
        assert!(!defs_no_ha.iter().any(|d| d.name == "canvas_close"));
        assert!(defs_no_ha.iter().any(|d| d.name == "screen_act"));
        assert!(defs_no_ha.iter().any(|d| d.name == "media_stop"));
        assert!(defs_no_ha.iter().any(|d| d.name == "family"));
        assert!(defs_no_ha.iter().any(|d| d.name == "weather"));
        let metrics_no_ha = measure_tool_definitions(&defs_no_ha);
        assert_eq!(metrics_no_ha.tool_count, 15);
        assert!(
            metrics_no_ha.schema_bytes <= MAX_FACADE_SCHEMA_BYTES,
            "no-HA schema_bytes {} > {}",
            metrics_no_ha.schema_bytes,
            MAX_FACADE_SCHEMA_BYTES
        );

        let mut cfg_media_no_ha = QuackRuntimeConfig::new(dir.path().join("media_no_ha"));
        cfg_media_no_ha.allow_media_fixtures = true;
        cfg_media_no_ha.web_search.enabled = false;
        let rt_media_no_ha = QuackRuntime::new(cfg_media_no_ha).unwrap();
        let defs_media_no_ha = voice_facade_tool_definitions(&rt_media_no_ha);
        assert_eq!(defs_media_no_ha.len(), 17);
        assert!(defs_media_no_ha.iter().any(|d| d.name == "youtube"));
        assert!(defs_media_no_ha.iter().any(|d| d.name == "music"));

        let rt_ha = build_full_test_runtime(dir.path());
        let defs_ha = voice_facade_tool_definitions(&rt_ha);
        assert_eq!(defs_ha.len(), 18);
        assert!(defs_ha.len() <= MAX_FACADE_TOOL_COUNT);
        assert!(defs_ha.iter().any(|d| d.name == "home_control"));
        assert!(defs_ha.iter().any(|d| d.name == "family"));
        assert!(defs_ha.iter().any(|d| d.name == "weather"));

        let metrics_ha = measure_tool_definitions(&defs_ha);
        assert_eq!(metrics_ha.tool_count, 18);
        assert_eq!(metrics_ha.estimated_tokens, metrics_ha.schema_bytes.div_ceil(4));
        assert!(
            metrics_ha.schema_bytes <= MAX_FACADE_SCHEMA_BYTES,
            "HA schema_bytes {} > {}",
            metrics_ha.schema_bytes,
            MAX_FACADE_SCHEMA_BYTES
        );

        let granular_defs: Vec<ToolDefinition> = rt_ha
            .list_tools(CallerPrincipal::FamilyVoice)
            .into_iter()
            .map(|t| {
                let mut def = ToolDefinition::new(t.name().replace('.', "_"))
                    .with_description(t.description());
                if let Some(schema) = t.parameters_schema() {
                    def = def.with_parameters(schema);
                }
                def
            })
            .collect();
        let granular_metrics = measure_tool_definitions(&granular_defs);
        let reduction_pct = (1.0
            - (metrics_ha.schema_bytes as f64 / granular_metrics.schema_bytes as f64))
            * 100.0;
        assert!(
            reduction_pct > 70.0,
            "expected >70% schema byte reduction vs granular ({} -> {}, {:.1}%)",
            granular_metrics.schema_bytes,
            metrics_ha.schema_bytes,
            reduction_pct
        );

        for def in &defs_ha {
            if let Some(params) = &def.parameters {
                check_gemini_live_schema(&def.name, "parameters", params);
            }
        }
    }

    #[tokio::test]
    async fn every_facade_tool_and_action_executes_cleanly_on_quack_runtime() {
        let dir = tempdir().unwrap();
        let rt = build_full_test_runtime(dir.path());

        let pending_job_id = "facade-test-job-1";
        rt.ctx.jobs.register(
            pending_job_id,
            "sounds.create",
            "test pending job",
            "queued",
            0.1,
            1,
        );

        let cases: Vec<(&str, Value, &str)> = vec![
            ("sounds", json!({ "action": "play", "subject": "duck" }), "sounds.play"),
            ("sounds", json!({ "action": "search", "subject": "truck", "category": "vehicles" }), "sounds.search"),
            ("sounds", json!({ "action": "ambient", "subject": "rain", "sleep_mins": 45 }), "sounds.ambient"),
            ("sounds", json!({ "action": "replay" }), "sounds.replay"),
            ("sounds", json!({ "action": "different", "lang": "en" }), "sounds.different"),
            ("sounds", json!({ "action": "close" }), "sounds.close"),
            ("sounds", json!({ "action": "create", "subject": "owl", "qualifier": "night", "lang": "en" }), "sounds.create"),
            ("music", json!({ "action": "play", "query": "lofi", "provider": "spotify" }), "music.play"),
            ("music", json!({ "action": "pause", "provider": "spotify" }), "music.control"),
            ("music", json!({ "action": "resume", "provider": "spotify" }), "music.control"),
            ("music", json!({ "action": "next", "provider": "spotify" }), "music.control"),
            ("music", json!({ "action": "previous", "provider": "spotify" }), "music.control"),
            ("music", json!({ "action": "lyrics", "query": "show" }), "music.lyrics"),
            ("music", json!({ "action": "stop", "provider": "spotify" }), "music.control"),
            ("music", json!({ "action": "play", "query": "jazz", "account": "maya" }), "music.play"),
            ("music", json!({ "action": "sleep_timer", "sleep_mins": 15 }), "music.sleep_timer"),
            ("timer", json!({ "action": "set", "duration_secs": 90, "label": "tea" }), "timer.set"),
            ("timer", json!({ "action": "pause", "id": "tea" }), "timer.pause"),
            ("timer", json!({ "action": "add_secs", "id": "tea", "duration_secs": 30 }), "timer.add_secs"),
            ("timer", json!({ "action": "resume", "id": "tea" }), "timer.resume"),
            ("timer", json!({ "action": "alarm_set", "time": "07:15", "days": "weekdays", "label": "Morning", "sunrise_mins": 10 }), "alarm.set"),
            ("timer", json!({ "action": "alarm_list" }), "alarm.list"),
            ("timer", json!({ "action": "alarm_toggle", "id": "Morning", "enabled": false }), "alarm.toggle"),
            ("timer", json!({ "action": "alarm_cancel", "id": "07:15" }), "alarm.cancel"),
            ("youtube", json!({ "action": "search", "query": "lullaby" }), "youtube.search"),
            ("youtube", json!({ "action": "play", "query": "lullaby" }), "youtube.play"),
            ("youtube", json!({ "action": "pause" }), "youtube.control"),
            ("youtube", json!({ "action": "resume" }), "youtube.control"),
            ("youtube", json!({ "action": "close" }), "youtube.control"),
            ("cameras", json!({ "action": "list" }), "cameras.list"),
            ("cameras", json!({ "action": "open", "layout": 2 }), "cameras.open"),
            ("cameras", json!({ "action": "layout", "layout": 1 }), "cameras.set_layout"),
            ("cameras", json!({ "action": "show", "camera": "porch", "audio": true }), "cameras.show"),
            ("cameras", json!({ "action": "slot", "slot": 1, "camera": "porch" }), "cameras.select_slot"),
            ("cameras", json!({ "action": "unmute" }), "cameras.set_audio"),
            ("cameras", json!({ "action": "solo", "camera": "porch" }), "cameras.set_audio"),
            ("cameras", json!({ "action": "unmute", "camera": "porch" }), "cameras.set_audio"),
            ("cameras", json!({ "action": "mute", "camera": "porch" }), "cameras.set_audio"),
            ("cameras", json!({ "action": "mute" }), "cameras.set_audio"),
            ("cameras", json!({ "action": "auto_dim" }), "cameras.set_constant_monitor"),
            ("cameras", json!({ "action": "stay_on" }), "cameras.set_constant_monitor"),
            ("cameras", json!({ "action": "refresh" }), "cameras.refresh"),
            ("cameras", json!({ "action": "back" }), "cameras.back"),
            ("cameras", json!({ "action": "close" }), "cameras.close"),
            ("photos", json!({ "action": "show", "album": "land", "mode": "memories" }), "photos"),
            ("photos", json!({ "action": "next" }), "photos"),
            ("photos", json!({ "action": "previous" }), "photos"),
            ("photos", json!({ "action": "hide" }), "photos"),
            ("photos", json!({ "action": "undo" }), "photos"),
            ("photos", json!({ "action": "close" }), "photos"),
            ("home_control", json!({ "action": "list" }), "home.list"),
            ("home_control", json!({ "action": "get", "entity_id": "light.kitchen" }), "home.get"),
            ("home_control", json!({ "action": "set", "entity_id": "light.kitchen", "command": "on", "value": "80" }), "home.set"),
            ("home_control", json!({ "action": "set", "entity_id": "climate.living_room", "command": "set_temperature", "value": "23.5" }), "home.set"),
            ("home_control", json!({ "action": "set", "entity_id": "fan.bedroom", "command": "set_percentage", "value": "60" }), "home.set"),
            ("home_control", json!({ "action": "scene", "scene": "scene.movie_night" }), "home.scene"),
            ("timer", json!({ "action": "list" }), "timer.list"),
            ("timer", json!({ "action": "cancel", "id": "tea" }), "timer.cancel"),
            ("device_control", json!({ "action": "volume", "level": 45 }), "speaker.volume"),
            ("device_control", json!({ "action": "brightness", "level": 70 }), "settings.patch"),
            ("device_control", json!({ "action": "focus", "mode": "do_not_disturb" }), "focus.set"),
            ("device_control", json!({ "action": "status" }), "device.status"),
            ("device_control", json!({ "action": "undo" }), "settings.undo"),
            ("app_open", json!({ "app": "clock" }), "app.open"),
            ("weather", json!({}), "weather.show"),
            ("weather", json!({ "action": "show" }), "weather.show"),
            ("weather", json!({ "action": "get" }), "weather.get"),
            ("media_stop", json!({}), "media.stop"),
            ("clock_now", json!({}), "clock.now"),
            ("calendar_next", json!({}), "calendar.next"),
            ("jobs", json!({ "action": "list" }), "jobs.list"),
            ("jobs", json!({ "action": "cancel", "job_id": pending_job_id }), "jobs.cancel"),
            ("canvas_show", json!({ "brief": "Animal sound quiz", "tier": "template", "template": "choice_quiz" }), "canvas.show"),
            ("screen_act", json!({ "id": "next_round" }), "screen.act"),
            ("screen_act", json!({ "id": "close" }), "screen.act"),
            ("conversation_end", json!({}), "conversation.end"),
        ];

        for (facade_name, facade_args, expected_canon) in cases {
            if facade_name == "canvas_show" {
                crate::canvas::tests::install_sounds(dir.path(), &rt.ctx.canvas);
            } else if facade_name == "screen_act" {
                let snap = rt.ctx.canvas.snapshot();
                rt.ctx
                    .canvas
                    .set_render_state(snap.session_id, snap.round_id, "native");
                rt.ctx.observe_screen(crate::screen_context::ScreenObservation::new(
                    "clock",
                    "canvas",
                    vec![],
                    rt.ctx.canvas.presentation_key(),
                ));
            }
            let (canon, canon_args) =
                resolve_voice_facade_call(facade_name, facade_args.clone()).unwrap_or_else(|e| {
                    panic!("resolve {facade_name} {facade_args}: {e}");
                });
            assert_eq!(canon, expected_canon, "for {facade_name} {facade_args}");
            if rt.resolve_tool(&canon).is_some() {
                let res = rt
                    .invoke(CallerPrincipal::FamilyVoice, &canon, canon_args.clone())
                    .await;
                assert!(
                    res.ok,
                    "facade {facade_name} -> {canon}({canon_args}) failed: {:?}",
                    res.output
                );
            } else {
                assert!(
                    canon.starts_with("canvas."),
                    "unexpected unregistered canonical tool '{canon}' for {facade_name}"
                );
            }
        }

        // Verify passthrough for granular / dotted names
        let (pt_name, pt_args) =
            resolve_voice_facade_call("sounds.play", json!({ "subject": "duck" })).unwrap();
        assert_eq!(pt_name, "sounds.play");
        assert_eq!(pt_args, json!({ "subject": "duck" }));
    }

    #[tokio::test]
    async fn restart_voice_action_requires_touch_and_is_unavailable_to_other_principals() {
        let dir = tempdir().unwrap();
        let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path().to_path_buf())).unwrap();
        let args = json!({"action": "request_restart", "confirmed": true});
        assert_eq!(
            resolve_voice_facade_call("device_control", args.clone()).unwrap(),
            (REQUEST_RESTART_TOOL.into(), json!({}))
        );
        let request = rt.invoke(CallerPrincipal::FamilyVoice, "device_control", args).await;
        assert!(request.ok, "{:?}", request.output);
        assert_eq!(request.output["status"], "touch_confirmation_required");

        for principal in [
            CallerPrincipal::TouchUi,
            CallerPrincipal::MaintainerCli,
            CallerPrincipal::ExternalMcp,
            CallerPrincipal::FamilyPeer,
        ] {
            assert!(!rt.list_tools(principal).iter().any(|tool| tool.name() == REQUEST_RESTART_TOOL));
            for tool in [REQUEST_RESTART_TOOL, "device_request_restart"] {
                let denial = rt.invoke(principal, tool, json!({"confirmed": true})).await;
                assert!(!denial.ok, "{principal:?} could use {tool}");
                assert_eq!(denial.output["code"], "quack.policy.principal_denied");
            }
        }
    }

    #[tokio::test]
    async fn policy_enforcement_parity_and_confirmed_stripping() {
        let dir = tempdir().unwrap();
        let rt = build_full_test_runtime(dir.path());

        // 1. Never-domain: lock.front_door
        let (c1, a1) = resolve_voice_facade_call(
            "home_control",
            json!({
                "action": "set",
                "entity_id": "lock.front_door",
                "command": "off",
                "confirmed": true
            }),
        )
        .unwrap();
        assert!(a1.get("confirmed").is_none());
        let r1 = rt.invoke(CallerPrincipal::FamilyVoice, &c1, a1).await;
        assert!(!r1.ok);
        assert_eq!(r1.output["code"], "quack.policy.never_domain");

        // 2. Never-domain: alarm_control_panel.home
        let (c2, a2) = resolve_voice_facade_call(
            "home_control",
            json!({
                "action": "set",
                "entity_id": "alarm_control_panel.home",
                "command": "off"
            }),
        )
        .unwrap();
        let r2 = rt.invoke(CallerPrincipal::FamilyVoice, &c2, a2).await;
        assert!(!r2.ok);
        assert_eq!(r2.output["code"], "quack.policy.never_domain");

        // 3. Gate::Confirm with injected confirmed:true MUST strip confirmed and require confirmation
        let (c3, a3) = resolve_voice_facade_call(
            "home_control",
            json!({
                "action": "set",
                "entity_id": "cover.living_room_shutter",
                "command": "set_position",
                "value": "50",
                "confirmed": true
            }),
        )
        .unwrap();
        assert!(a3.get("confirmed").is_none(), "confirmed must be stripped: {a3}");
        assert_eq!(a3["position"], 50);
        let r3 = rt.invoke(CallerPrincipal::FamilyVoice, &c3, a3).await;
        assert!(r3.ok);
        assert_eq!(r3.output["status"], "confirmation_required");

        // 4. Family-safe guardrail on sounds create
        let (c4, a4) = resolve_voice_facade_call(
            "sounds",
            json!({
                "action": "create",
                "subject": "nude portrait",
                "confirmed": true
            }),
        )
        .unwrap();
        assert!(a4.get("confirmed").is_none());
        let r4 = rt.invoke(CallerPrincipal::FamilyVoice, &c4, a4).await;
        assert!(!r4.ok);
        assert_eq!(r4.output["code"], "quack.policy.family_safe_blocked");
    }

    #[test]
    fn weather_facade_resolves_world_locations_and_set_location() {
        let (c_get, a_get) = resolve_voice_facade_call(
            "weather",
            json!({ "action": "get", "location": "Tokyo" }),
        )
        .unwrap();
        assert_eq!(c_get, "weather.get");
        assert_eq!(a_get, json!({ "location": "Tokyo" }));

        let (c_show, a_show) = resolve_voice_facade_call(
            "weather",
            json!({ "action": "show", "location": "Tokyo" }),
        )
        .unwrap();
        assert_eq!(c_show, "weather.show");
        assert_eq!(a_show, json!({ "location": "Tokyo" }));

        let (c_default, a_default) =
            resolve_voice_facade_call("weather", json!({ "location": "Tokyo" })).unwrap();
        assert_eq!(c_default, "weather.show");
        assert_eq!(a_default, json!({ "location": "Tokyo" }));

        let (c_set, a_set) = resolve_voice_facade_call(
            "weather",
            json!({ "action": "set_location", "location": "Tokyo" }),
        )
        .unwrap();
        assert_eq!(c_set, "weather.set_location");
        assert_eq!(a_set, json!({ "location": "Tokyo" }));

        let (c_auto, a_auto) = resolve_voice_facade_call(
            "weather",
            json!({ "action": "set_location", "location": "auto" }),
        )
        .unwrap();
        assert_eq!(c_auto, "weather.set_location");
        assert_eq!(a_auto, json!({ "location": "auto" }));

        assert!(
            resolve_voice_facade_call("weather", json!({ "action": "set_location" })).is_err()
        );
    }

    #[test]
    fn voice_facade_schemas_contain_zero_kitchen_identity_claims() {
        let dir = tempdir().unwrap();
        let rt = Arc::new(
            QuackRuntime::new(crate::tools::QuackRuntimeConfig::new(dir.path())).unwrap(),
        );
        let defs = voice_facade_tool_definitions(&rt);
        let serialized = serde_json::to_string(&defs).unwrap().to_ascii_lowercase();
        assert!(
            !serialized.contains("kitchen"),
            "voice facade tool schemas must remain room-agnostic: {serialized}"
        );
    }

    #[tokio::test]
    async fn unicode_smuggled_confirmed_keys_are_stripped_and_require_confirmation() {
        let dir = tempdir().unwrap();
        let rt = build_full_test_runtime(dir.path());

        for smuggled in ["conf\u{200B}irmed", "conf\u{E0001}irmed"] {
            let mut facade_map = Map::new();
            facade_map.insert("action".into(), json!("set"));
            facade_map.insert("entity_id".into(), json!("cover.living_room_shutter"));
            facade_map.insert("command".into(), json!("close"));
            facade_map.insert(smuggled.into(), json!(true));
            let (canon, canon_args) =
                resolve_voice_facade_call("home_control", Value::Object(facade_map)).unwrap();
            assert!(
                canon_args.get(smuggled).is_none() && canon_args.get("confirmed").is_none(),
                "facade must strip {smuggled:?}: {canon_args}"
            );
            let res = rt.invoke(CallerPrincipal::FamilyVoice, &canon, canon_args).await;
            assert!(res.ok, "{:?}", res.output);
            assert_eq!(res.output["status"], "confirmation_required");

            let mut pass_map = Map::new();
            pass_map.insert("entity_id".into(), json!("cover.living_room_shutter"));
            pass_map.insert("action".into(), json!("close"));
            pass_map.insert(smuggled.into(), json!(true));
            let (pt_canon, pt_args) =
                resolve_voice_facade_call("home.set", Value::Object(pass_map)).unwrap();
            assert!(
                pt_args.get(smuggled).is_none() && pt_args.get("confirmed").is_none(),
                "passthrough must strip smuggled {smuggled:?}: {pt_args}"
            );
            let pt_res = rt
                .invoke(CallerPrincipal::FamilyVoice, &pt_canon, pt_args)
                .await;
            assert!(pt_res.ok, "{:?}", pt_res.output);
            assert_eq!(pt_res.output["status"], "confirmation_required");
        }
    }

    #[tokio::test]
    async fn web_search_facade_wiring_and_worst_case_wire_budget_compliance() {
        let dir = tempdir().unwrap();
        crate::backup::write_file_atomic_durable(
            &dir.path().join("runtime/voice-learning-consent"),
            b"enabled",
            0o600,
        )
        .unwrap();
        let rt = build_full_test_runtime_with_web_search(dir.path(), true);
        rt.ctx.set_locale(crate::state::LocaleConfig {
            ui_language: "en".into(),
            spoken_languages: vec!["en".into(), "he".into(), "ru".into(), "ar".into()],
            follow_spoken_language: true,
        });

        let defs = voice_facade_tool_definitions(&rt);
        assert!(defs.iter().any(|d| d.name == "web_search"));
        assert!(defs.iter().any(|d| d.name == "memory"));
        assert_eq!(defs.len(), 20);
        let app = defs.iter().find(|d| d.name == "app_open").unwrap();
        let names = app.parameters.as_ref().unwrap()["properties"]["app"]["enum"].as_array().unwrap();
        assert!(names.contains(&json!("games")));
        assert!(!names.contains(&json!("play")));
        for alias in ["games", "play"] {
            assert_eq!(
                resolve_voice_facade_call("app_open", json!({"app": alias, "confirmed": true})).unwrap(),
                ("app.open".into(), json!({"app": "play"}))
            );
        }

        let metrics = measure_tool_definitions(&defs);
        assert!(
            metrics.schema_bytes <= MAX_FACADE_SCHEMA_BYTES,
            "worst-case HA+media+personal memory+4 langs+web_search schema_bytes {} > {}",
            metrics.schema_bytes,
            MAX_FACADE_SCHEMA_BYTES
        );
        for def in &defs {
            if let Some(params) = &def.parameters {
                check_gemini_live_schema(&def.name, "parameters", params);
            }
        }

        // Resolution strips confirmed, enforces non-empty query, and preserves optional lang.
        assert!(resolve_voice_facade_call("web_search", json!({})).is_err());
        assert!(resolve_voice_facade_call("web_search", json!({ "query": "   " })).is_err());
        let (canon, canon_args) = resolve_voice_facade_call(
            "web_search",
            json!({ "query": "  Mount Everest height ", "lang": "en", "confirmed": true }),
        )
        .unwrap();
        assert_eq!(canon, "web.search");
        assert_eq!(
            canon_args,
            json!({ "query": "Mount Everest height", "lang": "en" })
        );

        let res = rt
            .invoke(CallerPrincipal::FamilyVoice, "web_search", canon_args)
            .await;
        assert!(res.ok, "{:?}", res.output);
        assert_eq!(res.output["status"], "ok");
        assert_eq!(res.output["answer"], "Mount Everest is 8,849 meters tall.");
    }

    #[test]
    fn youtube_facade_resolves_next_previous_and_seek_actions() {
        assert_eq!(
            resolve_voice_facade_call("youtube", json!({ "action": "next" })).unwrap(),
            ("youtube.control".into(), json!({ "action": "next" }))
        );
        assert_eq!(
            resolve_voice_facade_call("youtube", json!({ "action": "previous" })).unwrap(),
            ("youtube.control".into(), json!({ "action": "previous" }))
        );
        assert_eq!(
            resolve_voice_facade_call("youtube", json!({ "action": "seek", "position_secs": 95 }))
                .unwrap(),
            (
                "youtube.control".into(),
                json!({ "action": "seek", "position_secs": 95 })
            )
        );
        assert_eq!(
            resolve_voice_facade_call("youtube", json!({ "action": "seek", "delta_secs": 30 }))
                .unwrap(),
            (
                "youtube.control".into(),
                json!({ "action": "seek_delta", "position_secs": 30 })
            )
        );
        assert_eq!(
            resolve_voice_facade_call("youtube", json!({ "action": "seek", "delta_secs": -10 }))
                .unwrap(),
            (
                "youtube.control".into(),
                json!({ "action": "seek_delta", "position_secs": -10 })
            )
        );
        assert!(resolve_voice_facade_call("youtube", json!({ "action": "seek" })).is_err());
    }

    #[test]
    fn phase4_sounds_remix_ambient_bed_and_canvas_interact_facade_wiring() {
        assert_eq!(
            resolve_voice_facade_call(
                "sounds",
                json!({ "action": "play", "subject": "duck", "ambient_bed": "thunder" })
            )
            .unwrap(),
            (
                "sounds.play".into(),
                json!({ "subject": "duck", "ambient_bed": "thunder" })
            )
        );
        assert_eq!(
            resolve_voice_facade_call(
                "sounds",
                json!({ "action": "remix", "qualifier": "put a birthday hat on it", "lang": "en" })
            )
            .unwrap(),
            (
                "sounds.remix".into(),
                json!({ "instruction": "put a birthday hat on it", "lang": "en" })
            )
        );
        assert_eq!(
            resolve_voice_facade_call(
                "sounds",
                json!({ "action": "remix", "subject": "cat", "qualifier": "add sunglasses" })
            )
            .unwrap(),
            (
                "sounds.remix".into(),
                json!({ "subject": "cat", "instruction": "add sunglasses" })
            )
        );
        assert!(resolve_voice_facade_call("sounds", json!({ "action": "remix" })).is_err());

        let (tool, args) = resolve_voice_facade_call(
            "screen_act",
            json!({ "id": "e1", "action": "activate", "value": "duck", "screen_gen": 2, "confirmed": true }),
        )
        .unwrap();
        assert_eq!(tool, "screen.act");
        assert_eq!(args["id"], "e1");
        assert_eq!(args["action"], "activate");
        assert_eq!(args["value"], "duck");
        assert_eq!(args["screen_gen"], 2);
        assert!(args.get("confirmed").is_none());
    }

    #[test]
    fn music_facade_resolves_seek_position_delta_restart_and_photos_wire_headroom() {
        assert_eq!(
            resolve_voice_facade_call("music", json!({ "action": "seek", "position_secs": 0 }))
                .unwrap(),
            (
                "music.control".into(),
                json!({ "action": "seek", "position_secs": 0 })
            )
        );
        assert_eq!(
            resolve_voice_facade_call("music", json!({ "action": "seek" })).unwrap(),
            (
                "music.control".into(),
                json!({ "action": "seek", "position_secs": 0 })
            )
        );
        assert_eq!(
            resolve_voice_facade_call(
                "music",
                json!({ "action": "seek", "position_secs": 42, "provider": "spotify" })
            )
            .unwrap(),
            (
                "music.control".into(),
                json!({ "action": "seek", "position_secs": 42, "provider": "spotify" })
            )
        );
        assert_eq!(
            resolve_voice_facade_call("music", json!({ "action": "seek", "delta_secs": -15 }))
                .unwrap(),
            (
                "music.control".into(),
                json!({ "action": "seek", "delta_secs": -15 })
            )
        );
        assert_eq!(
            resolve_voice_facade_call(
                "music",
                json!({ "action": "seek", "delta_secs": 30, "provider": "youtube_music" })
            )
            .unwrap(),
            (
                "music.control".into(),
                json!({ "action": "seek", "delta_secs": 30, "provider": "youtube_music" })
            )
        );
        assert!(
            resolve_voice_facade_call("music", json!({ "action": "seek", "position_secs": -1 }))
                .is_err()
        );

        let dir = tempdir().unwrap();
        crate::backup::write_file_atomic_durable(
            &dir.path().join("runtime/voice-learning-consent"),
            b"enabled",
            0o600,
        )
        .unwrap();
        let rt = build_full_test_runtime_with_web_search(dir.path(), true);
        rt.ctx.set_locale(crate::state::LocaleConfig {
            ui_language: "en".into(),
            spoken_languages: vec!["en".into(), "he".into(), "ru".into(), "ar".into()],
            follow_spoken_language: true,
        });
        let defs = voice_facade_tool_definitions(&rt);
        assert_eq!(defs.len(), 20);
        let music = defs.iter().find(|d| d.name == "music").unwrap();
        let actions = music.parameters.as_ref().unwrap()["properties"]["action"]["enum"]
            .as_array()
            .unwrap();
        assert!(actions.contains(&json!("seek")));
        assert!(
            music.parameters.as_ref().unwrap()["properties"]
                .get("position_secs")
                .is_some()
        );
        assert!(
            music.parameters.as_ref().unwrap()["properties"]
                .get("delta_secs")
                .is_some()
        );
        assert!(
            music
                .description
                .as_deref()
                .unwrap_or("")
                .contains("seek(0)")
        );

        let photos = defs.iter().find(|d| d.name == "photos").unwrap();
        let photos_desc = photos.description.as_deref().unwrap_or("");
        assert!(photos_desc.contains("Personal photo library"));
        assert!(photos_desc.contains("no generic"));

        let metrics = measure_tool_definitions(&defs);
        assert!(
            metrics.schema_bytes <= 6_600,
            "worst-case 21-tool facade schema_bytes {} > 6600 headroom target",
            metrics.schema_bytes
        );
    }

    #[tokio::test]
    async fn youtube_facade_resolves_audio_only_captions_find_moment_under_wire_cap() {
        assert_eq!(
            resolve_voice_facade_call("youtube", json!({ "action": "audio_only" })).unwrap(),
            ("youtube.control".into(), json!({ "action": "audio_only" }))
        );
        assert_eq!(
            resolve_voice_facade_call(
                "youtube",
                json!({ "action": "audio_only", "query": "off", "confirmed": true })
            )
            .unwrap(),
            (
                "youtube.control".into(),
                json!({ "action": "audio_only", "query": "off" })
            )
        );
        assert_eq!(
            resolve_voice_facade_call("youtube", json!({ "action": "captions" })).unwrap(),
            ("youtube.control".into(), json!({ "action": "captions" }))
        );
        assert_eq!(
            resolve_voice_facade_call(
                "youtube",
                json!({ "action": "captions", "query": "he", "confirmed": true })
            )
            .unwrap(),
            (
                "youtube.control".into(),
                json!({ "action": "captions", "query": "he" })
            )
        );
        assert_eq!(
            resolve_voice_facade_call(
                "youtube",
                json!({ "action": "find_moment", "query": "garlic sauce" })
            )
            .unwrap(),
            (
                "youtube.control".into(),
                json!({ "action": "find_moment", "query": "garlic sauce" })
            )
        );
        assert!(resolve_voice_facade_call("youtube", json!({ "action": "find_moment" })).is_err());

        // Worst-case 21-tool wire budget stays strictly <= MAX_FACADE_SCHEMA_BYTES (6,800 B).
        let dir = tempdir().unwrap();
        crate::backup::write_file_atomic_durable(
            &dir.path().join("runtime/voice-learning-consent"),
            b"enabled",
            0o600,
        )
        .unwrap();
        let rt = build_full_test_runtime_with_web_search(dir.path(), true);
        rt.ctx.set_locale(crate::state::LocaleConfig {
            ui_language: "en".into(),
            spoken_languages: vec!["en".into(), "he".into(), "ru".into(), "ar".into()],
            follow_spoken_language: true,
        });
        let defs = voice_facade_tool_definitions(&rt);
        assert_eq!(defs.len(), 20);
        let yt_def = defs.iter().find(|d| d.name == "youtube").unwrap();
        let actions = yt_def.parameters.as_ref().unwrap()["properties"]["action"]["enum"]
            .as_array()
            .unwrap();
        for expected in ["audio_only", "captions", "find_moment"] {
            assert!(actions.contains(&json!(expected)), "missing {expected}");
        }
        let metrics = measure_tool_definitions(&defs);
        assert!(
            metrics.schema_bytes <= MAX_FACADE_SCHEMA_BYTES,
            "21-tool worst-case schema_bytes {} > {}",
            metrics.schema_bytes,
            MAX_FACADE_SCHEMA_BYTES
        );

        // Execute end-to-end via QuackRuntime.
        let play_res = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "youtube.play",
                json!({ "query": "pasta" }),
            )
            .await;
        assert!(play_res.ok, "{:?}", play_res.output);

        let (c1, a1) =
            resolve_voice_facade_call("youtube", json!({ "action": "audio_only" })).unwrap();
        let r1 = rt.invoke(CallerPrincipal::FamilyVoice, &c1, a1).await;
        assert!(r1.ok, "{:?}", r1.output);
        assert_eq!(r1.output["status"], "ok");
        assert_eq!(r1.output["audio_only"], true);

        let (c2, a2) = resolve_voice_facade_call(
            "youtube",
            json!({ "action": "captions", "query": "he" }),
        )
        .unwrap();
        let r2 = rt.invoke(CallerPrincipal::FamilyVoice, &c2, a2).await;
        assert!(r2.ok, "{:?}", r2.output);
        assert_eq!(r2.output["status"], "ok");
        assert_eq!(r2.output["captions_enabled"], true);
        assert_eq!(r2.output["caption_lang"], "he");

        let (c3, a3) = resolve_voice_facade_call(
            "youtube",
            json!({ "action": "find_moment", "query": "nonexistent topic" }),
        )
        .unwrap();
        let r3 = rt.invoke(CallerPrincipal::FamilyVoice, &c3, a3).await;
        assert!(r3.ok, "{:?}", r3.output);
        assert_eq!(r3.output["status"], "not_found");
    }

    #[tokio::test]
    async fn youtube_facade_resolves_continue_and_transfer_within_6800_byte_cap() {
        assert_eq!(
            resolve_voice_facade_call("youtube", json!({ "action": "continue", "confirmed": true }))
                .unwrap(),
            ("youtube.control".into(), json!({ "action": "continue" }))
        );
        assert_eq!(
            resolve_voice_facade_call(
                "youtube",
                json!({ "action": "transfer", "query": "Living Room", "confirmed": true })
            )
            .unwrap(),
            (
                "youtube.control".into(),
                json!({ "action": "transfer", "target_room": "Living Room" })
            )
        );
        assert!(resolve_voice_facade_call("youtube", json!({ "action": "transfer" })).is_err());

        let dir = tempdir().unwrap();
        crate::backup::write_file_atomic_durable(
            &dir.path().join("runtime/voice-learning-consent"),
            b"enabled",
            0o600,
        )
        .unwrap();
        let rt = build_full_test_runtime_with_web_search(dir.path(), true);
        rt.ctx.set_locale(crate::state::LocaleConfig {
            ui_language: "en".into(),
            spoken_languages: vec!["en".into(), "he".into(), "ru".into(), "ar".into()],
            follow_spoken_language: true,
        });
        let defs = voice_facade_tool_definitions(&rt);
        assert_eq!(defs.len(), 20);
        let yt_def = defs.iter().find(|d| d.name == "youtube").unwrap();
        let actions = yt_def.parameters.as_ref().unwrap()["properties"]["action"]["enum"]
            .as_array()
            .unwrap();
        assert!(actions.contains(&json!("continue")));
        assert!(actions.contains(&json!("transfer")));
        let metrics = measure_tool_definitions(&defs);
        assert!(
            metrics.schema_bytes <= MAX_FACADE_SCHEMA_BYTES,
            "worst-case 21-tool facade schema_bytes {} > {}",
            metrics.schema_bytes,
            MAX_FACADE_SCHEMA_BYTES
        );

        // End-to-end continue resumes saved watch history at its recorded position.
        rt.ctx
            .youtube_history
            .record_position(crate::youtube_policy::YouTubeHistoryEntry {
                video_id: "qkPasta0003".into(),
                title: "10-Minute Weeknight Tomato Pasta".into(),
                channel: "Everyday Kitchen".into(),
                channel_id: Some("UCQuackFixture0000000004".into()),
                position_secs: 145,
                duration_secs: 612,
                audio_only: false,
                updated_at_epoch: 1_760_000_000,
            });
        let (c_cont, a_cont) =
            resolve_voice_facade_call("youtube", json!({ "action": "continue" })).unwrap();
        let res = rt.invoke(CallerPrincipal::FamilyVoice, &c_cont, a_cont).await;
        assert!(res.ok, "{:?}", res.output);
        assert_eq!(res.output["status"], "playing");
        assert_eq!(res.output["playback"]["video_id"], "qkPasta0003");
        assert_eq!(res.output["playback"]["position_secs"], 145);
    }

    #[test]
    fn app_open_description_forbids_unconfigured_music_or_home_fallback_within_budget() {
        let dir = tempdir().unwrap();
        crate::backup::write_file_atomic_durable(
            &dir.path().join("runtime/voice-learning-consent"),
            b"enabled",
            0o600,
        )
        .unwrap();
        let rt = build_full_test_runtime_with_web_search(dir.path(), true);
        rt.ctx.set_locale(crate::state::LocaleConfig {
            ui_language: "en".into(),
            spoken_languages: vec!["en".into(), "he".into(), "ru".into(), "ar".into()],
            follow_spoken_language: true,
        });
        let defs = voice_facade_tool_definitions(&rt);
        let app_open = defs
            .iter()
            .find(|d| d.name == "app_open")
            .expect("app_open declaration must exist");
        let desc = app_open
            .description
            .as_deref()
            .expect("app_open must have a description")
            .to_ascii_lowercase();
        assert!(
            desc.contains("screen") && desc.contains("asked"),
            "app_open description must require being asked to open a UI screen: {desc}"
        );
        assert!(
            desc.contains("never")
                && desc.contains("fallback")
                && desc.contains("music")
                && desc.contains("home_control"),
            "app_open description must forbid fallback when music or home_control is absent: {desc}"
        );
        let metrics = measure_tool_definitions(&defs);
        assert!(
            metrics.schema_bytes <= 6_600 && metrics.schema_bytes <= MAX_FACADE_SCHEMA_BYTES,
            "worst-case 21-tool schema_bytes {} > 6600 headroom / {} cap",
            metrics.schema_bytes,
            MAX_FACADE_SCHEMA_BYTES
        );
        for def in &defs {
            if let Some(params) = &def.parameters {
                check_gemini_live_schema(&def.name, "parameters", params);
            }
        }
    }

    #[tokio::test]
    async fn youtube_facade_play_forwards_video_id_from_search_without_drifting() {
        let (tool, args) = resolve_voice_facade_call(
            "youtube",
            json!({ "action": "play", "video_id": "qkKidsB0007" }),
        )
        .expect("youtube play with video_id must resolve");
        assert_eq!(tool, "youtube.play");
        assert_eq!(args["video_id"], "qkKidsB0007");
        assert!(args.get("query").is_none());

        // End-to-end against QuackRuntime: search caches results, then youtube(play, video_id)
        // plays that exact video directly instead of re-searching and drifting to rank #0.
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = QuackRuntimeConfig::new(dir.path().to_path_buf());
        cfg.allow_media_fixtures = true;
        let rt = QuackRuntime::new(cfg).unwrap();
        let defs = voice_facade_tool_definitions(&rt);
        let yt_def = defs.iter().find(|d| d.name == "youtube").expect("youtube tool declared");
        assert!(
            yt_def.parameters.as_ref().unwrap()["properties"].get("video_id").is_some(),
            "youtube facade schema must declare video_id"
        );
        let (s_tool, s_args) =
            resolve_voice_facade_call("youtube", json!({ "action": "search", "query": "kids" }))
                .unwrap();
        let search_res = rt
            .invoke(crate::policy::CallerPrincipal::FamilyVoice, &s_tool, s_args)
            .await;
        assert!(search_res.ok, "search failed: {:?}", search_res.output);
        let (p_tool, p_args) = resolve_voice_facade_call(
            "youtube",
            json!({ "action": "play", "video_id": "qkKidsB0007" }),
        )
        .unwrap();
        let play_res = rt
            .invoke(crate::policy::CallerPrincipal::FamilyVoice, &p_tool, p_args)
            .await;
        assert!(play_res.ok, "play by video_id failed: {:?}", play_res.output);
        assert_eq!(play_res.output["playback"]["video_id"], "qkKidsB0007");
        assert_eq!(
            play_res.output["playback"]["title"],
            "Wheels on the Bus — Happy Kids Sing-Along"
        );
    }
}
