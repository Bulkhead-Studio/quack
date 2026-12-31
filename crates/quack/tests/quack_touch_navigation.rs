// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

#![cfg(feature = "qa")]

#[path = "support/appliance_harness.rs"]
mod appliance_harness;

use std::time::Duration;

use appliance_harness::Appliance;
use quack::core::{CoreEvent, UiCommand, UiEvent};
use quack::timers::{TimerView, format_left, now_unix};
use quack::ui::Screen;
use serde_json::json;
use slint::platform::{PointerEventButton, WindowEvent};
use slint::Model as _;

const ANIMATE: Duration = Duration::from_millis(420);

fn element_center(
    app: &Appliance,
    desc: &str,
    pred: impl Fn(&serde_json::Value) -> bool,
) -> [f32; 2] {
    let (tree, _) = app.ui.screen.qa_ui_tree();
    let el = tree["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| pred(e))
        .unwrap_or_else(|| panic!("missing UI element: {desc}"));
    let center = el["center"].as_array().unwrap();
    [
        center[0].as_f64().unwrap() as f32,
        center[1].as_f64().unwrap() as f32,
    ]
}

fn button_center(app: &Appliance, label: &str) -> [f32; 2] {
    element_center(app, label, |e| e["role"] == "Button" && e["label"] == label)
}

#[test]
fn test_quack_timer_projection_keeps_native_core_timer_rows() {
    let mut app = Appliance::new(false);
    app.core_tx
        .send(CoreEvent::Ui(UiEvent::TimerStart(
            3600,
            Some("Native core timer".into()),
        )))
        .unwrap();
    app.tick();
    assert_eq!(app.ui.screen.get_timer_rows().row_count(), 1);

    app.call("timer.set", json!({"duration_secs": 3600, "label": "Agent timer"}));
    app.tick();

    assert_eq!(app.ui.screen.get_timer_rows().row_count(), 1);
    assert_eq!(app.ui.screen.get_quack_timer_rows().row_count(), 1);
    assert_eq!(app.ui.screen.qa_snapshot()["timer_count"], 2);
}

#[test]
fn test_portrait_timer_list_and_dialog_touch_targets() {
    let mut app = Appliance::new(false);
    app.core_tx
        .send(CoreEvent::Ui(UiEvent::TimerStart(
            3600,
            Some("Native timer".into()),
        )))
        .unwrap();
    app.call(
        "timer.set",
        json!({"duration_secs": 3600, "label": "Agent timer"}),
    );
    app.app("timers");
    app.settle(ANIMATE);

    let landscape = app.ui.screen.qa_ui_tree().0;
    let landscape_rows: Vec<_> = landscape["elements"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|el| el["type"] == "TimerLine")
        .collect();
    assert!(!landscape_rows.is_empty());
    // Quiet Hardware Timers page centers an 880px column inside the 32..1248 Flickable (x=200).
    assert!(
        landscape_rows
            .iter()
            .all(|el| el["bounds"][0] == 200.0 && el["bounds"][2] == 880.0),
        "unexpected landscape timer row bounds: {landscape_rows:?}"
    );

    app.call("display.orientation_set", json!({"mode": "portrait"}));
    app.app("timers");
    app.settle(ANIMATE);
    let bounds = |el: &serde_json::Value| -> [f32; 4] {
        serde_json::from_value(el["bounds"].clone()).unwrap()
    };
    let fits = |el: &serde_json::Value| {
        let [x, y, w, h] = bounds(el);
        x >= 0.0 && y >= 0.0 && x + w <= 800.0 && y + h <= 1280.0
    };
    let tree = app.ui.screen.qa_ui_tree().0;
    let elements = tree["elements"].as_array().unwrap();
    let header = elements
        .iter()
        .find(|el| el["type"] == "QuackPageHeader")
        .expect("missing portrait QuackPageHeader on Timers page");
    assert!(fits(header), "portrait page header outside viewport: {header}");
    let new_timer = elements
        .iter()
        .find(|el| el["label"] == "New timer")
        .expect("missing portrait New timer header action");
    assert!(fits(new_timer), "portrait New timer action outside viewport: {new_timer}");
    let mut row_y = Vec::new();
    for row in elements.iter().filter(|el| el["type"] == "TimerLine") {
        assert!(fits(row), "portrait timer row outside viewport: {row}");
        let [_, y, _, _] = bounds(row);
        if !row_y.contains(&y) {
            row_y.push(y);
        }
    }
    assert_eq!(row_y.len(), 2);

    let tap_label = |app: &mut Appliance, label: &str| {
        let tree = app.ui.screen.qa_ui_tree().0;
        let target = tree["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|el| el["label"] == label)
            .unwrap_or_else(|| panic!("missing portrait {label} control"));
        assert!(fits(target), "portrait {label} outside viewport: {target}");
        let center: [f32; 2] = serde_json::from_value(target["center"].clone()).unwrap();
        app.gesture(&[center]);
        app.settle(ANIMATE);
    };

    // A countdown update during the press must preserve the Cancel touch target.
    for (remaining, undo, agent_timer) in [(1, true, false), (1, false, false), (0, false, true)] {
        let tree = app.ui.screen.qa_ui_tree().0;
        let elements = tree["elements"].as_array().unwrap();
        let row = elements.iter().find(|el| el["type"] == "TimerLine").unwrap();
        let [_, row_y, _, row_h] = bounds(row);
        let cancel = elements
            .iter()
            .find(|el| {
                if el["id"] != "GlyphButton::touch" {
                    return false;
                }
                let [_, y, _, h] = bounds(el);
                y >= row_y && y + h <= row_y + row_h
            })
            .unwrap();
        assert!(fits(cancel), "portrait cancel outside viewport: {cancel}");
        let center: [f32; 2] = serde_json::from_value(cancel["center"].clone()).unwrap();
        let position = slint::LogicalPosition::new(center[0], center[1]);
        let button = PointerEventButton::Left;
        let countdown = |app: &Appliance| {
            let rows = if agent_timer {
                app.ui.screen.get_quack_timer_rows()
            } else {
                app.ui.screen.get_timer_rows()
            };
            rows.row_data(0).unwrap().left
        };
        let before = countdown(&app);
        let window = app.ui.screen.window();
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        if !agent_timer {
            // The in-process harness handles Core events but does not run its
            // one-second clock. Deliver the same update as the native clock.
            let row = app.ui.screen.get_timer_rows().row_data(0).unwrap();
            let seconds_left = if undo { 3599.0 } else { 3598.0 };
            app.ui.apply(UiCommand::Timers(vec![TimerView {
                id: row.id.to_string(),
                name: row.name.to_string(),
                left: format_left(seconds_left),
                fraction: (seconds_left / 3600.0) as f32,
                paused: false,
                due_unix: now_unix() + seconds_left,
            }]));
        }
        assert!(
            app.wait(Duration::from_secs(2), |a| countdown(a) != before),
            "countdown did not update while Cancel was pressed"
        );
        let _ = app.ui.screen.window().take_snapshot();
        app.ui
            .screen
            .window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
        assert!(app.wait(Duration::from_secs(2), |a| a.snap()["timer_count"] == remaining));
        if undo {
            tap_label(&mut app, "Undo");
            assert_eq!(app.snap()["timer_count"], 2);
        }
    }

    // New timer stays reachable from the empty list and Start fits inside the portrait dialog.
    tap_label(&mut app, "New timer");
    tap_label(&mut app, "Start");
    assert_eq!(app.snap()["timer_count"], 1);
}

#[test]
fn test_control_tray_swipe_down_full_width() {
    let mut app = Appliance::new(false);
    let mut failures = Vec::new();
    for x in [640.0, 140.0] {
        app.gesture(&[[x, 20.0], [x, 90.0], [x, 180.0], [x, 260.0]]);
        app.settle(ANIMATE);
        let s = app.snap();
        if s["control_open"] != true
            || s["control_dragging"] != false
            || s["control_visible"] != true
            || s["control_y"].as_f64().is_none_or(|y| y.abs() > 1.0)
        {
            failures.push((x, s));
        }
        app.gesture(&[[100.0, 250.0]]);
        app.settle(ANIMATE);
    }
    assert!(failures.is_empty(), "tray failed to settle: {failures:?}");
}

#[test]
fn test_left_edge_swipe_back_from_every_screen() {
    let mut app = Appliance::new(true);
    app.sound_fixture("duck");
    let mut failures = Vec::new();
    for (origin, route, target) in [
        ("apps", "apps", "home"),
        ("settings", "settings", "home"),
        ("home-app", "home", "home"),
        ("sounds-library", "sounds", "home"),
        ("active sound", "sounds", "sounds-library"),
        ("active sound from Clock", "clock", "home"),
    ] {
        app.app("clock");
        app.app(route);
        if origin.starts_with("active sound") {
            app.call("sounds.play", json!({"subject":"duck"}));
            assert!(
                app.wait(Duration::from_secs(3), |a| a.snap()["sounds_image_ready"]
                    == true)
            );
        }
        app.settle(ANIMATE);
        app.gesture(&[[28.0, 400.0], [70.0, 400.0], [120.0, 400.0], [180.0, 400.0]]);
        app.settle(ANIMATE);
        let s = app.snap();
        if s["page"] != target || (origin.starts_with("active sound") && s["sounds_title"] != "") {
            failures.push(format!(
                "{origin} → {} (sound {}), expected {target}",
                s["page"], s["sounds_title"]
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn test_shell_gestures_follow_the_opening_route() {
    let mut app = Appliance::new(true);
    app.app("apps");
    app.settle(ANIMATE);
    app.app("settings");
    app.settle(ANIMATE);
    assert_eq!(app.snap()["page"], "quack-settings");

    let back = [[32.0, 400.0], [112.0, 400.0], [238.0, 400.0]];
    let forward = [[1248.0, 400.0], [1168.0, 400.0], [1042.0, 400.0]];
    let clock = [[640.0, 768.0], [640.0, 674.0], [640.0, 540.0]];
    app.gesture(&back);
    app.settle(ANIMATE);
    assert_eq!(app.snap()["page"], "apps");
    app.gesture(&[forward[0], forward[1], forward[2], forward[0]]);
    app.settle(ANIMATE);
    assert_eq!(app.snap()["page"], "apps", "cancelled forward drag changed route");
    app.gesture(&forward);
    app.settle(ANIMATE);
    assert_eq!(app.snap()["page"], "quack-settings");

    app.gesture(&[[32.0, 26.0], [32.0, 115.0], [32.0, 240.0]]);
    app.settle(ANIMATE);
    assert_eq!(app.snap()["control_open"], true);
    app.gesture(&clock);
    app.settle(ANIMATE);
    assert_eq!(app.snap()["control_open"], false);
    assert_eq!(app.snap()["page"], "quack-settings");

    app.gesture(&clock);
    app.settle(ANIMATE);
    assert_eq!(app.snap()["page"], "home");
    app.gesture(&clock);
    app.settle(ANIMATE);
    assert_eq!(app.snap()["page"], "home");

    app.gesture(&back);
    app.settle(ANIMATE);
    assert_eq!(app.snap()["page"], "home");
    app.gesture(&forward);
    app.settle(ANIMATE);
    assert_eq!(app.snap()["page"], "home");
    app.app("timers");
    app.settle(ANIMATE);
    app.gesture(&forward);
    app.settle(ANIMATE);
    assert_eq!(app.snap()["page"], "timers");

    // Leaving Sounds through shell navigation must also update the origin of
    // a subsequent direct sound request on Clock.
    app.sound_fixture("duck");
    app.app("sounds");
    app.settle(ANIMATE);
    app.gesture(&clock);
    app.settle(ANIMATE);
    assert_eq!(app.snap()["page"], "home");
    app.call("sounds.play", json!({"subject": "duck", "auto_create": false}));
    assert!(app.wait(Duration::from_secs(3), |a| a.snap()["sounds_image_ready"] == true));
    app.gesture(&back);
    app.settle(ANIMATE);
    assert_eq!(app.snap()["page"], "home");
    assert_eq!(app.snap()["sounds_title"], "");

    // Top-left corner swipe-back (y=48) and stationary Back button taps (48, 50)
    // must both work cleanly without blocking each other.
    app.app("apps");
    app.settle(ANIMATE);
    app.gesture(&[[30.0, 48.0], [110.0, 48.0], [230.0, 48.0]]);
    app.settle(ANIMATE);
    assert_eq!(app.snap()["page"], "home");

    app.call("sounds.play", json!({"subject": "duck", "auto_create": false}));
    assert!(app.wait(Duration::from_secs(3), |a| a.snap()["sounds_image_ready"] == true));
    app.gesture(&[[48.0, 50.0]]);
    app.settle(ANIMATE);
    assert_eq!(app.snap()["page"], "home");
    assert_eq!(app.snap()["sounds_title"], "");

    // Touch-navigating back to Apps and immediately reopening Settings via app.open
    // must still project even when Settings was the previous active_app.
    app.app("apps");
    app.settle(ANIMATE);
    app.app("settings");
    app.settle(ANIMATE);
    app.gesture(&back);
    app.settle(ANIMATE);
    assert_eq!(app.snap()["page"], "apps");
    app.app("settings");
    app.settle(ANIMATE);
    assert_eq!(app.snap()["page"], "quack-settings");
}

#[test]
fn test_settings_brightness_writes_hardware_backlight() {
    let mut app = Appliance::new(false);
    app.gesture(&[[640.0, 20.0], [640.0, 90.0], [640.0, 180.0], [640.0, 260.0]]);
    app.settle(ANIMATE);
    assert_eq!(app.snap()["control_open"], true);
    // First contact must work even when the light sensor owns the backlight.
    assert!(app.ui.screen.get_brightness_auto());
    let before = std::fs::read_to_string(&app.backlight).unwrap();
    let brightness = app.snap()["brightness"].clone();
    let (tree, _) = app.ui.screen.qa_ui_tree();
    let b = tree["elements"]
        .as_array()
        .and_then(|els| {
            els.iter().find(|e| {
                e["role"].as_str() == Some("Slider") && e["label"].as_str() == Some("Brightness")
            })
        })
        .and_then(|e| e["bounds"].as_array())
        .expect("missing Brightness Slider in Control Tray");
    let bx = b[0].as_f64().unwrap() as f32;
    let by = b[1].as_f64().unwrap() as f32;
    let bw = b[2].as_f64().unwrap() as f32;
    let bh = b[3].as_f64().unwrap() as f32;
    let cy = by + bh * 0.5;
    app.gesture(&[
        [bx + bw * 0.20, cy],
        [bx + bw * 0.35, cy],
        [bx + bw * 0.50, cy],
        [bx + bw * 0.65, cy],
    ]);
    let immediate = std::fs::read_to_string(&app.backlight).unwrap();
    app.settle(Duration::from_millis(100));
    assert_ne!(
        app.snap()["brightness"],
        brightness,
        "pointer never moved the Control Tray brightness slider"
    );
    assert_ne!(
        immediate, before,
        "Control Tray slider changed but hardware brightness remained {before} during the drag"
    );
    assert!(!app.ui.screen.get_brightness_auto());
    let level = app.ui.screen.get_brightness();
    assert!((60..=72).contains(&level), "unexpected drag level: {level}");
    app.gesture(&[button_center(&app, "Increase brightness")]);
    app.settle(Duration::from_millis(80));
    assert_eq!(app.ui.screen.get_brightness(), level + 5);
    app.gesture(&[button_center(&app, "Brightness")]);
    app.settle(Duration::from_millis(80));
    assert!(app.ui.screen.get_brightness_auto());
    let automatic = app.ui.screen.get_brightness();
    app.gesture(&[button_center(&app, "Decrease brightness")]);
    app.settle(Duration::from_millis(80));
    assert!(!app.ui.screen.get_brightness_auto());
    assert_eq!(app.ui.screen.get_brightness(), (automatic - 5).max(5));
}

#[test]
fn test_settings_volume_never_flashes_hud() {
    let mut app = Appliance::new(false);
    app.gesture(&[[640.0, 20.0], [640.0, 90.0], [640.0, 180.0], [640.0, 260.0]]);
    app.settle(ANIMATE);
    assert_eq!(app.snap()["control_open"], true);
    let before = app.snap()["volume"].clone();
    let [x, y] = element_center(&app, "Volume slider", |e| e["role"] == "Slider" && e["label"] == "Volume");
    let points: Vec<_> = (0..=10).map(|i| [x - 150.0 + i as f32 * 30.0, y]).collect();
    app.gesture(&points);
    let mut flashes = Vec::new();
    for tick in 0..4 {
        std::thread::sleep(Duration::from_millis(20));
        app.tick();
        if app.snap()["volume_shown"] == true {
            flashes.push(tick + 1);
        }
    }
    assert_ne!(
        app.snap()["volume"],
        before,
        "pointer never moved the Control Tray volume slider"
    );
    assert!(
        flashes.is_empty(),
        "volume HUD flashed on ticks {flashes:?}"
    );
}

#[test]
fn test_focus_tile_cycles_through_sleep_and_do_not_disturb() {
    let mut app = Appliance::new(true);
    for (mode, night, quiet) in [
        ("do_not_disturb", false, true),
        ("sleep", true, true),
        ("off", false, false),
    ] {
        app.ui.open_control();
        app.settle(ANIMATE);
        let before = app.snap();
        assert_eq!(
            before["control_tiles"],
            json!(["wifi", "bluetooth", "mic", "focus", "presence", "settings"]),
        );
        // Bento v3 Control Tray cycles Focus: off -> do_not_disturb -> sleep -> off.
        app.gesture(&[button_center(&app, "Focus")]);
        assert!(app.wait(Duration::from_secs(2), |a| a.snap()["focus_mode"] == mode));
        if app.snap()["control_open"] == true {
            app.gesture(&[[640.0, 740.0]]);
        }
        app.settle(ANIMATE);
        let snap = app.snap();
        assert_eq!(snap["night"], night, "{snap}");
        assert_eq!(snap["night_layout"], night, "{snap}");
        assert_eq!(snap["dnd"], quiet, "{snap}");
        assert_eq!(snap["character_visible"], false);
    }
}

#[test]
fn test_settings_focus_segments_select_each_mode() {
    let mut app = Appliance::new(false);
    app.app("settings");
    app.settle(ANIMATE);
    app.gesture(&[button_center(&app, "Focus")]);
    for (label, mode) in [("Sleep", "sleep"), ("DND", "do_not_disturb"), ("Off", "off")] {
        app.gesture(&[button_center(&app, label)]);
        assert!(app.wait(Duration::from_secs(2), |a| {
            let snap = a.snap();
            snap["focus_mode"] == mode && snap["dnd"] == (mode != "off")
        }));
        assert_eq!(app.snap()["page"], "quack-settings");
        assert_eq!(app.snap()["dnd"], mode != "off");
    }
}

#[test]
fn test_wake_enrollment_from_settings_in_both_orientations() {
    use quack::core::{MicControl, MicMode};
    use std::sync::{Arc, mpsc};

    let mut app = Appliance::new(false);
    let mic = Arc::new(MicControl::default());
    mic.set(MicMode::Wake);
    let (_frame_tx, frame_rx) = mpsc::channel();
    app.controller.attach_wake_enrollment(mic.clone(), frame_rx);
    let enrollment = app.controller.wake_enroll_controller().unwrap();
    let timeout = Duration::from_secs(2);
    for (orientation, chip, gutter, start, close) in [
        (
            "landscape", [818.0, 309.0],
            [1004.0, 309.0], [883.0, 621.0], [976.0, 162.0],
        ),
        (
            "portrait", [576.0, 549.0],
            [760.0, 549.0], [639.0, 861.0], [732.0, 402.0],
        ),
    ] {
        app.call("display.orientation_set", json!({"mode": orientation}));
        app.app("settings");
        app.settle(ANIMATE);
        app.gesture(&[button_center(&app, "Voice")]);
        let center = element_center(&app, "Wake Words management control", |element| {
            element["role"] == "Button"
                && (element["id"] == "QuackSettingsPage::wake-touch"
                    || element["label"] == "Wake Words")
        });
        app.gesture(&[center]);
        app.settle(ANIMATE);
        assert_eq!(app.snap()["page"], "wake-words", "{orientation}");
        app.gesture(&[button_center(&app, "Record")]);
        assert!(
            app.wait(timeout, |_| enrollment.snapshot().phase == "choose_preset"),
            "Record New did not open enrollment in {orientation}"
        );
        app.settle(ANIMATE);

        // The Custom chip must respond in the grid and leave the modal's right gutter inert.
        app.gesture(&[gutter]);
        app.settle(Duration::from_millis(100));
        assert!(!enrollment.snapshot().custom_selected, "{orientation} gutter accepted a tap");
        app.gesture(&[chip]);
        assert!(app.wait(timeout, |_| enrollment.snapshot().custom_selected), "{orientation}");
        app.gesture(&[start]);
        assert!(app.wait(timeout, |_| enrollment.snapshot().step == 2), "{orientation}");
        assert_eq!(mic.mode(), MicMode::Enroll);
        app.settle(ANIMATE);
        app.gesture(&[close]);
        assert!(app.wait(timeout, |_| !enrollment.snapshot().open), "{orientation}");
        assert_eq!(mic.mode(), MicMode::Wake);
        app.settle(ANIMATE);
        app.gesture(&[button_center(&app, "Back")]);
        app.settle(ANIMATE);
        assert_eq!(app.snap()["page"], "quack-settings");
        button_center(&app, "Wake Words");
        app.gesture(&[[24.0, 400.0], [112.0, 400.0], [224.0, 400.0]]);
        app.settle(ANIMATE);
        assert_eq!(app.snap()["page"], "quack-settings");
        button_center(&app, "Voice");
    }
}

#[test]
fn test_home_focus_changes_respect_a_local_override() {
    use appliance_harness::focus_fixture;
    let mut app = Appliance::new_with_home(
        Some(focus_fixture(" NIGHT ", "Example Focus")),
        "input_select.example_focus",
    );
    assert!(app.wait(Duration::from_secs(3), |a| a.snap()["focus_mode"] == "sleep"));

    app.app("settings");
    app.settle(ANIMATE);
    app.gesture(&[button_center(&app, "Focus")]);
    app.gesture(&[button_center(&app, "Off")]);
    assert!(app.wait(Duration::from_secs(2), |a| a.snap()["focus_mode"] == "off"));

    app.controller.runtime().ctx.attach_home(focus_fixture(" NIGHT ", "Refreshed Focus"));
    assert!(app.wait(Duration::from_secs(3), |a| {
        a.controller.runtime().ctx.cached_home_entities()
            .iter().any(|entity| entity.friendly_name == "Refreshed Focus")
    }));
    app.settle(ANIMATE);
    assert_eq!(app.snap()["focus_mode"], "off");

    app.controller.runtime().ctx.attach_home(focus_fixture(" Work ", "Refreshed Focus"));
    assert!(app.wait(Duration::from_secs(3), |a| a.snap()["focus_mode"] == "do_not_disturb"));
}

#[test]
fn legacy_character_visibility_cannot_reopen_the_clock_stage() {
    let mut app = Appliance::new(true);
    app.controller.runtime().ctx.settings.patch(quack_agent::state::SettingsPatch {
        character_visible: Some(true),
        presence_auto_sync: Some(true),
        ..Default::default()
    }).unwrap();
    app.controller.runtime().ctx.home_refresh.notify_one();
    app.settle(ANIMATE);
    // The former character toggle must leave the idle Clock unchanged.
    app.gesture(&[[1226.0, 50.0]]);
    app.settle(ANIMATE);
    let snap = app.snap();
    assert_eq!(snap["page"], "home");
    assert_eq!(snap["character_visible"], false);
    assert_eq!(snap["family_gathering"], false);
}

#[test]
fn test_home_128_entities_under_16ms_tick() {
    let mut app = Appliance::new(true);
    let source_count = app
        .controller
        .runtime()
        .ctx
        .home_entities_cached(Duration::from_secs(60))
        .len();
    assert_eq!(source_count, 128);
    app.call("app.open", json!({"app":"home"}));
    let elapsed: Vec<_> = (0..10)
        .map(|_| {
            std::thread::sleep(Duration::from_millis(30));
            app.tick()
        })
        .collect();
    assert_eq!(app.snap()["page"], "home-app");
    assert!(app.snap()["home_tile_count"].as_u64().unwrap() > 0);
    eprintln!("Home 128 entity UI poll timings: {elapsed:?}");
    assert!(
        elapsed.iter().all(|t| *t < Duration::from_millis(16)),
        "UI poll timings {elapsed:?}"
    );
}

#[test]
fn test_portrait_orientation_switch_gestures_and_16ms_budget() {
    let mut app = Appliance::new(true);
    assert_eq!(app.snap()["portrait"], false);
    assert_eq!(app.snap()["viewport_width"], 1280);
    assert_eq!(app.snap()["viewport_height"], 800);

    // Switch to portrait and assert <16 ms UI-thread poll invariant across the live flip.
    app.call("display.orientation_set", json!({"mode": "portrait"}));
    let mut flip_ticks = Vec::new();
    for _ in 0..8 {
        std::thread::sleep(Duration::from_millis(16));
        flip_ticks.push(app.tick());
    }
    let snap = app.snap();
    assert_eq!(snap["portrait"], true, "{snap}");
    assert_eq!(snap["viewport_width"], 800, "{snap}");
    assert_eq!(snap["viewport_height"], 1280, "{snap}");
    assert_eq!(snap["orientation_mode"], "portrait", "{snap}");
    eprintln!("Portrait flip UI poll timings: {flip_ticks:?}");
    assert!(
        flip_ticks.iter().all(|t| *t < Duration::from_millis(16)),
        "portrait flip exceeded 16 ms UI budget: {flip_ticks:?}"
    );

    // Swipe down Control Tray in portrait (800px wide) and verify it opens cleanly.
    app.gesture(&[[400.0, 20.0], [400.0, 90.0], [400.0, 180.0], [400.0, 260.0]]);
    app.settle(ANIMATE);
    let tray = app.snap();
    assert_eq!(tray["control_open"], true, "{tray}");
    assert_eq!(tray["control_y"], 0.0, "{tray}");

    // Open Settings from the tray header and keep the installed portrait orientation.
    app.gesture(&[button_center(&app, "Settings")]);
    assert!(
        app.wait(Duration::from_secs(2), |a| {
            let snap = a.snap();
            snap["page"] == "quack-settings" && snap["control_open"] == false
        }),
        "the tray Settings tile did not open Settings: {}",
        app.snap()
    );
    assert_eq!(app.snap()["orientation_mode"], "portrait");

    // Swipe back from the portrait left edge.
    app.gesture(&[[28.0, 640.0], [70.0, 640.0], [120.0, 640.0], [180.0, 640.0]]);
    app.settle(ANIMATE);
    assert_eq!(app.snap()["page"], "home");

    // Lock back to landscape and verify clean 1280x800 restoration.
    app.call("display.orientation_set", json!({"mode": "landscape"}));
    assert!(
        app.wait(Duration::from_secs(2), |a| {
            let s = a.snap();
            s["portrait"] == false && s["viewport_width"] == 1280 && s["viewport_height"] == 800
        }),
        "landscape restoration failed: {}",
        app.snap()
    );
}

#[test]
fn test_system_wide_orientation_animation_across_apps_and_overlays() {
    fn decode_rgb(path: &std::path::Path) -> Vec<u8> {
        let mut decoder = png::Decoder::new(std::io::BufReader::new(
            std::fs::File::open(path).unwrap(),
        ));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = decoder.read_info().unwrap();
        let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        let channels = info.color_type.samples();
        let mut rgb = Vec::with_capacity((info.width * info.height * 3) as usize);
        for y in 0..info.height as usize {
            let row = &buf[y * info.line_size..];
            for x in 0..info.width as usize {
                let p = &row[x * channels..];
                rgb.push(p[0]);
                rgb.push(p[1]);
                rgb.push(p[2]);
            }
        }
        rgb
    }

    fn mean_abs_rgb_delta(a: &[u8], b: &[u8], min_channel: u8) -> f64 {
        assert_eq!(a.len(), b.len());
        let mut sum = 0u64;
        let mut count = 0usize;
        for (&mid, &end) in a.iter().zip(b) {
            if end >= min_channel {
                sum += u64::from(mid.abs_diff(end));
                count += 1;
            }
        }
        assert!(count > 1_000, "missing foreground during orientation change");
        sum as f64 / count as f64
    }

    fn verify_flip(
        app: &mut Appliance,
        qa_dir: &std::path::Path,
        label: &str,
        mid_export: Option<&std::path::Path>,
    ) -> (f64, serde_json::Value, serde_json::Value) {
        app.call("display.orientation_set", json!({"mode": "portrait"}));
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(16));
            app.tick();
        }
        let mid_snap = app.snap();
        let mid_path = qa_dir.join(format!("{label}-mid.png"));
        app.save(&mid_path);
        if let Some(export_path) = mid_export {
            if let Some(parent) = export_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::copy(&mid_path, export_path);
        }

        app.settle(Duration::from_millis(450));
        let settled_snap = app.snap();
        let settled_path = qa_dir.join(format!("{label}-settled.png"));
        app.save(&settled_path);

        let mid = decode_rgb(&mid_path);
        let settled = decode_rgb(&settled_path);
        let delta = if label == "settings" {
            // Only the labels and icons fade on the plain Settings background.
            // Check the foreground in each row independently of its empty margins.
            let stride = settled_snap["viewport_width"].as_u64().unwrap() as usize * 3;
            ["Voice", "Display", "Home", "Focus"]
                .into_iter()
                .map(|name| {
                    let y = button_center(app, name)[1] as usize;
                    let range = (y - 38) * stride..(y + 38) * stride;
                    mean_abs_rgb_delta(&mid[range.clone()], &settled[range], 128)
                })
                .reduce(f64::min)
                .unwrap()
        } else {
            mean_abs_rgb_delta(&mid, &settled, 0)
        };
        eprintln!(
            "{label}: mean_abs_rgb_delta={delta:.3}, mid_orient_settle={}, settled_orient_settle={}",
            mid_snap["orient_settle"], settled_snap["orient_settle"]
        );
        (delta, mid_snap, settled_snap)
    }

    let mut app = Appliance::new(true);
    app.sound_fixture("duck");
    let qa_dir = std::env::temp_dir().join(format!("quack-orient-anim-{}", std::process::id()));
    std::fs::create_dir_all(&qa_dir).unwrap();

    // 1. Settings (quack-settings) Landscape -> Portrait.
    app.app("settings");
    app.settle(ANIMATE);
    let (settings_delta, settings_mid, settings_settled) =
        verify_flip(&mut app, &qa_dir, "settings", None);

    // Reset back to Landscape for Sounds full-bleed overlay check.
    app.call("display.orientation_set", json!({"mode": "landscape"}));
    assert!(app.wait(Duration::from_secs(2), |a| a.snap()["portrait"] == false));
    app.settle(Duration::from_millis(450));

    // 2. Sounds full-bleed overlay (outside home-layer before fix) Landscape -> Portrait.
    app.app("sounds");
    app.call("sounds.play", json!({"subject": "duck"}));
    assert!(app.wait(Duration::from_secs(3), |a| a.snap()["sounds_image_ready"] == true));
    app.settle(ANIMATE);
    let matrix_mid = std::env::var_os("QUACK_QA_MATRIX_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp/quack-qa-matrix"))
        .join("portrait/p12-sounds-active-mid.png");
    let (sounds_delta, sounds_mid, sounds_settled) =
        verify_flip(&mut app, &qa_dir, "sounds", Some(&matrix_mid));
    app.call("media.stop", json!({}));

    assert!(
        settings_delta > 3.0,
        "Settings orientation animation pixel delta too small: {settings_delta:.3}"
    );
    assert!(
        sounds_delta > 3.0,
        "QuackSoundsOverlay orientation animation pixel delta too small: {sounds_delta:.3}"
    );
    for (label, mid, settled) in [
        ("settings", &settings_mid, &settings_settled),
        ("sounds", &sounds_mid, &sounds_settled),
    ] {
        let mid_settle = mid["orient_settle"]
            .as_f64()
            .unwrap_or_else(|| panic!("{label} snapshot missing orient_settle: {mid}"));
        let settled_settle = settled["orient_settle"]
            .as_f64()
            .unwrap_or_else(|| panic!("{label} settled snapshot missing orient_settle: {settled}"));
        assert!(
            mid_settle < 0.90,
            "{label} expected mid-flight orient_settle < 0.90, got {mid_settle}"
        );
        assert!(
            settled_settle >= 0.99,
            "{label} expected settled orient_settle >= 0.99, got {settled_settle}"
        );
    }

    // 3. Sleep Focus (0 ms still invariant): flipping orientation must settle immediately.
    app.call("display.orientation_set", json!({"mode": "landscape"}));
    assert!(app.wait(Duration::from_secs(2), |a| a.snap()["portrait"] == false));
    app.settle(Duration::from_millis(450));
    app.app("clock");
    app.call("focus.set", json!({"mode": "sleep"}));
    app.settle(ANIMATE);
    app.call("display.orientation_set", json!({"mode": "portrait"}));
    for _ in 0..3 {
        std::thread::sleep(Duration::from_millis(16));
        app.tick();
    }
    let sleep_snap = app.snap();
    assert_eq!(sleep_snap["portrait"], true, "{sleep_snap}");
    assert_eq!(sleep_snap["focus_mode"], "sleep", "{sleep_snap}");
    let sleep_settle = sleep_snap["orient_settle"]
        .as_f64()
        .unwrap_or_else(|| panic!("sleep snapshot missing orient_settle: {sleep_snap}"));
    assert!(
        sleep_settle >= 0.99,
        "Sleep focus must keep 0ms orientation snap (orient_settle >= 0.99), got {sleep_settle}"
    );
    let _ = std::fs::remove_dir_all(&qa_dir);
}

#[test]
fn test_home_climate_sheet_opens_controls_and_closes() {
    use quack_agent::state::{HomeAdapter, HomeEntity, MockHomeAdapter};
    use std::sync::Arc;

    let home = Arc::new(MockHomeAdapter::with_entities([HomeEntity {
        entity_id: "climate.living_room".into(),
        domain: "climate".into(),
        friendly_name: "Living Room AC".into(),
        device_class: String::new(),
        state: "cool".into(),
        attributes: json!({
            "area_name": "Living Room",
            "hvac_action": "cooling",
            "current_temperature": 24.5,
            "temperature": 22.0,
            "min_temp": 16.0,
            "max_temp": 30.0,
            "target_temp_step": 0.5,
            "fan_mode": "auto",
            "swing_mode": "off",
            "hvac_modes": ["off", "cool", "heat", "auto", "dry", "fan_only"],
            "fan_modes": ["auto", "low", "medium", "high"],
            "swing_modes": ["off", "vertical", "horizontal", "both"],
        }),
    }]));

    let mut app = Appliance::new_with_home(Some(home.clone()), "");
    app.app("home");
    app.settle(ANIMATE);
    assert_eq!(app.snap()["page"], "home-app");
    assert_eq!(app.snap()["home_sheet_open"], false);

    // The featured tile body opens controls, separately from the power badge.
    app.gesture(&[[252.0, 266.0]]);
    assert!(
        app.wait(Duration::from_secs(2), |a| {
            let s = a.snap();
            s["home_sheet_open"] == true && s["home_sheet_entity_id"] == "climate.living_room"
        }),
        "tile body tap did not open Climate control sheet: {}",
        app.snap()
    );
    assert_eq!(home.get_entity("climate.living_room").unwrap().state, "cool");

    // Left-edge swipe while the sheet is open dismisses the sheet without leaving Home App.
    app.gesture(&[[28.0, 400.0], [70.0, 400.0], [120.0, 400.0], [180.0, 400.0]]);
    app.settle(ANIMATE);
    assert_eq!(app.snap()["page"], "home-app");
    assert_eq!(app.snap()["home_sheet_open"], false);

    // Re-open the Climate sheet via tile body to verify controls.
    app.gesture(&[[252.0, 266.0]]);
    assert!(
        app.wait(Duration::from_secs(2), |a| {
            let s = a.snap();
            s["home_sheet_open"] == true && s["home_sheet_entity_id"] == "climate.living_room"
        }),
        "tile body tap did not re-open Climate control sheet: {}",
        app.snap()
    );
    app.settle(ANIMATE);

    // Temperature stays directly accessible. Mode, fan and swing options are under More controls.
    let plus_center = element_center(&app, "Climate '+' stepper", |e| {
        e["label"].as_str() == Some("+")
            || e["id"].as_str().is_some_and(|id| id.ends_with("::plus-touch"))
    });
    app.gesture(&[plus_center]);
    assert!(
        app.wait(Duration::from_secs(2), |_| {
            home.get_entity("climate.living_room")
                .and_then(|e| e.attributes["temperature"].as_f64())
                .is_some_and(|t| (t - 22.5).abs() < 0.01)
        }),
        "Climate '+' stepper did not update target temperature: {:?}",
        home.get_entity("climate.living_room")
    );

    app.gesture(&[button_center(&app, "More controls")]);
    app.settle(ANIMATE);
    app.gesture(&[button_center(&app, "Heat")]);
    assert!(
        app.wait(Duration::from_secs(2), |_| {
            home.get_entity("climate.living_room")
                .is_some_and(|e| e.state == "heat")
        }),
        "HVAC mode pill 'Heat' did not dispatch set_hvac_mode: {:?}",
        home.get_entity("climate.living_room")
    );

    app.gesture(&[button_center(&app, "High")]);
    assert!(
        app.wait(Duration::from_secs(2), |_| {
            home.get_entity("climate.living_room")
                .and_then(|e| e.attributes["fan_mode"].as_str().map(str::to_owned))
                .as_deref()
                == Some("high")
        }),
        "Fan mode pill 'High' did not dispatch set_fan_mode: {:?}",
        home.get_entity("climate.living_room")
    );

    // A backdrop tap outside the modal and left-edge swipe hotzone dismisses the sheet.
    app.gesture(&[[120.0, 400.0]]);
    assert!(
        app.wait(Duration::from_secs(2), |a| a.snap()["home_sheet_open"] == false),
        "backdrop tap did not close control sheet: {}",
        app.snap()
    );
    app.settle(ANIMATE);

    // Bento v3 places the direct power-toggle badge at the top-right of the tile (`badge-touch`).
    let badge_center = element_center(&app, "Climate power badge", |e| {
        e["id"].as_str().is_some_and(|id| id.ends_with("::badge-touch"))
    });
    app.gesture(&[badge_center]);
    assert!(
        app.wait(Duration::from_secs(2), |_| {
            home.get_entity("climate.living_room")
                .is_some_and(|e| e.state == "off")
        }),
        "badge tap did not toggle climate power: {:?}",
        home.get_entity("climate.living_room")
    );
    assert_eq!(app.snap()["home_sheet_open"], false);
}

#[test]
fn test_ringing_screen_hint_honors_mic_and_hides_sounds_overlay() {
    let mut app = Appliance::new(true);
    app.sound_fixture("duck");
    app.ui.apply(UiCommand::StopWordEnabled(true));
    app.ui.apply(UiCommand::Control {
        airplay: None,
        mic_on: true,
        mic_switch_off: false,
    });
    assert_eq!(app.snap()["stop_word_enabled"], true);

    // Open a full-bleed Sound Pack, then trigger a ringing timer over it.
    app.call("sounds.play", json!({"subject": "duck"}));
    assert!(app.wait(Duration::from_secs(3), |a| a.snap()["sounds_image_ready"] == true));

    app.ui.apply(UiCommand::Messages(vec![("Pasta".into(), "timer".into())]));
    app.ui.apply(UiCommand::View(quack::core::Phase::Ringing));
    app.settle(ANIMATE);

    assert_eq!(app.snap()["state"], "ringing");
    let tree_on = app.ui.screen.qa_ui_tree().0;
    let labels_on: Vec<String> = tree_on["elements"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|el| el["label"].as_str().map(str::to_owned))
        .collect();
    assert!(
        labels_on.iter().any(|l| l.contains("Say «Stop»")),
        "expected voice stop hint while mic is on: {labels_on:?}"
    );
    assert!(
        !labels_on.iter().any(|l| l.contains("Touch anywhere to stop")),
        "did not expect touch-only hint while stop-word is active and mic is on: {labels_on:?}"
    );
    if let Ok(out_dir) = std::env::var("QUACK_STOP_VISUAL_DIR") {
        let out = std::path::PathBuf::from(out_dir);
        let _ = std::fs::create_dir_all(&out);
        app.save(&out.join("ringing-landscape-mic-on.png"));
    }

    // Muting the microphone must honestly switch the hint back to touch-only.
    app.ui.apply(UiCommand::Control {
        airplay: None,
        mic_on: false,
        mic_switch_off: false,
    });
    app.settle(Duration::from_millis(120));
    let tree_off = app.ui.screen.qa_ui_tree().0;
    let labels_off: Vec<String> = tree_off["elements"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|el| el["label"].as_str().map(str::to_owned))
        .collect();
    assert!(
        labels_off.iter().any(|l| l.contains("Touch anywhere to stop")),
        "expected touch-only hint while mic is muted: {labels_off:?}"
    );
    if let Ok(out_dir) = std::env::var("QUACK_STOP_VISUAL_DIR") {
        let out = std::path::PathBuf::from(out_dir);
        app.save(&out.join("ringing-landscape-mic-off.png"));
    }

    // Re-enable mic and verify portrait ringing layout fits cleanly.
    app.ui.apply(UiCommand::Control {
        airplay: None,
        mic_on: true,
        mic_switch_off: false,
    });
    app.call("display.orientation_set", json!({"mode": "portrait"}));
    app.settle(ANIMATE);
    assert_eq!(app.snap()["portrait"], true);
    assert_eq!(app.snap()["state"], "ringing");
    if let Ok(out_dir) = std::env::var("QUACK_STOP_VISUAL_DIR") {
        let out = std::path::PathBuf::from(out_dir);
        app.save(&out.join("ringing-portrait-mic-on.png"));
    }

    // Stopping returns cleanly from ringing.
    app.ui.apply(UiCommand::Messages(Vec::new()));
    app.ui.apply(UiCommand::View(quack::core::Phase::Home));
    app.settle(Duration::from_millis(120));
    assert_eq!(app.snap()["state"], "home");
}

#[test]
fn test_edge_swipe_back_to_home_does_not_jerk_stage_left() {
    // Regression: on edge-swipe back commit to Home, Slint fires `changed norm-page`
    // after `pointer-event` clears `back-dragging = false`. `was-back-drag` must treat
    // `back-dismiss-page != "" && norm-page == "home"` as a back-drag slide-out so
    // `active-stage.x` never snaps `-20px` left on release in Landscape or Portrait.
    let mut app = Appliance::new(true);
    for mode in ["landscape", "portrait"] {
        app.call("display.orientation_set", json!({ "mode": mode }));
        app.app("clock");
        app.settle(ANIMATE);
        app.app("settings");
        app.settle(ANIMATE);
        assert_eq!(app.snap()["page"], "quack-settings");

        // Record Home dock "Apps" x during the live back-drag preview before release.
        let start = slint::LogicalPosition::new(30.0, 400.0);
        let mid = slint::LogicalPosition::new(130.0, 400.0);
        let end = slint::LogicalPosition::new(230.0, 400.0);
        app.ui.screen.window().dispatch_event(WindowEvent::PointerMoved { position: start });
        app.ui.screen.window().dispatch_event(WindowEvent::PointerPressed {
            position: start,
            button: PointerEventButton::Left,
        });
        app.tick();
        app.ui.screen.window().dispatch_event(WindowEvent::PointerMoved { position: mid });
        app.tick();
        app.ui.screen.window().dispatch_event(WindowEvent::PointerMoved { position: end });
        app.tick();

        let apps_x = |app: &Appliance| -> f32 {
            let tree = app.ui.screen.qa_ui_tree().0;
            tree["elements"]
                .as_array()
                .unwrap()
                .iter()
                .find(|el| el["role"] == "Button" && el["label"] == "Apps")
                .map(|el| el["bounds"][0].as_f64().unwrap() as f32)
                .unwrap_or_else(|| panic!("{mode}: missing Home Apps button during back-drag"))
        };
        let drag_x = apps_x(&app);

        // Release commits back-to-Home slide-out; check immediately without full settle.
        app.ui.screen.window().dispatch_event(WindowEvent::PointerReleased {
            position: end,
            button: PointerEventButton::Left,
        });
        app.tick();
        assert_eq!(app.snap()["page"], "home", "{mode}: swipe did not commit Home");
        let release_x = apps_x(&app);
        assert!(
            (release_x - drag_x).abs() <= 2.0,
            "{mode}: Home stage jumped horizontally on back-swipe release (drag_x={drag_x}, release_x={release_x})"
        );
        app.settle(ANIMATE);
    }
}

#[test]
fn test_timers_back_button_and_swipes_keep_the_outgoing_page_until_settled() {
    let mut app = Appliance::new(false);
    for (mode, height) in [("landscape", 800.0), ("portrait", 1280.0)] {
        app.call("display.orientation_set", json!({ "mode": mode }));
        app.app("clock");
        app.settle(ANIMATE);
        for action in ["button", "edge", "bottom"] {
            app.app("timers");
            app.settle(ANIMATE);
            assert_eq!(app.snap()["page"], "timers");
            assert!(app.ui.screen.get_qa_transitions_settled());

            match action {
                "button" => {
                    let tree = app.ui.screen.qa_ui_tree().0;
                    let back = tree["elements"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|el| el["label"] == "Back" && el["role"] == "Button")
                        .expect("Timers header Back button");
                    let center: [f32; 2] = serde_json::from_value(back["center"].clone()).unwrap();
                    app.gesture(&[center]);
                }
                "edge" => app.gesture(&[[30.0, 400.0], [130.0, 400.0], [230.0, 400.0]]),
                _ => app.gesture(&[[400.0, height - 24.0], [400.0, height - 180.0]]),
            }
            app.tick();
            let screen = &app.ui.screen;
            assert_eq!(screen.get_page().as_str(), "home", "{mode} {action}");
            assert_eq!(screen.get_qa_back_dismiss_page().as_str(), "timers", "{mode} {action}");
            assert!(!screen.get_qa_transitions_settled());
            if action == "edge" {
                assert!(screen.get_qa_subscreen_x() >= 199.0, "lost the drag on release");
            }
            app.settle(ANIMATE);
            assert_eq!(app.ui.screen.get_qa_back_dismiss_page().as_str(), "");
            assert_eq!(app.ui.screen.get_qa_subscreen_x(), 0.0);
            assert!(app.ui.screen.get_qa_transitions_settled(), "{mode} {action}");
        }
    }
}

#[test]
fn test_programmatic_home_pop_keeps_each_subscreen_until_cleanup() {
    use i_slint_backend_testing::{init_no_event_loop, mock_elapsed_time};
    use quack::ui::sw::CompanionWindow;

    init_no_event_loop();
    let screen = CompanionWindow::new().unwrap();
    screen.window().set_size(slint::PhysicalSize::new(1280, 800));
    slint::ComponentHandle::show(&screen).unwrap();
    let advance = |ms| mock_elapsed_time(Duration::from_millis(ms));
    advance(0);

    for page in [
        "apps", "sounds-library", "home-app", "youtube", "airplay", "quack-settings",
        "wake-words", "play", "cameras", "camera", "photo", "photos", "chat", "timers",
        "ha", "weather", "screen", "setup",
    ] {
        Screen::set_page(&screen, page);
        advance(0);
        let start = screen.get_qa_subscreen_x();
        assert!(start > 0.0 && !screen.get_qa_transitions_settled(), "{page}");
        advance(17);
        advance(40);
        let sliding = screen.get_qa_subscreen_x();
        assert!(sliding > 0.0 && sliding < start, "{page} did not slide in");
        advance(220);
        assert!(screen.get_qa_transitions_settled(), "{page} did not settle");

        // Direct state changes (including voice navigation) bypass shell history.
        Screen::set_page(&screen, "home");
        advance(0);
        assert_eq!(screen.get_qa_back_dismiss_page().as_str(), page);
        advance(100);
        let offset = screen.get_qa_subscreen_x();
        assert!(offset > 0.0 && offset < 1280.0, "{page} did not slide out");
        advance(100);
        assert!(!screen.get_qa_transitions_settled(), "{page} dropped before cleanup");
        advance(16);
        assert_eq!(screen.get_qa_back_dismiss_page().as_str(), "");
        assert!(screen.get_qa_transitions_settled(), "{page} retained after cleanup");
    }
}
