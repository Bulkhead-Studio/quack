// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Live cross-repo E2E verification harness: `QuackRuntime` + `CompositeHomeAdapter` +
//! `KeelHomeAdapter` + pinned-TLS `GET /v1/events` SSE against a live `keel` daemon
//! (`examples/homelab-sim.toml` with `[[clients]] role = "display"` on `:7421`).
//!
//! Run with:
//! `KEEL_LIVE_URL=https://127.0.0.1:<port> KEEL_LIVE_TOKEN=<tok> KEEL_LIVE_TLS_PIN=<64hex> \`
//! `  cargo test --locked -p quack-agent --test keel_live_e2e -- --ignored --nocapture`

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use quack_agent::state::HomeAdapter;
use quack_agent::{
    CallerPrincipal, CompositeHomeAdapter, HomeProviderEntry, HomeProviderKind,
    KEEL_GUEST_MODE_ENTITY_ID, KeelHomeAdapter, KeelStreamEvent, QuackRuntime, QuackRuntimeConfig,
};
use serde_json::json;

#[test]
#[ignore = "requires live Keel daemon env vars (KEEL_LIVE_URL, KEEL_LIVE_TOKEN, KEEL_LIVE_TLS_PIN)"]
fn live_quack_keel_pinned_tls_rest_and_sse_e2e() {
    let url = std::env::var("KEEL_LIVE_URL").expect("KEEL_LIVE_URL");
    let token = std::env::var("KEEL_LIVE_TOKEN").expect("KEEL_LIVE_TOKEN");
    let pin = std::env::var("KEEL_LIVE_TLS_PIN").expect("KEEL_LIVE_TLS_PIN");

    // 1. Negative control: tampered SHA-256 leaf pin MUST fail TLS verification.
    let bad_pin = if pin.starts_with('0') {
        format!("1{}", &pin[1..])
    } else {
        format!("0{}", &pin[1..])
    };
    let bad_pin_adapter = KeelHomeAdapter::new(
        url.clone(),
        token.clone(),
        Some(bad_pin),
        Some(Duration::from_secs(5)),
        true,
    )
    .expect("construct bad-pin adapter");
    let pin_err = bad_pin_adapter
        .try_list_entities()
        .expect_err("wrong TLS pin must fail handshake");
    assert!(
        !pin_err.is_empty(),
        "expected non-empty TLS pin rejection error"
    );

    // 2. Negative control: invalid display token MUST fail with 401 unauthorized.
    let bad_tok_adapter = KeelHomeAdapter::new(
        url.clone(),
        "invalid-display-token-0000000000000000",
        Some(pin.clone()),
        Some(Duration::from_secs(5)),
        true,
    )
    .expect("construct bad-token adapter");
    let auth_err = bad_tok_adapter
        .try_list_entities()
        .expect_err("invalid token must fail 401");
    assert!(
        auth_err.contains("401"),
        "expected HTTP 401 on invalid token, got: {auth_err}"
    );

    // 3. Real pinned-TLS adapter wrapped in CompositeHomeAdapter + QuackRuntime.
    let keel = Arc::new(
        KeelHomeAdapter::new(
            url,
            token,
            Some(pin),
            Some(Duration::from_secs(5)),
            true,
        )
        .expect("construct pinned KeelHomeAdapter"),
    );
    let composite: Arc<dyn HomeAdapter> = Arc::new(CompositeHomeAdapter::new(vec![
        HomeProviderEntry {
            id: "live-keel".into(),
            kind: HomeProviderKind::Keel,
            priority: 20,
            adapter: Arc::clone(&keel) as Arc<dyn HomeAdapter>,
        },
    ]));

    let entities = composite
        .try_list_entities()
        .expect("live GET /v1/map?include=capabilities + /v1/presence");
    assert!(
        !entities.is_empty(),
        "expected live entities from homelab-sim Keel daemon"
    );
    let light = entities
        .iter()
        .find(|e| e.domain == "light" && e.attributes.get("controllable") != Some(&json!(false)))
        .or_else(|| entities.iter().find(|e| e.domain == "switch"))
        .expect("expected at least one controllable light or switch in live Keel map")
        .clone();
    let privileged = entities
        .iter()
        .find(|e| e.domain == "lock" || e.device_class == "garage")
        .cloned();

    // 4. Start live pinned-TLS SSE stream (`GET /v1/events`) BEFORE mutating state.
    let (sse_tx, sse_rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let sse_handle = keel
        .spawn_event_listener(
            Arc::new(move |ev| {
                let _ = sse_tx.send(ev);
            }),
            Arc::clone(&stop),
        )
        .expect("spawn live Keel SSE listener");
    // Give SSE handshake a brief moment to connect and subscribe.
    std::thread::sleep(Duration::from_millis(350));

    // 5. Run real QuackRuntime (`home.list` + `home.set`) against live Keel.
    let tmp = tempfile::tempdir().unwrap();
    let mut rt_cfg = QuackRuntimeConfig::new(tmp.path().to_path_buf());
    rt_cfg.home_adapter = Some(Arc::clone(&composite));
    let runtime = QuackRuntime::new(rt_cfg).expect("create QuackRuntime");
    let tokio_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let list_res = tokio_rt.block_on(runtime.invoke(CallerPrincipal::TouchUi, "home.list", json!({})));
    assert!(list_res.ok, "home.list failed: {}", list_res.output);

    let next_action = if light.state == "on" { "off" } else { "on" };
    let expected_state = next_action;
    let set_res = tokio_rt.block_on(runtime.invoke(
        CallerPrincipal::TouchUi,
        "home.set",
        json!({ "entity_id": light.entity_id, "action": next_action }),
    ));
    assert!(set_res.ok, "home.set on {} failed: {}", light.entity_id, set_res.output);
    assert_eq!(set_res.output["observed"]["state"], expected_state);

    // 6. Toggle Guest Mode through real QuackRuntime policy (`TouchUi` allowed, `FamilyVoice` denied).
    let voice_guest_res = tokio_rt.block_on(runtime.invoke(
        CallerPrincipal::FamilyVoice,
        "home.set",
        json!({ "entity_id": KEEL_GUEST_MODE_ENTITY_ID, "action": "on" }),
    ));
    assert!(
        !voice_guest_res.ok,
        "FamilyVoice must not mutate unallowlisted guest mode"
    );
    let touch_guest_res = tokio_rt.block_on(runtime.invoke(
        CallerPrincipal::TouchUi,
        "home.set",
        json!({
            "entity_id": KEEL_GUEST_MODE_ENTITY_ID,
            "action": "on",
            "ttl_minutes": 60,
            "note": "quack-live-e2e"
        }),
    ));
    assert!(
        touch_guest_res.ok,
        "TouchUi home.set on guest mode failed: {}",
        touch_guest_res.output
    );
    assert_eq!(touch_guest_res.output["observed"]["state"], "on");

    // 7. Privileged entity enforcement: both Quack policy and Keel 403 must block it.
    if let Some(priv_ent) = privileged {
        let voice_res = tokio_rt.block_on(runtime.invoke(
            CallerPrincipal::FamilyVoice,
            "home.set",
            json!({ "entity_id": priv_ent.entity_id, "action": "unlock" }),
        ));
        assert!(
            !voice_res.ok,
            "Quack FamilyVoice must block privileged entity {}",
            priv_ent.entity_id
        );
        let direct_err = keel
            .set_entity(&priv_ent.entity_id, "off", &json!({}))
            .expect_err("Keel display role must 403 privileged entity");
        assert!(
            direct_err.contains("policy") || direct_err.contains("403"),
            "expected Keel 403 policy_denied, got: {direct_err}"
        );
    }

    // 8. Verify live SSE delivered BOTH entity_changed and presence_changed!
    let mut saw_entity_sse = false;
    let mut saw_presence_sse = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !(saw_entity_sse && saw_presence_sse) {
        if let Ok(ev) = sse_rx.recv_timeout(Duration::from_millis(200)) {
            match ev {
                KeelStreamEvent::EntityUpdated(e)
                    if e.entity_id == light.entity_id && e.state == expected_state =>
                {
                    saw_entity_sse = true;
                }
                KeelStreamEvent::PresenceUpdated(ents)
                    if ents
                        .iter()
                        .any(|e| e.entity_id == KEEL_GUEST_MODE_ENTITY_ID && e.state == "on") =>
                {
                    saw_presence_sse = true;
                }
                _ => {}
            }
        }
    }
    stop.store(true, Ordering::Release);
    let _ = sse_handle.join();

    assert!(
        saw_entity_sse,
        "expected live SSE entity_changed for {} -> {}",
        light.entity_id, expected_state
    );
    assert!(
        saw_presence_sse,
        "expected live SSE presence_changed for guest_mode=on"
    );

    // 9. Optional scene activation check if a controllable scene exists in the live snapshot.
    if let Some(scene) = entities.iter().find(|e| {
        e.domain == "scene"
            && matches!(
                e.attributes.get("executability").and_then(|v| v.as_str()),
                Some("full" | "partial")
            )
    }) {
        let sc_res = tokio_rt.block_on(runtime.invoke(
            CallerPrincipal::TouchUi,
            "home.scene",
            json!({ "scene_id": scene.entity_id }),
        ));
        assert!(sc_res.ok, "home.scene {} failed: {}", scene.entity_id, sc_res.output);
    }
}
