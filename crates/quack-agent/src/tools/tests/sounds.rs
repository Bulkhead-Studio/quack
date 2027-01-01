// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

#[tokio::test]
async fn sounds_delivery_can_stay_quiet_without_delaying_job_readiness() {
    use crate::decisions::{DecisionAnswer, DecisionError, DecisionProvider, DecisionRequest, DecisionSelector};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    #[derive(Default)]
    struct DeliveryDecision {
        calls: AtomicUsize,
        started: Notify,
        release: Notify,
    }

    #[async_trait::async_trait]
    impl DecisionProvider for DeliveryDecision {
        async fn decide(&self, request: &DecisionRequest) -> Result<DecisionAnswer, DecisionError> {
            assert_eq!(request.context["same_turn"], "true");
            assert!(!request.context.contains_key("subject"));
            let call = self.calls.fetch_add(1, Ordering::Relaxed);
            self.started.notify_one();
            self.release.notified().await;
            let choice = if call == 0 { "quiet" } else { "announce" };
            Ok(DecisionAnswer { choice: choice.into(), confidence: 1.0 })
        }
    }

    let dir = tempdir().unwrap();
    let provider = Arc::new(DeliveryDecision::default());
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.decisions = DecisionSelector::new(
        vec![provider.clone()], std::time::Duration::from_secs(5), 0.7,
    ).map(Arc::new);
    let rt = QuackRuntime::new(cfg).unwrap();
    let pipeline = &rt.ctx.sounds_pipeline;
    let mut announcements = pipeline.subscribe_ready();
    for (index, subject) in ["clockwork", "rainfall"].into_iter().enumerate() {
        let result = rt.invoke(
            CallerPrincipal::MaintainerCli, "sounds.create",
            json!({ "subject": subject, "ready_preference": "when_convenient", "wait": true }),
        ).await;
        assert!(result.ok, "{:?}", result.output);
        let job_id = result.output["job"]["job_id"].as_str().unwrap();
        let status = rt.ctx.jobs.get(job_id).unwrap();
        assert_eq!(status.status, crate::jobs::JobStatus::Ready);
        assert_eq!(status.result_ref.as_deref(), Some(subject));
        tokio::time::timeout(std::time::Duration::from_secs(2), provider.started.notified())
            .await.unwrap();
        assert!(pipeline.pop_ready_event().is_none());

        if index != 0 {
            let retry = rt.invoke(
                CallerPrincipal::MaintainerCli, "sounds.create",
                json!({ "subject": subject, "ready_preference": "quiet", "wait": true }),
            ).await;
            assert!(retry.ok, "{:?}", retry.output);
            assert_ne!(retry.output["job"]["job_id"], job_id);
            assert_eq!(retry.output["job"]["ready_decision"], "background_installed_quiet");
        }

        provider.release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if matches!(
                    pipeline.job_status(job_id).unwrap().ready_decision,
                    Some(crate::sounds_pipeline::ReadyPromptDecision::BackgroundInstalledQuiet)
                ) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }).await.unwrap();
        assert!(pipeline.pop_ready_event().is_none());
        assert!(announcements.try_recv().is_err());
    }
    assert_eq!(provider.calls.load(Ordering::Relaxed), 2);

    let result = rt.invoke(
        CallerPrincipal::MaintainerCli, "sounds.create",
        json!({ "subject": "waterfall", "wait": true }),
    ).await;
    assert!(result.ok, "{:?}", result.output);
    assert_eq!(announcements.try_recv().unwrap().subject, "waterfall");
}


#[tokio::test]
async fn household_routes_hide_pack_controls_and_reject_raw_calls() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
    let original = rt.ctx.settings.get();
    for principal in [CallerPrincipal::TouchUi, CallerPrincipal::FamilyVoice] {
        assert!(
            !rt.list_tools(principal)
                .iter()
                .any(|t| t.name().starts_with("character."))
        );
        for tool in [
            "character.list",
            "character.set",
            "character_set_enabled",
            "character.create",
        ] {
            let result = rt
                .invoke(
                    principal,
                    tool,
                    json!({"id": "alfred", "name": "Owl", "enabled": true}),
                )
                .await;
            assert!(!result.ok, "{tool}: {:?}", result.output);
            assert_eq!(
                result.output["code"], "quack.policy.principal_denied",
                "{tool}"
            );
        }
        for app in ["characters", "character-library", "library"] {
            let result = rt.invoke(principal, "app.open", json!({"app": app})).await;
            assert!(!result.ok, "{app}");
            assert!(result.output["error"].as_str().unwrap().contains("retired"));
        }
        for tool in ["settings.patch", "layout.preview", "layout.apply"] {
            let result = rt
                .invoke(principal, tool, json!({"character_visible": true}))
                .await;
            assert!(!result.ok, "{tool}");
            let schema = rt.resolve_tool(tool).unwrap().parameters_schema().unwrap();
            assert!(schema["properties"].get("character_visible").is_none());
        }
        let result = rt.invoke(principal, "settings.get", json!({})).await;
        assert!(result.ok);
        assert_eq!(result.output["settings"]["volume"], original.volume);
        for key in crate::state::MAINTENANCE_SETTINGS {
            assert!(result.output["settings"].get(*key).is_none(), "{key}");
        }
    }
    assert_eq!(rt.ctx.settings.get(), original);
    let apps = rt
        .invoke(CallerPrincipal::TouchUi, "app.list", json!({}))
        .await;
    assert!(
        !apps.output["apps"]
            .as_array()
            .unwrap()
            .contains(&json!("characters"))
    );
    let opened = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "app.open",
            json!({"app": "airplay"}),
        )
        .await;
    assert_eq!(opened.output["active_app"], "airplay");
    assert!(
        rt.list_tools(CallerPrincipal::MaintainerCli)
            .iter()
            .any(|t| t.name() == "character.create")
    );
    assert!(
        rt.invoke(CallerPrincipal::MaintainerCli, "character.list", json!({}))
            .await
            .ok
    );
    assert!(
        !rt.list_tools(CallerPrincipal::ExternalMcp)
            .iter()
            .any(|t| t.name() == "character.create")
    );
    assert!(
        !rt.invoke(CallerPrincipal::ExternalMcp, "character.list", json!({}))
            .await
            .ok
    );
}


#[tokio::test]
async fn household_cannot_apply_maintenance_character_preview_or_undo_pack_settings() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
    let maint = CallerPrincipal::MaintainerCli;
    let touch = CallerPrincipal::TouchUi;
    let preview = rt
        .invoke(maint, "layout.preview", json!({"character_visible": true}))
        .await;
    assert_eq!(preview.output["valid"], true);
    let id = json!({"preview_id": preview.output["preview_id"]});
    assert!(!rt.invoke(touch, "layout.apply", id.clone()).await.ok);
    assert!(rt.invoke(maint, "layout.apply", id).await.ok);
    assert!(!rt.invoke(touch, "settings.undo", json!({})).await.ok);
    assert!(rt.ctx.settings.get().character_visible);
    let layout = rt
        .invoke(touch, "layout.apply", json!({"clock_scale": 1.45}))
        .await;
    assert!(layout.ok, "{:?}", layout.output);
    assert!(rt.ctx.settings.get().character_visible);
    assert!(rt.invoke(touch, "settings.undo", json!({})).await.ok);
    assert!(rt.invoke(maint, "settings.undo", json!({})).await.ok);
    assert!(!rt.ctx.settings.get().character_visible);
}


#[tokio::test]
async fn sounds_play_cache_miss_exposes_available_packs_for_llm_judgment_without_substitution() {
    let dir = tempfile::tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
    let res = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds",
            json!({ "action": "play", "subject": "capybara", "lang": "he" }),
        )
        .await;
    assert!(res.ok, "{:?}", res.output);
    assert_eq!(res.output["status"], "cache_miss");
    assert!(
        res.output["create_job"].is_null(),
        "sounds.play cache_miss must not auto-create by default"
    );
    let avail: Vec<&str> = res.output["available_packs"]
        .as_array()
        .expect("available_packs array on cache_miss")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(avail.contains(&"duck"), "expected duck in {avail:?}");
    assert!(avail.contains(&"lion"), "expected lion in {avail:?}");
    assert!(
        rt.ctx.sounds.active().is_none(),
        "cache_miss must never silently substitute an active sound"
    );

    let opt_in = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({ "subject": "capybara", "lang": "he", "auto_create": true }),
        )
        .await;
    assert!(opt_in.ok, "{:?}", opt_in.output);
    assert_eq!(opt_in.output["status"], "cache_miss");
    assert!(opt_in.output["create_job"].is_null());
    assert_eq!(opt_in.output["ask_parent"], "עדיין אין לי צליל כזה. לשלוח בקשה להורים?");
    assert!(rt.ctx.jobs.list(None, None).jobs.is_empty());
    assert!(rt.ctx.sound_requests.list().unwrap().is_empty());
}


#[tokio::test]
async fn sounds_play_resolves_rooster_qualifier_hebrew_and_different_on_single_take() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();

    // Populate catalog + pack_index with both chicken (תרנגולת) and rooster (תרנגול, 2 takes).
    let chicken = SoundPackEntry {
        id: "chicken".into(),
        subject: "chicken".into(),
        title: "Chicken".into(),
        titles: BTreeMap::from([
            ("en".into(), "Chicken".into()),
            ("he".into(), "תרנגולת".into()),
        ]),
        qualifier: None,
        visual_path: "packs/chicken/cover.jpg".into(),
        images: vec![],
        takes: vec![crate::state::SoundTake {
            id: "chicken-take-1".into(),
            path: "packs/chicken/take1.ogg".into(),
            labels: BTreeMap::new(),
            duration_ms: 1200,
            generated: false,
            provenance: None,
            image_id: None,
        }],
        generated: false,
        pinned: false,
        ..Default::default()
    };
    let rooster = SoundPackEntry {
        id: "rooster".into(),
        subject: "rooster".into(),
        title: "Rooster".into(),
        titles: BTreeMap::from([
            ("en".into(), "Rooster".into()),
            ("he".into(), "תרנגול".into()),
        ]),
        qualifier: None,
        visual_path: "packs/rooster/cover.jpg".into(),
        images: vec![],
        takes: vec![
            crate::state::SoundTake {
                id: "rooster-take-1".into(),
                path: "packs/rooster/take1.ogg".into(),
                labels: BTreeMap::new(),
                duration_ms: 1200,
                generated: false,
                provenance: None,
                image_id: None,
            },
            crate::state::SoundTake {
                id: "rooster-take-2".into(),
                path: "packs/rooster/take2.ogg".into(),
                labels: BTreeMap::new(),
                duration_ms: 1400,
                generated: false,
                provenance: None,
                image_id: None,
            },
        ],
        generated: false,
        pinned: false,
        ..Default::default()
    };
    rt.ctx.sounds.register_pack(chicken.clone());
    rt.ctx.sounds.register_pack(rooster.clone());
    rt.ctx.pack_index.upsert(&crate::pack_index::PackRecord {
        canonical_id: "chicken".into(),
        subject: "chicken".into(),
        title: "Chicken".into(),
        aliases_en: "chicken,hen".into(),
        aliases_he: "תרנגולת".into(),
        aliases_ru: "курица".into(),
        qualifier: String::new(),
        tags: String::new(),
        generated: false,
        pinned: false,
        size_bytes: 1024,
        last_played_at: 0,
        local_path: Some("packs/chicken".into()),
        thumb_path: None,
        archive_uri: None,
        visual_format: "jpeg".into(),
        audio_format: "opus".into(),
        sha256: "abc".into(),
        ..Default::default()
    }).unwrap();
    rt.ctx.pack_index.upsert(&crate::pack_index::PackRecord {
        canonical_id: "rooster".into(),
        subject: "rooster".into(),
        title: "Rooster".into(),
        aliases_en: "rooster,cockerel".into(),
        aliases_he: "תרנגול".into(),
        aliases_ru: "петух".into(),
        qualifier: String::new(),
        tags: String::new(),
        generated: false,
        pinned: false,
        size_bytes: 1024,
        last_played_at: 0,
        local_path: Some("packs/rooster".into()),
        thumb_path: None,
        archive_uri: None,
        visual_format: "jpeg".into(),
        audio_format: "opus".into(),
        sha256: "def".into(),
        ..Default::default()
    }).unwrap();

    // Exact forensic repro: sounds.play(subject="chicken", qualifier="rooster") hits rooster!
    let r1 = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({ "subject": "chicken", "qualifier": "rooster", "lang": "he" }),
        )
        .await;
    assert!(r1.ok, "{:?}", r1.output);
    assert_eq!(r1.output["status"], "playing");
    assert_eq!(r1.output["cache_hit"], true);
    assert_eq!(r1.output["presentation"]["pack_id"], "rooster");
    assert_eq!(rt.ctx.jobs.list(None, None).jobs.len(), 0, "must not auto-create chicken-rooster");

    // Hebrew alias lookup hits rooster.
    let r_he = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({ "subject": "תרנגול", "lang": "he" }),
        )
        .await;
    assert!(r_he.ok, "{:?}", r_he.output);
    assert_eq!(r_he.output["presentation"]["pack_id"], "rooster");

    // Multi-take sounds.different never repeats the just-played take.
    let first_take = r_he.output["presentation"]["take_id"].as_str().unwrap().to_string();
    let diff_multi = rt
        .invoke(CallerPrincipal::FamilyVoice, "sounds.different", json!({}))
        .await;
    assert!(diff_multi.ok, "{:?}", diff_multi.output);
    assert_eq!(diff_multi.output["status"], "playing_alternate");
    assert_ne!(diff_multi.output["presentation"]["take_id"], first_take);

    // A single take stays in place while the display offers to ask a parent.
    let play_jet = rt
        .invoke(CallerPrincipal::TouchUi, "sounds.play", json!({ "subject": "jet", "lang": "he" }))
        .await;
    let jet_pid = play_jet.output["presentation"]["presentation_id"].as_u64().unwrap();
    let diff_single = rt
        .invoke(CallerPrincipal::TouchUi, "sounds.different", json!({}))
        .await;
    assert!(diff_single.ok, "{:?}", diff_single.output);
    assert_eq!(diff_single.output["status"], "no_alternate");
    assert!(diff_single.output["ask_parent"].is_string());
    assert!(diff_single.output["presentation"].is_null());
    assert!(rt.ctx.jobs.list(None, None).jobs.is_empty());
    assert_eq!(
        rt.ctx.sounds.active().unwrap().presentation_id,
        jet_pid,
        "1-take sounds.different must not bump presentation_id to replay the same clip"
    );

    rt.ctx.sound_requests.clear();
    let screen = crate::screen_context::VisibleScreenSnapshot::capture(&rt.ctx, &rt.ctx.settings.get());
    let control = screen.affordances.iter().find(|a| a.label == "Different").unwrap();
    let hit = rt.invoke(CallerPrincipal::FamilyVoice, "screen.act",
        json!({"id":control.id, "screen_gen":screen.screen_gen})).await;
    assert!(hit.ok, "{:?}", hit.output);
    assert_eq!(hit.output["result"]["status"], "no_alternate");
    assert_eq!(hit.output["ask_parent"], crate::sound_requests::question("he", true));
    assert_eq!(rt.ctx.sounds.active().unwrap().presentation_id, jet_pid);
    assert!(rt.ctx.sound_requests.prompt(rt.ctx.sessions.current_presentation_id()).unwrap().rtl);
    assert!(rt.ctx.sound_requests.list().unwrap().is_empty());
}


#[tokio::test]
async fn sounds_ambient_plays_continuously_and_stops_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path().to_path_buf())).unwrap();

    let res = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.ambient",
            json!({ "subject": "rain" }),
        )
        .await;
    assert!(res.ok, "{:?}", res.output);
    assert_eq!(res.output["status"], "playing");
    assert_eq!(res.output["mode"], "ambient_loop");
    assert_eq!(res.output["ambient_id"], "rain");
    assert_eq!(res.output["continuous"], true);
    assert_eq!(res.output["quiet_ack"], true);
    assert!(rt.ctx.ambient.state().active);

    let timed = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.ambient",
            json!({ "subject": "brown noise", "sleep_mins": 30 }),
        )
        .await;
    assert!(timed.ok, "{:?}", timed.output);
    assert_eq!(timed.output["ambient_id"], "brown_noise");
    assert_eq!(timed.output["continuous"], false);
    assert_eq!(timed.output["sleep_mins"], 30);

    let stop = rt
        .invoke(CallerPrincipal::FamilyVoice, "media.stop", json!({}))
        .await;
    assert!(stop.ok);
    assert_eq!(stop.output["stopped_ambient"], true);
    assert!(!rt.ctx.ambient.state().active);
}


#[tokio::test]
async fn sounds_play_cycles_requested_photos_and_never_drops_a_missing_breed() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
    let labels = ["Border Collie", "Golden Retriever", "Yellow Labrador", "Golden Retriever"];
    rt.ctx.sounds.register_pack(SoundPackEntry {
        id: "dog".into(),
        subject: "dog".into(),
        title: "Dog".into(),
        titles: BTreeMap::from([("en".into(), "Dog".into()), ("he".into(), "כלב".into())]),
        visual_path: "packs/dog/photo_1.webp".into(),
        images: labels.iter().enumerate().map(|(i, label)| {
            let id = format!("photo_{}", i + 1);
            crate::state::SoundImage {
                variant_label: Some((*label).into()),
                ..crate::state::SoundImage::new(id.clone(), format!("packs/dog/{id}.webp"))
            }
        }).collect(),
        takes: vec![crate::state::SoundTake::new("bark", "packs/dog/bark.wav")],
        ..Default::default()
    });
    rt.ctx.pack_index.upsert(&PackRecord {
        canonical_id: "dog".into(),
        subject: "dog".into(),
        title: "Dog".into(),
        aliases_he: "כלב".into(),
        aliases_ru: "собака".into(),
        variant_labels: labels.join(", "),
        local_path: Some("packs/dog".into()),
        ..Default::default()
    }).unwrap();

    for (mut args, index) in [
        (json!({"subject":"golden retriever"}), 1),
        (json!({"subject":"golden retriever"}), 3),
        (json!({"subject":"dog","qualifier":"golden retriever"}), 1),
        (json!({"subject":"dog","qualifier":"golden retriever"}), 3),
        (json!({"subject":"dog golden retriever"}), 1),
        (json!({"subject":"golden retriever dog"}), 3),
        (json!({"subject":"כלב","qualifier":"Golden Retriever"}), 1),
        (json!({"subject":"собака","qualifier":"Golden Retriever"}), 3),
    ] {
        args["lang"] = json!("he");
        let res = rt.invoke(CallerPrincipal::FamilyVoice, "sounds.play", args).await;
        assert!(res.ok, "{:?}", res.output);
        assert_eq!(res.output["status"], "playing");
        assert_eq!(res.output["cache_hit"], true);
        assert_eq!(res.output["variant_matched"], true);
        assert_eq!(res.output["matched_variant"], "Golden Retriever");
        assert_eq!(res.output["variant"], "Golden Retriever");
        let pres = &res.output["presentation"];
        assert_eq!(pres["pack_id"], "dog");
        assert_eq!(pres["image_index"], index);
        assert_eq!(pres["image_count"], 4);
        assert_eq!(pres["variant_label"], "Golden Retriever");
        // Keep localized pack subject intact on presentation for Grok receipts while
        // falling back to it when the matched breed has no Hebrew translation.
        assert_eq!(pres["titles"]["he"], "כלב");
        assert_eq!(pres["title"], "כלב");
        assert_eq!(crate::voice::extract_sound_lead_in_response("sounds.play", &res.output)
            .as_deref(), Some("הנה כלב."));
        let active = rt.ctx.sounds.active().unwrap();
        assert_eq!(active.visual_path, format!("packs/dog/photo_{}.webp", index + 1));
        assert_eq!(active.title, "כלב");
    }

    // Cross-script guard: English turn matching a Hebrew variant label must keep an English
    // lead-in and never inject Hebrew into an English intro (zero Grok ScriptDrift).
    let mut dog_with_he_label = rt.ctx.sounds.get_pack("dog").unwrap();
    dog_with_he_label.images.push(crate::state::SoundImage {
        variant_label: Some("גולדן רטריבר".into()),
        ..crate::state::SoundImage::new("photo_5", "packs/dog/photo_5.webp")
    });
    rt.ctx.sounds.register_pack(dog_with_he_label);
    rt.ctx
        .pack_index
        .set_variant_labels(
            "dog",
            "Border Collie, Golden Retriever, Yellow Labrador, גולדן רטריבר",
        )
        .unwrap();
    let en_he_var = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({"subject": "גולדן רטריבר", "lang": "en"}),
        )
        .await;
    assert!(en_he_var.ok, "{:?}", en_he_var.output);
    assert_eq!(en_he_var.output["status"], "playing");
    assert!(en_he_var.output.get("lead_in").is_none());
    assert_eq!(
        crate::voice::extract_sound_lead_in_response("sounds.play", &en_he_var.output)
            .as_deref(),
        Some("Here's a dog.")
    );

    let previous = rt.ctx.sounds.active().unwrap().presentation_id;
    for id in ["tiger", "bear"] {
        rt.ctx.sounds.register_pack(SoundPackEntry {
            id: id.into(), subject: id.into(), title: id.into(),
            ..Default::default()
        });
        rt.ctx.pack_index.upsert(&PackRecord {
            canonical_id: id.into(), subject: id.into(),
            local_path: Some(format!("packs/{id}")),
            ..Default::default()
        }).unwrap();
    }
    for args in [
        json!({"subject":"dog","qualifier":"poodle"}),
        json!({"subject":"dog","qualifier":"golden"}),
        json!({"subject":"lion","qualifier":"golden retriever"}),
        json!({"subject":"poodle"}),
        json!({"subject":"tiger gate"}),
        json!({"subject":"sea lion"}),
        json!({"subject":"teddy bear"}),
    ] {
        let res = rt.invoke(CallerPrincipal::FamilyVoice, "sounds.play", args).await;
        assert!(res.ok, "{:?}", res.output);
        assert!(matches!(res.output["status"].as_str(), Some("cache_miss" | "non_sound_subject")),
            "{:?}", res.output);
        assert_eq!(rt.ctx.sounds.active().unwrap().presentation_id, previous);
    }

    // Stale variant label on Pack A ("dog") heals SQLite index and falls back to live sibling
    // Pack B ("canine"), or to rich cache_miss with candidates/hint when no sibling matches.
    let mut stale = rt.ctx.sounds.get_pack("dog").unwrap();
    stale.images.truncate(1);
    rt.ctx.sounds.register_pack(stale);
    rt.ctx.sounds.register_pack(SoundPackEntry {
        id: "canine".into(),
        subject: "canine".into(),
        title: "Canine".into(),
        visual_path: "packs/canine/photo_1.webp".into(),
        images: vec![crate::state::SoundImage {
            variant_label: Some("Golden Retriever".into()),
            ..crate::state::SoundImage::new("photo_1", "packs/canine/photo_1.webp")
        }],
        takes: vec![crate::state::SoundTake::new("bark", "packs/canine/bark.wav")],
        ..Default::default()
    });
    rt.ctx
        .pack_index
        .upsert(&PackRecord {
            canonical_id: "canine".into(),
            subject: "canine".into(),
            title: "Canine".into(),
            variant_labels: "Golden Retriever".into(),
            local_path: Some("packs/canine".into()),
            ..Default::default()
        })
        .unwrap();
    let fallback_sibling = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({"subject": "golden retriever", "lang": "en"}),
        )
        .await;
    assert!(fallback_sibling.ok, "{:?}", fallback_sibling.output);
    assert_eq!(fallback_sibling.output["status"], "playing");
    assert_eq!(fallback_sibling.output["presentation"]["pack_id"], "canine");
    assert!(rt.ctx.pack_index.get("dog").unwrap().is_some());

    // Remove sibling's matching photo too -> heals canine and falls through to rich cache_miss
    // (with candidates/hint) rather than a stripped early return.
    let mut stale_canine = rt.ctx.sounds.get_pack("canine").unwrap();
    stale_canine.images[0].variant_label = None;
    rt.ctx.sounds.register_pack(stale_canine);
    let prev_after_canine = rt.ctx.sounds.active().unwrap().presentation_id;
    let miss = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({"subject": "golden retriever"}),
        )
        .await;
    assert_eq!(miss.output["status"], "cache_miss");
    assert!(miss.output.get("hint").is_some(), "expected rich cache_miss: {:?}", miss.output);
    assert_eq!(rt.ctx.sounds.active().unwrap().presentation_id, prev_after_canine);
    assert!(rt.ctx.pack_index.get("dog").unwrap().is_some());

    // Dedicated catalog-only pack outranks an indexed photo variant in another pack
    // EVEN WHILE `"dog"` still has `"Border Collie"` indexed in SQLite.
    rt.ctx.sounds.register_pack(SoundPackEntry {
        id: "border-collie".into(),
        subject: "border collie".into(),
        title: "Border Collie".into(),
        visual_path: "packs/border-collie/photo_1.webp".into(),
        images: vec![crate::state::SoundImage::new("p1", "packs/border-collie/photo_1.webp")],
        takes: vec![crate::state::SoundTake::new("t1", "packs/border-collie/t1.wav")],
        ..Default::default()
    });
    assert!(
        rt.ctx
            .pack_index
            .get("dog")
            .unwrap()
            .unwrap()
            .variant_labels
            .contains("Border Collie")
    );
    let dedicated_cat = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({"subject": "border collie", "lang": "en"}),
        )
        .await;
    assert_eq!(dedicated_cat.output["status"], "playing");
    assert_eq!(dedicated_cat.output["presentation"]["pack_id"], "border-collie");
    assert!(dedicated_cat.output.get("variant_matched").is_none());

    let generic = rt.invoke(CallerPrincipal::FamilyVoice, "sounds.play",
        json!({"subject":"dog", "lang":"en"})).await;
    assert_eq!(generic.output["status"], "playing");
    assert!(generic.output.get("variant_matched").is_none());
    assert_eq!(generic.output["presentation"]["title"], "Dog");
}


#[tokio::test]
async fn sounds_remix_with_variant_subject_selects_matching_breed_photo() {
    let dir = tempdir().unwrap();
    let packs_dir = dir.path().join("packs");
    let dog_dir = packs_dir.join("dog");
    std::fs::create_dir_all(&dog_dir).unwrap();
    // Make index 0 (`collie.jpg`) un-decodable so remixing `"golden retriever"` can only
    // succeed when it genuinely selects index 1 (`retriever.jpg`) rather than index 0.
    let retriever_jpg =
        crate::sounds_pipeline::encode_solid_jpeg(1280, 800, [220, 180, 90], 82).unwrap();
    let bark_wav = crate::sounds_pipeline::encode_pcm16_wav(&[400i16; 16_000], 16_000, 1);
    std::fs::write(dog_dir.join("collie.jpg"), b"not-a-valid-jpeg").unwrap();
    std::fs::write(dog_dir.join("retriever.jpg"), &retriever_jpg).unwrap();
    std::fs::write(dog_dir.join("bark.wav"), &bark_wav).unwrap();
    std::fs::write(
        dog_dir.join("pack.toml"),
        "schema_version = 2\nid = \"dog\"\nsubject = \"dog\"\ntitle = \"Dog\"\ncategory = \"animals\"\n\
         [[photos]]\nid = \"dog-collie\"\nfile = \"collie.jpg\"\nvariant_label = \"Border Collie\"\nsource = \"wikimedia\"\n\
         [[photos]]\nid = \"dog-retriever\"\nfile = \"retriever.jpg\"\nvariant_label = \"Golden Retriever\"\nsource = \"wikimedia\"\n\
         [[takes]]\nid = \"dog-bark\"\npath = \"bark.wav\"\nduration_ms = 1000\n",
    )
    .unwrap();

    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.packs_dir = Some(packs_dir.clone());
    let rt = QuackRuntime::new(cfg).unwrap();
    let entry = SoundPackEntry::from_pack_dir(&dog_dir).unwrap();
    rt.ctx.sounds.register_pack(entry);
    let _ = rt.ctx.pack_index.sync_disk_packs(&packs_dir, &rt.ctx.sounds);

    // Install a qualified pack (`golden-retriever-in-a-cave`, qualifier = "in a cave") in
    // both catalog and pack_index: unqualified `"golden retriever"` and `("dog", "golden retriever")`
    // must STILL resolve to `dog`'s Golden Retriever variant in both `sounds.play` and `sounds.remix`!
    let cave_dir = packs_dir.join("golden-retriever-in-a-cave");
    std::fs::create_dir_all(&cave_dir).unwrap();
    std::fs::write(cave_dir.join("cave.jpg"), &retriever_jpg).unwrap();
    std::fs::write(cave_dir.join("bark.wav"), &bark_wav).unwrap();
    std::fs::write(
        cave_dir.join("pack.toml"),
        "schema_version = 2\nid = \"golden-retriever-in-a-cave\"\nsubject = \"golden retriever\"\n\
         qualifier = \"in a cave\"\ntitle = \"Golden Retriever In A Cave\"\ncategory = \"animals\"\n\
         [[photos]]\nid = \"gr-cave-1\"\nfile = \"cave.jpg\"\nsource = \"wikimedia\"\n\
         [[takes]]\nid = \"gr-cave-bark\"\npath = \"bark.wav\"\nduration_ms = 1000\n",
    )
    .unwrap();
    let cave_entry = SoundPackEntry::from_pack_dir(&cave_dir).unwrap();
    rt.ctx.sounds.register_pack(cave_entry);
    let _ = rt.ctx.pack_index.sync_disk_packs(&packs_dir, &rt.ctx.sounds);

    for play_args in [
        json!({ "subject": "golden retriever", "lang": "en" }),
        json!({ "subject": "dog", "qualifier": "golden retriever", "lang": "en" }),
    ] {
        let play_res = rt
            .invoke(CallerPrincipal::FamilyVoice, "sounds.play", play_args)
            .await;
        assert!(play_res.ok, "{:?}", play_res.output);
        assert_eq!(play_res.output["status"], "playing");
        assert_eq!(play_res.output["presentation"]["pack_id"], "dog");
        assert_eq!(play_res.output["presentation"]["image_index"], 1);
        assert_eq!(play_res.output["variant_matched"], true);
    }

    let remix_res = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "sounds.remix",
            json!({ "subject": "golden retriever", "instruction": "wearing sunglasses" }),
        )
        .await;
    assert!(remix_res.ok, "{:?}", remix_res.output);
    assert_eq!(remix_res.output["status"], "remixed");
    assert_eq!(remix_res.output["pack_id"], "dog");
    // Reference image was index 1 (Golden Retriever, warm gold), not index 0 (un-decodable Border Collie),
    // and the qualified cave pack was NOT hijacked.
    let updated_toml = std::fs::read_to_string(dog_dir.join("pack.toml")).unwrap();
    assert!(updated_toml.contains("wearing sunglasses"), "{updated_toml}");
    let cave_toml = std::fs::read_to_string(cave_dir.join("pack.toml")).unwrap();
    assert!(!cave_toml.contains("wearing sunglasses"), "{cave_toml}");

    // Catalog-only (unindexed) regression: even when `dog` is absent from `pack_index` and
    // qualified `golden-retriever-in-a-cave` (including a photo variant_label `"Echo Pup"`)
    // is in `c.sounds`:
    // 1. `sounds.play("dog", Some("golden retriever"))` resolves to `dog` image 1 (NOT cache_miss).
    // 2. `sounds.play("echo pup")` and `sounds.remix("echo pup", ...)` NEVER hijack the qualified cave pack!
    let mut cave_with_label = rt.ctx.sounds.get_pack("golden-retriever-in-a-cave").unwrap();
    cave_with_label.images[0].variant_label = Some("Echo Pup".into());
    rt.ctx.sounds.register_pack(cave_with_label);
    let _ = rt.ctx.pack_index.delete("dog");
    let cat_only_play = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({ "subject": "dog", "qualifier": "golden retriever", "lang": "en" }),
        )
        .await;
    assert!(cat_only_play.ok, "{:?}", cat_only_play.output);
    assert_eq!(cat_only_play.output["status"], "playing");
    assert_eq!(cat_only_play.output["presentation"]["pack_id"], "dog");
    assert_eq!(cat_only_play.output["presentation"]["image_index"], 1);
    let qualified_var_play = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({ "subject": "echo pup", "lang": "en" }),
        )
        .await;
    assert_eq!(qualified_var_play.output["status"], "cache_miss");
    let qualified_var_remix = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "sounds.remix",
            json!({ "subject": "echo pup", "instruction": "wearing a hat" }),
        )
        .await;
    assert!(!qualified_var_remix.ok, "{:?}", qualified_var_remix.output);
    // Restore `dog` in pack_index for the remaining assertions below.
    let _ = rt.ctx.pack_index.sync_disk_packs(&packs_dir, &rt.ctx.sounds);
    // Stale variant label with no installed photo must fail instead of silently remixing index 0.
    rt.ctx
        .pack_index
        .set_variant_labels("dog", "Border Collie, Golden Retriever, Poodle")
        .unwrap();
    let stale_err = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "sounds.remix",
            json!({ "subject": "poodle", "instruction": "wearing sunglasses" }),
        )
        .await;
    assert!(!stale_err.ok, "stale variant remix must fail cleanly: {:?}", stale_err.output);

    // An evicted index row with a variant label must never leak `matched_variant` into a
    // dedicated catalog-only fallback pack whose photos have no variant_label.
    let gr_dir = packs_dir.join("golden-retriever");
    std::fs::create_dir_all(&gr_dir).unwrap();
    std::fs::write(gr_dir.join("gr.jpg"), &retriever_jpg).unwrap();
    std::fs::write(gr_dir.join("bark.wav"), &bark_wav).unwrap();
    std::fs::write(
        gr_dir.join("pack.toml"),
        "schema_version = 2\nid = \"golden-retriever\"\nsubject = \"golden retriever\"\ntitle = \"Golden Retriever\"\ncategory = \"animals\"\n\
         [[photos]]\nid = \"gr-1\"\nfile = \"gr.jpg\"\nsource = \"wikimedia\"\n\
         [[takes]]\nid = \"gr-bark\"\npath = \"bark.wav\"\nduration_ms = 1000\n",
    )
    .unwrap();
    rt.ctx.sounds.remove_pack("dog");
    rt.ctx.pack_index.mark_evicted("dog").unwrap();
    rt.ctx
        .sounds
        .register_pack(SoundPackEntry::from_pack_dir(&gr_dir).unwrap());
    let dedicated_remix = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "sounds.remix",
            json!({ "subject": "golden retriever", "instruction": "wearing a party hat" }),
        )
        .await;
    assert!(
        dedicated_remix.ok,
        "evicted variant row must not leak into dedicated catalog remix: {:?}",
        dedicated_remix.output
    );
    assert_eq!(dedicated_remix.output["pack_id"], "golden-retriever");
}


#[tokio::test]
async fn sounds_v3_model_first_ambiguous_miss_variant_jump_search_and_reconcile_preserve() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();

    // 1. Ambiguous broad subject "truck" returns `ambiguous_miss` with structured `dump-truck`
    //    candidate and does NOT blindly enqueue a generic creation job.
    let truck = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({ "subject": "truck", "lang": "en" }),
        )
        .await;
    assert!(truck.ok, "{:?}", truck.output);
    assert_eq!(truck.output["status"], "ambiguous_miss");
    assert!(truck.output["create_job"].is_null());
    let cands = truck.output["candidates"].as_array().unwrap();
    assert!(
        cands.iter().any(|c| c["id"] == "dump-truck" && c["category"] == "vehicles"),
        "expected dump-truck in structured candidates: {cands:?}"
    );

    // 1b. Compound multi-word animals ("sea lion", "sea horse", "guinea pig") whose second
    //     word matches an installed pack MUST return `cache_miss` (NEVER `ambiguous_miss`)
    //     with `"match": "partial_token"` and `create_job: null` so the model asks instead of
    //     auto-substituting `lion`/`horse`/`pig` or auto-creating a spurious pack.
    for (pack_id, title) in [("lion", "Lion"), ("horse", "Horse"), ("pig", "Pig")] {
        rt.ctx.sounds.register_pack(SoundPackEntry {
            id: pack_id.into(),
            subject: pack_id.into(),
            title: title.into(),
            titles: BTreeMap::from([("en".into(), title.into())]),
            category: Some("animals".into()),
            visual_path: format!("packs/{pack_id}/img1.jpg"),
            images: vec![crate::state::SoundImage::new(
                format!("{pack_id}-img-1"),
                format!("packs/{pack_id}/img1.jpg"),
            )],
            takes: vec![crate::state::SoundTake::new(
                format!("{pack_id}-take-1"),
                format!("packs/{pack_id}/t1.wav"),
            )],
            ..Default::default()
        });
        rt.ctx
            .pack_index
            .upsert(&crate::pack_index::PackRecord {
                canonical_id: pack_id.into(),
                subject: pack_id.into(),
                title: title.into(),
                aliases_en: pack_id.into(),
                category: "animals".into(),
                local_path: Some(format!("packs/{pack_id}")),
                ..Default::default()
            })
            .unwrap();
    }
    for (compound, expected_partial) in [
        ("sea lion", "lion"),
        ("sea horse", "horse"),
        ("guinea pig", "pig"),
    ] {
        let res = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "sounds.play",
                json!({ "subject": compound, "lang": "en" }),
            )
            .await;
        assert!(res.ok, "{compound}: {:?}", res.output);
        assert_eq!(
            res.output["status"], "cache_miss",
            "{compound} must return cache_miss, never ambiguous_miss: {:?}",
            res.output
        );
        assert!(res.output["create_job"].is_null());
        let cs = res.output["candidates"].as_array().unwrap();
        assert!(
            cs.iter()
                .any(|c| c["id"] == expected_partial && c["match"] == "partial_token"),
            "{compound} should tag {expected_partial} as partial_token: {cs:?}"
        );
    }

    // 2. Variant-label photo jump: asking for "Golden Retriever" jumps straight to photo index 1 in `dog`!
    rt.ctx.sounds.register_pack(SoundPackEntry {
        id: "dog".into(),
        subject: "dog".into(),
        title: "Dog".into(),
        titles: BTreeMap::from([("en".into(), "Dog".into())]),
        category: Some("animals".into()),
        visual_path: "packs/dog/img1.jpg".into(),
        images: vec![
            crate::state::SoundImage {
                variant_label: Some("Border Collie".into()),
                ..crate::state::SoundImage::new("dog-img-1", "packs/dog/img1.jpg")
            },
            crate::state::SoundImage {
                variant_label: Some("Golden Retriever".into()),
                ..crate::state::SoundImage::new("dog-img-2", "packs/dog/img2.jpg")
            },
        ],
        takes: vec![crate::state::SoundTake::new("dog-take-1", "packs/dog/t1.wav")],
        ..Default::default()
    });
    let retriever = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({ "subject": "Golden Retriever", "lang": "en" }),
        )
        .await;
    assert!(retriever.ok, "{:?}", retriever.output);
    assert_eq!(retriever.output["status"], "playing");
    assert_eq!(retriever.output["variant_matched"], true);
    assert_eq!(retriever.output["presentation"]["pack_id"], "dog");
    assert_eq!(retriever.output["presentation"]["image_index"], 1);
    assert_eq!(retriever.output["presentation"]["variant_label"], "Golden Retriever");

    // 3. `sounds.search` supports category + sort + source filters cleanly (<2 ms).
    let vehicles = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.search",
            json!({ "category": "vehicles", "sort": "alpha", "limit": 10 }),
        )
        .await;
    assert!(vehicles.ok, "{:?}", vehicles.output);
    let hits = vehicles.output["matches"].as_array().unwrap();
    assert!(hits.iter().all(|h| h["category"] == "vehicles"), "{hits:?}");
    assert!(hits.iter().any(|h| h["canonical_id"] == "dump-truck"));

    // 4. `reconcile_sound_packs` preserves localized aliases & normalized category without clobbering.
    let packs_dir = dir.path().join("disk-packs");
    let pack_dir = packs_dir.join("tractor");
    std::fs::create_dir_all(&pack_dir).unwrap();
    std::fs::write(pack_dir.join("visual.jpg"), b"fake").unwrap();
    std::fs::write(pack_dir.join("audio.wav"), b"fake").unwrap();
    std::fs::write(
        pack_dir.join("pack.toml"),
        r#"
schema_version = 2
canonical_id = "tractor"
category = "farm"
[titles]
en = "Tractor"
he = "טרקטור"
ru = "Трактор"
[aliases]
en = ["tractor", "farm tractor"]
he = ["טרקטור"]
ru = ["трактор"]
[[photos]]
file = "visual.jpg"
[[takes]]
file = "audio.wav"
duration_ms = 3200
"#,
    )
    .unwrap();
    rt.ctx.pack_index.sync_disk_packs(&packs_dir, &rt.ctx.sounds).unwrap();
    rt.ctx.reconcile_sound_packs(&packs_dir).unwrap();
    let row = rt.ctx.pack_index.get("tractor").unwrap().unwrap();
    assert!(row.aliases_he.contains("טרקטור"), "reconcile clobbered Hebrew alias: {:?}", row);
    assert_eq!(row.category, "animals", "legacy 'farm' must normalize cleanly");
    assert_eq!(row.duration_ms, 3200);
}


#[tokio::test]
async fn phase4_sounds_remix_roundtrip_and_privacy_negative_controls() {
    let dir = tempdir().unwrap();
    let packs_dir = dir.path().join("packs");
    let cat_dir = packs_dir.join("cat");
    std::fs::create_dir_all(&cat_dir).unwrap();
    let base_jpg = crate::sounds_pipeline::encode_solid_jpeg(1280, 800, [180, 140, 100], 82).unwrap();
    let base_wav = crate::sounds_pipeline::encode_pcm16_wav(&[400i16; 16_000], 16_000, 1);
    let visual_path = cat_dir.join("visual.jpg");
    let audio_path = cat_dir.join("audio.wav");
    std::fs::write(&visual_path, &base_jpg).unwrap();
    std::fs::write(&audio_path, &base_wav).unwrap();
    std::fs::write(
        cat_dir.join("pack.toml"),
        "schema_version = 2\nid = \"cat\"\nsubject = \"cat\"\ntitle = \"Cat\"\ncategory = \"animals\"\n\
         [[ photos ]]\nid = \"cat-img-1\"\nfile = \"visual.jpg\"\nsha256 = \"deadbeef\"\nauthor = \"Curated Artist\"\nsource = \"wikimedia\"\n\
         [[takes]]\nid = \"cat-take-1\"\npath = \"audio.wav\"\nduration_ms = 1000\n",
    )
    .unwrap();

    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.packs_dir = Some(packs_dir.clone());
    let rt = QuackRuntime::new(cfg).unwrap();

    // Install & play cat pack first (sync into SQLite FTS5 too).
    let entry = SoundPackEntry::from_pack_dir(&cat_dir).unwrap();
    assert_eq!(entry.images[0].provenance.as_deref(), Some("wikimedia"));
    rt.ctx.sounds.register_pack(entry);
    let _ = rt.ctx.pack_index.sync_disk_packs(&packs_dir, &rt.ctx.sounds);
    let play_res = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({ "subject": "cat" }),
        )
        .await;
    assert!(play_res.ok, "{:?}", play_res.output);

    // Positive remix: appends remix JPEG strictly under <packs_dir>/cat/photos/, preserves [[photos]] & sha256/author losslessly, and projects into FTS5 immediately.
    let remix_res = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "sounds.remix",
            json!({ "instruction": "put a birthday hat on the cat" }),
        )
        .await;
    assert!(remix_res.ok, "{:?}", remix_res.output);
    assert_eq!(remix_res.output["status"], "remixed");
    assert_eq!(remix_res.output["pack_id"], "cat");
    assert_eq!(remix_res.output["image_index"], 1);
    let remixed_path = PathBuf::from(remix_res.output["visual_path"].as_str().unwrap());
    assert!(remixed_path.is_file(), "remixed JPEG must exist on disk");
    assert!(
        remixed_path
            .canonicalize()
            .unwrap()
            .starts_with(cat_dir.canonicalize().unwrap().join("photos")),
        "remixed visual must live inside <packs_dir>/cat/photos/"
    );
    let updated_toml = std::fs::read_to_string(cat_dir.join("pack.toml")).unwrap();
    assert!(updated_toml.contains("photos/remix_"), "{updated_toml}");
    assert!(updated_toml.contains("[[photos]]"), "must preserve [[photos]] layout even from [[ photos ]]: {updated_toml}");
    assert!(updated_toml.contains("sha256 = \"deadbeef\""), "must preserve existing sha256: {updated_toml}");
    assert!(updated_toml.contains("author = \"Curated Artist\""), "must preserve existing author: {updated_toml}");
    assert!(
        updated_toml.contains("put a birthday hat on the cat"),
        "{updated_toml}"
    );
    // Active presentation carries exact bound provenance for Screen Eyes (no catalog index drift).
    let active_pres = rt.ctx.sounds.active().unwrap();
    assert!(
        crate::policy::is_trusted_non_personal_visual_provenance(
            active_pres.image_provenance.as_deref()
        ),
        "bound image_provenance must be trusted: {:?}",
        active_pres.image_provenance
    );
    // Pinning after remix must preserve [[ photos ]], sha256, author, and remixed entry losslessly.
    let _ = rt.ctx.sounds_pipeline.set_pinned("cat", true).unwrap();
    let pinned_toml = std::fs::read_to_string(cat_dir.join("pack.toml")).unwrap();
    assert!(pinned_toml.contains("pinned = true"), "{pinned_toml}");
    assert!(pinned_toml.contains("sha256 = \"deadbeef\""), "{pinned_toml}");
    assert!(pinned_toml.contains("author = \"Curated Artist\""), "{pinned_toml}");
    assert!(pinned_toml.contains("photos/remix_"), "{pinned_toml}");
    // Standalone secret tokens, embedded URLs, invisible-char obfuscated markers, and
    // space-separated phone numbers are stripped before cloud visual egress AND Live context.
    let scrubbed = crate::policy::sanitize_for_cloud_visual(
        "party hat token=topsecret123 (https://private.example/cam) +1 555 234 5678",
        &[],
    )
    .unwrap();
    assert_eq!(scrubbed, "party hat");
    let live_scrubbed = crate::policy::redact_live_context_text(
        "Hello to\u{200B}ken=secret999 call (555) 123 4567! world",
        120,
    );
    assert_eq!(live_scrubbed, "Hello call world");
    // Immediate FTS5 discovery of the new remix label without restart.
    let search_hits = rt.ctx.pack_index.search("birthday hat", 5).unwrap().matches;
    assert!(
        search_hits.iter().any(|h| h.canonical_id == "cat"),
        "FTS5 search must find new remix label immediately: {search_hits:?}"
    );
    let active = rt.ctx.sounds.active().unwrap();
    assert_eq!(active.image_index, 1);
    assert_eq!(
        active.variant_label.as_deref(),
        Some("put a birthday hat on the cat")
    );

    // Negative control 1: family-unsafe remix instruction is rejected by QuackPolicyPlugin.
    let unsafe_res = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "sounds.remix",
            json!({ "instruction": "make it bloody horror gore" }),
        )
        .await;
    assert!(!unsafe_res.ok, "unsafe remix instruction must be blocked");

    // Negative control 2: unattributed photo inside packs_dir (`provenance: None`) fails closed!
    let unattr_dir = packs_dir.join("unattributed-drop");
    std::fs::create_dir_all(&unattr_dir).unwrap();
    let unattr_img = unattr_dir.join("dropped.jpg");
    std::fs::write(&unattr_img, &base_jpg).unwrap();
    let unattr_pack = SoundPackEntry {
        id: "unattributed-drop".into(),
        subject: "unattributed-drop".into(),
        title: "Dropped".into(),
        visual_path: unattr_img.display().to_string(),
        images: vec![crate::state::SoundImage::new(
            "u-1",
            unattr_img.display().to_string(),
        )],
        takes: vec![crate::state::SoundTake::new(
            "u-t1",
            audio_path.display().to_string(),
        )],
        ..Default::default()
    };
    rt.ctx.sounds.register_pack(unattr_pack);
    let unattr_res = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "sounds.remix",
            json!({ "subject": "unattributed-drop", "instruction": "add stars" }),
        )
        .await;
    assert!(
        !unattr_res.ok,
        "missing provenance inside packs_dir must fail closed"
    );

    // Negative control 2: personal photo outside packs_dir is strictly rejected by privacy provenance lock.
    let personal_dir = dir.path().join("photos-cache");
    std::fs::create_dir_all(&personal_dir).unwrap();
    let personal_photo = personal_dir.join("family-beach.jpg");
    std::fs::write(&personal_photo, &base_jpg).unwrap();
    let mut bad_img = crate::state::SoundImage::new(
        "leak-img-1",
        personal_photo.display().to_string(),
    );
    bad_img.provenance = Some("photo-frame-icloud".into());
    let bad_pack = SoundPackEntry {
        id: "leak-test".into(),
        subject: "leak-test".into(),
        title: "Leak Test".into(),
        visual_path: personal_photo.display().to_string(),
        images: vec![bad_img],
        takes: vec![crate::state::SoundTake::new(
            "leak-take-1",
            audio_path.display().to_string(),
        )],
        ..Default::default()
    };
    rt.ctx.sounds.register_pack(bad_pack);
    let leak_res = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "sounds.remix",
            json!({ "subject": "leak-test", "instruction": "add a rainbow" }),
        )
        .await;
    assert!(
        !leak_res.ok,
        "personal Photo Frame path must be blocked from cloud remix egress"
    );
}


#[tokio::test]
async fn phase4_sounds_play_ambient_bed_and_close_work_cleanly() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();

    let res = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({ "subject": "duck", "ambient_bed": "thunder" }),
        )
        .await;
    assert!(res.ok, "{:?}", res.output);
    assert_eq!(res.output["status"], "playing");
    assert_eq!(res.output["ambient_bed"], "rain");
    assert!(rt.ctx.ambient.state().active);
    assert_eq!(rt.ctx.ambient.state().preset_id.as_deref(), Some("rain"));
    assert_eq!(
        rt.ctx.sounds.active().unwrap().ambient_bed.as_deref(),
        Some("rain")
    );

    let close_res = rt
        .invoke(CallerPrincipal::FamilyVoice, "sounds.close", json!({}))
        .await;
    assert!(close_res.ok, "{:?}", close_res.output);
    assert_eq!(close_res.output["stopped_sound"], true);
    assert_eq!(close_res.output["stopped_ambient"], true);
    assert!(!rt.ctx.ambient.state().active);

    // Presentation-owned ambient teardown: `stop_if_owner(stale_pid)` MUST NOT kill an
    // independent user-started ambient stream, while `app.open` stops a Sound-owned bed.
    let _ = rt.ctx.ambient.start("ocean", None, false, 1000).unwrap();
    assert!(!rt.ctx.ambient.stop_if_owner(999_999));
    assert!(rt.ctx.ambient.state().active);

    let play2 = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({ "subject": "duck", "ambient_bed": "rain" }),
        )
        .await;
    assert!(play2.ok, "{:?}", play2.output);
    assert!(rt.ctx.ambient.state().active);
    let pid_before_nav = rt.ctx.sessions.current_presentation_id();
    let nav = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "app.open",
            json!({ "app": "clock" }),
        )
        .await;
    assert!(nav.ok, "{:?}", nav.output);
    assert!(!rt.ctx.ambient.state().active, "app.open must stop sound-owned ambient bed");
    assert!(
        rt.ctx.sessions.current_presentation_id() > pid_before_nav,
        "app.open must advance presentation fence so in-flight remixes cannot reopen Sounds"
    );
}

