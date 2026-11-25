// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

#![cfg(feature = "qa")]

#[path = "support/appliance_harness.rs"]
mod appliance_harness;

use std::time::Duration;

use appliance_harness::Appliance;
use home_companion::ui::Screen;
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
    let voice = app.start_voice();
    assert!(app.wait(WAIT, |h| h.snap()["state"] == "listening"));
    voice.push(VoiceEvent::TextDelta("Thinking: call tool...".into()));
    let delta_visible = app.wait(Duration::from_millis(150), |h| {
        h.snap()["voice_answer"]
            .as_str()
            .unwrap()
            .contains("Thinking")
    });
    voice.push(VoiceEvent::OutputTranscript("It is 2:30 PM.".into()));
    voice.push(VoiceEvent::AudioPcm24k(vec![0; 4800]));
    assert!(app.wait(WAIT, |h| {
        h.snap()["state"] == "speaking"
            && h.snap()["voice_answer"]
                .as_str()
                .unwrap()
                .contains("2:30 PM")
    }));
    let answer = app.snap()["voice_answer"].clone();
    app.settle(Duration::from_millis(300));
    app.gesture(&[[640.0, 675.0]]);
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
    assert!(
        !delta_visible && answer == "It is 2:30 PM." && errors.is_empty(),
        "delta visibly flashed={delta_visible}, visible answer={answer}, Stop fade errors={errors:?}"
    );
}

#[test]
fn test_voice_multiturn_stays_open_across_sound_until_end_tool() {
    let mut app = Appliance::new(false);
    app.sound_fixture("duck");
    let voice = app.start_voice();
    assert!(app.wait(WAIT, |a| a.snap()["state"] == "listening"));
    app.settle(Duration::from_millis(400)); // Drain the wake cue before capturing the lead-in.
    let lead_start = app.pcm.len();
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
                && a.pcm[lead_start..]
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
    let before_pcm = app.pcm.len();
    app.settle(Duration::from_millis(650));
    let pcm_present = app.pcm[before_pcm..].iter().any(|sample| *sample != 0);
    let resumed = app.wait(WAIT, |a| a.snap()["state"] == "listening" || voice.closed())
        && app.snap()["state"] == "listening";
    let stayed_open = !voice.closed();

    voice.push(VoiceEvent::InputTranscriptComplete(Some(
        "What is the time?".into(),
    )));
    voice.push(VoiceEvent::OutputTranscript("It is 2:30 PM.".into()));
    let second_answer = app.wait(Duration::from_millis(650), |a| {
        a.snap()["voice_answer"] == "It is 2:30 PM."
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
fn test_unarchived_cat_never_substitutes_lion() {
    let mut app = Appliance::new(false);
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
        })
        .unwrap();
    app.app("sounds");
    app.settle(Duration::from_millis(400));
    let result = app.call("sounds.play", json!({"subject":"cat"}));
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
    let substituted = result.to_string().to_lowercase().contains("lion") || stage_lion;
    let queued = jobs
        .iter()
        .any(|job| job.label.to_lowercase().contains("cat"));
    assert!(
        !substituted && min_lit >= 2304 && queued,
        "cat substituted lion={substituted}, minimum lit center pixels={min_lit}, cat creation queued={queued}, result={result}"
    );
}

#[test]
fn test_sounds_different_plays_distinct_take() {
    let mut app = Appliance::new(false);
    app.sound_fixture("duck");
    app.app("sounds");
    let first = app.call("sounds.play", json!({"subject":"duck"}));
    assert!(app.wait(WAIT, |a| a.snap()["sound_playing"] == true));
    let first_pcm = app.pcm[app.pcm.len() - 480..].to_vec();
    let next = app.call("sounds.different", json!({}));
    app.tick();
    assert!(app.wait(WAIT, |a| a.snap()["sound_playing"] == true));
    let second_pcm = &app.pcm[app.pcm.len() - 480..];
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
