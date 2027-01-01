// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Home Assistant entity/scene projection and device control sheet builders.

use super::*;

/// Keep the default Home grid to two 16-device pages. Room and activity filters see all devices.
pub(super) const HOME_FAVORITES_LIMIT: usize = 32;
const BENTO_SWITCHES: &str = "__bento_switches__";

pub(super) enum SceneCommand {
    Activate(String),
    Undo(String),
}

pub(super) async fn apply_scene_command(runtime: &QuackRuntime, command: SceneCommand) {
    let args = match command {
        SceneCommand::Activate(target) => json!({"scene_id": target}),
        SceneCommand::Undo(receipt) => {
            let selection = runtime.ctx.scene_selection();
            let Some(target) = selection.undo_target(&receipt) else { return };
            json!({"scene_id": target, "undo_receipt": receipt})
        }
    };
    let _ = runtime.invoke(CallerPrincipal::TouchUi, "home.scene", args).await;
}

pub(super) struct HomeProjectionData {
    pub(super) guest_available: bool,
    pub(super) rooms: Vec<String>,
    pub(super) tiles: Vec<HomeTileView>,
    pub(super) scenes: Vec<HomeSceneView>,
    scene_receipt: String,
    pub(super) active_sheet: Option<HomeControlSheetView>,
}

fn entity_has_control_sheet(ent: &quack_agent::state::HomeEntity) -> bool {
    let attrs = &ent.attributes;
    if attrs.get("controllable").and_then(Value::as_bool) == Some(false)
        || attrs.get("read_only").and_then(Value::as_bool) == Some(true)
    {
        return false;
    }
    match ent.domain.as_str() {
        "climate" | "cover" => true,
        "light" => {
            let modes = string_array_attr(attrs, "supported_color_modes");
            let binary_only = !modes.is_empty()
                && modes.iter().all(|m| m == "onoff")
                && attrs.get("brightness_pct").is_none()
                && attrs.get("brightness").is_none()
                && attrs.get("color_temp_kelvin").is_none()
                && attrs.get("rgb_color").is_none();
            !binary_only
        }
        "fan" => {
            let binary_only = attrs.get("percentage_step").and_then(Value::as_u64) == Some(100)
                && attrs.get("percentage").is_none()
                && string_array_attr(attrs, "preset_modes").is_empty()
                && string_array_attr(attrs, "fan_modes").is_empty()
                && string_array_attr(attrs, "swing_modes").is_empty();
            !binary_only
        }
        _ => false,
    }
}

impl QuackApplianceController {
    pub(super) fn build_home_projection(&self, selected_room: &str) -> HomeProjectionData {
        let ctx = &self.runtime.ctx;
        let active_sheet_id = self.active_home_sheet.lock().unwrap().clone();
        let allow = ctx.safety.lock().unwrap().allowed_ha_entities.clone();
        let entities = ctx.cached_home_entities();
        let mut tiles = Vec::new();
        let mut scenes = Vec::new();
        let selection = ctx.scene_selection();
        let mut rooms = std::collections::BTreeSet::new();
        let mut active_sheet_view: Option<HomeControlSheetView> = None;
        let now = Instant::now();
        let active_errors: HashMap<String, HomeTileError> = {
            let mut errs = self.home_tile_errors.lock().unwrap();
            errs.retain(|_, err| err.expires_at > now);
            errs.clone()
        };
        let recent = if selected_room == "__recent__" {
            let live_recent = ctx.recently_controlled_home_entities();
            let mut stable = self.home_recent_order.lock().unwrap();
            // Keep existing visible slots in place while on `__recent__` so tapping tile #3
            // never reshuffles the VecModel and wipes optimistic state on other tiles.
            stable.retain(|id| live_recent.contains(id));
            for id in &live_recent {
                if !stable.contains(id) {
                    stable.push(id.clone());
                }
            }
            Some(stable.clone())
        } else if selected_room == BENTO_SWITCHES {
            let mut permitted_toggles: Vec<(String, String)> = entities
                .iter()
                .filter(|ent| {
                    matches!(ent.domain.as_str(), "light" | "switch" | "fan")
                        && ent.attributes.get("controllable").and_then(Value::as_bool)
                            != Some(false)
                        && ent.attributes.get("read_only").and_then(Value::as_bool) != Some(true)
                        && (allow.is_empty() || allow.contains(&ent.entity_id))
                })
                .map(|ent| (ent.friendly_name.to_lowercase(), ent.entity_id.clone()))
                .collect();
            let permitted_ids: std::collections::HashSet<&str> =
                permitted_toggles.iter().map(|(_, id)| id.as_str()).collect();
            let mut top3: Vec<String> = ctx
                .recently_controlled_home_entities()
                .into_iter()
                .filter(|id| permitted_ids.contains(id.as_str()))
                .take(3)
                .collect();
            if top3.is_empty() {
                permitted_toggles.sort();
                top3 = permitted_toggles
                    .into_iter()
                    .map(|(_, id)| id)
                    .take(3)
                    .collect();
            }
            let mut stable = self.home_recent_order.lock().unwrap();
            if stable.len() != top3.len() || !top3.iter().all(|id| stable.contains(id)) {
                *stable = top3;
            }
            Some(stable.clone())
        } else {
            self.home_recent_order.lock().unwrap().clear();
            None
        };
        let guest_available = self.presence_config.guest_entity.as_ref().is_some_and(|guest| {
            (allow.is_empty() || allow.contains(guest))
                && entities.iter().any(|entity| entity.entity_id == *guest)
        });
        for ent in entities {
            if !allow.is_empty() && !allow.contains(&ent.entity_id) {
                continue;
            }
            if active_sheet_id.as_deref() == Some(ent.entity_id.as_str())
                && entity_has_control_sheet(&ent)
            {
                active_sheet_view = Some(build_home_control_sheet(&ent));
            }
            if ent.domain == "scene" {
                let mdi = ent.attributes.get("icon").and_then(Value::as_str);
                let icon_kind = scene_icon_kind(mdi, &ent.friendly_name).to_string();
                scenes.push(HomeSceneView {
                    active: selection.active == ent.entity_id,
                    id: ent.entity_id,
                    name: ent.friendly_name,
                    icon_kind,
                });
            } else if matches!(
                ent.domain.as_str(),
                "light" | "switch" | "climate" | "cover" | "lock" | "fan" | "media_player" | "button"
            ) {
                if ent.domain == "button"
                    && (ent.attributes.get("source").and_then(Value::as_str) != Some("keel")
                        || ctx
                            .safety
                            .lock()
                            .unwrap()
                            .entity_gate_cached(&ent.entity_id)
                            == quack_agent::Gate::Never)
                {
                    continue;
                }
                let room = ent
                    .attributes
                    .get("area_name")
                    .and_then(Value::as_str)
                    .or_else(|| ent.attributes.get("room").and_then(Value::as_str))
                    .unwrap_or("")
                    .to_owned();
                if !room.is_empty() {
                    rooms.insert(room.clone());
                }
                let state_lower = ent.state.to_ascii_lowercase();
                let is_on = matches!(
                    state_lower.as_str(),
                    "on" | "open" | "playing" | "heat" | "cool" | "heat_cool" | "auto" | "dry" | "fan_only" | "locked"
                );
                let show = match selected_room {
                    "" | "__all__" => true,
                    "__active__" => is_on,
                    BENTO_SWITCHES => matches!(ent.domain.as_str(), "light" | "switch" | "fan")
                        && recent.as_ref().is_some_and(|ids| ids.contains(&ent.entity_id)),
                    "__recent__" => recent.as_ref().is_some_and(|ids| ids.contains(&ent.entity_id)),
                    room_filter => room_filter == room,
                };
                if !show {
                    continue;
                }
                let level = match ent.domain.as_str() {
                    "light" => ent
                        .attributes
                        .get("brightness_pct")
                        .and_then(Value::as_u64)
                        .or_else(|| {
                            ent.attributes
                                .get("brightness")
                                .and_then(Value::as_u64)
                                .map(|brightness| (brightness.min(255) * 100 + 127) / 255)
                        }),
                    "fan" => ent.attributes.get("percentage").and_then(Value::as_u64),
                    "cover" => ent.attributes.get("current_position").and_then(Value::as_u64),
                    _ => None,
                };
                let detail = if ent.domain == "fan" {
                    if let Some(pct) = level {
                        format!("{pct}%")
                    } else if matches!(state_lower.as_str(), "on" | "off") {
                        String::new()
                    } else {
                        ent.state.clone()
                    }
                } else if ent.domain == "cover" {
                    if let Some(pos) = level {
                        format!("{pos}%")
                    } else if matches!(state_lower.as_str(), "on" | "off") {
                        String::new()
                    } else {
                        ent.state.clone()
                    }
                } else if let Some(pct) = level {
                    format!("{pct}%")
                } else if ent.domain == "climate" {
                    let temp = ent
                        .attributes
                        .get("temperature")
                        .and_then(Value::as_f64)
                        .or_else(|| ent.attributes.get("current_temperature").and_then(Value::as_f64));
                    let mode_label = match state_lower.as_str() {
                        "cool" => Some("Cool"),
                        "heat" => Some("Heat"),
                        "heat_cool" | "auto" => Some("Auto"),
                        "dry" => Some("Dry"),
                        "fan_only" => Some("Fan"),
                        _ => None,
                    };
                    match (temp, mode_label) {
                        (Some(t), Some(m)) => format!("{}° · {m}", t.round() as i32),
                        (Some(t), None) => format!("{}°", t.round() as i32),
                        (None, Some(m)) => m.to_string(),
                        (None, None) => String::new(),
                    }
                } else if matches!(state_lower.as_str(), "on" | "off") {
                    String::new()
                } else {
                    ent.state.clone()
                };
                let base_tone = if ent.domain == "climate" {
                    match state_lower.as_str() {
                        "cool" | "dry" | "fan_only" => "cool",
                        "heat" => "heat",
                        _ => "",
                    }
                } else {
                    ""
                };
                let tone = encode_tile_tone(base_tone, active_errors.get(&ent.entity_id));
                let has_controls = entity_has_control_sheet(&ent);
                let (tile_kind, tile_detail) = if ent.domain == "button" {
                    ("switch".to_string(), "Press".to_string())
                } else {
                    (ent.domain, detail)
                };
                let read_only_tile =
                    ent.attributes.get("controllable").and_then(Value::as_bool) == Some(false)
                        || ent.attributes.get("read_only").and_then(Value::as_bool) == Some(true);
                tiles.push(HomeTileView {
                    id: ent.entity_id,
                    name: ent.friendly_name,
                    room,
                    available: !read_only_tile
                        && !matches!(state_lower.as_str(), "unavailable" | "unknown"),
                    level: level.map(|level| level.min(100) as i32).unwrap_or(-1),
                    kind: tile_kind,
                    tone,
                    on: is_on,
                    detail: tile_detail,
                    has_controls,
                });
            }
        }
        scenes.sort_by(|a, b| {
            (a.name.to_lowercase(), &a.id).cmp(&(b.name.to_lowercase(), &b.id))
        });
        if let Some(ids) = recent {
            tiles.sort_by_key(|tile| ids.iter().position(|id| id == &tile.id));
            if selected_room == BENTO_SWITCHES {
                tiles.truncate(3);
            }
        } else {
            // Keep a deterministic stable order across Favorites, Active, and every Room tab
            // so tapping switches never reshuffles tiles under the user's finger.
            tiles.sort_by(|a, b| {
                (a.name.to_lowercase(), &a.id).cmp(&(b.name.to_lowercase(), &b.id))
            });
            if selected_room.is_empty() {
                tiles.truncate(HOME_FAVORITES_LIMIT);
            }
        }
        HomeProjectionData {
            guest_available,
            rooms: rooms.into_iter().collect(),
            tiles,
            scene_receipt: if scenes.iter().any(|s| s.active) { selection.receipt() } else { String::new() },
            scenes,
            active_sheet: active_sheet_view,
        }
    }

    pub(super) fn project_home(&self, screen: &impl Screen) {
        let ctx = &self.runtime.ctx;
        let ha_configured = self.runtime.home_configured();
        if ha_configured {
            let selected_room = if screen.get_page() == "home" {
                BENTO_SWITCHES.to_owned()
            } else {
                screen.home_room()
            };
            let projected = self.build_home_projection(&selected_room);
            screen.set_home_guest_available(projected.guest_available);
            screen.set_home_rooms(&projected.rooms);
            screen.set_home_tiles(&projected.tiles);
            screen.set_home_scenes(&projected.scenes);
            screen.set_home_scene_undo_receipt(&projected.scene_receipt);
            screen.set_home_control_sheet(&projected.active_sheet.unwrap_or_default());
        } else {
            screen.set_home_tiles(&[]);
            screen.set_home_scenes(&[]);
            screen.set_home_scene_undo_receipt("");
            screen.set_home_control_sheet(&HomeControlSheetView::default());
        }

        let roster = self.roster.lock().unwrap().clone();
        let connection = if !ha_configured {
            "reauth"
        } else if ctx.home_refresh_failed() {
            "offline"
        } else if ctx.has_home_snapshot() {
            "ready"
        } else {
            "connecting"
        };
        screen.set_home_presence(roster.as_ref(), connection);
    }
}

impl QuackUiDriver {
    pub(super) fn project_home_if_changed(&mut self, screen: &impl Screen) {
        let page = screen.get_page();
        let in_app = page == "home-app";
        if !in_app {
            let mut active = self.controller.active_home_sheet.lock().unwrap();
            if active.is_some() {
                *active = None;
                drop(active);
                screen.set_home_control_sheet(&HomeControlSheetView::default());
            }
            if page != "home" {
                self.home_projection = None;
                return;
            }
        }
        let ctx = &self.controller.runtime.ctx;
        let now = Instant::now();
        {
            let mut errs = self.controller.home_tile_errors.lock().unwrap();
            let before = errs.len();
            errs.retain(|_, err| err.expires_at > now);
            if errs.len() != before {
                self.controller
                    .home_error_version
                    .fetch_add(1, Ordering::Release);
            }
        }
        let projection = HomeProjection {
            version: ctx.home_projection_version(),
            scene_revision: ctx.scene_selection().revision,
            error_version: self.controller.home_error_version.load(Ordering::Acquire),
            failure: ctx.home_refresh_failed(),
            configured: ctx.home_configured(),
            in_app,
            filter: if in_app { screen.home_room() } else { String::new() },
            roster: self.controller.roster.lock().unwrap().clone(),
            active_sheet: self.controller.active_home_sheet.lock().unwrap().clone(),
        };
        if self.home_projection.as_ref() != Some(&projection) {
            if in_app {
                self.controller.project_home(screen);
            } else if projection.configured {
                screen.set_home_tiles(&self.controller.build_home_projection(BENTO_SWITCHES).tiles);
            } else {
                screen.set_home_tiles(&[]);
            }
            self.home_projection = Some(projection);
        }
    }
}

#[derive(PartialEq)]
pub(super) struct HomeProjection {
    in_app: bool,
    scene_revision: u64,
    pub(super) version: (Option<Instant>, u64),
    pub(super) error_version: u64,
    pub(super) failure: bool,
    pub(super) configured: bool,
    pub(super) filter: String,
    pub(super) roster: Option<PresenceRoster>,
    pub(super) active_sheet: Option<String>,
}

fn encode_tile_tone(base_tone: &str, err: Option<&HomeTileError>) -> String {
    let Some(err) = err else {
        return base_tone.to_string();
    };
    let even = err.seq % 2 == 0;
    match (base_tone, even) {
        ("cool", false) => "error-cool".to_string(),
        ("cool", true) => "error2-cool".to_string(),
        ("heat", false) => "error-heat".to_string(),
        ("heat", true) => "error2-heat".to_string(),
        (_, false) => "error".to_string(),
        (_, true) => "error2".to_string(),
    }
}

pub(super) fn build_home_device_command_payload(entity_id: &str, action: &str, arg: &str) -> Option<Value> {
    match action {
        "set_hvac_mode" => Some(json!({
            "entity_id": entity_id,
            "action": "set_hvac_mode",
            "hvac_mode": arg,
        })),
        "set_temperature" => {
            let t = arg.trim().parse::<f64>().ok().filter(|v| v.is_finite())?;
            Some(json!({
                "entity_id": entity_id,
                "action": "set_temperature",
                "temperature": t,
            }))
        }
        "set_fan_mode" => Some(json!({
            "entity_id": entity_id,
            "action": "set_fan_mode",
            "fan_mode": arg,
        })),
        "set_swing_mode" => Some(json!({
            "entity_id": entity_id,
            "action": "set_swing_mode",
            "swing_mode": arg,
        })),
        "on_brightness" => {
            let pct = arg.trim().parse::<u64>().ok()?;
            if pct == 0 {
                Some(json!({ "entity_id": entity_id, "action": "off" }))
            } else {
                Some(json!({
                    "entity_id": entity_id,
                    "action": "on",
                    "brightness_pct": pct.min(100),
                }))
            }
        }
        "on_kelvin" => {
            let k = arg.trim().parse::<u64>().ok()?;
            Some(json!({
                "entity_id": entity_id,
                "action": "on",
                "color_temp_kelvin": k,
            }))
        }
        "on_rgb" => {
            let mut parts = arg.split(',').map(|s| s.trim().parse::<u8>().ok());
            let r = parts.next()??;
            let g = parts.next()??;
            let b = parts.next()??;
            if parts.next().is_some() {
                return None;
            }
            Some(json!({
                "entity_id": entity_id,
                "action": "on",
                "rgb_color": [r, g, b],
            }))
        }
        "set_percentage" => {
            let pct = arg.trim().parse::<u64>().ok()?;
            if pct == 0 {
                Some(json!({ "entity_id": entity_id, "action": "off" }))
            } else {
                Some(json!({
                    "entity_id": entity_id,
                    "action": "set_percentage",
                    "percentage": pct.min(100),
                }))
            }
        }
        "set_position" => {
            let pos = arg.trim().parse::<u64>().ok()?;
            Some(json!({
                "entity_id": entity_id,
                "action": "set_position",
                "position": pos.min(100),
            }))
        }
        "open" | "stop" | "close" | "on" | "off" | "toggle" => Some(json!({
            "entity_id": entity_id,
            "action": action,
        })),
        _ => None,
    }
}

pub(super) fn string_array_attr(attrs: &Value, key: &str) -> Vec<String> {
    attrs
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn format_hvac_action_label(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => String::new(),
        "cooling" => "Cooling".into(),
        "heating" => "Heating".into(),
        "idle" => "Idle".into(),
        "off" => "Off".into(),
        "drying" => "Drying".into(),
        "fan" => "Fan".into(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        }
    }
}

pub(super) fn build_home_control_sheet(ent: &quack_agent::state::HomeEntity) -> HomeControlSheetView {
    let attrs = &ent.attributes;
    let room = attrs
        .get("area_name")
        .and_then(Value::as_str)
        .or_else(|| attrs.get("room").and_then(Value::as_str))
        .unwrap_or("")
        .to_owned();
    let state_lower = ent.state.to_ascii_lowercase();
    let is_on = matches!(
        state_lower.as_str(),
        "on" | "open" | "playing" | "heat" | "cool" | "heat_cool" | "auto" | "dry" | "fan_only" | "locked"
    );
    let available = !matches!(state_lower.as_str(), "unavailable" | "unknown");

    let current_temp = attrs
        .get("current_temperature")
        .and_then(Value::as_f64)
        .filter(|t| t.is_finite())
        .map(|t| {
            let tenths = (t * 10.0).round() as i64;
            if tenths % 10 == 0 {
                format!("{}°", tenths / 10)
            } else {
                format!("{:.1}°", tenths as f64 / 10.0)
            }
        })
        .unwrap_or_default();

    let target_temp = attrs
        .get("temperature")
        .and_then(Value::as_f64)
        .or_else(|| attrs.get("current_temperature").and_then(Value::as_f64))
        .filter(|t| t.is_finite())
        .unwrap_or(22.0) as f32;
    let min_temp = attrs
        .get("min_temp")
        .and_then(Value::as_f64)
        .filter(|t| t.is_finite())
        .unwrap_or(16.0) as f32;
    let max_temp = attrs
        .get("max_temp")
        .and_then(Value::as_f64)
        .filter(|t| t.is_finite())
        .unwrap_or(30.0) as f32;
    let temp_step = attrs
        .get("target_temp_step")
        .and_then(Value::as_f64)
        .filter(|t| t.is_finite() && *t > 0.0)
        .unwrap_or(0.5) as f32;

    let hvac_action = attrs
        .get("hvac_action")
        .and_then(Value::as_str)
        .map(format_hvac_action_label)
        .unwrap_or_default();
    let fan_mode = attrs
        .get("fan_mode")
        .and_then(Value::as_str)
        .or_else(|| attrs.get("preset_mode").and_then(Value::as_str))
        .unwrap_or("")
        .to_owned();
    let swing_mode = attrs
        .get("swing_mode")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let level = match ent.domain.as_str() {
        "light" => attrs
            .get("brightness_pct")
            .and_then(Value::as_u64)
            .or_else(|| {
                attrs
                    .get("brightness")
                    .and_then(Value::as_u64)
                    .map(|b| (b.min(255) * 100 + 127) / 255)
            })
            .unwrap_or(if is_on { 100 } else { 0 })
            .min(100) as i32,
        "fan" => attrs
            .get("percentage")
            .and_then(Value::as_u64)
            .unwrap_or(if is_on { 50 } else { 0 })
            .min(100) as i32,
        "cover" => attrs
            .get("current_position")
            .and_then(Value::as_u64)
            .unwrap_or(if is_on { 100 } else { 0 })
            .min(100) as i32,
        _ => 0,
    };

    let color_modes = string_array_attr(attrs, "supported_color_modes");
    let supports_color_temp = color_modes.iter().any(|m| m == "color_temp")
        || attrs.get("color_temp_kelvin").is_some()
        || attrs.get("min_color_temp_kelvin").is_some();
    let color_temp_kelvin = attrs
        .get("color_temp_kelvin")
        .and_then(Value::as_i64)
        .unwrap_or(0) as i32;
    let min_kelvin = attrs
        .get("min_color_temp_kelvin")
        .and_then(Value::as_i64)
        .unwrap_or(2000) as i32;
    let max_kelvin = attrs
        .get("max_color_temp_kelvin")
        .and_then(Value::as_i64)
        .unwrap_or(6500) as i32;
    let supports_rgb = color_modes
        .iter()
        .any(|m| matches!(m.as_str(), "rgb" | "rgbw" | "rgbww" | "hs" | "xy"))
        || attrs.get("rgb_color").is_some();
    // Some lights publish both a color and a temperature even though only one is active.
    // Prefer the reported mode. With no mode, treat RGB as active only without a temperature.
    let rgb_mode = match attrs.get("color_mode").and_then(Value::as_str) {
        Some("rgb" | "rgbw" | "rgbww" | "hs" | "xy") => true,
        None => color_temp_kelvin == 0,
        _ => false,
    };
    let active_rgb = if rgb_mode {
        attrs.get("rgb_color").and_then(|rgb| serde::Deserialize::deserialize(rgb).ok())
    } else {
        None
    };
    let supports_position = ent.domain == "cover"
        && (attrs.get("current_position").is_some()
            || attrs
                .get("supported_features")
                .and_then(Value::as_u64)
                .is_some_and(|f| (f & 4) != 0));
    let percentage_step = attrs
        .get("percentage_step")
        .and_then(Value::as_f64)
        .filter(|s| s.is_finite() && *s > 0.0)
        .map(|s| s.round() as i32)
        .unwrap_or(25);

    let hvac_modes = string_array_attr(attrs, "hvac_modes");
    let fan_modes = if ent.domain == "fan" {
        let presets = string_array_attr(attrs, "preset_modes");
        if presets.is_empty() {
            string_array_attr(attrs, "fan_modes")
        } else {
            presets
        }
    } else {
        string_array_attr(attrs, "fan_modes")
    };
    let swing_modes = string_array_attr(attrs, "swing_modes");

    HomeControlSheetView {
        open: true,
        id: ent.entity_id.clone(),
        name: ent.friendly_name.clone(),
        room,
        kind: ent.domain.clone(),
        on: is_on,
        available,
        hvac_mode: if ent.domain == "climate" { state_lower } else { String::new() },
        hvac_action,
        current_temp,
        target_temp,
        min_temp,
        max_temp,
        temp_step,
        fan_mode,
        swing_mode,
        level,
        supports_color_temp,
        color_temp_kelvin: if rgb_mode { 0 } else { color_temp_kelvin },
        min_kelvin,
        max_kelvin,
        supports_rgb,
        active_rgb,
        supports_position,
        percentage_step,
        hvac_modes,
        fan_modes,
        swing_modes,
    }
}

/// Automatically choose a crisp semantic icon for a Home Assistant scene pill from its `mdi:*`
/// attribute (falling back to generic keywords in the scene's friendly name).
pub(super) fn scene_icon_kind(mdi_icon: Option<&str>, name: &str) -> &'static str {
    let hay = format!(
        "{} {}",
        mdi_icon.unwrap_or("").to_ascii_lowercase(),
        name.to_ascii_lowercase()
    );
    if ["movie", "cinema", "television", "tv", "video", "watch"]
        .iter()
        .any(|k| hay.contains(k))
    {
        "tv"
    } else if ["night", "sleep", "bed", "moon", "dusk", "sunset", "evening", "goodnight"]
        .iter()
        .any(|k| hay.contains(k))
    {
        "moon"
    } else if ["morning", "wake", "sun", "day", "bright", "sunrise"]
        .iter()
        .any(|k| hay.contains(k))
    {
        "sun"
    } else if ["light", "lamp", "bulb", "dim", "reading", "dinner"]
        .iter()
        .any(|k| hay.contains(k))
    {
        "bulb"
    } else if ["ac", "air", "cool", "heat", "warm", "boiler", "climate", "temp", "fan", "thermostat", "snowflake", "fire"]
        .iter()
        .any(|k| hay.contains(k))
    {
        "climate"
    } else if ["blind", "shade", "curtain", "shutter"]
        .iter()
        .any(|k| hay.contains(k))
    {
        "blinds"
    } else if ["timer", "minute", "clock", "schedule"]
        .iter()
        .any(|k| hay.contains(k))
    {
        "clock"
    } else if ["music", "relax", "party", "audio", "jazz"]
        .iter()
        .any(|k| hay.contains(k))
    {
        "music"
    } else if ["off", "away", "leave", "power", "plug"]
        .iter()
        .any(|k| hay.contains(k))
    {
        "plug"
    } else {
        "sparkle"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    fn make_test_controller(
        tag: &str,
        home: Arc<dyn HomeAdapter>,
    ) -> (Arc<QuackApplianceController>, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "quack-home-sync-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.display().to_string();
        cfg.audio.backend = "null".into();
        let mut rt_cfg = QuackRuntimeConfig::new(&dir);
        rt_cfg.home_adapter = Some(home);
        let controller = QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg))
            .expect("controller");
        // Seed initial cache synchronously from the mock adapter.
        let _ = controller.runtime.ctx.home_entities_cached(Duration::ZERO);
        (controller, dir)
    }

    #[test]
    fn all_devices_preserves_order_and_includes_devices_past_the_favorites_cap() {
        use quack_agent::state::{HomeEntity, MockHomeAdapter};

        let home = MockHomeAdapter::with_entities((0..HOME_FAVORITES_LIMIT + 3).map(|i| HomeEntity {
            entity_id: format!("light.test_{i:02}"),
            friendly_name: format!("Test {i:02}"),
            domain: "light".into(),
            device_class: String::new(),
            state: "off".into(),
            attributes: json!({}),
        }));
        let (controller, dir) = make_test_controller("all-devices", Arc::new(home));
        let favorites = controller.build_home_projection("").tiles;
        let all = controller.build_home_projection("__all__").tiles;
        assert_eq!(favorites.len(), HOME_FAVORITES_LIMIT);
        assert_eq!(all.len(), HOME_FAVORITES_LIMIT + 3);
        assert!(favorites.iter().zip(&all).all(|(a, b)| a.id == b.id));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn acknowledged_scene_selection_requires_the_current_receipt_to_restore() {
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::state::{HomeEntity, MockHomeAdapter};
        use slint::Model as _;

        let home = MockHomeAdapter::with_entities(["dinner", "movie", "reading"].map(|id| HomeEntity {
            entity_id: format!("scene.{id}"),
            friendly_name: id.into(),
            domain: "scene".into(),
            device_class: String::new(),
            state: "ready".into(),
            attributes: json!({}),
        }));
        let (controller, dir) = make_test_controller("scene-undo", Arc::new(home));
        let display = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &display.screen;
        QuackApplianceController::wire_screen_callbacks(screen, controller.clone());
        let selected = || {
            controller.flush_touch_queue();
            controller.project_home(screen);
            screen.get_home_scenes().iter().filter(|s| s.active).map(|s| s.id.to_string()).collect::<Vec<_>>()
        };
        assert!(selected().is_empty());
        screen.invoke_home_scene_clicked("scene.dinner".into());
        assert_eq!(selected(), ["scene.dinner"]);
        assert!(screen.get_home_scene_undo_receipt().is_empty());
        screen.invoke_home_scene_clicked("scene.missing".into());
        assert_eq!(selected(), ["scene.dinner"]);
        screen.invoke_home_scene_clicked("scene.movie".into());
        assert_eq!(selected(), ["scene.movie"]);
        let receipt = screen.get_home_scene_undo_receipt();
        assert!(!receipt.is_empty());
        screen.invoke_home_scene_undo("scene.dinner".into());
        assert_eq!(selected(), ["scene.movie"]);
        screen.invoke_home_scene_undo(receipt.clone());
        assert_eq!(selected(), ["scene.dinner"]);
        assert!(screen.get_home_scene_undo_receipt().is_empty());
        screen.invoke_home_scene_clicked("scene.movie".into());
        screen.invoke_home_scene_undo(receipt);
        assert_eq!(selected(), ["scene.movie"]);
        let movie_receipt = screen.get_home_scene_undo_receipt();
        assert!(!movie_receipt.is_empty());
        let result = controller.invoke_sync(
            CallerPrincipal::FamilyVoice, "home_control", json!({"action":"scene", "scene":"scene.reading"}),
        );
        assert!(result.ok, "{}", result.output);
        screen.invoke_home_scene_undo(movie_receipt);
        assert_eq!(selected(), ["scene.reading"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn home_projects_last_operated_light_independently_of_room_filter() {
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::state::{HomeEntity, MockHomeAdapter};
        use slint::Model as _;

        let light = HomeEntity {
            entity_id: "light.kitchen".into(), friendly_name: "Kitchen".into(), domain: "light".into(),
            device_class: String::new(), state: "off".into(), attributes: json!({"room":"Kitchen"}),
        };
        let (controller, dir) = make_test_controller(
            "home-favorite", Arc::new(MockHomeAdapter::with_entities([light])),
        );
        let mut cfg = Config::default();
        cfg.audio.backend = "null".into();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let mut driver = QuackUiDriver::new(controller.clone(), audio.player(), std::sync::mpsc::channel().0);
        let display = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &display.screen;
        let check_light = |on| {
            let index = screen.get_kitchen_light_index();
            assert!(index >= 0, "Home must project its light without opening Smart Home");
            let tile = screen.get_home_tiles().row_data(index as usize).unwrap();
            assert_eq!(tile.id.as_str(), "light.kitchen");
            assert_eq!(tile.on, on);
        };
        Screen::set_page(screen, "home");
        driver.project_home_if_changed(screen);
        check_light(false);
        controller.invoke_touch("home.set", json!({"entity_id":"light.kitchen","action":"on"}));
        controller.flush_touch_queue();
        driver.project_home_if_changed(screen);
        check_light(true);
        Screen::set_page(screen, "home-app");
        screen.set_home_room("Office".into());
        driver.project_home_if_changed(screen);
        assert_eq!(screen.get_kitchen_light_index(), -1);
        Screen::set_page(screen, "home");
        driver.project_home_if_changed(screen);
        check_light(true);
        Screen::set_page(screen, "home-app");
        driver.project_home_if_changed(screen);
        assert_eq!(screen.get_kitchen_light_index(), -1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn read_http_request(stream: &mut TcpStream) -> (String, String) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 2048];
        let mut header_end = None;
        let mut content_len = 0usize;
        loop {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
            if header_end.is_none()
                && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
            {
                header_end = Some(pos + 4);
                let head = String::from_utf8_lossy(&buf[..pos]);
                for line in head.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            if let Some(end) = header_end
                && buf.len() >= end + content_len
            {
                break;
            }
        }
        let head = String::from_utf8_lossy(&buf[..header_end.unwrap_or(buf.len())]).to_string();
        let first_line = head.lines().next().unwrap_or("").to_string();
        let body = if let Some(end) = header_end {
            String::from_utf8_lossy(&buf[end..buf.len().min(end + content_len)]).to_string()
        } else {
            String::new()
        };
        (first_line, body)
    }

    fn write_http_json(stream: &mut TcpStream, status: &str, body: &str) {
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    }

    fn read_ws_frame(s: &mut TcpStream, buf: &mut Vec<u8>) -> Value {
        loop {
            if let Some(fr) = crate::ha::ws::decode_frame(buf).unwrap() {
                buf.drain(..fr.used);
                if fr.opcode == 1 {
                    return serde_json::from_slice(&fr.payload).unwrap();
                }
                continue;
            }
            let mut c = [0u8; 4096];
            let n = s.read(&mut c).unwrap();
            assert!(n > 0, "ws client closed");
            buf.extend_from_slice(&c[..n]);
        }
    }

    fn send_ws_json(s: &mut TcpStream, v: &Value) {
        let text = v.to_string();
        let p = text.as_bytes();
        let mut f = vec![0x81u8];
        if p.len() < 126 {
            f.push(p.len() as u8);
        } else {
            f.push(126);
            f.extend_from_slice(&(p.len() as u16).to_be_bytes());
        }
        f.extend_from_slice(p);
        let _ = s.write_all(&f);
    }

    #[test]
    fn climate_power_tap_calls_set_hvac_mode_off_and_turn_on_never_climate_toggle() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let calls_srv = Arc::clone(&calls);
        let state = Arc::new(Mutex::new("cool".to_string()));
        let state_srv = Arc::clone(&state);

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let (first_line, _) = read_http_request(&mut stream);
                calls_srv.lock().unwrap().push(first_line.clone());

                if first_line.starts_with("GET /api/states ") {
                    let cur = state_srv.lock().unwrap().clone();
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!([{
                            "entity_id": "climate.living_room",
                            "state": cur,
                            "attributes": { "friendly_name": "Living Room AC", "temperature": 22.0 }
                        }])
                        .to_string(),
                    );
                } else if first_line.starts_with("POST /api/services/climate/toggle") {
                    write_http_json(&mut stream, "400 Bad Request", r#"{"message":"unsupported"}"#);
                } else if first_line.starts_with("POST /api/services/climate/set_hvac_mode") {
                    *state_srv.lock().unwrap() = "off".to_string();
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!([{
                            "entity_id": "climate.living_room",
                            "state": "off",
                            "attributes": { "friendly_name": "Living Room AC", "temperature": 22.0 }
                        }])
                        .to_string(),
                    );
                } else if first_line.starts_with("POST /api/services/climate/turn_on") {
                    *state_srv.lock().unwrap() = "cool".to_string();
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!([{
                            "entity_id": "climate.living_room",
                            "state": "cool",
                            "attributes": { "friendly_name": "Living Room AC", "temperature": 22.0 }
                        }])
                        .to_string(),
                    );
                } else if first_line.starts_with("GET /api/states/climate.living_room") {
                    let cur = state_srv.lock().unwrap().clone();
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "entity_id": "climate.living_room",
                            "state": cur,
                            "attributes": { "friendly_name": "Living Room AC", "temperature": 22.0 }
                        })
                        .to_string(),
                    );
                } else {
                    write_http_json(&mut stream, "404 Not Found", "{}");
                }
            }
        });

        let adapter = Arc::new(
            HttpHomeAssistantAdapter::new(format!("http://{addr}"), "mock-tok", None).unwrap(),
        );
        let (controller, dir) = make_test_controller("climate", adapter);

        // Explicit power tap off (matches MintDeviceTile.power-toggled -> device-command("off")).
        let off_payload =
            build_home_device_command_payload("climate.living_room", "off", "").unwrap();
        controller.invoke_touch("home.set", off_payload);
        controller.flush_touch_queue();
        let proj = controller.build_home_projection("");
        assert!(!proj.tiles[0].on);
        assert_eq!(proj.tiles[0].tone, "");

        // Explicit power tap on (matches MintDeviceTile.power-toggled -> device-command("on")).
        let on_payload =
            build_home_device_command_payload("climate.living_room", "on", "").unwrap();
        controller.invoke_touch("home.set", on_payload);
        controller.flush_touch_queue();
        let proj2 = controller.build_home_projection("");
        assert!(proj2.tiles[0].on);
        assert_eq!(proj2.tiles[0].tone, "cool");

        let recorded = calls.lock().unwrap().clone();
        assert!(
            recorded.iter().all(|c| !c.contains("/climate/toggle")),
            "climate tap must never call climate/toggle: {recorded:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn async_slow_ha_device_stays_consistent_until_ws_state_changed_with_zero_flip_back() {
        let http_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let ws_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let device_state = Arc::new(Mutex::new("off".to_string()));
        let http_state = Arc::clone(&device_state);

        // Mock HTTP server: returns `[]` on POST and stale "off" on immediate GET.
        std::thread::spawn(move || {
            for stream in http_listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let (first_line, _) = read_http_request(&mut stream);
                if first_line.starts_with("GET /api/states ") {
                    let st = http_state.lock().unwrap().clone();
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!([{
                            "entity_id": "light.zigbee_porch",
                            "state": st,
                            "attributes": { "friendly_name": "Porch Light" }
                        }])
                        .to_string(),
                    );
                } else if first_line.starts_with("POST /api/services/light/turn_on") {
                    write_http_json(&mut stream, "200 OK", "[]");
                } else if first_line.starts_with("GET /api/states/light.zigbee_porch") {
                    let st = http_state.lock().unwrap().clone();
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "entity_id": "light.zigbee_porch",
                            "state": st,
                            "attributes": { "friendly_name": "Porch Light" }
                        })
                        .to_string(),
                    );
                } else {
                    write_http_json(&mut stream, "404 Not Found", "{}");
                }
            }
        });

        // Mock WS server: handshakes, waits for subscription, then pushes `state_changed` after 600ms.
        let (ws_push_tx, ws_push_rx) = std::sync::mpsc::channel::<()>();
        let ws_state = Arc::clone(&device_state);
        std::thread::spawn(move || {
            let (mut s, _) = ws_listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut req_buf = Vec::new();
            while !req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                let mut c = [0u8; 1024];
                let n = s.read(&mut c).unwrap();
                req_buf.extend_from_slice(&c[..n]);
            }
            s.write_all(crate::ha::ws::accept_response_for_request(&req_buf).as_bytes())
                .unwrap();
            let mut buf = Vec::new();
            send_ws_json(&mut s, &json!({"type": "auth_required"}));
            let _ = read_ws_frame(&mut s, &mut buf);
            send_ws_json(&mut s, &json!({"type": "auth_ok"}));
            let sub = read_ws_frame(&mut s, &mut buf);
            assert_eq!(sub["event_type"], "state_changed");

            // Wait for test signal, then push real state_changed 600ms later.
            let _ = ws_push_rx.recv_timeout(Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(600));
            *ws_state.lock().unwrap() = "on".to_string();
            send_ws_json(
                &mut s,
                &json!({
                    "id": sub["id"],
                    "type": "event",
                    "event": {
                        "event_type": "state_changed",
                        "data": {
                            "entity_id": "light.zigbee_porch",
                            "new_state": {
                                "entity_id": "light.zigbee_porch",
                                "state": "on",
                                "attributes": { "friendly_name": "Porch Light" }
                            }
                        }
                    }
                }),
            );
            std::thread::sleep(Duration::from_millis(500));
        });

        let adapter = Arc::new(
            HttpHomeAssistantAdapter::new(format!("http://{http_addr}"), "mock-tok", None).unwrap(),
        );
        let (controller, dir) = make_test_controller("async-ws", adapter);
        controller
            .attach_home_state_ws(
                format!("http://{ws_addr}"),
                Arc::new(|| Ok("mock-tok".to_string())),
            )
            .unwrap();

        let version_before = controller.runtime.ctx.home_projection_version().1;
        controller.invoke_touch(
            "home.set",
            json!({ "entity_id": "light.zigbee_porch", "action": "on" }),
        );
        let _ = ws_push_tx.send(());
        controller.flush_touch_queue();

        // Immediately after POST + stale 0ms GET: NO error tone and NO stale cache version bump!
        assert_eq!(
            controller.runtime.ctx.home_projection_version().1,
            version_before,
            "stale 0ms readback must not clobber cache or trigger flip-back"
        );
        assert_eq!(controller.home_error_version.load(Ordering::Acquire), 0);

        // Wait for the 600ms WS state_changed event to arrive and update home_cache to "on".
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let proj = controller.build_home_projection("");
            if proj.tiles[0].on {
                assert_eq!(proj.tiles[0].tone, "");
                let _ = std::fs::remove_dir_all(dir);
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("expected WS state_changed to confirm light.zigbee_porch = on");
    }

    #[test]
    fn failing_mock_ha_device_http_500_immediately_surfaces_error_tone_for_rollback() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let (first_line, _) = read_http_request(&mut stream);
                if first_line.starts_with("GET /api/states ") {
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        r#"[{"entity_id":"switch.boiler","state":"off","attributes":{"friendly_name":"Boiler"}}]"#,
                    );
                } else if first_line.starts_with("POST /api/services/") {
                    write_http_json(
                        &mut stream,
                        "500 Internal Server Error",
                        r#"{"message":"device unreachable"}"#,
                    );
                } else {
                    write_http_json(&mut stream, "404 Not Found", "{}");
                }
            }
        });

        let adapter = Arc::new(
            HttpHomeAssistantAdapter::new(format!("http://{addr}"), "mock-tok", None).unwrap(),
        );
        let (controller, dir) = make_test_controller("http500", adapter);

        controller.invoke_touch(
            "home.set",
            json!({ "entity_id": "switch.boiler", "action": "on" }),
        );
        controller.flush_touch_queue();

        assert!(controller.home_error_version.load(Ordering::Acquire) >= 1);
        let proj = controller.build_home_projection("");
        assert_eq!(proj.tiles.len(), 1);
        assert!(!proj.tiles[0].on, "state must stay off on HTTP 500");
        assert_eq!(
            proj.tiles[0].tone, "error",
            "HTTP 500 must immediately set error tone to trigger Slint rollback and toast"
        );

        // Consecutive failure alternates tone ("error2") so Slint `changed watched-tone` fires again.
        controller.invoke_touch(
            "home.set",
            json!({ "entity_id": "switch.boiler", "action": "on" }),
        );
        controller.flush_touch_queue();
        let proj2 = controller.build_home_projection("");
        assert_eq!(proj2.tiles[0].tone, "error2");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rapid_multi_tile_taps_on_recent_tab_execute_concurrently_without_reordering() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let states: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::from([
            ("light.a".into(), "off".into()),
            ("light.b".into(), "off".into()),
            ("switch.c".into(), "off".into()),
            ("switch.d".into(), "off".into()),
        ])));
        let states_srv = Arc::clone(&states);

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let st = Arc::clone(&states_srv);
                // Handle each HTTP request on its own thread so slow entity A does not block B/C/D!
                std::thread::spawn(move || {
                    let (first_line, body) = read_http_request(&mut stream);
                    if first_line.starts_with("GET /api/states ") {
                        let map = st.lock().unwrap();
                        let list: Vec<Value> = map
                            .iter()
                            .map(|(id, val)| {
                                json!({
                                    "entity_id": id,
                                    "state": val,
                                    "attributes": { "friendly_name": id }
                                })
                            })
                            .collect();
                        write_http_json(&mut stream, "200 OK", &Value::Array(list).to_string());
                    } else if first_line.starts_with("POST /api/services/") {
                        let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                        let eid = parsed["entity_id"].as_str().unwrap_or("").to_string();
                        let next_state = if first_line.contains("/turn_on") {
                            "on"
                        } else {
                            "off"
                        };
                        // Make light.a artificially slower (350ms) to verify concurrency across tiles.
                        if eid == "light.a" {
                            std::thread::sleep(Duration::from_millis(350));
                        } else {
                            std::thread::sleep(Duration::from_millis(40));
                        }
                        st.lock().unwrap().insert(eid.clone(), next_state.to_string());
                        write_http_json(
                            &mut stream,
                            "200 OK",
                            &json!([{
                                "entity_id": eid,
                                "state": next_state,
                                "attributes": { "friendly_name": eid }
                            }])
                            .to_string(),
                        );
                    } else {
                        write_http_json(&mut stream, "404 Not Found", "{}");
                    }
                });
            }
        });

        let adapter = Arc::new(
            HttpHomeAssistantAdapter::new(format!("http://{addr}"), "mock-tok", None).unwrap(),
        );
        let (controller, dir) = make_test_controller("recent-rapid", adapter);

        // Seed all 4 entities into Recent first, then open `__recent__` tab to lock stable order.
        for id in ["light.a", "light.b", "switch.c", "switch.d"] {
            controller.invoke_touch("home.set", json!({ "entity_id": id, "action": "on" }));
        }
        controller.flush_touch_queue();
        let initial_recent = controller.build_home_projection("__recent__");
        let initial_order: Vec<String> = initial_recent.tiles.iter().map(|t| t.id.clone()).collect();
        assert_eq!(initial_order.len(), 4);

        // Now rapidly tap all 4 tiles OFF in reverse order while staying on `__recent__`.
        let started = Instant::now();
        for id in initial_order.iter().rev() {
            controller.invoke_touch("home.set", json!({ "entity_id": id, "action": "off" }));
        }
        controller.flush_touch_queue();
        let elapsed = started.elapsed();

        let after_recent = controller.build_home_projection("__recent__");
        let after_order: Vec<String> = after_recent.tiles.iter().map(|t| t.id.clone()).collect();
        assert_eq!(
            after_order, initial_order,
            "tapping tiles while on __recent__ must NOT reshuffle slot order or replace VecModel"
        );
        assert!(
            after_recent.tiles.iter().all(|t| !t.on && t.tone.is_empty()),
            "all 4 tiles must settle cleanly to off with zero errors"
        );
        // Note: HttpHomeAssistantAdapter has a single worker thread for HTTP, so total time is bounded
        // and touch_tx never blocks unrelated commands behind a single slow entity task.
        assert!(elapsed < Duration::from_secs(3), "rapid multi-tile taps took {elapsed:?}");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bento_switches_keep_slot_order_stable_and_promote_new_recent() {
        use quack_agent::state::{HomeEntity, MockHomeAdapter};

        let make_light = |suffix: &str, name: &str| HomeEntity {
            entity_id: format!("light.{suffix}"),
            friendly_name: name.into(),
            domain: "light".into(),
            device_class: String::new(),
            state: "off".into(),
            attributes: json!({"room": "Kitchen"}),
        };
        let (controller, dir) = make_test_controller(
            "bento-order",
            Arc::new(MockHomeAdapter::with_entities([
                make_light("a", "Alpha"),
                make_light("b", "Bravo"),
                make_light("c", "Charlie"),
                make_light("d", "Delta"),
            ])),
        );

        let initial = controller.build_home_projection(BENTO_SWITCHES);
        let initial_ids: Vec<String> = initial.tiles.iter().map(|t| t.id.clone()).collect();
        assert_eq!(initial_ids, vec!["light.a", "light.b", "light.c"]);

        for id in ["light.a", "light.b", "light.c"] {
            controller.invoke_touch("home.set", json!({ "entity_id": id, "action": "on" }));
        }
        controller.flush_touch_queue();
        let seeded = controller.build_home_projection(BENTO_SWITCHES);
        let seeded_ids: Vec<String> = seeded.tiles.iter().map(|t| t.id.clone()).collect();
        assert_eq!(seeded_ids.len(), 3);
        assert!(["light.a", "light.b", "light.c"].iter().all(|id| seeded_ids.iter().any(|s| s == id)));

        let last_slot = seeded_ids[2].clone();
        controller.invoke_touch("home.set", json!({ "entity_id": last_slot, "action": "off" }));
        controller.flush_touch_queue();
        let after_retoggle = controller.build_home_projection(BENTO_SWITCHES);
        let after_retoggle_ids: Vec<String> = after_retoggle.tiles.iter().map(|t| t.id.clone()).collect();
        assert_eq!(
            after_retoggle_ids, seeded_ids,
            "toggling an already-visible Bento switch must keep slot order stable"
        );

        controller.invoke_touch("home.set", json!({ "entity_id": "light.d", "action": "on" }));
        controller.flush_touch_queue();
        let promoted = controller.build_home_projection(BENTO_SWITCHES);
        let promoted_ids: Vec<String> = promoted.tiles.iter().map(|t| t.id.clone()).collect();
        assert_eq!(promoted_ids.len(), 3);
        assert!(
            promoted_ids.iter().any(|id| id == "light.d"),
            "operating a 4th light must promote it into the 3 Bento slots: {promoted_ids:?}"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn light_sheet_uses_the_reported_mode_for_its_checkmark() {
        let mut light = quack_agent::state::HomeEntity {
            entity_id: "light.lamp".into(),
            domain: "light".into(),
            friendly_name: "Lamp".into(),
            device_class: String::new(),
            state: "on".into(),
            attributes: json!({
                "color_mode": "color_temp",
                "color_temp_kelvin": 3200,
                "rgb_color": [96, 176, 255],
            }),
        };
        let warm = build_home_control_sheet(&light);
        assert_eq!(warm.color_temp_kelvin, 3200);
        assert_eq!(warm.active_rgb, None);
        light.attributes["color_mode"] = json!("hs");
        let blue = build_home_control_sheet(&light);
        assert_eq!(blue.active_rgb, Some([96, 176, 255]));
        assert_eq!(blue.color_temp_kelvin, 0);
        light.attributes = json!({"rgb_color": [42, 51, 80]});
        assert_eq!(build_home_control_sheet(&light).active_rgb, Some([42, 51, 80]));
        light.attributes = json!({"rgb_color": [0, 150, 256]});
        assert_eq!(build_home_control_sheet(&light).active_rgb, None);
    }

    #[test]
    fn home_projection_and_control_sheet_render_keel_entities_and_guest_mode() {
        use quack_agent::state::{HomeEntity, MockHomeAdapter};
        use quack_agent::{CompositeHomeAdapter, HM_UUID_ATTR, HomeProviderEntry, HomeProviderKind};

        let keel_mock = Arc::new(MockHomeAdapter::with_entities([
            HomeEntity {
                entity_id: "light.living_lamp".into(),
                domain: "light".into(),
                friendly_name: "Living Lamp".into(),
                device_class: String::new(),
                state: "on".into(),
                attributes: json!({
                    "area_name": "Living Room",
                    "brightness_pct": 70,
                    "color_temp_kelvin": 3500,
                    "min_color_temp_kelvin": 2000,
                    "max_color_temp_kelvin": 6500,
                    "supported_color_modes": ["color_temp", "hs"],
                    HM_UUID_ATTR: "ACC-LIGHT-0001",
                    "source": "keel"
                }),
            },
            HomeEntity {
                entity_id: "light.kitchen_relay".into(),
                domain: "light".into(),
                friendly_name: "Kitchen Ceiling".into(),
                device_class: String::new(),
                state: "off".into(),
                attributes: json!({
                    "area_name": "Kitchen",
                    "supported_color_modes": ["onoff"],
                    "source": "keel"
                }),
            },
            HomeEntity {
                entity_id: "button.movie_trigger".into(),
                domain: "button".into(),
                friendly_name: "Movie Trigger".into(),
                device_class: String::new(),
                state: "ready".into(),
                attributes: json!({
                    "area_name": "Living Room",
                    "source": "keel"
                }),
            },
            HomeEntity {
                entity_id: "button.esphome_restart".into(),
                domain: "button".into(),
                friendly_name: "ESPHome Restart".into(),
                device_class: String::new(),
                state: "unknown".into(),
                attributes: json!({
                    "area_name": "Living Room",
                    "source": "home_assistant"
                }),
            },
            HomeEntity {
                entity_id: "switch.pump".into(),
                domain: "switch".into(),
                friendly_name: "Pump".into(),
                device_class: String::new(),
                state: "off".into(),
                attributes: json!({
                    "area_name": "Garden",
                    "privileged": true,
                    "source": "keel"
                }),
            },
            HomeEntity {
                entity_id: "climate.living_ac".into(),
                domain: "climate".into(),
                friendly_name: "Living AC".into(),
                device_class: String::new(),
                state: "cool".into(),
                attributes: json!({
                    "area_name": "Living Room",
                    "current_temperature": 24.0,
                    "temperature": 22.0,
                    "min_temp": 16.0,
                    "max_temp": 30.0,
                    "target_temp_step": 1.0,
                    "hvac_modes": ["off", "cool", "heat", "auto"],
                    "fan_modes": ["auto", "low", "medium", "high"],
                    "fan_mode": "medium",
                    "swing_modes": ["off", "on"],
                    "swing_mode": "on",
                    "hvac_action": "cooling",
                    "source": "keel"
                }),
            },
            HomeEntity {
                entity_id: "scene.good_night".into(),
                domain: "scene".into(),
                friendly_name: "Good Night".into(),
                device_class: String::new(),
                state: "ready".into(),
                attributes: json!({
                    HM_UUID_ATTR: "SCENE-GOOD-NIGHT-1111",
                    "executability": "partial",
                    "source": "keel"
                }),
            },
            HomeEntity {
                entity_id: "person.alex".into(),
                domain: "person".into(),
                friendly_name: "Alex".into(),
                device_class: String::new(),
                state: "home".into(),
                attributes: json!({ "source": "keel" }),
            },
            HomeEntity {
                entity_id: quack_agent::KEEL_GUEST_MODE_ENTITY_ID.into(),
                domain: "input_boolean".into(),
                friendly_name: "Guest Mode".into(),
                device_class: String::new(),
                state: "off".into(),
                attributes: json!({ "source": "keel" }),
            },
        ]));
        let composite = Arc::new(CompositeHomeAdapter::new(vec![HomeProviderEntry {
            id: "homestack-keel".into(),
            kind: HomeProviderKind::Keel,
            priority: 20,
            adapter: keel_mock,
        }]));
        let (controller, dir) = make_test_controller("keel-projection", composite);

        let proj = controller.build_home_projection("");
        assert_eq!(proj.rooms, vec!["Garden", "Kitchen", "Living Room"]);
        assert!(proj.tiles.iter().any(|t| t.id == "light.living_lamp" && t.level == 70 && t.has_controls));
        assert!(
            proj.tiles.iter().any(|t| t.id == "light.kitchen_relay" && !t.has_controls),
            "binary light must not advertise dimming controls"
        );
        assert!(
            proj.tiles.iter().any(|t| t.id == "button.movie_trigger" && !t.has_controls && t.detail == "Press"),
            "safe Keel stateless button should surface as a 1-tap tile"
        );
        assert!(
            !proj.tiles.iter().any(|t| t.id == "button.esphome_restart"),
            "HA button.* entities must NOT appear as 1-tap Home tiles"
        );
        assert!(proj.tiles.iter().any(|t| t.id == "climate.living_ac" && t.tone == "cool"));
        assert!(proj.scenes.iter().any(|s| s.id == "scene.good_night"));

        // Neutrally named privileged=true entity MUST evaluate Gate::Never for all principals
        // and stay hidden from voice listings (`home.list` / `entity_voice_visible`)!
        assert!(
            !controller
                .runtime
                .ctx
                .safety
                .lock()
                .unwrap()
                .entity_voice_visible("switch.pump", "", "Pump"),
            "privileged=true switch.pump must be hidden from voice listings"
        );
        let priv_voice = controller.tokio_rt.block_on(controller.runtime.invoke(
            CallerPrincipal::FamilyVoice,
            "home.set",
            json!({ "entity_id": "switch.pump", "action": "on" }),
        ));
        assert!(!priv_voice.ok, "privileged=true switch.pump must be denied to FamilyVoice");
        let priv_touch = controller.tokio_rt.block_on(controller.runtime.invoke(
            CallerPrincipal::TouchUi,
            "home.set",
            json!({ "entity_id": "switch.pump", "action": "on" }),
        ));
        assert!(!priv_touch.ok, "privileged=true switch.pump must be denied to TouchUi");

        // HA button.* must be rejected by default TouchUi policy while Keel button.* is allowed.
        let ha_btn = controller.tokio_rt.block_on(controller.runtime.invoke(
            CallerPrincipal::TouchUi,
            "home.set",
            json!({ "entity_id": "button.esphome_restart", "action": "toggle" }),
        ));
        assert!(!ha_btn.ok, "HA button.* must be blocked from default TouchUi allowlist");
        let keel_btn = controller.tokio_rt.block_on(controller.runtime.invoke(
            CallerPrincipal::TouchUi,
            "home.set",
            json!({ "entity_id": "button.movie_trigger", "action": "toggle" }),
        ));
        assert!(keel_btn.ok, "Keel stateless button must be allowed for TouchUi: {}", keel_btn.output);

        // Verify SSE/external state updates advance home_projection_version() so UI redraws!
        let v_before = controller.runtime.ctx.home_projection_version();
        let updated_lamp = HomeEntity {
            entity_id: "light.living_lamp".into(),
            domain: "light".into(),
            friendly_name: "Living Lamp".into(),
            device_class: String::new(),
            state: "off".into(),
            attributes: json!({ "source": "keel" }),
        };
        assert!(controller.runtime.ctx.apply_external_home_state(&updated_lamp));
        let v_after = controller.runtime.ctx.home_projection_version();
        assert_ne!(
            v_before, v_after,
            "apply_external_home_state must advance home_projection_version so project_home_if_changed redraws"
        );

        // Verify TouchUi can toggle Keel Guest Mode through real QuackRuntime policy,
        // while FamilyVoice is blocked when no explicit allowlist is set.
        let guest_touch = controller.tokio_rt.block_on(controller.runtime.invoke(
            CallerPrincipal::TouchUi,
            "home.set",
            json!({ "entity_id": quack_agent::KEEL_GUEST_MODE_ENTITY_ID, "action": "on" }),
        ));
        assert!(guest_touch.ok, "TouchUi must be allowed to toggle guest_mode: {}", guest_touch.output);
        let guest_voice = controller.tokio_rt.block_on(controller.runtime.invoke(
            CallerPrincipal::FamilyVoice,
            "home.set",
            json!({ "entity_id": quack_agent::KEEL_GUEST_MODE_ENTITY_ID, "action": "off" }),
        ));
        assert!(!guest_voice.ok, "FamilyVoice must not mutate unallowlisted guest_mode");

        let entities = controller.runtime.ctx.cached_home_entities();
        let ac = entities.iter().find(|e| e.entity_id == "climate.living_ac").unwrap();
        let sheet = build_home_control_sheet(ac);
        assert!(sheet.open && sheet.on && sheet.available);
        assert_eq!(sheet.hvac_modes, vec!["off", "cool", "heat", "auto"]);
        assert_eq!(sheet.fan_modes, vec!["auto", "low", "medium", "high"]);
        assert_eq!(sheet.swing_modes, vec!["off", "on"]);

        let roster = crate::presence::PresenceRoster::from_entities(
            entities.iter().map(|e| crate::presence::HaEntity {
                entity_id: &e.entity_id,
                state: &e.state,
                friendly_name: Some(&e.friendly_name),
            }),
            &[],
            &crate::presence::PresenceConfig {
                guest_entity: Some(quack_agent::KEEL_GUEST_MODE_ENTITY_ID.into()),
                ..Default::default()
            },
        );
        assert!(roster.anyone_home());
        assert!(
            roster.guest_mode,
            "TouchUi toggled guest_mode ON above and FamilyVoice off was denied"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mid_refresh_sse_event_survives_listing_without_starving_refresh() {
        use quack_agent::state::{HomeAdapter, HomeEntity};
        use std::sync::mpsc;

        struct BlockingListAdapter {
            entered: mpsc::SyncSender<()>,
            release: Mutex<mpsc::Receiver<()>>,
        }
        impl HomeAdapter for BlockingListAdapter {
            fn list_entities(&self) -> Vec<HomeEntity> {
                self.try_list_entities().unwrap_or_default()
            }
            fn try_list_entities(&self) -> Result<Vec<HomeEntity>, String> {
                let _ = self.entered.try_send(());
                let _ = self.release.lock().unwrap().recv_timeout(Duration::from_secs(3));
                Ok(vec![
                    HomeEntity {
                        entity_id: "light.lamp".into(),
                        domain: "light".into(),
                        friendly_name: "Lamp".into(),
                        device_class: String::new(),
                        state: "off".into(),
                        attributes: json!({ "area_name": "Office", "source": "keel" }),
                    },
                    HomeEntity {
                        entity_id: "light.new_from_refresh".into(),
                        domain: "light".into(),
                        friendly_name: "New From Refresh".into(),
                        device_class: String::new(),
                        state: "on".into(),
                        attributes: json!({ "area_name": "Office", "source": "keel" }),
                    },
                ])
            }
            fn get_entity(&self, _id: &str) -> Option<HomeEntity> {
                None
            }
            fn set_entity(&self, _id: &str, _a: &str, _p: &Value) -> Result<HomeEntity, String> {
                Err("unused".into())
            }
            fn activate_scene(&self, _s: &str) -> Result<HomeEntity, String> {
                Err("unused".into())
            }
        }

        let (entered_tx, entered_rx) = mpsc::sync_channel(4);
        let (release_tx, release_rx) = mpsc::sync_channel(4);
        let adapter: Arc<dyn HomeAdapter> = Arc::new(BlockingListAdapter {
            entered: entered_tx,
            release: Mutex::new(release_rx),
        });
        let dir = tempfile::tempdir().unwrap();
        let mut rt_cfg = QuackRuntimeConfig::new(dir.path().to_path_buf());
        rt_cfg.home_adapter = Some(adapter);
        // Standalone QuackRuntime (no background start_home_refresh worker racing the channels).
        let runtime = QuackRuntime::new(rt_cfg).unwrap();

        // Seed the initial snapshot once so apply_external_home_state has a live snapshot.
        let _ = release_tx.send(());
        let seeded = runtime.ctx.home_entities_cached(Duration::ZERO);
        assert_eq!(seeded.len(), 2);
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("initial seed entered try_list_entities");

        // Start a fresh full refresh on a worker thread; wait until it enters try_list_entities.
        let ctx_bg = Arc::clone(&runtime.ctx);
        let refresh_thread = std::thread::spawn(move || ctx_bg.home_entities_cached(Duration::ZERO));
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("refresh should enter try_list_entities");

        // While the full refresh is in flight, an SSE delta turns light.lamp ON.
        let v_before = runtime.ctx.home_projection_version();
        let sse_lamp = HomeEntity {
            entity_id: "light.lamp".into(),
            domain: "light".into(),
            friendly_name: "Lamp".into(),
            device_class: String::new(),
            state: "on".into(),
            attributes: json!({ "source": "keel" }),
        };
        assert!(runtime.ctx.apply_external_home_state(&sse_lamp));
        assert_ne!(runtime.ctx.home_projection_version(), v_before);

        // Release the slower listing (which still carried light.lamp = "off").
        let _ = release_tx.send(());
        let final_ents = refresh_thread.join().unwrap();

        // 1. Refresh was NOT starved: new entity from listing is present and refresh succeeded.
        assert!(!runtime.ctx.home_refresh_failed());
        assert!(final_ents.iter().any(|e| e.entity_id == "light.new_from_refresh"));
        // 2. Mid-refresh SSE delta survived (was NOT overwritten back to stale "off") and kept room!
        let lamp = final_ents.iter().find(|e| e.entity_id == "light.lamp").unwrap();
        assert_eq!(lamp.state, "on");
        assert_eq!(lamp.attributes["area_name"], "Office");
    }
}
