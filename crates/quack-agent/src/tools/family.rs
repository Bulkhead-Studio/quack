// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

use std::collections::BTreeMap;
use std::sync::Arc;

use adk_core::Tool;
use adk_tool::FunctionTool;
use serde_json::{Value, json};

use super::context::RuntimeContext;
use super::schema::{FunctionToolSchemaExt, SchemaFunctionTool, tool_err};
use chrono::{Local, Utc};

use crate::family_link::{FamilyEventInput, FamilyEventKind, LinkScope, PeerCapabilitiesPatch};

pub(super) fn register(tools: &mut BTreeMap<String, Arc<dyn Tool>>, ctx: &Arc<RuntimeContext>) {
    let mut add = |tool: SchemaFunctionTool| {
        tools.insert(tool.name().to_string(), Arc::new(tool));
    };

    // 30. calendar.next (optional read-only private iCal next-event Clock glance)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "calendar.next",
            "Read the next upcoming event from the optional private read-only iCal feed (returns null when unlinked).",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let linked = c.calendar.is_linked();
                    let event = c.calendar.refresh_and_next(Utc::now()).await;
                    Ok(json!({
                        "linked": linked,
                        "event": event,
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


    // 52. family.events_list
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "family.events_list",
            "List stored family events, birthdays, anniversaries, and upcoming countdowns.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let window_days = args
                        .get("window_days")
                        .and_then(Value::as_u64)
                        .unwrap_or(30)
                        .clamp(1, 366) as u32;
                    let today = Local::now().date_naive();
                    let events = c.family_link.list_events();
                    let upcoming = c.family_link.upcoming_events(today, window_days);
                    Ok(json!({
                        "events": events,
                        "upcoming": upcoming,
                        "window_days": window_days,
                    }))
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "window_days": { "type": "integer", "description": "Upcoming countdown window in days (1..=366, default 30)." }
            }
        })));
    }

    // 53. family.event_add
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "family.event_add",
            "Add or update a household birthday, anniversary, holiday, or family milestone.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let title = args
                        .get("title")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("family.event_add requires title"))?
                        .to_string();
                    let kind_raw = args
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("event");
                    let kind = FamilyEventKind::parse(kind_raw)
                        .ok_or_else(|| tool_err(format!("invalid event kind '{kind_raw}'")))?;
                    let month = args
                        .get("month")
                        .and_then(Value::as_u64)
                        .and_then(|v| u8::try_from(v).ok())
                        .ok_or_else(|| tool_err("family.event_add requires month (1..=12)"))?;
                    let day = args
                        .get("day")
                        .and_then(Value::as_u64)
                        .and_then(|v| u8::try_from(v).ok())
                        .ok_or_else(|| tool_err("family.event_add requires day (1..=31)"))?;
                    let year = args
                        .get("year")
                        .and_then(Value::as_i64)
                        .and_then(|v| i32::try_from(v).ok());
                    let recurring_yearly = args.get("recurring_yearly").and_then(Value::as_bool);
                    let person = args.get("person").and_then(Value::as_str).map(String::from);
                    let share_with_linked = args.get("share_with_linked").and_then(Value::as_bool);
                    let id = args.get("id").and_then(Value::as_str).map(String::from);

                    let event = c
                        .family_link
                        .add_or_update_event(FamilyEventInput {
                            id,
                            title,
                            kind,
                            month,
                            day,
                            year,
                            recurring_yearly,
                            person,
                            share_with_linked,
                        })
                        .map_err(tool_err)?;
                    Ok(json!({ "ok": true, "event": event }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Optional existing event ID to update." },
                "title": { "type": "string", "description": "Event title (e.g. 'Alex Birthday')." },
                "kind": { "type": "string", "enum": ["birthday", "anniversary", "holiday", "milestone", "event"], "description": "Event category." },
                "month": { "type": "integer", "description": "Month (1..=12)." },
                "day": { "type": "integer", "description": "Day of month (1..=31)." },
                "year": { "type": "integer", "description": "Optional origin year for age/anniversary calculation." },
                "recurring_yearly": { "type": "boolean", "description": "Repeat every year (default true)." },
                "person": { "type": "string", "description": "Optional person name." },
                "share_with_linked": { "type": "boolean", "description": "Share with linked units (default false)." }
            },
            "required": ["title", "kind", "month", "day"]
        })));
    }

    // 54. family.event_remove
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "family.event_remove",
            "Remove a stored family event by ID.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let id = args
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("family.event_remove requires id"))?;
                    let removed = c.family_link.remove_event(id).map_err(tool_err)?;
                    Ok(json!({ "ok": true, "removed": removed, "id": id }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Event ID to remove." }
            },
            "required": ["id"]
        })));
    }

    // 55. family.notes_list
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "family.notes_list",
            "List active (non-dismissed, non-expired) family notes.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let now_unix = Utc::now().timestamp().max(0) as u64;
                    let notes = c.family_link.list_notes(now_unix);
                    Ok(json!({ "notes": notes }))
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

    // 56. family.note_dismiss
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "family.note_dismiss",
            "Dismiss an active family note by ID.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let id = args
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("family.note_dismiss requires id"))?;
                    let dismissed = c.family_link.dismiss_note(id).map_err(tool_err)?;
                    Ok(json!({ "ok": true, "dismissed": dismissed, "id": id }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Note ID to dismiss." }
            },
            "required": ["id"]
        })));
    }

    // 57. family.note_send
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "family.note_send",
            "Send a short calm note (<= 140 chars) to a linked unit.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let peer_id = args
                        .get("peer_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("family.note_send requires peer_id"))?
                        .to_string();
                    let text = args
                        .get("text")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("family.note_send requires text"))?
                        .to_string();
                    let from_name = args.get("from_name").and_then(Value::as_str).map(String::from);
                    let ttl_hours = args.get("ttl_hours").and_then(Value::as_u64);
                    let note = c
                        .family_link
                        .send_note_to_peer(&peer_id, &text, from_name.as_deref(), ttl_hours)
                        .await
                        .map_err(tool_err)?;
                    Ok(json!({ "ok": true, "note": note }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "peer_id": { "type": "string", "description": "Linked peer ID or exact unit name." },
                "text": { "type": "string", "description": "Calm note text (up to 140 characters)." },
                "from_name": { "type": "string", "description": "Optional sender label." },
                "ttl_hours": { "type": "integer", "description": "Note lifetime in hours (1..=72, default 24)." }
            },
            "required": ["peer_id", "text"]
        })));
    }

    // 58. link.list
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "link.list",
            "List this unit's identity, redacted linked units, and shared photo album slugs.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    Ok(json!({
                        "unit_id": c.family_link.unit_id(),
                        "unit_name": c.family_link.unit_name(),
                        "peers": c.family_link.list_peers_redacted(),
                        "shared_photo_albums": c.family_link.shared_photo_albums(),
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

    // 59. link.create_invite
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "link.create_invite",
            "Mint a single-use 128-bit invite code to link another Quack unit.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let scope_raw = args
                        .get("scope")
                        .and_then(Value::as_str)
                        .unwrap_or("family_home");
                    let scope = LinkScope::parse(scope_raw)
                        .ok_or_else(|| tool_err(format!("invalid link scope '{scope_raw}'")))?;
                    let ttl_secs = args.get("ttl_secs").and_then(Value::as_u64);
                    let base_url = args.get("base_url").and_then(Value::as_str);
                    let invite = c
                        .family_link
                        .create_invite(scope, ttl_secs, base_url)
                        .map_err(tool_err)?;
                    Ok(json!({ "ok": true, "invite": invite }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "scope": { "type": "string", "enum": ["same_home", "family_home"], "description": "Trust scope for the linked peer." },
                "ttl_secs": { "type": "integer", "description": "Invite validity in seconds (default 300, max 3600)." },
                "base_url": { "type": "string", "description": "Optional base URL of this unit for constructing invite_url." }
            },
            "required": ["scope"]
        })));
    }

    // 60. link.join
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "link.join",
            "Join a remote Quack unit using its URL and single-use invite code.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let peer_url = args
                        .get("peer_url")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("link.join requires peer_url"))?
                        .to_string();
                    let invite_code = args
                        .get("invite_code")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("link.join requires invite_code"))?
                        .to_string();
                    let self_url = args.get("self_url").and_then(Value::as_str).map(String::from);
                    let label = args.get("label").and_then(Value::as_str).map(String::from);
                    let scope = match args.get("scope").and_then(Value::as_str) {
                        Some(raw) => Some(
                            LinkScope::parse(raw)
                                .ok_or_else(|| tool_err(format!("invalid scope '{raw}'")))?,
                        ),
                        None => None,
                    };
                    let peer = c
                        .family_link
                        .join_peer(
                            &peer_url,
                            &invite_code,
                            self_url.as_deref(),
                            label.as_deref(),
                            scope,
                        )
                        .await
                        .map_err(tool_err)?;
                    Ok(json!({ "ok": true, "peer": peer }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "peer_url": { "type": "string", "description": "Remote unit base URL (https:// required for family_home)." },
                "invite_code": { "type": "string", "description": "Single-use invite code from the remote unit." },
                "self_url": { "type": "string", "description": "Optional reachable base URL for this unit." },
                "label": { "type": "string", "description": "Optional friendly display name override." },
                "scope": { "type": "string", "enum": ["same_home", "family_home"], "description": "Optional expected trust scope." }
            },
            "required": ["peer_url", "invite_code"]
        })));
    }

    // 61. link.update
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "link.update",
            "Update sharing permissions for an existing linked unit.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let peer_id = args
                        .get("peer_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("link.update requires peer_id"))?;
                    let patch = PeerCapabilitiesPatch {
                        share_events: args.get("share_events").and_then(Value::as_bool),
                        share_photos: args.get("share_photos").and_then(Value::as_bool),
                        share_notes: args.get("share_notes").and_then(Value::as_bool),
                        sync_focus: args.get("sync_focus").and_then(Value::as_bool),
                        sync_media: args.get("sync_media").and_then(Value::as_bool),
                    };
                    let peer = c.family_link.update_peer(peer_id, patch).map_err(tool_err)?;
                    Ok(json!({ "ok": true, "peer": peer }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "peer_id": { "type": "string", "description": "Linked peer ID." },
                "share_events": { "type": "boolean", "description": "Share opted-in events." },
                "share_photos": { "type": "boolean", "description": "Share opted-in photo albums." },
                "share_notes": { "type": "boolean", "description": "Allow short family notes." },
                "sync_focus": { "type": "boolean", "description": "Sync Focus mode (same_home only)." },
                "sync_media": { "type": "boolean", "description": "Allow music handoff transfers (same_home only)." }
            },
            "required": ["peer_id"]
        })));
    }

    // 62. link.sync
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "link.sync",
            "Sync events, opted-in shared photos, and Focus state from one or all linked units.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let peer_id = args
                        .get("peer_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if let Some(id) = peer_id {
                        let report = c
                            .family_link
                            .sync_peer(id, &c.screensaver)
                            .await
                            .map_err(tool_err)?;
                        Ok(json!({ "ok": true, "reports": [report] }))
                    } else {
                        let reports = c.family_link.sync_all_peers(&c.screensaver).await;
                        Ok(json!({ "ok": true, "reports": reports }))
                    }
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "peer_id": { "type": "string", "description": "Optional linked peer ID (omit to sync all linked units)." }
            }
        })));
    }

    // 63. link.unlink
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "link.unlink",
            "Unlink a peer unit, revoking its credentials and purging its synced events, notes, and photos.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let peer_id = args
                        .get("peer_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("link.unlink requires peer_id"))?;
                    let removed = c
                        .family_link
                        .unlink_peer(peer_id, Some(&c.screensaver))
                        .map_err(tool_err)?;
                    Ok(json!({ "ok": true, "removed": removed, "peer_id": peer_id }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "peer_id": { "type": "string", "description": "Linked peer ID to unlink." }
            },
            "required": ["peer_id"]
        })));
    }

    // 64. link.set_shared_albums
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "link.set_shared_albums",
            "Choose which local companion photo album slugs are shared with linked units.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let slugs = serde_json::from_value::<Vec<String>>(
                        args.get("album_slugs")
                            .cloned()
                            .unwrap_or_else(|| json!([])),
                    )
                    .map_err(|_| tool_err("album_slugs must be an array of strings"))?;
                    let updated = c
                        .family_link
                        .set_shared_photo_albums(slugs)
                        .map_err(tool_err)?;
                    Ok(json!({ "ok": true, "shared_photo_albums": updated }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "album_slugs": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Companion album slugs to share with linked units."
                }
            },
            "required": ["album_slugs"]
        })));
    }

    // 65. family (consolidated FamilyVoice facade for birthdays, milestones, linked units & notes)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "family",
            "Check upcoming birthdays and family events, add a birthday, send or dismiss a family note, or check linked units status.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let action = args
                        .get("action")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let today = Local::now().date_naive();
                    let now_unix = Utc::now().timestamp().max(0) as u64;

                    match action.as_str() {
                        "upcoming" => {
                            let window_days = args
                                .get("window_days")
                                .and_then(Value::as_u64)
                                .unwrap_or(30)
                                .clamp(1, 366) as u32;
                            let upcoming = c.family_link.upcoming_events(today, window_days);
                            Ok(json!({
                                "ok": true,
                                "action": "upcoming",
                                "window_days": window_days,
                                "events": upcoming,
                            }))
                        }
                        "today" => {
                            let upcoming = c.family_link.upcoming_events(today, 0);
                            let notes = c.family_link.list_notes(now_unix);
                            Ok(json!({
                                "ok": true,
                                "action": "today",
                                "events": upcoming,
                                "notes": notes,
                            }))
                        }
                        "add_birthday" => {
                            let person = args
                                .get("person")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(String::from);
                            let title = args
                                .get("title")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(String::from)
                                .or_else(|| person.as_ref().map(|p| format!("{p}'s Birthday")))
                                .ok_or_else(|| {
                                    tool_err("family add_birthday requires person or title")
                                })?;
                            let month = args
                                .get("month")
                                .and_then(Value::as_u64)
                                .and_then(|v| u8::try_from(v).ok())
                                .ok_or_else(|| tool_err("family add_birthday requires month (1..=12)"))?;
                            let day = args
                                .get("day")
                                .and_then(Value::as_u64)
                                .and_then(|v| u8::try_from(v).ok())
                                .ok_or_else(|| tool_err("family add_birthday requires day (1..=31)"))?;
                            let year = args
                                .get("year")
                                .and_then(Value::as_i64)
                                .and_then(|v| i32::try_from(v).ok());
                            let share_with_linked =
                                args.get("share_with_linked").and_then(Value::as_bool);
                            let event = c
                                .family_link
                                .add_or_update_event(FamilyEventInput {
                                    id: None,
                                    title,
                                    kind: FamilyEventKind::Birthday,
                                    month,
                                    day,
                                    year,
                                    recurring_yearly: Some(true),
                                    person,
                                    share_with_linked,
                                })
                                .map_err(tool_err)?;
                            Ok(json!({
                                "ok": true,
                                "action": "add_birthday",
                                "event": event,
                            }))
                        }
                        "send_note" => {
                            let text = args
                                .get("text")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .ok_or_else(|| tool_err("family send_note requires text"))?
                                .to_string();
                            let peer_arg = args
                                .get("peer")
                                .or_else(|| args.get("peer_id"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(String::from);
                            let target_peer = match peer_arg {
                                Some(p) => p,
                                None => {
                                    let peers: Vec<_> = c
                                        .family_link
                                        .list_peers_redacted()
                                        .into_iter()
                                        .filter(|p| p.capabilities.share_notes)
                                        .collect();
                                    if peers.len() == 1 {
                                        peers[0].id.clone()
                                    } else {
                                        return Err(tool_err(
                                            "family send_note requires peer when zero or multiple units are linked",
                                        ));
                                    }
                                }
                            };
                            let note = c
                                .family_link
                                .send_note_to_peer(&target_peer, &text, None, None)
                                .await
                                .map_err(tool_err)?;
                            Ok(json!({
                                "ok": true,
                                "action": "send_note",
                                "note": note,
                            }))
                        }
                        "dismiss_note" => {
                            let target_id = match args
                                .get("note_id")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                Some(id) => id.to_string(),
                                None => c
                                    .family_link
                                    .list_notes(now_unix)
                                    .into_iter()
                                    .next()
                                    .map(|n| n.id)
                                    .ok_or_else(|| tool_err("no active family note to dismiss"))?,
                            };
                            let dismissed =
                                c.family_link.dismiss_note(&target_id).map_err(tool_err)?;
                            Ok(json!({
                                "ok": true,
                                "action": "dismiss_note",
                                "dismissed": dismissed,
                                "note_id": target_id,
                            }))
                        }
                        "status" => {
                            let peers = c.family_link.list_peers_redacted();
                            let notes = c.family_link.list_notes(now_unix);
                            let upcoming = c.family_link.upcoming_events(today, 14);
                            Ok(json!({
                                "ok": true,
                                "action": "status",
                                "unit_name": c.family_link.unit_name(),
                                "linked_units_count": peers.len(),
                                "peers": peers,
                                "active_notes": notes,
                                "upcoming_14d": upcoming,
                            }))
                        }
                        other => Err(tool_err(format!("unknown family action '{other}'"))),
                    }
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["upcoming", "today", "add_birthday", "send_note", "dismiss_note", "status"],
                    "description": "Family action."
                },
                "window_days": { "type": "integer", "description": "For upcoming: lookahead days (default 30)." },
                "person": { "type": "string", "description": "For add_birthday: person's name." },
                "title": { "type": "string", "description": "Optional event title override." },
                "month": { "type": "integer", "description": "For add_birthday: month (1..=12)." },
                "day": { "type": "integer", "description": "For add_birthday: day (1..=31)." },
                "year": { "type": "integer", "description": "For add_birthday: optional birth year." },
                "share_with_linked": { "type": "boolean", "description": "Share with linked units." },
                "peer": { "type": "string", "description": "For send_note: linked unit name or ID." },
                "text": { "type": "string", "description": "For send_note: calm note text (<= 140 chars)." },
                "note_id": { "type": "string", "description": "For dismiss_note: optional note ID (defaults to latest active note)." }
            },
            "required": ["action"]
        })));
    }

}
