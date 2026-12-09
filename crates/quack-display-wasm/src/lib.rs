// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Project Quack Slint-WASM frontend (`CompanionWindow` on WebGL2 `femtovg`).
//!
//! Compiles the exact ThinkSmart View `.slint` component tree (`crates/spike-ui/ui/companion.slint`)
//! and bridges its properties and interactive callbacks to `quack-agent`'s LAN HTTP Companion API
//! (`/api/display/snapshot`, `/api/tool`, `/api/pair/*`).

#![allow(clippy::all)]

use std::cell::RefCell;

use serde::Deserialize;
use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};
use wasm_bindgen::prelude::*;

include!(concat!(env!("OUT_DIR"), "/companion.rs"));

thread_local! {
    static ACTIVE_UI: RefCell<Option<slint::Weak<CompanionWindow>>> = const { RefCell::new(None) };
    static PENDING_PAIR_REQUEST_ID: RefCell<String> = const { RefCell::new(String::new()) };
}

fn emit_js_action(kind: &str, payload: &serde_json::Value) {
    let Some(win) = web_sys::window() else {
        return;
    };
    let Ok(func_val) = js_sys::Reflect::get(&win, &JsValue::from_str("__quackAction")) else {
        return;
    };
    let Ok(func) = func_val.dyn_into::<js_sys::Function>() else {
        return;
    };
    let payload_str = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    let _ = func.call2(
        &JsValue::NULL,
        &JsValue::from_str(kind),
        &JsValue::from_str(&payload_str),
    );
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct DisplaySnapshot {
    unit_name: String,
    version: String,
    palette: String,
    focus_mode: String,
    focus_subtitle: String,
    clock_face: String,
    clock_24h: bool,
    clock_show_date: bool,
    speech_pace: String,
    volume: i32,
    brightness: i32,
    ha_configured: bool,
    ha_status: String,
    calendar_status: String,
    airplay_status: String,
    api_usage_summary: String,
    api_usage_has_budget: bool,
    api_usage_budget_progress: f32,
    api_usage_over_budget: bool,
    companion_address: String,
    companion_paired_count: i32,
    companion_linked_count: i32,
    companion_status: String,
    companion_pending_open: bool,
    companion_pending_device: String,
    companion_pending_code: String,
    companion_pending_request_id: String,
    screensaver_active: bool,
    screensaver_enabled: bool,
    screensaver_summary: String,
    calendar_glance_shown: bool,
    calendar_glance_kind: String,
    calendar_glance_title: String,
    calendar_glance_when: String,
    weather: Option<WeatherPayload>,
    timers: Vec<TimerPayload>,
    alarms: Vec<AlarmPayload>,
    sounds: Vec<SoundPackPayload>,
    home_tiles: Vec<HomeTilePayload>,
    home_scenes: Vec<HomeScenePayload>,
    home_rooms: Vec<String>,
    music: MusicPayload,
    youtube: YouTubePayload,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WeatherPayload {
    ready: bool,
    location: String,
    condition_kind: String,
    condition_label: String,
    is_day: bool,
    temperature: String,
    high_low: String,
    summary: String,
    feels_like: String,
    humidity: String,
    wind: String,
    uv_sun: String,
    hourly: Vec<WeatherHourPayload>,
    daily: Vec<WeatherDayPayload>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WeatherHourPayload {
    detail: String,
    time: String,
    kind: String,
    temp: String,
    precip: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WeatherDayPayload {
    sunlight: String,
    condition: String,
    rain: String,
    date: String,
    day: String,
    kind: String,
    precip: String,
    low: String,
    high: String,
    low_frac: f32,
    high_frac: f32,
    show_current_dot: bool,
    current_frac: f32,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct TimerPayload {
    id: String,
    name: String,
    detail: String,
    left: String,
    remaining: f32,
    paused: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct AlarmPayload {
    id: i32,
    time: String,
    days: String,
    on: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SoundPackPayload {
    id: String,
    title: String,
    subtitle: String,
    pinned: bool,
    generated: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct HomeTilePayload {
    id: String,
    name: String,
    room: String,
    kind: String,
    tone: String,
    on: bool,
    level: i32,
    detail: String,
    available: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct HomeScenePayload {
    id: String,
    name: String,
    icon_kind: String,
    active: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct MusicPayload {
    playing: bool,
    title: String,
    artist: String,
    album: String,
    source: String,
    progress_ms: i32,
    duration_ms: i32,
    sleep_timer_mins: i32,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct YouTubePayload {
    playing: bool,
    paused: bool,
    current_title: String,
    current_channel: String,
    position: String,
    duration: String,
    progress: f32,
    videos: Vec<YouTubeVideoPayload>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct YouTubeVideoPayload {
    id: String,
    title: String,
    channel: String,
    duration: String,
}

fn normalize_palette(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "alabaster" => "alabaster",
        "lagoon" => "lagoon",
        "night" => "night",
        _ => "citrus",
    }
}

fn normalize_day_accent(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "alabaster" => "alabaster",
        "lagoon" => "lagoon",
        _ => "citrus",
    }
}

fn wire_callbacks(ui: &CompanionWindow) {
    let weak = ui.as_weak();
    ui.on_app_opened(move |app| {
        let app_s: String = app.into();
        if app_s == "sounds"
            && let Some(u) = weak.upgrade()
        {
            u.set_page("sounds-library".into());
        }
        emit_js_action("app_opened", &serde_json::json!({ "app": app_s }));
    });

    let weak = ui.as_weak();
    ui.on_palette_selected(move |palette| {
        let norm = normalize_palette(&palette);
        if let Some(u) = weak.upgrade() {
            if norm != "night" {
                u.set_accent_preset(normalize_day_accent(norm).into());
            }
            // Always set `palette` AFTER `accent-preset` because `changed accent-preset` in
            // companion.slint resets `palette` to the daytime accent.
            u.set_palette(norm.into());
            u.set_night(norm == "night");
        }
        if norm == "night" {
            emit_js_action(
                "tool",
                &serde_json::json!({ "tool": "focus.set", "args": { "mode": "sleep" } }),
            );
        } else {
            emit_js_action(
                "tool",
                &serde_json::json!({ "tool": "settings.patch", "args": { "accent": norm } }),
            );
        }
    });

    ui.on_focus_changed(move |mode| {
        let m: String = mode.into();
        let api_mode = match m.as_str() {
            "quiet" | "dnd" => "do_not_disturb",
            other => other,
        };
        emit_js_action(
            "tool",
            &serde_json::json!({ "tool": "focus.set", "args": { "mode": api_mode } }),
        );
    });

    ui.on_quack_clock_face_changed(move |face| {
        let f: String = face.into();
        let api_face = match f.as_str() {
            "minimal" => "mint_light",
            other => other,
        };
        emit_js_action(
            "tool",
            &serde_json::json!({ "tool": "settings.patch", "args": { "clock_face": api_face } }),
        );
    });

    ui.on_quack_speech_pace_changed(move |pace| {
        let p: String = pace.into();
        let numeric_pace = match p.as_str() {
            "slow" => 0.85_f64,
            "fast" => 1.15_f64,
            _ => 1.0_f64,
        };
        emit_js_action(
            "tool",
            &serde_json::json!({ "tool": "settings.patch", "args": { "speech_pace": numeric_pace } }),
        );
    });

    ui.on_quack_settings_undo(move || {
        emit_js_action(
            "tool",
            &serde_json::json!({ "tool": "settings.undo", "args": {} }),
        );
    });

    ui.on_quack_timer_created(move |secs| {
        let mins = (secs / 60).max(1);
        emit_js_action(
            "tool",
            &serde_json::json!({
                "tool": "timer.set",
                "args": { "duration_secs": secs, "label": format!("{mins} min") }
            }),
        );
    });

    ui.on_timer_start(move |secs| {
        let mins = (secs / 60).max(1);
        emit_js_action(
            "tool",
            &serde_json::json!({
                "tool": "timer.set",
                "args": { "duration_secs": secs, "label": format!("{mins} min") }
            }),
        );
    });

    ui.on_timer_pause(move |id| {
        let id_s: String = id.into();
        emit_js_action(
            "tool",
            &serde_json::json!({ "tool": "timer.pause", "args": { "id": id_s } }),
        );
    });

    ui.on_timer_cancel(move |id| {
        let id_s: String = id.into();
        emit_js_action(
            "tool",
            &serde_json::json!({ "tool": "timer.cancel", "args": { "id": id_s } }),
        );
    });

    ui.on_quack_timer_cancel(move |id| {
        let id_s: String = id.into();
        emit_js_action(
            "tool",
            &serde_json::json!({ "tool": "timer.cancel", "args": { "id": id_s } }),
        );
    });

    ui.on_quack_timer_modified(move |id, action| {
        let id_s: String = id.into();
        let act: String = action.into();
        let payload = match act.as_str() {
            "extend" | "add60" | "+1m" | "add_minute" => serde_json::json!({
                "tool": "timer.add_secs",
                "args": { "id": id_s, "seconds": 60 }
            }),
            "pause" => serde_json::json!({ "tool": "timer.pause", "args": { "id": id_s } }),
            "resume" => serde_json::json!({ "tool": "timer.resume", "args": { "id": id_s } }),
            "cancel" | "delete" | "stop" => {
                serde_json::json!({ "tool": "timer.cancel", "args": { "id": id_s } })
            }
            _ => return,
        };
        emit_js_action("tool", &payload);
    });

    ui.on_alarm_save(move |hour, minute, _days_mask| {
        let time = format!("{hour:02}:{minute:02}");
        emit_js_action(
            "tool",
            &serde_json::json!({ "tool": "alarm.set", "args": { "time": time } }),
        );
    });

    ui.on_alarm_toggled(move |id, on| {
        emit_js_action(
            "tool",
            &serde_json::json!({ "tool": "alarm.toggle", "args": { "id": id.to_string(), "enabled": on } }),
        );
    });

    ui.on_alarm_delete(move |id| {
        emit_js_action(
            "tool",
            &serde_json::json!({ "tool": "alarm.cancel", "args": { "id": id.to_string() } }),
        );
    });

    ui.on_sounds_pack_opened(move |id| {
        let id_s: String = id.into();
        emit_js_action(
            "tool",
            &serde_json::json!({ "tool": "sounds.play", "args": { "subject": id_s } }),
        );
    });

    let weak = ui.as_weak();
    ui.on_sounds_pin_toggled(move |id| {
        let id_s: String = id.into();
        let mut currently_pinned = false;
        if let Some(u) = weak.upgrade() {
            let model = u.get_sounds_library_packs();
            for row in model.iter() {
                if row.id.as_str() == id_s.as_str() {
                    currently_pinned = row.pinned;
                    break;
                }
            }
        }
        emit_js_action(
            "tool",
            &serde_json::json!({ "tool": "sounds.pin", "args": { "id": id_s, "pinned": !currently_pinned } }),
        );
    });

    ui.on_sounds_stop(move || {
        emit_js_action(
            "tool",
            &serde_json::json!({ "tool": "sounds.close", "args": {} }),
        );
    });

    let weak = ui.as_weak();
    ui.on_sounds_back(move || {
        if let Some(u) = weak.upgrade() {
            u.set_sounds_fullbleed(false);
            u.set_page("home".into());
        }
        emit_js_action(
            "tool",
            &serde_json::json!({ "tool": "sounds.close", "args": {} }),
        );
    });

    ui.on_music_toggle(move || {
        emit_js_action(
            "tool",
            &serde_json::json!({ "tool": "music.control", "args": { "action": "toggle" } }),
        );
    });
    ui.on_music_next(move || {
        emit_js_action(
            "tool",
            &serde_json::json!({ "tool": "music.control", "args": { "action": "next" } }),
        );
    });
    ui.on_music_previous(move || {
        emit_js_action(
            "tool",
            &serde_json::json!({ "tool": "music.control", "args": { "action": "previous" } }),
        );
    });
    ui.on_airplay_stop(move || {
        emit_js_action(
            "tool",
            &serde_json::json!({ "tool": "music.control", "args": { "action": "stop" } }),
        );
    });

    let weak = ui.as_weak();
    ui.on_talk_clicked(move || {
        if let Some(u) = weak.upgrade() {
            u.set_voice_tool_ok(true);
            u.set_voice_tool_undo_shown(false);
            u.set_voice_tool_text("Satellite Display · Use Phone Companion or ThinkSmart for Voice".into());
        }
        emit_js_action("voice_tapped", &serde_json::json!({}));
    });

    let weak = ui.as_weak();
    ui.on_close_receipt(move || {
        if let Some(u) = weak.upgrade() {
            u.set_voice_tool_text("".into());
        }
    });

    let weak = ui.as_weak();
    ui.on_quack_companion_open_requested(move || {
        if let Some(u) = weak.upgrade() {
            u.set_quack_companion_open(true);
        }
        emit_js_action("companion_open", &serde_json::json!({}));
    });

    let weak = ui.as_weak();
    ui.on_quack_companion_close_requested(move || {
        if let Some(u) = weak.upgrade() {
            u.set_quack_companion_open(false);
        }
    });

    ui.on_quack_companion_approve_pairing(move || {
        let req_id = PENDING_PAIR_REQUEST_ID.with(|r| r.borrow().clone());
        if !req_id.is_empty() {
            emit_js_action("companion_approve", &serde_json::json!({ "request_id": req_id }));
        }
    });

    ui.on_quack_companion_deny_pairing(move || {
        let req_id = PENDING_PAIR_REQUEST_ID.with(|r| r.borrow().clone());
        if !req_id.is_empty() {
            emit_js_action("companion_deny", &serde_json::json!({ "request_id": req_id }));
        }
    });

    ui.on_quack_screensaver_preview(move || {
        emit_js_action(
            "tool",
            &serde_json::json!({ "tool": "screensaver.start", "args": {} }),
        );
    });

    let weak = ui.as_weak();
    ui.on_quack_screensaver_exit(move || {
        if let Some(u) = weak.upgrade() {
            u.set_quack_screensaver_active(false);
        }
        emit_js_action(
            "tool",
            &serde_json::json!({ "tool": "screensaver.stop", "args": {} }),
        );
    });

    let weak = ui.as_weak();
    ui.on_quack_weather_back(move || {
        if let Some(u) = weak.upgrade() {
            u.set_page("home".into());
        }
    });

    ui.on_quack_weather_engaged(move || {
        emit_js_action("refresh_weather", &serde_json::json!({}));
    });
}

#[wasm_bindgen]
pub fn start_quack_display(initial_palette: &str) -> Result<(), JsValue> {
    let ui = CompanionWindow::new().map_err(|e| JsValue::from_str(&format!("slint init: {e}")))?;
    let pal = normalize_palette(initial_palette);
    ui.set_gpu_renderer(true);
    ui.set_accent_preset(normalize_day_accent(pal).into());
    ui.set_palette(pal.into());
    ui.set_night(pal == "night");
    ui.set_quack_voice_configured(true);
    ui.set_phrase_idle("Quack Satellite Display".into());
    ui.set_page("home".into());
    wire_callbacks(&ui);

    ACTIVE_UI.with(|slot| {
        *slot.borrow_mut() = Some(ui.as_weak());
    });

    ui.run()
        .map_err(|e| JsValue::from_str(&format!("slint run: {e}")))
}

#[wasm_bindgen]
pub fn tick_clock(hh: &str, mm: &str, clock_str: &str, date_str: &str) {
    ACTIVE_UI.with(|slot| {
        if let Some(ui) = slot.borrow().as_ref().and_then(|w| w.upgrade()) {
            ui.set_clock_hours(hh.into());
            ui.set_clock_minutes(mm.into());
            ui.set_clock(clock_str.into());
            ui.set_date(date_str.into());
        }
    });
}

#[wasm_bindgen]
pub fn apply_display_snapshot(json: &str) -> Result<(), JsValue> {
    let snap: DisplaySnapshot = serde_json::from_str(json)
        .map_err(|e| JsValue::from_str(&format!("invalid snapshot JSON: {e}")))?;

    ACTIVE_UI.with(|slot| {
        let Some(ui) = slot.borrow().as_ref().and_then(|w| w.upgrade()) else {
            return;
        };

        let day_accent = normalize_day_accent(&snap.palette);
        let pal = if snap.focus_mode == "sleep" {
            "night"
        } else {
            normalize_palette(&snap.palette)
        };
        ui.set_accent_preset(day_accent.into());
        ui.set_palette(pal.into());
        ui.set_night(pal == "night");
        ui.set_dnd(snap.focus_mode == "do_not_disturb" || snap.focus_mode == "sleep");
        ui.set_quack_focus_mode(snap.focus_mode.as_str().into());
        ui.set_quack_focus_subtitle(snap.focus_subtitle.as_str().into());

        if !snap.clock_face.is_empty() {
            ui.set_clock_face(snap.clock_face.as_str().into());
        }
        ui.set_clock_24h(snap.clock_24h);
        ui.set_clock_show_date(snap.clock_show_date);
        if !snap.speech_pace.is_empty() {
            ui.set_quack_speech_pace(snap.speech_pace.as_str().into());
        }
        ui.set_quack_volume(snap.volume.clamp(0, 100));
        ui.set_quack_brightness(snap.brightness.clamp(10, 100));
        if !snap.version.is_empty() {
            ui.set_version(snap.version.as_str().into());
        }

        ui.set_ha_configured(snap.ha_configured);
        ui.set_quack_ha_status(snap.ha_status.as_str().into());
        ui.set_home_connection(if snap.ha_configured {
            "connected".into()
        } else {
            "unconfigured".into()
        });
        ui.set_quack_calendar_status(snap.calendar_status.as_str().into());
        ui.set_quack_airplay_status(snap.airplay_status.as_str().into());
        ui.set_quack_api_usage_summary(snap.api_usage_summary.as_str().into());
        ui.set_quack_api_usage_has_budget(snap.api_usage_has_budget);
        ui.set_quack_api_usage_budget_progress(snap.api_usage_budget_progress.clamp(0.0, 1.0));
        ui.set_quack_api_usage_over_budget(snap.api_usage_over_budget);

        ui.set_quack_companion_address(snap.companion_address.as_str().into());
        ui.set_quack_companion_paired_count(snap.companion_paired_count);
        ui.set_quack_companion_linked_count(snap.companion_linked_count);
        if !snap.companion_status.is_empty() {
            ui.set_quack_companion_status(snap.companion_status.as_str().into());
        }
        PENDING_PAIR_REQUEST_ID.with(|r| {
            *r.borrow_mut() = snap.companion_pending_request_id.clone();
        });
        ui.set_quack_companion_pending_open(snap.companion_pending_open);
        ui.set_quack_companion_pending_device(snap.companion_pending_device.as_str().into());
        ui.set_quack_companion_pending_code(snap.companion_pending_code.as_str().into());

        ui.set_quack_screensaver_active(snap.screensaver_active);
        ui.set_quack_screensaver_enabled(snap.screensaver_enabled);
        ui.set_quack_screensaver_summary(snap.screensaver_summary.as_str().into());

        ui.set_calendar_glance_shown(snap.calendar_glance_shown);
        ui.set_calendar_glance_kind(snap.calendar_glance_kind.as_str().into());
        ui.set_calendar_glance_title(snap.calendar_glance_title.as_str().into());
        ui.set_calendar_glance_when(snap.calendar_glance_when.as_str().into());

        if let Some(w) = snap.weather {
            ui.set_weather_shown(w.ready);
            ui.set_quack_weather_ready(w.ready);
            ui.set_weather_kind(w.condition_kind.as_str().into());
            ui.set_weather_condition(w.condition_label.as_str().into());
            ui.set_temperature(w.temperature.as_str().into());
            ui.set_quack_weather_location(w.location.as_str().into());
            ui.set_quack_weather_condition_kind(w.condition_kind.as_str().into());
            ui.set_quack_weather_condition_label(w.condition_label.as_str().into());
            ui.set_quack_weather_is_day(w.is_day);
            ui.set_quack_weather_temperature(w.temperature.as_str().into());
            ui.set_quack_weather_high_low(w.high_low.as_str().into());
            ui.set_quack_weather_summary(w.summary.as_str().into());
            ui.set_quack_weather_feels_like(w.feels_like.as_str().into());
            ui.set_quack_weather_humidity(w.humidity.as_str().into());
            ui.set_quack_weather_wind(w.wind.as_str().into());
            ui.set_quack_weather_uv_sun(w.uv_sun.as_str().into());
            let hourly: Vec<QuackWeatherHour> = w
                .hourly
                .into_iter()
                .map(|h| QuackWeatherHour {
                    detail: h.detail.into(),
                    time: h.time.into(),
                    kind: h.kind.into(),
                    temp: h.temp.into(),
                    precip: h.precip.into(),
                })
                .collect();
            ui.set_quack_weather_hourly(ModelRc::new(VecModel::from(hourly)));
            let daily: Vec<QuackWeatherDay> = w
                .daily
                .into_iter()
                .map(|d| QuackWeatherDay {
                    sunlight: d.sunlight.into(),
                    condition: d.condition.into(),
                    rain: d.rain.into(),
                    date: d.date.into(),
                    day: d.day.into(),
                    kind: d.kind.into(),
                    precip: d.precip.into(),
                    low: d.low.into(),
                    high: d.high.into(),
                    low_frac: d.low_frac,
                    high_frac: d.high_frac,
                    show_current_dot: d.show_current_dot,
                    current_frac: d.current_frac,
                })
                .collect();
            ui.set_quack_weather_daily(ModelRc::new(VecModel::from(daily)));
        }

        let timer_rows: Vec<TimerRow> = snap
            .timers
            .iter()
            .map(|t| TimerRow {
                id: t.id.as_str().into(),
                name: t.name.as_str().into(),
                detail: t.detail.as_str().into(),
                left: t.left.as_str().into(),
                remaining: t.remaining,
                paused: t.paused,
            })
            .collect();
        let glance_text = snap
            .timers
            .first()
            .map(|t| format!("{} · {}", t.name, t.left))
            .unwrap_or_default();
        let cards: Vec<CardRow> = snap
            .timers
            .iter()
            .take(2)
            .map(|t| CardRow {
                kind: "timer".into(),
                title: t.name.as_str().into(),
                text: t.detail.as_str().into(),
                left: t.left.as_str().into(),
                remaining: t.remaining,
                paused: t.paused,
            })
            .collect();
        ui.set_timer_rows(ModelRc::new(VecModel::from(Vec::<TimerRow>::new())));
        ui.set_quack_timer_rows(ModelRc::new(VecModel::from(timer_rows)));
        ui.set_active_timer_glance_text(glance_text.into());
        ui.set_cards(ModelRc::new(VecModel::from(cards)));

        let alarm_rows: Vec<AlarmRow> = snap
            .alarms
            .into_iter()
            .map(|a| AlarmRow {
                id: a.id,
                time: a.time.into(),
                days: a.days.into(),
                on: a.on,
            })
            .collect();
        ui.set_alarm_rows(ModelRc::new(VecModel::from(alarm_rows)));

        let sound_tiles: Vec<SoundPackTile> = snap
            .sounds
            .into_iter()
            .map(|s| SoundPackTile {
                id: s.id.into(),
                title: s.title.into(),
                subtitle: s.subtitle.into(),
                thumb: Image::default(),
                pinned: s.pinned,
                generated: s.generated,
                generating: false,
                stage: SharedString::default(),
                progress: 0.0,
                just_settled: false,
            })
            .collect();
        ui.set_sounds_library_packs(ModelRc::new(VecModel::from(sound_tiles)));

        let home_tiles: Vec<MintDevice> = snap
            .home_tiles
            .into_iter()
            .map(|d| MintDevice {
                id: d.id.into(),
                name: d.name.into(),
                room: d.room.into(),
                kind: d.kind.into(),
                tone: d.tone.into(),
                on: d.on,
                level: d.level,
                detail: d.detail.into(),
                available: d.available,
                pending: false,
                has_controls: d.level >= 0,
            })
            .collect();
        ui.set_home_tiles(ModelRc::new(VecModel::from(home_tiles)));

        let home_scenes: Vec<MintScene> = snap
            .home_scenes
            .into_iter()
            .map(|sc| MintScene {
                id: sc.id.into(),
                name: sc.name.into(),
                icon_kind: sc.icon_kind.into(),
                active: sc.active,
            })
            .collect();
        ui.set_home_scenes(ModelRc::new(VecModel::from(home_scenes)));

        let home_rooms: Vec<MintRoom> = snap
            .home_rooms
            .into_iter()
            .map(|r| MintRoom {
                id: r.as_str().into(),
                name: r.into(),
            })
            .collect();
        ui.set_home_rooms(ModelRc::new(VecModel::from(home_rooms)));

        ui.set_music_playing(snap.music.playing);
        ui.set_music_title(snap.music.title.as_str().into());
        ui.set_music_artist(snap.music.artist.as_str().into());
        ui.set_music_album(snap.music.album.as_str().into());
        ui.set_music_source(snap.music.source.as_str().into());
        ui.set_airplay_device_name(if snap.unit_name.is_empty() {
            "Quack Display".into()
        } else {
            snap.unit_name.as_str().into()
        });
        ui.set_airplay_progress_ms(snap.music.progress_ms);
        ui.set_airplay_duration_ms(snap.music.duration_ms);
        ui.set_airplay_sleep_timer_mins(snap.music.sleep_timer_mins);

        ui.set_youtube_playing(snap.youtube.playing);
        ui.set_youtube_paused(snap.youtube.paused);
        ui.set_youtube_current_title(snap.youtube.current_title.as_str().into());
        ui.set_youtube_current_channel(snap.youtube.current_channel.as_str().into());
        ui.set_youtube_position(snap.youtube.position.as_str().into());
        ui.set_youtube_duration(snap.youtube.duration.as_str().into());
        ui.set_youtube_progress(snap.youtube.progress);
        let yt_rows: Vec<YouTubeVideoRow> = snap
            .youtube
            .videos
            .into_iter()
            .map(|v| YouTubeVideoRow {
                id: v.id.into(),
                title: v.title.into(),
                channel: v.channel.into(),
                duration: v.duration.into(),
                thumb: Image::default(),
            })
            .collect();
        ui.set_youtube_videos(ModelRc::new(VecModel::from(yt_rows)));
    });

    Ok(())
}

#[wasm_bindgen]
pub fn set_companion_qr_rgba(width: u32, height: u32, rgba: &[u8]) {
    let expected = (width as usize).saturating_mul(height as usize).saturating_mul(4);
    if width == 0 || height == 0 || rgba.len() != expected {
        return;
    }
    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba, width, height);
    ACTIVE_UI.with(|slot| {
        if let Some(ui) = slot.borrow().as_ref().and_then(|w| w.upgrade()) {
            ui.set_quack_companion_qr_image(Image::from_rgba8(buf));
        }
    });
}

#[wasm_bindgen]
pub fn set_screensaver_slide_rgba(
    slot_idx: i32,
    width: u32,
    height: u32,
    rgba: &[u8],
    caption: &str,
    album: &str,
) {
    let expected = (width as usize).saturating_mul(height as usize).saturating_mul(4);
    if width == 0 || height == 0 || rgba.len() != expected {
        return;
    }
    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba, width, height);
    let slide = ScreensaverSlideSlot {
        image: Image::from_rgba8(buf),
        image_secondary: Image::default(),
        diptych: false,
        caption: caption.into(),
        album_label: album.into(),
        memory_badge: SharedString::default(),
        focal_x: 0.5,
        focal_y: 0.35,
        focal_x_secondary: 0.5,
        focal_y_secondary: 0.35,
        start_scale: 1.0,
        end_scale: 1.04,
        start_x: 0.0,
        end_x: 0.0,
        start_y: 0.0,
        end_y: 0.0,
    };
    ACTIVE_UI.with(|slot| {
        if let Some(ui) = slot.borrow().as_ref().and_then(|w| w.upgrade()) {
            if slot_idx == 0 {
                ui.set_quack_screensaver_slot_a(slide);
                ui.set_quack_screensaver_active_slot(0);
            } else {
                ui.set_quack_screensaver_slot_b(slide);
                ui.set_quack_screensaver_active_slot(1);
            }
            ui.set_quack_screensaver_slide_gen(ui.get_quack_screensaver_slide_gen().wrapping_add(1));
        }
    });
}
