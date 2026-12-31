// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

use std::collections::BTreeMap;
use std::sync::Arc;

use adk_core::Tool;
use adk_tool::FunctionTool;
use serde_json::{Value, json};

use super::context::RuntimeContext;
use super::schema::{FunctionToolSchemaExt, SchemaFunctionTool, tool_err};
use crate::state::{MAX_ACTIVE_WAKE_WORDS, SettingsPatch, normalize_wake_sensitivity};

pub(super) fn register(tools: &mut BTreeMap<String, Arc<dyn Tool>>, ctx: &Arc<RuntimeContext>) {
    let mut add = |tool: SchemaFunctionTool| {
        tools.insert(tool.name().to_string(), Arc::new(tool));
    };

    // 40. wake.list (discover all installed WhisperWake primary wake words)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "wake.list",
            "List installed wake words across all engines, active concurrent slots (up to 4), sensitivity, and voice feedback sounds.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let s = c.settings.get();
                    let configured_active = if !s.active_wake_words.is_empty() {
                        s.active_wake_words.clone()
                    } else if let Some(ref w) = s.wake_word {
                        vec![w.clone()]
                    } else {
                        Vec::new()
                    };
                    let models = c
                        .wake_backend()
                        .map(|b| b.list_models(&configured_active))
                        .unwrap_or_default();
                    let active_ids = if !models.is_empty() {
                        models
                            .iter()
                            .filter(|m| m.active)
                            .map(|m| m.id.clone())
                            .collect()
                    } else {
                        configured_active
                    };
                    Ok(json!({
                        "max_active": MAX_ACTIVE_WAKE_WORDS,
                        "active": active_ids,
                        "custom_phrases": s.custom_wake_phrases,
                        "sensitivity": s.wake_sensitivity,
                        "wake_chime": s.wake_chime,
                        "thinking_chime": s.thinking_chime,
                        "conversation_end_chime": s.conversation_end_chime,
                        "models": models,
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

    // 41. wake.set_active (enable up to 4 concurrent wake words/languages with live hot-swap)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "wake.set_active",
            "Set up to 4 simultaneously active wake word IDs (live hot-swap, undoable via settings.undo).",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let raw_ids: Vec<String> = args
                        .get("ids")
                        .ok_or_else(|| tool_err("wake.set_active requires ids array"))
                        .and_then(|v| {
                            serde_json::from_value(v.clone())
                                .map_err(|_| tool_err("ids must be an array of wake word IDs"))
                        })?;
                    if raw_ids.len() > MAX_ACTIVE_WAKE_WORDS {
                        return Err(tool_err(format!(
                            "up to {MAX_ACTIVE_WAKE_WORDS} wake words can be active at once"
                        )));
                    }
                    let mut ids = raw_ids;
                    if let Some(backend) = c.wake_backend() {
                        let discovered = backend.list_models(&[]);
                        if !discovered.is_empty() {
                            let mut canonical = Vec::with_capacity(ids.len());
                            let mut unknown = Vec::new();
                            for raw in &ids {
                                let clean = raw.trim();
                                if clean.is_empty() {
                                    return Err(tool_err("wake word IDs must be non-empty"));
                                }
                                if let Some(found) =
                                    discovered.iter().find(|m| m.id.eq_ignore_ascii_case(clean))
                                {
                                    if !canonical.contains(&found.id) {
                                        canonical.push(found.id.clone());
                                    }
                                } else {
                                    unknown.push(clean.to_string());
                                }
                            }
                            if !unknown.is_empty() {
                                let available: Vec<&str> =
                                    discovered.iter().map(|m| m.id.as_str()).collect();
                                return Err(tool_err(format!(
                                    "unknown or unavailable wake word ID(s): {} (available: {})",
                                    unknown.join(", "),
                                    available.join(", ")
                                )));
                            }
                            ids = canonical;
                        }
                    }
                    let updated = c
                        .settings
                        .patch(SettingsPatch {
                            active_wake_words: Some(ids),
                            ..Default::default()
                        })
                        .map_err(tool_err)?;
                    Ok(json!({
                        "active": updated.active_wake_words,
                        "max_active": MAX_ACTIVE_WAKE_WORDS,
                        "revision": updated.revision,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Up to 4 wake word IDs to listen for simultaneously."
                }
            },
            "required": ["ids"]
        })));
    }

    // 41b. wake.set_phrases (zero-training open-vocabulary text wake phrases in any language)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "wake.set_phrases",
            "Set up to 4 zero-training custom wake phrases as plain text in any language (live hot-swap, empty array reverts to defaults).",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let phrases: Vec<String> = args
                        .get("phrases")
                        .ok_or_else(|| tool_err("wake.set_phrases requires phrases array"))
                        .and_then(|v| {
                            serde_json::from_value(v.clone())
                                .map_err(|_| tool_err("phrases must be an array of strings"))
                        })?;
                    let expected_revision = args.get("expected_revision").and_then(Value::as_u64);
                    let normalized = crate::state::normalize_custom_wake_phrases(&phrases)
                        .map_err(tool_err)?;
                    if !normalized.is_empty()
                        && let Some(backend) = c.wake_backend()
                    {
                        backend
                            .validate_custom_phrases(&normalized)
                            .map_err(tool_err)?;
                    }
                    let updated = c
                        .settings
                        .patch(SettingsPatch {
                            expected_revision,
                            custom_wake_phrases: Some(normalized),
                            active_wake_words: Some(Vec::new()),
                            ..Default::default()
                        })
                        .map_err(tool_err)?;
                    Ok(json!({
                        "custom_phrases": updated.custom_wake_phrases,
                        "max_active": MAX_ACTIVE_WAKE_WORDS,
                        "revision": updated.revision,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "phrases": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Up to 4 arbitrary text wake phrases (e.g. 'Hey Quack', 'Computer', 'שלום קוואק', 'Привет Квак'). Pass [] to clear."
                },
                "expected_revision": {
                    "type": "integer",
                    "description": "Optional optimistic-concurrency settings revision to prevent concurrent overwrites."
                }
            },
            "required": ["phrases"]
        })));
    }

    // 42. wake.set_sensitivity
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "wake.set_sensitivity",
            "Adjust wake word sensitivity (less, normal, or more) across all active wake words.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let level = args
                        .get("level")
                        .or_else(|| args.get("sensitivity"))
                        .and_then(Value::as_str)
                        .and_then(normalize_wake_sensitivity)
                        .ok_or_else(|| tool_err("level must be less, normal, or more"))?;
                    let updated = c
                        .settings
                        .patch(SettingsPatch {
                            wake_sensitivity: Some(level.to_string()),
                            ..Default::default()
                        })
                        .map_err(tool_err)?;
                    Ok(json!({
                        "sensitivity": updated.wake_sensitivity,
                        "revision": updated.revision,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "level": {
                    "type": "string",
                    "enum": ["less", "normal", "more"],
                    "description": "Wake sensitivity preset."
                }
            },
            "required": ["level"]
        })));
    }

    // 43. wake.enroll_start
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "wake.enroll_start",
            "Start on-device custom wake-word recording (optional phrase, ISO-639-1 language_hint, or append_to_id for adding a family member voice).",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let backend = c
                        .wake_backend()
                        .ok_or_else(|| tool_err("wake enrollment is only available on the appliance"))?;
                    let phrase = args.get("phrase").and_then(Value::as_str).map(String::from);
                    let language_hint = args
                        .get("language_hint")
                        .or_else(|| args.get("language"))
                        .and_then(Value::as_str)
                        .map(String::from);
                    let append_to_id = args
                        .get("append_to_id")
                        .and_then(Value::as_str)
                        .map(String::from);
                    let status = backend
                        .enroll_start(phrase, language_hint, append_to_id)
                        .map_err(tool_err)?;
                    Ok(serde_json::to_value(status).unwrap())
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "phrase": { "type": "string", "description": "Display phrase for the custom wake word." },
                "language_hint": { "type": "string", "description": "Optional ISO-639-1 spoken language hint (e.g. en, he, ru)." },
                "append_to_id": { "type": "string", "description": "Existing custom wake word ID to add another family voice cluster to." }
            }
        })));
    }

    // 44. wake.enroll_status
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "wake.enroll_status",
            "Read current on-device wake-word enrollment wizard state.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let snap = c
                        .wake_backend()
                        .map(|b| b.enroll_status())
                        .unwrap_or_default();
                    Ok(serde_json::to_value(snap).unwrap())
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

    // 45. wake.enroll_cancel
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "wake.enroll_cancel",
            "Cancel an active on-device wake-word recording session.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let snap = c
                        .wake_backend()
                        .map(|b| b.enroll_cancel())
                        .unwrap_or_default();
                    Ok(serde_json::to_value(snap).unwrap())
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 46. wake.delete (user-recorded custom wake words only)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "wake.delete",
            "Delete a user-recorded custom wake word from device storage (bundled read-only packs are protected).",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let id = args
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("wake.delete requires id"))?;
                    let backend = c
                        .wake_backend()
                        .ok_or_else(|| tool_err("wake backend unavailable"))?;
                    let deleted = backend.delete_model(id).map_err(tool_err)?;
                    if deleted {
                        let cur = c.settings.get();
                        let remaining: Vec<String> = cur
                            .active_wake_words
                            .into_iter()
                            .filter(|w| !w.eq_ignore_ascii_case(id))
                            .collect();
                        let _ = c.settings.patch(SettingsPatch {
                            active_wake_words: Some(remaining),
                            ..Default::default()
                        });
                    }
                    Ok(json!({ "id": id, "deleted": deleted }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "User-recorded wake word ID to delete." }
            },
            "required": ["id"]
        })));
    }

}
