// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

#[tokio::test]
async fn screensaver_tools_settings_and_redaction_work() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.screensaver_demo_fixtures = true;
    let rt = QuackRuntime::new(cfg).unwrap();

    // Demo fixtures seed 2 albums (8 photos total).
    let status = rt
        .invoke(CallerPrincipal::TouchUi, "screensaver.status", json!({}))
        .await;
    assert!(status.ok, "{:?}", status.output);
    assert_eq!(status.output["photo_count"], 8);
    assert_eq!(status.output["albums"].as_array().unwrap().len(), 2);

    // Settings patch clamps slide_seconds (5..=300) and validates style/album_mix.
    let patched = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "settings.patch",
            json!({
                "screensaver_enabled": true,
                "screensaver_idle_seconds": 9999,
                "screensaver_slide_seconds": 1,
                "screensaver_style": "diptych",
                "screensaver_album_mix": "shuffle",
                "screensaver_show_clock": false,
                "screensaver_show_caption": false,
                "screensaver_on_this_day": false
            }),
        )
        .await;
    assert!(patched.ok, "{:?}", patched.output);
    let s = rt.ctx.settings.get();
    assert!(s.screensaver_enabled);
    assert_eq!(s.screensaver_idle_seconds, 3600);
    assert_eq!(s.screensaver_slide_seconds, 5);
    assert_eq!(s.screensaver_style, "diptych");
    assert_eq!(s.screensaver_album_mix, "shuffle");
    assert!(!s.screensaver_show_clock);
    assert!(!s.screensaver_show_caption);
    assert!(!s.screensaver_on_this_day);

    let reenabled_otd = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "settings.patch",
            json!({ "screensaver_on_this_day": true }),
        )
        .await;
    assert!(reenabled_otd.ok, "{:?}", reenabled_otd.output);
    assert!(rt.ctx.settings.get().screensaver_on_this_day);

    let bad_style = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "settings.patch",
            json!({ "screensaver_style": "invalid_mode" }),
        )
        .await;
    assert!(!bad_style.ok);

    // Start, live-switch to single ("classic"), next, prev, pause, hide_current.
    let started = rt
        .invoke(CallerPrincipal::FamilyVoice, "screensaver_start", json!({}))
        .await;
    assert!(started.ok, "{:?}", started.output);
    assert!(started.output["slide"]["primary"]["guid"].is_string());

    let switched_single = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "settings.patch",
            json!({ "screensaver_style": "classic" }),
        )
        .await;
    assert!(switched_single.ok, "{:?}", switched_single.output);
    let status_after = rt.ctx.screensaver.status_json(&rt.ctx.settings.get());
    assert_eq!(status_after["style"], "classic");
    assert_eq!(
        status_after["current_slide"]["layout"], "single",
        "switching screensaver_style to classic while active must immediately transition current slide to single"
    );
    assert!(status_after["current_slide"]["secondary"].is_null());

    let next = rt
        .invoke(CallerPrincipal::TouchUi, "screensaver.next", json!({}))
        .await;
    assert!(next.ok, "{:?}", next.output);
    let prev = rt
        .invoke(CallerPrincipal::TouchUi, "screensaver.prev", json!({}))
        .await;
    assert!(prev.ok, "{:?}", prev.output);
    let paused = rt
        .invoke(CallerPrincipal::TouchUi, "screensaver.pause", json!({ "paused": true }))
        .await;
    assert!(paused.ok, "{:?}", paused.output);
    assert_eq!(paused.output["paused"], true);

    let hidden = rt
        .invoke(CallerPrincipal::TouchUi, "screensaver.hide_current", json!({}))
        .await;
    assert!(hidden.ok, "{:?}", hidden.output);
    assert!(hidden.output["hidden_guid"].is_string());

    // Add iCloud album and verify token never appears in add_album, status, or device.status.
    let secret_tok = "B0N59UlCqEPDuj";
    let added = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "screensaver.add_album",
            json!({
                "label": "Family Trip",
                "url_or_token": format!("https://www.icloud.com/sharedalbum/#{secret_tok}")
            }),
        )
        .await;
    assert!(added.ok, "{:?}", added.output);
    assert!(!added.output.to_string().contains(secret_tok));
    let added_id = added.output["album"]["id"].as_str().unwrap().to_string();

    let status2 = rt
        .invoke(CallerPrincipal::TouchUi, "screensaver.status", json!({}))
        .await;
    assert!(status2.ok);
    assert!(!status2.output.to_string().contains(secret_tok));

    let dev_status = rt
        .invoke(CallerPrincipal::TouchUi, "device.status", json!({}))
        .await;
    assert!(dev_status.ok);
    assert_eq!(dev_status.output["screensaver"]["enabled"], true);
    assert!(!dev_status.output.to_string().contains(secret_tok));

    let removed = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "screensaver.remove_album",
            json!({ "album_id": added_id }),
        )
        .await;
    assert!(removed.ok);
    assert_eq!(removed.output["removed"], true);

    // Add Google Photos Shared Album via auto-detection and verify share_url is never exposed.
    let gp_secret_key = "GpSecretKey98765";
    let gp_added = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "screensaver.add_album",
            json!({
                "label": "Google Trip",
                "url_or_token": format!("https://photos.app.goo.gl/{gp_secret_key}")
            }),
        )
        .await;
    assert!(gp_added.ok, "{:?}", gp_added.output);
    assert_eq!(gp_added.output["album"]["kind"], "google_photos_shared_album");
    assert!(!gp_added.output.to_string().contains(gp_secret_key));
    let gp_id = gp_added.output["album"]["id"].as_str().unwrap().to_string();

    let status3 = rt
        .invoke(CallerPrincipal::TouchUi, "screensaver.status", json!({}))
        .await;
    assert!(status3.ok);
    assert!(!status3.output.to_string().contains(gp_secret_key));
    assert_eq!(status3.output["on_this_day_priority"], true);

    let gp_removed = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "screensaver.remove_album",
            json!({ "album_id": gp_id }),
        )
        .await;
    assert!(gp_removed.ok);
    assert_eq!(gp_removed.output["removed"], true);
}


#[tokio::test]
async fn app_open_photos_and_consolidated_photos_voice_tool_work() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.screensaver_demo_fixtures = true;
    let rt = QuackRuntime::new(cfg).unwrap();

    // "photos" is in available_apps and app.open("photos") triggers screensaver.
    let apps = rt.invoke(CallerPrincipal::TouchUi, "app.list", json!({})).await;
    assert!(apps.ok);
    assert!(
        apps.output["apps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some("photos"))
    );

    let opened = rt
        .invoke(CallerPrincipal::TouchUi, "app.open", json!({ "app": "photos" }))
        .await;
    assert!(opened.ok, "{:?}", opened.output);
    assert_eq!(opened.output["ok"], true);
    assert_eq!(opened.output["app"], "photos");
    assert_eq!(opened.output["screensaver_started"], true);

    // Prompt preview includes concise Photos summary line and photos rule.
    let prompt = rt.prompt_preview(None);
    assert!(prompt.contains("- Photos: active ("), "prompt missing Photos summary: {prompt}");
    assert!(prompt.contains("`photos`"), "prompt missing photos rule: {prompt}");

    // TouchUi still receives granular screensaver.* tools including new ones.
    let touch_tools: Vec<String> = rt
        .list_tools(CallerPrincipal::TouchUi)
        .into_iter()
        .map(|t| t.name().to_string())
        .collect();
    for required in [
        "screensaver.hide_current",
        "screensaver.unhide_last",
        "screensaver.restore_hidden",
        "screensaver.hide_person",
        "screensaver.unhide_person",
    ] {
        assert!(touch_tools.contains(&required.to_string()), "missing {required}");
    }

    // FamilyVoice uses consolidated `photos` tool with fuzzy album matching and hide/undo/restore.
    let started = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "photos",
            json!({ "action": "start", "album": "land" }),
        )
        .await;
    assert!(started.ok, "{:?}", started.output);
    assert_eq!(started.output["matched_album"], "Landscapes");
    assert_eq!(started.output["slide"]["primary"]["album_id"], "demo-landscapes");

    let hidden = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "photos",
            json!({ "action": "hide", "slot": "left" }),
        )
        .await;
    assert!(hidden.ok, "{:?}", hidden.output);
    assert_eq!(hidden.output["hidden_count"], 1);

    let undone = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "photos",
            json!({ "action": "unhide_last" }),
        )
        .await;
    assert!(undone.ok, "{:?}", undone.output);
    assert_eq!(undone.output["hidden_count"], 0);

    let styled = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "photos",
            json!({ "action": "set_style", "style": "diptych" }),
        )
        .await;
    assert!(styled.ok, "{:?}", styled.output);
    assert_eq!(styled.output["style"], "diptych");

    let otd = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "photos",
            json!({ "action": "on_this_day", "enabled": false }),
        )
        .await;
    assert!(otd.ok, "{:?}", otd.output);
    assert_eq!(otd.output["enabled"], false);

    let stopped = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "photos",
            json!({ "action": "stop" }),
        )
        .await;
    assert!(stopped.ok, "{:?}", stopped.output);
    assert_eq!(stopped.output["stopped"], true);
}


#[tokio::test]
async fn family_and_link_tools_principals_and_status_projection_work() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.unit_name = Some("Kitchen".into());
    let rt = QuackRuntime::new(cfg).unwrap();

    // FamilyVoice sees consolidated `family` tool, not granular `family.*` or `link.*`.
    let voice_tools: Vec<String> = rt
        .list_tools(CallerPrincipal::FamilyVoice)
        .into_iter()
        .map(|t| t.name().to_string())
        .collect();
    assert!(voice_tools.contains(&"family".to_string()));
    assert!(!voice_tools.iter().any(|n| n.starts_with("family.") || n.starts_with("link.")));

    // TouchUi sees granular `family.*` and `link.*`.
    let touch_tools: Vec<String> = rt
        .list_tools(CallerPrincipal::TouchUi)
        .into_iter()
        .map(|t| t.name().to_string())
        .collect();
    for expected in [
        "family.events_list",
        "family.event_add",
        "family.event_remove",
        "family.notes_list",
        "family.note_dismiss",
        "family.note_send",
        "link.list",
        "link.create_invite",
        "link.join",
        "link.update",
        "link.sync",
        "link.unlink",
        "link.set_shared_albums",
    ] {
        assert!(touch_tools.contains(&expected.to_string()), "missing {expected}");
    }

    // FamilyPeer cannot list or invoke tools directly.
    assert!(rt.list_tools(CallerPrincipal::FamilyPeer).is_empty());
    let blocked = rt
        .invoke(CallerPrincipal::FamilyPeer, "device.status", json!({}))
        .await;
    assert!(!blocked.ok);
    assert_eq!(blocked.output["code"], "quack.policy.principal_denied");

    // Add today's birthday via family.event_add -> visible in family.events_list & device.status.
    let today = Local::now().date_naive();
    let added = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "family.event_add",
            json!({
                "title": "Alex's Birthday",
                "kind": "birthday",
                "month": today.month(),
                "day": today.day(),
                "year": today.year() - 30,
                "person": "Alex",
                "share_with_linked": true
            }),
        )
        .await;
    assert!(added.ok, "{:?}", added.output);

    let listed = rt
        .invoke(CallerPrincipal::TouchUi, "family.events_list", json!({}))
        .await;
    assert!(listed.ok, "{:?}", listed.output);
    assert_eq!(listed.output["events"].as_array().unwrap().len(), 1);
    assert_eq!(listed.output["upcoming"][0]["is_today"], true);

    let status = rt
        .invoke(CallerPrincipal::TouchUi, "device.status", json!({}))
        .await;
    assert!(status.ok, "{:?}", status.output);
    assert_eq!(status.output["linked_units_count"], 0);
    assert_eq!(status.output["family_glance"]["kind"], "celebration");
    assert_eq!(status.output["family_glance"]["when_label"], "Today");

    // Prompt preview includes concise Family summary and `family` voice rule.
    let prompt = rt.prompt_preview(None);
    assert!(prompt.contains("- Family: linked_units=0"));
    assert!(prompt.contains("`family`"));

    // Consolidated voice `family` tool works for today & status.
    let voice_today = rt
        .invoke(CallerPrincipal::FamilyVoice, "family", json!({ "action": "today" }))
        .await;
    assert!(voice_today.ok, "{:?}", voice_today.output);
    assert_eq!(voice_today.output["events"].as_array().unwrap().len(), 1);

    let voice_status = rt
        .invoke(CallerPrincipal::FamilyVoice, "family", json!({ "action": "status" }))
        .await;
    assert!(voice_status.ok, "{:?}", voice_status.output);
    assert_eq!(voice_status.output["unit_name"], "Kitchen");
}


#[tokio::test]
async fn image_provider_is_local_to_the_display_typed_and_independent_of_voice() {
    use crate::cloud_media::ImageProviderChoice;
    let dir = tempfile::tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
    let original = rt.ctx.settings.get();
    assert_eq!(original.image_provider, ImageProviderChoice::Auto);
    for invalid in ["openai_codex", "xai_grok", "unrecognized"] {
        let rejected = rt
            .invoke(
                CallerPrincipal::MaintainerCli,
                "settings.patch",
                json!({"image_provider":invalid}),
            )
            .await;
        assert!(!rejected.ok);
    }
    for principal in [CallerPrincipal::FamilyVoice, CallerPrincipal::FamilyPeer] {
        let rejected = rt
            .invoke(principal, "settings.patch", json!({"image_provider":"xai"}))
            .await;
        assert!(!rejected.ok);
    }
    for pin in ["gemini", "openai", "auto", "xai"] {
        let res = rt
            .invoke(
                CallerPrincipal::MaintainerCli,
                "settings.patch",
                json!({"image_provider":pin}),
            )
            .await;
        assert!(res.ok, "route {pin}");
        let settings = rt.ctx.settings.get();
        assert_eq!(json!(settings.image_provider), pin);
        assert_eq!(original.voice_provider, settings.voice_provider);
        assert_eq!(
            original.voice_provider_explicit,
            settings.voice_provider_explicit
        );
        assert_eq!(original.home_overrides, settings.home_overrides);
    }
    assert!(
        rt.invoke(CallerPrincipal::FamilyVoice, "settings.undo", json!({}))
            .await
            .ok
    );
    assert_eq!(
        rt.ctx.settings.get().image_provider,
        ImageProviderChoice::Xai
    );
    let reopened = SettingsStore::open(dir.path()).unwrap();
    assert_eq!(reopened.get().image_provider, ImageProviderChoice::Xai);
    let mut legacy = json!(original);
    legacy.as_object_mut().unwrap().remove("image_provider");
    assert_eq!(
        serde_json::from_value::<crate::state::DeviceSettings>(legacy)
            .unwrap()
            .image_provider,
        ImageProviderChoice::Auto
    );
}


#[tokio::test]
async fn weather_and_events_tools_wire_and_enforce_voice_boundaries() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();

    // 1. Weather unavailable initially; weather.get(open: true) does not switch active_app.
    let miss = rt
        .invoke(CallerPrincipal::TouchUi, "weather.get", json!({ "open": true }))
        .await;
    assert!(miss.ok, "{:?}", miss.output);
    assert_eq!(miss.output["available"], false);
    assert_eq!(rt.ctx.settings.get().active_app, "clock");

    // 2. weather.show opens Weather screen even before snapshot is cached.
    let show_miss = rt
        .invoke(CallerPrincipal::TouchUi, "weather.show", json!({}))
        .await;
    assert!(show_miss.ok, "{:?}", show_miss.output);
    assert_eq!(show_miss.output["available"], false);
    assert_eq!(show_miss.output["opened"], true);
    assert_eq!(rt.ctx.settings.get().active_app, "weather");

    // 3. Seed weather snapshot and test weather.get(open: true) + app.open("weather").
    rt.ctx
        .settings
        .set_active_app("clock")
        .expect("reset active_app");
    rt.ctx
        .weather
        .set_snapshot(crate::weather::WeatherSnapshot::demo());
    let hit = rt
        .invoke(CallerPrincipal::FamilyVoice, "weather", json!({ "action": "get" }))
        .await;
    assert!(hit.ok, "{:?}", hit.output);
    assert_eq!(hit.tool, "weather.get");
    assert_eq!(hit.output["available"], true);
    assert_eq!(rt.ctx.settings.get().active_app, "clock");

    let hit_open = rt
        .invoke(CallerPrincipal::TouchUi, "weather.get", json!({ "open": true }))
        .await;
    assert!(hit_open.ok, "{:?}", hit_open.output);
    assert_eq!(hit_open.output["opened"], true);
    assert_eq!(rt.ctx.settings.get().active_app, "weather");

    let app_open_weather = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "app.open",
            json!({ "app": "weather" }),
        )
        .await;
    assert!(app_open_weather.ok, "{:?}", app_open_weather.output);
    assert_eq!(app_open_weather.output["active_app"], "weather");

    // 4. events.recent and events.moment_action work for TouchUi and are hidden/denied for FamilyVoice.
    rt.ctx
        .events
        .trigger_morning_weather_now("2026-11-29".into(), 25, 1_000, "test");
    let recent = rt
        .invoke(CallerPrincipal::TouchUi, "events.recent", json!({}))
        .await;
    assert!(recent.ok, "{:?}", recent.output);
    assert_eq!(recent.output["last_morning_weather_date"], "2026-11-29");
    assert!(recent.output["active_moment"].is_object());

    let engaged = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "events.moment_action",
            json!({ "action": "engage" }),
        )
        .await;
    assert!(engaged.ok, "{:?}", engaged.output);
    assert_eq!(engaged.output["engaged"], true);

    let dismissed = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "events.moment_action",
            json!({ "action": "dismiss" }),
        )
        .await;
    assert!(dismissed.ok, "{:?}", dismissed.output);
    assert_eq!(dismissed.output["dismissed"], true);

    let reset = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "events.moment_action",
            json!({ "action": "reset_daily" }),
        )
        .await;
    assert!(reset.ok, "{:?}", reset.output);
    assert!(rt.ctx.events.snapshot().last_morning_weather_date.is_none());

    let voice_tool_names: Vec<String> = rt
        .list_tools(CallerPrincipal::FamilyVoice)
        .into_iter()
        .map(|t| t.name().to_string())
        .collect();
    assert!(!voice_tool_names.contains(&"events.recent".to_string()));
    assert!(!voice_tool_names.contains(&"events.moment_action".to_string()));

    let denied_recent = rt
        .invoke(CallerPrincipal::FamilyVoice, "events.recent", json!({}))
        .await;
    assert!(!denied_recent.ok);
    assert_eq!(denied_recent.output["code"], "quack.policy.principal_denied");

    // 5. settings.patch persists weather_location_* and weather.set_location("auto") clears it.
    let patched = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "settings.patch",
            json!({
                "weather_location_name": "Tokyo, Japan",
                "weather_latitude": 35.6895,
                "weather_longitude": 139.6917,
                "weather_fahrenheit": false,
            }),
        )
        .await;
    assert!(patched.ok, "{:?}", patched.output);
    assert!(rt.ctx.weather.home_override().is_some());

    let mut world_snap = crate::weather::WeatherSnapshot::demo_for_condition("rainy", false);
    world_snap.location = "Paris, France".to_string();
    rt.ctx.weather.set_presented_snapshot(Some(world_snap));
    assert_eq!(
        rt.ctx.weather.active_view_snapshot().unwrap().location,
        "Paris, France"
    );

    let cleared = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "weather.set_location",
            json!({ "location": "auto" }),
        )
        .await;
    assert!(cleared.ok, "{:?}", cleared.output);
    assert_eq!(cleared.output["mode"], "auto");
    assert!(rt.ctx.weather.home_override().is_none());
    assert!(rt.ctx.settings.get().weather_latitude.is_none());
    assert_eq!(rt.ctx.weather.active_view_snapshot().unwrap().location, "Home");
}


#[tokio::test]
async fn weather_get_and_show_treat_room_and_local_aliases_as_home_weather() {
    let dir = tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.room = Some("Kitchen".to_string());
    let rt = QuackRuntime::new(cfg).unwrap();

    let mut home_snap = crate::weather::WeatherSnapshot::demo();
    home_snap.location = "Home".to_string();
    home_snap.temperature = 16.0;
    rt.ctx.weather.set_snapshot(home_snap);

    for alias in [
        "Kitchen",
        "kitchen",
        "outside",
        "home",
        "here",
        "auto",
        "בחוץ",
    ] {
        let get_res = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "weather",
                json!({ "action": "get", "location": alias }),
            )
            .await;
        assert!(
            get_res.ok,
            "alias {alias:?} failed: {:?}",
            get_res.output
        );
        assert_eq!(
            get_res.output["is_home"], true,
            "alias {alias:?} must route to Home weather instead of geocoding"
        );
        assert_eq!(get_res.output["temperature"], 16.0);

        let show_res = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "weather.show",
                json!({ "location": alias }),
            )
            .await;
        assert!(show_res.ok, "show alias {alias:?} failed: {:?}", show_res.output);
        assert_eq!(show_res.output["is_home"], true);
    }

    // Genuine city names containing "Kitchen..." must NOT be rewritten to Home.
    assert_eq!(
        normalize_weather_query_location(Some("Kitchener, Ontario"), Some("Kitchen"))
            .as_deref(),
        Some("Kitchener, Ontario")
    );
    assert_eq!(
        normalize_weather_query_location(Some("Tel Aviv"), Some("Kitchen")).as_deref(),
        Some("Tel Aviv")
    );
    assert_eq!(
        rt.invoke(
            CallerPrincipal::FamilyVoice,
            "weather.get",
            json!({ "location": "   " }),
        )
        .await
        .output["is_home"],
        true
    );
}

