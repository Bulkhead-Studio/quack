// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

#[tokio::test]
async fn home_tools_and_app_hidden_when_ha_unconfigured() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
    assert!(!rt.home_configured());
    let names: Vec<String> = rt
        .list_tools(CallerPrincipal::MaintainerCli)
        .into_iter()
        .map(|t| t.name().to_string())
        .collect();
    assert!(!names.iter().any(|n| n.starts_with("home.")));
    assert!(names.contains(&"sounds.play".to_string()));
    assert!(names.contains(&"timer.set".to_string()));

    let apps = rt
        .invoke(CallerPrincipal::TouchUi, "app.list", json!({}))
        .await;
    assert!(apps.ok);
    let list = apps.output["apps"].as_array().unwrap();
    assert!(!list.iter().any(|v| v.as_str() == Some("home")));

    let open_home = rt
        .invoke(CallerPrincipal::TouchUi, "app.open", json!({ "app": "home" }))
        .await;
    assert!(!open_home.ok);
}


#[tokio::test]
async fn home_tools_enforce_allowlist_never_and_confirm_gates() {
    let dir = tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.home_adapter = Some(Arc::new(MockHomeAdapter::sample_household()));
    cfg.safety.allowed_ha_entities = [
        "light.kitchen",
        "cover.living_room_shutter",
        "cover.garage",
        "lock.front_door",
        "alarm_control_panel.home",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let rt = QuackRuntime::new(cfg).unwrap();

    // Allowlisted light works.
    let r = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home.set",
            json!({ "entity_id": "light.kitchen", "action": "off" }),
        )
        .await;
    assert!(r.ok, "{:?}", r.output);
    assert_eq!(r.output["observed"]["state"], "off");

    // Non-allowlisted light is denied.
    let r = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home.set",
            json!({ "entity_id": "light.living_room", "action": "on" }),
        )
        .await;
    assert!(!r.ok);
    assert_eq!(r.output["code"], "quack.policy.entity_not_allowlisted");

    // Never-by-voice lock, alarm, and garage cover are denied even if listed in allowlist!
    for entity in ["lock.front_door", "alarm_control_panel.home", "cover.garage"] {
        let r = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "home.set",
                json!({ "entity_id": entity, "action": "open", "confirmed": true }),
            )
            .await;
        assert!(!r.ok, "expected denial for {entity}");
        assert_eq!(r.output["code"], "quack.policy.never_domain");
    }

    // Confirm-required shutter short-circuits without confirmed=true, then executes with confirmed=true.
    let r = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home.set",
            json!({ "entity_id": "cover.living_room_shutter", "action": "close" }),
        )
        .await;
    assert!(r.ok);
    assert_eq!(r.output["status"], "confirmation_required");

    let r = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home.set",
            json!({ "entity_id": "cover.living_room_shutter", "action": "close", "confirmed": true }),
        )
        .await;
    assert!(r.ok);
    assert_eq!(r.output["observed"]["state"], "closed");

    // FamilyVoice cannot call agent.turn or device.diagnostics.
    let denied = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "agent.turn",
            json!({ "text": "hello" }),
        )
        .await;
    assert!(!denied.ok);
    assert_eq!(denied.output["code"], "quack.policy.principal_denied");
}


#[tokio::test]
async fn empty_allowlist_exposes_safe_home_entities_and_tools_but_blocks_locks() {
    use crate::voice::{granular_voice_tool_definitions, voice_tool_definitions};
    let dir = tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.home_adapter = Some(Arc::new(MockHomeAdapter::sample_household()));
    assert!(cfg.safety.allowed_ha_entities.is_empty());
    let rt = QuackRuntime::new(cfg).unwrap();

    // Slim Voice Facade exposes home_control even with no allowlist, while the
    // granular surface retains all four home_* declarations for A/B comparison.
    let facade_names: Vec<String> = voice_tool_definitions(&rt)
        .into_iter()
        .map(|d| d.name)
        .collect();
    assert!(
        facade_names.contains(&"home_control".to_string()),
        "missing home_control in voice facade: {facade_names:?}"
    );
    let granular_names: Vec<String> = granular_voice_tool_definitions(&rt)
        .into_iter()
        .map(|d| d.name)
        .collect();
    for required in ["home_set", "home_scene", "home_list", "home_get"] {
        assert!(
            granular_names.contains(&required.to_string()),
            "missing {required}: {granular_names:?}"
        );
    }

    // Prompt lists the safe household entities, never locks/alarms/covers/valves.
    let prompt = rt.prompt_preview(None);
    for shown in ["light.kitchen", "light.living_room", "scene.movie_night"] {
        assert!(prompt.contains(shown), "prompt missing {shown}:\n{prompt}");
    }
    for hidden in [
        "lock.front_door",
        "alarm_control_panel.home",
        "cover.garage",
        "cover.living_room_shutter",
        "valve.garden_water",
    ] {
        assert!(!prompt.contains(hidden), "prompt must not offer {hidden}:\n{prompt}");
    }

    // home_list (wire name) mirrors the prompt.
    let list = rt
        .invoke(CallerPrincipal::FamilyVoice, "home_list", json!({}))
        .await;
    assert!(list.ok, "{:?}", list.output);
    let ids: Vec<&str> = list.output["entities"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["entity_id"].as_str())
        .collect();
    assert!(ids.contains(&"light.kitchen") && ids.contains(&"scene.movie_night"));
    assert!(!ids.iter().any(|id| id.starts_with("lock.") || id.starts_with("cover.")));

    // Voice can control a light and a scene with no allowlist configured.
    let set = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home_set",
            json!({ "entity_id": "light.living_room", "action": "on" }),
        )
        .await;
    assert!(set.ok, "{:?}", set.output);
    assert_eq!(set.output["observed"]["state"], "on");
    // The cached prompt reflects the observed state right away.
    assert!(rt.prompt_preview(None).contains("light.living_room (Living Room Light: on)"));
    assert!(rt.prompt_preview_cached(None).contains("light.living_room (Living Room Light: on)"));

    let scene = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home_scene",
            json!({ "scene_id": "scene.movie_night" }),
        )
        .await;
    assert!(scene.ok, "{:?}", scene.output);

    // Locks, alarms and garage covers stay never-by-voice, even "confirmed".
    for entity in ["lock.front_door", "alarm_control_panel.home", "cover.garage"] {
        let r = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "home_set",
                json!({ "entity_id": entity, "action": "open", "confirmed": true }),
            )
            .await;
        assert!(!r.ok, "expected denial for {entity}");
        assert_eq!(r.output["code"], "quack.policy.never_domain", "{entity}");
    }
    // Shutters/valves need an explicit allowlist (then confirm-gated).
    let r = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home_set",
            json!({ "entity_id": "cover.living_room_shutter", "action": "close", "confirmed": true }),
        )
        .await;
    assert!(!r.ok);
    assert_eq!(r.output["code"], "quack.policy.entity_not_allowlisted");
}


/// Home adapter with a relay switch whose only hint is its friendly name, and an optional
/// slow listing (simulates Home Assistant being offline / timing out).
struct RelayHomeAdapter {
    list_delay: std::time::Duration,
}


impl HomeAdapter for RelayHomeAdapter {
    fn list_entities(&self) -> Vec<HomeEntity> {
        std::thread::sleep(self.list_delay);
        self.get_entity("switch.relay_1").into_iter().collect()
    }
    fn get_entity(&self, entity_id: &str) -> Option<HomeEntity> {
        (entity_id == "switch.relay_1").then(|| HomeEntity {
            entity_id: "switch.relay_1".into(),
            domain: "switch".into(),
            friendly_name: "Garage Door Opener".into(),
            device_class: String::new(),
            state: "off".into(),
            attributes: json!({}),
        })
    }
    fn set_entity(&self, _: &str, _: &str, _: &Value) -> Result<HomeEntity, String> {
        panic!("a never-by-voice relay must not be mutated");
    }
    fn activate_scene(&self, _: &str) -> Result<HomeEntity, String> {
        Err("no scenes".into())
    }
}


#[tokio::test]
async fn runtime_startup_never_blocks_on_home_assistant_and_gates_use_live_metadata() {
    let dir = tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.home_adapter = Some(Arc::new(RelayHomeAdapter {
        list_delay: std::time::Duration::from_secs(3),
    }));
    let started = Instant::now();
    let rt = QuackRuntime::new(cfg).unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_millis(1500),
        "QuackRuntime::new blocked on Home Assistant for {:?}",
        started.elapsed()
    );

    // The relay's metadata is not warmed yet (listing still sleeping), but the tool fetches
    // it on demand: "Garage Door Opener" is never-by-voice.
    let r = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home_set",
            json!({ "entity_id": "switch.relay_1", "action": "on", "confirmed": true }),
        )
        .await;
    assert!(!r.ok, "{:?}", r.output);
    assert_eq!(r.output["code"], "quack.policy.never_domain");
}


#[tokio::test]
async fn home_set_reports_pending_confirmation_until_observed() {
    let dir = tempdir().unwrap();
    let mock = Arc::new(MockHomeAdapter::sample_household());
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.home_adapter = Some(mock.clone());
    let rt = QuackRuntime::new(cfg).unwrap();
    let marker = crate::home_ha::PENDING_ASYNC_CONFIRM_ATTR;
    for (pending, status) in [(true, "pending_confirmation"), (false, "applied")] {
        let mut lamp = mock.get_entity("light.kitchen").unwrap();
        lamp.attributes[marker] = json!(pending);
        mock.upsert_entity(lamp);
        let result = rt.invoke(CallerPrincipal::TouchUi, "home.set",
            json!({"entity_id": "light.kitchen", "action": "on"})).await;
        assert!(result.ok, "{:?}", result.output);
        assert_eq!(result.output["status"], status);
        assert_eq!(result.output["pending_confirmation"], pending);
        assert_eq!(result.output["observed"]["entity_id"], "light.kitchen");
        assert!(result.output["observed"]["attributes"].get(marker).is_none());
        for (language, waiting, applied) in [
            ("en", "Waiting for the device to confirm.", "Done."),
            ("he", "עדיין מחכה לאישור מהמכשיר.", "בוצע."),
            ("ru", "Жду подтверждения от устройства.", "Готово."),
        ] {
            assert_eq!(
                summarize_tool_reply("home.set", &result, language),
                if pending { waiting } else { applied }
            );
        }
    }
}


#[test]
fn home_readback_keeps_room_and_discards_old_state_attributes() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
    let mut entity = HomeEntity {
        entity_id: "light.kitchen".into(),
        domain: "light".into(),
        friendly_name: "Kitchen Light".into(),
        device_class: String::new(),
        state: "on".into(),
        attributes: json!({"area_name": "Kitchen", "brightness": 180}),
    };
    let version = rt.ctx.home_projection_version().1;
    rt.ctx.record_home_entities(std::slice::from_ref(&entity), version);
    entity.state = "off".into();
    entity.attributes = json!({});
    rt.ctx.update_cached_home_entity(&entity);
    let cached = rt.ctx.cached_home_entities();
    assert_eq!(cached[0].state, "off");
    assert_eq!(cached[0].attributes, json!({"area_name": "Kitchen"}));
    let stale_list = rt.ctx.record_home_entities(
        &[HomeEntity {
            state: "on".into(),
            attributes: json!({"area_name": "Kitchen", "brightness": 180}),
            ..entity
        }],
        version,
    );
    assert_eq!(stale_list[0].state, "off");
    assert_eq!(rt.ctx.cached_home_entities()[0].state, "off");
}


#[test]
fn home_metadata_refreshes_stale_entries_while_preserving_operator_seed() {
    let dir = tempdir().unwrap();
    let mut rt_cfg = QuackRuntimeConfig::new(dir.path());
    rt_cfg.safety.ha_entity_metadata.insert(
        "switch.operator_pinned".into(),
        (String::new(), "Garage Door Relay".into()),
    );
    let rt = QuackRuntime::new(rt_cfg).unwrap();
    let version = rt.ctx.home_projection_version().1;

    // First listing: dynamic switch starts with benign name; operator-seeded switch claims benign name.
    rt.ctx.record_home_entities(
        &[
            HomeEntity {
                entity_id: "switch.dynamic".into(),
                domain: "switch".into(),
                friendly_name: "Hall Relay".into(),
                device_class: String::new(),
                state: "off".into(),
                attributes: json!({}),
            },
            HomeEntity {
                entity_id: "switch.operator_pinned".into(),
                domain: "switch".into(),
                friendly_name: "Hall Lamp".into(),
                device_class: String::new(),
                state: "off".into(),
                attributes: json!({}),
            },
        ],
        version,
    );
    assert_eq!(
        rt.ctx.safety.lock().unwrap().entity_gate_cached("switch.dynamic"),
        Gate::Allow
    );
    assert_eq!(
        rt.ctx
            .safety
            .lock()
            .unwrap()
            .entity_gate_cached("switch.operator_pinned"),
        Gate::Never,
        "operator-seeded safety metadata must never be overwritten by provider listings"
    );

    // Second listing: dynamic switch's owner/name changes to Garage Door -> gate MUST update to Gate::Never.
    rt.ctx.record_home_entities(
        &[HomeEntity {
            entity_id: "switch.dynamic".into(),
            domain: "switch".into(),
            friendly_name: "Garage Door".into(),
            device_class: String::new(),
            state: "off".into(),
            attributes: json!({}),
        }],
        version,
    );
    assert_eq!(
        rt.ctx.safety.lock().unwrap().entity_gate_cached("switch.dynamic"),
        Gate::Never,
        "stale non-operator safety metadata must be overwritten when refreshed"
    );
}


#[tokio::test]
async fn home_set_supports_climate_light_fan_and_cover_control_sheets() {
    let dir = tempdir().unwrap();
    let mock = Arc::new(MockHomeAdapter::sample_household());
    mock.upsert_entity(HomeEntity {
        entity_id: "climate.living_room".into(),
        domain: "climate".into(),
        friendly_name: "Living Room AC".into(),
        device_class: String::new(),
        state: "cool".into(),
        attributes: json!({
            "temperature": 22.0,
            "min_temp": 16.0,
            "max_temp": 30.0,
            "hvac_modes": ["off", "cool", "heat", "auto", "dry", "fan_only"],
            "fan_mode": "auto",
            "fan_modes": ["auto", "low", "medium", "high"],
            "swing_mode": "off",
            "swing_modes": ["off", "vertical", "horizontal"]
        }),
    });
    mock.upsert_entity(HomeEntity {
        entity_id: "fan.bedroom".into(),
        domain: "fan".into(),
        friendly_name: "Bedroom Fan".into(),
        device_class: String::new(),
        state: "off".into(),
        attributes: json!({
            "percentage": 0,
            "percentage_step": 25
        }),
    });

    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.home_adapter = Some(mock);
    cfg.safety.allowed_ha_entities = [
        "climate.living_room",
        "light.kitchen",
        "fan.bedroom",
        "cover.living_room_shutter",
        "cover.garage",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let rt = QuackRuntime::new(cfg).unwrap();

    // Climate: set_hvac_mode, set_temperature (rounded/clamped), set_fan_mode, set_swing_mode, off.
    let r = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home.set",
            json!({ "entity_id": "climate.living_room", "action": "set_hvac_mode", "hvac_mode": "heat" }),
        )
        .await;
    assert!(r.ok, "{:?}", r.output);
    assert_eq!(r.output["observed"]["state"], "heat");

    let r = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home.set",
            json!({ "entity_id": "climate.living_room", "action": "set_temperature", "temperature": 23.4 }),
        )
        .await;
    assert!(r.ok, "{:?}", r.output);
    assert_eq!(r.output["observed"]["attributes"]["temperature"], 23.5);

    let r = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home.set",
            json!({ "entity_id": "climate.living_room", "action": "set_fan_mode", "fan_mode": "high" }),
        )
        .await;
    assert!(r.ok, "{:?}", r.output);
    assert_eq!(r.output["observed"]["attributes"]["fan_mode"], "high");

    let r = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home.set",
            json!({ "entity_id": "climate.living_room", "action": "set_swing_mode", "swing_mode": "vertical" }),
        )
        .await;
    assert!(r.ok, "{:?}", r.output);
    assert_eq!(r.output["observed"]["attributes"]["swing_mode"], "vertical");

    let r = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "home.set",
            json!({ "entity_id": "climate.living_room", "action": "off" }),
        )
        .await;
    assert!(r.ok, "{:?}", r.output);
    assert_eq!(r.output["observed"]["state"], "off");

    // Light: color_temp_kelvin and rgb_color (and kelvin takes precedence over rgb_color).
    let r = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home.set",
            json!({ "entity_id": "light.kitchen", "action": "on", "brightness_pct": 85, "color_temp_kelvin": 2700 }),
        )
        .await;
    assert!(r.ok, "{:?}", r.output);
    assert_eq!(r.output["observed"]["attributes"]["brightness_pct"], 85);
    assert_eq!(r.output["observed"]["attributes"]["color_temp_kelvin"], 2700);

    let r = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home.set",
            json!({ "entity_id": "light.kitchen", "action": "on", "rgb_color": [255, 120, 40] }),
        )
        .await;
    assert!(r.ok, "{:?}", r.output);
    assert_eq!(r.output["observed"]["attributes"]["rgb_color"], json!([255, 120, 40]));
    assert!(r.output["observed"]["attributes"].get("color_temp_kelvin").is_none());

    // Fan: set_percentage.
    let r = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home.set",
            json!({ "entity_id": "fan.bedroom", "action": "set_percentage", "percentage": 75 }),
        )
        .await;
    assert!(r.ok, "{:?}", r.output);
    assert_eq!(r.output["observed"]["state"], "on");
    assert_eq!(r.output["observed"]["attributes"]["percentage"], 75);

    // Cover: set_position respects confirm gate on shutter and never gate on garage door.
    let r = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home.set",
            json!({ "entity_id": "cover.living_room_shutter", "action": "set_position", "position": 40 }),
        )
        .await;
    assert!(r.ok, "{:?}", r.output);
    assert_eq!(r.output["status"], "confirmation_required");

    let r = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home.set",
            json!({ "entity_id": "cover.living_room_shutter", "action": "set_position", "position": 40, "confirmed": true }),
        )
        .await;
    assert!(r.ok, "{:?}", r.output);
    assert_eq!(r.output["observed"]["state"], "open");
    assert_eq!(r.output["observed"]["attributes"]["current_position"], 40);

    let garage = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "home.set",
            json!({ "entity_id": "cover.garage", "action": "set_position", "position": 50, "confirmed": true }),
        )
        .await;
    assert!(!garage.ok, "garage door must remain never-by-voice for set_position");
    assert_eq!(garage.output["code"], "quack.policy.never_domain");
}


#[test]
fn home_entities_cached_backs_off_after_failed_refresh_and_resets_on_expiry_or_replace() {
    use std::sync::atomic::AtomicUsize;

    struct FlakyHomeAdapter {
        calls: Arc<AtomicUsize>,
        fail: Arc<AtomicBool>,
    }

    impl HomeAdapter for FlakyHomeAdapter {
        fn list_entities(&self) -> Vec<HomeEntity> {
            self.try_list_entities().unwrap_or_default()
        }

        fn try_list_entities(&self) -> Result<Vec<HomeEntity>, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail.load(Ordering::SeqCst) {
                Err("HA /api/states read body (timeout): timed out".into())
            } else {
                Ok(vec![HomeEntity {
                    entity_id: "light.office".into(),
                    domain: "light".into(),
                    friendly_name: "Office".into(),
                    device_class: "light".into(),
                    state: "on".into(),
                    attributes: json!({}),
                }])
            }
        }

        fn get_entity(&self, _entity_id: &str) -> Option<HomeEntity> {
            None
        }

        fn set_entity(
            &self,
            _entity_id: &str,
            _action: &str,
            _params: &Value,
        ) -> Result<HomeEntity, String> {
            Err("unused".into())
        }

        fn activate_scene(&self, _scene_id: &str) -> Result<HomeEntity, String> {
            Err("unused".into())
        }
    }

    let dir = tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let fail = Arc::new(AtomicBool::new(false));
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.home_adapter = Some(Arc::new(FlakyHomeAdapter {
        calls: Arc::clone(&calls),
        fail: Arc::clone(&fail),
    }));
    let rt = QuackRuntime::new(cfg).unwrap();

    // Initial fetch succeeds and populates cache.
    let initial = rt.ctx.home_entities_cached(Duration::ZERO);
    assert_eq!(initial.len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!rt.ctx.home_refresh_failed());
    assert!(!rt.ctx.home_refresh_backoff_active());

    // Subsequent failure records backoff and preserves stale cached snapshot.
    fail.store(true, Ordering::SeqCst);
    let after_fail = rt.ctx.home_entities_cached(Duration::ZERO);
    assert_eq!(after_fail.len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(rt.ctx.home_refresh_failed());
    assert!(rt.ctx.home_refresh_backoff_active());

    // Immediate poll ticks within the 30 s cooldown must NOT hammer the failing adapter.
    let throttled = rt.ctx.home_entities_cached(Duration::ZERO);
    assert_eq!(throttled.len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // Once backoff expires, the next call retries and clears failure state on recovery.
    fail.store(false, Ordering::SeqCst);
    rt.ctx.home_cache.lock().unwrap().last_failed_at =
        Some(Instant::now() - HOME_REFRESH_FAILURE_BACKOFF - Duration::from_secs(1));
    let recovered = rt.ctx.home_entities_cached(Duration::ZERO);
    assert_eq!(recovered.len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(!rt.ctx.home_refresh_failed());
    assert!(!rt.ctx.home_refresh_backoff_active());

    // Replacing the adapter clears any active failure backoff immediately.
    fail.store(true, Ordering::SeqCst);
    let _ = rt.ctx.home_entities_cached(Duration::ZERO);
    assert!(rt.ctx.home_refresh_backoff_active());
    let calls_before_replace = calls.load(Ordering::SeqCst);
    fail.store(false, Ordering::SeqCst);
    rt.ctx.replace_home(Arc::new(FlakyHomeAdapter {
        calls: Arc::clone(&calls),
        fail: Arc::clone(&fail),
    }));
    assert!(!rt.ctx.home_refresh_backoff_active());
    let replaced = rt.ctx.home_entities_cached(Duration::ZERO);
    assert_eq!(replaced.len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), calls_before_replace + 1);
}
