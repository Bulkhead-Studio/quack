// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Regression tests for Track 1: Agentic Voice Brain, Dynamic Per-Utterance `lang`,
//! Silent `not_addressed` Exit, Nov 25 `voice_rules.md` Auto-Upgrade, and Baby Mumble Guard.

use std::sync::Arc;

use quack_agent::asr_filter::{AsrFilterOutcome, classify_input_transcript};
use quack_agent::policy::CallerPrincipal;
use quack_agent::prompt::{DEFAULT_VOICE_RULES_MD, HouseholdMemory, PromptAssembler, PromptContextSnapshot};
use quack_agent::state::{FocusMode, LocaleConfig, MockHomeAdapter};
use quack_agent::tools::{QuackRuntime, QuackRuntimeConfig};
use quack_agent::voice_facade::{
    MAX_FACADE_SCHEMA_BYTES, measure_tool_definitions, resolve_voice_facade_call,
    voice_facade_tool_definitions,
};
use serde_json::json;
use tempfile::tempdir;

#[test]
fn nov25_voice_rules_auto_upgrades_with_trim_and_preserves_custom_edits() {
    const NOV25_LEGACY: &str = "\
- Speak naturally in the user's detected language, matching the configured household spoken languages.\n\
- Always call the matching tool right away instead of only describing the action. Use the exact declared tool names (`sounds_play`, `sounds_create`, `sounds_replay`, `sounds_different`, `sounds_close`, `home_set`, `home_scene`, `home_list`, `timer_set`, `clock_now`, `conversation_end`).\n\
- When asked what time or date it is, always call `clock_now` so you report the real current local date and time.\n\
- When asked what sound an animal, vehicle, or object makes, call `sounds_play` immediately with the English subject (e.g. `subject: \"duck\"`).\n\
- When calling `sounds_play`, say only a brief 2–4 word lead-in (e.g., 'Here's a duck!') and NEVER imitate the sound yourself — the device will play the real sound right after you finish speaking.\n\
- On `sounds_play` `cache_miss`, immediately call `sounds_create` with localized `titles` and `aliases` for the configured spoken languages, and keep chatting warmly about the subject while it generates in the background.\n\
- For \"again\" call `sounds_replay`; for \"a different one\" call `sounds_different`; to dismiss the sound screen call `sounds_close`.\n\
- Call `conversation_end` ONLY when the user says goodbye, \"that's all\", or clearly finishes the conversation — otherwise stay ready for natural follow-up turns.\n\
- When asked for a timer, call `timer_set` with `duration_secs`.\n\
- When asked to control a home light, switch, fan, climate, or media player (if Home tools are available), call `home_set` with the exact `entity_id` from the Home Integration list; for scenes call `home_scene`. Call `home_list` if unsure which entity is meant.\n\
- Never claim to unlock doors, open garage doors, or disarm alarms; those actions are blocked by device policy.\n\
- Keep every reply, story, search, and generated image or sound strictly family-safe for all ages: never generate, depict, or describe nudity, sexually explicit content, graphic violence or gore, self-harm, hate speech, or dangerous instructions. Decline inappropriate requests calmly in one short sentence.\n\
- Keep replies brief (1-2 sentences) so audio feels snappy.  \n\n";

    let dir = tempdir().unwrap();
    let rules_path = dir.path().join("voice_rules.md");
    std::fs::write(&rules_path, NOV25_LEGACY).unwrap();

    let assembler = PromptAssembler::new(dir.path());
    assembler.ensure_default_files().unwrap();
    let upgraded = std::fs::read_to_string(&rules_path).unwrap();
    assert_eq!(upgraded, DEFAULT_VOICE_RULES_MD);
    assert!(upgraded.contains("conversation_end(reason=\"not_addressed\")"));
    assert!(upgraded.contains("'aga', 'guh'"));

    // Custom household rule stays untouched.
    std::fs::write(&rules_path, "- Custom family rule.\n").unwrap();
    assembler.ensure_default_files().unwrap();
    assert_eq!(
        std::fs::read_to_string(&rules_path).unwrap(),
        "- Custom family rule.\n"
    );
}

#[test]
fn prompt_suppresses_generic_en_wake_bias_for_multilingual_households_and_removes_force_fit() {
    let dir = tempdir().unwrap();
    let assembler = PromptAssembler::new(dir.path());
    assembler.ensure_default_files().unwrap();
    let mem = HouseholdMemory::open_in_memory().unwrap();

    let mut snap = PromptContextSnapshot {
        room: None,
        local_time: "2026-12-02T09:00:00Z".into(),
        active_app: "clock".into(),
        clock_face: "minimal".into(),
        focus_mode: FocusMode::Off,
        muted: false,
        active_sound: None,
        active_timers: vec![],
        background_jobs: vec![],
        calendar_next: None,
        sounds_packs: vec![],
        home_entities: vec![],
        photos_summary: None,
        family_summary: None,
        active_canvas: None,
        locale: LocaleConfig {
            ui_language: "en".into(),
            spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
            follow_spoken_language: true,
        },
        wake_language_hint: Some("en".into()),
        voice_memory_mode: None,
        web_search_enabled: false,
        ..Default::default()
    };

    let en_wake_prompt = assembler.assemble(&snap, &mem, None);
    assert!(
        !en_wake_prompt.contains("wake_language_hint:"),
        "generic English wake hint must not bias multilingual households: {en_wake_prompt}"
    );
    assert!(
        !en_wake_prompt.contains("Interpret accented, quiet, or noisy speech as one of"),
        "force-fit noisy speech rule must be removed"
    );
    assert!(en_wake_prompt.contains("latest utterance"));
    assert!(en_wake_prompt.contains("never force-fit non-speech or baby vocalizations"));

    // Localized non-English wake phrase still renders without forcing "open in {display}".
    snap.wake_language_hint = Some("he".into());
    let he_wake_prompt = assembler.assemble(&snap, &mem, None);
    assert!(he_wake_prompt.contains("wake_language_hint: Hebrew (עברית) (he)"));
    assert!(!he_wake_prompt.contains("open in "));
    assert!(he_wake_prompt.contains("always reply in the language actually spoken in the utterance"));

    // Also verify runtime prompt_preview_with_wake_hint suppresses generic "en" hint.
    let mut cfg = QuackRuntimeConfig::new(dir.path().join("rt"));
    cfg.locale = LocaleConfig {
        ui_language: "en".into(),
        spoken_languages: vec!["en".into(), "he".into()],
        follow_spoken_language: true,
    };
    let rt = QuackRuntime::new(cfg).unwrap();
    let preview = rt.prompt_preview_with_wake_hint(None, Some("en"));
    assert!(!preview.contains("wake_language_hint:"));
}

#[tokio::test]
async fn conversation_end_not_addressed_preserves_resume_token_while_done_clears_it() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();

    // Verify facade forwarding of `reason`.
    let (tool, args) = resolve_voice_facade_call(
        "conversation_end",
        json!({ "reason": "not_addressed", "confirmed": true }),
    )
    .unwrap();
    assert_eq!(tool, "conversation.end");
    assert_eq!(args, json!({ "reason": "not_addressed" }));

    // 1. Silent step-back (`not_addressed`) marks turn ended WITHOUT clearing resume_token.
    let t1 = rt.ctx.sessions.begin_turn();
    rt.ctx.sessions.set_resume_token("resume-keep-me");
    let silent_exit = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "conversation_end",
            json!({ "reason": "not_addressed" }),
        )
        .await;
    assert!(silent_exit.ok, "{:?}", silent_exit.output);
    assert_eq!(silent_exit.output["status"], "ended");
    assert_eq!(silent_exit.output["reason"], "not_addressed");
    assert_eq!(silent_exit.output["preserve_resume"], true);
    assert_eq!(silent_exit.output["resume_token_cleared"], false);
    assert!(rt.ctx.is_conversation_ended(t1));
    assert!(rt.ctx.conversation_ended_preserves_resume(t1));
    assert_eq!(
        rt.ctx.effective_resume_token().as_deref(),
        Some("resume-keep-me")
    );

    // 2. Explicit `done` clears resume_token.
    let t2 = rt.ctx.sessions.begin_turn();
    assert!(!rt.ctx.is_conversation_ended(t2));
    let done_exit = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "conversation_end",
            json!({ "reason": "done" }),
        )
        .await;
    assert!(done_exit.ok, "{:?}", done_exit.output);
    assert_eq!(done_exit.output["status"], "ended");
    assert_eq!(done_exit.output["reason"], "done");
    assert_eq!(done_exit.output["preserve_resume"], false);
    assert_eq!(done_exit.output["resume_token_cleared"], true);
    assert!(rt.ctx.is_conversation_ended(t2));
    assert!(!rt.ctx.conversation_ended_preserves_resume(t2));
    assert!(rt.ctx.effective_resume_token().is_none());

    // 3. Omitted `reason` defaults to `done` and clears resume_token.
    let t3 = rt.ctx.sessions.begin_turn();
    rt.ctx.sessions.set_resume_token("resume-clear-default");
    let default_exit = rt
        .invoke(CallerPrincipal::FamilyVoice, "conversation_end", json!({}))
        .await;
    assert!(default_exit.ok, "{:?}", default_exit.output);
    assert_eq!(default_exit.output["reason"], "done");
    assert_eq!(default_exit.output["preserve_resume"], false);
    assert!(rt.ctx.is_conversation_ended(t3));
    assert!(rt.ctx.effective_resume_token().is_none());
}

#[tokio::test]
async fn dynamic_lang_enum_reply_lang_and_voice_device_control_languages() {
    let dir = tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path().join("rt"));
    cfg.locale = LocaleConfig {
        ui_language: "it".into(),
        spoken_languages: vec!["it".into(), "fr".into()],
        follow_spoken_language: true,
    };
    cfg.allow_media_fixtures = true;
    cfg.home_adapter = Some(Arc::new(MockHomeAdapter::sample_household()));
    let rt = QuackRuntime::new(cfg).unwrap();

    // Dynamic `lang` enum reflects arbitrary LocaleConfig (["it", "fr"]).
    let defs = voice_facade_tool_definitions(&rt);
    for tool_name in ["sounds", "canvas_show"] {
        let def = defs.iter().find(|d| d.name == tool_name).unwrap();
        let params = def.parameters.as_ref().unwrap();
        assert_eq!(
            params["properties"]["lang"]["enum"],
            json!(["it", "fr"]),
            "{tool_name}.lang enum must dynamically mirror locale.spoken_languages"
        );
        let lang = &params["properties"]["lang"];
        assert_eq!(lang["type"], "string");
        // Canvas uses the compact schema. Only Sounds carries the ISO hint.
        if tool_name == "sounds" {
            assert_eq!(lang["description"], "ISO lang.");
            assert_eq!(
                params["properties"]["action"]["enum"],
                json!(["play", "search", "ambient", "replay", "different", "close"])
            );
        } else {
            assert!(lang.get("description").is_none());
        }
    }
    let conv_def = defs.iter().find(|d| d.name == "conversation_end").unwrap();
    assert_eq!(
        conv_def.parameters.as_ref().unwrap()["properties"]["reason"]["enum"],
        json!(["done", "not_addressed"])
    );

    // Voice `device_control` adds and removes household spoken languages cleanly via FamilyVoice.
    let added = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "device_control",
            json!({ "action": "add_language", "value": "he" }),
        )
        .await;
    assert!(added.ok, "add_language failed: {:?}", added.output);
    assert_eq!(rt.ctx.locale().spoken_languages, vec!["it", "fr", "he"]);
    let defs_after_add = voice_facade_tool_definitions(&rt);
    let sounds_after = defs_after_add.iter().find(|d| d.name == "sounds").unwrap();
    assert_eq!(
        sounds_after.parameters.as_ref().unwrap()["properties"]["lang"]["enum"],
        json!(["it", "fr", "he"])
    );
    let bytes = measure_tool_definitions(&defs_after_add).schema_bytes;
    assert!(
        bytes <= MAX_FACADE_SCHEMA_BYTES,
        "multilingual HA+media facade schema_bytes {bytes} > {MAX_FACADE_SCHEMA_BYTES}"
    );

    let removed = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "device_control",
            json!({ "action": "remove_language", "value": "fr" }),
        )
        .await;
    assert!(removed.ok, "remove_language failed: {:?}", removed.output);
    assert_eq!(rt.ctx.locale().spoken_languages, vec!["it", "he"]);

    // Arbitrary `settings.patch` fields remain denied for FamilyVoice.
    let denied = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "settings.patch",
            json!({ "accent": "glacier" }),
        )
        .await;
    assert!(!denied.ok);
    assert_eq!(denied.output["code"], "quack.policy.principal_denied");

    // Playback and the parent question stay in the language of this request.
    let play_hit = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds",
            json!({ "action": "play", "subject": "duck", "lang": "he" }),
        )
        .await;
    assert!(play_hit.ok, "{:?}", play_hit.output);
    assert_eq!(play_hit.output["reply_lang"], "he");

    let diff = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds",
            json!({ "action": "different", "lang": "it" }),
        )
        .await;
    assert!(diff.ok, "{:?}", diff.output);
    assert_eq!(diff.output["reply_lang"], "it");

    let play_miss = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds",
            json!({ "action": "play", "subject": "zebra", "lang": "he" }),
        )
        .await;
    assert!(play_miss.ok, "{:?}", play_miss.output);
    assert_eq!(play_miss.output["status"], "cache_miss");
    assert_eq!(play_miss.output["reply_lang"], "he");
    assert_eq!(play_miss.output["ask_parent"], "עדיין אין לי צליל כזה. לשלוח בקשה להורים?");
    assert!(play_miss.output["create_job"].is_null());

    let created = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds",
            json!({ "action": "create", "subject": "owl", "lang": "it" }),
        )
        .await;
    assert!(!created.ok, "the family cannot start a sound generator");
    assert!(rt.ctx.jobs.list(None, None).jobs.is_empty());
}

#[test]
fn asr_filter_production_hallucination_regression_suite() {
    let langs: Vec<String> = vec!["en".into(), "he".into(), "ru".into()];
    for hallucination in [
        "Édes kis lovacskám.",
        "Esos celos se mató a",
        "dejar tu luz",
        "andavo a vedere",
    ] {
        assert_eq!(
            classify_input_transcript(hallucination, &langs),
            AsrFilterOutcome::Suppressed {
                reason: "unconfigured_latin_locale"
            }
        );
    }
    for fragment in ["A", "g", "Ja."] {
        assert_eq!(
            classify_input_transcript(fragment, &langs),
            AsrFilterOutcome::Suppressed {
                reason: "short_fragment"
            }
        );
    }
    for real in ["no", "yes", "ok", "go", "on", "up", "hi", "stop"] {
        assert_eq!(
            classify_input_transcript(real, &langs),
            AsrFilterOutcome::Accepted(real.into())
        );
    }
}

#[tokio::test]
async fn voice_spoken_language_mutation_sets_locale_explicit_and_unions_on_owner_repair() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();

    // Starts on stock single-English default with locale_explicit == false.
    let initial = rt.ctx.settings.get();
    assert!(!initial.locale_explicit);
    assert_eq!(initial.locale.ui_language, "en");
    assert_eq!(initial.locale.spoken_languages, vec!["en"]);

    // Voice `device_control(action="add_language", value="ru")` patches settings and marks
    // `locale_explicit = true`, persisting cleanly across a SettingsStore reload.
    let added = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "device_control",
            json!({ "action": "add_language", "value": "ru" }),
        )
        .await;
    assert!(added.ok, "add_language failed: {:?}", added.output);
    let after_add = rt.ctx.settings.get();
    assert!(after_add.locale_explicit);
    assert_eq!(after_add.locale.spoken_languages, vec!["en", "ru"]);

    let reloaded = quack_agent::state::SettingsStore::open(dir.path()).unwrap();
    assert!(reloaded.get().locale_explicit);
    assert_eq!(reloaded.get().locale.spoken_languages, vec!["en", "ru"]);

    // Subsequent Owner re-pairing unions rather than overwriting voice-configured languages.
    let after_owner = reloaded
        .apply_paired_device_locale(&["he-IL".into(), "fr-FR".into()], true)
        .unwrap();
    assert!(after_owner.locale_explicit);
    assert_eq!(after_owner.locale.ui_language, "en");
    assert_eq!(
        after_owner.locale.spoken_languages,
        vec!["en", "ru", "he", "fr"]
    );

    // Removing the added language back to ["en"] keeps `locale_explicit = true` so a later
    // Owner pairing still unions instead of re-seeding `ui_language`.
    let removed = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "device_control",
            json!({ "action": "remove_language", "value": "ru" }),
        )
        .await;
    assert!(removed.ok, "remove_language failed: {:?}", removed.output);
    assert!(rt.ctx.settings.get().locale_explicit);
    assert_eq!(rt.ctx.settings.get().locale.spoken_languages, vec!["en"]);
    let after_second_owner = rt
        .ctx
        .settings
        .apply_paired_device_locale(&["he-IL".into()], true)
        .unwrap();
    assert_eq!(after_second_owner.locale.ui_language, "en");
    assert_eq!(after_second_owner.locale.spoken_languages, vec!["en", "he"]);
}
