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

use crate::policy::CallerPrincipal;
use crate::state::SettingsPatch;

pub(super) fn register(tools: &mut BTreeMap<String, Arc<dyn Tool>>, ctx: &Arc<RuntimeContext>) {
    let mut add = |tool: SchemaFunctionTool| {
        tools.insert(tool.name().to_string(), Arc::new(tool));
    };

    // 40. screensaver.status (read-only redacted status)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "screensaver.status",
            "Read ambient photo screensaver status, albums (redacted), current slide, and cache metrics.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let s = c.settings.get();
                    Ok(c.screensaver.status_json(&s))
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

    // 41. screensaver.start
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "screensaver.start",
            "Start the ambient photo screensaver, optionally focusing one album or display style.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let album_id = args
                        .get("album_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let style = args
                        .get("style")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let s = c.settings.get();
                    let portrait = c.orientation_snapshot().active_stance == "portrait";
                    let slide = c
                        .screensaver
                        .start_with_on_this_day(
                            album_id,
                            style,
                            portrait,
                            &s.screensaver_style,
                            &s.screensaver_album_mix,
                            s.screensaver_on_this_day,
                        )
                        .map_err(|e| tool_err(e.to_string()))?;
                    Ok(json!({
                        "started": true,
                        "slide": slide,
                        "status": c.screensaver.status_json(&s),
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "album_id": { "type": "string", "description": "Optional album ID to show." },
                "style": { "type": "string", "enum": ["memories", "diptych", "classic"] }
            }
        })));
    }

    // 42. screensaver.stop
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "screensaver.stop",
            "Stop the ambient photo screensaver and return to the active screen.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    c.screensaver.stop();
                    let mut s = c.settings.get();
                    if s.active_app == "photos" {
                        c.settings.sync_observed_active_app("clock");
                        s = c.settings.get();
                    }
                    Ok(json!({
                        "stopped": true,
                        "status": c.screensaver.status_json(&s),
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 43. screensaver.next
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "screensaver.next",
            "Advance to the next screensaver photo presentation.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let s = c.settings.get();
                    let portrait = c.orientation_snapshot().active_stance == "portrait";
                    let slide = c.screensaver.next_slide(portrait, &s.screensaver_style);
                    Ok(json!({ "slide": slide }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 44. screensaver.prev
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "screensaver.prev",
            "Step back to the previous screensaver photo presentation.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let slide = c.screensaver.prev_slide();
                    Ok(json!({ "slide": slide }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 45. screensaver.pause
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "screensaver.pause",
            "Pause or resume automatic photo slide rotation.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let paused_arg = args.get("paused").and_then(Value::as_bool);
                    let paused = c.screensaver.set_paused(paused_arg);
                    let s = c.settings.get();
                    Ok(json!({
                        "paused": paused,
                        "status": c.screensaver.status_json(&s),
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "paused": { "type": "boolean", "description": "True to pause, false to resume (omit to toggle)." }
            }
        })));
    }

    // 46. screensaver.hide_current
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "screensaver.hide_current",
            "Hide the currently displayed photo (left/right/both for diptychs) so it will not reappear in screensaver rotation.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let slot = args
                        .get("slot")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("primary");
                    let s = c.settings.get();
                    let portrait = c.orientation_snapshot().active_stance == "portrait";
                    let (hidden_guids, next_slide) = c
                        .screensaver
                        .hide_current_slot_with_on_this_day(
                            slot,
                            portrait,
                            &s.screensaver_style,
                            &s.screensaver_album_mix,
                            s.screensaver_on_this_day,
                        )
                        .map_err(|e| tool_err(e.to_string()))?;
                    Ok(json!({
                        "hidden_guid": hidden_guids.first().cloned(),
                        "hidden_guids": hidden_guids,
                        "hidden_count": c.screensaver.hidden_count(),
                        "slide": next_slide,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "slot": {
                    "type": "string",
                    "enum": ["primary", "secondary", "left", "right", "both"],
                    "description": "Which photo slot to hide (defaults to primary)."
                }
            }
        })));
    }

    // 46b. screensaver.unhide_last
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "screensaver.unhide_last",
            "Undo the most recent hide action and restore those photos to rotation.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let s = c.settings.get();
                    let portrait = c.orientation_snapshot().active_stance == "portrait";
                    let (restored_guids, slide) = c
                        .screensaver
                        .unhide_last_with_on_this_day(
                            portrait,
                            &s.screensaver_style,
                            &s.screensaver_album_mix,
                            s.screensaver_on_this_day,
                        )
                        .map_err(|e| tool_err(e.to_string()))?;
                    Ok(json!({
                        "restored_guids": restored_guids,
                        "hidden_count": c.screensaver.hidden_count(),
                        "slide": slide,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 46c. screensaver.restore_hidden
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "screensaver.restore_hidden",
            "Restore all hidden photos back into screensaver rotation.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let s = c.settings.get();
                    let restored_count = c
                        .screensaver
                        .restore_all_hidden_with_on_this_day(
                            &s.screensaver_album_mix,
                            s.screensaver_on_this_day,
                        )
                        .map_err(|e| tool_err(e.to_string()))?;
                    Ok(json!({
                        "restored_count": restored_count,
                        "hidden_count": c.screensaver.hidden_count(),
                        "status": c.screensaver.status_json(&s),
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 46d. screensaver.hide_person
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "screensaver.hide_person",
            "Hide all screensaver photos tagged with a given person name.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let name = args
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("screensaver.hide_person requires name"))?;
                    let s = c.settings.get();
                    let portrait = c.orientation_snapshot().active_stance == "portrait";
                    let (hidden_person, slide) = c
                        .screensaver
                        .hide_person(
                            name,
                            portrait,
                            &s.screensaver_style,
                            &s.screensaver_album_mix,
                            s.screensaver_on_this_day,
                        )
                        .map_err(|e| tool_err(e.to_string()))?;
                    Ok(json!({
                        "hidden_person": hidden_person,
                        "hidden_people": c.screensaver.hidden_people_list(),
                        "slide": slide,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "Person name to hide from rotation." }
            },
            "required": ["name"]
        })));
    }

    // 46e. screensaver.unhide_person
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "screensaver.unhide_person",
            "Restore screensaver photos tagged with a previously hidden person name.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let name = args
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("screensaver.unhide_person requires name"))?;
                    let s = c.settings.get();
                    let restored = c
                        .screensaver
                        .unhide_person(name, &s.screensaver_album_mix, s.screensaver_on_this_day)
                        .map_err(|e| tool_err(e.to_string()))?;
                    Ok(json!({
                        "restored": restored,
                        "hidden_people": c.screensaver.hidden_people_list(),
                        "status": c.screensaver.status_json(&s),
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "Person name to unhide." }
            },
            "required": ["name"]
        })));
    }

    // 47. screensaver.set_albums
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "screensaver.set_albums",
            "Choose which configured screensaver albums participate in rotation (empty list selects all enabled albums).",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let album_ids = serde_json::from_value::<Vec<String>>(
                        args.get("album_ids")
                            .cloned()
                            .unwrap_or_else(|| json!([])),
                    )
                    .map_err(|_| tool_err("album_ids must be an array of album IDs"))?;
                    let s = c.settings.get();
                    let selected = c
                        .screensaver
                        .set_selected_albums_with_on_this_day(
                            album_ids,
                            &s.screensaver_album_mix,
                            s.screensaver_on_this_day,
                        )
                        .map_err(|e| tool_err(e.to_string()))?;
                    Ok(json!({
                        "selected_albums": selected,
                        "status": c.screensaver.status_json(&s),
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "album_ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Album IDs to include (empty array uses all enabled albums)."
                }
            },
            "required": ["album_ids"]
        })));
    }

    // 48. screensaver.add_album
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "screensaver.add_album",
            "Add a shared photo album (iCloud Shared Album link/token, Google Photos Shared Album link, local folder, or HTTP plugin) without exposing tokens or share URLs.",
            move |tctx, args| {
                let c = c.clone();
                async move {
                    let principal = CallerPrincipal::from_user_id(tctx.user_id());
                    if !crate::policy::is_screensaver_add_album_allowed_for_principal(principal, &args) {
                        c.traces.record_policy_denial();
                        return Err(AdkError::new(
                            ErrorComponent::Guardrail,
                            ErrorCategory::Forbidden,
                            "quack.policy.principal_denied",
                            format!(
                                "tool 'screensaver.add_album' source is restricted for principal {}",
                                principal.as_str()
                            ),
                        ));
                    }
                    let label = args
                        .get("label")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("screensaver.add_album requires label"))?;
                    let url_or_token = args
                        .get("url_or_token")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("screensaver.add_album requires url_or_token"))?;
                    let kind = args.get("kind").and_then(Value::as_str);
                    let album = c
                        .screensaver
                        .add_album(label, url_or_token, kind)
                        .map_err(|e| tool_err(e.to_string()))?;
                    Ok(json!({
                        "added": true,
                        "album": album,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "label": { "type": "string", "description": "Friendly album name." },
                "url_or_token": { "type": "string", "description": "iCloud Shared Album link/token, Google Photos Shared Album link (https://photos.app.goo.gl/... or https://photos.google.com/share/...), local folder path, or HTTP plugin URL." },
                "kind": { "type": "string", "enum": ["icloud_shared_album", "google_photos_shared_album", "local_folder", "http_plugin", "auto"], "description": "Optional provider kind (omit or pass 'auto' to auto-detect from url_or_token)." }
            },
            "required": ["label", "url_or_token"]
        })));
    }

    // 49. screensaver.remove_album
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "screensaver.remove_album",
            "Remove a screensaver album and purge its cached photos.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let album_id = args
                        .get("album_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("screensaver.remove_album requires album_id"))?;
                    let removed = c
                        .screensaver
                        .remove_album(album_id)
                        .map_err(|e| tool_err(e.to_string()))?;
                    let s = c.settings.get();
                    Ok(json!({
                        "removed": removed,
                        "album_id": album_id,
                        "status": c.screensaver.status_json(&s),
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "album_id": { "type": "string", "description": "Album ID to remove." }
            },
            "required": ["album_id"]
        })));
    }

    // 50. screensaver.sync_now
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "screensaver.sync_now",
            "Sync one screensaver album or all enabled albums now, pruning any revoked photos.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let album_id = args
                        .get("album_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if let Some(id) = album_id {
                        let album = c
                            .screensaver
                            .sync_album(id)
                            .await
                            .map_err(|e| tool_err(e.to_string()))?;
                        Ok(json!({ "synced": [album] }))
                    } else {
                        let albums = c
                            .screensaver
                            .sync_all()
                            .await
                            .map_err(|e| tool_err(e.to_string()))?;
                        Ok(json!({ "synced": albums }))
                    }
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "album_id": { "type": "string", "description": "Optional album ID to sync (omit to sync all enabled albums)." }
            }
        })));
    }

    // 51. photos (consolidated FamilyVoice facade for all photo screen saver actions)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "photos",
            "Control the ambient photo screen saver: start/stop, next/prev, pause/resume, hide/undo/restore photos or people, switch album/style, toggle On This Day, or read status.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let action = args
                        .get("action")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let album_arg = args
                        .get("album")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let style_arg = args
                        .get("style")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let slot_arg = args
                        .get("slot")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let person_arg = args
                        .get("person")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let enabled_arg = args.get("enabled").and_then(Value::as_bool);

                    let s = c.settings.get();
                    let portrait = c.orientation_snapshot().active_stance == "portrait";

                    match action.as_str() {
                        "start" => {
                            let mut matched_album: Option<String> = None;
                            let album_id = if let Some(q) = album_arg {
                                if q.eq_ignore_ascii_case("all") {
                                    c.screensaver
                                        .set_selected_albums_with_on_this_day(
                                            Vec::new(),
                                            &s.screensaver_album_mix,
                                            s.screensaver_on_this_day,
                                        )
                                        .map_err(|e| tool_err(e.to_string()))?;
                                    None
                                } else {
                                    let found = c
                                        .screensaver
                                        .resolve_album_fuzzy(q)
                                        .ok_or_else(|| tool_err(format!("no album matching '{q}'")))?;
                                    matched_album = Some(found.label);
                                    Some(found.id)
                                }
                            } else {
                                None
                            };
                            let slide = c
                                .screensaver
                                .start_with_on_this_day(
                                    album_id.as_deref(),
                                    style_arg,
                                    portrait,
                                    &s.screensaver_style,
                                    &s.screensaver_album_mix,
                                    s.screensaver_on_this_day,
                                )
                                .map_err(|e| tool_err(e.to_string()))?;
                            Ok(json!({
                                "ok": true,
                                "action": "start",
                                "started": true,
                                "matched_album": matched_album,
                                "slide": slide,
                                "status": c.screensaver.status_json(&s),
                            }))
                        }
                        "stop" => {
                            c.screensaver.stop();
                            Ok(json!({
                                "ok": true,
                                "action": "stop",
                                "stopped": true,
                                "status": c.screensaver.status_json(&s),
                            }))
                        }
                        "next" => {
                            let slide = c.screensaver.next_slide(portrait, &s.screensaver_style);
                            Ok(json!({
                                "ok": true,
                                "action": "next",
                                "slide": slide,
                            }))
                        }
                        "prev" => {
                            let slide = c.screensaver.prev_slide();
                            Ok(json!({
                                "ok": true,
                                "action": "prev",
                                "slide": slide,
                            }))
                        }
                        "pause" => {
                            let paused = c.screensaver.set_paused(Some(true));
                            Ok(json!({
                                "ok": true,
                                "action": "pause",
                                "paused": paused,
                            }))
                        }
                        "resume" => {
                            let paused = c.screensaver.set_paused(Some(false));
                            Ok(json!({
                                "ok": true,
                                "action": "resume",
                                "paused": paused,
                            }))
                        }
                        "hide" => {
                            if let Some(person) = person_arg {
                                let (hidden_person, slide) = c
                                    .screensaver
                                    .hide_person(
                                        person,
                                        portrait,
                                        &s.screensaver_style,
                                        &s.screensaver_album_mix,
                                        s.screensaver_on_this_day,
                                    )
                                    .map_err(|e| tool_err(e.to_string()))?;
                                Ok(json!({
                                    "ok": true,
                                    "action": "hide",
                                    "hidden_person": hidden_person,
                                    "hidden_people": c.screensaver.hidden_people_list(),
                                    "slide": slide,
                                }))
                            } else {
                                let slot = slot_arg.unwrap_or("primary");
                                let (hidden_guids, slide) = c
                                    .screensaver
                                    .hide_current_slot_with_on_this_day(
                                        slot,
                                        portrait,
                                        &s.screensaver_style,
                                        &s.screensaver_album_mix,
                                        s.screensaver_on_this_day,
                                    )
                                    .map_err(|e| tool_err(e.to_string()))?;
                                Ok(json!({
                                    "ok": true,
                                    "action": "hide",
                                    "hidden_guids": hidden_guids,
                                    "hidden_count": c.screensaver.hidden_count(),
                                    "slide": slide,
                                }))
                            }
                        }
                        "unhide_last" => {
                            if let Some(person) = person_arg {
                                let restored = c
                                    .screensaver
                                    .unhide_person(
                                        person,
                                        &s.screensaver_album_mix,
                                        s.screensaver_on_this_day,
                                    )
                                    .map_err(|e| tool_err(e.to_string()))?;
                                Ok(json!({
                                    "ok": true,
                                    "action": "unhide_last",
                                    "restored_person": person,
                                    "restored": restored,
                                    "hidden_people": c.screensaver.hidden_people_list(),
                                }))
                            } else {
                                let (restored_guids, slide) = c
                                    .screensaver
                                    .unhide_last_with_on_this_day(
                                        portrait,
                                        &s.screensaver_style,
                                        &s.screensaver_album_mix,
                                        s.screensaver_on_this_day,
                                    )
                                    .map_err(|e| tool_err(e.to_string()))?;
                                Ok(json!({
                                    "ok": true,
                                    "action": "unhide_last",
                                    "restored_guids": restored_guids,
                                    "hidden_count": c.screensaver.hidden_count(),
                                    "slide": slide,
                                }))
                            }
                        }
                        "restore_hidden" => {
                            let restored_count = c
                                .screensaver
                                .restore_all_hidden_with_on_this_day(
                                    &s.screensaver_album_mix,
                                    s.screensaver_on_this_day,
                                )
                                .map_err(|e| tool_err(e.to_string()))?;
                            let was_active = c.screensaver.status_json(&s)["active"].as_bool() == Some(true);
                            let slide = if was_active {
                                c.screensaver.next_slide(portrait, &s.screensaver_style)
                            } else {
                                None
                            };
                            Ok(json!({
                                "ok": true,
                                "action": "restore_hidden",
                                "restored_count": restored_count,
                                "hidden_count": c.screensaver.hidden_count(),
                                "slide": slide,
                            }))
                        }
                        "set_style" => {
                            let style = style_arg
                                .ok_or_else(|| tool_err("photos set_style requires 'style' (memories, diptych, or classic)"))?
                                .to_ascii_lowercase();
                            let updated = c
                                .settings
                                .patch(SettingsPatch {
                                    screensaver_style: Some(style),
                                    ..Default::default()
                                })
                                .map_err(tool_err)?;
                            let was_active = c.screensaver.status_json(&updated)["active"].as_bool() == Some(true);
                            if was_active {
                                let _ = c.screensaver.start_with_on_this_day(
                                    None,
                                    Some(&updated.screensaver_style),
                                    portrait,
                                    &updated.screensaver_style,
                                    &updated.screensaver_album_mix,
                                    updated.screensaver_on_this_day,
                                );
                            }
                            Ok(json!({
                                "ok": true,
                                "action": "set_style",
                                "style": updated.screensaver_style,
                                "status": c.screensaver.status_json(&updated),
                            }))
                        }
                        "on_this_day" => {
                            let next_val = enabled_arg.unwrap_or(!s.screensaver_on_this_day);
                            let updated = c
                                .settings
                                .patch(SettingsPatch {
                                    screensaver_on_this_day: Some(next_val),
                                    ..Default::default()
                                })
                                .map_err(tool_err)?;
                            c.screensaver
                                .rebuild_scheduler_with_on_this_day(
                                    &updated.screensaver_album_mix,
                                    updated.screensaver_on_this_day,
                                )
                                .map_err(|e| tool_err(e.to_string()))?;
                            Ok(json!({
                                "ok": true,
                                "action": "on_this_day",
                                "enabled": updated.screensaver_on_this_day,
                                "status": c.screensaver.status_json(&updated),
                            }))
                        }
                        "status" => Ok(json!({
                            "ok": true,
                            "action": "status",
                            "status": c.screensaver.status_json(&s),
                        })),
                        other => Err(tool_err(format!("unknown photos action '{other}'"))),
                    }
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["start", "stop", "next", "prev", "pause", "resume", "hide", "unhide_last", "restore_hidden", "set_style", "on_this_day", "status"],
                    "description": "Photo screen saver action."
                },
                "album": {
                    "type": "string",
                    "description": "Optional album name (fuzzy matched) or 'all'."
                },
                "style": {
                    "type": "string",
                    "enum": ["memories", "diptych", "classic"],
                    "description": "Optional display style."
                },
                "slot": {
                    "type": "string",
                    "enum": ["left", "right", "both"],
                    "description": "For hide on a 2-photo diptych."
                },
                "enabled": {
                    "type": "boolean",
                    "description": "For on_this_day toggle."
                },
                "person": {
                    "type": "string",
                    "description": "Optional person name for hide when provider supplies people metadata."
                }
            },
            "required": ["action"]
        })));
    }

}
