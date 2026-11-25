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
    app.app("settings");
    app.settle(ANIMATE);
    let before = std::fs::read_to_string(&app.backlight).unwrap();
    let brightness = app.snap()["brightness"].clone();
    app.gesture(&[
        [810.0, 348.0],
        [860.0, 348.0],
        [945.0, 348.0],
        [1000.0, 348.0],
    ]);
    let immediate = std::fs::read_to_string(&app.backlight).unwrap();
    app.settle(Duration::from_millis(100));
    assert_ne!(
        app.snap()["brightness"],
        brightness,
        "pointer never moved the Settings brightness slider"
    );
    assert_ne!(
        immediate, before,
        "Settings slider changed but hardware brightness remained {before} during the drag"
    );
}

#[test]
fn test_settings_volume_never_flashes_hud() {
    let mut app = Appliance::new(false);
    app.app("settings");
    app.settle(ANIMATE);
    let before = app.snap()["volume"].clone();
    let points: Vec<_> = (0..=10).map(|i| [760.0 + i as f32 * 23.0, 211.0]).collect();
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
        "pointer never moved the Settings volume slider"
    );
    assert!(
        flashes.is_empty(),
        "volume HUD flashed on ticks {flashes:?}"
    );
}

#[test]
fn test_night_and_dnd_trigger_character_state() {
    let mut app = Appliance::new(true);
    app.call("character.set", json!({"id":"alex","visible":true}));
    app.call("settings.patch", json!({"presence_auto_sync":false}));
    assert!(
        app.wait(Duration::from_secs(3), |a| a.snap()["character_ready"]
            == true
            && a.snap()["family_gathering"] == false)
    );
    // The tray gesture has its own regression. Open via its production callback here
    // so a stuck tray cannot mask the separate Night and DND failures.
    app.ui.open_control();
    app.settle(ANIMATE);
    assert_eq!(app.snap()["control_y"].as_f64(), Some(0.0), "tray setup");
    // The character shifts the control tray to the right.
    app.gesture(&[[1090.0, 176.0]]);
    app.gesture(&[[830.0, 176.0]]);
    app.gesture(&[[100.0, 250.0]]);
    let night: Vec<_> = (0..5)
        .map(|_| {
            std::thread::sleep(Duration::from_millis(55));
            app.tick();
            app.snap()["night"].clone()
        })
        .collect();
    app.settle(ANIMATE);
    let single = app.snap();
    app.call("settings.patch", json!({"presence_auto_sync":true}));
    app.controller.runtime().ctx.home_refresh.notify_one();
    assert!(
        app.wait(Duration::from_secs(3), |a| a.snap()["family_gathering"]
            == true),
        "Gathering fixture never showed"
    );
    app.settle(ANIMATE);
    let family = app.snap();
    assert!(
        night.iter().all(|v| v == true)
            && single["character_state"] == "Sleeping"
            && single["dnd_prop"] == true
            && family["dnd_prop"] == true,
        "night ticks {night:?}, single night={} pose={} DND={} prop={}, family DND={} prop={}",
        single["night"],
        single["character_state"],
        single["dnd"],
        single["dnd_prop"],
        family["dnd"],
        family["dnd_prop"]
    );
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
