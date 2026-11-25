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
