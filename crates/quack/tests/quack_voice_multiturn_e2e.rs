// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

#![cfg(feature = "qa")]

#[path = "support/appliance_harness.rs"]
mod appliance_harness;

use std::time::Duration;

use appliance_harness::Appliance;
use quack::ui::Screen;
use quack_agent::pack_index::PackRecord;
use quack_agent::state::{HomeAdapter, MockHomeAdapter};
use quack_agent::voice::VoiceEvent;
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(3);

fn tool(call_id: &str, name: &str, arguments: Value) -> VoiceEvent {
    VoiceEvent::ToolCall {
        call_id: call_id.into(),
        name: name.into(),
        arguments,
    }
}

#[test]
fn model_tool_arguments_cannot_confirm_cover_movement() {
    let entity = "cover.living_room_shutter";
    let home = std::sync::Arc::new(MockHomeAdapter::sample_household());
    let initial = home.get_entity(entity).unwrap();
    let mut app = Appliance::new_with_home(Some(home.clone()), "");
    app.player.set_silent_tap(true, 48_000 * 8);
    app.controller
        .runtime()
        .ctx
        .safety
        .lock()
        .unwrap()
        .allowed_ha_entities
        .insert(entity.into());

    let voice = app.start_voice();
    assert!(app.wait(WAIT, |h| h.snap()["state"] == "listening"));
    voice.push(tool(
        "cover",
        "home_set",
        json!({"entity_id": entity, "action": "set_position", "position": 40, "confirmed": true}),
    ));
    assert!(app.wait(WAIT, |_| !voice.responses().is_empty()));
    assert_eq!(voice.responses()[0].1["status"], "confirmation_required");
    let observed = home.get_entity(entity).unwrap();
    assert_eq!(observed.state, initial.state);
    assert_eq!(observed.attributes, initial.attributes);
}

#[test]
fn test_voice_no_text_delta_leak_and_no_stop_error_flash() {
    let mut app = Appliance::new(false);
    app.player.set_silent_tap(true, 48_000 * 8);
    for (page, label) in [("clock", "Stop"), ("settings", "Voice bar")] {
        app.app(page);
        let route = if page == "clock" { "home" } else { "quack-settings" };
        assert!(app.wait(WAIT, |a| a.ui.screen.get_page() == route));
        let voice = app.start_voice();
        assert!(app.wait(WAIT, |h| h.snap()["state"] == "listening"));
        voice.push(VoiceEvent::InputTranscriptComplete(Some(
            "What time is it?".into(),
        )));
        voice.push(VoiceEvent::TextDelta("Thinking: call tool...".into()));
        let delta_visible = app.wait(Duration::from_millis(150), |h| {
            h.ui.screen.get_answer().contains("Thinking")
        });
        voice.push(VoiceEvent::OutputTranscript("It is 2:30 PM.".into()));
        voice.push(VoiceEvent::AudioPcm24k(vec![0; 4800]));
        assert!(app.wait(WAIT, |h| {
            h.snap()["state"] == "speaking"
                && h.ui.screen.get_answer().contains("2:30 PM")
        }));
        let answer = app.ui.screen.get_answer();
        app.settle(Duration::from_millis(300));
        let tree = app.ui.screen.qa_ui_tree().0;
        let control = tree["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["role"] == "Button" && e["label"] == label)
            .unwrap_or_else(|| panic!("missing {label} on {page}"));
        let center: [f32; 2] = serde_json::from_value(control["center"].clone()).unwrap();
        if page == "clock" {
            app.gesture(&[center]);
        } else {
            let bounds: [f32; 4] = serde_json::from_value(control["bounds"].clone()).unwrap();
            let start_y = (bounds[1] + bounds[3] - 12.0).min(bounds[1] + 64.0);
            let end_y = bounds[1] + 10.0;
            app.gesture(&[[center[0], start_y], [center[0], end_y]]);
        }
        let mut errors = Vec::new();
        app.wait(Duration::from_millis(520), |a| {
            let snapshot = a.snap();
            if snapshot["voice_error_visible"] == true || snapshot["voice_error"] != "" {
                errors.push(snapshot["voice_error"].clone());
            }
            false
        });
        assert!(
            voice.closed(),
            "Stop did not close the scripted voice transport"
        );
        let stopped = app.snap();
        assert_eq!(stopped["state"], "home");
        assert!(app.ui.screen.get_heard().is_empty());
        assert!(app.ui.screen.get_answer().is_empty());
        assert!(
            !delta_visible && answer == "It is 2:30 PM." && errors.is_empty(),
            "delta visibly flashed={delta_visible}, visible answer={answer}, Stop fade errors={errors:?}"
        );
    }
}

#[test]
fn test_voice_multiturn_stays_open_across_sound_until_end_tool() {
    let mut app = Appliance::new(false);
    app.player.set_silent_tap(true, 48_000 * 8);
    app.sound_fixture("duck");
    let voice = app.start_voice();
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    app.settle(Duration::from_millis(400)); // Drain the wake cue before capturing the lead-in.
    app.player.clear_tap();
    voice.push(VoiceEvent::InputTranscriptComplete(Some(
        "Play a duck".into(),
    )));
    voice.push(tool("duck", "sounds.play", json!({"subject":"duck"})));
    voice.push(VoiceEvent::OutputTranscript("Here comes a duck.".into()));
    let lead_pcm = (0..4_800)
        .flat_map(|i| {
            let sample = if i % 120 < 60 { 8_000i16 } else { -8_000 };
            sample.to_le_bytes()
        })
        .collect();
    voice.push(VoiceEvent::AudioPcm24k(lead_pcm));
    assert!(
        app.wait(WAIT, |a| {
            a.snap()["state"] == "speaking"
                && !voice.responses().is_empty()
                && a.player.tap_samples(48_000 * 8)
                    .iter()
                    .any(|sample| sample.unsigned_abs() > 4000)
        }),
        "the real mixer did not render the scripted lead-in"
    );
    assert_eq!(
        app.snap()["sound_playing"],
        false,
        "duck started over the lead-in"
    );
    voice.push(VoiceEvent::TurnComplete);
    let played = app.wait(WAIT, |a| {
        a.snap()["sounds_image_ready"] == true && a.snap()["sound_playing"] == true
    });
    app.player.clear_tap();
    app.settle(Duration::from_millis(650));
    assert!(app.pcm.iter().all(|s| *s == 0));
    let pcm_present = app.player.tap_samples(48_000 * 8).iter().any(|sample| *sample != 0);
    let resumed = app.wait(WAIT, |a| a.snap()["state"] == "listening" || voice.closed())
        && app.snap()["state"] == "listening";
    let stayed_open = !voice.closed();

    voice.push(VoiceEvent::InputTranscriptComplete(Some(
        "What is the time?".into(),
    )));
    voice.push(VoiceEvent::OutputTranscript("It is 2:30 PM.".into()));
    let second_answer = app.wait(Duration::from_millis(650), |a| {
        a.ui.screen.get_answer().as_str() == "It is 2:30 PM."
    });
    voice.push(VoiceEvent::TurnComplete);
    voice.push(VoiceEvent::InputTranscriptComplete(Some("Goodbye".into())));
    voice.push(tool("end", "conversation_end", json!({})));
    let ended = app.wait(Duration::from_millis(650), |_| {
        voice.closed()
            && voice
                .responses()
                .iter()
                .any(|(name, result)| name == "conversation_end" && result.get("error").is_none())
    });
    assert!(
        played && pcm_present && resumed && stayed_open && second_answer && ended,
        "duck playing={played}, duck PCM={pcm_present}, resumed Listening={resumed}, session stayed open={stayed_open}, turn 2 answer={second_answer}, end tool acknowledged and closed={ended}"
    );
}

#[test]
fn completed_answers_and_explicit_goodbye_persist_once() {
    let mut app = Appliance::new(false);
    app.player.set_silent_tap(true, 48_000 * 8);
    app.ui.screen.invoke_save_chat_toggled(true);
    let path = app.backlight.with_file_name("conversations.json");
    let load = || -> Vec<Value> {
        std::fs::read(&path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    };
    let voice = app.start_voice();
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    voice.push(VoiceEvent::OutputTranscript("It is seven.".into()));
    voice.push(VoiceEvent::AudioPcm24k(vec![25; 4800]));
    voice.push(VoiceEvent::TurnComplete);
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening" && load().len() == 1));
    voice.push(VoiceEvent::InputTranscriptComplete(Some("Goodbye.".into())));
    voice.push(VoiceEvent::OutputTranscript("See you soon.".into()));
    voice.push(VoiceEvent::AudioPcm24k(vec![32; 4800]));
    voice.push(tool("end", "conversation_end", json!({"reason": "done"})));
    assert!(app.wait(WAIT, |_| voice.closed() && load().len() == 2));
    let rows = load();
    assert_eq!(rows[0]["said"], "");
    assert_eq!(rows[0]["answer"], "It is seven.");
    assert_eq!(rows[1]["said"], "Goodbye.");
    assert_eq!(rows[1]["answer"], "See you soon.");
}

#[test]
fn test_unarchived_cat_never_substitutes_lion() {
    let mut app = Appliance::new(false);
    app.player.set_silent_tap(true, 48_000 * 8);
    app.sound_fixture("lion");
    let lion = app.controller.packs_dir().join("lion");
    app.controller
        .runtime()
        .ctx
        .pack_index
        .upsert(&PackRecord {
            canonical_id: "lion".into(),
            subject: "lion".into(),
            title: "Lion".into(),
            aliases_en: "lion".into(),
            aliases_he: String::new(),
            aliases_ru: String::new(),
            qualifier: String::new(),
            tags: "big cat".into(),
            generated: false,
            pinned: false,
            size_bytes: 0,
            last_played_at: 0,
            local_path: Some(lion.display().to_string()),
            thumb_path: None,
            archive_uri: None,
            sha256: String::new(),
            visual_format: "png".into(),
            audio_format: "pcm".into(),
            ..Default::default()
        })
        .unwrap();
    app.app("sounds");
    app.settle(Duration::from_millis(400));
    let result = app.call("sounds.play", json!({"subject":"cat"}));
    assert_eq!(result["status"], "cache_miss");
    assert!(
        result["create_job"].is_null(),
        "sounds.play cache_miss must not auto-create by default"
    );
    let created = app.controller.invoke_sync(
        quack_agent::CallerPrincipal::FamilyVoice, "sounds.play",
        json!({"subject":"cat","auto_create":true}),
    ).output;
    assert!(created["ask_parent"].is_string());
    let mut min_lit = usize::MAX;
    let mut stage_lion = false;
    app.wait(Duration::from_millis(450), |a| {
        let snap = a.snap();
        stage_lion |= snap["sounds_title"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("lion");
        let image = a.ui.screen.window().take_snapshot().unwrap();
        let lit = image
            .as_slice()
            .chunks_exact(1280)
            .skip(160)
            .take(480)
            .flat_map(|row| &row[160..1120])
            .filter(|p| p.r.max(p.g).max(p.b) > 24)
            .count();
        min_lit = min_lit.min(lit);
        false
    });
    let jobs = app
        .controller
        .runtime()
        .ctx
        .jobs
        .list(None, Some("sounds.create"))
        .jobs;
    let substituted = created["status"] != "cache_miss"
        || created.get("presentation").is_some_and(|v| !v.is_null())
        || stage_lion;
    let queued = jobs
        .iter()
        .any(|job| job.label.to_lowercase().contains("cat"));
    assert!(
        !substituted && min_lit >= 2304 && !queued,
        "cat substituted lion={substituted}, minimum lit center pixels={min_lit}, cat creation queued={queued}, result={result}"
    );
}

#[test]
fn test_sounds_different_plays_distinct_take() {
    let mut app = Appliance::new(false);
    app.player.set_silent_tap(true, 48_000 * 8);
    app.sound_fixture("duck");
    app.app("sounds");
    let first = app.call("sounds.play", json!({"subject":"duck"}));
    assert!(app.wait(WAIT, |a| a.snap()["sound_playing"] == true));
    let first_pcm = app.player.tap_samples(480);
    let next = app.call("sounds.different", json!({}));
    app.tick();
    assert!(app.wait(WAIT, |a| a.snap()["sound_playing"] == true));
    let second_pcm = app.player.tap_samples(480);
    assert_ne!(
        first["presentation"]["take_id"], next["presentation"]["take_id"],
        "take ID did not change"
    );
    assert_ne!(
        first_pcm, second_pcm,
        "distinct take IDs produced identical PCM"
    );
    assert!(first_pcm.iter().any(|n| *n != 0) && second_pcm.iter().any(|n| *n != 0));
    eprintln!(
        "distinct take IDs {} → {}, different PCM",
        first["presentation"]["take_id"], next["presentation"]["take_id"]
    );
}

fn tone(period: f32, millis: usize) -> VoiceEvent {
    VoiceEvent::AudioPcm24k(
        (0..24 * millis)
            .flat_map(|i| {
                let sample = (9000.0 * (i as f32 * std::f32::consts::TAU / period).sin()) as i16;
                sample.to_le_bytes()
            })
            .collect(),
    )
}

fn tone_level(pcm: &[i16], period: f32) -> f32 {
    pcm.chunks_exact(480)
        .map(|chunk| {
            let (sine, cosine) = chunk.iter().enumerate().fold((0.0, 0.0), |(s, c), (i, x)| {
                let (sin, cos) = (i as f32 * std::f32::consts::TAU / period).sin_cos();
                (s + f32::from(*x) * sin, c + f32::from(*x) * cos)
            });
            sine.hypot(cosine) / 240.0
        })
        .fold(0.0, f32::max)
}

#[test]
fn interrupted_drain_cancels_voice_and_pending_effect() {
    let mut app = Appliance::new(false);
    app.player.set_silent_tap(true, 48_000 * 8);
    app.sound_fixture("duck");
    let voice = app.start_voice();
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    app.settle(Duration::from_millis(400));
    app.player.clear_tap();

    voice.push(tool("duck", "sounds_play", json!({"subject":"duck"})));
    assert!(app.wait(WAIT, |_| voice.responses().len() == 1));
    voice.push(tone(120.0, 1600));
    voice.push(VoiceEvent::TurnComplete);
    assert!(
        app.wait(WAIT, |a| tone_level(&a.player.tap_samples(480), 240.0)
            > 2200.0)
    );
    // Let the drain take ownership while speech remains queued, then barge in.
    app.settle(Duration::from_millis(120));
    voice.push(VoiceEvent::Interrupted);
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    app.player.clear_tap();
    voice.push(VoiceEvent::InputTranscriptComplete(Some(
        "What time is it?".into(),
    )));
    voice.push(tone(48.0, 180));
    voice.push(VoiceEvent::TurnComplete);
    app.settle(Duration::from_millis(400));
    let pcm = app.player.tap_samples(48_000 * 8);
    let old_speech = tone_level(&pcm, 240.0);
    let followup = tone_level(&pcm, 96.0);
    eprintln!("barge-in after TurnComplete: old speech={old_speech:.0}, follow-up={followup:.0}");
    assert!(!voice.closed());
    assert!(
        old_speech < 2200.0 && followup > 2200.0,
        "old speech level {old_speech:.0}, follow-up speech level {followup:.0}",
    );
    assert!(
        !app.controller
            .runtime()
            .ctx
            .sounds
            .active()
            .is_some_and(|s| s.playing && !s.audio_stopped),
        "interruption left active unstopped sound audio that could escape when the voice session closed",
    );
}

fn active_ranges(pcm: &[i16], period: f32, threshold: f32) -> Vec<std::ops::Range<usize>> {
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    for (frame, chunk) in pcm.chunks_exact(480).enumerate() {
        if tone_level(chunk, period) > threshold {
            if let Some(last) = ranges.last_mut()
                && last.end == frame
            {
                last.end += 1;
            } else {
                ranges.push(frame..frame + 1);
            }
        }
    }
    ranges
}

#[test]
fn cached_whale_has_one_intro_and_one_effect_on_tool_replay() {
    let mut app = Appliance::new(false);
    app.player.set_silent_tap(true, 48_000 * 8);
    let created = app.call(
        "sounds.create",
        json!({"subject":"whale","wait":true,"ready_preference":"quiet"}),
    );
    assert_eq!(created["job"]["state"], "installed");
    let voice = app.start_voice();
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    app.settle(Duration::from_millis(400));
    let initial_prompts = voice.prompt_count();
    app.player.clear_tap();
    voice.push(VoiceEvent::InputTranscriptComplete(Some(
        "Play a whale sound.".into(),
    )));
    voice.push(tool("whale", "sounds", json!({"action":"play","subject":"whale"})));
    assert!(app.wait(WAIT, |_| voice.responses().len() == 1));
    let presentation = voice.responses()[0].1["presentation"]["presentation_id"].clone();
    assert_eq!(voice.responses()[0].1["status"], "playing");
    const CAPTION: &str = "Here’s a whale.";
    voice.push(VoiceEvent::OutputTranscript(CAPTION.into()));
    voice.push(tone(120.0, 180));
    assert!(app.wait(WAIT, |a| {
        a.ui.screen.get_answer().as_str() == CAPTION
            && tone_level(&a.player.tap_samples(480), 240.0) > 4000.0
    }));

    voice.push(tool("whale", "sounds", json!({"action":"play","subject":"whale"})));
    // Feed a second, separated synthetic intro only when the provider would
    // receive another generation trigger from a duplicate tool response.
    let repeated = app.wait(Duration::from_millis(280), |_| voice.responses().len() > 1);
    if repeated {
        app.settle(Duration::from_millis(280));
        voice.push(tone(120.0, 180));
    }
    voice.push(VoiceEvent::TurnComplete);
    assert!(app.wait(WAIT, |a| a.snap()["sound_playing"] == true));
    app.settle(Duration::from_millis(700));
    let pcm = app.player.tap_samples(48_000 * 8);
    let intro = active_ranges(&pcm, 240.0, 4000.0);
    // StreamResampler holds up to ~10 ms (1 frame) until TurnComplete calls finish()
    // after the 280 ms dedup wait, so count sustained spoken bursts (>= 50 ms) and
    // verify total active frames match one 180 ms intro rather than two.
    let intro_bursts: Vec<_> = intro.iter().filter(|r| r.len() >= 5).collect();
    let intro_frames: usize = intro.iter().map(|r| r.len()).sum();
    let effect = active_ranges(&pcm, 48_000.0 / 440.0, 2200.0);
    eprintln!(
        "cached whale: intro={intro:?} (bursts={}, frames={intro_frames}), effect={effect:?}, duplicate response={repeated}",
        intro_bursts.len()
    );
    assert!(!repeated, "duplicate tool call produced a second tool response");
    assert_eq!(voice.prompt_count(), initial_prompts);
    assert_eq!(
        (intro_bursts.len(), effect.len()),
        (1, 1),
        "mixer starts from duplicate tool response={repeated}, intro={intro:?}, effect={effect:?}"
    );
    assert!(
        (14..=22).contains(&intro_frames),
        "expected one ~180 ms intro (14..=22 10ms frames), got {intro_frames} ({intro:?})"
    );
    assert!(intro.last().unwrap().end <= effect[0].start);
    assert!(app.pcm.iter().all(|sample| *sample == 0));
    assert_eq!(
        json!(
            app.controller
                .runtime()
                .ctx
                .sounds
                .active()
                .unwrap()
                .presentation_id
        ),
        presentation
    );
}

#[test]
fn sound_request_touch_actions_follow_the_spoken_language_in_both_orientations() {
    let mut app = Appliance::new(false);
    app.player.set_silent_tap(true, 48_000 * 8);
    app.app("sounds");
    for (lang, stance, width, height) in [("en", "landscape", 1280, 800), ("he", "portrait", 800, 1280)] {
        app.call("display.orientation_set", json!({"mode": stance}));
        assert!(app.wait(WAIT, |a| a.snap()["viewport_width"] == width && a.snap()["viewport_height"] == height));
        for send in [false, true] {
            let subject = if lang == "he" { "whale" } else { "dragon" };
            let result = app.controller.invoke_sync(quack_agent::CallerPrincipal::FamilyVoice,
                "sounds.play", json!({"subject":subject,"lang":lang}));
            assert!(result.output["ask_parent"].is_string());
            assert!(app.wait(WAIT, |a| a.ui.screen.has_sound_request()));
            app.settle(Duration::from_millis(260));
            if !send && let Some(dir) = std::env::var_os("QUACK_QA_MATRIX_DIR") {
                let path = std::path::PathBuf::from(dir);
                std::fs::create_dir_all(&path).unwrap();
                app.save(&path.join(format!("request-{stance}.png")));
            }
            let x = width as f32 / 2.0 + if send == (lang == "en") { 140.0 } else { -140.0 };
            let y = height as f32 / 2.0 + 102.0;
            app.gesture(&[[x, y]]);
            if send {
                let expected = if lang == "he" { 2 } else { 1 };
                assert!(app.wait(WAIT, |a| a.call("device.diagnostics",json!({}))["sound_requests"]["pending"]==expected));
                app.call("sounds.close",json!({}));
            }
            assert!(app.wait(WAIT, |a| !a.ui.screen.has_sound_request()));
        }
    }
    assert!(app.controller.runtime().ctx.jobs.list(None, Some("sounds.create")).jobs.is_empty());
    assert!(app.pcm.iter().all(|sample| *sample == 0));
}

#[test]
fn missing_whale_only_queues_a_request_after_a_spoken_yes() {
    answer_missing_sound("en", "Yes, please.", 1);
}

#[test]
fn hebrew_decline_dismisses_without_saving_or_calling_a_provider() {
    answer_missing_sound("he", "לא תודה", 0);
}

#[test]
fn hebrew_accept_queues_only_the_requested_sound() {
    answer_missing_sound("he", "כן, בבקשה.", 1);
}

fn answer_missing_sound(lang: &str, answer: &str, expected: usize) {
    let mut app = Appliance::new(false);
    // The household speaks both languages while the display stays in English.
    app.controller.runtime().ctx.set_locale(quack_agent::state::LocaleConfig {
        ui_language: "en".into(),
        spoken_languages: vec!["en".into(), "he".into()],
        follow_spoken_language: true,
    });
    app.player.set_silent_tap(true, 48_000 * 8);
    let voice = app.start_voice();
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    app.settle(Duration::from_millis(400));
    let initial_prompts = voice.prompt_count();
    app.player.clear_tap();
    voice.push(VoiceEvent::InputTranscriptComplete(Some(
        if lang == "he" { "איזה קול עושה לווייתן?" } else { "Play a whale sound." }.into(),
    )));
    voice.push(tool(
        "miss",
        "sounds",
        json!({"action":"play","subject":"whale","lang":lang}),
    ));
    assert!(app.wait(WAIT, |_| !voice.responses().is_empty()));
    let (_, result) = &voice.responses()[0];
    assert_eq!(result["status"], "cache_miss");
    assert!(result["create_job"].is_null());
    let question = result["ask_parent"].as_str().unwrap().to_owned();
    assert_eq!(result["reply_lang"], lang);
    assert_eq!(
        question,
        if lang == "he" {
            "עדיין אין לי צליל כזה. לשלוח בקשה להורים?"
        } else {
            "I don’t have that one yet. Ask a parent?"
        }
    );
    assert!(result.get("presentation_id").is_none());
    assert!(result.get("offer").is_none());
    assert_eq!(app.call("device.diagnostics", json!({}))["sound_requests"]["pending"],0);
    voice.push(VoiceEvent::OutputTranscript(question.clone()));
    voice.push(tone(120.0, 180));
    // Direction markers belong to the visual caption, never the spoken text.
    let caption = quack::ui::bidi::wrap_rtl_isolate(&question);
    assert!(app.wait(WAIT, |a| {
        a.ui.screen.get_answer().as_str() == caption
            && tone_level(&a.player.tap_samples(480), 240.0) > 4000.0
    }));
    voice.push(VoiceEvent::TurnComplete);
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    app.settle(Duration::from_millis(400));
    voice.push(VoiceEvent::InputTranscriptComplete(Some(answer.into())));
    assert!(app.wait(WAIT, |a| {
        a.controller.runtime().ctx.traces.recent(4).iter().any(|trace|
            trace.tools.iter().any(|t| t.tool == "sounds.answer_request"))
    }));
    assert_eq!(app.call("device.diagnostics", json!({}))["sound_requests"]["pending"],expected);
    assert!(app.controller.runtime().ctx.jobs.list(None,Some("sounds.create")).jobs.is_empty());
    assert!(app.controller.runtime().ctx.sounds.active().is_none());
    assert_eq!(voice.prompt_count(), initial_prompts);
    assert_eq!(voice.responses().len(), 1);
    assert!(app.pcm.iter().all(|sample| *sample == 0));
}

struct GatedSoundAudio(tokio::sync::Notify);

#[async_trait::async_trait]
impl quack_agent::sounds_pipeline::AudioProvider for GatedSoundAudio {
    async fn fetch_audio(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<quack_agent::sounds_pipeline::AudioAsset, String> {
        use quack_agent::sounds_pipeline::FixtureAudioProvider;

        self.0.notified().await;
        FixtureAudioProvider::default()
            .fetch_audio(subject, qualifier)
            .await
    }
}

#[test]
fn sound_generated_during_followup_stays_in_background() {
    let provider = std::sync::Arc::new(GatedSoundAudio(tokio::sync::Notify::new()));
    let mut app = Appliance::new_with_sound_audio(provider.clone());
    app.player.set_silent_tap(true, 48_000 * 8);
    let voice = app.start_voice();
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    app.settle(Duration::from_millis(400));
    voice.push(tool(
        "miss",
        "sounds_play",
        json!({"subject":"wooden whistle","auto_create":true}),
    ));
    assert!(app.wait(WAIT, |_| voice.responses().len() == 1));
    assert!(voice.responses()[0].1["create_job"].is_null());
    // A separate maintainer fixture may finish while a family turn is active.
    let job_id = app.call("sounds.create",json!({"subject":"wooden whistle"}))["job"]["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    voice.push(VoiceEvent::OutputTranscript(
        "I don’t have this sound yet. Ask a parent?".into(),
    ));
    voice.push(VoiceEvent::TurnComplete);
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    app.player.clear_tap();

    voice.push(VoiceEvent::InputTranscriptComplete(Some(
        "What time is it?".into(),
    )));
    voice.push(tool("time", "clock_now", json!({})));
    assert!(app.wait(WAIT, |_| voice.responses().len() == 2));
    voice.push(VoiceEvent::OutputTranscript("It is 2:30 PM.".into()));
    voice.push(tone(30.0, 180));
    voice.push(VoiceEvent::TurnComplete);
    provider.0.notify_one();
    assert!(app.wait(WAIT, |a| {
        a.controller
            .runtime()
            .ctx
            .jobs
            .get(&job_id)
            .is_some_and(|job| job.status == quack_agent::jobs::JobStatus::Ready)
    }));
    app.settle(Duration::from_millis(750));

    let pcm = app.player.tap_samples(48_000 * 8);
    assert_eq!(active_ranges(&pcm, 60.0, 2200.0).len(), 1);
    assert!(active_ranges(&pcm, 48_000.0 / 440.0, 2200.0).is_empty());
    assert!(app.controller.runtime().ctx.sounds.active().is_none());
    assert!(app.pcm.iter().all(|sample| *sample == 0));
    assert!(!voice.closed());
}

#[test]
fn interrupting_an_active_effect_allows_followup_speech() {
    let mut app = Appliance::new(false);
    app.player.set_silent_tap(true, 48_000 * 8);
    app.sound_fixture("duck");
    let voice = app.start_voice();
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    app.settle(Duration::from_millis(400));
    app.player.clear_tap();
    voice.push(tool("duck", "sounds_play", json!({"subject":"duck"})));
    assert!(app.wait(WAIT, |_| !voice.responses().is_empty()));
    voice.push(tone(30.0, 120)); // "Here's a duck!"
    voice.push(VoiceEvent::TurnComplete);
    assert!(app.wait(WAIT, |a| {
        let tap = a.player.tap_samples(480);
        tone_level(&tap, 71.0).max(tone_level(&tap, 96.0)) > 8000.0
    }));
    assert!(active_ranges(&app.player.tap_samples(48_000 * 8), 240.0, 4000.0).is_empty());

    voice.push(VoiceEvent::Interrupted);
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    app.player.clear_tap();
    voice.push(VoiceEvent::InputTranscriptComplete(Some(
        "What time is it?".into(),
    )));
    voice.push(VoiceEvent::OutputTranscript("It is 2:30 PM.".into()));
    voice.push(tone(30.0, 180));
    assert!(app.wait(WAIT, |a| {
        a.snap()["state"] == "speaking" && tone_level(&a.player.tap_samples(480), 60.0) > 2200.0
    }));
    voice.push(VoiceEvent::TurnComplete);
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    let pcm = app.player.tap_samples(48_000 * 8);
    assert!(active_ranges(&pcm, 71.0, 8000.0).is_empty());
    assert!(active_ranges(&pcm, 96.0, 8000.0).is_empty());
    assert_eq!(active_ranges(&pcm, 60.0, 2200.0).len(), 1);
    assert!(app.pcm.iter().all(|sample| *sample == 0));
    assert!(!voice.closed());
}

#[test]
fn premature_turn_complete_with_in_flight_sound_tool_never_overlaps_speech_or_drops_trace() {
    // Reproduces Unit 01 Bug V1 (`models/gemini-3.8-live` emitting `TurnComplete` alongside
    // `ToolCall` while `in_flight_tools` is non-empty on `sounds.play`).
    let mut app = Appliance::new(false);
    app.player.set_silent_tap(true, 48_000 * 8);
    app.sound_fixture("duck");
    let voice = app.start_voice();
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    app.settle(Duration::from_millis(400));
    app.player.clear_tap();

    voice.push(VoiceEvent::InputTranscriptComplete(Some(
        "What sound does a duck make?".into(),
    )));
    // Push ToolCall and immediately follow with premature sub-turn TurnComplete before the tool
    // task completes (exact Gemini 3.8 Live wire ordering).
    voice.push(tool("duck-38", "sounds.play", json!({"subject": "duck"})));
    voice.push(VoiceEvent::TurnComplete);

    // Wait for toolResponse; duck sound MUST NOT start playing before Gemini finishes speaking!
    assert!(app.wait(WAIT, |_| voice.responses().len() == 1));
    assert_eq!(voice.responses()[0].1["status"], "playing");
    app.settle(Duration::from_millis(250));
    assert_eq!(
        app.snap()["sound_playing"],
        false,
        "duck Sound Pack started prematurely before post-tool speech arrived"
    );

    // Now Gemini speaks its post-tool intro and sends the real final TurnComplete.
    voice.push(VoiceEvent::OutputTranscript("Here's a duck!".into()));
    voice.push(tone(120.0, 180));
    assert!(app.wait(WAIT, |a| {
        a.snap()["state"] == "speaking" && tone_level(&a.player.tap_samples(480), 240.0) > 4000.0
    }));
    assert_eq!(
        app.snap()["sound_playing"],
        false,
        "duck Sound Pack overlapped Gemini's spoken intro"
    );
    voice.push(VoiceEvent::TurnComplete);

    // After spoken intro drains, duck Sound Pack plays cleanly with ZERO overlap.
    assert!(app.wait(WAIT, |a| a.snap()["sound_playing"] == true));
    app.settle(Duration::from_millis(750));
    let pcm = app.player.tap_samples(48_000 * 8);
    let intro = active_ranges(&pcm, 240.0, 4000.0);
    let mut effect = active_ranges(&pcm, 71.0, 8000.0);
    effect.extend(active_ranges(&pcm, 96.0, 8000.0));
    effect.sort_by_key(|r| r.start);
    assert!(
        !intro.is_empty() && !effect.is_empty(),
        "expected both spoken intro and duck effect PCM; intro={intro:?}, effect={effect:?}"
    );
    assert!(
        intro.last().unwrap().end <= effect[0].start,
        "spoken intro overlapped duck Sound Pack: intro={intro:?}, effect={effect:?}"
    );

    // Voice trace must have recorded `sounds.play` (not dropped as `late = true` with `tools: []`).
    let traces = app.controller.runtime().ctx.traces.recent(10);
    assert!(
        traces
            .iter()
            .any(|t| t.tools.iter().any(|tool| tool.tool == "sounds.play" && tool.ok)),
        "expected VoiceTrace to record sounds.play tool call; traces={traces:?}"
    );
    assert!(app.pcm.iter().all(|sample| *sample == 0));
    assert!(!voice.closed());
}

struct RecordingVoice {
    input: tokio::sync::mpsc::UnboundedSender<VoiceEvent>,
    events: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<VoiceEvent>>,
    pcm_bytes: std::sync::atomic::AtomicUsize,
}

impl RecordingVoice {
    fn new() -> Self {
        let (input, events) = tokio::sync::mpsc::unbounded_channel();
        Self {
            input,
            events: tokio::sync::Mutex::new(events),
            pcm_bytes: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn push(&self, event: VoiceEvent) {
        let _ = self.input.send(event);
    }

    fn pcm_bytes(&self) -> usize {
        self.pcm_bytes.load(std::sync::atomic::Ordering::Acquire)
    }
}

#[async_trait::async_trait]
impl quack_agent::voice::VoiceSession for RecordingVoice {
    fn backend_name(&self) -> &'static str {
        "recording-qa"
    }

    async fn send_pcm16_16k(&self, pcm_bytes: &[u8]) -> Result<(), String> {
        self.pcm_bytes
            .fetch_add(pcm_bytes.len(), std::sync::atomic::Ordering::AcqRel);
        Ok(())
    }

    async fn commit_audio(&self) -> Result<(), String> {
        Ok(())
    }

    async fn send_text(&self, _text: &str) -> Result<(), String> {
        Ok(())
    }

    async fn send_tool_response(
        &self,
        _call_id: &str,
        _name: &str,
        _response: Value,
    ) -> Result<(), String> {
        Ok(())
    }

    async fn interrupt(&self) -> Result<(), String> {
        Ok(())
    }

    async fn next_event(&self, timeout: Duration) -> Result<Option<VoiceEvent>, String> {
        let mut rx = self.events.lock().await;
        match tokio::time::timeout(timeout, rx.recv()).await {
            Ok(ev) => Ok(ev),
            Err(_) => Ok(None),
        }
    }

    async fn close(&self) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn active_sound_blocks_mic_pcm_uplink_despite_speaking_and_resume_events() {
    // Reproduces Unit 01 Bug V2 end-to-end: while a Sound Pack is playing, stray
    // QuackVoiceSpeaking / QuackVoiceResumeListening events + incoming MicFrames must NEVER
    // forward a single PCM byte to Gemini Live until AudioEvent::Finished retires the sound.
    let mut app = Appliance::new(false);
    app.player.set_silent_tap(true, 48_000 * 8);
    let voice = std::sync::Arc::new(RecordingVoice::new());
    app.controller.inject_qa_voice(voice.clone());
    app.core_tx
        .send(quack::core::CoreEvent::Ui(quack::core::UiEvent::Talk))
        .unwrap();
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    voice.push(VoiceEvent::SessionReady);
    app.settle(Duration::from_millis(60));

    let make_mic_frame = |index: u64| audio::CaptureFrame {
        samples: vec![6_000i16; 320].into(),
        index,
        level: audio::Level::of(&[6_000i16; 320]),
    };

    // Baseline: while listening normally, mic PCM reaches the session.
    app.core_tx
        .send(quack::core::CoreEvent::MicFrame {
            frame: make_mic_frame(1),
            wake_preroll: false,
        })
        .unwrap();
    assert!(
        app.wait(WAIT, |_| voice.pcm_bytes() >= 640),
        "expected baseline mic frame to reach VoiceSession"
    );

    // Sound Pack starts -> mic paused. Inject QuackVoiceSpeaking + QuackVoiceResumeListening +
    // loud MicFrames while sound is active -> zero new PCM bytes may reach Gemini Live!
    let sound_id = audio::SourceId(99);
    app.core_tx
        .send(quack::core::CoreEvent::QuackSoundStarted(sound_id))
        .unwrap();
    app.settle(Duration::from_millis(40));
    let before_sound_bytes = voice.pcm_bytes();

    app.core_tx
        .send(quack::core::CoreEvent::QuackVoiceSpeaking)
        .unwrap();
    app.core_tx
        .send(quack::core::CoreEvent::QuackVoiceResumeListening)
        .unwrap();
    for idx in 2..8 {
        app.core_tx
            .send(quack::core::CoreEvent::MicFrame {
                frame: make_mic_frame(idx),
                wake_preroll: false,
            })
            .unwrap();
    }
    app.settle(Duration::from_millis(120));
    assert_eq!(
        voice.pcm_bytes(),
        before_sound_bytes,
        "mic PCM leaked into Gemini Live while Sound Pack was actively playing"
    );

    // Once Sound Pack finishes and the 420 ms acoustic reverb tail mute elapses:
    // 1. A short non-speech spike / <250 ms grunt stays gated in the 360 ms follow-up pre-roll
    //    and sends 0 bytes to Gemini Live.
    // 2. Sustained real human speech (>= 260 ms) confirms onset and flushes the full pre-roll
    //    from t = 0 into Gemini Live.
    app.core_tx
        .send(quack::core::CoreEvent::Audio(audio::AudioEvent::Finished(
            sound_id,
        )))
        .unwrap();
    app.settle(Duration::from_millis(460));
    app.core_tx
        .send(quack::core::CoreEvent::MicFrame {
            frame: make_mic_frame(10),
            wake_preroll: false,
        })
        .unwrap();
    app.settle(Duration::from_millis(80));
    assert_eq!(
        voice.pcm_bytes(),
        before_sound_bytes,
        "non-speech / <250 ms transient after Sound Pack must NOT reach Gemini Live"
    );

    let wav_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/e2e-okay-alfred-what-time.wav");
    let speech_samples: Vec<i16> = hound::WavReader::open(&wav_path)
        .unwrap()
        .samples::<i16>()
        .map(Result::unwrap)
        .collect();
    let speech_frames: Vec<&[i16]> = speech_samples
        .chunks_exact(320)
        .skip_while(|c| audio::Level::of(c).rms_dbfs < -35.0)
        .take(24)
        .collect();
    for (i, chunk) in speech_frames.iter().enumerate() {
        app.core_tx
            .send(quack::core::CoreEvent::MicFrame {
                frame: audio::CaptureFrame {
                    samples: chunk.to_vec().into(),
                    index: 20 + i as u64,
                    level: audio::Level::of(chunk),
                },
                wake_preroll: false,
            })
            .unwrap();
    }
    app.tick();
    assert!(
        app.wait(WAIT, |_| voice.pcm_bytes() >= before_sound_bytes + speech_frames.len() * 640),
        "expected sustained follow-up speech after Sound Pack to flush pre-roll and stream to Gemini"
    );
}

#[test]
fn wake_chime_defaults_on_and_runtime_disable_keeps_talk_tap_chime() {
    let mut app = Appliance::new(false);
    app.player.set_silent_tap(true, 48_000 * 4);
    app.player.clear_tap();

    let wake = wakeword::WakeDetection {
        id: "hey_quack".into(),
        phrase: "Hey Quack".into(),
        engine: wakeword::WakeEngineKind::MicroWakeWord,
        score: 0.96,
        threshold: 0.5,
        language_hint: Some("en".into()),
        at: Duration::from_secs(1),
        at_samples: 16_000,
    };

    // 1. Default hands-free wake word (`wake_chime = true` default) -> Listening with soft chime PCM.
    let wake_voice = std::sync::Arc::new(quack::quack_qa::ScriptedVoice::default());
    app.controller.inject_qa_voice(wake_voice);
    app.core_tx
        .send(quack::core::CoreEvent::QuackWakeDetected(wake.clone()))
        .unwrap();
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    app.settle(Duration::from_millis(650));
    let default_wake_pcm = app.player.tap_samples(48_000 * 2);
    assert!(
        default_wake_pcm.iter().any(|&s| s != 0),
        "default hands-free wake must play the soft wake chime in 0 dB AudioTap"
    );
    app.core_tx
        .send(quack::core::CoreEvent::Ui(quack::core::UiEvent::Stop))
        .unwrap();
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "home"));
    app.settle(Duration::from_millis(60));

    // 2. Runtime toggle `wake_chime = false` -> hands-free wake emits 0 wake chime PCM.
    app.controller
        .runtime()
        .ctx
        .settings
        .patch(quack_agent::state::SettingsPatch {
            wake_chime: Some(false),
            ..Default::default()
        })
        .unwrap();
    app.player.clear_tap();
    let silent_wake_voice = std::sync::Arc::new(quack::quack_qa::ScriptedVoice::default());
    app.controller.inject_qa_voice(silent_wake_voice);
    app.core_tx
        .send(quack::core::CoreEvent::QuackWakeDetected(wake))
        .unwrap();
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    app.settle(Duration::from_millis(300));
    let wake_pcm = app.player.tap_samples(48_000 * 2);
    assert!(
        wake_pcm.iter().all(|&s| s == 0),
        "wake_chime=false hands-free wake must be 100% silent"
    );

    // 3. Stop and verify explicit Talk tap still plays the wake cue.
    app.core_tx
        .send(quack::core::CoreEvent::Ui(quack::core::UiEvent::Stop))
        .unwrap();
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "home"));
    app.player.clear_tap();

    let _talk_voice = app.start_voice();
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    app.settle(Duration::from_millis(300));
    let talk_pcm = app.player.tap_samples(48_000 * 2);
    assert!(
        talk_pcm.iter().any(|&s| s != 0),
        "explicit touchscreen Talk tap must still play the wake cue"
    );
}

#[test]
fn rapid_double_interruption_clears_stale_audio_and_executes_followup() {
    let mut app = Appliance::new(false);
    app.player.set_silent_tap(true, 48_000 * 10);
    let voice = app.start_voice();
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    app.settle(Duration::from_millis(300));

    // Epoch 1: start speaking at 200 Hz (period 240.0 @ 48 kHz), then interrupt.
    app.player.clear_tap();
    voice.push(VoiceEvent::InputTranscriptComplete(Some(
        "Tell me a long story.".into(),
    )));
    voice.push(VoiceEvent::OutputTranscript(
        "Epoch one story starts here.".into(),
    ));
    voice.push(tone(120.0, 500));
    assert!(app.wait(WAIT, |a| {
        a.snap()["state"] == "speaking" && tone_level(&a.player.tap_samples(480), 240.0) > 4000.0
    }));
    voice.push(VoiceEvent::Interrupted);
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));

    // Epoch 2: immediately speak a second interrupted turn at 400 Hz (period 120.0 @ 48 kHz).
    app.player.clear_tap();
    voice.push(VoiceEvent::InputTranscriptComplete(Some(
        "Actually check the weather.".into(),
    )));
    voice.push(VoiceEvent::OutputTranscript(
        "Epoch two weather forecast starts.".into(),
    ));
    voice.push(tone(60.0, 500));
    assert!(app.wait(WAIT, |a| {
        a.snap()["state"] == "speaking" && tone_level(&a.player.tap_samples(480), 120.0) > 4000.0
    }));
    voice.push(VoiceEvent::Interrupted);
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));

    // Epoch 3: clean follow-up tool + 600 Hz response (period 80.0 @ 48 kHz) after double interrupt.
    app.settle(Duration::from_millis(80));
    app.player.clear_tap();
    voice.push(VoiceEvent::InputTranscriptComplete(Some(
        "No, what time is it?".into(),
    )));
    voice.push(tool("t-follow", "clock_now", json!({})));
    assert!(app.wait(WAIT, |_| {
        voice
            .responses()
            .iter()
            .any(|(name, res)| name == "clock_now" && res.get("error").is_none())
    }));
    voice.push(VoiceEvent::OutputTranscript("It is 2:30 PM.".into()));
    voice.push(tone(40.0, 220));
    assert!(app.wait(WAIT, |a| {
        a.ui.screen.get_answer().as_str() == "It is 2:30 PM."
    }));
    let pre_drain_answer = app.ui.screen.get_answer();
    assert!(
        pre_drain_answer.as_str() == "It is 2:30 PM."
            && !pre_drain_answer.contains("Epoch one")
            && !pre_drain_answer.contains("Epoch two"),
        "stale transcript leaked into Epoch 3 UI: answer={pre_drain_answer:?}"
    );
    voice.push(VoiceEvent::TurnComplete);
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    app.settle(Duration::from_millis(120));

    let epoch3_pcm = app.player.tap_samples(48_000 * 3);
    let epoch3_lvl = tone_level(&epoch3_pcm, 80.0);
    let epoch1_bleed = tone_level(&epoch3_pcm, 240.0);
    let epoch2_bleed = tone_level(&epoch3_pcm, 120.0);
    assert!(
        epoch3_lvl > 4000.0 && epoch1_bleed < 1000.0 && epoch2_bleed < 1000.0,
        "expected clean Epoch 3 audio without stale Epoch 1/2 bleed: epoch3={epoch3_lvl}, bleed1={epoch1_bleed}, bleed2={epoch2_bleed}"
    );
    assert!(app.pcm.iter().all(|sample| *sample == 0));
    assert!(!voice.closed());
}

#[test]
fn delayed_speech_after_terminal_silent_ack_never_reaches_the_mix() {
    let mut app = Appliance::new(false);
    app.player.set_silent_tap(true, 48_000 * 8);
    app.controller.set_qa_close_on_terminal_turn(true);
    let voice = app.start_voice();
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    app.settle(Duration::from_millis(900));
    voice.push(tool("stop", "media_stop", json!({})));
    assert!(app.wait(WAIT, |_| !voice.responses().is_empty()));
    app.player.clear_tap();
    voice.push(VoiceEvent::OutputTranscript("Stale reply.".into()));
    voice.push(tone(40.0, 240));
    voice.push(VoiceEvent::TurnComplete);
    assert!(app.wait(WAIT, |a| voice.closed() && a.snap()["state"] == "home"));
    app.settle(Duration::from_millis(250));
    assert!(active_ranges(&app.player.tap_samples(48_000 * 8), 80.0, 2200.0).is_empty());
    assert!(!app.ui.screen.get_answer().contains("Stale reply"));
    assert!(app.pcm.iter().all(|s| *s == 0));
}

#[test]
fn sounds_play_strips_take_subtitle_and_defers_screen_eye_until_after_leadin() {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use quack::core::{CoreEvent, UiEvent};
    use quack_agent::state::{SoundImage, SoundPackEntry, SoundTake};
    use quack_agent::voice::VoiceSession;

    #[derive(Debug, Clone)]
    enum WireRecord {
        SilentContext(String),
        ScreenFrame(String),
        ToolResponse { name: String, response: Value },
    }

    struct RecordingVoiceSession {
        events_tx: tokio::sync::mpsc::UnboundedSender<VoiceEvent>,
        events_rx: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<VoiceEvent>>,
        records: Mutex<Vec<WireRecord>>,
        closed: std::sync::atomic::AtomicBool,
    }

    impl RecordingVoiceSession {
        fn new() -> Self {
            let (events_tx, events_rx) = tokio::sync::mpsc::unbounded_channel();
            Self {
                events_tx,
                events_rx: tokio::sync::Mutex::new(events_rx),
                records: Mutex::new(Vec::new()),
                closed: std::sync::atomic::AtomicBool::new(false),
            }
        }
        fn push(&self, ev: VoiceEvent) {
            let _ = self.events_tx.send(ev);
        }
        fn records(&self) -> Vec<WireRecord> {
            self.records.lock().unwrap().clone()
        }
        fn closed(&self) -> bool {
            self.closed.load(std::sync::atomic::Ordering::Acquire)
        }
    }

    #[async_trait::async_trait]
    impl VoiceSession for RecordingVoiceSession {
        fn backend_name(&self) -> &'static str {
            "recording-e2e"
        }
        async fn send_pcm16_16k(&self, _: &[u8]) -> Result<(), String> {
            Ok(())
        }
        async fn commit_audio(&self) -> Result<(), String> {
            Ok(())
        }
        async fn send_text(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
        async fn send_silent_context(&self, text: &str) -> Result<(), String> {
            self.records
                .lock()
                .unwrap()
                .push(WireRecord::SilentContext(text.to_string()));
            Ok(())
        }
        async fn send_non_personal_screen_frame(
            &self,
            jpeg_bytes: &[u8],
            caption: &str,
        ) -> Result<(), String> {
            assert!(jpeg_bytes.len() <= 65_536 && jpeg_bytes.starts_with(&[0xFF, 0xD8]));
            self.records
                .lock()
                .unwrap()
                .push(WireRecord::ScreenFrame(caption.to_string()));
            Ok(())
        }
        async fn send_tool_response(
            &self,
            _: &str,
            name: &str,
            response: Value,
        ) -> Result<(), String> {
            self.records.lock().unwrap().push(WireRecord::ToolResponse {
                name: name.to_string(),
                response,
            });
            Ok(())
        }
        async fn interrupt(&self) -> Result<(), String> {
            Ok(())
        }
        async fn next_event(&self, timeout: Duration) -> Result<Option<VoiceEvent>, String> {
            let mut rx = self.events_rx.lock().await;
            Ok(tokio::time::timeout(timeout, rx.recv()).await.ok().flatten())
        }
        async fn close(&self) -> Result<(), String> {
            self.closed
                .store(true, std::sync::atomic::Ordering::Release);
            Ok(())
        }
    }

    let mut app = Appliance::new(false);
    app.player.set_silent_tap(true, 48_000 * 8);

    // Install a v3.0-shaped Sound Pack (`tractor`) with validated `wikimedia` JPEG + descriptive take subtitle.
    let pack_dir = app.controller.packs_dir().join("tractor");
    std::fs::create_dir_all(&pack_dir).unwrap();
    let visual = pack_dir.join("photo_1.jpg");
    image::RgbImage::from_pixel(64, 48, image::Rgb([40, 140, 60]))
        .save(&visual)
        .unwrap();
    let wav_path = pack_dir.join("take_1.wav");
    {
        let mut wave = hound::WavWriter::create(
            &wav_path,
            hound::WavSpec {
                channels: 1,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )
        .unwrap();
        for i in 0..24_000 {
            let s = if i % 80 < 40 { 16_000i16 } else { -16_000 };
            wave.write_sample(s).unwrap();
        }
        wave.finalize().unwrap();
    }
    let mut take = SoundTake::new("tractor-take-1", wav_path.display().to_string());
    take.labels = BTreeMap::from([("en".into(), "chugging tractor engine idling".into())]);
    let mut img = SoundImage::new("tractor-img-1", visual.display().to_string());
    img.variant_label = Some("John Deere".into());
    img.provenance = Some("wikimedia".into());
    app.controller.runtime().ctx.sounds.register_pack(SoundPackEntry {
        id: "tractor".into(),
        subject: "tractor".into(),
        title: "Tractor".into(),
        titles: BTreeMap::from([("en".into(), "Tractor".into())]),
        category: Some("vehicles".into()),
        tags: vec!["farm".into()],
        qualifier: None,
        generated: false,
        pinned: true,
        visual_path: visual.display().to_string(),
        images: vec![img],
        takes: vec![take],
        focal: None,
    });

    let voice = Arc::new(RecordingVoiceSession::new());
    app.controller.inject_qa_voice(voice.clone());
    app.core_tx.send(CoreEvent::Ui(UiEvent::Talk)).unwrap();
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    app.settle(Duration::from_millis(350));

    voice.push(VoiceEvent::InputTranscriptComplete(Some(
        "What sound does a tractor make?".into(),
    )));
    voice.push(tool(
        "t-tractor",
        "sounds",
        json!({ "action": "play", "subject": "tractor" }),
    ));
    assert!(app.wait(WAIT, |_| {
        voice
            .records()
            .iter()
            .any(|r| matches!(r, WireRecord::ToolResponse { .. }))
    }));

    // Provider emits brief 2-4 word lead-in and finishes turn.
    voice.push(VoiceEvent::OutputTranscript("Here's a tractor!".into()));
    let lead_pcm = (0..2_400)
        .flat_map(|i| (if i % 100 < 50 { 6_000i16 } else { -6_000 }).to_le_bytes())
        .collect();
    voice.push(VoiceEvent::AudioPcm24k(lead_pcm));
    voice.push(VoiceEvent::TurnComplete);

    // Wait until lead-in completes, sound starts playing, and post-lead-in Screen Eyes flushes.
    assert!(
        app.wait(WAIT, |a| {
            a.snap()["sound_playing"] == true
                && voice.records().iter().any(|r| {
                    matches!(r, WireRecord::ScreenFrame(cap) if cap.contains("Tractor"))
                })
        }),
        "expected deferred Screen Eyes after lead-in; records={:?}",
        voice.records()
    );

    voice.push(tool("t-end", "conversation_end", json!({ "reason": "done" })));
    assert!(app.wait(WAIT, |_| voice.closed()));

    let records = voice.records();
    let tool_idx = records
        .iter()
        .position(|r| matches!(r, WireRecord::ToolResponse { name, .. } if name == "sounds"))
        .expect("sounds tool response index");
    let WireRecord::ToolResponse { response, .. } = &records[tool_idx] else {
        unreachable!();
    };
    assert_eq!(response["status"], "playing");
    assert_eq!(response["presentation"]["title"], "Tractor");
    let pres = response["presentation"].as_object().unwrap();
    assert!(
        !pres.contains_key("subtitle")
            && !pres.contains_key("variant_label")
            && !pres.contains_key("visual_path")
            && !pres.contains_key("audio_path"),
        "sounds.play toolResponse leaked subtitle/variant_label/paths: {response}"
    );

    // Neither ScreenFrame nor Tractor SilentContext may appear before `tool_idx`.
    for (idx, rec) in records.iter().take(tool_idx).enumerate() {
        match rec {
            WireRecord::ScreenFrame(cap) => {
                panic!("ScreenFrame arrived before/during sounds.play toolResponse at {idx}: {cap}");
            }
            WireRecord::SilentContext(txt) if txt.contains("Tractor") => {
                panic!("Tractor SilentContext arrived before sounds.play toolResponse at {idx}: {txt}");
            }
            _ => {}
        }
    }

    // Both Tractor SilentContext (with variant=John Deere) and ScreenFrame must arrive AFTER `tool_idx`.
    let has_post_ctx = records[tool_idx + 1..].iter().any(|r| {
        matches!(
            r,
            WireRecord::SilentContext(txt)
                if txt.contains("sound=Tractor") && txt.contains("variant=John Deere")
        )
    });
    let has_post_eye = records[tool_idx + 1..].iter().any(|r| {
        matches!(
            r,
            WireRecord::ScreenFrame(cap)
                if cap.contains("Sound Pack Tractor") && cap.contains("John Deere")
        )
    });
    assert!(
        has_post_ctx && has_post_eye,
        "post-lead-in silent context ({has_post_ctx}) and Screen Eyes ({has_post_eye}) must both arrive for visual follow-up Q&A; records={records:?}"
    );
}

#[derive(Clone, Copy, PartialEq)]
enum SiblingCancel {
    BeforeLeadIn,
    DuringDrain,
    Silent,
}

#[test]
fn sibling_cancel_before_leadin_defers_screen_eye_until_pcm_drains() {
    sound_batch_with_cancelled_sibling(SiblingCancel::BeforeLeadIn);
}

#[test]
fn sibling_cancel_during_drain_defers_screen_eye_until_pcm_drains() {
    sound_batch_with_cancelled_sibling(SiblingCancel::DuringDrain);
}

#[test]
fn sibling_cancel_withdraws_a_sound_that_nobody_announces() {
    sound_batch_with_cancelled_sibling(SiblingCancel::Silent);
}

fn sound_batch_with_cancelled_sibling(order: SiblingCancel) {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use quack::core::{CoreEvent, UiEvent};
    use quack_agent::state::{HomeEntity, SoundImage, SoundPackEntry, SoundTake};
    use quack_agent::voice::VoiceSession;

    #[derive(Debug, Clone)]
    enum WireRecord {
        SilentContext(String),
        ScreenFrame(String),
        ToolResponse { name: String },
    }

    struct RecordingVoiceSession {
        events_tx: tokio::sync::mpsc::UnboundedSender<VoiceEvent>,
        events_rx: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<VoiceEvent>>,
        records: Mutex<Vec<WireRecord>>,
        player: audio::Player,
        expect_pcm_tail: bool,
        closed: std::sync::atomic::AtomicBool,
    }
    impl RecordingVoiceSession {
        fn new(player: audio::Player, expect_pcm_tail: bool) -> Self {
            let (events_tx, events_rx) = tokio::sync::mpsc::unbounded_channel();
            Self {
                events_tx,
                events_rx: tokio::sync::Mutex::new(events_rx),
                records: Mutex::new(Vec::new()),
                player,
                expect_pcm_tail,
                closed: std::sync::atomic::AtomicBool::new(false),
            }
        }
        fn assert_tail_rendered(&self, description: &str) {
            if self.expect_pcm_tail && description.contains("Tractor") {
                // Only the end of this lead-in has a sustained positive plateau. The
                // fixture's tractor alternates sign every 40 samples.
                let samples = self.player.tap_samples(0);
                assert!(samples.split(|sample| *sample < 1_000).any(|run| run.len() >= 1_500),
                    "visual context sent before final lead-in PCM reached the mixer tap");
            }
        }
        fn push(&self, ev: VoiceEvent) {
            let _ = self.events_tx.send(ev);
        }
        fn records(&self) -> Vec<WireRecord> {
            self.records.lock().unwrap().clone()
        }
        fn closed(&self) -> bool {
            self.closed.load(std::sync::atomic::Ordering::Acquire)
        }
    }
    #[async_trait::async_trait]
    impl VoiceSession for RecordingVoiceSession {
        fn backend_name(&self) -> &'static str { "recording-e2e-cancel" }
        async fn send_pcm16_16k(&self, _: &[u8]) -> Result<(), String> { Ok(()) }
        async fn commit_audio(&self) -> Result<(), String> { Ok(()) }
        async fn send_text(&self, _: &str) -> Result<(), String> { Ok(()) }
        async fn send_silent_context(&self, text: &str) -> Result<(), String> {
            self.assert_tail_rendered(text);
            self.records.lock().unwrap().push(WireRecord::SilentContext(text.to_string()));
            Ok(())
        }
        async fn send_non_personal_screen_frame(&self, jpeg_bytes: &[u8], caption: &str) -> Result<(), String> {
            assert!(jpeg_bytes.len() <= 65_536 && jpeg_bytes.starts_with(&[0xFF, 0xD8]));
            self.assert_tail_rendered(caption);
            self.records.lock().unwrap().push(WireRecord::ScreenFrame(caption.to_string()));
            Ok(())
        }
        async fn send_tool_response(&self, _: &str, name: &str, _: Value) -> Result<(), String> {
            self.records.lock().unwrap().push(WireRecord::ToolResponse { name: name.to_string() });
            Ok(())
        }
        async fn interrupt(&self) -> Result<(), String> { Ok(()) }
        async fn next_event(&self, timeout: Duration) -> Result<Option<VoiceEvent>, String> {
            let mut rx = self.events_rx.lock().await;
            Ok(tokio::time::timeout(timeout, rx.recv()).await.ok().flatten())
        }
        async fn close(&self) -> Result<(), String> {
            self.closed.store(true, std::sync::atomic::Ordering::Release);
            Ok(())
        }
    }

    struct SlowHomeAdapter {
        inner: MockHomeAdapter,
        entered: std::sync::atomic::AtomicBool,
        release_rx: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }
    impl HomeAdapter for SlowHomeAdapter {
        fn list_entities(&self) -> Vec<HomeEntity> { self.inner.list_entities() }
        fn get_entity(&self, id: &str) -> Option<HomeEntity> { self.inner.get_entity(id) }
        fn set_entity(&self, entity_id: &str, action: &str, params: &Value) -> Result<HomeEntity, String> {
            self.entered.store(true, std::sync::atomic::Ordering::Release);
            let _ = self.release_rx.lock().unwrap().recv_timeout(Duration::from_secs(10));
            self.inner.set_entity(entity_id, action, params)
        }
        fn activate_scene(&self, scene_id: &str) -> Result<HomeEntity, String> {
            self.inner.activate_scene(scene_id)
        }
    }

    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let home = Arc::new(SlowHomeAdapter {
        inner: MockHomeAdapter::sample_household(),
        entered: std::sync::atomic::AtomicBool::new(false),
        release_rx: std::sync::Mutex::new(release_rx),
    });
    let mut app = Appliance::new_with_home(Some(home.clone()), "");
    app.player.set_silent_tap(true, 48_000 * 8);
    app.controller
        .runtime()
        .ctx
        .safety
        .lock()
        .unwrap()
        .allowed_ha_entities
        .insert("light.living_room".into());

    let pack_dir = app.controller.packs_dir().join("tractor");
    std::fs::create_dir_all(&pack_dir).unwrap();
    let visual = pack_dir.join("photo_1.jpg");
    image::RgbImage::from_pixel(64, 48, image::Rgb([40, 140, 60])).save(&visual).unwrap();
    let wav_path = pack_dir.join("take_1.wav");
    {
        let mut wave = hound::WavWriter::create(
            &wav_path,
            hound::WavSpec {
                channels: 1,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        ).unwrap();
        for i in 0..24_000 {
            wave.write_sample(if i % 80 < 40 { 16_000i16 } else { -16_000 }).unwrap();
        }
        wave.finalize().unwrap();
    }
    let mut take = SoundTake::new("tractor-take-1", wav_path.display().to_string());
    take.labels = BTreeMap::from([("en".into(), "chugging tractor engine idling".into())]);
    let mut img = SoundImage::new("tractor-img-1", visual.display().to_string());
    img.variant_label = Some("John Deere".into());
    img.provenance = Some("wikimedia".into());
    app.controller.runtime().ctx.sounds.register_pack(SoundPackEntry {
        id: "tractor".into(),
        subject: "tractor".into(),
        title: "Tractor".into(),
        titles: BTreeMap::from([("en".into(), "Tractor".into())]),
        category: Some("vehicles".into()),
        tags: vec!["farm".into()],
        qualifier: None,
        generated: false,
        pinned: true,
        visual_path: visual.display().to_string(),
        images: vec![img],
        takes: vec![take],
        focal: None,
    });

    let voice = Arc::new(RecordingVoiceSession::new(app.player.clone(), order != SiblingCancel::Silent));
    app.controller.inject_qa_voice(voice.clone());
    app.core_tx.send(CoreEvent::Ui(UiEvent::Talk)).unwrap();
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    app.settle(Duration::from_millis(200));

    app.player.clear_tap();
    voice.push(VoiceEvent::InputTranscriptComplete(Some("Play a tractor and turn on the lamp.".into())));
    voice.push(tool("t-home", "home_set", json!({ "entity_id": "light.living_room", "action": "on" })));
    assert!(app.wait(WAIT, |_| home.entered.load(std::sync::atomic::Ordering::Acquire)));
    voice.push(tool("t-tractor", "sounds", json!({ "action": "play", "subject": "tractor" })));
    assert!(app.wait(WAIT, |a| a.controller.runtime().ctx.sounds.active().is_some()));
    let cancel_at = std::time::Instant::now();
    let cancel = || voice.push(VoiceEvent::ToolCallCancelled(vec!["t-home".into()]));
    let has_sound_response = || voice.records().iter().any(|r|
        matches!(r, WireRecord::ToolResponse { name } if name == "sounds"));
    if order != SiblingCancel::DuringDrain {
        cancel();
        assert!(app.wait(WAIT, |_| has_sound_response()));
    }
    if order != SiblingCancel::Silent {
        voice.push(VoiceEvent::OutputTranscript("Here's a tractor!".into()));
        let lead_pcm = (0..14_400)
            .flat_map(|i| {
                let s = if i >= 13_440 { 12_000i16 } else if i % 100 < 50 { 6_000 } else { -6_000 };
                s.to_le_bytes()
            }).collect();
        voice.push(VoiceEvent::AudioPcm24k(lead_pcm));
        voice.push(VoiceEvent::TurnComplete);
    }
    if order == SiblingCancel::DuringDrain {
        assert!(app.wait(WAIT, |a| a.controller.runtime().ctx.traces.recent(1)
            .iter().any(|t| t.status == "ok" && t.first_audio_ms.is_some())));
        assert!(!has_sound_response(), "sibling must still hold the tool batch");
        cancel();
        assert!(app.wait(WAIT, |_| has_sound_response()));
    }
    let _ = release_tx.send(());

    if order == SiblingCancel::Silent {
        // The provider gets its chance to speak. Then the turn ends without the recording.
        assert!(app.wait(WAIT, |a| a.controller.runtime().ctx.sounds.active().is_none()));
        assert!(cancel_at.elapsed() >= Duration::from_millis(1200), "gave up before the lead-in window");
        assert!(app.wait(WAIT, |a| a.controller.runtime().ctx.traces.recent(1).iter().any(|t| {
            t.status == "error" && t.error_kind.as_deref() == Some("sound_unannounced")
        })));
        app.settle(Duration::from_millis(400));
        let heard = active_ranges(&app.player.tap_samples(48_000 * 8), 80.0, 4000.0);
        assert!(heard.is_empty(), "an unannounced tractor was heard: {heard:?}");
        voice.push(tool("t-end", "conversation_end", json!({ "reason": "done" })));
        assert!(app.wait(WAIT, |_| voice.closed()));
        return;
    }
    assert!(
        app.wait(WAIT, |a| {
            a.snap()["sound_playing"] == true
                && voice.records().iter().any(|r| {
                    matches!(r, WireRecord::ScreenFrame(cap) if cap.contains("Tractor"))
                })
        }),
        "expected deferred Screen Eyes after lead-in; records={:?}",
        voice.records()
    );

    voice.push(tool("t-end", "conversation_end", json!({ "reason": "done" })));
    assert!(app.wait(WAIT, |_| voice.closed()));

    let records = voice.records();
    let tool_idx = records
        .iter()
        .position(|r| matches!(r, WireRecord::ToolResponse { name, .. } if name == "sounds"))
        .expect("sounds tool response index");
    for (idx, rec) in records.iter().take(tool_idx).enumerate() {
        match rec {
            WireRecord::ScreenFrame(cap) => {
                panic!("ScreenFrame leaked before sounds.play toolResponse at {idx}: {cap}");
            }
            WireRecord::SilentContext(txt) if txt.contains("Tractor") => {
                panic!("Tractor SilentContext leaked before sounds.play toolResponse at {idx}: {txt}");
            }
            _ => {}
        }
    }
    let has_post_ctx = records[tool_idx + 1..].iter().any(|r| {
        matches!(r, WireRecord::SilentContext(txt) if txt.contains("sound=Tractor") && txt.contains("variant=John Deere"))
    });
    let has_post_eye = records[tool_idx + 1..].iter().any(|r| {
        matches!(r, WireRecord::ScreenFrame(cap) if cap.contains("Sound Pack Tractor") && cap.contains("John Deere"))
    });
    assert!(
        has_post_ctx && has_post_eye,
        "post-lead-in silent context ({has_post_ctx}) and Screen Eyes ({has_post_eye}) missing after cancellation; records={records:?}"
    );
}
