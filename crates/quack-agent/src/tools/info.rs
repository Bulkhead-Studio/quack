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

use crate::state::{SettingsPatch, normalize_lang_tag};

const LOCAL_WEATHER_ALIASES: &[&str] = &[
    "auto",
    "home",
    "here",
    "local",
    "outside",
    "outdoors",
    "current",
    "current location",
    "my location",
    "my city",
    "nearby",
    "now",
    "default",
    "בחוץ",
    "כאן",
    "פה",
    "בבית",
    "הבית",
    "מקומי",
    "здесь",
    "дома",
    "на улице",
    "снаружи",
    "kitchen",
    "office",
    "living room",
    "bedroom",
    "bathroom",
    "dining room",
    "hallway",
    "nursery",
    "garage",
    "basement",
    "attic",
    "balcony",
    "patio",
    "yard",
    "garden",
];

/// Normalizes a `weather.get` / `weather.show` `location` argument: returns `None` when empty,
/// matching the unit's room label (e.g. `"Kitchen"` -> Kitchener, ON), or naming a local/outside
/// alias so Home weather is queried instead of geocoding a place word.
pub(super) fn normalize_weather_query_location(raw: Option<&str>, device_room: Option<&str>) -> Option<String> {
    let trimmed = raw.map(str::trim).filter(|s| !s.is_empty())?;
    let lower = trimmed.to_ascii_lowercase();
    if let Some(room) = device_room.map(str::trim).filter(|s| !s.is_empty())
        && lower == room.to_ascii_lowercase()
    {
        return None;
    }
    if LOCAL_WEATHER_ALIASES
        .iter()
        .any(|alias| lower == *alias || trimmed == *alias)
    {
        return None;
    }
    Some(trimmed.to_string())
}

async fn read_or_refresh_home_weather(
    weather: &crate::weather::WeatherService,
) -> Option<crate::weather::WeatherSnapshot> {
    if let Some(snap) = weather.snapshot() {
        return Some(snap);
    }
    weather.refresh().await.ok()
}

pub(super) fn register(tools: &mut BTreeMap<String, Arc<dyn Tool>>, ctx: &Arc<RuntimeContext>) {
    let mut add = |tool: SchemaFunctionTool| {
        tools.insert(tool.name().to_string(), Arc::new(tool));
    };

    // weather.get
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "weather.get",
            "Read Home weather or fetch live weather for any world city/place, optionally opening the Weather screen.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let open = args.get("open").and_then(Value::as_bool).unwrap_or(false);
                    let location = normalize_weather_query_location(
                        args.get("location").and_then(Value::as_str),
                        c.room.as_deref(),
                    );

                    if let Some(loc) = location {
                        let unit_pref = c.settings.get().weather_fahrenheit;
                        let home = c.weather.home_coordinates();
                        let (place, snap) =
                            crate::weather::fetch_weather_for_place(&loc, unit_pref, home)
                                .await
                                .map_err(tool_err)?;
                        if open {
                            c.weather.set_presented_snapshot(Some(snap.clone()));
                            c.settings.set_active_app("weather").map_err(tool_err)?;
                        }
                        let mut out = json!({
                            "available": true,
                            "location": place.display_name,
                            "is_home": false,
                            "weather": snap,
                        });
                        if open && let Some(obj) = out.as_object_mut() {
                            obj.insert("opened".into(), json!(true));
                        }
                        return Ok(out);
                    }

                    c.weather.clear_presented_snapshot();
                    match read_or_refresh_home_weather(&c.weather).await {
                        Some(snap) => {
                            if open {
                                c.settings.set_active_app("weather").map_err(tool_err)?;
                            }
                            let mut val = serde_json::to_value(&snap)
                                .map_err(|e| tool_err(e.to_string()))?;
                            if let Some(obj) = val.as_object_mut() {
                                obj.insert("available".into(), json!(true));
                                obj.insert("is_home".into(), json!(true));
                                if open {
                                    obj.insert("opened".into(), json!(true));
                                }
                            }
                            Ok(val)
                        }
                        None => Ok(json!({ "available": false })),
                    }
                }
            },
        )
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "location": {
                    "type": "string",
                    "description": "Optional city or place name anywhere in the world; omit for Home weather."
                },
                "open": {
                    "type": "boolean",
                    "description": "When true and weather is available, also open the Weather screen."
                }
            }
        })));
    }

    // weather.show
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "weather.show",
            "Open the Weather screen for Home or any world city/place and return current weather conditions and forecast.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let location = normalize_weather_query_location(
                        args.get("location").and_then(Value::as_str),
                        c.room.as_deref(),
                    );

                    if let Some(loc) = location {
                        let unit_pref = c.settings.get().weather_fahrenheit;
                        let home = c.weather.home_coordinates();
                        let (place, snap) =
                            crate::weather::fetch_weather_for_place(&loc, unit_pref, home)
                                .await
                                .map_err(tool_err)?;
                        c.weather.set_presented_snapshot(Some(snap.clone()));
                        c.settings.set_active_app("weather").map_err(tool_err)?;
                        return Ok(json!({
                            "available": true,
                            "opened": true,
                            "is_home": false,
                            "location": place.display_name,
                            "weather": snap,
                        }));
                    }

                    c.weather.clear_presented_snapshot();
                    c.settings.set_active_app("weather").map_err(tool_err)?;
                    match read_or_refresh_home_weather(&c.weather).await {
                        Some(snap) => {
                            let mut val = serde_json::to_value(&snap)
                                .map_err(|e| tool_err(e.to_string()))?;
                            if let Some(obj) = val.as_object_mut() {
                                obj.insert("available".into(), json!(true));
                                obj.insert("opened".into(), json!(true));
                                obj.insert("is_home".into(), json!(true));
                            }
                            Ok(val)
                        }
                        None => Ok(json!({ "available": false, "opened": true })),
                    }
                }
            },
        )
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "location": {
                    "type": "string",
                    "description": "Optional city or place name anywhere in the world; omit for Home weather."
                }
            }
        })));
    }

    // weather.set_location
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "weather.set_location",
            "Persistently pin the Home weather location to a city/place, or reset to automatic location ('auto').",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let loc = args
                        .get("location")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("weather.set_location requires a non-empty 'location'"))?;

                    let lower = loc.to_ascii_lowercase();
                    if matches!(lower.as_str(), "auto" | "reset" | "default") {
                        c.settings
                            .patch(SettingsPatch {
                                weather_location_clear: Some(true),
                                ..Default::default()
                            })
                            .map_err(tool_err)?;
                        c.weather.set_home_override(None);
                        c.weather.clear_presented_snapshot();
                        let _ = c.weather.refresh().await;
                        let snap = c.weather.snapshot();
                        let snap_loc = snap.as_ref().map(|s| s.location.clone());
                        return Ok(json!({
                            "mode": "auto",
                            "location": snap_loc,
                            "weather": snap,
                        }));
                    }

                    let home = c.weather.home_coordinates();
                    let (place, snap) = crate::weather::fetch_weather_for_place(loc, None, home)
                        .await
                        .map_err(tool_err)?;
                    let use_f = snap.unit == "°F";
                    c.settings
                        .patch(SettingsPatch {
                            weather_location_name: Some(place.display_name.clone()),
                            weather_latitude: Some(place.latitude),
                            weather_longitude: Some(place.longitude),
                            weather_fahrenheit: Some(use_f),
                            ..Default::default()
                        })
                        .map_err(tool_err)?;
                    c.weather.set_home_override(Some(
                        crate::weather::DiscoveredLocation {
                            latitude: place.latitude,
                            longitude: place.longitude,
                            location_name: place.display_name.clone(),
                            fahrenheit: use_f,
                        },
                    ));
                    c.weather.set_snapshot(snap.clone());
                    c.weather.clear_presented_snapshot();
                    c.settings.set_active_app("weather").map_err(tool_err)?;
                    Ok(json!({
                        "mode": "pinned",
                        "location": place.display_name,
                        "latitude": place.latitude,
                        "longitude": place.longitude,
                        "weather": snap,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "location": {
                    "type": "string",
                    "description": "City or place name to pin as Home weather, or 'auto'/'reset'/'default' to restore automatic location."
                }
            },
            "required": ["location"]
        })));
    }

    // events.recent (hidden from FamilyVoice)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "events.recent",
            "Read recent published events, active ambient moment, and daily trigger history.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    serde_json::to_value(c.events.snapshot())
                        .map_err(|e| tool_err(e.to_string()))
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

    // events.moment_action (hidden from FamilyVoice)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "events.moment_action",
            "Engage or dismiss the active ambient moment, or reset daily ambient moment history.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let action = args
                        .get("action")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .map(str::to_ascii_lowercase)
                        .ok_or_else(|| tool_err("events.moment_action requires action"))?;
                    match action.as_str() {
                        "engage" => {
                            let moment = c.events.engage_moment();
                            Ok(json!({
                                "ok": true,
                                "action": "engage",
                                "engaged": moment.is_some(),
                                "active_moment": moment,
                            }))
                        }
                        "dismiss" => {
                            let dismissed = c.events.dismiss_moment();
                            Ok(json!({
                                "ok": true,
                                "action": "dismiss",
                                "dismissed": dismissed,
                            }))
                        }
                        "reset_daily" => {
                            c.events.reset_daily_history();
                            Ok(json!({
                                "ok": true,
                                "action": "reset_daily",
                            }))
                        }
                        other => Err(tool_err(format!("unknown events.moment_action '{other}'"))),
                    }
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["engage", "dismiss", "reset_daily"],
                    "description": "Ambient moment action."
                }
            },
            "required": ["action"]
        })));
    }

    // web.search (Gemini Google Search grounding)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "web.search",
            "Search the web for current facts, news, scores, or live world knowledge.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let query = args
                        .get("query")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("web.search requires query"))?;
                    let lang = args
                        .get("lang")
                        .and_then(Value::as_str)
                        .map(normalize_lang_tag)
                        .filter(|s| !s.is_empty());
                    let res = c
                        .web_search
                        .search(query, lang.as_deref())
                        .await
                        .map_err(|message| AdkError::new(
                            ErrorComponent::Tool,
                            ErrorCategory::Unavailable,
                            if message == crate::web_search::SEARCH_DEPLETED {
                                "quack.tool.web_search_depleted"
                            } else {
                                "quack.tool.web_search_provider"
                            },
                            message,
                        ))?;
                    Ok(json!({
                        "status": "ok",
                        "query": res.query,
                        "answer": res.answer,
                        "sources": res.sources,
                        "model": res.model,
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
                    "description": "Search query."
                },
                "lang": {
                    "type": "string",
                    "description": "Optional ISO-639-1 language tag."
                }
            },
            "required": ["query"]
        })));
    }

}
