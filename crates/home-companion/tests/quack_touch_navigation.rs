// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

#![cfg(feature = "qa")]

#[path = "support/appliance_harness.rs"]
mod appliance_harness;

use std::time::{Duration, Instant};

use appliance_harness::Appliance;
use serde_json::json;

const ANIMATE: Duration = Duration::from_millis(420);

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
    ] {
        app.app("clock");
        app.app(route);
        if origin == "active sound" {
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
        if s["page"] != target || (origin == "active sound" && s["sounds_title"] != "") {
            failures.push(format!(
                "{origin} → {} (sound {}), expected {target}",
                s["page"], s["sounds_title"]
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn test_settings_brightness_writes_hardware_backlight() {
    let mut app = Appliance::new(false);
    app.gesture(&[[640.0, 20.0], [640.0, 90.0], [640.0, 180.0], [640.0, 260.0]]);
    app.settle(ANIMATE);
    assert_eq!(app.snap()["control_open"], true);
    let before = std::fs::read_to_string(&app.backlight).unwrap();
    let brightness = app.snap()["brightness"].clone();
    // Control Tray Brightness LevelBar spans y=448..520, x=238..890 (before Auto chip).
    app.gesture(&[
        [360.0, 484.0],
        [450.0, 484.0],
        [560.0, 484.0],
        [680.0, 484.0],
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
}

#[test]
fn test_settings_volume_never_flashes_hud() {
    let mut app = Appliance::new(false);
    app.gesture(&[[640.0, 20.0], [640.0, 90.0], [640.0, 180.0], [640.0, 260.0]]);
    app.settle(ANIMATE);
    assert_eq!(app.snap()["control_open"], true);
    let before = app.snap()["volume"].clone();
    // Control Tray Volume LevelBar spans y=364..436, x=238..1042.
    let points: Vec<_> = (0..=10).map(|i| [360.0 + i as f32 * 36.0, 400.0]).collect();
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
fn test_focus_tile_cycles_and_projects_character_state() {
    let mut app = Appliance::new(true);
    app.call("character.set", json!({"id":"alex","visible":true}));
    app.call("settings.patch", json!({"presence_auto_sync":false}));
    assert!(app.wait(Duration::from_secs(3), |a| {
        a.snap()["character_ready"] == true && a.snap()["family_gathering"] == false
    }));

    for (mode, night, quiet) in [
        ("sleep", true, true),
        ("do_not_disturb", false, true),
        ("off", false, false),
    ] {
        app.ui.open_control();
        app.settle(ANIMATE);
        let before = app.snap();
        let tiles = before["control_tiles"].as_array().unwrap();
        assert_eq!(tiles.iter().filter(|tile| *tile == "focus").count(), 1);
        assert!(!tiles.iter().any(|tile| tile == "night" || tile == "dnd"));
        // Control Tray is centered horizontally (x=212..1068); Focus tile is row 1 col 1 (cx=640).
        app.gesture(&[[640.0, 176.0]]);
        assert!(app.wait(Duration::from_secs(2), |a| a.snap()["focus_mode"] == mode));
        if app.snap()["control_open"] == true {
            app.gesture(&[[100.0, 250.0]]);
        }
        app.settle(ANIMATE);
        let snap = app.snap();
        assert_eq!(snap["night"], night, "{snap}");
        assert_eq!(snap["night_layout"], night, "{snap}");
        assert_eq!(snap["dnd"], quiet, "{snap}");
        assert_eq!(snap["character_state"], if night { "Sleeping" } else { "Idle" }, "{snap}");
        assert_eq!(snap["dnd_prop"], mode == "do_not_disturb", "{snap}");
    }

    app.call("focus.set", json!({"mode":"do_not_disturb"}));
    app.call("settings.patch", json!({"presence_auto_sync":true}));
    assert!(app.wait(Duration::from_secs(3), |a| a.snap()["family_gathering"] == true));
    app.settle(ANIMATE);
    assert_eq!(app.snap()["dnd_prop"], true);
}

#[test]
fn test_settings_focus_segments_select_each_mode() {
    let mut app = Appliance::new(false);
    app.app("settings");
    app.settle(ANIMATE);
    // Focus card sits at left column x=100..608, bar y=384..430 (3 equal segments).
    for (x, mode) in [(524.0, "sleep"), (355.0, "do_not_disturb"), (186.0, "off")] {
        app.gesture(&[[x, 407.0]]);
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
    use home_companion::core::{MicControl, MicMode};
    use std::sync::{Arc, mpsc};

    let mut app = Appliance::new(false);
    let mic = Arc::new(MicControl::default());
    mic.set(MicMode::Wake);
    let (_frame_tx, frame_rx) = mpsc::channel();
    app.controller.attach_wake_enrollment(mic.clone(), frame_rx);
    let enrollment = app.controller.wake_enroll_controller().unwrap();
    let timeout = Duration::from_secs(2);
    for (orientation, settings, record, chip, gutter, start, close) in [
        (
            "landscape", [925.0, 392.0], [1170.0, 45.0], [816.0, 285.0],
            [1006.0, 285.0], [888.0, 619.0], [986.0, 162.0],
        ),
        (
            "portrait", [400.0, 864.0], [690.0, 45.0], [572.0, 549.0],
            [752.0, 549.0], [626.0, 859.0], [724.0, 402.0],
        ),
    ] {
        app.call("display.orientation_set", json!({"mode": orientation}));
        app.app("settings");
        app.settle(ANIMATE);
        app.gesture(&[settings]);
        app.settle(ANIMATE);
        assert_eq!(app.snap()["page"], "wake-words", "{orientation}");
        app.gesture(&[record]);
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
    app.gesture(&[[186.0, 407.0]]);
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
fn test_character_hide_show_under_150ms() {
    let mut app = Appliance::new(false);
    app.call("character.set", json!({"id":"alfred","visible":true}));
    assert!(
        app.wait(Duration::from_secs(3), |a| a.snap()["character_ready"]
            == true)
    );
    app.gesture(&[[1226.0, 50.0]]);
    assert!(
        app.wait(Duration::from_secs(2), |a| a.snap()["character_visible"]
            == false),
        "Off never landed"
    );
    let start = Instant::now();
    app.gesture(&[[1226.0, 50.0]]);
    let ready = app.wait(Duration::from_secs(3), |a| {
        a.snap()["character_ready"] == true
    });
    let elapsed = start.elapsed();
    assert!(
        ready && elapsed < Duration::from_millis(150),
        "character frame ready={ready} in {elapsed:?}"
    );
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

    // Tap the Rotation tile in portrait Control Tray (centered partial last row; Portrait lock -> Auto).
    let base_tiles = tray["control_tiles"].as_array().unwrap().len();
    let total_tiles = base_tiles + 2;
    let tile_index = base_tiles + 1;
    let last_row = (total_tiles - 1) / 3;
    let row = tile_index / 3;
    let cols_here = if row < last_row { 3 } else { total_tiles - last_row * 3 };
    let tile_w = (752.0 - 48.0) / 3.0;
    let row_w = cols_here as f32 * tile_w + (cols_here - 1) as f32 * 24.0;
    let row_x = (800.0 - row_w) * 0.5;
    let col = (tile_index % 3) as f32;
    let rot_x = row_x + col * (tile_w + 24.0) + tile_w * 0.5;
    let rot_y = 24.0 + row as f32 * (100.0 + 12.0) + 50.0;
    app.gesture(&[[rot_x, rot_y]]);
    assert!(
        app.wait(Duration::from_secs(2), |a| a.snap()["orientation_mode"] == "auto"),
        "Rotation tile tap at ({rot_x}, {rot_y}) did not unlock to auto: {}",
        app.snap()
    );

    // Tap Close button at portrait bottom dock (x=400, y=1180).
    app.gesture(&[[400.0, 1180.0]]);
    app.settle(ANIMATE);
    assert_eq!(app.snap()["control_open"], false);

    // Open Settings and swipe back from the portrait left edge.
    app.app("settings");
    app.settle(ANIMATE);
    assert_eq!(app.snap()["page"], "quack-settings");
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
