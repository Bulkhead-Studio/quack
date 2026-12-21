// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Executable assistant evaluation tests for EN/HE/RU voice facade coverage,
//! Grok & GPT Live declarations/recovery, argument semantics & corrections,
//! truthful side effects, missing-configuration honesty, and authorization boundaries.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{Map, Value, json};
use tempfile::tempdir;

use super::{
    ToolTrajectoryConfig, ToolTrajectoryScorer, ToolUse, build_ab_eval_runtime,
    default_facade_ab_cases, fixture_home_weather, install_fixture_speaker,
};
use crate::backup::write_file_atomic_durable;
use crate::policy::CallerPrincipal;
use crate::state::{HomeEntity, LocaleConfig, MockHomeAdapter};
use crate::tools::{QuackRuntime, QuackRuntimeConfig, ToolInvocationResult};
use crate::voice::VoiceSessionConfig;
use crate::voice_facade::{
    MAX_FACADE_SCHEMA_BYTES, REQUEST_RESTART_TOOL, measure_tool_definitions,
    resolve_voice_facade_call, voice_facade_tool_definitions,
};
use crate::voice_openai_codex::{
    build_chatgpt_live_session_json, should_mute_streaming_user_delta,
    should_recover_missed_delegation_with_context, to_responses_tools,
};
use crate::voice_openai_realtime::build_local_realtime_session_update;
use crate::voice_xai_grok::{build_grok_session_update, to_grok_realtime_tools};
use crate::web_search::{FixtureWebSearchProvider, WebSearchSource};

async fn voice(rt: &QuackRuntime, tool: &str, args: Value) -> ToolInvocationResult {
    rt.invoke(CallerPrincipal::FamilyVoice, tool, args).await
}

fn tool_names(tools: &[Value]) -> HashSet<String> {
    tools
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str).map(String::from))
        .collect()
}

fn build_semantics_runtime(dir: &std::path::Path) -> Arc<QuackRuntime> {
    let mock_ha = MockHomeAdapter::sample_household();
    mock_ha.upsert_entity(HomeEntity {
        entity_id: "climate.living_room".into(),
        domain: "climate".into(),
        friendly_name: "Living Room AC".into(),
        device_class: String::new(),
        state: "off".into(),
        attributes: json!({ "temperature": 22.0, "hvac_modes": ["off", "cool", "heat"] }),
    });

    let mut cfg = QuackRuntimeConfig::new(dir.join("rt"));
    cfg.allow_media_fixtures = true;
    cfg.screensaver_demo_fixtures = true;
    cfg.locale = LocaleConfig {
        ui_language: "en".into(),
        spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
        follow_spoken_language: true,
    };
    cfg.web_search_provider = Some(Arc::new(FixtureWebSearchProvider::single(
        "Mount Everest is 8,849 meters tall.",
        vec![WebSearchSource {
            title: "Everest".into(),
            url: "https://example.org/everest".into(),
        }],
    )));
    cfg.home_adapter = Some(Arc::new(mock_ha));
    cfg.safety.allowed_ha_entities = [
        "light.kitchen",
        "climate.living_room",
        "cover.living_room_shutter",
        "cover.garage",
        "lock.front_door",
        "alarm_control_panel.home",
        "scene.movie_night",
    ]
    .into_iter()
    .map(String::from)
    .collect();

    let rt = QuackRuntime::new(cfg).unwrap();
    rt.ctx.weather.set_snapshot(fixture_home_weather());
    install_fixture_speaker(&rt);
    rt
}

#[test]
fn grok_and_gpt_live_declarations_cover_all_21_families_and_gate_conditional_domains() {
    let dir = tempdir().unwrap();

    // 1. Minimal unconfigured runtime: 16 unconditional families required; all 5 conditional
    //    domains + maintainer-only tools are forbidden across Grok & GPT Live payloads.
    let mut min_cfg = QuackRuntimeConfig::new(dir.path().join("minimal"));
    min_cfg.web_search.enabled = false;
    let rt_min = QuackRuntime::new(min_cfg).unwrap();
    let min_defs = voice_facade_tool_definitions(&rt_min);
    assert_eq!(min_defs.len(), 16);

    let min_grok = to_grok_realtime_tools(&min_defs);
    let min_gpt = to_responses_tools(&min_defs);
    let min_voice_cfg = VoiceSessionConfig {
        model: String::new(),
        system_instruction: "# Language & Locale\n- spoken_languages: en, he, ru".into(),
        voice: "Ara".into(),
        tools: min_defs,
        manual_vad: false,
    };
    let grok_session = build_grok_session_update(&min_voice_cfg, 450);
    let local_rt_session = build_local_realtime_session_update(&min_voice_cfg, 450);

    for (label, list) in [
        ("grok_tools", min_grok.as_slice()),
        ("gpt_responses_tools", min_gpt.as_slice()),
        ("grok_session", grok_session["session"]["tools"].as_array().unwrap().as_slice()),
        ("local_rt_session", local_rt_session["session"]["tools"].as_array().unwrap().as_slice()),
    ] {
        let names = tool_names(list);
        assert_eq!(names.len(), 16, "{label}: unexpected tool count");
        for required in [
            "sounds", "cameras", "photos", "timer", "device_control", "app_open", "weather",
            "media_stop", "clock_now", "calendar_next", "jobs", "canvas_show", "canvas_interact",
            "canvas_close", "family", "conversation_end",
        ] {
            assert!(names.contains(required), "{label}: missing unconditional '{required}'");
        }
        for forbidden in [
            "music", "youtube", "home_control", "web_search", "memory", "character",
            "display_orientation_set",
        ] {
            assert!(!names.contains(forbidden), "{label}: leaked forbidden '{forbidden}'");
        }
    }

    // 2. Room-only memory narrows `memory` strictly to `plays` and `variety` for Grok & GPT Live.
    rt_min.ctx.voice_memory.configure("room").unwrap();
    let room_defs = voice_facade_tool_definitions(&rt_min);
    assert_eq!(room_defs.len(), 17);
    for (label, list) in [
        ("grok_room", to_grok_realtime_tools(&room_defs)),
        ("gpt_room", to_responses_tools(&room_defs)),
    ] {
        let mem = list.iter().find(|t| t["name"] == "memory").unwrap();
        let actions = mem["parameters"]["properties"]["action"]["enum"].as_array().unwrap();
        assert_eq!(actions, &vec![json!("plays"), json!("variety")], "{label}");
        for forbidden in ["save", "correct", "forget", "search", "favorites", "remove_play"] {
            assert!(!actions.contains(&json!(forbidden)), "{label}: leaked '{forbidden}'");
        }
    }

    // 3. Full 21-tool runtime: wire cap, enriched Grok/GPT descriptions, ChatGPT Live delegation
    //    contract, EN/HE/RU lang enum, and 21/21 declared-family completeness gate.
    let full_dir = dir.path().join("full");
    write_file_atomic_durable(&full_dir.join("rt/voice-learning-consent"), b"enabled", 0o600)
        .unwrap();
    let rt_full = build_semantics_runtime(&full_dir);
    let full_defs = voice_facade_tool_definitions(&rt_full);
    assert_eq!(full_defs.len(), 21);
    let metrics = measure_tool_definitions(&full_defs);
    assert!(
        metrics.schema_bytes <= MAX_FACADE_SCHEMA_BYTES,
        "21-tool schema {} > {}",
        metrics.schema_bytes,
        MAX_FACADE_SCHEMA_BYTES
    );

    for (label, list) in [
        ("grok_full", to_grok_realtime_tools(&full_defs)),
        ("gpt_full", to_responses_tools(&full_defs)),
    ] {
        assert_eq!(list.len(), 21, "{label}: expected 21 tools");
        for item in &list {
            let name = item["name"].as_str().unwrap_or("");
            let desc = item["description"].as_str().unwrap_or("");
            assert_eq!(item["type"], "function", "{label}.{name}");
            assert!(desc.len() >= 36, "{label}.{name}: unenriched description {desc:?}");
            assert_eq!(item["parameters"]["type"], "object", "{label}.{name}");
        }
        let langs = list.iter().find(|t| t["name"] == "sounds").unwrap()["parameters"]
            ["properties"]["lang"]["enum"]
            .as_array()
            .unwrap();
        for lang in ["en", "he", "ru"] {
            assert!(langs.contains(&json!(lang)), "{label}: sounds.lang missing '{lang}'");
        }
    }

    let chatgpt_session = build_chatgpt_live_session_json(&VoiceSessionConfig {
        model: String::new(),
        system_instruction: "# Voice Rules\n- call `sounds`\n# Language & Locale\n- spoken_languages: en, he, ru\n- use ISO-639-1 code in `lang`".into(),
        voice: "Kore".into(),
        tools: full_defs.clone(),
        manual_vad: false,
    });
    assert_eq!(
        chatgpt_session["delegation"],
        json!({ "type": "client" })
    );
    assert_eq!(chatgpt_session["speech_eagerness"], "medium");
    assert_eq!(chatgpt_session["input"][0]["role"], "developer");
    let inst = chatgpt_session["input"][0]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    assert!(inst.contains("spoken_languages: en, he, ru"));
    assert!(!inst.contains("ISO-639-1 code in `lang`"));

    let ab_tools: HashSet<String> = default_facade_ab_cases()
        .into_iter()
        .map(|c| c.facade_tool)
        .collect();
    for def in &full_defs {
        if def.name != "memory" {
            assert!(
                ab_tools.contains(&def.name),
                "declared facade family '{}' missing from default_facade_ab_cases()",
                def.name
            );
        }
    }
}

#[test]
fn gpt_live_delegation_recovery_handles_en_he_ru_actions_followups_and_banter_boundaries() {
    for prompt in [
        "What sound does a duck make?",
        "Turn off the kitchen light",
        "Set a timer for 5 minutes",
        "What's the weather outside?",
        "Play jazz on Spotify",
        "איך עושה חתול?",
        "כבה את האור במטבח",
        "שים טיימר לחמש דקות",
        "מה מזג האוויר היום?",
        "תנגן מוזיקה בספוטיפיי",
        "Как говорит кот?",
        "Выключи свет на кухне",
        "Поставь таймер на пять минут",
        "Какая сегодня погода?",
        "Включи музыку на спотифай",
    ] {
        assert!(
            should_recover_missed_delegation_with_context(prompt, "", false),
            "expected GPT Live recovery for {prompt:?}"
        );
    }

    for followup in ["What about a dog?", "Again", "עוד פעם", "ועכשיו כלב", "А собака?", "Ещё раз"] {
        assert!(
            should_recover_missed_delegation_with_context(followup, "", true),
            "expected follow-up recovery for {followup:?}"
        );
        assert!(
            should_mute_streaming_user_delta(followup, true),
            "expected streaming mute for follow-up {followup:?}"
        );
    }

    for (user, assistant) in [
        ("Could you handle that?", "I can't play that right now."),
        ("תטפל בזה", "לא יכול להשמיע את זה"),
    ] {
        assert!(should_recover_missed_delegation_with_context(user, assistant, false));
    }

    for banter in ["Thanks!", "How are you doing today?", "Goodbye", "תודה", "מה נשמע?", "Спасибо", "Как дела?", "Пока"] {
        assert!(
            !should_recover_missed_delegation_with_context(banter, "", true),
            "pure banter {banter:?} must not trigger recovery"
        );
    }
    assert!(!should_mute_streaming_user_delta("How", true));
    for non_tool in [
        "Why is the sky blue in general?",
        "I saw a rainbow in the sunlight on my flight",
    ] {
        assert!(
            !should_recover_missed_delegation_with_context(non_tool, "", false),
            "non-tool utterance {non_tool:?} must not trigger recovery"
        );
    }
}

#[tokio::test]
async fn argument_semantics_and_corrections_preserve_truthful_side_effects() {
    let dir = tempdir().unwrap();
    let rt = build_semantics_runtime(dir.path());

    // 1. Volume scale (1..10 -> 10..100), step correction, explicit percent, invalid rejection.
    let v1 = voice(&rt, "device_control", json!({ "action": "volume", "level": 7 })).await;
    assert!(v1.ok && v1.output == json!({ "percent": 70, "level": 7, "muted": false }));
    let v2 = voice(&rt, "device_control", json!({ "action": "volume", "mode": "down", "count": 2 })).await;
    assert!(v2.ok && v2.output == json!({ "percent": 50, "level": 5, "muted": false }));
    let v3 = voice(&rt, "device_control", json!({ "action": "volume", "mode": "percent", "level": 7 })).await;
    assert!(v3.ok && v3.output["percent"] == 7);
    for bad in [json!({ "action": "volume", "level": 0 }), json!({ "action": "volume", "mode": "mute", "level": 7 })] {
        assert!(!voice(&rt, "device_control", bad).await.ok);
    }
    let v_stat = voice(&rt, "device_control", json!({ "action": "volume", "mode": "status" })).await;
    assert_eq!(v_stat.output, json!({ "percent": 7, "level": 1, "muted": false }));

    // 2. Timer & alarm lifecycle + follow-up correction (pause -> add_secs -> resume -> cancel).
    assert!(voice(&rt, "timer", json!({ "action": "set", "duration_secs": 180, "label": "tea" })).await.ok);
    assert!(voice(&rt, "timer", json!({ "action": "pause", "label": "tea" })).await.ok);
    let ext = voice(&rt, "timer", json!({ "action": "add_secs", "label": "tea", "duration_secs": 120 })).await;
    assert!(ext.ok && ext.output["timer"]["duration_secs"].as_u64().unwrap_or(0) >= 300);
    assert!(voice(&rt, "timer", json!({ "action": "resume", "label": "tea" })).await.ok);
    assert!(voice(&rt, "timer", json!({ "action": "cancel", "label": "tea" })).await.ok);
    assert!(voice(&rt, "timer", json!({ "action": "list" })).await.output["timers"].as_array().unwrap().is_empty());

    assert!(voice(&rt, "timer", json!({ "action": "alarm_set", "time": "07:15", "label": "school" })).await.ok);
    let tog = voice(&rt, "timer", json!({ "action": "alarm_toggle", "label": "school", "enabled": false })).await;
    assert!(tog.ok && tog.output["alarm"]["on"] == false);
    assert!(voice(&rt, "timer", json!({ "action": "alarm_cancel", "time": "07:15" })).await.ok);
    assert!(voice(&rt, "timer", json!({ "action": "alarm_list" })).await.output["alarms"].as_array().unwrap().is_empty());

    // 3. Home control typed values, follow-up correction, and forbidden side effects on gated/denied domains.
    assert!(voice(&rt, "home_control", json!({ "action": "set", "entity_id": "light.kitchen", "command": "on", "value": "75" })).await.ok);
    let kitchen = voice(&rt, "home_control", json!({ "action": "get", "entity_id": "light.kitchen" })).await;
    assert_eq!(kitchen.output["entity"]["state"], "on");
    assert_eq!(kitchen.output["entity"]["attributes"]["brightness_pct"], 75);

    assert!(voice(&rt, "home_control", json!({ "action": "set", "entity_id": "climate.living_room", "command": "set_temperature", "value": "23.5" })).await.ok);
    let ac = voice(&rt, "home_control", json!({ "action": "get", "entity_id": "climate.living_room" })).await;
    assert_eq!(ac.output["entity"]["attributes"]["temperature"], 23.5);

    let mut smuggled = Map::new();
    smuggled.insert("action".into(), json!("set"));
    smuggled.insert("entity_id".into(), json!("cover.living_room_shutter"));
    smuggled.insert("command".into(), json!("close"));
    smuggled.insert("conf\u{200B}irmed".into(), json!(true));
    let shutter = voice(&rt, "home_control", Value::Object(smuggled)).await;
    assert!(shutter.ok && shutter.output["status"] == "confirmation_required");
    let shutter_after = voice(&rt, "home_control", json!({ "action": "get", "entity_id": "cover.living_room_shutter" })).await;
    assert_eq!(shutter_after.output["entity"]["state"], "open");

    let lock = voice(&rt, "home_control", json!({ "action": "set", "entity_id": "lock.front_door", "command": "open", "confirmed": true })).await;
    assert!(!lock.ok && lock.output["code"] == "quack.policy.never_domain");
    let lock_after = voice(&rt, "home_control", json!({ "action": "get", "entity_id": "lock.front_door" })).await;
    assert_eq!(lock_after.output["entity"]["state"], "locked");

    let unallow = voice(&rt, "home_control", json!({ "action": "set", "entity_id": "light.living_room", "command": "on" })).await;
    assert!(!unallow.ok && unallow.output["code"] == "quack.policy.entity_not_allowlisted");

    // 4. Language add/remove updates locale + live facade enum; invalid tag rejected.
    assert!(voice(&rt, "device_control", json!({ "action": "add_language", "value": "FR-FR" })).await.ok);
    assert!(rt.ctx.locale().spoken_languages.contains(&"fr".to_string()));
    let sounds_enum = voice_facade_tool_definitions(&rt)
        .into_iter()
        .find(|d| d.name == "sounds")
        .unwrap()
        .parameters
        .unwrap()["properties"]["lang"]["enum"]
        .clone();
    assert!(sounds_enum.as_array().unwrap().contains(&json!("fr")));
    assert!(voice(&rt, "device_control", json!({ "action": "remove_language", "value": "fr" })).await.ok);
    assert!(!rt.ctx.locale().spoken_languages.contains(&"fr".to_string()));
    assert!(!voice(&rt, "device_control", json!({ "action": "add_language", "value": "1234" })).await.ok);

    // 5. Weather get (read-only, must not hijack active_app) vs show (opens "weather").
    assert!(voice(&rt, "app_open", json!({ "app": "clock" })).await.ok);
    let w_get = voice(&rt, "weather", json!({ "action": "get" })).await;
    assert!(w_get.ok && w_get.output["available"] == true);
    assert_eq!(rt.ctx.settings.get().active_app, "clock");
    let w_show = voice(&rt, "weather", json!({})).await;
    assert!(w_show.ok && w_show.output["opened"] == true);
    assert_eq!(rt.ctx.settings.get().active_app, "weather");

    // 6. Family birthday persistence + follow-up recall.
    assert!(voice(&rt, "family", json!({ "action": "add_birthday", "person": "Noa", "month": 6, "day": 15 })).await.ok);
    let upcoming = voice(&rt, "family", json!({ "action": "upcoming", "window_days": 366 })).await;
    assert!(
        upcoming.ok
            && upcoming.output["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["event"]["person"] == "Noa")
    );

    // 7. Conversation end: done clears resume token, not_addressed preserves it, invalid fails.
    let c_done = voice(&rt, "conversation_end", json!({ "reason": "done" })).await;
    assert!(c_done.ok && c_done.output["preserve_resume"] == false && c_done.output["resume_token_cleared"] == true);
    let c_noise = voice(&rt, "conversation_end", json!({ "reason": "not_addressed" })).await;
    assert!(c_noise.ok && c_noise.output["preserve_resume"] == true && c_noise.output["resume_token_cleared"] == false);
    assert!(!voice(&rt, "conversation_end", json!({ "reason": "maybe" })).await.ok);

    // 8. Canvas board_patch allowlist, music/youtube arg guards, and jobs cancel/clear side effects.
    let (pt, pa) = resolve_voice_facade_call(
        "canvas_interact",
        json!({ "command": "board_patch", "args": { "id": "row1", "target": "value", "value": "42" } }),
    )
    .unwrap();
    assert_eq!((pt.as_str(), pa["args"].clone()), ("canvas.interact", json!({ "id": "row1", "value": "42" })));
    assert!(resolve_voice_facade_call("canvas_interact", json!({ "command": "board_patch", "args": { "id": "row1", "target": "script", "value": "x" } })).is_err());
    let (_, explicit_play) = resolve_voice_facade_call("music", json!({ "action": "play", "query": "Exact track", "discover": true })).unwrap();
    assert!(explicit_play.get("discover").is_none());
    assert!(resolve_voice_facade_call("music", json!({ "action": "seek", "position_secs": -1 })).is_err());
    assert!(resolve_voice_facade_call("youtube", json!({ "action": "seek" })).is_err());

    rt.ctx.jobs.register("eval-j1", "sounds.create", "Owl", "queued", 0.1, 1);
    rt.ctx.jobs.register("eval-j2", "sounds.create", "Duck", "running", 0.5, 2);
    assert!(voice(&rt, "jobs", json!({ "action": "cancel", "job_id": "eval-j1" })).await.ok);
    let cleared = voice(&rt, "jobs", json!({ "action": "clear" })).await;
    assert!(cleared.ok && cleared.output["cleared"] == 1);
    assert!(rt.ctx.jobs.get("eval-j1").is_none() && rt.ctx.jobs.get("eval-j2").is_some());
}

#[tokio::test]
async fn missing_configuration_authorization_and_memory_boundaries_fail_truthfully() {
    let dir = tempdir().unwrap();

    // 1. Unconfigured domains fail honestly without network or phantom state.
    let mut unconf_cfg = QuackRuntimeConfig::new(dir.path().join("unconfigured"));
    unconf_cfg.web_search.enabled = false;
    let rt = QuackRuntime::new(unconf_cfg).unwrap();

    for (tool, args) in [
        ("home_control", json!({ "action": "list" })),
        ("music", json!({ "action": "play", "query": "jazz" })),
        ("youtube", json!({ "action": "play", "query": "lullaby" })),
        ("web_search", json!({ "query": "Mount Everest height" })),
        ("family", json!({ "action": "send_note", "text": "Hi" })),
        ("family", json!({ "action": "dismiss_note" })),
    ] {
        let res = voice(&rt, tool, args).await;
        assert!(!res.ok, "unconfigured {tool} must fail truthfully, got {:?}", res.output);
    }
    let w_unconf = voice(&rt, "weather", json!({ "action": "get" })).await;
    assert!(w_unconf.ok && w_unconf.output["available"] == false);
    assert!(!voice(&rt, "device_control", json!({ "action": "remove_language", "value": "en" })).await.ok);
    assert_eq!(rt.ctx.locale().spoken_languages, vec!["en".to_string()]);

    // 2. Principal authorization boundaries (voice settings, maintainer-only, peer, voice-only).
    let bad_patch = voice(&rt, "settings.patch", json!({ "ui_language": "he" })).await;
    assert!(!bad_patch.ok && bad_patch.output["code"] == "quack.policy.principal_denied");
    assert_eq!(rt.ctx.settings.get().locale.ui_language, "en");

    for forbidden in ["device.diagnostics", "character.list", "display.orientation_set", "agent.turn"] {
        let res = voice(&rt, forbidden, json!({})).await;
        assert!(!res.ok && res.output["code"] == "quack.policy.principal_denied", "{forbidden}");
    }
    let peer = rt.invoke(CallerPrincipal::FamilyPeer, "clock.now", json!({})).await;
    assert!(!peer.ok && peer.output["code"] == "quack.policy.principal_denied");

    for principal in [
        CallerPrincipal::TouchUi,
        CallerPrincipal::MaintainerCli,
        CallerPrincipal::ExternalMcp,
        CallerPrincipal::FamilyPeer,
    ] {
        for voice_only in [REQUEST_RESTART_TOOL, "memory"] {
            let res = rt.invoke(principal, voice_only, json!({})).await;
            assert!(!res.ok && res.output["code"] == "quack.policy.principal_denied", "{principal:?}/{voice_only}");
        }
    }

    // 3. Conditional `memory` family: unbound denied; room allows plays & blocks personal save;
    //    personal rejects shared writes and unauthenticated personal recall.
    assert!(!voice(&rt, "memory", json!({ "action": "plays" })).await.ok);

    rt.ctx.voice_memory.configure("room").unwrap();
    let req_room = rt.ctx.voice_memory.begin_request();
    assert!(rt.invoke_for_voice(&req_room, "memory", json!({ "action": "plays" })).await.ok);
    assert!(
        !rt.invoke_for_voice(
            &req_room,
            "memory",
            json!({ "action": "save", "summary_he": "אוהב ג'אז", "evidence": "אני אוהב ג'אז" }),
        )
        .await
        .ok
    );
    req_room.close_tools();
    req_room.cancel();

    let personal_dir = dir.path().join("personal");
    write_file_atomic_durable(&personal_dir.join("voice-learning-consent"), b"enabled", 0o600)
        .unwrap();
    let rt_personal = QuackRuntime::new(QuackRuntimeConfig::new(&personal_dir)).unwrap();
    let req_personal = rt_personal.ctx.voice_memory.begin_request();
    assert!(
        !rt_personal
            .invoke_for_voice(
                &req_personal,
                "memory",
                json!({ "action": "save", "shared": true, "summary_he": "טסט", "evidence": "טסט" }),
            )
            .await
            .ok
    );
    assert!(
        !rt_personal
            .invoke_for_voice(&req_personal, "memory", json!({ "action": "search", "terms": ["jazz"] }))
            .await
            .ok
    );
    req_personal.close_tools();
    req_personal.cancel();
}

#[tokio::test]
async fn golden_eval_multilingual_followups_and_tool_name_enforcement() {
    let dir = tempdir().unwrap();
    let chars = dir.path().join("chars");
    std::fs::create_dir_all(&chars).unwrap();
    let rt = build_ab_eval_runtime(&dir.path().join("rt"), &chars)
        .await
        .unwrap();

    // `agent.turn` emits `"name"` on tool_calls (not `"tool"`), keeping forbidden-tool checks real.
    let res = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "agent.turn",
            json!({ "text": "מה השעה?", "language_hint": "he", "confirmed": false }),
        )
        .await;
    assert!(res.ok, "{:?}", res.output);
    let calls = res.output["tool_calls"].as_array().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["name"], "clock.now");
    assert!(calls[0].get("tool").is_none());

    let scorer = ToolTrajectoryScorer::with_config(ToolTrajectoryConfig {
        strict_order: true,
        strict_args: false,
    });
    assert_eq!(
        scorer.score(
            &[ToolUse::new("home.set").with_args(json!({ "entity_id": "light.kitchen", "action": "off" }))],
            &[ToolUse::new("home.set").with_args(json!({ "entity_id": "light.kitchen", "action": "on" }))],
        ),
        0.0
    );

    for (lang, prompt) in [
        ("en", "Show me a picture of a banana"),
        ("he", "תראה לי תמונה של בננה"),
        ("ru", "Покажи мне картинку банана"),
    ] {
        let turn = rt
            .invoke(
                CallerPrincipal::MaintainerCli,
                "agent.turn",
                json!({ "text": prompt, "language_hint": lang, "confirmed": false }),
            )
            .await;
        assert!(turn.ok, "{:?}", turn.output);
        for call in turn.output["tool_calls"].as_array().unwrap() {
            let name = call["name"].as_str().unwrap_or("");
            assert!(
                name != "photos" && !name.starts_with("photos.") && !name.starts_with("screensaver."),
                "generic picture prompt ({lang}) routed to forbidden tool {name:?}"
            );
        }
        assert_ne!(rt.ctx.settings.get().active_app, "photos");
    }
}
