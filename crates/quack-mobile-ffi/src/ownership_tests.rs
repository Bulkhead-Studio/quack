// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! End-to-end admission through the phone's C API and a paired, loopback display.
use super::*;
use quack_agent::companion::{CompanionConfig, CompanionServerHandle, start_companion_server};
use quack_agent::mobile_priority::WakePhaseSnapshot;
use tempfile::TempDir;

pub(super) struct Display {
    _dir: TempDir,
    pub(super) runtime: Arc<QuackRuntime>,
    server: CompanionServerHandle,
    pub(super) peer: HomePeerEndpoint,
}

impl Display {
    pub(super) fn pair(phone: &QuackMobileHandle, name: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let runtime = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
        let (server, peer) = phone.tokio_rt.block_on(async {
            let server = start_companion_server(
                runtime.clone(),
                CompanionConfig {
                    bind_addr: "127.0.0.1:0".into(),
                    friendly_name: name.into(),
                    mdns_hostname: "quack-test".into(),
                    state_dir: dir.path().join("companion"),
                    ui_dirty: None,
                },
            )
            .await
            .unwrap();
            let base_url = format!("http://{}", server.local_addr());
            let url = server.start_qr_pairing("127.0.0.1").qr_pair_url.unwrap();
            let code = url.split("pair=").nth(1).unwrap();
            let auth: Value = phone
                .http
                .post(format!("{base_url}/api/pair/claim"))
                .header("X-Quack-Client", "ios-native")
                .json(&json!({"device_name":"Phone","code":code}))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let peer = HomePeerEndpoint {
                unit_id: name.into(),
                friendly_name: name.into(),
                base_url,
                bearer_token: auth["token"].as_str().unwrap().into(),
                is_lan: true,
            };
            (server, peer)
        });
        Self {
            _dir: dir,
            runtime,
            server,
            peer,
        }
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        self.server.shutdown();
    }
}

fn new_phone(dir: &TempDir) -> QuackMobileHandle {
    QuackMobileHandle::new(
        MobileEngineConfig {
            data_dir: dir.path().to_string_lossy().into_owned(),
            friendly_name: Some("Phone".into()),
            unit_id: Some("phone".into()),
            ui_language: None,
            spoken_languages: None,
        },
        None,
        None,
        std::ptr::null_mut(),
    )
    .unwrap()
}

fn start(phone: &mut QuackMobileHandle, peers: &[&HomePeerEndpoint], claim_id: &str) -> Value {
    let options = CString::new(
        json!({
            "api_key": "offline-test", "trigger": "tap", "claim_id": claim_id, "peers": peers,
        })
        .to_string(),
    )
    .unwrap();
    unsafe {
        let raw = quack_mobile_start_voice_turn(phone, options.as_ptr());
        let result = serde_json::from_slice(CStr::from_ptr(raw).to_bytes()).unwrap();
        quack_mobile_string_free(raw);
        result
    }
}

#[test]
fn voice_claim_display_turn_declines_phone_start_before_audio_or_model_connect() {
    let dir = tempfile::tempdir().unwrap();
    let capture = super::tests::CaptureState::default();
    let mut phone = new_phone(&dir);
    phone.sink.event_cb = Some(super::tests::capture_event_cb);
    phone.sink.audio_cb = Some(super::tests::capture_audio_cb);
    phone.sink.user_data = &capture as *const _ as usize;
    let display = Display::pair(&phone, "Kitchen");
    display
        .runtime
        .ctx
        .wake_arbitration
        .set_phase(WakePhaseSnapshot::Listening);
    let result = start(
        &mut phone,
        &[&display.peer],
        "53a9d205-2a62-4ea7-89a8-49b27d0adf68",
    );
    assert_eq!(
        result,
        json!({"ok":true,"turn_id":null}),
        "a busy display must keep the phone idle"
    );
    assert!(capture.events.lock().unwrap().is_empty());
    assert_eq!(*capture.audio_samples.lock().unwrap(), 0);
    assert_eq!(phone.push_mic_pcm16(&[0; 320]), -1);
}

const TURN_A: &str = "af852ec5-0348-4fba-ab3a-7cdeb3bb3a01";
const TURN_B: &str = "dcf6fa13-f415-4fc3-b07c-ab22a1127a02";

pub(super) fn wait_for(check: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(4);
    while !check() {
        assert!(
            Instant::now() < until,
            "timed out waiting for ownership change"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn voice_claim_phone_turn_blocks_room_wake_and_stale_stop_cannot_release_successor() {
    let dir = tempfile::tempdir().unwrap();
    let mut phone = new_phone(&dir);
    let display = Display::pair(&phone, "Kitchen");
    let room = &display.runtime.ctx.wake_arbitration;
    let a = start(&mut phone, &[&display.peer], TURN_A)["turn_id"]
        .as_u64()
        .unwrap();
    assert!(
        room.try_begin_local().is_none(),
        "the display must remain silent after phone admission"
    );
    let b = start(&mut phone, &[&display.peer], TURN_B)["turn_id"]
        .as_u64()
        .unwrap();
    assert_ne!(a, b);
    unsafe {
        quack_mobile_stop_voice_turn(&mut phone, a);
    }
    assert_eq!(
        unsafe { quack_mobile_activate_voice_turn(&mut phone, a) },
        -1
    );
    assert!(
        room.try_begin_local().is_none(),
        "stale phone cleanup must not reopen the room"
    );
    unsafe {
        quack_mobile_stop_voice_turn(&mut phone, b);
    }
    wait_for(|| room.try_begin_local().is_some());
    assert_eq!(phone.push_mic_pcm16(&[0; 320]), -1);
}

#[test]
fn voice_claim_denial_on_one_display_releases_other_displays_and_ignores_remote_peers() {
    let dir = tempfile::tempdir().unwrap();
    let mut phone = new_phone(&dir);
    let kitchen = Display::pair(&phone, "Kitchen");
    let desk = Display::pair(&phone, "Desk");
    let room_turn = desk.runtime.ctx.wake_arbitration.try_begin_local().unwrap();
    assert_eq!(
        start(&mut phone, &[&kitchen.peer, &desk.peer], TURN_A)["turn_id"],
        Value::Null
    );
    assert!(
        kitchen
            .runtime
            .ctx
            .wake_arbitration
            .try_begin_local()
            .is_some(),
        "discard the provisional lease"
    );
    let mut remote = desk.peer.clone();
    remote.is_lan = false;
    let mut legacy = kitchen.peer.clone();
    legacy.base_url.push_str("/no-voice-service");
    let admitted = start(&mut phone, &[&remote, &legacy], TURN_B)["turn_id"]
        .as_u64()
        .unwrap();
    unsafe {
        quack_mobile_stop_voice_turn(&mut phone, admitted);
    }
    drop(room_turn);
}

#[test]
fn voice_claim_lost_before_activation_abandons_the_turn() {
    let dir = tempfile::tempdir().unwrap();
    let mut phone = new_phone(&dir);
    let display = Display::pair(&phone, "Kitchen");
    let admitted = start(&mut phone, &[&display.peer], TURN_A)["turn_id"]
        .as_u64()
        .unwrap();
    // A revoked/expired reservation cannot be reacquired by the background renew task.
    let release: Value = phone.tokio_rt.block_on(async {
        phone
            .http
            .post(format!("{}/api/voice/claim", display.peer.base_url))
            .bearer_auth(&display.peer.bearer_token)
            .json(&json!({"action":"release","turn_id":TURN_A}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    });
    assert_eq!(release["granted"], true);
    let _local = display
        .runtime
        .ctx
        .wake_arbitration
        .try_begin_local()
        .unwrap();
    wait_for(|| phone.push_mic_pcm16(&[0; 320]) == -1);
    assert_eq!(
        unsafe { quack_mobile_activate_voice_turn(&mut phone, admitted) },
        -1
    );
}

#[test]
fn voice_claim_phone_media_does_not_operate_paired_display() {
    let dir = tempfile::tempdir().unwrap();
    let phone = new_phone(&dir);
    let display = Display::pair(&phone, "Kitchen");
    phone.set_home_peer(Some(display.peer.clone())).unwrap();
    let media_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts = media_calls.clone();
    display
        .runtime
        .ctx
        .set_speaker_volume_handler(move |_, reply| {
            attempts.fetch_add(1, Ordering::Relaxed);
            let _ = reply.send(Ok(quack_agent::tools::SpeakerVolumeState {
                percent: 25,
                muted: false,
            }));
            Ok(())
        });
    for (tool, args) in [
        ("speaker.volume", json!({"action":"status"})),
        ("sounds.play", json!({"subject":"duck"})),
        ("sounds_play", json!({"subject":"duck"})),
        ("sounds", json!({"action":"play","subject":"duck"})),
        ("music.play", json!({"query":"music"})),
        ("youtube.play", json!({"query":"music"})),
        ("sounds.ambient", json!({"subject":"rain"})),
    ] {
        assert!(
            phone
                .invoke_tool(tool, args)
                .unwrap_err()
                .contains("unavailable on this device")
        );
    }
    assert_eq!(media_calls.load(Ordering::Relaxed), 0);
    assert!(display.runtime.ctx.sounds.active().is_none());
    let timer = phone
        .invoke_tool("timer.set", json!({"seconds":20,"label":"Tea"}))
        .unwrap();
    assert!(timer.get("timer").is_some() || timer.get("id").is_some());
}

#[test]
fn voice_claim_renews_past_the_initial_lease_then_releases_the_room() {
    let dir = tempfile::tempdir().unwrap();
    let phone = new_phone(&dir);
    let display = Display::pair(&phone, "Kitchen");
    let mut claims = DisplayClaims::new(
        phone.http.clone(),
        TURN_A.into(),
        vec![display.peer.clone()],
    )
    .unwrap();
    phone.tokio_rt.block_on(async {
        assert!(claims.acquire().await);
        tokio::select! {
            _ = claims.lost() => panic!("the paired room rejected a live renewal"),
            _ = tokio::time::sleep(VOICE_CLAIM_TTL + Duration::from_millis(250)) => {},
        }
        assert!(
            display
                .runtime
                .ctx
                .wake_arbitration
                .try_begin_local()
                .is_none()
        );
        claims.release().await;
    });
    assert!(
        display
            .runtime
            .ctx
            .wake_arbitration
            .try_begin_local()
            .is_some()
    );
}

#[test]
fn voice_claim_busy_or_invalid_reachable_service_cannot_grant_the_phone() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let mut phone = new_phone(&dir);
    for (status, body, should_admit) in [
        ("503 Service Unavailable", "busy", false),
        ("429 Too Many Requests", "busy", false),
        ("200 OK", "{}", false),
        ("404 Not Found", "missing", true),
        ("401 Unauthorized", "unpaired", true),
        ("403 Forbidden", "local display connection required", true),
    ] {
        let addr = phone.tokio_rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let mut buf = [0u8; 2048];
                    if socket.read(&mut buf).await.is_err() { continue; }
                    let reply = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = socket.write_all(reply.as_bytes()).await;
                }
            });
            addr
        });
        let peer = HomePeerEndpoint {
            base_url: format!("http://{addr}"),
            is_lan: true,
            unit_id: "test".into(),
            friendly_name: "Display".into(),
            bearer_token: String::new(),
        };
        let result = start(&mut phone, &[&peer], TURN_A);
        assert_eq!(result["turn_id"].is_u64(), should_admit, "{status}: {body}");
        phone.stop_voice_turn(0);
    }
}

#[test]
fn voice_claim_delayed_refusal_and_hung_reachable_display_deny_while_unreachable_fails_open() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let mut phone = new_phone(&dir);

    // 1. Reachable display that delays its refusal by 650 ms must still deny the phone.
    let delayed_addr = phone.tokio_rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                if socket.read(&mut buf).await.is_err() {
                    continue;
                }
                tokio::time::sleep(Duration::from_millis(650)).await;
                let body = r#"{"granted":false}"#;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        addr
    });
    let delayed_peer = HomePeerEndpoint {
        base_url: format!("http://{delayed_addr}"),
        is_lan: true,
        unit_id: "delayed".into(),
        friendly_name: "Kitchen".into(),
        bearer_token: String::new(),
    };
    let delayed_res = start(&mut phone, &[&delayed_peer], TURN_A);
    assert_eq!(
        delayed_res,
        json!({"ok": true, "turn_id": null}),
        "a 650 ms delayed refusal on a reachable LAN display must deny the phone"
    );

    // 2. Reachable display that accepts TCP and never responds must fail closed (deny).
    let hung_addr = phone.tokio_rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let _hold = socket;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                });
            }
        });
        addr
    });
    let hung_peer = HomePeerEndpoint {
        base_url: format!("http://{hung_addr}"),
        is_lan: true,
        unit_id: "hung".into(),
        friendly_name: "Kitchen".into(),
        bearer_token: String::new(),
    };
    let hung_res = start(&mut phone, &[&hung_peer], TURN_B);
    assert_eq!(
        hung_res,
        json!({"ok": true, "turn_id": null}),
        "a TCP-reachable display that hangs mid-response must not accidentally grant"
    );

    // 3. Unreachable (closed/off-LAN) display must fail open so standalone iOS voice works.
    let closed_addr = phone.tokio_rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap()
    });
    let closed_peer = HomePeerEndpoint {
        base_url: format!("http://{closed_addr}"),
        is_lan: true,
        unit_id: "offline".into(),
        friendly_name: "Kitchen".into(),
        bearer_token: String::new(),
    };
    let offline_res = start(&mut phone, &[&closed_peer], TURN_A);
    assert!(
        offline_res["turn_id"].is_u64(),
        "an unreachable display must fail open for off-LAN standalone use: {offline_res}"
    );
    phone.stop_voice_turn(0);
}
