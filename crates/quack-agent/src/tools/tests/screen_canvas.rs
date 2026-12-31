// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

#[tokio::test]
async fn board_voice_receipts_and_diagnostics_never_invent_or_log_content() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
    let show = json!({"brief":"private morning plan","template":"board","wait":true});
    let unavailable = rt
        .invoke(CallerPrincipal::FamilyVoice, "canvas_show", show.clone())
        .await;
    assert!(
        !unavailable.ok,
        "an unavailable generator must not substitute a fixture"
    );
    assert_eq!(rt.ctx.canvas.snapshot().render_state, "failed");
    rt.ctx
        .canvas
        .set_generator(Arc::new(FixtureCanvasGenerator));
    let board = rt
        .invoke(CallerPrincipal::FamilyVoice, "canvas_show", show)
        .await;
    assert!(board.ok, "{:?}", board.output);
    let patch = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "canvas.interact",
            json!({
                "command": "board_patch",
                "args": { "id": "flour", "label": "Wholemeal flour" }
            }),
        )
        .await;
    assert!(patch.ok, "{:?}", patch.output);
    assert!(patch.output.to_string().contains("Wholemeal flour"));
    let (sid, rid, ..) = rt.ctx.canvas.presentation_key();
    rt.ctx.canvas.set_render_state(sid, rid, "native");
    rt.ctx
        .traces
        .push(ActiveTurnTimer::start(1, 1).finish("ok"));
    let diagnostics = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "device.diagnostics",
            json!({}),
        )
        .await;
    let d = &diagnostics.output["diagnostics"];
    assert_eq!(diagnostics.output["music_queue"], json!({"requested":0, "radio":0}));
    assert_eq!(d["canvas"]["render"], "native");
    assert_eq!(d["recent_turns"][0]["canvas"]["board"], true);
    for value in ["Wholemeal", "flour", "pancake", "private morning"] {
        assert!(!d.to_string().contains(value));
    }
}


#[tokio::test]
async fn board_implicit_requests_never_default_to_quiz_or_change_behind_modal() {
    use crate::screen_context::ScreenObservation;
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
    let voice = CallerPrincipal::FamilyVoice;
    let show = json!({"brief":"Show a packing list","tier":"auto","wait":true});
    assert!(!rt.invoke(voice, "canvas_show", show.clone()).await.ok);
    rt.ctx
        .canvas
        .set_generator(Arc::new(FixtureCanvasGenerator));
    assert!(rt.invoke(voice, "canvas_show", show).await.ok);
    let canvas = &rt.ctx.canvas;
    assert_eq!(canvas.snapshot().template_kind, Some(TemplateKind::Board));
    let observe = |overlay| {
        let (sid, rid, ..) = canvas.presentation_key();
        canvas.set_render_state(sid, rid, "native");
        rt.ctx.observe_screen(ScreenObservation::new(
            "clock",
            overlay,
            vec![],
            canvas.presentation_key(),
        ));
    };
    let check = json!({ "id": "flour", "action": "set", "value": "true" });
    for overlay in ["photos", "confirmation", "cameras"] {
        observe(overlay);
        let blocked = rt.invoke(voice, "screen_act", check.clone()).await;
        assert!(!blocked.ok && !blocked.output.to_string().contains("flour"));
        assert!(!rt.invoke(voice, "screen_act", json!({ "id": "close", "action": "close" })).await.ok);
    }
    observe("canvas");
    let first_check = rt.invoke(voice, "screen_act", check.clone()).await;
    assert!(first_check.ok && first_check.output["status"] == "done");
    assert!(canvas.snapshot().progress.checked.contains("flour"));
    observe("canvas");
    let second_check = rt.invoke(voice, "screen_act", check.clone()).await;
    assert!(second_check.ok && second_check.output["status"] == "noop");
    assert!(canvas.snapshot().progress.checked.contains("flour"));
    observe("canvas");
    let scaled = rt
        .invoke(
            voice,
            "screen_act",
            json!({ "id": "scale", "action": "set", "value": "2" }),
        )
        .await;
    assert!(scaled.ok && scaled.output["status"] == "done", "{:?}", scaled.output);
    observe("canvas");
    let patch = rt
        .invoke(
            voice,
            "screen_act",
            json!({ "id": "flour", "action": "patch", "value": "300 g" }),
        )
        .await;
    assert!(patch.ok, "{:?}", patch.output);
    assert_eq!(patch.output["status"], "done");
    assert_eq!(patch.output["changed"], true);
    assert_eq!(patch.output["result"]["board"]["rows"][0][2], "300 g");
}


#[tokio::test]
async fn diagnostics_keep_timing_and_exclude_household_content() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
    let request = "what sound does a duck make?";
    let result = rt.invoke(CallerPrincipal::MaintainerCli, "agent.turn", json!({"text":request})).await;
    assert!(result.ok);
    let unknown = rt.invoke(CallerPrincipal::FamilyVoice, request, json!({})).await;
    assert!(!unknown.ok);
    assert_eq!(rt.voice_tool_trace(&unknown, 0).tool, "unknown");
    let mut miss = unknown;
    miss.tool = "music.play".into();
    miss.output = json!({"status":"error","code":"no_confident_match","error":request});
    let evidence = rt.voice_tool_trace(&miss, 700);
    assert_eq!(evidence.status.as_deref(), Some("no_confident_match"));
    assert!(!serde_json::to_string(&evidence).unwrap().contains(request));
    miss.ok = true;
    for (output, expected) in [
        (json!({"ok":false,"superseded":true}), "superseded"),
        (json!({"dispatch":{"started":false}}), "not_started"),
        (json!({"dispatch":{"started":true}}), "ok"),
    ] {
        miss.output = output;
        assert_eq!(
            rt.voice_tool_trace(&miss, 700).status.as_deref(),
            Some(expected)
        );
    }
    let snapshot = rt.ctx.traces.snapshot(1);
    let trace = serde_json::to_value(&snapshot.recent_turns[0]).unwrap();
    assert_eq!(trace["tools"][0]["tool"], "sounds.play");
    assert!(trace["total_ms"].is_number());
    assert!(!trace.to_string().contains(request));
    assert!(!trace.to_string().contains("duck"));
    for key in ["utterance_summary", "reply_summary"] {
        assert!(trace.get(key).is_none());
    }
    for key in ["input_summary", "output_summary"] {
        assert!(trace["tools"][0].get(key).is_none());
    }
}


#[tokio::test]
async fn phase3_omniscient_prompt_context_includes_live_timers_canvas_media_and_timeline() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();

    // 1. Active Sound Pack with variant_label + multi-photo index.
    rt.ctx.sounds.register_pack(crate::state::SoundPackEntry {
        id: "tractor".into(),
        subject: "tractor".into(),
        title: "Tractor".into(),
        category: Some("vehicles".into()),
        images: vec![
            crate::state::SoundImage::new("t-1", "packs/tractor/1.jpg"),
            crate::state::SoundImage {
                variant_label: Some("Red Farm Tractor".into()),
                ..crate::state::SoundImage::new("t-2", "packs/tractor/2.jpg")
            },
        ],
        takes: vec![crate::state::SoundTake::new("t-a1", "packs/tractor/1.wav")],
        ..Default::default()
    });
    let play_res = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({ "subject": "Red Farm Tractor", "lang": "en" }),
        )
        .await;
    assert!(play_res.ok, "{:?}", play_res.output);

    // 2. Timer showing real remaining seconds (and paused state).
    let t = rt.ctx.timers.set(180, Some("Pasta".into())).unwrap();
    let _ = rt.ctx.timers.pause(&t.id);

    // 3. Active Canvas + VoiceInbox live UI state snapshot.
    let show = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "canvas.show",
            json!({ "pack_id": "builtin-guess-sound", "lang": "en" }),
        )
        .await;
    assert!(show.ok, "{:?}", show.output);
    let cs = rt.ctx.canvas.snapshot();
    assert!(cs.active, "builtin-animal-quiz must open synchronously");
    rt.ctx
        .canvas
        .set_render_state(cs.session_id, cs.round_id, "native");
    rt.ctx.voice_inbox.update_canvas_state(
        cs.session_id.to_string(),
        cs.round_id,
        json!({ "round": 1, "prompt": "Which animal says quack?" }),
    );

    // 4. Active Ambient soundscape & observed active app sync.
    let _ = rt.ctx.ambient.start("rain", Some(30), false, 1_000);
    assert!(rt.ctx.settings.sync_observed_active_app("weather"));
    assert!(!rt.ctx.settings.sync_observed_active_app("weather"));
    assert!(rt.ctx.settings.sync_observed_active_app("sounds"));
    assert!(!rt.ctx.settings.sync_observed_active_app("sounds"));

    let prompt = rt.prompt_preview_cached(None);
    assert!(prompt.contains("active_app: sounds"), "{prompt}");
    assert!(prompt.contains("device: vol="), "{prompt}");
    assert!(
        prompt.contains("Tractor (id=tractor, cat=vehicles, photo=2/2")
            && prompt.contains("[variant=Red Farm Tractor]"),
        "active_sound must carry id, category, photo index, and variant_label: {prompt}"
    );
    assert!(prompt.contains("Pasta (") && prompt.contains("s left, paused)"), "{prompt}");
    assert!(prompt.contains("Which animal says quack?"), "VoiceInbox live canvas state missing: {prompt}");
    assert!(prompt.contains("active_ambient:"), "{prompt}");
    assert!(prompt.contains("# Recent Activity"), "{prompt}");
    assert!(prompt.contains("Sound Pack Tractor [Red Farm Tractor] (photo 2/2)"), "{prompt}");

    let delta = rt.live_screen_context_delta();
    assert!(delta.contains("active_app=sounds") && delta.contains("variant=Red Farm Tractor"), "{delta}");
}


#[tokio::test]
async fn phase4_canvas_bridge_commands_and_system2_fast_pack_parser() {
    // 1. parse_fast_pack_json handles tagged JSON, untagged fenced JSON, and rejects garbage.
    let tagged = r#"{"template_kind":"choice_quiz","title":"Animals","subtitle":"Pick one","lang":"en","age_band":"early","rounds":[{"id":"r1","prompt":"Who says quack?","hint":"Pond bird","correct_choice_id":"duck","choices":[{"id":"duck","label":"Duck"},{"id":"cat","label":"Cat"}]}]}"#;
    let parsed_tagged = parse_fast_pack_json(tagged, "choice_quiz").unwrap();
    assert_eq!(parsed_tagged.template_kind(), TemplateKind::ChoiceQuiz);
    assert!(validate_fast_pack(&parsed_tagged).is_ok());

    let untagged_fenced = "```json\n{\"title\":\"Farm Pairs\",\"subtitle\":\"Match two\",\"lang\":\"en\",\"age_band\":\"early\",\"pairs\":[{\"id\":\"p1\",\"label\":\"Duck\"},{\"id\":\"p2\",\"label\":\"Cow\"}]}\n```";
    let parsed_untagged = parse_fast_pack_json(untagged_fenced, "memory_grid").unwrap();
    assert_eq!(parsed_untagged.template_kind(), TemplateKind::MemoryGrid);
    assert!(validate_fast_pack(&parsed_untagged).is_ok());

    assert!(parse_fast_pack_json("not json at all", "choice_quiz").is_err());
    // Negative control: tagged spotlight_story MUST NOT satisfy a choice_quiz request.
    let wrong_kind = r#"{"template_kind":"spotlight_story","title":"Duck","subtitle":"Story","lang":"en","age_band":"early","scenes":[{"id":"s1","heading":"Pond","body":"Hello"}]}"#;
    assert!(parse_fast_pack_json(wrong_kind, "choice_quiz").is_err());

    // 2. canvas.interact queues (session_id, round_id, cmd, args) for WPE bridge dispatch and drains once.
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
    let show = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "canvas.show",
            json!({ "pack_id": crate::canvas::BUILTIN_GUESS_SOUND_ID }),
        )
        .await;
    assert!(show.ok, "{:?}", show.output);
    assert!(rt.ctx.canvas.take_pending_bridge_commands().is_empty());

    let shown = rt.ctx.canvas.snapshot();
    rt.ctx
        .canvas
        .set_render_state(shown.session_id, shown.round_id, "native");
    let hint = json!({"command":"show_hint", "args":{}});
    let unstamped = rt
        .invoke(CallerPrincipal::FamilyVoice, "canvas.interact", hint)
        .await;
    assert!(!unstamped.ok);
    assert!(rt.ctx.canvas.take_pending_bridge_commands().is_empty());
    let interact = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "canvas.interact",
            json!({ "command":"show_hint", "args":{}, "session_id": shown.session_id,
                "round_id": shown.round_id }),
        )
        .await;
    assert!(interact.ok, "{:?}", interact.output);
    let queued = rt.ctx.canvas.take_pending_bridge_commands();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].0, rt.ctx.canvas.snapshot().session_id);
    assert_eq!(queued[0].2, "show_hint");
    assert!(rt.ctx.canvas.take_pending_bridge_commands().is_empty());
}


#[tokio::test]
async fn sounds_feature_rechecks_only_the_visible_pack() {
    use crate::pack_index::{PackLibraryQuery, PackSort};

    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
    rt.ctx.settings.sync_observed_active_app("sounds");
    for id in ["duck", "frog"] {
        rt.ctx.pack_index.upsert(&PackRecord {
            canonical_id: id.into(),
            subject: id.into(),
            local_path: Some(format!("packs/{id}")),
            ..Default::default()
        }).unwrap();
    }
    let query = PackLibraryQuery {
        sort: PackSort::Alpha,
        limit: Some(1),
        ..Default::default()
    };
    let visible = vec![String::from("duck")];
    rt.ctx.set_sounds_library_surface_query(
        "category=all, source=all, sort=alpha",
        Some(query),
        visible.clone(),
        rt.ctx.sounds.packs_revision(),
    );
    let token = rt.ctx.screen_eye_surface_authorization().0;
    assert!(rt.ctx.authorize_and_enqueue_screen_eye(
        &token, Some("sounds"), None, Some(&visible), &mut || Ok(()),
    ).unwrap());
    // A second installed pack is outside the single-photo view.
    assert!(!rt.ctx.authorize_and_enqueue_screen_eye(
        &token, Some("sounds"), None, Some(&["duck".into(), "frog".into()]),
        &mut || panic!("offscreen pack was authorized"),
    ).unwrap());
}

#[tokio::test]
async fn visible_screen_uses_home_on_cold_start_and_hides_personal_overlays() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
    let timer = rt.ctx.timers.set(180, Some("Batter".into())).unwrap();
    rt.ctx.timers.pause(&timer.id).unwrap();
    let delta = rt.live_screen_context_delta();
    assert!(delta.starts_with("foreground=home"), "{delta}");
    assert!(
        delta.contains("background=") && delta.contains("Batter") && delta.contains("paused"),
        "{delta}"
    );
    assert!(rt.prompt_preview_cached(None).contains("foreground=home"));
    rt.ctx
        .set_mirror_surface(true, Some("Synthetic personal sender"));
    let private = rt.live_screen_context_delta();
    assert!(
        private.starts_with("foreground=mirror") && private.contains("personal_redacted"),
        "{private}"
    );
    assert!(!private.contains("Synthetic personal sender") && !private.contains("Batter"));
    assert!(
        !rt.prompt_preview_cached(None)
            .contains("Synthetic personal sender")
    );
}


#[tokio::test]
async fn track7_scope_b_live_screen_context_delta_and_canvas_choices_are_complete() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();

    // 1. Sounds Library filter + visible pack IDs appear in both delta and system prompt.
    rt.ctx.settings.sync_observed_active_app("sounds");
    rt.ctx.set_sounds_library_surface(
        "category=vehicles, source=all, sort=latest",
        vec!["truck".into(), "tractor".into()],
    );
    let delta = rt.live_screen_context_delta();
    assert!(delta.contains("sounds_library=(category=vehicles"), "{delta}");
    assert!(delta.contains("visible=[truck, tractor]"), "{delta}");
    rt.ctx.set_mirror_surface(true, Some("Living Room iPad"));
    let mirror = rt.live_screen_context_delta();
    assert!(
        mirror.contains("foreground=mirror") && !mirror.contains("Living Room iPad"),
        "{mirror}"
    );
    assert!(!mirror.contains("truck"), "{mirror}");
    rt.ctx.set_mirror_surface(false, None);

    // 2. Active Canvas exposes visible quiz prompt & choices in both prompt and delta.
    let show = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "canvas.show",
            json!({ "pack_id": crate::canvas::BUILTIN_GUESS_SOUND_ID }),
        )
        .await;
    assert!(show.ok, "{:?}", show.output);
    let cs = rt.ctx.canvas.snapshot();
    assert!(!rt.live_screen_context_delta().contains("choices=["));
    rt.ctx
        .canvas
        .set_render_state(cs.session_id, cs.round_id, "native");
    let delta_canvas = rt.live_screen_context_delta();
    assert!(delta_canvas.contains("canvas="), "{delta_canvas}");
    assert!(delta_canvas.contains("choices=["), "{delta_canvas}");
    let prompt = rt.prompt_preview_cached(None);
    assert!(prompt.contains("foreground=canvas"), "{prompt}");
    assert!(prompt.contains("visible={prompt="), "{prompt}");
    assert!(prompt.contains("choices=["), "{prompt}");

    // 2b. Accepted bridge state updates appear in `live_screen_context_delta()` within the
    // same round, strip structured sensitive fields (IP/phone/password), distinguish changes
    // past char 220, and keep SpotlightStory branch IDs up to 64 chars distinct.
    let pw_key = concat!("pass", "word");
    let bridge_ack = rt
        .ctx
        .canvas
        .handle_bridge_event(
            "state",
            None,
            None,
            json!({
                "prompt": "Tap the big red tractor",
                "step": 2,
                "ip": "192.0.2.10",
                "phone": "555-234-5678",
                pw_key: "synthetic-pw-val",
                "PIN": 1234,
                "Authorization": "qa-auth-canary",
                "text": format!("{pw_key}: qa-canary and {pw_key} = qa-spaced-canary and {pw_key} =qa-attached PIN:1234 user.pin: 9876 config=/etc/secrets.env config=/private config=\"/Users/test/Example Name/private.jpg\" Opened \u{201C}folder/Private Album.pdf\u{201D}: \u{201C}Private Album.pdf\u{201D} \u{201C}Password:\u{201D} \u{2018}qa-smart-a qa-smart-b\u{2019} \"round=1/3. Use {pw_key} = \\\"qa-first qa-last\\\" to continue\""),
                "note": "Call 555-234-5678 at 192.0.2.10"
            }),
        )
        .unwrap();
    assert_eq!(bridge_ack["status"], "state_recorded");
    let delta_after_state = rt.live_screen_context_delta();
    assert_ne!(delta_canvas, delta_after_state);
    assert!(delta_after_state.contains("Tap the big red tractor"), "{delta_after_state}");
    assert!(delta_after_state.contains("round=1/3"), "{delta_after_state}");
    assert!(!delta_after_state.contains("192.0.2.10"), "{delta_after_state}");
    assert!(!delta_after_state.contains("555-234-5678"), "{delta_after_state}");
    assert!(!delta_after_state.contains("synthetic-pw-val"), "{delta_after_state}");
    assert!(!delta_after_state.contains("1234"), "{delta_after_state}");
    assert!(!delta_after_state.contains("9876"), "{delta_after_state}");
    assert!(!delta_after_state.contains("/etc/secrets.env"), "{delta_after_state}");
    assert!(!delta_after_state.contains("/private"), "{delta_after_state}");
    assert!(!delta_after_state.contains("Name/private.jpg"), "{delta_after_state}");
    assert!(!delta_after_state.contains("Private Album.pdf"), "{delta_after_state}");
    assert!(!delta_after_state.contains("folder/Private"), "{delta_after_state}");
    assert!(!delta_after_state.contains("qa-smart-a"), "{delta_after_state}");
    assert!(!delta_after_state.contains("qa-smart-b"), "{delta_after_state}");
    assert!(!delta_after_state.contains("qa-first"), "{delta_after_state}");
    assert!(!delta_after_state.contains("qa-last"), "{delta_after_state}");
    let (r22_s, _) = QuackRuntime::format_redacted_canvas_ui_state(&json!({
        "text": format!("Don't show {pw_key} = 'qa-r22-a qa-r22-b' Opened \u{201F}folder/Private Album.pdf\u{201D} \u{201C}Password:\u{201D}. \u{2018}qa-r22-c qa-r22-d\u{2019} Authorization: \u{201C}Bearer\u{201D} qa-r22-cred round=1/3")
    }));
    assert!(r22_s.contains("Don't"), "{r22_s}");
    assert!(r22_s.contains("round=1/3"), "{r22_s}");
    assert!(!r22_s.contains("qa-r22-a"), "{r22_s}");
    assert!(!r22_s.contains("qa-r22-b"), "{r22_s}");
    assert!(!r22_s.contains("qa-r22-c"), "{r22_s}");
    assert!(!r22_s.contains("qa-r22-d"), "{r22_s}");
    assert!(!r22_s.contains("qa-r22-cred"), "{r22_s}");
    assert!(!r22_s.contains("Private"), "{r22_s}");
    let (r23_s, _) = QuackRuntime::format_redacted_canvas_ui_state(&json!({
        "text": format!("{} 'qa-r23-a don't qa-r23-b' Authorization:Bearer qa-r23-c Authorization: (\u{201C}Bearer.\u{201D}) qa-r23-d Opened \u{201E}folder/Private Album.pdf\u{201C} ready", concat!("Pass", "word:"))
    }));
    assert!(r23_s.contains("ready"), "{r23_s}");
    assert!(!r23_s.contains("qa-r23-a"), "{r23_s}");
    assert!(!r23_s.contains("qa-r23-b"), "{r23_s}");
    assert!(!r23_s.contains("qa-r23-c"), "{r23_s}");
    assert!(!r23_s.contains("qa-r23-d"), "{r23_s}");
    assert!(!r23_s.contains("Private"), "{r23_s}");
    assert_eq!(
        crate::policy::sanitize_for_cloud_visual("Basic blue", &[]).as_deref(),
        Ok("Basic blue")
    );
    assert_eq!(
        crate::policy::sanitize_for_cloud_visual("Draw a ring bearer holding flowers", &[])
            .as_deref(),
        Ok("Draw a ring bearer holding flowers")
    );
    assert_eq!(
        crate::policy::sanitize_for_cloud_visual(
            "Draw a ring bearer roller-skating down the aisle",
            &[],
        )
        .as_deref(),
        Ok("Draw a ring bearer roller-skating down the aisle")
    );
    let (r24_s, _) = QuackRuntime::format_redacted_canvas_ui_state(&json!({
        "text": "Authorization :Basic qa-r24-cred Password: 'Cafe\u{0301}\u{2019}s qa-r24-last' ready"
    }));
    assert!(r24_s.contains("ready"), "{r24_s}");
    assert!(!r24_s.contains("qa-r24-cred"), "{r24_s}");
    assert!(!r24_s.contains("qa-r24-last"), "{r24_s}");
    assert!(!delta_after_state.contains("qa-auth-canary"), "{delta_after_state}");
    assert!(!delta_after_state.contains("qa-canary"), "{delta_after_state}");
    assert!(!delta_after_state.contains("qa-spaced-canary"), "{delta_after_state}");
    assert!(!delta_after_state.contains("qa-attached"), "{delta_after_state}");
    assert!(!delta_after_state.contains("/Users/alice/private.jpg"), "{delta_after_state}");
    let (num_s, num_h) = QuackRuntime::format_redacted_canvas_ui_state(&json!({ "step": 1 }));
    let (str_s, str_h) = QuackRuntime::format_redacted_canvas_ui_state(&json!({ "step": "1" }));
    assert_ne!(num_s, str_s);
    assert_ne!(num_h, str_h);
    let (st_a, st_ha) = QuackRuntime::format_redacted_canvas_ui_state(&json!({ "text": "ready, title=done" }));
    let (st_b, st_hb) = QuackRuntime::format_redacted_canvas_ui_state(&json!({ "text": "ready", "title": "done" }));
    assert_ne!(st_a, st_b);
    assert_ne!(st_ha, st_hb);
    let mut deep_a = json!("alpha");
    let mut deep_b = json!("beta");
    for _ in 0..18 {
        deep_a = json!({ "item": deep_a });
        deep_b = json!({ "item": deep_b });
    }
    let (da_s, da_h) = QuackRuntime::format_redacted_canvas_ui_state(&deep_a);
    let (db_s, db_h) = QuackRuntime::format_redacted_canvas_ui_state(&deep_b);
    assert!(!da_s.is_empty() && da_s != db_s && da_h != db_h);
    let long_prefix = "a".repeat(520);
    let (s1, h1) = QuackRuntime::format_redacted_canvas_ui_state(&json!({ "text": format!("{long_prefix} select A") }));
    let (s2, h2) = QuackRuntime::format_redacted_canvas_ui_state(&json!({ "text": format!("{long_prefix} select B") }));
    assert_ne!(s1, s2);
    assert_ne!(h1, h2);
    let mut items_a: Vec<Value> = (0..64).map(|i| json!(format!("item{i}"))).collect();
    let mut items_b = items_a.clone();
    items_a.push(json!("choose A"));
    items_b.push(json!("choose B"));
    let (arr_s1, arr_h1) = QuackRuntime::format_redacted_canvas_ui_state(&json!({ "items": items_a }));
    let (arr_s2, arr_h2) = QuackRuntime::format_redacted_canvas_ui_state(&json!({ "items": items_b }));
    assert_ne!(arr_s1, arr_s2);
    assert_ne!(arr_h1, arr_h2);
    // Stale observed packs revision must clear visible IDs and mark revision None.
    let stale_rev = rt.ctx.sounds.packs_revision().wrapping_add(1);
    rt.ctx.set_sounds_library_surface_query(
        "category=all, source=pinned, sort=recent",
        None,
        vec!["dog".into()],
        stale_rev,
    );
    let stale_surface = rt.ctx.live_surface_state();
    assert!(stale_surface.sounds_library_visible_ids.is_empty());
    assert_eq!(stale_surface.sounds_library_packs_revision, None);
    let mut story_snap = rt.ctx.canvas.snapshot();
    let branch_a = "branch_shared_prefix_0123456789_0123456789_option_alpha";
    let branch_b = "branch_shared_prefix_0123456789_0123456789_option_beta";
    story_snap.payload = Some(crate::canvas_templates::FastPackPayload::SpotlightStory(
        crate::canvas_templates::SpotlightStoryPack {
            title: "Story".into(),
            subtitle: String::new(),
            lang: "en".into(),
            age_band: "3-6".into(),
            host_mode: "voice_primary".into(),
            character_id: None,
            scenes: vec![crate::canvas_templates::StoryScene {
                id: "s1".into(),
                heading: "Forest".into(),
                body: "Choose a path.".into(),
                emoji: String::new(),
                image_uri: None,
                audio_cue: None,
                choices: vec![
                    crate::canvas_templates::StoryChoice {
                        id: branch_a.into(),
                        label: "Left".into(),
                        emoji: String::new(),
                        next_scene_id: None,
                    },
                    crate::canvas_templates::StoryChoice {
                        id: branch_b.into(),
                        label: "Right".into(),
                        emoji: String::new(),
                        next_scene_id: None,
                    },
                ],
            }],
        },
    ));
    let formatted_story = QuackRuntime::format_canvas_visible_content(&story_snap);
    assert!(
        formatted_story.contains("branches=[1:Left, 2:Right]"),
        "{formatted_story}"
    );
    assert!(!formatted_story.contains(branch_a) && !formatted_story.contains(branch_b));
    story_snap.round_index = 2;
    assert!(!QuackRuntime::format_canvas_visible_content(&story_snap).contains("Left"));

    // 3. Authoritative Screen Eyes surface authorization blocks mirror even while active_app=="sounds".
    rt.ctx.set_mirror_surface(true, Some("Living Room iPad"));
    assert!(!rt.ctx.screen_eye_surface_authorization().1);
    rt.ctx.set_mirror_surface(false, None);
    let (tok_before, allowed_before, _) = rt.ctx.screen_eye_surface_authorization();
    assert!(allowed_before);
    assert_eq!(rt.ctx.screen_eye_surface_authorization().0, tok_before);

    // 4. Screen Eyes JPEG validator accepts a real decodable EXIF-free JPEG and rejects
    // undecodable mock payloads and trailing APP1/EXIF bytes fail-closed.
    let mut undecodable_jpeg = Vec::with_capacity(75);
    undecodable_jpeg.extend_from_slice(&[0xFF, 0xD8]);
    undecodable_jpeg.extend_from_slice(&[
        0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00, 0x01,
        0x00, 0x01, 0x00, 0x00,
    ]);
    undecodable_jpeg.extend_from_slice(&[
        0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x10, 0x00, 0x10, 0x01, 0x01, 0x11, 0x00,
    ]);
    undecodable_jpeg
        .extend_from_slice(&[0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00]);
    undecodable_jpeg.extend_from_slice(&[0x00; 30]);
    undecodable_jpeg.extend_from_slice(&[0xFF, 0xD9]);
    assert!(crate::policy::validate_non_personal_screen_eye_jpeg(&undecodable_jpeg).is_err());

    let mut valid_jpeg = Vec::new();
    let img = image::RgbImage::from_pixel(16, 16, image::Rgb([30, 120, 210]));
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut valid_jpeg, 70)
        .encode_image(&img)
        .unwrap();
    assert!(crate::policy::validate_non_personal_screen_eye_jpeg(&valid_jpeg).is_ok());

    // Trailing APP1 segment inserted before EOI must fail closed.
    let mut with_trailing_app1 = valid_jpeg[..valid_jpeg.len() - 2].to_vec();
    with_trailing_app1.extend_from_slice(&[0xFF, 0xE1, 0x00, 0x08, b'E', b'x', b'i', b'f', 0, 0]);
    with_trailing_app1.extend_from_slice(&[0xFF, 0xD9]);
    assert!(crate::policy::validate_non_personal_screen_eye_jpeg(&with_trailing_app1).is_err());
}


#[tokio::test]
async fn voice_tool_trace_records_canonical_zero_pii_error_code_on_canvas_failures() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();

    let bad_template = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "canvas.show",
            json!({ "brief": "secret child name", "template_kind": "not_a_real_template" }),
        )
        .await;
    assert!(!bad_template.ok);
    let entry = rt.voice_tool_trace(&bad_template, 50);
    assert_eq!(entry.tool, "canvas.show");
    assert_eq!(entry.error_code.as_deref(), Some("canvas.unknown_template"));
    assert!(!entry.error_code.as_deref().unwrap().contains("secret"));

    let missing_pack = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "canvas.show",
            json!({ "pack_id": "nonexistent-pack-slug" }),
        )
        .await;
    assert!(!missing_pack.ok);
    let entry2 = rt.voice_tool_trace(&missing_pack, 60);
    assert_eq!(entry2.error_code.as_deref(), Some("canvas.pack_not_found"));
}

