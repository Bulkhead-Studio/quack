// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

#![cfg(feature = "qa")]

#[path = "support/appliance_harness.rs"]
mod appliance_harness;

use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use appliance_harness::Appliance;
use quack_agent::voice::VoiceEvent;
use serde_json::{Value, json};

const TRANSITION: Duration = Duration::from_millis(420);

#[test]
fn render_projected_17_screen_matrix() {
    let mut app = Appliance::new(true);
    app.sound_fixture("duck");
    app.sound_fixture("dump-truck");
    let dir = std::env::var_os("QUACK_QA_MATRIX_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/quack-qa-matrix"));
    std::fs::create_dir_all(&dir).unwrap();
    let mut screens = Vec::new();
    let mut capture = |app: &mut Appliance, label: &str, expected: &[(&str, Value)]| {
        app.settle(TRANSITION);
        let file = format!("{label}.png");
        app.save(&dir.join(&file));
        let snap = app.snap();
        let mismatches: Vec<_> = expected
            .iter()
            .filter_map(|(key, value)| {
                (snap[*key] != *value)
                    .then(|| format!("{key}: expected {value}, got {}", snap[*key]))
            })
            .collect();
        screens
            .push(json!({"id": label, "file": file, "snapshot": snap, "mismatches": mismatches}));
    };

    app.app("clock");
    capture(
        &mut app,
        "01-clock-default",
        &[("page", json!("home")), ("character_visible", json!(false))],
    );
    app.call("character.set", json!({"id": "alex", "visible": true}));
    app.call("settings.patch", json!({"presence_auto_sync": false}));
    app.wait(Duration::from_secs(3), |a| {
        a.snap()["character_ready"] == true
    });
    capture(
        &mut app,
        "02-clock-character",
        &[("character_ready", json!(true))],
    );
    app.ui.open_control();
    capture(
        &mut app,
        "03-control-tray-open",
        &[("control_open", json!(true)), ("control_y", json!(0.0))],
    );
    app.gesture(&[[100.0, 250.0]]);
    app.app("settings");
    capture(
        &mut app,
        "04-settings",
        &[("page", json!("quack-settings"))],
    );
    app.app("characters");
    app.wait(Duration::from_secs(5), |a| {
        a.snap()["character_thumbnails"].as_u64().unwrap_or(0) >= 4
    });
    capture(
        &mut app,
        "05-characters-picker",
        &[("page", json!("character-library"))],
    );
    app.call("settings.patch", json!({"presence_auto_sync": true}));
    app.controller.runtime().ctx.home_refresh.notify_one();
    app.app("home");
    app.wait(Duration::from_secs(3), |a| {
        a.snap()["presence_names"]
            .as_array()
            .is_some_and(|names| !names.is_empty())
    });
    capture(
        &mut app,
        "06-home-128-entities",
        &[("page", json!("home-app"))],
    );
    app.app("sounds");
    app.wait(Duration::from_secs(5), |a| {
        a.snap()["sounds_thumbnails"].as_u64().unwrap_or(0) >= 2
    });
    capture(
        &mut app,
        "07-sounds-grid",
        &[("page", json!("sounds-library"))],
    );
    app.call("sounds.play", json!({"subject": "duck"}));
    app.wait(Duration::from_secs(3), |a| {
        a.snap()["sounds_image_ready"] == true
    });
    capture(
        &mut app,
        "08-sounds-active",
        &[("sounds_image_ready", json!(true))],
    );
    app.call("media.stop", json!({}));
    app.call("settings.patch", json!({"character_visible": false}));
    app.app("clock");

    let voice = app.start_voice();
    capture(
        &mut app,
        "09-voice-listening",
        &[("state", json!("listening"))],
    );
    voice.push(VoiceEvent::InputTranscriptComplete(Some(
        "What is the time?".into(),
    )));
    capture(
        &mut app,
        "10-voice-thinking",
        &[("state", json!("thinking"))],
    );
    voice.push(VoiceEvent::OutputTranscript("It is 2:30 PM.".into()));
    voice.push(VoiceEvent::AudioPcm24k(vec![0; 4800]));
    capture(
        &mut app,
        "11-voice-speaking",
        &[("state", json!("speaking"))],
    );
    voice.push(VoiceEvent::TurnComplete);
    voice.push(VoiceEvent::ToolCall {
        call_id: "matrix-end".into(),
        name: "conversation_end".into(),
        arguments: json!({}),
    });
    assert!(app.wait(Duration::from_secs(5), |a| {
        voice.closed() && a.snap()["state"] == "home"
    }));

    for (layout, label) in [
        ("carousel", "12-apps-carousel"),
        ("watch", "13-apps-watch"),
        ("grid", "14-apps-grid"),
    ] {
        app.call("settings.patch", json!({"launcher": layout}));
        app.app("apps");
        capture(
            &mut app,
            label,
            &[
                ("page", json!("apps")),
                ("state", json!("home")),
                ("apps_layout", json!(layout)),
            ],
        );
    }
    app.app("youtube");
    capture(&mut app, "15-youtube", &[("page", json!("youtube"))]);
    app.app("clock");
    app.call("focus.set", json!({"mode": "sleep"}));
    capture(&mut app, "16-night-mode", &[
        ("focus_mode", json!("sleep")),
        ("night", json!(true)),
        ("night_layout", json!(true)),
        ("dnd", json!(true)),
        ("dnd_prop", json!(false)),
    ]);
    app.call(
        "settings.patch",
        json!({"focus_mode": "do_not_disturb", "character_visible": true, "presence_auto_sync": false}),
    );
    // The warm Idle pose can land before the character's secondary props are decoded.
    app.wait(Duration::from_secs(5), |a| a.snap()["dnd_prop"] == true);
    capture(&mut app, "17-dnd-mode", &[
        ("focus_mode", json!("do_not_disturb")),
        ("night", json!(false)),
        ("dnd", json!(true)),
        ("dnd_prop", json!(true)),
    ]);

    let path = dir.join("manifest.json");
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(&json!({"screens": screens})).unwrap(),
    )
    .unwrap();
    let failures: Vec<_> = screens
        .iter()
        .filter(|s| s["mismatches"].as_array().is_some_and(|m| !m.is_empty()))
        .map(|s| (&s["id"], &s["mismatches"]))
        .collect();
    assert!(
        failures.is_empty(),
        "incorrect projected screens: {failures:#?}"
    );
}

#[test]
fn loopback_snapshot_and_touch_use_the_same_window() {
    let mut app = Appliance::new(false);
    let addr = app.controller.start_mcp_http("127.0.0.1:0").unwrap();
    for (name, args) in [
        (
            "qa.touch",
            json!({"points": [[640, 20], [640, 100], [640, 260]]}),
        ),
        ("qa.snapshot", json!({})),
    ] {
        let response = std::thread::spawn(move || {
            let mut socket = std::net::TcpStream::connect(addr).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            let json = json!({"jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{"name":name, "arguments":args}});
            let body = json.to_string();
            write!(socket, "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            let mut response = String::new();
            socket.read_to_string(&mut response).unwrap();
            serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
        });
        assert!(app.wait(Duration::from_secs(4), |_| response.is_finished()));
        let result = response.join().unwrap()["result"].clone();
        assert_eq!(result["isError"], false, "{result}");
        if name == "qa.snapshot" {
            assert_eq!(
                result["structuredContent"]["control_open"],
                app.snap()["control_open"]
            );
            assert_eq!(result["structuredContent"]["page"], "home");
        }
    }
}

#[test]
fn render_portrait_800x1280_matrix() {
    let mut app = Appliance::new(true);
    app.sound_fixture("duck");
    app.sound_fixture("dump-truck");

    // Flip live to portrait (800x1280) via display.orientation_set and verify viewport resize.
    app.call("display.orientation_set", json!({"mode": "portrait"}));
    assert!(
        app.wait(Duration::from_secs(2), |a| {
            let s = a.snap();
            s["portrait"] == true && s["viewport_width"] == 800 && s["viewport_height"] == 1280
        }),
        "portrait viewport never settled: {}",
        app.snap()
    );

    let dir = std::env::var_os("QUACK_PORTRAIT_QA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("QUACK_QA_MATRIX_DIR")
                .map(|p| PathBuf::from(p).join("portrait"))
                .unwrap_or_else(|| PathBuf::from("/tmp/quack-qa-matrix/portrait"))
        });
    std::fs::create_dir_all(&dir).unwrap();

    let mut screens = Vec::new();
    let mut capture = |app: &mut Appliance, label: &str, expected: &[(&str, Value)]| {
        app.settle(TRANSITION);
        let file = format!("{label}.png");
        let path = dir.join(&file);
        app.save(&path);
        // Verify exact upright 800x1280 PNG header dimensions.
        let decoder = png::Decoder::new(std::io::BufReader::new(
            std::fs::File::open(&path).unwrap(),
        ));
        let reader = decoder.read_info().unwrap();
        assert_eq!(
            (reader.info().width, reader.info().height),
            (800, 1280),
            "{label} rendered wrong dimensions"
        );
        let snap = app.snap();
        let mismatches: Vec<_> = expected
            .iter()
            .filter_map(|(key, value)| {
                (snap[*key] != *value)
                    .then(|| format!("{key}: expected {value}, got {}", snap[*key]))
            })
            .collect();
        screens
            .push(json!({"id": label, "file": file, "snapshot": snap, "mismatches": mismatches}));
    };

    app.app("clock");
    capture(
        &mut app,
        "p01-clock-default",
        &[
            ("page", json!("home")),
            ("portrait", json!(true)),
            ("viewport_width", json!(800)),
            ("viewport_height", json!(1280)),
            ("character_visible", json!(false)),
        ],
    );

    // Single character in vertical top-clock + full-width stage stack.
    app.call("character.set", json!({"id": "alex", "visible": true}));
    app.call("settings.patch", json!({"presence_auto_sync": false}));
    app.wait(Duration::from_secs(3), |a| a.snap()["character_ready"] == true);
    capture(
        &mut app,
        "p02-clock-character",
        &[("portrait", json!(true)), ("character_ready", json!(true))],
    );

    // Family Gathering in portrait preserving proportional role scaling.
    app.call("settings.patch", json!({"presence_auto_sync": true}));
    app.controller.runtime().ctx.home_refresh.notify_one();
    app.wait(Duration::from_secs(3), |a| a.snap()["family_gathering"] == true);
    capture(
        &mut app,
        "p03-clock-family-stage",
        &[("portrait", json!(true)), ("family_gathering", json!(true))],
    );

    // Full-width 800px portrait Control Tray with 3x3 grid (incl. Rotation tile).
    app.ui.open_control();
    capture(
        &mut app,
        "p04-control-tray",
        &[
            ("portrait", json!(true)),
            ("control_open", json!(true)),
            ("control_y", json!(0.0)),
        ],
    );
    app.gesture(&[[400.0, 1180.0]]);
    app.settle(TRANSITION);

    // Single-column strict 2-size typography Settings with Orientation selector.
    app.app("settings");
    capture(
        &mut app,
        "p05-settings",
        &[
            ("portrait", json!(true)),
            ("page", json!("quack-settings")),
            ("orientation_mode", json!("portrait")),
        ],
    );

    // 2x4 Home devices grid + Who's home strip.
    app.app("home");
    capture(
        &mut app,
        "p06-home-2x4",
        &[("portrait", json!(true)), ("page", json!("home-app"))],
    );

    // 2-column Apps grid.
    app.call("settings.patch", json!({"launcher": "grid"}));
    app.app("apps");
    capture(
        &mut app,
        "p07-apps-grid",
        &[
            ("portrait", json!(true)),
            ("page", json!("apps")),
            ("apps_layout", json!("grid")),
        ],
    );

    // Vertical Music + Synced Lyrics screen.
    app.call(
        "music.play",
        json!({"query": "Golden Hour", "provider": "spotify"}),
    );
    app.call("music.lyrics", json!({"action": "show"}));
    app.app("airplay");
    capture(
        &mut app,
        "p08-music-lyrics",
        &[("portrait", json!(true)), ("page", json!("airplay"))],
    );
    app.call("media.stop", json!({}));

    // Portrait Voice Speaking view.
    app.call("settings.patch", json!({"character_visible": false}));
    app.app("clock");
    let voice = app.start_voice();
    voice.push(VoiceEvent::InputTranscriptComplete(Some(
        "Rotate to portrait".into(),
    )));
    voice.push(VoiceEvent::OutputTranscript(
        "Portrait mode is ready.".into(),
    ));
    voice.push(VoiceEvent::AudioPcm24k(vec![0; 4800]));
    capture(
        &mut app,
        "p09-voice-speaking",
        &[("portrait", json!(true)), ("state", json!("speaking"))],
    );
    voice.push(VoiceEvent::TurnComplete);
    voice.push(VoiceEvent::ToolCall {
        call_id: "portrait-end".into(),
        name: "conversation_end".into(),
        arguments: json!({}),
    });
    assert!(app.wait(Duration::from_secs(5), |a| {
        voice.closed() && a.snap()["state"] == "home"
    }));

    // Sleep Focus stacked dim clock (zero chrome, zero animation).
    app.call("focus.set", json!({"mode": "sleep"}));
    capture(
        &mut app,
        "p10-night-mode",
        &[
            ("portrait", json!(true)),
            ("focus_mode", json!("sleep")),
            ("night", json!(true)),
            ("night_layout", json!(true)),
        ],
    );

    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_vec_pretty(&json!({"screens": screens})).unwrap(),
    )
    .unwrap();
    let failures: Vec<_> = screens
        .iter()
        .filter(|s| s["mismatches"].as_array().is_some_and(|m| !m.is_empty()))
        .map(|s| (&s["id"], &s["mismatches"]))
        .collect();
    assert!(
        failures.is_empty(),
        "incorrect portrait screens: {failures:#?}"
    );
}
