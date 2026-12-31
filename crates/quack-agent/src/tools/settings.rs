// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

use std::collections::BTreeMap;
use std::sync::Arc;

use adk_core::Tool;
use adk_tool::FunctionTool;
use serde_json::{Value, json};

use super::context::RuntimeContext;
use super::schema::{FunctionToolSchemaExt, SchemaFunctionTool, tool_err};
use adk_core::Result as AdkResult;

use crate::policy::CallerPrincipal;
use crate::state::{
    AccentPreset, ClockFace, DisplayOrientationSnapshot, FocusMode, LauncherMode, LayoutProposal,
    LocaleConfig, OrientationMode, SettingsPatch, normalize_lang_tag,
};

pub(super) fn settings_output(settings: &crate::state::DeviceSettings, maintainer: bool) -> Value {
    let mut output = json!(settings);
    if !maintainer && let Some(fields) = output.as_object_mut() {
        for key in crate::state::MAINTENANCE_SETTINGS {
            fields.remove(*key);
        }
    }
    output
}


fn parse_focus_mode(value: &Value) -> AdkResult<FocusMode> {
    value.as_str().and_then(FocusMode::from_str_loose)
        .ok_or_else(|| tool_err("Focus mode must be off, do_not_disturb, or sleep"))
}

fn focus_status(mode: FocusMode) -> Value {
    json!({ "mode": mode, "quiet": mode.is_quiet(), "sleep": mode.is_sleep() })
}

fn parse_orientation_mode(value: &Value) -> AdkResult<OrientationMode> {
    value
        .as_str()
        .and_then(OrientationMode::from_str_loose)
        .ok_or_else(|| tool_err("Orientation mode must be auto, landscape, or portrait"))
}

fn orientation_status_json(mode: OrientationMode, snap: &DisplayOrientationSnapshot) -> Value {
    json!({
        "mode": mode.as_str(),
        "active_stance": snap.active_stance,
        "rotation_deg": snap.rotation_deg,
        "viewport": snap.viewport,
        "sensor_available": snap.sensor_available,
    })
}



fn parse_layout_proposal(
    args: &Value,
    cur: &crate::state::DeviceSettings,
    maintainer: bool,
) -> AdkResult<LayoutProposal> {
    let clock_face = match args.get("clock_face").and_then(Value::as_str) {
        Some(s) => ClockFace::parse(s).ok_or_else(|| tool_err(format!("invalid clock_face '{s}'")))?,
        None => cur.clock_face,
    };
    let launcher = match args.get("launcher").and_then(Value::as_str) {
        Some(s) => LauncherMode::parse(s).ok_or_else(|| tool_err(format!("invalid launcher '{s}'")))?,
        None => cur.launcher,
    };
    Ok(LayoutProposal {
        clock_face,
        launcher,
        character_visible: args
            .get("character_visible")
            .and_then(Value::as_bool)
            .unwrap_or(maintainer && cur.character_visible),
        clock_scale: args
            .get("clock_scale")
            .and_then(Value::as_f64)
            .map(|v| v as f32)
            .unwrap_or(cur.clock_scale),
        night_mode: args.get("night_mode").and_then(Value::as_bool),
        focus_mode: args.get("focus_mode").map(parse_focus_mode).transpose()?,
        rtl_ready: args
            .get("rtl_ready")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        include_stop_control: args
            .get("include_stop_control")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        include_talk_control: args
            .get("include_talk_control")
            .and_then(Value::as_bool)
            .unwrap_or(true),
    })
}


pub(super) fn register(tools: &mut BTreeMap<String, Arc<dyn Tool>>, ctx: &Arc<RuntimeContext>) {
    let mut add = |tool: SchemaFunctionTool| {
        tools.insert(tool.name().to_string(), Arc::new(tool));
    };

    // 4. settings.get
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "settings.get",
            "Read revisioned device settings, including focus_mode and legacy night_mode, and undo stack depth.",
            move |tctx, _args| {
                let c = c.clone();
                async move {
                    let maintainer = CallerPrincipal::from_user_id(tctx.user_id()).is_maintainer();
                    Ok(json!({
                        "settings": settings_output(&c.settings.get(), maintainer),
                        "undo_depth": c.settings.undo_depth(),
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

    // 5. settings.patch
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "settings.patch",
            "Patch device settings atomically with optional expected_revision check and undo support.",
            move |tctx, args| {
                let c = c.clone();
                async move {
                    let maintainer = CallerPrincipal::from_user_id(tctx.user_id()).is_maintainer();
                    let custom_family_group = args
                        .get("custom_family_group")
                        .map(|group| serde_json::from_value::<Vec<String>>(group.clone()))
                        .transpose()
                        .map_err(|_| tool_err("custom_family_group must be an array of character IDs"))?;
                    let character_order = args
                        .get("character_order")
                        .map(|order| serde_json::from_value::<Vec<String>>(order.clone()))
                        .transpose()
                        .map_err(|_| tool_err("character_order must be an array of character IDs"))?;
                    let character_heights_cm = args
                        .get("character_heights_cm")
                        .map(|heights| {
                            #[derive(serde::Deserialize)]
                            struct HeightEdit {
                                id: String,
                                cm: Option<u16>,
                            }
                            serde_json::from_value::<Vec<HeightEdit>>(heights.clone())
                                .map(|edits| edits.into_iter().map(|edit| (edit.id, edit.cm)).collect())
                                .map_err(|_| tool_err("character_heights_cm must be a list of {id, cm} edits"))
                        })
                        .transpose()?;
                    let character_order_move = args
                        .get("character_order_move")
                        .map(|mv| -> AdkResult<(String, i32)> {
                            if let Some(arr) = mv.as_array() {
                                let id = arr
                                    .first()
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.trim().is_empty())
                                    .ok_or_else(|| tool_err("character_order_move array requires non-empty id at index 0"))?;
                                let delta = arr
                                    .get(1)
                                    .and_then(Value::as_i64)
                                    .and_then(|d| i32::try_from(d).ok())
                                    .ok_or_else(|| tool_err("character_order_move array requires integer delta at index 1"))?;
                                return Ok((id.to_string(), delta));
                            }
                            let id = mv
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                                .ok_or_else(|| tool_err("character_order_move requires an id"))?;
                            let delta = mv
                                .get("delta")
                                .and_then(Value::as_i64)
                                .and_then(|d| i32::try_from(d).ok())
                                .ok_or_else(|| tool_err("character_order_move requires integer delta"))?;
                            Ok((id.to_string(), delta))
                        })
                        .transpose()?;
                    let family_group_member = args
                        .get("family_group_member")
                        .map(|member| -> AdkResult<(String, bool)> {
                            let id = member.get("id").and_then(Value::as_str)
                                .ok_or_else(|| tool_err("family_group_member requires an id"))?;
                            let included = member.get("included").and_then(Value::as_bool)
                                .ok_or_else(|| tool_err("family_group_member requires boolean included"))?;
                            Ok((id.to_string(), included))
                        })
                        .transpose()?;
                    let mut locale_patch = args
                        .get("locale")
                        .map(|v| serde_json::from_value::<LocaleConfig>(v.clone()))
                        .transpose()
                        .map_err(|_| tool_err("invalid locale object"))?;
                    let add_spoken_language = args
                        .get("add_spoken_language")
                        .and_then(Value::as_str)
                        .map(normalize_lang_tag)
                        .filter(|s| !s.is_empty());
                    let remove_spoken_language = args
                        .get("remove_spoken_language")
                        .and_then(Value::as_str)
                        .map(normalize_lang_tag)
                        .filter(|s| !s.is_empty());
                    if add_spoken_language.is_some() || remove_spoken_language.is_some() {
                        let mut loc = locale_patch
                            .unwrap_or_else(|| c.settings.get().locale.normalized())
                            .normalized();
                        if let Some(code) = add_spoken_language {
                            if code.len() < 2
                                || code.len() > 3
                                || !code.chars().all(|ch| ch.is_ascii_alphabetic())
                            {
                                return Err(tool_err(format!(
                                    "invalid ISO-639-1 language code '{code}'"
                                )));
                            }
                            if !loc.spoken_languages.contains(&code) {
                                loc.spoken_languages.push(code);
                            }
                        }
                        if let Some(code) = remove_spoken_language {
                            if code.len() < 2
                                || code.len() > 3
                                || !code.chars().all(|ch| ch.is_ascii_alphabetic())
                            {
                                return Err(tool_err(format!(
                                    "invalid ISO-639-1 language code '{code}'"
                                )));
                            }
                            if loc.spoken_languages.len() <= 1
                                && loc.spoken_languages.contains(&code)
                            {
                                return Err(tool_err(
                                    "cannot remove the last configured spoken language",
                                ));
                            }
                            loc.spoken_languages.retain(|l| l != &code);
                        }
                        locale_patch = Some(loc.normalized());
                    }
                    let locale_dirty = locale_patch.is_some();
                    let mut monthly_budget_usd = None;
                    let mut monthly_budget_clear = args
                        .get("monthly_budget_clear")
                        .and_then(Value::as_bool);
                    if let Some(raw_budget) = args.get("monthly_budget_usd") {
                        if raw_budget.is_null() {
                            monthly_budget_clear = Some(true);
                        } else if let Some(val) = raw_budget.as_f64() {
                            monthly_budget_usd = Some(val);
                        } else {
                            return Err(tool_err(
                                "monthly_budget_usd must be a positive number or null",
                            ));
                        }
                    }
                    let budget_reset_day = match args.get("budget_reset_day") {
                        None | Some(Value::Null) => None,
                        Some(v) => {
                            let raw = v.as_u64().ok_or_else(|| {
                                tool_err("budget_reset_day must be an integer within 1..=28")
                            })?;
                            let day = u8::try_from(raw).map_err(|_| {
                                tool_err("budget_reset_day must be an integer within 1..=28")
                            })?;
                            Some(day)
                        }
                    };
                    let patch = SettingsPatch {
                        expected_revision: args.get("expected_revision").and_then(Value::as_u64),
                        volume: args
                            .get("volume")
                            .and_then(Value::as_u64)
                            .map(|v| v.min(255) as u8),
                        brightness: args
                            .get("brightness")
                            .and_then(Value::as_u64)
                            .map(|v| v.min(255) as u8),
                        night_mode: args.get("night_mode").and_then(Value::as_bool),
                        focus_mode: args.get("focus_mode").map(parse_focus_mode).transpose()?,
                        speech_pace: args
                            .get("speech_pace")
                            .and_then(Value::as_f64)
                            .map(|v| v as f32),
                        clock_face: match args.get("clock_face").and_then(Value::as_str) {
                            Some(s) => Some(
                                ClockFace::parse(s)
                                    .ok_or_else(|| tool_err(format!("invalid clock_face '{s}'")))?,
                            ),
                            None => None,
                        },
                        accent: match args
                            .get("palette")
                            .or_else(|| args.get("accent"))
                            .and_then(Value::as_str)
                        {
                            Some(s) => Some(
                                AccentPreset::parse(s)
                                    .ok_or_else(|| tool_err(format!("invalid accent/palette '{s}'")))?,
                            ),
                            None => None,
                        },
                        launcher: match args.get("launcher").and_then(Value::as_str) {
                            Some(s) => Some(
                                LauncherMode::parse(s)
                                    .ok_or_else(|| tool_err(format!("invalid launcher '{s}'")))?,
                            ),
                            None => None,
                        },
                        active_character_id: args
                            .get("active_character_id")
                            .and_then(Value::as_str)
                            .map(String::from),
                        lead_character_id: match args.get("lead_character_id").and_then(Value::as_str) {
                            Some(raw) => {
                                let trimmed = raw.trim();
                                if !trimmed.is_empty() && c.characters.get(trimmed).is_none() {
                                    c.characters.refresh();
                                    if c.characters.get(trimmed).is_none() {
                                        return Err(tool_err(format!(
                                            "lead character pack '{trimmed}' not found"
                                        )));
                                    }
                                }
                                Some(trimmed.to_string())
                            }
                            None => None,
                        },
                        disabled_characters: None,
                        presence_auto_sync: args.get("presence_auto_sync").and_then(Value::as_bool),
                        custom_family_group,
                        character_order,
                        character_order_move,
                        character_heights_cm,
                        family_group_member,
                        character_visible: args.get("character_visible").and_then(Value::as_bool),
                        muted: args.get("muted").and_then(Value::as_bool),
                        rtl_enabled: args.get("rtl_enabled").and_then(Value::as_bool),
                        clock_scale: args
                            .get("clock_scale")
                            .and_then(Value::as_f64)
                            .map(|v| v as f32),
                        orientation_mode: args
                            .get("orientation_mode")
                            .map(parse_orientation_mode)
                            .transpose()?,
                        locale: locale_patch,
                        wake_word: args
                            .get("wake_word")
                            .and_then(Value::as_str)
                            .map(String::from),
                        active_wake_words: args
                            .get("active_wake_words")
                            .map(|v| serde_json::from_value::<Vec<String>>(v.clone()))
                            .transpose()
                            .map_err(|_| tool_err("active_wake_words must be an array of wake word IDs"))?,
                        custom_wake_phrases: args
                            .get("custom_wake_phrases")
                            .map(|v| serde_json::from_value::<Vec<String>>(v.clone()))
                            .transpose()
                            .map_err(|_| tool_err("custom_wake_phrases must be an array of text phrases"))?,
                        wake_sensitivity: args
                            .get("wake_sensitivity")
                            .and_then(Value::as_str)
                            .map(String::from),
                        wake_chime: args.get("wake_chime").and_then(Value::as_bool),
                        thinking_chime: args.get("thinking_chime").and_then(Value::as_bool),
                        conversation_end_chime: args.get("conversation_end_chime").and_then(Value::as_bool),
                        screensaver_enabled: args
                            .get("screensaver_enabled")
                            .and_then(Value::as_bool),
                        screensaver_idle_seconds: args
                            .get("screensaver_idle_seconds")
                            .and_then(Value::as_u64)
                            .map(|v| v.min(u32::MAX as u64) as u32),
                        screensaver_slide_seconds: args
                            .get("screensaver_slide_seconds")
                            .and_then(Value::as_u64)
                            .map(|v| v.min(u32::MAX as u64) as u32),
                        screensaver_style: args
                            .get("screensaver_style")
                            .and_then(Value::as_str)
                            .map(String::from),
                        screensaver_album_mix: args
                            .get("screensaver_album_mix")
                            .and_then(Value::as_str)
                            .map(String::from),
                        screensaver_show_clock: args
                            .get("screensaver_show_clock")
                            .and_then(Value::as_bool),
                        screensaver_show_caption: args
                            .get("screensaver_show_caption")
                            .and_then(Value::as_bool),
                        screensaver_on_this_day: args
                            .get("screensaver_on_this_day")
                            .and_then(Value::as_bool),
                        presence_auto_wake: args
                            .get("presence_auto_wake")
                            .and_then(Value::as_bool),
                        presence_dark_sleep: args
                            .get("presence_dark_sleep")
                            .and_then(Value::as_bool),
                        presence_wave_gestures: args
                            .get("presence_wave_gestures")
                            .and_then(Value::as_bool),
                        presence_ultrasonic: args
                            .get("presence_ultrasonic")
                            .and_then(Value::as_bool),
                        presence_ultrasonic_pet_pause: args
                            .get("presence_ultrasonic_pet_pause")
                            .and_then(Value::as_bool),
                        presence_empty_sleep_secs: args
                            .get("presence_empty_sleep_secs")
                            .and_then(Value::as_u64)
                            .map(|v| v.min(u32::MAX as u64) as u32),
                        morning_weather_enabled: args
                            .get("morning_weather_enabled")
                            .and_then(Value::as_bool),
                        morning_weather_start_hour: args
                            .get("morning_weather_start_hour")
                            .and_then(Value::as_u64)
                            .map(|v| v.min(u8::MAX as u64) as u8),
                        morning_weather_end_hour: args
                            .get("morning_weather_end_hour")
                            .and_then(Value::as_u64)
                            .map(|v| v.min(u8::MAX as u64) as u8),
                        morning_weather_dwell_secs: args
                            .get("morning_weather_dwell_secs")
                            .and_then(Value::as_u64)
                            .map(|v| v.min(u32::MAX as u64) as u32),
                        weather_location_name: args
                            .get("weather_location_name")
                            .and_then(Value::as_str)
                            .map(String::from),
                        weather_latitude: args
                            .get("weather_latitude")
                            .and_then(Value::as_f64),
                        weather_longitude: args
                            .get("weather_longitude")
                            .and_then(Value::as_f64),
                        weather_fahrenheit: args
                            .get("weather_fahrenheit")
                            .and_then(Value::as_bool),
                        weather_location_clear: args
                            .get("weather_location_clear")
                            .and_then(Value::as_bool),
                        monthly_budget_usd,
                        monthly_budget_clear,
                        budget_reset_day,
                        image_provider: args.get("image_provider").map(|value| {
                            serde_json::from_value(value.clone()).map_err(|_|tool_err(
                                "image_provider must be auto, gemini, openai, or xai"))
                        }).transpose()?,
                        voice_provider: args
                            .get("voice_provider")
                            .and_then(Value::as_str)
                            .map(String::from),
                        codex_voice: args
                            .get("codex_voice")
                            .and_then(Value::as_str)
                            .map(String::from),
                        xai_voice: args
                            .get("xai_voice")
                            .and_then(Value::as_str)
                            .map(String::from),
                        home_overrides: match args.get("home_overrides") {
                            Some(Value::Array(items)) => Some(
                                items
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .map(String::from)
                                    .collect(),
                            ),
                            Some(_) => {
                                return Err(tool_err(
                                    "home_overrides must be an array of override key strings",
                                ));
                            }
                            None => None,
                        },
                    };
                    let budget_dirty = patch.monthly_budget_clear == Some(true)
                        || patch.monthly_budget_usd.is_some()
                        || patch.budget_reset_day.is_some();
                    let weather_location_dirty = patch.weather_location_clear == Some(true)
                        || patch.weather_location_name.is_some()
                        || patch.weather_latitude.is_some()
                        || patch.weather_longitude.is_some()
                        || patch.weather_fahrenheit.is_some();
                    let screensaver_scheduler_dirty = patch.screensaver_on_this_day.is_some()
                        || patch.screensaver_album_mix.is_some();
                    let screensaver_style_dirty = patch.screensaver_style.is_some();
                    let prev_lead = c.settings.get().effective_lead_character_id().to_string();
                    let updated = c.settings.patch(patch).map_err(tool_err)?;
                    if updated.effective_lead_character_id() != prev_lead {
                        c.sessions.clear_resume_token();
                    }
                    if weather_location_dirty {
                        match (updated.weather_latitude, updated.weather_longitude) {
                            (Some(latitude), Some(longitude)) => {
                                c.weather.set_home_override(Some(
                                    crate::weather::DiscoveredLocation {
                                        latitude,
                                        longitude,
                                        location_name: updated
                                            .weather_location_name
                                            .clone()
                                            .unwrap_or_else(|| "Home".to_string()),
                                        fahrenheit: updated.weather_fahrenheit.unwrap_or(false),
                                    },
                                ));
                            }
                            _ => {
                                c.weather.set_home_override(None);
                            }
                        }
                    }
                    if updated.focus_mode.is_sleep() {
                        c.canvas.suppress_for_sleep();
                    }
                    if screensaver_scheduler_dirty
                        && let Err(err) = c.screensaver.rebuild_scheduler_with_on_this_day(
                            &updated.screensaver_album_mix,
                            updated.screensaver_on_this_day,
                        )
                    {
                        tracing::warn!(
                            error = %err,
                            "failed rebuilding screensaver scheduler after settings.patch"
                        );
                    }
                    if screensaver_style_dirty {
                        let portrait = c.orientation_snapshot().active_stance == "portrait";
                        let _ = c
                            .screensaver
                            .apply_style_change(portrait, &updated.screensaver_style);
                    }
                    if locale_dirty {
                        c.set_locale(updated.locale.clone());
                    }
                    if budget_dirty {
                        c.api_usage
                            .set_budget(updated.monthly_budget_usd, Some(updated.budget_reset_day))
                            .map_err(tool_err)?;
                    }
                    Ok(json!({
                        "settings": settings_output(&updated, maintainer),
                        "undo_depth": c.settings.undo_depth(),
                    }))
                }
            },
        )
        .with_parameters_schema_value({
            let mut schema = json!({
                "type": "object",
                "properties": {
                    "expected_revision": { "type": "integer", "description": "Optimistic concurrency revision guard." },
                    "volume": { "type": "integer", "description": "Speaker volume 0..100." },
                    "brightness": { "type": "integer", "description": "Display brightness 0..100." },
                    "night_mode": { "type": "boolean", "description": "Legacy Sleep Focus toggle. focus_mode takes precedence." },
                    "focus_mode": { "type": "string", "enum": ["off", "do_not_disturb", "sleep"] },
                    "speech_pace": { "type": "number", "description": "Speech rate 0.5..2.0." },
                    "clock_face": { "type": "string", "enum": ["flip", "mint_light", "analog", "night"] },
                    "accent": { "type": "string", "enum": ["citrus", "alabaster", "lagoon", "ivory", "sage", "glacier", "amber", "terracotta"], "description": "Quack OS v3 color palette (citrus, alabaster, lagoon) or legacy accent preset." },
                    "palette": { "type": "string", "enum": ["citrus", "alabaster", "lagoon"], "description": "Quack OS v3 color palette alias for accent." },
                    "launcher": { "type": "string", "enum": ["carousel", "watch", "grid"] },
                    "muted": { "type": "boolean", "description": "Software mute state." },
                    "monthly_budget_usd": { "type": "number", "description": "Optional monthly API credit budget cap in USD (use monthly_budget_clear=true to clear)." },
                    "monthly_budget_clear": { "type": "boolean", "description": "Clear the configured monthly API credit budget cap." },
                    "budget_reset_day": { "type": "integer", "minimum": 1, "maximum": 28, "description": "Day of month (1..=28) when the monthly API usage cycle resets." },
                    "clock_scale": { "type": "number", "description": "Clock scale factor 0.75..1.5." },
                    "wake_word": { "type": "string", "description": "Legacy single wake word model ID or path (empty resets to default)." },
                    "active_wake_words": { "type": "array", "items": { "type": "string" }, "description": "Up to 4 simultaneously active wake word IDs." },
                    "custom_wake_phrases": { "type": "array", "items": { "type": "string" }, "description": "Up to 4 zero-training text wake phrases in any language (EN/HE/RU/etc.)." },
                    "wake_sensitivity": { "type": "string", "enum": ["less", "normal", "more"], "description": "Household wake sensitivity." },
                    "wake_chime": { "type": "boolean", "description": "Play a soft chime when hands-free wake word triggers (suppressed in Do Not Disturb and Sleep)." },
                    "thinking_chime": { "type": "boolean", "description": "Play a soft cue when a voice response takes a moment." },
                    "conversation_end_chime": { "type": "boolean", "description": "Play a closing cue when Quack stops listening for a follow-up." },
                    "screensaver_enabled": { "type": "boolean", "description": "Enable ambient photo screensaver after idle timeout." },
                    "screensaver_idle_seconds": { "type": "integer", "description": "Idle seconds before screensaver starts (0..3600)." },
                    "screensaver_slide_seconds": { "type": "integer", "description": "Seconds per photo slide (5..300)." },
                    "screensaver_style": { "type": "string", "enum": ["memories", "diptych", "classic"] },
                    "screensaver_album_mix": { "type": "string", "enum": ["alternate", "shuffle"] },
                    "screensaver_show_clock": { "type": "boolean", "description": "Show ambient clock overlay on screensaver." },
                    "screensaver_show_caption": { "type": "boolean", "description": "Show photo caption and album label on screensaver." },
                    "screensaver_on_this_day": { "type": "boolean", "description": "Prioritize and badge 'On This Day' anniversary memories in rotation." }
                }
            });
            if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
                props.insert("presence_auto_wake".into(), json!({ "type": "boolean", "description": "Wake display on approach or bezel hand-wave." }));
                props.insert("presence_dark_sleep".into(), json!({ "type": "boolean", "description": "Fade display off when room is dark or empty." }));
                props.insert("presence_wave_gestures".into(), json!({ "type": "boolean", "description": "Allow touchless hand-wave gestures to snooze ringing timers and alarms." }));
                props.insert("presence_ultrasonic".into(), json!({ "type": "boolean", "description": "Enable quiet 18.5-21.5 kHz ultrasonic approach sensing (off in Sleep Focus)." }));
                props.insert("presence_ultrasonic_pet_pause".into(), json!({ "type": "boolean", "description": "Pause ultrasonic approach sensing when only pets are home." }));
                props.insert("presence_empty_sleep_secs".into(), json!({ "type": "integer", "description": "Empty-room seconds before fading backlight off (30..3600)." }));
                props.insert("morning_weather_enabled".into(), json!({ "type": "boolean", "description": "Enable silent First-Sight Morning Weather ambient reveals." }));
                props.insert("morning_weather_start_hour".into(), json!({ "type": "integer", "description": "Inclusive local start hour for Morning Weather reveals (0..23)." }));
                props.insert("morning_weather_end_hour".into(), json!({ "type": "integer", "description": "Exclusive local end hour for Morning Weather reveals (0..23)." }));
                props.insert("morning_weather_dwell_secs".into(), json!({ "type": "integer", "description": "Auto-dismiss dwell seconds for Morning Weather reveals (5..180)." }));
                props.insert("weather_location_name".into(), json!({ "type": "string", "description": "Persistent pinned Home weather location display name." }));
                props.insert("weather_latitude".into(), json!({ "type": "number", "description": "Persistent pinned Home weather latitude (-90..90)." }));
                props.insert("weather_longitude".into(), json!({ "type": "number", "description": "Persistent pinned Home weather longitude (-180..180)." }));
                props.insert("weather_fahrenheit".into(), json!({ "type": "boolean", "description": "Override weather temperature unit (true = °F, false = °C)." }));
                props.insert("weather_location_clear".into(), json!({ "type": "boolean", "description": "When true, clear the pinned Home weather location back to automatic discovery." }));
                props.insert("add_spoken_language".into(), json!({ "type": "string", "description": "Add an ISO-639-1 language tag to household spoken_languages." }));
                props.insert("remove_spoken_language".into(), json!({ "type": "string", "description": "Remove an ISO-639-1 language tag from household spoken_languages (at least one must remain)." }));
            }
            schema
        }));
    }

    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "focus.get",
            "Read the current Focus mode, quiet state, and Sleep state.",
            move |_tctx, _args| {
                let c = c.clone();
                async move { Ok(focus_status(c.settings.get().focus_mode)) }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({"type": "object", "properties": {}})));
    }
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "focus.set",
            "Set Focus to Off, Do Not Disturb, or Sleep.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let mode = parse_focus_mode(&args["mode"])?;
                    let updated = c.settings.patch(SettingsPatch {
                        focus_mode: Some(mode),
                        ..Default::default()
                    }).map_err(tool_err)?;
                    if updated.focus_mode.is_sleep() {
                        c.canvas.suppress_for_sleep();
                    }
                    Ok(focus_status(updated.focus_mode))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "mode": { "type": "string", "description": "off, do_not_disturb, or sleep" }
            },
            "required": ["mode"]
        })));
    }

    // 5c. display.orientation_get / display.orientation_set
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "display.orientation_get",
            "Read the display orientation mode (auto, landscape, or portrait) and live active stance.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let mode = c.settings.get().orientation_mode;
                    let snap = c.orientation_snapshot();
                    Ok(orientation_status_json(mode, &snap))
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({"type": "object", "properties": {}})));
    }
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "display.orientation_set",
            "Set display orientation mode to auto (follow stand angle), landscape, or portrait.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let mode = parse_orientation_mode(&args["mode"])?;
                    let updated = c
                        .settings
                        .patch(SettingsPatch {
                            orientation_mode: Some(mode),
                            ..Default::default()
                        })
                        .map_err(tool_err)?;
                    let snap = c.orientation_snapshot();
                    Ok(orientation_status_json(updated.orientation_mode, &snap))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "mode": { "type": "string", "enum": ["auto", "landscape", "portrait"], "description": "auto, landscape, or portrait" }
            },
            "required": ["mode"]
        })));
    }

    // 6. settings.undo
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "settings.undo",
            "Atomically restore the previous settings revision from the persisted undo stack.",
            move |tctx, _args| {
                let c = c.clone();
                async move {
                    let maintainer = CallerPrincipal::from_user_id(tctx.user_id()).is_maintainer();
                    let restored = c.settings.undo_with_maintenance_access(maintainer).map_err(tool_err)?;
                    // Sync active character RAM state with restored settings.
                    if maintainer && restored.character_visible {
                        let _ = c.characters.activate(&restored.active_character_id, true);
                    } else if maintainer {
                        let _ = c.characters.evict_ram();
                    }
                    Ok(json!({
                        "settings": settings_output(&restored, maintainer),
                        "undo_depth": c.settings.undo_depth(),
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 7. layout.capabilities
    {
        add(FunctionTool::new(
            "layout.capabilities",
            "Return supported clock faces, launchers, 1280x800 palette tokens, and validation bounds.",
            move |_tctx, _args| async move {
                Ok(json!({
                    "display": { "width": 1280, "height": 800 },
                    "clock_faces": ["flip", "mint_light", "analog", "night"],
                    "palettes": ["citrus", "alabaster", "lagoon"],
                    "launchers": ["carousel", "watch", "grid"],
                    "backgrounds": {
                        "default": "#000000"
                    },
                    "validation": {
                        "clock_scale_min": 0.75,
                        "clock_scale_max_default": 1.5,
                        "rtl_required": true,
                        "required_controls": ["stop", "talk"]
                    }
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

    // 8. layout.preview
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "layout.preview",
            "Validate and stage a declarative layout preview (overflow, RTL, night legibility, required controls).",
            move |tctx, args| {
                let c = c.clone();
                async move {
                    let maintainer = CallerPrincipal::from_user_id(tctx.user_id()).is_maintainer();
                    let cur = c.settings.get();
                    let proposal = parse_layout_proposal(&args, &cur, maintainer)?;
                    let validation = c.settings.preview_layout(proposal);
                    Ok(serde_json::to_value(validation).unwrap())
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "clock_face": { "type": "string", "enum": ["flip", "mint_light", "analog", "night"] },
                "launcher": { "type": "string", "enum": ["carousel", "watch", "grid"] },
                "clock_scale": { "type": "number" },
                "focus_mode": { "type": "string", "enum": ["off", "do_not_disturb", "sleep"] },
                "night_mode": { "type": "boolean" },
                "rtl_ready": { "type": "boolean" },
                "include_stop_control": { "type": "boolean" },
                "include_talk_control": { "type": "boolean" }
            }
        })));
    }

    // 9. layout.apply
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "layout.apply",
            "Apply a staged layout preview or validated layout specification atomically.",
            move |tctx, args| {
                let c = c.clone();
                async move {
                    let maintainer = CallerPrincipal::from_user_id(tctx.user_id()).is_maintainer();
                    let preview_id = args.get("preview_id").and_then(Value::as_str);
                    let expected_revision = args.get("expected_revision").and_then(Value::as_u64);
                    let direct = if preview_id.is_none()
                        && (args.get("clock_face").is_some()
                            || args.get("launcher").is_some()
                            || args.get("character_visible").is_some()
                            || args.get("clock_scale").is_some())
                    {
                        let cur = c.settings.get();
                        Some(parse_layout_proposal(&args, &cur, maintainer)?)
                    } else {
                        None
                    };
                    let (settings, validation) = c
                        .settings
                        .apply_layout_with_pack_access(preview_id, direct, expected_revision, maintainer)
                        .map_err(tool_err)?;
                    Ok(json!({
                        "settings": settings_output(&settings, maintainer),
                        "validation": validation,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "preview_id": { "type": "string", "description": "ID returned by layout.preview." },
                "expected_revision": { "type": "integer" },
                "clock_face": { "type": "string", "enum": ["flip", "mint_light", "analog", "night"] },
                "launcher": { "type": "string", "enum": ["carousel", "watch", "grid"] },
                "clock_scale": { "type": "number" },
                "focus_mode": { "type": "string", "enum": ["off", "do_not_disturb", "sleep"] },
                "night_mode": { "type": "boolean" }
            }
        })));
    }

}
