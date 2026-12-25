// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

use std::collections::BTreeMap;
use std::sync::Arc;

use adk_core::Tool;
use adk_tool::FunctionTool;
use serde_json::{Value, json};

use super::context::RuntimeContext;
use super::schema::{FunctionToolSchemaExt, SchemaFunctionTool, tool_err};
use crate::state::SettingsPatch;

pub(super) fn register(tools: &mut BTreeMap<String, Arc<dyn Tool>>, ctx: &Arc<RuntimeContext>) {
    let mut add = |tool: SchemaFunctionTool| {
        tools.insert(tool.name().to_string(), Arc::new(tool));
    };

    // 20. character.list (read-only)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "character.list",
            "List all installed family Character Packs (id, name, background, poses_count, thumb_path, enabled, active, visible).",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    c.characters.refresh();
                    let s = c.settings.get();
                    let lead_id = s.effective_lead_character_id().to_string();
                    let lead_voice = c.characters.resolve_voice(
                        &lead_id,
                        crate::voice::GEMINI_LIVE_VOICES,
                        crate::voice::DEFAULT_GEMINI_LIVE_VOICE,
                    );
                    let items = c.characters.list_with_lead(
                        &s.active_character_id,
                        &lead_id,
                        s.character_visible,
                        &s.disabled_characters,
                    );
                    let stage_bg = c
                        .characters
                        .effective_stage_background(&s.active_character_id, s.character_visible);
                    Ok(json!({
                        "active_id": s.active_character_id,
                        "lead_id": lead_id,
                        "lead_voice": lead_voice,
                        "visible": s.character_visible,
                        "stage_background": stage_bg,
                        "characters": items,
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

    // 21. character.set (runtime dynamic character switch, revisioned + undoable via settings.undo)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "character.set",
            "Switch the active Character Pack at runtime (no restart), atomically updating revisioned settings and evicting the previous character from RAM.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    c.characters.refresh();
                    let id = args
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("character.set requires id"))?;
                    let cur = c.settings.get();
                    let prev_lead = cur.effective_lead_character_id().to_string();
                    let lead_only = args
                        .get("lead_only")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let expected_revision = args.get("expected_revision").and_then(Value::as_u64);

                    if lead_only {
                        let pack = c
                            .characters
                            .get(id)
                            .ok_or_else(|| tool_err(format!("character pack '{id}' not found")))?;
                        let updated = c
                            .settings
                            .patch(SettingsPatch {
                                expected_revision,
                                lead_character_id: Some(pack.id.clone()),
                                ..Default::default()
                            })
                            .map_err(tool_err)?;
                        if updated.effective_lead_character_id() != prev_lead {
                            c.sessions.clear_resume_token();
                        }
                        let voice = c.characters.resolve_voice(
                            &pack.id,
                            crate::voice::GEMINI_LIVE_VOICES,
                            crate::voice::DEFAULT_GEMINI_LIVE_VOICE,
                        );
                        return Ok(json!({
                            "id": pack.id,
                            "name": pack.name,
                            "lead_id": updated.effective_lead_character_id(),
                            "lead_voice": voice,
                            "lead_only": true,
                            "revision": updated.revision,
                        }));
                    }

                    let visible = args
                        .get("visible")
                        .and_then(Value::as_bool)
                        .unwrap_or(cur.character_visible);

                    // Validate target pack exists BEFORE patching settings.
                    let switch = c.characters.activate(id, visible).map_err(tool_err)?;
                    let next_lead = cur.lead_character_id.as_ref().map(|_| switch.id.clone());
                    let updated = c
                        .settings
                        .patch(SettingsPatch {
                            expected_revision,
                            active_character_id: Some(switch.id.clone()),
                            lead_character_id: next_lead,
                            character_visible: Some(visible),
                            ..Default::default()
                        })
                        .map_err(tool_err)?;
                    if updated.effective_lead_character_id() != prev_lead {
                        c.sessions.clear_resume_token();
                    }
                    let lead_voice = c.characters.resolve_voice(
                        updated.effective_lead_character_id(),
                        crate::voice::GEMINI_LIVE_VOICES,
                        crate::voice::DEFAULT_GEMINI_LIVE_VOICE,
                    );

                    Ok(json!({
                        "id": switch.id,
                        "name": switch.name,
                        "lead_id": updated.effective_lead_character_id(),
                        "lead_voice": lead_voice,
                        "background": switch.background,
                        "effective_stage_background": switch.effective_stage_background,
                        "visible": switch.visible,
                        "evicted_previous_id": switch.evicted_previous_id,
                        "ram_evicted": switch.ram_evicted,
                        "loaded_ram_bytes": switch.loaded_ram_bytes,
                        "revision": updated.revision,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Character Pack id (e.g. alfred)." },
                "visible": { "type": "boolean", "description": "Optional visibility toggle (characters default off on #000000)." },
                "lead_only": { "type": "boolean", "description": "When true, only sets the Dedicated Assistant Lead voice & persona without altering the current stage group." },
                "expected_revision": { "type": "integer", "description": "Optional optimistic revision check." }
            },
            "required": ["id"]
        })));
    }

    // 22. character.set_enabled (per-character rotation toggle persisted in revisioned settings + undoable)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "character.set_enabled",
            "Enable or disable a Character Pack in the family rotation (revisioned + undoable via settings.undo).",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    c.characters.refresh();
                    let id = args
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("character.set_enabled requires id"))?;
                    let enabled = args
                        .get("enabled")
                        .and_then(Value::as_bool)
                        .ok_or_else(|| tool_err("character.set_enabled requires boolean enabled"))?;
                    let expected_revision = args.get("expected_revision").and_then(Value::as_u64);

                    if c.characters.get(id).is_none() {
                        return Err(tool_err(format!("character pack '{id}' not found")));
                    }

                    let cur = c.settings.get();
                    let mut disabled = cur.disabled_characters.clone();
                    if enabled {
                        disabled.remove(id);
                    } else {
                        disabled.insert(id.to_string());
                    }

                    let enabled_characters = c.characters.enabled_ids(&disabled);
                    let mut next_active = cur.active_character_id.clone();
                    let mut next_visible = cur.character_visible;

                    if !enabled && cur.active_character_id == id {
                        if let Some(fallback_id) = enabled_characters.first().cloned() {
                            next_active = fallback_id.clone();
                            if cur.character_visible {
                                let _ = c.characters.activate(&fallback_id, true);
                            }
                        } else {
                            next_visible = false;
                            let _ = c.characters.evict_ram();
                        }
                    }

                    let updated = c
                        .settings
                        .patch(SettingsPatch {
                            expected_revision,
                            active_character_id: Some(next_active),
                            disabled_characters: Some(disabled),
                            character_visible: Some(next_visible),
                            ..Default::default()
                        })
                        .map_err(tool_err)?;

                    Ok(json!({
                        "id": id,
                        "enabled": enabled,
                        "enabled_characters": enabled_characters,
                        "active_character_id": updated.active_character_id,
                        "visible": updated.character_visible,
                        "revision": updated.revision,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Character Pack id (e.g. alfred)." },
                "enabled": { "type": "boolean", "description": "True to include in rotation, false to disable." },
                "expected_revision": { "type": "integer", "description": "Optional optimistic revision check." }
            },
            "required": ["id", "enabled"]
        })));
    }

    // 23. character.create (bounded async Character Pack generation + validation + zero-restart hot-add)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "character.create",
            "Asynchronously create, validate in staging, and atomically hot-install a new Character Pack.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let name = args
                        .get("name")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("character.create requires name"))?;
                    let id = args.get("id").and_then(Value::as_str);
                    let prompt = args.get("prompt").and_then(Value::as_str);
                    let background = args.get("background").and_then(Value::as_str);
                    let role = args.get("role").and_then(Value::as_str);
                    let cm = args.get("height_cm").map(|value| {
                        value.as_u64().and_then(|cm| u16::try_from(cm).ok())
                            .ok_or_else(|| tool_err("height_cm must be integer centimeters"))
                    }).transpose()?;
                    let presence = (role.is_some() || cm.is_some())
                        .then(|| crate::character::CharacterPresence::new(role.unwrap_or("adult"), cm))
                        .transpose().map_err(tool_err)?;
                    let wait = args.get("wait").and_then(Value::as_bool).unwrap_or(false);
                    if wait {
                        let rec = c
                            .character_pipeline
                            .create_and_wait(name, id, prompt, background, presence)
                            .await
                            .map_err(tool_err)?;
                        Ok(json!({ "job": rec, "coalesced": false }))
                    } else {
                        let (rec, coalesced) = c
                            .character_pipeline
                            .enqueue_create(name, id, prompt, background, presence)
                            .map_err(tool_err)?;
                        Ok(json!({ "job": rec, "coalesced": coalesced }))
                    }
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "Display name for the new character (e.g. Noa)." },
                "id": { "type": "string", "description": "Optional lowercase slug id (defaults to normalized name)." },
                "prompt": { "type": "string", "description": "Optional visual/style prompt." },
                "background": { "type": "string", "description": "Optional #rrggbb stage background (default #03050d)." },
                "role": { "type": "string", "enum": ["adult", "child", "pet", "extra"] },
                "height_cm": { "type": "integer", "description": "Character height in centimeters, within the chosen role's range." },
                "wait": { "type": "boolean", "description": "Wait for async install completion before returning." }
            },
            "required": ["name"]
        })));
    }

}
