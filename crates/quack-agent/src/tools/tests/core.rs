// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

#[tokio::test]
async fn focus_tools_work_for_voice_and_mcp() {
    let dir = tempdir().unwrap();
    let runtime = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
    for (alias, mode, quiet, sleep) in [
        (" dnd ", "do_not_disturb", true, false),
        ("bedtime", "sleep", true, true),
        ("none", "off", false, false),
    ] {
        let expected = json!({ "mode": mode, "quiet": quiet, "sleep": sleep });
        let result = runtime.invoke(CallerPrincipal::FamilyVoice, "focus_set", json!({"mode": alias})).await;
        assert!(result.ok, "{}", result.output);
        assert_eq!(result.output, expected);
        let result = runtime.invoke(CallerPrincipal::ExternalMcp, "focus.get", json!({})).await;
        assert!(result.ok, "{}", result.output);
        assert_eq!(result.output, expected);
        let result = runtime.invoke(CallerPrincipal::ExternalMcp, "settings.get", json!({})).await;
        assert_eq!(result.output["settings"]["focus_mode"], mode);
        assert_eq!(result.output["settings"]["night_mode"], sleep);
    }
    let invalid = runtime.invoke(CallerPrincipal::FamilyVoice, "focus.set", json!({"mode": "unknown"})).await;
    assert!(!invalid.ok);
    assert_eq!(runtime.ctx.settings.get().focus_mode, FocusMode::Off);
    assert!(runtime.prompt_preview(None).contains(r#"device_control(action="focus", mode="#));
}


#[tokio::test]
async fn invalid_conversation_end_reason_preserves_the_live_turn_and_resume_token() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
    let turn = rt.ctx.sessions.begin_turn();
    rt.ctx.sessions.set_resume_token("keep-this-token");
    for reason in [json!("goodbye"), json!(""), json!(false), Value::Null] {
        let end = rt.invoke(CallerPrincipal::FamilyVoice, "conversation_end", json!({"reason": reason})).await;
        assert!(!end.ok);
        assert_eq!(end.output["code"], "quack.tool.invalid_input");
        assert!(!rt.ctx.is_conversation_ended(turn));
        assert_eq!(rt.ctx.effective_resume_token().as_deref(), Some("keep-this-token"));
    }
}


#[tokio::test]
async fn web_search_provider_failure_is_distinct_from_invalid_input() {
    let dir = tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.web_search_provider = Some(Arc::new(crate::web_search::FixtureWebSearchProvider::new([])));
    let rt = QuackRuntime::new(cfg).unwrap();
    let result = rt.invoke(CallerPrincipal::FamilyVoice, "web_search", json!({"query":"today's hours"})).await;
    assert!(!result.ok);
    assert_eq!(result.output["code"], "quack.tool.web_search_provider");
    assert_eq!(result.output["category"], ErrorCategory::Unavailable.to_string());
    let empty = rt.invoke(CallerPrincipal::FamilyVoice, "web_search", json!({"query":" "})).await;
    assert!(!empty.ok);
    assert_eq!(empty.output["code"], "quack.tool.invalid_input");
}


#[tokio::test]
async fn conversation_end_clears_resume_token_clock_now_and_sounds_v2_tools() {
    let dir = tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.locale = LocaleConfig {
        ui_language: "he".into(),
        spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
        follow_spoken_language: true,
    };
    let rt = QuackRuntime::new(cfg).unwrap();

    // 1. Prompt dynamically renders configured locale.
    let prompt = rt.prompt_preview_cached(None);
    assert!(prompt.contains("Hebrew (עברית)"));
    assert!(prompt.contains("Russian (Русский)"));

    // 2. clock_now works under FamilyVoice and returns local time fields.
    let now = rt
        .invoke(CallerPrincipal::FamilyVoice, "clock_now", json!({}))
        .await;
    assert!(now.ok, "{:?}", now.output);
    assert!(now.output["local_iso"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(now.output["time_24h"].as_str().is_some_and(|s| s.contains(':')));

    // 3. conversation_end works under FamilyVoice and clears saved ResumeToken!
    rt.ctx.sessions.set_resume_token("stale-duck-handle");
    assert_eq!(
        rt.ctx.effective_resume_token().as_deref(),
        Some("stale-duck-handle")
    );
    let end = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "conversation_end",
            json!({ "reason": "done" }),
        )
        .await;
    assert!(end.ok, "{:?}", end.output);
    assert_eq!(end.output["conversation_ended"], true);
    assert_eq!(end.output["resume_token_cleared"], true);
    assert!(rt.ctx.effective_resume_token().is_none());

    // 4. sounds.play("cat") NEVER substitutes "lion" and does NOT auto-create by default;
    //    explicit `auto_create: true` still enqueues cat creation.
    let cat = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds_play",
            json!({ "subject": "cat" }),
        )
        .await;
    assert!(cat.ok, "{:?}", cat.output);
    assert_eq!(cat.output["status"], "cache_miss");
    assert!(cat.output["create_job"].is_null());

    let cat_create = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds_play",
            json!({ "subject": "cat", "auto_create": true }),
        )
        .await;
    assert!(cat_create.ok, "{:?}", cat_create.output);
    assert_eq!(cat_create.output["status"], "cache_miss");
    assert!(cat_create.output["create_job"]["job"]["job_id"].is_string());

    // 5. sounds.play from Sounds Grid + sounds.close returns cleanly to "sounds", NOT "clock"!
    let _ = rt.ctx.settings.set_active_app("sounds");
    let duck = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "sounds.play",
            json!({ "subject": "duck" }),
        )
        .await;
    assert!(duck.ok, "{:?}", duck.output);
    assert_eq!(duck.output["presentation"]["title"], "ברווז");
    assert!(
        matches!(
            duck.output["presentation"]["subtitle"].as_str(),
            Some("" | "Mallard call")
        ),
        "unexpected duck subtitle after randomized first-play selection: {:?}",
        duck.output["presentation"]["subtitle"]
    );
    assert_eq!(duck.output["presentation"]["parent_surface"], "sounds");

    let closed = rt
        .invoke(CallerPrincipal::TouchUi, "sounds.close", json!({}))
        .await;
    assert!(closed.ok, "{:?}", closed.output);
    assert_eq!(closed.output["return_surface"], "sounds");
    assert_eq!(closed.output["active_app"], "sounds");
    assert_eq!(rt.ctx.settings.get().active_app, "sounds");

    // 6. sounds.different on a single-take pack ("jet") auto-enqueues a new-take creation job!
    let _ = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "sounds.play",
            json!({ "subject": "jet" }),
        )
        .await;
    let diff = rt
        .invoke(CallerPrincipal::TouchUi, "sounds.different", json!({}))
        .await;
    assert!(diff.ok, "{:?}", diff.output);
    assert_eq!(diff.output["needs_create"], true);
    assert_eq!(diff.output["creating_new_take"], true);
    assert!(diff.output["create_job"]["job"]["job_id"].is_string());
}


#[test]
fn offline_volume_mention_does_not_mutate_settings() {
    assert!(route_utterance_to_tool("I was reading volume 7", false).is_none());
}


#[test]
fn a_timer_mention_is_not_permission_to_start_a_default_countdown() {
    for phrase in [
        "Is my timer running?", "I left the timer by the stove", "Cancel my timer",
        "Set a timer", "Don't set a timer for three minutes", "Set a timer for 0 minutes",
        "Set a timer for 1.5 hours", "Start a timer for 3 minutes, no make it four",
        "תבטל את הטיימר", "כמה זמן נשאר בטיימר", "Отмени таймер", "Таймер уже закончился",
        "Don't cancel the kitchen timer", "Cancel the kitchen timer", "My kitchen timer was loud",
        "בטל טיימר למטבח", "Отмени кухонный таймер", "Таймер на кухне уже закончился",
    ] {
        assert!(route_utterance_to_tool(phrase, false).is_none(),
            "a timer mention reached an unrelated tool for {phrase}");
    }
    for (phrase, duration) in [
        ("Start a seven minute timer",420), ("Set a timer for 2 hours",7200),
        ("Set a timer for 42 seconds",42), ("תפעיל טיימר לארבע דקות",240),
        ("Поставь таймер на восемь секунд",8),
    ] {
        let (tool, args) = route_utterance_to_tool(phrase, false).unwrap();
        assert_eq!(tool, "timer.set");
        assert_eq!(args["duration_secs"], duration);
    }
}


#[tokio::test]
async fn cancellation_only_targets_a_unique_countdown_and_never_undo_or_a_light() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
    let caller = CallerPrincipal::MaintainerCli;
    let changed = rt.invoke(caller, "settings.patch", json!({"night_mode":true})).await;
    assert!(changed.ok);
    for (text, label) in [
        ("Отмени таймер", None), ("Cancel the kitchen timer", Some("kitchen")),
        ("בטל את הטיימר למטבח", Some("מטבח")), ("תבטל את הטיימר", None),
        ("Отмени кухонный таймер", Some("кухонный")), ("Cancel my timer", None),
    ] {
        let t = rt.ctx.timers.set(240, label.map(str::to_owned)).unwrap();
        let r = rt.invoke(caller, "agent.turn", json!({"text":text})).await;
        let calls = r.output["tool_calls"].as_array().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["name"], "timer.cancel");
        assert_eq!(calls[0]["arguments"]["id"], t.id);
        assert_eq!(calls[0]["ok"], true);
        assert!(rt.ctx.timers.list().is_empty());
        assert!(rt.ctx.settings.get().night_mode);
    }
    for _ in 0..2 { rt.ctx.timers.set(300, Some("kitchen".into())).unwrap(); }
    for text in ["Cancel the kitchen timer", "Отмени таймер", "Cancel the oven timer", "Don't cancel the kitchen timer"] {
        let r = rt.invoke(caller, "agent.turn", json!({"text":text})).await;
        assert_eq!(r.output["tool_calls"], json!([]));
        assert_eq!(rt.ctx.timers.list().len(), 2);
        assert!(rt.ctx.settings.get().night_mode);
    }
}


#[tokio::test]
async fn display_orientation_tools_and_settings_patch_work() {
    let dir = tempfile::tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();

    let initial = rt
        .invoke(CallerPrincipal::TouchUi, "display.orientation_get", json!({}))
        .await;
    assert!(initial.ok, "{:?}", initial.output);
    assert_eq!(initial.output["mode"], "auto");
    assert_eq!(initial.output["active_stance"], "landscape");

    for principal in [CallerPrincipal::FamilyVoice, CallerPrincipal::TouchUi] {
        for (tool, args) in [
            ("display_orientation_set", json!({"mode": "portrait"})),
            ("settings.patch", json!({"orientation_mode": "landscape"})),
        ] {
            let denied = rt.invoke(principal, tool, args).await;
            assert!(!denied.ok, "{tool}: {:?}", denied.output);
            assert_eq!(denied.output["code"], "quack.policy.principal_denied");
        }
        assert!(!rt.list_tools(principal).iter().any(|t| t.name() == "display.orientation_set"));
    }
    assert_eq!(rt.ctx.settings.get().orientation_mode, OrientationMode::Auto);

    let portrait = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "display_orientation_set",
            json!({ "mode": "portrait" }),
        )
        .await;
    assert!(portrait.ok, "{:?}", portrait.output);
    assert_eq!(portrait.output["mode"], "portrait");
    assert_eq!(rt.ctx.settings.get().orientation_mode, OrientationMode::Portrait);

    let patched = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "settings.patch",
            json!({ "orientation_mode": "landscape" }),
        )
        .await;
    assert!(patched.ok, "{:?}", patched.output);
    assert_eq!(rt.ctx.settings.get().orientation_mode, OrientationMode::Landscape);

    assert!(!rt.invoke(CallerPrincipal::TouchUi, "settings.undo", json!({})).await.ok);
    let undone = rt
        .invoke(CallerPrincipal::MaintainerCli, "settings.undo", json!({}))
        .await;
    assert!(undone.ok, "{:?}", undone.output);
    assert_eq!(rt.ctx.settings.get().orientation_mode, OrientationMode::Portrait);

    let back_auto = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "display.orientation_set",
            json!({ "mode": "auto" }),
        )
        .await;
    assert!(back_auto.ok, "{:?}", back_auto.output);
    assert_eq!(rt.ctx.settings.get().orientation_mode, OrientationMode::Auto);
}


#[tokio::test]
async fn wake_tools_enforce_four_slot_cap_sensitivity_undo_and_language_hint() {
    use crate::state::{WakeEnrollSnapshot, WakeModelSummary, WakeToolBackend};
    use std::sync::Mutex;

    struct MockWakeBackend {
        models: Mutex<Vec<WakeModelSummary>>,
        enrolling: Mutex<bool>,
    }
    impl WakeToolBackend for MockWakeBackend {
        fn list_models(&self, active_ids: &[String]) -> Vec<WakeModelSummary> {
            self.models
                .lock()
                .unwrap()
                .iter()
                .cloned()
                .map(|mut m| {
                    m.active = active_ids.iter().any(|a| a == &m.id);
                    m
                })
                .collect()
        }
        fn enroll_start(
            &self,
            phrase: Option<String>,
            language_hint: Option<String>,
            _append_to_id: Option<String>,
        ) -> Result<WakeEnrollSnapshot, String> {
            *self.enrolling.lock().unwrap() = true;
            Ok(WakeEnrollSnapshot {
                active: true,
                stage: "recording".into(),
                id: "quack_he".into(),
                phrase: phrase.unwrap_or_else(|| "היי קוואק".into()),
                language_hint,
                takes_required: 4,
                ..Default::default()
            })
        }
        fn enroll_status(&self) -> WakeEnrollSnapshot {
            let active = *self.enrolling.lock().unwrap();
            WakeEnrollSnapshot {
                active,
                stage: if active {
                    "recording".into()
                } else {
                    "idle".into()
                },
                ..Default::default()
            }
        }
        fn enroll_cancel(&self) -> WakeEnrollSnapshot {
            *self.enrolling.lock().unwrap() = false;
            self.enroll_status()
        }
        fn delete_model(&self, id: &str) -> Result<bool, String> {
            let mut g = self.models.lock().unwrap();
            let before = g.len();
            g.retain(|m| m.id != id || m.read_only);
            Ok(g.len() < before)
        }
    }

    let dir = std::env::temp_dir().join(format!(
        "quack-wake-tools-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut cfg = QuackRuntimeConfig::new(dir.clone());
    cfg.locale = LocaleConfig {
        ui_language: "en".into(),
        spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
        follow_spoken_language: true,
    };
    let rt = QuackRuntime::new(cfg).unwrap();
    rt.ctx.attach_wake_backend(Arc::new(MockWakeBackend {
        models: Mutex::new(vec![
            WakeModelSummary {
                id: "hey_quack".into(),
                phrase: "Hey Quack".into(),
                engine: "micro_wake_word".into(),
                language_hint: Some("en".into()),
                active: true,
                user_recorded: false,
                voice_clusters: 0,
                read_only: true,
            },
            WakeModelSummary {
                id: "quack_he".into(),
                phrase: "היי קוואק".into(),
                engine: "whisper_wake".into(),
                language_hint: Some("he".into()),
                active: false,
                user_recorded: true,
                voice_clusters: 2,
                read_only: false,
            },
        ]),
        enrolling: Mutex::new(false),
    }));

    // 1. Set 2 concurrent active wake words.
    let set_ok = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "wake.set_active",
            json!({ "ids": ["hey_quack", "quack_he"] }),
        )
        .await;
    assert!(set_ok.ok, "{:?}", set_ok.output);
    assert_eq!(rt.ctx.settings.get().active_wake_words, vec!["hey_quack", "quack_he"]);

    // 2. Reject unknown/unavailable wake word IDs cleanly without mutating settings,
    //    and reject >4 active wake words cleanly.
    let unknown = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "wake.set_active",
            json!({ "ids": ["okay_alfred"] }),
        )
        .await;
    assert!(!unknown.ok, "unknown wake ID must be rejected cleanly");
    assert!(
        unknown.output.to_string().contains("hey_quack"),
        "rejection should list available IDs: {:?}",
        unknown.output
    );
    assert_eq!(rt.ctx.settings.get().active_wake_words, vec!["hey_quack", "quack_he"]);

    let too_many = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "wake.set_active",
            json!({ "ids": ["a", "b", "c", "d", "e"] }),
        )
        .await;
    assert!(!too_many.ok);

    // 3. Sensitivity & Undo.
    let sens = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "wake_set_sensitivity",
            json!({ "sensitivity": "more" }),
        )
        .await;
    assert!(sens.ok);
    assert_eq!(rt.ctx.settings.get().wake_sensitivity, "more");
    let undone = rt.invoke(CallerPrincipal::TouchUi, "settings.undo", json!({})).await;
    assert!(undone.ok);
    assert_eq!(rt.ctx.settings.get().wake_sensitivity, "normal");

    // 4. Enrollment lifecycle + wake.list + wake.delete.
    let started = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "wake.enroll_start",
            json!({ "phrase": "היי קוואק", "language": "he" }),
        )
        .await;
    assert!(started.ok);
    assert_eq!(started.output["stage"], "recording");
    let cancelled = rt.invoke(CallerPrincipal::TouchUi, "wake.enroll_cancel", json!({})).await;
    assert!(cancelled.ok);
    assert_eq!(cancelled.output["stage"], "idle");

    let listed = rt.invoke(CallerPrincipal::ExternalMcp, "wake.list", json!({})).await;
    assert!(listed.ok);
    assert_eq!(listed.output["models"].as_array().unwrap().len(), 2);
    assert_eq!(listed.output["active"], json!(["hey_quack", "quack_he"]));
    assert_eq!(listed.output["wake_chime"], json!(true));
    assert_eq!(listed.output["thinking_chime"], true);
    assert_eq!(listed.output["conversation_end_chime"], false);

    // All three feedback settings are visible in wake.list and undo as a single patch.
    let patched = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "settings.patch",
            json!({ "wake_chime": false, "thinking_chime": false, "conversation_end_chime": true }),
        )
        .await;
    assert!(patched.ok);
    let updated = rt.invoke(CallerPrincipal::ExternalMcp, "wake.list", json!({})).await;
    for settings in [&patched.output["settings"], &updated.output] {
        assert_eq!(settings["wake_chime"], false);
        assert_eq!(settings["thinking_chime"], false);
        assert_eq!(settings["conversation_end_chime"], true);
    }
    let undone_chime = rt.invoke(CallerPrincipal::TouchUi, "settings.undo", json!({})).await;
    assert!(undone_chime.ok);
    let restored = rt.ctx.settings.get();
    assert!(restored.wake_chime);
    assert!(restored.thinking_chime);
    assert!(!restored.conversation_end_chime);

    // Even if persisted settings contain a stale/unavailable ID (split-brain), wake.list
    // aligns `active` with the backend's actual active models.
    rt.ctx
        .settings
        .patch(SettingsPatch {
            active_wake_words: Some(vec!["stale_missing".into()]),
            ..Default::default()
        })
        .unwrap();
    let listed_stale = rt.invoke(CallerPrincipal::ExternalMcp, "wake.list", json!({})).await;
    assert!(listed_stale.ok);
    assert_eq!(listed_stale.output["active"], json!([]));

    let deleted = rt
        .invoke(CallerPrincipal::TouchUi, "wake.delete", json!({ "id": "quack_he" }))
        .await;
    assert!(deleted.ok);
    assert_eq!(deleted.output["deleted"], true);

    // 5. Soft opening-language bias from wake_language_hint.
    let prompt_he = rt.prompt_preview_with_wake_hint(None, Some("he"));
    assert!(prompt_he.contains("Hebrew"), "{prompt_he}");
    assert_eq!(rt.ctx.language_for_transcript_with_hint("", Some("ru")), "ru");
    assert_eq!(rt.ctx.language_for_transcript_with_hint("שלום", Some("en")), "he");

    // 6. When no wake_backend is attached (offline/unit-test runtime), preserve existing
    //    settings-only wake.set_active and wake.list behavior.
    let bare_dir = dir.join("bare");
    let bare_rt = QuackRuntime::new(QuackRuntimeConfig::new(bare_dir)).unwrap();
    let bare_set = bare_rt
        .invoke(
            CallerPrincipal::TouchUi,
            "wake.set_active",
            json!({ "ids": ["hey_quack"] }),
        )
        .await;
    assert!(bare_set.ok, "{:?}", bare_set.output);
    let bare_list = bare_rt
        .invoke(CallerPrincipal::ExternalMcp, "wake.list", json!({}))
        .await;
    assert!(bare_list.ok);
    assert_eq!(bare_list.output["active"], json!(["hey_quack"]));

    // 7. Zero-training custom wake phrases (EN + HE + RU) via `wake.set_phrases`.
    let set_phrases = bare_rt
        .invoke(
            CallerPrincipal::TouchUi,
            "wake.set_phrases",
            json!({ "phrases": ["Computer", "שלום קוואק", "Привет Квак"] }),
        )
        .await;
    assert!(set_phrases.ok, "{:?}", set_phrases.output);
    assert_eq!(
        bare_rt.ctx.settings.get().custom_wake_phrases,
        vec!["Computer", "שלום קוואק", "Привет Квак"]
    );
    let listed_phrases = bare_rt
        .invoke(CallerPrincipal::ExternalMcp, "wake.list", json!({}))
        .await;
    assert_eq!(
        listed_phrases.output["custom_phrases"],
        json!(["Computer", "שלום קוואק", "Привет Квак"])
    );
    // Reject > 4 custom phrases and too-short entries.
    let too_many = bare_rt
        .invoke(
            CallerPrincipal::TouchUi,
            "wake.set_phrases",
            json!({ "phrases": ["One", "Two", "Three", "Four", "Five"] }),
        )
        .await;
    assert!(!too_many.ok);
    let clear_phrases = bare_rt
        .invoke(
            CallerPrincipal::TouchUi,
            "wake.set_phrases",
            json!({ "phrases": [] }),
        )
        .await;
    assert!(clear_phrases.ok);
    assert!(bare_rt.ctx.settings.get().custom_wake_phrases.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}


#[tokio::test]
async fn settings_patch_and_undo_accent_preset() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();

    let initial = rt
        .invoke(CallerPrincipal::TouchUi, "settings.get", json!({}))
        .await;
    assert!(initial.ok, "{:?}", initial.output);
    assert_eq!(initial.output["settings"]["accent"], "citrus");

    let patched_palette = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "settings.patch",
            json!({ "palette": "alabaster" }),
        )
        .await;
    assert!(patched_palette.ok, "{:?}", patched_palette.output);
    assert_eq!(patched_palette.output["settings"]["accent"], "alabaster");

    let status_pal = rt
        .invoke(CallerPrincipal::TouchUi, "device.status", json!({}))
        .await;
    assert!(status_pal.ok, "{:?}", status_pal.output);
    assert_eq!(status_pal.output["accent"], "alabaster");
    assert_eq!(status_pal.output["palette"], "alabaster");

    let patched = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "settings.patch",
            json!({ "accent": "glacier" }),
        )
        .await;
    assert!(patched.ok, "{:?}", patched.output);
    assert_eq!(patched.output["settings"]["accent"], "glacier");

    let status = rt
        .invoke(CallerPrincipal::TouchUi, "device.status", json!({}))
        .await;
    assert!(status.ok, "{:?}", status.output);
    assert_eq!(status.output["accent"], "glacier");
    assert_eq!(status.output["palette"], "lagoon");

    let bad = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "settings.patch",
            json!({ "accent": "purple" }),
        )
        .await;
    assert!(!bad.ok);

    let undone_once = rt
        .invoke(CallerPrincipal::TouchUi, "settings.undo", json!({}))
        .await;
    assert!(undone_once.ok, "{:?}", undone_once.output);
    assert_eq!(undone_once.output["settings"]["accent"], "alabaster");

    let undone = rt
        .invoke(CallerPrincipal::TouchUi, "settings.undo", json!({}))
        .await;
    assert!(undone.ok, "{:?}", undone.output);
    assert_eq!(undone.output["settings"]["accent"], "citrus");
}


#[tokio::test]
async fn app_open_accepts_games_alias_for_play() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();

    let opened = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "app.open",
            json!({ "app": "games" }),
        )
        .await;
    assert!(opened.ok, "{:?}", opened.output);
    assert_eq!(opened.output["active_app"], "play");

    let opened_play = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "app.open",
            json!({ "app": "play" }),
        )
        .await;
    assert!(opened_play.ok, "{:?}", opened_play.output);
    assert_eq!(opened_play.output["active_app"], "play");
}


#[tokio::test]
async fn jobs_dismiss_and_clear_work_via_runtime_and_voice_facade() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
    rt.ctx.jobs.register("j1", "sounds.create", "Rooster", "Queued", 0.1, 1);
    rt.ctx.jobs.mark_ready("j1", "rooster");
    rt.ctx.jobs.register("j2", "sounds.create", "Cat", "Queued", 0.1, 2);
    rt.ctx.jobs.mark_failed("j2", "net");
    rt.ctx.jobs.register("j3", "sounds.create", "Owl", "Running", 0.4, 3);
    rt.ctx.jobs.update_stage("j3", JobStatus::Running, "Generating", 0.4);

    let (tool_dismiss, args_dismiss) = crate::voice_facade::resolve_voice_facade_call(
        "jobs",
        json!({ "action": "dismiss", "job_id": "j1" }),
    )
    .unwrap();
    assert_eq!(tool_dismiss, "jobs.dismiss");
    let res = rt
        .invoke(CallerPrincipal::FamilyVoice, &tool_dismiss, args_dismiss)
        .await;
    assert!(res.ok, "{:?}", res.output);
    assert_eq!(res.output["dismissed"], true);
    assert!(rt.ctx.jobs.get("j1").is_none());

    let (tool_clear, args_clear) = crate::voice_facade::resolve_voice_facade_call(
        "jobs",
        json!({ "action": "clear" }),
    )
    .unwrap();
    assert_eq!(tool_clear, "jobs.clear");
    let cleared = rt
        .invoke(CallerPrincipal::FamilyVoice, &tool_clear, args_clear)
        .await;
    assert!(cleared.ok, "{:?}", cleared.output);
    assert_eq!(cleared.output["cleared"], 1);
    assert!(rt.ctx.jobs.get("j2").is_none());
    assert!(rt.ctx.jobs.get("j3").is_some(), "active job stays after clear");
}


#[test]
fn runtime_syncs_declarative_locale_into_default_settings_and_preserves_custom_override() {
    let dir = tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.locale = LocaleConfig {
        ui_language: "en".into(),
        spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
        follow_spoken_language: true,
    };
    let rt = QuackRuntime::new(cfg).unwrap();
    assert_eq!(
        rt.ctx.settings.get().locale.spoken_languages,
        vec!["en", "he", "ru"],
        "default settings.json locale must inherit declarative quack.toml locale"
    );
    assert_eq!(
        rt.ctx.locale.read().unwrap().spoken_languages,
        vec!["en", "he", "ru"]
    );

    // User customizes locale via settings.patch -> subsequent boot preserves custom override.
    let custom = LocaleConfig {
        ui_language: "he".into(),
        spoken_languages: vec!["he".into(), "en".into()],
        follow_spoken_language: true,
    };
    rt.ctx
        .settings
        .patch(SettingsPatch {
            locale: Some(custom.clone()),
            ..Default::default()
        })
        .unwrap();
    drop(rt);

    let mut cfg2 = QuackRuntimeConfig::new(dir.path());
    cfg2.locale = LocaleConfig {
        ui_language: "en".into(),
        spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
        follow_spoken_language: true,
    };
    let rt2 = QuackRuntime::new(cfg2).unwrap();
    assert_eq!(rt2.ctx.settings.get().locale, custom);
    assert_eq!(*rt2.ctx.locale.read().unwrap(), custom);
}


#[tokio::test]
async fn runtime_timer_survives_restart_and_fires_on_schedule() {
    let dir = tempdir().unwrap();
    let rt1 = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();

    let created = rt1
        .invoke(
            CallerPrincipal::FamilyVoice,
            "timer.set",
            json!({ "duration_secs": 90, "label": "Pasta" }),
        )
        .await;
    assert!(created.ok, "{:?}", created.output);
    let timer_id = created.output["timer"]["id"].as_str().unwrap().to_string();
    let fires_at_str = created.output["timer"]["fires_at"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(timer_id, "timer-1");
    drop(rt1);

    // Reconstruct QuackRuntime on the same data_dir (simulating Restart Quack / reboot).
    let rt2 = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
    let listed = rt2
        .invoke(CallerPrincipal::FamilyVoice, "timer.list", json!({}))
        .await;
    assert!(listed.ok, "{:?}", listed.output);
    let timers = listed.output["timers"].as_array().unwrap();
    assert_eq!(timers.len(), 1);
    assert_eq!(timers[0]["id"], "timer-1");
    assert_eq!(timers[0]["label"], "Pasta");
    assert_eq!(timers[0]["duration_secs"], 90);
    assert_eq!(timers[0]["fires_at"], fires_at_str);

    // Next timer continues monotonic sequence after restart.
    let second = rt2
        .invoke(
            CallerPrincipal::FamilyVoice,
            "timer.set",
            json!({ "duration_secs": 300, "label": "Bread" }),
        )
        .await;
    assert!(second.ok, "{:?}", second.output);
    assert_eq!(second.output["timer"]["id"], "timer-2");

    // Firing time arrives -> Pasta timer drains cleanly on schedule while Bread remains active.
    let fires_at = chrono::DateTime::parse_from_rfc3339(&fires_at_str)
        .unwrap()
        .with_timezone(&Utc);
    let due = rt2.ctx.timers.take_due_at(fires_at);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].id, "timer-1");
    assert_eq!(due[0].label, "Pasta");
    assert_eq!(rt2.ctx.timers.list().len(), 1);
    assert_eq!(rt2.ctx.timers.list()[0].id, "timer-2");
}


#[tokio::test]
async fn web_search_tool_redacts_query_from_traces_and_sounds_stop_competing_media() {
    use crate::web_search::{FixtureWebSearchProvider, WebSearchSource};

    let dir = tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.allow_media_fixtures = true;
    cfg.web_search_provider = Some(Arc::new(FixtureWebSearchProvider::single(
        "Everest is 8,849 meters tall.",
        vec![WebSearchSource {
            title: "Everest".into(),
            url: "https://example.org/everest".into(),
        }],
    )));
    let rt = QuackRuntime::new(cfg).unwrap();
    assert!(rt.web_search_configured());

    // 1. web.search executes cleanly and never leaks raw search queries into diagnostic traces.
    let secret_query = "private household query phrase";
    let res = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "web.search",
            json!({ "query": secret_query, "lang": "en" }),
        )
        .await;
    assert!(res.ok, "{:?}", res.output);
    assert_eq!(res.output["status"], "ok");
    assert_eq!(res.output["answer"], "Everest is 8,849 meters tall.");
    assert_eq!(res.output["sources"][0]["url"], "https://example.org/everest");

    let trace_entry = rt.voice_tool_trace(&res, 10);
    assert_eq!(trace_entry.tool, "web.search");
    assert_eq!(trace_entry.action_summary.as_deref(), Some("search"));
    assert_eq!(trace_entry.status.as_deref(), Some("ok"));
    let turn_res = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "agent.turn",
            json!({ "text": format!("Search the web for {secret_query}") }),
        )
        .await;
    assert!(turn_res.ok, "{:?}", turn_res.output);
    let snap = serde_json::to_value(rt.ctx.traces.snapshot(4)).unwrap();
    assert!(!snap.to_string().contains(secret_query));
    assert!(!snap.to_string().contains("Everest is 8,849 meters tall."));

    // 2. sounds.play, sounds.replay, and sounds.different stop competing YouTube/music playback.
    let two_take_pack = SoundPackEntry {
        id: "bell".into(),
        subject: "bell".into(),
        title: "Bell".into(),
        titles: BTreeMap::new(),
        qualifier: None,
        visual_path: "packs/bell/cover.jpg".into(),
        images: vec![],
        takes: vec![
            crate::state::SoundTake {
                id: "bell-take-1".into(),
                path: "packs/bell/take1.ogg".into(),
                labels: BTreeMap::new(),
                duration_ms: 800,
                generated: false,
                provenance: None,
                image_id: None,
            },
            crate::state::SoundTake {
                id: "bell-take-2".into(),
                path: "packs/bell/take2.ogg".into(),
                labels: BTreeMap::new(),
                duration_ms: 900,
                generated: false,
                provenance: None,
                image_id: None,
            },
        ],
        generated: false,
        pinned: false,
        ..Default::default()
    };
    rt.ctx.sounds.register_pack(two_take_pack);

    let yt1 = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.play",
            json!({ "query": "lullaby" }),
        )
        .await;
    assert!(yt1.ok, "{:?}", yt1.output);
    assert_eq!(
        rt.ctx.youtube.playback_state().status,
        crate::youtube::YouTubeStatus::Playing
    );

    let play_s = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({ "subject": "bell" }),
        )
        .await;
    assert!(play_s.ok, "{:?}", play_s.output);
    assert_eq!(
        rt.ctx.youtube.playback_state().status,
        crate::youtube::YouTubeStatus::Idle
    );

    let yt2 = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.play",
            json!({ "query": "lullaby" }),
        )
        .await;
    assert!(yt2.ok);
    let rep = rt
        .invoke(CallerPrincipal::FamilyVoice, "sounds.replay", json!({}))
        .await;
    assert!(rep.ok, "{:?}", rep.output);
    assert_eq!(
        rt.ctx.youtube.playback_state().status,
        crate::youtube::YouTubeStatus::Idle
    );

    let yt3 = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.play",
            json!({ "query": "lullaby" }),
        )
        .await;
    assert!(yt3.ok);
    let diff = rt
        .invoke(CallerPrincipal::FamilyVoice, "sounds.different", json!({}))
        .await;
    assert!(diff.ok, "{:?}", diff.output);
    assert_eq!(
        rt.ctx.youtube.playback_state().status,
        crate::youtube::YouTubeStatus::Idle
    );

    // Verify local music playback is also stopped by sounds.play/replay/different.
    for (tool, args) in [
        ("sounds.play", json!({ "subject": "bell" })),
        ("sounds.replay", json!({})),
        ("sounds.different", json!({})),
    ] {
        let m = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "music.play",
                json!({ "query": "chill beats" }),
            )
            .await;
        assert!(m.ok, "{:?}", m.output);
        let s = rt.invoke(CallerPrincipal::FamilyVoice, tool, args).await;
        assert!(s.ok, "{:?}", s.output);
        assert!(
            !rt.ctx.music.stop_local(),
            "{tool} should have stopped local music playback"
        );
    }
}


#[tokio::test]
async fn timer_pause_resume_add_and_alarm_crud_work_via_family_voice() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path().to_path_buf())).unwrap();

    let set = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "timer.set",
            json!({ "duration_secs": 120, "label": "Tea" }),
        )
        .await;
    assert!(set.ok, "{:?}", set.output);
    let tid = set.output["timer"]["id"].as_str().unwrap().to_string();

    let paused = rt
        .invoke(CallerPrincipal::FamilyVoice, "timer.pause", json!({ "id": tid }))
        .await;
    assert!(paused.ok, "{:?}", paused.output);
    assert_eq!(paused.output["paused"], true);

    let added = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "timer.add_secs",
            json!({ "id": "Tea", "delta_secs": 45 }),
        )
        .await;
    assert!(added.ok, "{:?}", added.output);
    assert_eq!(added.output["timer"]["duration_secs"], 165);

    let resumed = rt
        .invoke(CallerPrincipal::FamilyVoice, "timer.resume", json!({ "id": tid }))
        .await;
    assert!(resumed.ok, "{:?}", resumed.output);
    assert_eq!(resumed.output["paused"], false);

    let alarm = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "alarm.set",
            json!({
                "time": "6:45 am",
                "days": "weekdays",
                "label": "School",
                "sunrise_mins": 15,
                "tone": "chimes"
            }),
        )
        .await;
    assert!(alarm.ok, "{:?}", alarm.output);
    assert_eq!(alarm.output["alarm"]["hour"], 6);
    assert_eq!(alarm.output["alarm"]["minute"], 45);
    assert_eq!(alarm.output["alarm"]["days"], 0b001_1111);
    assert_eq!(alarm.output["alarm"]["sunrise_mins"], 15);
    assert_eq!(alarm.output["alarm"]["label"], "School");

    let toggled = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "alarm.toggle",
            json!({ "id": "06:45", "enabled": false }),
        )
        .await;
    assert!(toggled.ok, "{:?}", toggled.output);
    assert_eq!(toggled.output["alarm"]["on"], false);

    let listed = rt
        .invoke(CallerPrincipal::FamilyVoice, "alarm.list", json!({}))
        .await;
    assert!(listed.ok, "{:?}", listed.output);
    assert_eq!(listed.output["alarms"].as_array().unwrap().len(), 1);

    let cancelled = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "alarm.cancel",
            json!({ "id": "School" }),
        )
        .await;
    assert!(cancelled.ok, "{:?}", cancelled.output);
    assert_eq!(cancelled.output["cancelled"]["hour"], 6);
    assert!(
        rt.invoke(CallerPrincipal::FamilyVoice, "alarm.list", json!({}))
            .await
            .output["alarms"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}


#[tokio::test]
async fn alarm_voice_followups_reject_ambiguity_and_honor_combined_multilingual_and_12h_targets() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path().to_path_buf())).unwrap();

    let voice = |args: Value| {
        let rt = &rt;
        async move { rt.invoke(CallerPrincipal::FamilyVoice, "timer", args).await }
    };

    // Seed realistic family alarms through the voice facade.
    let school = voice(json!({
        "action": "alarm_set",
        "time": "07:00",
        "days": "weekdays",
        "label": "School"
    }))
    .await;
    assert!(school.ok, "{:?}", school.output);
    let soccer = voice(json!({
        "action": "alarm_set",
        "time": "07:00",
        "days": "weekend",
        "label": "Soccer"
    }))
    .await;
    assert!(soccer.ok, "{:?}", soccer.output);
    let soccer_id = soccer.output["alarm"]["id"].as_u64().unwrap();

    let ru_alarm = voice(json!({
        "action": "alarm_set",
        "time": "7:15 pm",
        "label": "Школа"
    }))
    .await;
    assert!(ru_alarm.ok, "{:?}", ru_alarm.output);
    assert_eq!(ru_alarm.output["alarm"]["hour"], 19);
    assert_eq!(ru_alarm.output["alarm"]["minute"], 15);

    let he_alarm = voice(json!({
        "action": "alarm_set",
        "time": "08:00",
        "label": "גן ילדים"
    }))
    .await;
    assert!(he_alarm.ok, "{:?}", he_alarm.output);

    // 1. Ambiguous time cancel must refuse rather than silently deleting the first 07:00 alarm.
    let ambig = voice(json!({ "action": "alarm_cancel", "time": "07:00" })).await;
    assert!(
        !ambig.ok,
        "ambiguous 07:00 cancel should fail: {:?}",
        ambig.output
    );

    // 2. Combined time + non-matching label must not silently fall back to the 07:00 School alarm.
    let wrong_label = voice(json!({
        "action": "alarm_cancel",
        "time": "07:00",
        "label": "Piano"
    }))
    .await;
    assert!(
        !wrong_label.ok,
        "mismatched combined time+label should fail: {:?}",
        wrong_label.output
    );

    // 3. Combined time + matching label disambiguates and toggles only Soccer, leaving School on.
    let disambig = voice(json!({
        "action": "alarm_toggle",
        "time": "07:00",
        "label": "Soccer",
        "enabled": false
    }))
    .await;
    assert!(disambig.ok, "{:?}", disambig.output);
    assert_eq!(disambig.output["alarm"]["label"], "Soccer");
    assert_eq!(disambig.output["alarm"]["on"], false);

    let list_after_disambig = voice(json!({ "action": "alarm_list" })).await;
    let alarms = list_after_disambig.output["alarms"].as_array().unwrap();
    assert_eq!(alarms.len(), 4);
    assert!(
        alarms.iter().any(|a| a["label"] == "School" && a["on"] == true),
        "School alarm must remain enabled: {alarms:?}"
    );

    // 4. Russian Unicode case-insensitive label toggle + 12h AM/PM time cancel.
    let ru_toggle = voice(json!({
        "action": "alarm_toggle",
        "label": "школа",
        "enabled": false
    }))
    .await;
    assert!(ru_toggle.ok, "{:?}", ru_toggle.output);
    assert_eq!(ru_toggle.output["alarm"]["label"], "Школа");
    assert_eq!(ru_toggle.output["alarm"]["on"], false);

    let ru_cancel = voice(json!({ "action": "alarm_cancel", "time": "7:15 pm" })).await;
    assert!(ru_cancel.ok, "{:?}", ru_cancel.output);
    assert_eq!(ru_cancel.output["cancelled"]["label"], "Школа");

    // 5. Working neighbors: unique Hebrew label, unique EN label, and numeric ID from alarm_list.
    let he_toggle = voice(json!({
        "action": "alarm_toggle",
        "label": "גן ילדים",
        "enabled": false
    }))
    .await;
    assert!(he_toggle.ok, "{:?}", he_toggle.output);
    assert_eq!(he_toggle.output["alarm"]["on"], false);

    let en_cancel = voice(json!({ "action": "alarm_cancel", "label": "school" })).await;
    assert!(en_cancel.ok, "{:?}", en_cancel.output);
    assert_eq!(en_cancel.output["cancelled"]["label"], "School");

    let id_cancel = voice(json!({ "action": "alarm_cancel", "id": soccer_id })).await;
    assert!(id_cancel.ok, "{:?}", id_cancel.output);
    assert_eq!(id_cancel.output["cancelled"]["label"], "Soccer");

    let remaining = voice(json!({ "action": "alarm_list" })).await;
    let left = remaining.output["alarms"].as_array().unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0]["label"], "גן ילדים");
}


#[tokio::test]
async fn settings_undo_never_reverts_owner_monthly_budget_for_family_voice() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();

    let set_budget = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "settings.patch",
            json!({ "monthly_budget_usd": 10.0, "budget_reset_day": 15 }),
        )
        .await;
    assert!(set_budget.ok, "{}", set_budget.output);
    assert_eq!(rt.ctx.api_usage.budget_config(), (Some(10.0), 15));
    assert_eq!(rt.ctx.settings.get().monthly_budget_usd, Some(10.0));
    assert_eq!(rt.ctx.settings.get().budget_reset_day, 15);

    // Immediately undoing via FamilyVoice right after budget creation must NOT clear budget.
    let undo_budget_step = rt
        .invoke(CallerPrincipal::FamilyVoice, "settings.undo", json!({}))
        .await;
    assert!(undo_budget_step.ok, "{}", undo_budget_step.output);
    assert_eq!(rt.ctx.api_usage.budget_config(), (Some(10.0), 15));
    assert_eq!(rt.ctx.settings.get().monthly_budget_usd, Some(10.0));
    assert_eq!(rt.ctx.settings.get().budget_reset_day, 15);

    // Subsequent normal setting change + FamilyVoice undo reverts only the non-budget field.
    let prev_vol = rt.ctx.settings.get().volume;
    let next_vol = if prev_vol == 55 { 65 } else { 55 };
    let patch_vol = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "settings.patch",
            json!({ "volume": next_vol }),
        )
        .await;
    assert!(patch_vol.ok, "{}", patch_vol.output);
    assert_eq!(rt.ctx.settings.get().volume, next_vol);

    let undo_vol = rt
        .invoke(CallerPrincipal::FamilyVoice, "settings.undo", json!({}))
        .await;
    assert!(undo_vol.ok, "{}", undo_vol.output);
    assert_eq!(rt.ctx.settings.get().volume, prev_vol);
    assert_eq!(rt.ctx.api_usage.budget_config(), (Some(10.0), 15));
    assert_eq!(rt.ctx.settings.get().monthly_budget_usd, Some(10.0));
    assert_eq!(rt.ctx.settings.get().budget_reset_day, 15);
}


#[tokio::test]
async fn boot_reconciles_stale_api_usage_json_to_authoritative_cleared_settings() {
    let dir = tempdir().unwrap();
    {
        let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
        let set_res = rt
            .invoke(
                CallerPrincipal::MaintainerCli,
                "settings.patch",
                json!({ "monthly_budget_usd": 25.0, "budget_reset_day": 15 }),
            )
            .await;
        assert!(set_res.ok, "{}", set_res.output);
        assert_eq!(rt.ctx.api_usage.budget_config(), (Some(25.0), 15));

        let clear_res = rt
            .invoke(
                CallerPrincipal::MaintainerCli,
                "settings.patch",
                json!({ "monthly_budget_usd": null, "budget_reset_day": 1 }),
            )
            .await;
        assert!(clear_res.ok, "{}", clear_res.output);
        assert_eq!(rt.ctx.settings.get().monthly_budget_usd, None);
        assert_eq!(rt.ctx.settings.get().budget_reset_day, 1);

        // Simulate a stale `api_usage.json` on disk still carrying the pre-clear cap.
        rt.ctx.api_usage.set_budget(Some(25.0), Some(15)).unwrap();
        assert_eq!(rt.ctx.api_usage.budget_config(), (Some(25.0), 15));
    }

    // Reboot: `settings.json` is authoritative; stale `api_usage.json` must NOT resurrect $25.
    let rebooted = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
    assert_eq!(rebooted.ctx.settings.get().monthly_budget_usd, None);
    assert_eq!(rebooted.ctx.settings.get().budget_reset_day, 1);
    assert_eq!(rebooted.ctx.api_usage.budget_config(), (None, 1));
}

