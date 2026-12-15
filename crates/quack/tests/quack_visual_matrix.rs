// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

#![cfg(feature = "qa")]

#[path = "support/appliance_harness.rs"]
mod appliance_harness;

use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use appliance_harness::Appliance;
use quack::ui::Screen;
use quack_agent::state::SettingsPatch;
use quack_agent::voice::VoiceEvent;
use serde_json::{Value, json};

const TRANSITION: Duration = Duration::from_millis(420);

fn assert_legacy_cast_keeps_clock_pixels(app: &mut Appliance) {
    app.ui.screen.set_still(true);
    Screen::set_clock(&app.ui.screen, "07:24");
    let before = app.ui.screen.window().take_snapshot().unwrap();
    let settings = app
        .controller
        .runtime()
        .ctx
        .settings
        .patch(SettingsPatch {
            character_visible: Some(true),
            presence_auto_sync: Some(false),
            custom_family_group: Some(vec!["alex".into(), "sam".into()]),
            ..Default::default()
        })
        .expect("load legacy cast settings");
    assert!(settings.character_visible);
    assert_eq!(settings.custom_family_group, ["alex", "sam"]);
    app.controller.mark_ui_dirty();
    app.settle(TRANSITION);
    Screen::set_clock(&app.ui.screen, "07:24");
    let after = app.ui.screen.window().take_snapshot().unwrap();
    assert!(before.as_bytes() == after.as_bytes(), "legacy settings changed Clock pixels");
    app.ui.screen.set_still(false);
}

#[test]
fn render_projected_screen_matrix() {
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
        &[("page", json!("home"))],
    );
    assert_legacy_cast_keeps_clock_pixels(&mut app);
    app.gesture(&[[640.0, 400.0]]);
    capture(&mut app, "02-clock-controls", &[("page", json!("home"))]);
    app.ui.open_control();
    capture(
        &mut app,
        "03-control-tray-open",
        &[("control_open", json!(true)), ("control_y", json!(0.0))],
    );
    app.gesture(&[[640.0, 750.0]]);
    app.app("settings");
    capture(
        &mut app,
        "04-settings",
        &[("page", json!("quack-settings"))],
    );
    app.app("home");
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
    voice.push(VoiceEvent::InputSpeechEnded);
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

    app.app("apps");
    capture(
        &mut app,
        "12-apps-grid",
        &[
            ("page", json!("apps")),
            ("state", json!("home")),
        ],
    );
    app.app("youtube");
    capture(&mut app, "13-youtube", &[("page", json!("youtube"))]);
    app.app("clock");
    app.call("focus.set", json!({"mode": "sleep"}));
    capture(&mut app, "14-night-mode", &[
        ("focus_mode", json!("sleep")),
        ("night", json!(true)),
        ("night_layout", json!(true)),
        ("dnd", json!(true)),
    ]);
    app.call("focus.set", json!({"mode": "do_not_disturb"}));
    capture(&mut app, "15-dnd-mode", &[
        ("focus_mode", json!("do_not_disturb")),
        ("night", json!(false)),
        ("dnd", json!(true)),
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
        ("qa.wait_for", json!({"page": "impossible-page", "timeout_ms": 2_250})),
        ("qa.record", json!({"action": "start", "max_frames": 4})),
        ("qa.lease", json!({"action": "release"})),
        ("qa.record", json!({"action": "stop"})),
    ] {
        let expect_discarded = name == "qa.record" && args["action"] == "stop";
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
        if name == "qa.wait_for" {
            assert_eq!(result["isError"], true, "{result}");
            let error = result["structuredContent"]["error"].as_str().unwrap();
            assert!(error.starts_with("qa.wait_for timed out after "), "{error}");
            assert!(error.contains("last snapshot:"), "{error}");
            continue;
        }
        if expect_discarded {
            assert_eq!(result["isError"], true, "{result}");
            assert_eq!(result["structuredContent"]["error"], "no active qa.record session");
            continue;
        }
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
fn qa_lease_release_restores_volume_muted_and_morning_weather() {
    let mut app = Appliance::new(false);
    let addr = app.controller.start_mcp_http("127.0.0.1:0").unwrap();
    let mcp = |app: &mut Appliance, name: &'static str, args: Value| -> Value {
        let response = std::thread::spawn(move || {
            let mut socket = std::net::TcpStream::connect(addr).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            let body = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": name, "arguments": args }
            })
            .to_string();
            write!(
                socket,
                "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            let mut response = String::new();
            socket.read_to_string(&mut response).unwrap();
            serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
        });
        assert!(app.wait(Duration::from_secs(4), |_| response.is_finished()));
        let res = response.join().unwrap()["result"].clone();
        assert_eq!(res["isError"], false, "{name}: {res}");
        res["structuredContent"].clone()
    };

    app.call(
        "settings.patch",
        json!({ "volume": 65, "muted": false, "morning_weather_enabled": false }),
    );
    mcp(&mut app, "qa.lease", json!({ "action": "acquire", "audible": false, "ttl_secs": 60 }));
    app.call(
        "settings.patch",
        json!({ "volume": 40, "muted": true, "morning_weather_enabled": true }),
    );
    let during = app.call("settings.get", json!({}));
    assert_eq!(during["settings"]["volume"], 40);
    assert_eq!(during["settings"]["muted"], true);
    assert_eq!(during["settings"]["morning_weather_enabled"], true);

    mcp(&mut app, "qa.lease", json!({ "action": "release" }));
    let restored = app.call("settings.get", json!({}));
    assert_eq!(restored["settings"]["volume"], 65);
    assert_eq!(restored["settings"]["muted"], false);
    assert_eq!(restored["settings"]["morning_weather_enabled"], false);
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
        ],
    );

    assert_legacy_cast_keeps_clock_pixels(&mut app);
    app.gesture(&[[400.0, 640.0]]);
    capture(
        &mut app,
        "p02-clock-controls",
        &[("portrait", json!(true)), ("page", json!("home"))],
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

    // Single-column Settings at the orientation selected for this test.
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

    // Portrait Home devices grid.
    app.app("home");
    capture(
        &mut app,
        "p06-home-2x4",
        &[("portrait", json!(true)), ("page", json!("home-app"))],
    );

    // 2-column Apps grid.
    app.app("apps");
    capture(
        &mut app,
        "p07-apps-grid",
        &[
            ("portrait", json!(true)),
            ("page", json!("apps")),
        ],
    );

    // Vertical Music + Synced Lyrics screen (ingested via Spotify Connect receiver state).
    app.controller.runtime().ctx.music.ingest_receiver_state(
        "spotify",
        quack_agent::music::MusicProviderKind::Spotify,
        "Spotify",
        "Golden Hour",
        "Fixture Artist",
        Some("Golden Hour".to_string()),
        None,
        true,
        12_000,
        Some(210_000),
        12_000,
        quack_agent::music::ClockConfidence::Exact,
        None,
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

    // Exit Sleep Focus before capturing Portrait Sounds Grid & Active Full-Bleed Overlay.
    app.call("focus.set", json!({"mode": "off"}));
    app.app("sounds");
    app.wait(Duration::from_secs(5), |a| {
        a.snap()["sounds_thumbnails"].as_u64().unwrap_or(0) >= 2
    });
    capture(
        &mut app,
        "p11-sounds-grid",
        &[("portrait", json!(true)), ("page", json!("sounds-library"))],
    );
    app.call("sounds.play", json!({"subject": "duck"}));
    app.wait(Duration::from_secs(3), |a| {
        a.snap()["sounds_image_ready"] == true
    });
    capture(
        &mut app,
        "p12-sounds-active",
        &[
            ("portrait", json!(true)),
            ("sounds_image_ready", json!(true)),
        ],
    );
    app.call("media.stop", json!({}));

    // Pixel-level seam check: bottom scrim in 800x1280 portrait must NOT end at y=800.
    let p12_path = dir.join("p12-sounds-active.png");
    let mut decoder = png::Decoder::new(std::io::BufReader::new(
        std::fs::File::open(&p12_path).unwrap(),
    ));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().unwrap();
    let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut buf).unwrap();
    assert_eq!((info.width, info.height), (800, 1280));
    let channels = info.color_type.samples();
    let mean_luma = |y_range: std::ops::Range<usize>| -> f64 {
        let mut sum = 0.0f64;
        let mut count = 0usize;
        for y in y_range {
            let row = &buf[y * info.line_size..];
            for x in 120..680usize {
                let p = &row[x * channels..];
                sum += 0.2126 * p[0] as f64 + 0.7152 * p[1] as f64 + 0.0722 * p[2] as f64;
                count += 1;
            }
        }
        sum / count as f64
    };
    let mean_above = mean_luma(786..796);
    let mean_below = mean_luma(804..814);
    let jump = mean_below - mean_above;
    eprintln!(
        "p12-sounds-active y=800 luma check: above={mean_above:.2}, below={mean_below:.2}, jump={jump:.2}"
    );
    assert!(
        jump < 25.0,
        "p12-sounds-active has a sharp dark-to-bright seam at y=800: above={mean_above:.2}, below={mean_below:.2}, jump={jump:.2}"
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

#[test]
fn render_portrait_800x1280_youtube_active() {
    let mut app = Appliance::new(true);
    app.call("display.orientation_set", json!({"mode": "portrait"}));
    assert!(app.wait(Duration::from_secs(2), |a| {
        let s = a.snap();
        s["portrait"] == true && s["viewport_width"] == 800 && s["viewport_height"] == 1280
    }));
    let dir = std::env::var_os("QUACK_PORTRAIT_QA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/quack-qa-matrix/portrait"));
    std::fs::create_dir_all(&dir).unwrap();
    app.app("youtube");
    app.settle(TRANSITION);
    let path = dir.join("p13-youtube-active.png");
    app.save(&path);
    let decoder = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(&path).unwrap()));
    let reader = decoder.read_info().unwrap();
    assert_eq!((reader.info().width, reader.info().height), (800, 1280));
    let snap = app.snap();
    assert_eq!(snap["portrait"], true);
    assert_eq!(snap["page"], "youtube");
}
