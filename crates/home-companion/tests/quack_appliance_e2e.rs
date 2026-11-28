// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! End-to-End Headless & 100% Silent Integration Suite for Project Quack (`quack-agent` wired into
//! `home-companion` + Slint `CompanionWindow`).
//!
//! Safety guarantees:
//! - ZERO audio playback / ZERO ALSA calls.
//! - ZERO live Gemini API calls (in-process scripted `VoiceSession`).
//! - ZERO network touches outside `127.0.0.1:0` loopback for inbound MCP HTTP verification.

#[path = "support/character_fixtures.rs"]
mod character_fixtures;

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use home_companion::config::Config;
use home_companion::core::Phase;
use home_companion::quack_bridge::QuackApplianceController;
use home_companion::settings::FirstStart;
use home_companion::ui::Screen;
use home_companion::ui::character_switch::CharacterSwitcher;
use home_companion::ui::renderer::{Kind, prepare_fb};
use home_companion::ui::screen::{ScreenOptions, Ui, UiOptions};
use home_companion::ui::sw::CompanionWindow;
use quack_agent::policy::CallerPrincipal;
use quack_agent::state::LauncherMode;
use quack_agent::voice::{VoiceEvent, VoiceSession};
use serde_json::{Value, json};
use slint::{Rgba8Pixel, SharedPixelBuffer};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf()
}

fn fresh_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "quack-e2e-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp state dir");
    dir
}

fn no_ha_quack_config(state_dir: &Path) -> Config {
    let root = repo_root();
    let mut cfg = Config::default();
    cfg.paths.state_dir = state_dir.to_string_lossy().into_owned();
    cfg.character.dir = root.join("characters/alfred").to_string_lossy().into_owned();
    cfg.character.language = "en".into();
    cfg.home_assistant.url.clear();
    cfg.audio.backend = "null".into();
    cfg.ui.renderer = "headless".into();
    cfg.quack.enabled = true;
    let chars = state_dir.join("characters");
    character_fixtures::install(&chars, &root.join("characters"));
    cfg.quack.characters_dir = chars.to_string_lossy().into_owned();
    cfg.quack.packs_dir = state_dir.join("packs").to_string_lossy().into_owned();
    cfg.quack.mcp_bind = "127.0.0.1:0".into();
    cfg
}

fn pixel_at(buf: &SharedPixelBuffer<Rgba8Pixel>, x: usize, y: usize) -> Rgba8Pixel {
    buf.as_slice()[y * buf.width() as usize + x]
}

/// In-process scripted `VoiceSession` for deterministic, zero-network, 100%-silent E2E voice tests.
struct ScriptedVoiceSession {
    events: Mutex<VecDeque<VoiceEvent>>,
    pcm_bytes_received: Mutex<usize>,
    committed: Mutex<usize>,
    sent_texts: Mutex<Vec<String>>,
    tool_responses: Mutex<Vec<(String, String, Value)>>,
    interrupted_calls: Mutex<usize>,
}

impl ScriptedVoiceSession {
    fn new(events: Vec<VoiceEvent>) -> Self {
        Self {
            events: Mutex::new(VecDeque::from(events)),
            pcm_bytes_received: Mutex::new(0),
            committed: Mutex::new(0),
            sent_texts: Mutex::new(Vec::new()),
            tool_responses: Mutex::new(Vec::new()),
            interrupted_calls: Mutex::new(0),
        }
    }

    fn pcm_bytes_received(&self) -> usize {
        *self.pcm_bytes_received.lock().unwrap()
    }

    fn commit_count(&self) -> usize {
        *self.committed.lock().unwrap()
    }

    fn tool_responses(&self) -> Vec<(String, String, Value)> {
        self.tool_responses.lock().unwrap().clone()
    }
}

#[async_trait]
impl VoiceSession for ScriptedVoiceSession {
    fn backend_name(&self) -> &'static str {
        "scripted-mock-voice"
    }

    async fn send_pcm16_16k(&self, pcm_bytes: &[u8]) -> Result<(), String> {
        *self.pcm_bytes_received.lock().unwrap() += pcm_bytes.len();
        Ok(())
    }

    async fn commit_audio(&self) -> Result<(), String> {
        *self.committed.lock().unwrap() += 1;
        Ok(())
    }

    async fn send_text(&self, text: &str) -> Result<(), String> {
        self.sent_texts.lock().unwrap().push(text.to_string());
        Ok(())
    }

    async fn send_tool_response(
        &self,
        call_id: &str,
        name: &str,
        response: Value,
    ) -> Result<(), String> {
        self.tool_responses
            .lock()
            .unwrap()
            .push((call_id.to_string(), name.to_string(), response));
        Ok(())
    }

    async fn interrupt(&self) -> Result<(), String> {
        *self.interrupted_calls.lock().unwrap() += 1;
        Ok(())
    }

    async fn next_event(&self, _timeout: Duration) -> Result<Option<VoiceEvent>, String> {
        Ok(self.events.lock().unwrap().pop_front())
    }

    async fn close(&self) -> Result<(), String> {
        Ok(())
    }
}

/// Minimal HTTP/1.1 JSON-RPC POST client over loopback TCP (zero external HTTP client deps).
fn mcp_http_post(addr: SocketAddr, body: &Value) -> (u16, Value) {
    let payload = body.to_string();
    let req = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    let mut stream = TcpStream::connect(addr).expect("connect to loopback MCP HTTP server");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    stream.write_all(req.as_bytes()).expect("write HTTP POST");
    stream.flush().expect("flush HTTP POST");

    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read HTTP response");
    let (head, resp_body) = raw
        .split_once("\r\n\r\n")
        .expect("HTTP response header/body separator");
    let status_code: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .expect("HTTP status code");
    let json_body: Value = if resp_body.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(resp_body).expect("parse MCP JSON-RPC response")
    };
    (status_code, json_body)
}

/// Test 1 — Clean No-HA Boot:
/// Build `QuackApplianceController` with NO Home Assistant config, project to headless
/// `CompanionWindow`, verify `ha_configured == false`, `app.list` omits `"home"`, and
/// 1280×800 headless snapshot renders pure `#000000` Flip Clock cleanly.
fn scenario_1_clean_no_ha_boot(screen: &CompanionWindow) {
    let state_dir = fresh_temp_dir("no-ha");
    let cfg = no_ha_quack_config(&state_dir);
    let controller =
        QuackApplianceController::from_config(&cfg).expect("no-HA QuackApplianceController boot");

    let mut switcher = CharacterSwitcher::new(vec![controller.characters_dir().to_path_buf()])
        .expect("CharacterSwitcher init");

    Screen::set_still(screen, true);
    Screen::set_clock(screen, "07:24");
    Screen::set_date(screen, "Tuesday 24 November");
    Screen::set_page(screen, "home");
    Screen::set_state(screen, "home");
    controller.sync_runtime_to_screen(screen, Some(&mut switcher));

    assert!(
        !controller.runtime().home_configured(),
        "Home Assistant must not be configured when home_assistant.url is empty"
    );
    assert!(
        !screen.get_ha_configured(),
        "Slint Screen ha_configured must be false on clean no-HA boot"
    );
    assert!(
        !screen.get_character_visible(),
        "Character must stay off by default on clean boot"
    );
    assert_eq!(screen.get_clock_face(), "minimal");

    let app_list = controller.invoke_sync(CallerPrincipal::TouchUi, "app.list", json!({}));
    assert!(app_list.ok, "app.list must succeed without HA");
    let apps = app_list.output["apps"]
        .as_array()
        .expect("app.list returns apps array");
    let has_home = apps
        .iter()
        .any(|a| a.get("id").and_then(Value::as_str) == Some("home") || a.as_str() == Some("home"));
    assert!(!has_home, "app.list must omit 'home' when HA is unconfigured");

    let snap = screen
        .window()
        .take_snapshot()
        .expect("1280x800 headless snapshot");
    assert_eq!(snap.width(), 1280);
    assert_eq!(snap.height(), 800);
    let corner = pixel_at(&snap, 16, 16);
    assert_eq!(
        (corner.r, corner.g, corner.b),
        (0, 0, 0),
        "default Minimal Clock background must be pure #000000"
    );

    let _ = std::fs::remove_dir_all(&state_dir);
}

/// Test 2 — Direct Voice -> Tool Registry -> Slint UI (Zero Wyoming, Zero Vosk Reflex):
/// Scripted in-process `VoiceSession` emits `sounds_play("duck")`, `character_set("alex", visible=true)`,
/// `timer_set(180)`, `settings_patch(clock_face="flip")`, and `settings_undo`, plus a barge-in
/// fencing check. Verifies tool execution, tool responses, turn traces, and Slint UI projection.
fn scenario_2_direct_voice_to_tool_registry_to_slint_ui(screen: &CompanionWindow) {
    let state_dir = fresh_temp_dir("voice");
    let cfg = no_ha_quack_config(&state_dir);
    let controller =
        QuackApplianceController::from_config(&cfg).expect("controller for direct voice");
    let mut switcher = CharacterSwitcher::new(vec![controller.characters_dir().to_path_buf()])
        .expect("CharacterSwitcher init");

    let mock_session = ScriptedVoiceSession::new(vec![
        VoiceEvent::SessionReady,
        VoiceEvent::InputTranscript(
            "Play a duck, show Alex, set a 3 minute timer, switch to flip clock, then undo".into(),
        ),
        VoiceEvent::ToolCall {
            call_id: "call-1".into(),
            name: "sounds_play".into(),
            arguments: json!({ "subject": "duck" }),
        },
        VoiceEvent::ToolCall {
            call_id: "call-2".into(),
            name: "character_set".into(),
            arguments: json!({ "id": "alex", "visible": true }),
        },
        VoiceEvent::ToolCall {
            call_id: "call-3".into(),
            name: "timer_set".into(),
            arguments: json!({ "duration_secs": 180, "label": "Pasta" }),
        },
        VoiceEvent::ToolCall {
            call_id: "call-4".into(),
            name: "settings_patch".into(),
            arguments: json!({ "clock_face": "flip" }),
        },
        VoiceEvent::ToolCall {
            call_id: "call-5".into(),
            name: "settings_undo".into(),
            arguments: json!({}),
        },
        VoiceEvent::AudioPcm24k(vec![0u8; 960]),
        VoiceEvent::OutputTranscript("Quack! Done and restored your minimal clock.".into()),
        VoiceEvent::TurnComplete,
    ]);

    // 40 ms silent 16 kHz PCM16 fixture (2 chunks of 640 bytes), zero ALSA / zero speaker output.
    let silent_pcm_fixture = vec![0u8; 1280];
    let outcome = controller
        .run_direct_voice_turn(
            &mock_session,
            "Play a duck, switch to Alex, set a 3 minute timer",
            Some(&silent_pcm_fixture),
        )
        .expect("direct voice turn succeeds");

    assert!(!outcome.interrupted);
    assert_eq!(mock_session.pcm_bytes_received(), 1280);
    assert_eq!(mock_session.commit_count(), 1);
    assert_eq!(outcome.tool_calls.len(), 5, "all 5 scripted tool calls must run");
    for tc in &outcome.tool_calls {
        assert!(tc.ok, "tool {} failed: {}", tc.tool, tc.output);
    }
    assert_eq!(
        mock_session.tool_responses().len(),
        5,
        "all 5 tool responses must be returned to VoiceSession"
    );
    assert_eq!(outcome.audio_pcm24k_bytes, 960);

    // Verify turn trace recorded in `runtime.ctx.traces`.
    let traces = controller.runtime().ctx.traces.recent(5);
    assert_eq!(traces.len(), 1);
    assert_eq!(traces[0].turn_id, outcome.turn_id);
    assert_eq!(traces[0].tools.len(), 5);
    assert_eq!(traces[0].status, "ok");

    // Verify active timer exists in TimerStore.
    let timers = controller.runtime().ctx.timers.list();
    assert_eq!(timers.len(), 1);
    assert_eq!(timers[0].duration_secs, 180);

    // Project onto headless CompanionWindow and verify state + 1280x800 render.
    Screen::set_still(screen, true);
    Screen::set_page(screen, "home");
    Screen::set_state(screen, "home");
    controller.sync_runtime_to_screen(screen, Some(&mut switcher));

    assert_eq!(screen.get_character_id(), "alex");
    assert!(screen.get_character_visible());
    assert_eq!(
        screen.get_clock_face(),
        "minimal",
        "Minimal Clock must be restored after settings_undo"
    );

    let snap = screen
        .window()
        .take_snapshot()
        .expect("1280x800 snapshot after direct voice turn");
    assert_eq!(snap.width(), 1280);
    assert_eq!(snap.height(), 800);

    // Verify monotonic turn_id fencing on barge-in / interrupt.
    let before_turn = controller.runtime().ctx.sessions.current_turn_id();
    let barge_in_session = ScriptedVoiceSession::new(vec![
        VoiceEvent::SessionReady,
        VoiceEvent::Interrupted,
        VoiceEvent::AudioPcm24k(vec![0u8; 480]),
    ]);
    let barge_outcome = controller
        .run_direct_voice_turn(&barge_in_session, "Actually stop", None)
        .expect("barge-in turn completes cleanly");
    assert!(barge_outcome.interrupted);
    assert!(
        controller.runtime().ctx.sessions.current_turn_id() > barge_outcome.turn_id,
        "barge-in must advance monotonic turn_id past the interrupted turn ({before_turn} -> {})",
        barge_outcome.turn_id
    );

    let _ = std::fs::remove_dir_all(&state_dir);
}

/// Test 3 — Live Inbound MCP HTTP Server -> Slint UI Round-Trip:
/// Starts `controller.start_mcp_http("127.0.0.1:0")`, sends real JSON-RPC 2.0 HTTP POST requests
/// (`initialize`, `tools/list`, `tools/call` for `character.set`, `sounds.search`, `jobs.list`,
/// `settings.patch`, `settings.undo`), verifies `sync_runtime_to_screen` reflects every change on
/// `CompanionWindow`, and checks Slint touch callback wiring into the same Tool Registry.
fn scenario_3_live_inbound_mcp_http_to_slint_ui(screen: &CompanionWindow) {
    let state_dir = fresh_temp_dir("mcp-http");
    let cfg = no_ha_quack_config(&state_dir);
    let controller =
        QuackApplianceController::from_config(&cfg).expect("controller for MCP HTTP round-trip");
    let mut switcher = CharacterSwitcher::new(vec![controller.characters_dir().to_path_buf()])
        .expect("CharacterSwitcher init");

    let addr = controller
        .start_mcp_http("127.0.0.1:0")
        .expect("bind loopback MCP HTTP server");

    // 1. initialize
    let (status, init_resp) = mcp_http_post(
        addr,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-11-25" }
        }),
    );
    assert_eq!(status, 200);
    assert_eq!(init_resp["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "quack-agent");

    // 2. tools/list
    let (status, list_resp) = mcp_http_post(
        addr,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }),
    );
    assert_eq!(status, 200);
    let tools = list_resp["result"]["tools"]
        .as_array()
        .expect("tools/list array");
    let tool_names: Vec<&str> = tools
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str))
        .collect();
    for expected in [
        "character.set",
        "sounds.search",
        "jobs.list",
        "settings.patch",
        "settings.undo",
    ] {
        assert!(
            tool_names.contains(&expected),
            "MCP tools/list missing {expected}"
        );
    }
    assert!(
        !tool_names.iter().any(|n| n.starts_with("home.")),
        "home.* tools must stay unregistered when HA is unconfigured"
    );

    // 3. tools/call: character.set -> sam, visible=true
    let (status, resp) = mcp_http_post(
        addr,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "character.set",
                "arguments": { "id": "sam", "visible": true }
            }
        }),
    );
    assert_eq!(status, 200);
    assert_eq!(resp["result"]["isError"], false);
    assert_eq!(resp["result"]["structuredContent"]["id"], "sam");

    // 4. tools/call: sounds.search
    let (status, resp) = mcp_http_post(
        addr,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "sounds.search",
                "arguments": { "query": "duck" }
            }
        }),
    );
    assert_eq!(status, 200);
    assert_eq!(resp["result"]["isError"], false);

    // 5. tools/call: jobs.list
    let (status, resp) = mcp_http_post(
        addr,
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "jobs.list",
                "arguments": {}
            }
        }),
    );
    assert_eq!(status, 200);
    assert_eq!(resp["result"]["isError"], false);
    assert_eq!(resp["result"]["structuredContent"]["active_count"], 0);

    // 6. tools/call: settings.patch (clock_face="flip", launcher="grid")
    let (status, resp) = mcp_http_post(
        addr,
        &json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "settings.patch",
                "arguments": { "clock_face": "flip", "launcher": "grid" }
            }
        }),
    );
    assert_eq!(status, 200);
    assert_eq!(resp["result"]["isError"], false);

    Screen::set_still(screen, true);
    Screen::set_page(screen, "home");
    Screen::set_state(screen, "home");
    controller.sync_runtime_to_screen(screen, Some(&mut switcher));

    assert_eq!(screen.get_character_id(), "sam");
    assert!(screen.get_character_visible());
    assert_eq!(screen.get_clock_face(), "flip");
    assert_eq!(screen.get_apps_layout(), "grid");

    // 7. tools/call: settings.undo -> restores minimal clock & carousel launcher
    let (status, resp) = mcp_http_post(
        addr,
        &json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "settings.undo",
                "arguments": {}
            }
        }),
    );
    assert_eq!(status, 200);
    assert_eq!(resp["result"]["isError"], false);

    controller.sync_runtime_to_screen(screen, Some(&mut switcher));
    assert_eq!(screen.get_clock_face(), "minimal");
    // Apps UI is intentionally Grid-only while settings.undo still restores persisted launcher state.
    assert_eq!(screen.get_apps_layout(), "grid");
    assert_eq!(screen.get_character_id(), "sam");

    // Verify Slint touchscreen callbacks hit the exact same QuackRuntime Tool Registry.
    QuackApplianceController::wire_screen_callbacks(screen, Arc::clone(&controller));
    screen.invoke_apps_layout_changed("watch".into());
    let deadline = Instant::now() + Duration::from_secs(2);
    while controller.runtime().ctx.settings.get().launcher != LauncherMode::Watch
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        controller.runtime().ctx.settings.get().launcher,
        LauncherMode::Watch
    );
    controller.sync_runtime_to_screen(screen, Some(&mut switcher));
    assert_eq!(screen.get_apps_layout(), "grid");

    let snap = screen
        .window()
        .take_snapshot()
        .expect("1280x800 snapshot after MCP + touch round-trip");
    assert_eq!(snap.width(), 1280);
    assert_eq!(snap.height(), 800);

    controller.stop_mcp_http();
    let _ = std::fs::remove_dir_all(&state_dir);
}

fn count_stage_left_diff_pixels(
    a: &SharedPixelBuffer<Rgba8Pixel>,
    b: &SharedPixelBuffer<Rgba8Pixel>,
) -> usize {
    let mut diff = 0usize;
    for y in 80..760 {
        for x in 20..460 {
            let pa = pixel_at(a, x, y);
            let pb = pixel_at(b, x, y);
            let dr = (pa.r as i16 - pb.r as i16).abs();
            let dg = (pa.g as i16 - pb.g as i16).abs();
            let db = (pa.b as i16 - pb.b as i16).abs();
            if dr + dg + db > 24 {
                diff += 1;
            }
        }
    }
    diff
}

/// Test 4 — Regression: Live `Ui` loop (`alfred` base + `animations: true`) MUST NEVER overwrite
/// a runtime Character Pack switch (`alex`, `sam`) or re-paint Alfred when characters are off.
///
/// Reproduces the exact on-device Unit 01 bug where `CharacterSwitcher` switched to `alex` while
/// `Ui::show` / `Ui::poll` / `Ui::set_pose` / `Ui::step` overwrote the stage with Alfred's pose
/// or animation frames.
fn scenario_4_quack_character_switch_not_overwritten_by_ui_alfred(screen: CompanionWindow) {
    let state_dir = fresh_temp_dir("char-regression");
    let cfg = no_ha_quack_config(&state_dir);
    let controller =
        QuackApplianceController::from_config(&cfg).expect("controller for char regression");
    let mut switcher = CharacterSwitcher::new(vec![controller.characters_dir().to_path_buf()])
        .expect("CharacterSwitcher init");

    // Initialize full `Ui` with Alfred as the base character and animations enabled (same as device).
    let alfred = Rc::new(character::load(&repo_root().join("characters/alfred")).expect("alfred"));
    let (core_tx, _core_rx) = std::sync::mpsc::channel();
    let opts = UiOptions {
        locales: locale::repo_locales(),
        language: "en".into(),
        sample_weather: false,
        demo: None,
        screen: ScreenOptions {
            backlight: String::new(),
            animations: true,
            ..Default::default()
        },
        state_dir: Some(state_dir.clone()),
        ha_linked: false,
        ha_host: None,
        setup_at_start: false,
        first_start: FirstStart {
            language: false,
            home_assistant: false,
        },
        link: None,
        update: None,
        quack_managed_character: true,
    };
    let ui = Ui::new(screen, alfred, opts, core_tx).expect("Ui::new in Quack mode");
    Screen::set_still(&ui.screen, true);
    Screen::set_clock(&ui.screen, "06:40");
    Screen::set_date(&ui.screen, "Wednesday 25 November");
    Screen::set_page(&ui.screen, "home");

    // 1. Show Alfred explicitly and capture stage-left baseline pixels.
    let res = controller.invoke_sync(
        CallerPrincipal::ExternalMcp,
        "character.set",
        json!({ "id": "alfred", "visible": true }),
    );
    assert!(res.ok, "character.set(alfred) must succeed");
    controller.sync_runtime_to_screen(&ui.screen, Some(&mut switcher));
    ui.show(Phase::Home);
    ui.poll();
    ui.step();
    let snap_alfred = ui.screen.window().take_snapshot().expect("snapshot alfred");
    assert_eq!(ui.screen.get_character_id(), "alfred");
    assert_eq!(ui.screen.get_frame().size().width, 0);

    // 2. Switch to Alex, then run every `Ui` refresh path that previously overwrote Alex with Alfred.
    let res = controller.invoke_sync(
        CallerPrincipal::ExternalMcp,
        "character.set",
        json!({ "id": "alex", "visible": true }),
    );
    assert!(res.ok, "character.set(alex) must succeed");
    controller.sync_runtime_to_screen(&ui.screen, Some(&mut switcher));
    ui.show(Phase::Home);
    ui.poll();
    ui.step();
    ui.tick_clock();
    let snap_alex = ui.screen.window().take_snapshot().expect("snapshot alex");
    assert_eq!(ui.screen.get_character_id(), "alex");
    assert_eq!(ui.screen.get_character_name(), "Alex");
    assert!(ui.screen.get_character_visible());
    assert_eq!(
        ui.screen.get_frame().size().width,
        0,
        "Alfred animation frame must never overlay Alex"
    );
    let diff_alfred_alex = count_stage_left_diff_pixels(&snap_alfred, &snap_alex);
    assert!(
        diff_alfred_alex > 20_000,
        "rendered stage-left pixels for Alex must differ markedly from Alfred (got only {diff_alfred_alex} changed px)"
    );

    // 3. Switch to Sam, verify rendered stage pixels differ from both Alfred and Alex, and Alex evicted.
    let res = controller.invoke_sync(
        CallerPrincipal::ExternalMcp,
        "character.set",
        json!({ "id": "sam", "visible": true }),
    );
    assert!(res.ok, "character.set(sam) must succeed");
    controller.sync_runtime_to_screen(&ui.screen, Some(&mut switcher));
    ui.show(Phase::Listening);
    ui.poll();
    ui.step();
    let snap_sam = ui.screen.window().take_snapshot().expect("snapshot sam");
    assert_eq!(ui.screen.get_character_id(), "sam");
    assert_eq!(ui.screen.get_character_name(), "Sam");
    assert_eq!(switcher.last_evicted_id(), Some("alex"));
    assert!(
        count_stage_left_diff_pixels(&snap_alfred, &snap_sam) > 20_000,
        "Sam must not be overwritten by Alfred"
    );
    assert!(
        count_stage_left_diff_pixels(&snap_alex, &snap_sam) > 20_000,
        "Sam must differ visually from Alex"
    );

    // 4. Toggle character_visible=false and verify Ui::show does not resurrect Alfred on pure #000000.
    let res = controller.invoke_sync(
        CallerPrincipal::ExternalMcp,
        "settings.patch",
        json!({ "character_visible": false }),
    );
    assert!(res.ok);
    controller.sync_runtime_to_screen(&ui.screen, Some(&mut switcher));
    ui.show(Phase::Home);
    ui.poll();
    ui.step();
    let snap_off = ui.screen.window().take_snapshot().expect("snapshot off");
    assert!(!ui.screen.get_character_visible());
    let stage_center = pixel_at(&snap_off, 220, 420);
    assert_eq!(
        (stage_center.r, stage_center.g, stage_center.b),
        (0, 0, 0),
        "stage-left must remain pure #000000 when character_visible is false"
    );

    let _ = std::fs::remove_dir_all(&state_dir);
}

#[test]
fn quack_appliance_e2e_no_ha_direct_voice_and_mcp_http() {
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    scenario_1_clean_no_ha_boot(&prepared.screen);
    scenario_2_direct_voice_to_tool_registry_to_slint_ui(&prepared.screen);
    scenario_3_live_inbound_mcp_http_to_slint_ui(&prepared.screen);
    scenario_4_quack_character_switch_not_overwritten_by_ui_alfred(prepared.screen);
}
