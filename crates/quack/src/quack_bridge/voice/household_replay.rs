// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

// Headless 0 dB household replay QA for transcribed sessions (`requires_transcript = true`,
// `absorbs_subturn = true`) covering real `sounds.play` -> spoken lead-in -> Sound Pack WAV
// playback & drain -> post-sound VAD-only loops, EN/HE/RU one-word follow-ups, wake barge-in,
// and adjacent double-talk.

use quack_agent::voice::room::Admission;

use super::*;

const DEADLINE: Duration = Duration::from_secs(4);
const MIXER_CHUNK_FRAMES: usize = 960;

#[test]
fn grok_endpoint_with_words_but_no_provider_reply_times_out_without_replaying() {
    // Companion to the wire test for four rejected transcription events.
    // The bridge receives only the accepted final. Keep the transport open
    // and silent to distinguish a real response deadline from an early EOF.
    let (_dir, controller) = duck_sound_controller();
    configure_household_locale(&controller);
    let (core_tx, core_rx) = std::sync::mpsc::channel();
    let (ui_tx, ui_rx) = std::sync::mpsc::channel();
    let session = household_session(false);
    controller.inject_qa_voice(session.clone());
    let player = Player::headless(48_000);
    let _handle = controller
        .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
        .unwrap();
    session.push_ok(VoiceEvent::InputSpeechStarted);
    session.push_ok(VoiceEvent::InputSpeechEnded);
    session.push_ok(VoiceEvent::InputTranscript("What time is it?".into()));
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
        "What time is it?".into(),
    )));
    let mut done = None;
    assert!(wait_until(Duration::from_secs(11), || {
        for event in core_rx.try_iter() {
            if let CoreEvent::QuackVoiceDone { ok, .. } = event {
                done = Some(ok);
            }
        }
        assert!(
            player
                .render_frames(MIXER_CHUNK_FRAMES, 2)
                .iter()
                .all(|&x| x == 0)
        );
        session.is_closed() && done.is_some()
    }));
    assert_eq!(done, Some(false));
    let traces = controller.runtime().ctx.traces.recent(2);
    assert_eq!(traces.len(), 1);
    let trace = &traces[0];
    assert_eq!(trace.error_kind.as_deref(), Some("post_eos_timeout"));
    assert!(trace.saw_input_transcript && trace.tools.is_empty());
    assert!(trace.first_audio_ms.is_none());
    assert!(trace.total_ms.unwrap() - trace.server_vad_eos_ms.unwrap() >= 8_000);
    assert!(drain_non_empty_captions(&ui_rx).is_empty());
    assert_eq!(session.tool_response_count.load(Ordering::Acquire), 0);
}

#[test]
fn spoken_pause_rejects_contradictory_timer_effects_and_accepts_the_real_correction() {
    for request in [
        "Pause that timer",
        "תשהה את הטיימר הזה",
        "Поставь этот таймер на паузу",
    ] {
        let (_dir, controller) = duck_sound_controller();
        configure_household_locale(&controller);
        let original = controller.runtime().ctx.timers.set(420, None).unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = household_session(false);
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(request.into())));
        for (i, args) in [
            json!({"action":"set","duration_secs":540}),
            json!({"action":"cancel","id":original.id}),
            json!({"action":"pause","id":original.id}),
        ]
        .into_iter()
        .enumerate()
        {
            session.push_ok(VoiceEvent::ToolCall {
                call_id: format!("intent-{i}"),
                name: "timer".into(),
                arguments: args,
            });
            assert!(wait_until(DEADLINE, || session
                .tool_response_count
                .load(Ordering::Acquire)
                == i + 1));
            let current = controller.runtime().ctx.timers.list();
            assert_eq!(current.len(), 1);
            assert_eq!(current[0].id, original.id);
            assert_eq!(current[0].is_paused(), i == 2);
        }
        {
            let results = session.tool_responses.lock().unwrap();
            assert_eq!(results[0].2["error"], "timer_intent_conflict");
            assert!(results[0].2["instruction"].is_string());
            assert_eq!(results[1].2["silent_ack"], true);
            assert!(results[1].2.get("instruction").is_none());
        }
        handle.cancel(&controller);
    }
}

#[test]
fn parallel_extensions_by_label_and_id_apply_once() {
    let (_dir, controller) = duck_sound_controller();
    configure_household_locale(&controller);
    let timers = &controller.runtime().ctx.timers;
    let original = timers.set(180, Some("Tea".into())).unwrap();
    let (core_tx, _core_rx) = std::sync::mpsc::channel();
    let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
    let session = household_session(false);
    controller.inject_qa_voice(session.clone());
    let handle = controller
        .start_live_voice_turn(Player::headless(48_000), core_tx, ui_tx, None)
        .unwrap();
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some("Add one minute".into())));
    for (i, target) in ["tea", &original.id, "TEA"].into_iter().enumerate() {
        session.push_ok(VoiceEvent::ToolCall {
            call_id: format!("extend-{i}"),
            name: "timer".into(),
            arguments: json!({"action":"add_secs","id":target,"duration_secs":60}),
        });
    }
    assert!(wait_until(DEADLINE, || session.tool_response_count.load(Ordering::Acquire) == 3));
    assert_eq!(timers.list()[0].duration_secs, 240);
    let duplicates = session.tool_responses.lock().unwrap().iter()
        .filter(|(_, _, res)| res["deduplicated"] == true).count();
    assert_eq!(duplicates, 2);
    handle.cancel(&controller);
}

#[test]
fn repeated_parallel_timer_calls_create_only_one_real_countdown_per_request() {
    let (_dir, controller) = duck_sound_controller();
    configure_household_locale(&controller);
    let (core_tx, _core_rx) = std::sync::mpsc::channel();
    let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
    let session = household_session(false);
    controller.inject_qa_voice(session.clone());
    let handle = controller
        .start_live_voice_turn(Player::headless(48_000), core_tx, ui_tx, None)
        .unwrap();
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
        "Поставь таймер на три минуты".into(),
    )));
    for (id, label) in ["", "Таймер", "Timer"].iter().enumerate() {
        session.push_ok(VoiceEvent::ToolCall {
            call_id: format!("countdown-{id}"),
            name: "timer".into(),
            arguments: json!({"action":"set","duration_secs":180,"label":label}),
        });
    }
    assert!(wait_until(DEADLINE, || session
        .tool_response_count
        .load(Ordering::Acquire)
        == 3));
    let timers = controller.runtime().ctx.timers.list();
    assert_eq!(timers.len(), 1, "each duplicate created a countdown");
    assert_eq!(timers[0].duration_secs, 180);
    session.push_ok(VoiceEvent::ToolCall {
        call_id: "receipt-retry".into(),
        name: "timer".into(),
        arguments: json!({"action":"set","duration_secs":180,"label":timers[0].label}),
    });
    assert!(wait_until(DEADLINE, || session
        .tool_response_count
        .load(Ordering::Acquire)
        == 4));
    let after = controller.runtime().ctx.timers.list();
    assert_eq!(
        after.len(),
        1,
        "echoing the generated label created a second countdown"
    );
    assert_eq!(after[0].id, timers[0].id);
    assert_eq!(
        session
            .tool_responses
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, _, res)| res["deduplicated"] == true)
            .count(),
        3
    );
    handle.cancel(&controller);
}

#[test]
fn quoted_game_cues_never_act_on_appliances_or_start_a_countdown() {
    for (rule, cue, answer) in [
        (
            "When I say set a timer for two minutes, say rocket.",
            "Set a timer for 2 minutes!",
            "Rocket!",
        ),
        (
            "כשאני אומר הפעל טיימר לשתי דקות, תגיד חללית.",
            "הפעל טיימר ל-2 דקות",
            "חללית!",
        ),
        (
            "Когда я скажу поставь таймер на две минуты, отвечай ракета.",
            "Поставь таймер на 2 минуты!",
            "Ракета!",
        ),
    ] {
        let (_dir, controller) = duck_sound_controller();
        configure_household_locale(&controller);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = household_session(false);
        controller.inject_qa_voice(session.clone());
        let player = Player::headless(48_000);
        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(rule.into())));
        session.push_ok(VoiceEvent::OutputTranscript("OK!".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![11; 4800]));
        session.push_ok(VoiceEvent::TurnComplete);
        assert!(wait_until(DEADLINE, || {
            let _ = player.render_frames(960, 2);
            !controller.runtime().ctx.traces.recent(1).is_empty()
        }));
        // A speculative native handoff can precede the final transcript.
        session.push_ok(VoiceEvent::InputDelegated);
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "cue".into(),
            name: "timer".into(),
            arguments: json!({"action":"set","duration_secs":120}),
        });
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(cue.into())));
        assert!(wait_until(DEADLINE, || session
            .tool_response_count
            .load(Ordering::Acquire)
            == 1));
        assert!(
            controller.runtime().ctx.timers.list().is_empty(),
            "quoted game cue changed timer state"
        );
        assert_eq!(
            session.tool_responses.lock().unwrap()[0].2["error"],
            "word_game"
        );
        session.push_ok(VoiceEvent::OutputTranscript(answer.into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![11; 4800]));
        session.push_ok(VoiceEvent::TurnComplete);
        assert!(wait_until(DEADLINE, || {
            let _ = player.render_frames(960, 2);
            controller.runtime().ctx.traces.recent(2).len() == 2
        }));
        assert!(
            controller.runtime().ctx.traces.recent(2)[0]
                .first_audio_ms
                .is_some()
        );
        handle.cancel(&controller);
    }
}

#[test]
fn stale_countdown_delegations_obey_corrections_and_negation_before_dispatch() {
    for (prefix, final_text, expected) in [
        (
            "Start a timer for five minutes",
            "Start a timer for five minutes, actually seven minutes.",
            Some(420),
        ),
        (
            "שים טיימר לשתי דקות",
            "שים טיימר לשתי דקות, לא, בעצם תשע דקות.",
            Some(540),
        ),
        (
            "Поставь таймер на пять минут",
            "Поставь таймер на пять минут, нет, лучше на семь минут.",
            Some(420),
        ),
        ("", "Don't set a timer for five minutes", None),
        ("", "אל תפעיל טיימר לחמש דקות", None),
        ("", "Не ставь таймер на пять минут", None),
    ] {
        let (_dir, controller) = duck_sound_controller();
        configure_household_locale(&controller);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = household_session(false);
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        if prefix.is_empty() {
            session.push_ok(VoiceEvent::InputTranscriptComplete(Some(final_text.into())));
        } else {
            session.push_ok(VoiceEvent::InputTranscript(prefix.into()));
            session.push_ok(VoiceEvent::InputSpeechEnded);
            session.push_ok(VoiceEvent::InputDelegated);
        }
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "partial".into(),
            name: "timer".into(),
            arguments: json!({"action":"set","duration_secs":300}),
        });
        if !prefix.is_empty() {
            assert!(
                !wait_until(Duration::from_millis(90), || !controller
                    .runtime()
                    .ctx
                    .timers
                    .list()
                    .is_empty()),
                "a provisional delegation escaped before the correction"
            );
            session.push_ok(VoiceEvent::InputTranscriptComplete(Some(final_text.into())));
        }
        assert!(wait_until(DEADLINE, || session
            .tool_response_count
            .load(Ordering::Acquire)
            == 1));
        let timers = controller.runtime().ctx.timers.list();
        assert_eq!(timers.len(), usize::from(expected.is_some()));
        assert_eq!(timers.first().map(|t| t.duration_secs), expected);
        if expected.is_none() {
            let replies = session.tool_responses.lock().unwrap();
            assert_eq!(replies[0].2["ok"], false);
            assert_eq!(replies[0].2["superseded"], true);
        }
        handle.cancel(&controller);
    }
}

#[test]
fn spoken_sound_correction_wins_before_an_early_call_claims_the_speaker() {
    for (prefix, final_text) in [
        ("Play a cat sound", "Play a cat sound, sorry, a duck sound."),
        ("תשמיע קול של חתול", "תשמיע קול של חתול, סליחה, של ברווז."),
        ("Включи звук кошки", "Включи звук кошки, нет, лучше утки."),
    ] {
        let (_dir, controller) = duck_sound_controller();
        configure_household_locale(&controller);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = household_session(false);
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        session.push_ok(VoiceEvent::InputTranscript(prefix.into()));
        session.push_ok(VoiceEvent::InputSpeechEnded);
        session.push_ok(VoiceEvent::InputDelegated);
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "early-sound".into(),
            name: "sounds".into(),
            arguments: json!({"action":"play","subject":"cat"}),
        });
        assert!(
            !wait_until(Duration::from_millis(90), || session
                .tool_response_count
                .load(Ordering::Acquire)
                > 0),
            "provisional sound played before the correction"
        );
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(final_text.into())));
        assert!(wait_until(DEADLINE, || session
            .tool_response_count
            .load(Ordering::Acquire)
            == 1));
        assert_eq!(
            controller.runtime().ctx.sounds.active().unwrap().pack_id,
            "duck"
        );
        handle.cancel(&controller);
    }
}

#[test]
fn partial_delegation_waits_for_the_complete_request_without_losing_the_tool() {
    for (prefix, rest) in [
        ("I", " want a three minute timer"),
        ("Я", " хочу таймер на три минуты"),
        ("א", "ני רוצה טיימר לשלוש דקות"),
    ] {
        let (_dir, controller) = duck_sound_controller();
        configure_household_locale(&controller);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = household_session(false);
        session.register_batch(&["early"]);
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        session.push_ok(VoiceEvent::InputTranscript(prefix.into()));
        session.push_ok(VoiceEvent::InputSpeechEnded);
        session.push_ok(VoiceEvent::InputDelegated);
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "early".into(),
            name: "timer".into(),
            arguments: json!({"action":"set","duration_secs":180}),
        });
        session.push_ok(VoiceEvent::InputTranscript(rest.into()));
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(format!(
            "{prefix}{rest}"
        ))));
        assert!(
            wait_until(Duration::from_secs(2), || session
                .tool_response_count
                .load(Ordering::Acquire)
                == 1),
            "current tool was stranded by provisional ASR"
        );
        assert_eq!(controller.runtime().ctx.timers.list().len(), 1);
        assert!(session.pending_batch_ids.lock().unwrap().is_empty());
        handle.cancel(&controller);
    }
}

#[test]
fn paired_interrupt_retires_buffered_speech_and_tools_without_releasing_them_on_new_words() {
    let (_dir, controller) = duck_sound_controller();
    let (core_tx, _core_rx) = std::sync::mpsc::channel();
    let (ui_tx, ui_rx) = std::sync::mpsc::channel();
    let session = household_session(true);
    controller.inject_qa_voice(session.clone());
    let handle = controller
        .start_live_voice_turn(Player::headless(48_000), core_tx, ui_tx, None)
        .unwrap();
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
        "Tell a story".into(),
    )));
    session.push_ok(VoiceEvent::OutputTranscript("Once".into()));
    session.push_ok(VoiceEvent::AudioPcm24k(vec![11; 4800]));
    assert!(wait_until(DEADLINE, || !drain_non_empty_captions(&ui_rx).is_empty()));
    handle.local_barge_in(&controller);
    assert!(wait_until(DEADLINE, || session
        .interrupt_calls
        .load(Ordering::Acquire)
        == 1));
    session.register_batch(&["old"]);
    session.push_ok(VoiceEvent::OutputTranscript("Stale tail.".into()));
    session.push_ok(VoiceEvent::AudioPcm24k(vec![7; 4800]));
    session.push_ok(VoiceEvent::ToolCall {
        call_id: "old".into(),
        name: "timer".into(),
        arguments: json!({"action":"set","duration_secs":180}),
    });
    session.push_ok(VoiceEvent::Interrupted);
    session.push_ok(VoiceEvent::InputSpeechEnded);
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
        "What time is it?".into(),
    )));
    session.push_ok(VoiceEvent::OutputTranscript("Noon.".into()));
    session.push_ok(VoiceEvent::AudioPcm24k(vec![13; 4800]));
    session.push_ok(VoiceEvent::TurnComplete);
    assert!(wait_until(DEADLINE, || controller
        .runtime()
        .ctx
        .traces
        .recent(3)
        .len()
        >= 2));
    let traces = controller.runtime().ctx.traces.recent(3);
    assert_eq!(traces.len(), 2);
    assert_eq!(traces[0].suppressed_audio_chunks, 1);
    assert!(traces[0].first_audio_ms.is_some());
    assert!(traces[0].tools.is_empty());
    assert!(controller.runtime().ctx.timers.list().is_empty());
    assert!(session.pending_batch_ids.lock().unwrap().is_empty());
    let rendered = drain_non_empty_captions(&ui_rx);
    assert!(rendered.iter().all(|text| !text.contains("Stale")));
    handle.cancel(&controller);
}

#[test]
fn countdown_receipts_preserve_independent_names_durations_and_followups() {
    let mut guard = TurnToolLoopGuard::default();
    let first = json!({"duration_secs":180, "label":"TEA"});
    let echo = json!({"duration_secs":180, "label":" tea "});
    assert!(guard.check_and_record("timer.set", &first).is_none());
    let pending = guard
        .check_and_record("timer.set", &echo)
        .expect("second pending call");
    assert_ne!(pending["ok"], true);
    guard.record_success("timer.set", &first, &Value::Null);
    assert_eq!(
        guard.check_and_record("timer.set", &echo).unwrap()["ok"],
        false
    );
    guard.record_success(
        "timer.set",
        &first,
        &json!({"timer":{"id":"timer-1","duration_secs":180,"label":"TEA"}}),
    );
    let done = guard
        .check_and_record("timer.set", &echo)
        .expect("second committed call");
    assert_eq!(done["status"], "already_applied");
    for other in [
        json!({"duration_secs":180,"label":"rice"}),
        json!({"duration_secs":240,"label":"tea"}),
    ] {
        assert!(guard.check_and_record("timer.set", &other).is_none());
    }
    guard.reset();
    assert!(guard.check_and_record("timer.set", &first).is_none());
}

#[derive(Clone, Copy)]
enum PostSoundEndpoint {
    LocalVad,
    ServerEosNoTranscript,
    ServerEosBlankTranscript,
}

fn household_session(barge_in_aware: bool) -> Arc<ScriptedResultVoiceSession> {
    let mut session = ScriptedResultVoiceSession::new();
    session.requires_transcript = true;
    session.absorbs_subturn = true;
    if barge_in_aware {
        session = session
            .with_explicit_barge_in_interrupt()
            .with_drops_aborted_internally();
    }
    session.push_ok(VoiceEvent::SessionReady);
    Arc::new(session)
}

fn configure_household_locale(controller: &QuackApplianceController) {
    controller.runtime().ctx.set_locale(LocaleConfig {
        ui_language: "en".into(),
        spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
        follow_spoken_language: true,
    });
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    pred()
}

fn drain_non_empty_captions(ui_rx: &std::sync::mpsc::Receiver<UiCommand>) -> Vec<String> {
    let mut captions = Vec::new();
    while let Ok(cmd) = ui_rx.try_recv() {
        if let UiCommand::Dialogue { update, .. } = cmd {
            match update {
                DialogueUpdate::Answer(text) if !text.trim().is_empty() => captions.push(text),
                DialogueUpdate::Complete { answer, .. } if !answer.trim().is_empty() => {
                    captions.push(answer);
                }
                _ => {}
            }
        }
    }
    captions
}

#[test]
fn tool_protocol_never_enters_the_mixer_or_captions_and_the_next_answer_survives() {
    for (request, parts) in [
        (
            "What is the time?",
            ["{\"na", "me\":\"clock_now\",\"arguments\":{}}"],
        ),
        ("מה השעה?", ["to=func", "tions.clock_now {}"]),
        ("Который час?", ["sounds", ".play({\"lang\":\"ru\"})"]),
        (
            "What is the time?",
            ["<tool_", "call>clock_now</tool_call>"],
        ),
    ] {
        let (_dir, controller) = duck_sound_controller();
        configure_household_locale(&controller);
        let player = Player::headless(48_000);
        player.set_silent_tap(true, 48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let session = household_session(false);
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();
        let speech = || VoiceEvent::AudioPcm24k(vec![18; 4_800]);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(request.into())));
        session.push_ok(speech());
        for text in parts {
            session.push_ok(VoiceEvent::OutputTranscript(text.into()));
            session.push_ok(speech());
        }
        // A later innocent suffix cannot unlock earlier protocol speech.
        session.push_ok(VoiceEvent::OutputTranscript(" Done.".into()));
        session.push_ok(speech());
        session.push_ok(VoiceEvent::TurnComplete);
        assert!(wait_until(Duration::from_secs(2), || !controller
            .runtime()
            .ctx
            .traces
            .recent(1)
            .is_empty()));
        let bad = controller.runtime().ctx.traces.recent(1).pop().unwrap();
        assert!(
            bad.first_audio_ms.is_none(),
            "protocol was spoken for {request}"
        );
        assert!(bad.tool_speech_blocked);
        assert!(
            !core_rx
                .try_iter()
                .any(|e| matches!(e, CoreEvent::QuackVoiceSpeaking))
        );
        assert!(drain_non_empty_captions(&ui_rx).is_empty());
        assert!(player.tap_samples(48_000).iter().all(|&s| s == 0));
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 0);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "What time is it now?".into(),
        )));
        session.push_ok(VoiceEvent::OutputTranscript("It is noon.".into()));
        session.push_ok(speech());
        session.push_ok(VoiceEvent::TurnComplete);
        assert!(wait_until(Duration::from_secs(2), || controller
            .runtime()
            .ctx
            .traces
            .recent(2)
            .len()
            == 2));
        let good = controller.runtime().ctx.traces.recent(1).pop().unwrap();
        assert!(good.first_audio_ms.is_some());
        assert!(!good.tool_speech_blocked);
        assert!(
            drain_non_empty_captions(&ui_rx)
                .iter()
                .any(|s| s == "It is noon.")
        );
        handle.cancel(&controller);
    }
}

#[test]
fn late_tool_fragment_never_joins_a_sound_introduction() {
    for fragment in ["to=func", "вызов функции", "קריאה לכלי"] {
        let (_dir, controller) = duck_sound_controller();
        configure_household_locale(&controller);
        let player = Player::headless(48_000);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let session = household_session(false);
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "Play a duck sound".into(),
        )));
        session.push_ok(VoiceEvent::OutputTranscript(fragment.into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![18; 4_800]));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "actual".into(),
            name: "sounds".into(),
            arguments: json!({"action":"play","subject":"duck","lang":"en"}),
        });
        assert!(wait_until(DEADLINE, || session
            .tool_response_count
            .load(Ordering::Acquire)
            == 1));
        let id = controller
            .runtime()
            .ctx
            .sounds
            .active()
            .unwrap()
            .presentation_id;
        send_duck_intro(&session);
        drain_leadin_to_sound_boundary(&controller, &player, 1, id, "split call");
        let t = controller.runtime().ctx.traces.recent(1).pop().unwrap();
        assert!(t.tool_speech_blocked, "{fragment}");
        assert_eq!((t.audio_chunks_pre_tool, t.audio_chunks_post_tool), (0, 2));
        let captions = drain_non_empty_captions(&ui_rx);
        assert!(
            !captions.is_empty() && captions.iter().all(|s| s == "Here's a duck."),
            "{fragment}"
        );
        play_and_drain_sound_pack(&controller, &player, id, "split call");
        handle.cancel(&controller);
    }
}

#[test]
fn short_sound_keeps_early_and_late_echo_without_fabricating_missing_samples() {
    for (offset_ms, db) in [
        (-86i32, Some(5.8)),
        (-58, Some(11.97)),
        (45, Some(0.18)),
        (0, None),
    ] {
        let (_dir, controller) = duck_sound_controller();
        let player = Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = household_session(false);
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();
        let id = request_duck(&controller, &session, "echo");
        session.push_ok(VoiceEvent::OutputTranscript("Here's a duck.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![42; 24_000]));
        assert!(wait_until(DEADLINE, || core_rx
            .try_iter()
            .any(|e| matches!(e, CoreEvent::QuackVoiceSpeaking))));
        player.qa_observe_echo(true, None);
        if offset_ms < 0 {
            player.qa_observe_echo(true, db);
            player.qa_observe_echo(false, None);
            std::thread::sleep(Duration::from_millis(offset_ms.unsigned_abs() as u64));
        }
        session.push_ok(VoiceEvent::TurnComplete);
        assert!(wait_until(DEADLINE, || !controller
            .runtime()
            .ctx
            .traces
            .recent(1)
            .is_empty()));
        if offset_ms > 0 {
            std::thread::sleep(Duration::from_millis(offset_ms as u64));
            player.qa_observe_echo(true, db);
            player.qa_observe_echo(false, None);
        }
        drain_leadin_to_sound_boundary(&controller, &player, 1, id, "echo");
        play_and_drain_sound_pack(&controller, &player, id, "echo");
        let traces = controller.runtime().ctx.traces.recent(1);
        assert_eq!(traces[0].aec_erle_db, db, "offset {offset_ms}ms");
        let health = quack_agent::health::evaluate_health_window(&traces, &[], None, 1.0);
        assert_eq!(health.aec_active_turns, 1);
        assert_eq!(
            health.aec_active_missing_erle_turns,
            u64::from(db.is_none())
        );
        handle.cancel(&controller);
    }
}

#[test]
fn reverb_after_player_retirement_can_only_complete_its_actual_speaker() {
    for moved_on in [false, true] {
        let (_dir, controller) = duck_sound_controller();
        let player = Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = household_session(false);
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();
        let id = request_duck(&controller, &session, "late echo");
        session.push_ok(VoiceEvent::OutputTranscript("Here's a duck.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![42; 24_000]));
        assert!(wait_until(DEADLINE, || core_rx
            .try_iter()
            .any(|e| matches!(e, CoreEvent::QuackVoiceSpeaking))));
        player.qa_observe_echo(true, None);
        session.push_ok(VoiceEvent::TurnComplete);
        drain_leadin_to_sound_boundary(&controller, &player, 1, id, "late echo");
        assert_eq!(
            controller.runtime().ctx.traces.recent(1)[0].aec_erle_db,
            None
        );
        if moved_on {
            player.qa_observe_echo(true, Some(17.25));
        } else {
            player.qa_observe_reverb(12.5);
        }
        let deadline = Duration::from_millis(u64::from(audio::AEC_REVERB_TAIL_MS) + 350);
        let received = wait_until(deadline, || {
            controller.runtime().ctx.traces.recent(1)[0]
                .aec_erle_db
                .is_some()
        });
        assert_eq!(received, !moved_on);
        let first = &controller.runtime().ctx.traces.recent(1)[0];
        assert_eq!(first.aec_erle_db, (!moved_on).then_some(12.5));
        handle.cancel(&controller);
    }
}

/// Drives the headless mixer at 0 dB until Turn `expected_traces` is recorded and `voice_sound_boundary`
/// publishes `expected_pres_id`, asserting that the spoken lead-in actually rendered audio.
fn drain_leadin_to_sound_boundary(
    controller: &QuackApplianceController,
    player: &Player,
    expected_traces: usize,
    expected_pres_id: u64,
    context: &str,
) {
    let mut saw_nonzero_leadin = false;
    let settled = wait_until(DEADLINE, || {
        let samples = player.render_frames(MIXER_CHUNK_FRAMES, 2);
        if samples.iter().any(|&s| s != 0) {
            saw_nonzero_leadin = true;
        }
        controller.runtime().ctx.traces.recent(8).len() >= expected_traces
            && controller.voice_sound_boundary.load(Ordering::Acquire) == expected_pres_id
    });
    assert!(
        settled,
        "{context}: timed out waiting for trace #{expected_traces} and sound boundary {expected_pres_id} \
         (traces={}, boundary={})",
        controller.runtime().ctx.traces.recent(8).len(),
        controller.voice_sound_boundary.load(Ordering::Acquire),
    );
    assert!(
        saw_nonzero_leadin,
        "{context}: spoken lead-in must render non-zero PCM on headless mixer before Sound Pack release"
    );
}

/// Claims `voice_sound_boundary` (matching `MediaBridge::play_sound_when_quiet`), plays the real
/// Sound Pack WAV clip on the headless mixer at 0 dB, renders until the source retires, and marks
/// audio stopped on the runtime.
fn play_and_drain_sound_pack(
    controller: &QuackApplianceController,
    player: &Player,
    pres_id: u64,
    context: &str,
) {
    assert!(
        controller
            .voice_sound_boundary
            .compare_exchange(pres_id, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok(),
        "{context}: expected voice_sound_boundary == {pres_id}"
    );
    let active = controller
        .runtime()
        .ctx
        .sounds
        .active()
        .expect("active sound presentation must exist for playback");
    assert_eq!(
        active.presentation_id, pres_id,
        "{context}: mismatched presentation_id"
    );
    assert!(
        active.playing && !active.audio_stopped,
        "{context}: sound presentation must be playing with audio active"
    );

    let clip = Clip::from_file(Path::new(&active.audio_path)).unwrap_or_else(|err| {
        panic!(
            "{context}: failed to load Sound Pack WAV {}: {err}",
            active.audio_path
        )
    });
    let source = player.play(&clip);

    let mut saw_nonzero_sound = false;
    let mut drained = false;
    for _ in 0..400 {
        let samples = player.render_frames(MIXER_CHUNK_FRAMES, 2);
        if samples.iter().any(|&s| s != 0) {
            saw_nonzero_sound = true;
        }
        if !player.is_active(source) {
            drained = true;
            break;
        }
    }
    assert!(
        drained,
        "{context}: Sound Pack clip did not drain within 400 mixer blocks"
    );
    assert!(
        saw_nonzero_sound,
        "{context}: Sound Pack WAV must render non-zero samples on headless mixer"
    );
    assert!(
        player
            .render_frames(MIXER_CHUNK_FRAMES, 2)
            .iter()
            .all(|&s| s == 0),
        "{context}: headless mixer must be silent after Sound Pack drain"
    );
    assert!(
        controller
            .runtime()
            .ctx
            .sounds
            .stop_audio_for_presentation(pres_id),
        "{context}: stop_audio_for_presentation({pres_id}) must succeed"
    );
    let settled = controller
        .runtime()
        .ctx
        .sounds
        .active()
        .expect("sound presentation remains visible with audio_stopped=true");
    assert_eq!(settled.presentation_id, pres_id);
    assert!(settled.audio_stopped);
}

/// Runs Turn 1 (`sounds.play("duck")` -> spoken lead-in -> actual Sound Pack playback & drain)
/// and returns Turn 1's `presentation_id`.
fn run_turn1_duck_sound_and_drain(
    controller: &QuackApplianceController,
    session: &ScriptedResultVoiceSession,
    player: &Player,
    core_rx: &std::sync::mpsc::Receiver<CoreEvent>,
    ui_rx: &std::sync::mpsc::Receiver<UiCommand>,
    context: &str,
) -> u64 {
    let pres_id = request_duck(controller, session, context);
    send_duck_intro(session);
    drain_leadin_to_sound_boundary(controller, player, 1, pres_id, context);

    let turn1_core_events: Vec<CoreEvent> = core_rx.try_iter().collect();
    assert!(
        turn1_core_events
            .iter()
            .any(|ev| matches!(ev, CoreEvent::QuackVoicePauseMic)),
        "{context}: mic must pause while lead-in drains into Sound Pack"
    );
    assert!(
        !turn1_core_events
            .iter()
            .any(|ev| matches!(ev, CoreEvent::QuackVoiceResumeListening)),
        "{context}: mic must not resume before Sound Pack plays"
    );

    play_and_drain_sound_pack(controller, player, pres_id, context);

    // Clear Turn 1 UI/core events so subsequent assertions inspect strictly post-sound output.
    let _ = core_rx.try_iter().count();
    let _ = ui_rx.try_iter().count();
    pres_id
}

fn push_four_repeated_phantom_turns(
    session: &ScriptedResultVoiceSession,
    tag: &str,
    caption: &str,
) {
    for i in 0..4 {
        session.push_ok(VoiceEvent::OutputTranscript(caption.into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![26u8; 4_800]));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![26u8; 4_800]));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: format!("phantom-duck-{tag}-{i}"),
            name: "sounds".into(),
            arguments: json!({ "action": "play", "subject": "duck", "lang": "en" }),
        });
        session.push_ok(VoiceEvent::TurnComplete);
    }
}

fn wait_for_bounded_quiet_close(
    controller: &QuackApplianceController,
    session: &ScriptedResultVoiceSession,
    player: &Player,
    core_rx: &std::sync::mpsc::Receiver<CoreEvent>,
    ui_rx: &std::sync::mpsc::Receiver<UiCommand>,
    expected_traces: usize,
    context: &str,
) -> Duration {
    let started = Instant::now();
    let mut saw_done_ok = false;
    let mut saw_unsolicited_audio = false;
    let mut unsolicited_captions = Vec::new();

    let closed = wait_until(DEADLINE, || {
        let samples = player.render_frames(MIXER_CHUNK_FRAMES, 2);
        if samples.iter().any(|&s| s != 0) {
            saw_unsolicited_audio = true;
        }
        while let Ok(ev) = core_rx.try_recv() {
            if let CoreEvent::QuackVoiceDone { ok, .. } = ev {
                assert!(
                    ok,
                    "{context}: expected clean ok=true QuackVoiceDone on bounded close"
                );
                saw_done_ok = true;
            }
        }
        unsolicited_captions.extend(drain_non_empty_captions(ui_rx));
        session.is_closed()
            && saw_done_ok
            && controller.runtime().ctx.traces.recent(8).len() >= expected_traces
    });
    let elapsed = started.elapsed();

    // Flush any final mixer block or queued UI dialogue update after close.
    if player
        .render_frames(MIXER_CHUNK_FRAMES, 2)
        .iter()
        .any(|&s| s != 0)
    {
        saw_unsolicited_audio = true;
    }
    unsolicited_captions.extend(drain_non_empty_captions(ui_rx));

    assert!(
        closed,
        "{context}: session did not close cleanly within {DEADLINE:?} \
         (is_closed={}, saw_done_ok={}, traces={})",
        session.is_closed(),
        saw_done_ok,
        controller.runtime().ctx.traces.recent(8).len(),
    );
    assert!(
        !saw_unsolicited_audio,
        "{context}: unsolicited PCM audio leaked onto headless mixer"
    );
    assert!(
        unsolicited_captions.is_empty(),
        "{context}: unsolicited captions leaked to UI: {unsolicited_captions:?}"
    );
    elapsed
}

#[test]
fn post_sound_vad_without_transcript_blocks_four_repeated_turns_and_closes_bounded() {
    for (case, endpoint, expected_filter) in [
        (
            "local_vad_no_transcript",
            PostSoundEndpoint::LocalVad,
            Admission::Pending,
        ),
        (
            "server_eos_no_transcript",
            PostSoundEndpoint::ServerEosNoTranscript,
            Admission::Pending,
        ),
        (
            "server_eos_blank_transcript",
            PostSoundEndpoint::ServerEosBlankTranscript,
            Admission::Noise,
        ),
    ] {
        let (_dir, controller) = duck_sound_controller();
        configure_household_locale(&controller);
        let player = Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let session = household_session(false);
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, Some("en".into()))
            .unwrap();

        let pres_id =
            run_turn1_duck_sound_and_drain(&controller, &session, &player, &core_rx, &ui_rx, case);

        match endpoint {
            PostSoundEndpoint::LocalVad => {
                handle.mark_local_vad_eos();
            }
            PostSoundEndpoint::ServerEosNoTranscript => {
                session.push_ok(VoiceEvent::InputSpeechStarted);
                session.push_ok(VoiceEvent::InputSpeechEnded);
            }
            PostSoundEndpoint::ServerEosBlankTranscript => {
                session.push_ok(VoiceEvent::InputSpeechStarted);
                session.push_ok(VoiceEvent::InputSpeechEnded);
                session.push_ok(VoiceEvent::InputTranscriptComplete(Some(String::new())));
            }
        }
        push_four_repeated_phantom_turns(&session, case, "Here's a duck.");

        let close_elapsed =
            wait_for_bounded_quiet_close(&controller, &session, &player, &core_rx, &ui_rx, 2, case);
        assert!(
            close_elapsed < Duration::from_millis(3_500),
            "{case}: bounded close took too long ({close_elapsed:?})"
        );

        assert_eq!(
            session.tool_response_count.load(Ordering::Acquire),
            1,
            "{case}: duplicate sounds.play executed on post-sound VAD loop"
        );
        let active_after = controller
            .runtime()
            .ctx
            .sounds
            .active()
            .expect("Turn 1 Sound Pack card must remain intact");
        assert_eq!(
            active_after.presentation_id, pres_id,
            "{case}: post-sound loop replaced Turn 1 presentation"
        );
        assert!(active_after.audio_stopped);

        let traces = controller.runtime().ctx.traces.recent(8);
        assert_eq!(
            traces.len(),
            2,
            "{case}: 4 repeated unrecognized turns must collapse into 1 blocked close, got {traces:?}"
        );
        let blocked = &traces[0];
        let turn1 = &traces[1];

        assert_eq!(turn1.status, "ok", "{case}: Turn 1 trace={turn1:?}");
        assert!(turn1.first_audio_ms.is_some());
        assert_eq!(turn1.tools.len(), 1);
        assert_eq!(turn1.tools[0].tool, "sounds.play");
        assert_eq!(turn1.wake_feedback, Some(WakeFeedbackKind::Confirmed));

        assert_eq!(
            blocked.trigger.as_deref(),
            Some("followup"),
            "{case}: {blocked:?}"
        );
        assert_eq!(blocked.status, "not_addressed", "{case}: {blocked:?}");
        assert!(blocked.unrecognized_reply_blocked, "{case}: {blocked:?}");
        assert_eq!(
            blocked.room_response_filter,
            Some(expected_filter),
            "{case}: {blocked:?}"
        );
        assert!(blocked.first_audio_ms.is_none(), "{case}: {blocked:?}");
        assert_eq!(blocked.audio_chunks_pre_tool, 0);
        assert_eq!(blocked.audio_chunks_post_tool, 0);
        assert!(
            blocked.tools.is_empty(),
            "{case}: blocked turn must not execute tools"
        );
        assert!(
            blocked.suppressed_audio_chunks >= 8,
            "{case}: expected all 8 suppressed phantom audio chunks, got {blocked:?}"
        );
        assert!(blocked.recognition_wait_ms.is_some(), "{case}: {blocked:?}");
        assert_eq!(
            blocked.wake_feedback,
            Some(WakeFeedbackKind::NotAddressedFollowup),
            "{case}: {blocked:?}"
        );
        assert!(blocked.error_kind.is_none(), "{case}: {blocked:?}");

        handle.cancel(&controller);
    }
}

#[test]
fn post_sound_genuine_one_word_followups_succeed_in_en_he_ru() {
    for (lang, word, reply, expected_class) in [
        ("en", "Again", "Again!", TranscriptClass::En),
        ("he", "עוד", "עוד פעם!", TranscriptClass::He),
        ("ru", "Ещё", "Ещё раз!", TranscriptClass::Ru),
    ] {
        let (_dir, controller) = duck_sound_controller();
        configure_household_locale(&controller);
        let player = Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let session = household_session(false);
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, Some(lang.into()))
            .unwrap();

        let pres_id_1 =
            run_turn1_duck_sound_and_drain(&controller, &session, &player, &core_rx, &ui_rx, lang);

        // Late-ASR order: server EOS and tool call arrive before the one-word transcript completes.
        // The bridge must hold `sounds.replay` until the word arrives, then run and replay cleanly.
        session.push_ok(VoiceEvent::InputSpeechStarted);
        session.push_ok(VoiceEvent::InputSpeechEnded);
        session.push_ok(VoiceEvent::ToolCall {
            call_id: format!("hh-replay-{lang}"),
            name: "sounds".into(),
            arguments: json!({ "action": "replay" }),
        });

        // Hold gate verification: observe `InputSpeechEnded` -> `QuackVoiceThinking` first, then
        // confirm early `sounds.replay` stays held until the one-word ASR arrives.
        assert!(
            wait_until(Duration::from_millis(500), || {
                core_rx
                    .try_iter()
                    .any(|ev| matches!(ev, CoreEvent::QuackVoiceThinking))
            }),
            "{lang}: expected provisional QuackVoiceThinking on InputSpeechEnded"
        );
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(
            session.tool_response_count.load(Ordering::Acquire),
            1,
            "{lang}: early sounds.replay must stay held until one-word ASR completes"
        );

        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(word.into())));

        assert!(
            wait_until(DEADLINE, || {
                session.tool_response_count.load(Ordering::Acquire) >= 2
            }),
            "{lang}: genuine one-word follow-up {word:?} did not release sounds.replay"
        );
        {
            let responses = session.tool_responses.lock().unwrap();
            assert_eq!(responses.len(), 2);
            assert_eq!(responses[1].0, format!("hh-replay-{lang}"));
            assert_eq!(responses[1].2["status"], "replaying");
        }
        let pres_id_2 = controller
            .runtime()
            .ctx
            .sounds
            .active()
            .expect("replayed duck sound must be active")
            .presentation_id;
        assert_ne!(
            pres_id_2, pres_id_1,
            "{lang}: replay must allocate a new presentation_id"
        );

        session.push_ok(VoiceEvent::OutputTranscript(reply.into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![33u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);

        drain_leadin_to_sound_boundary(&controller, &player, 2, pres_id_2, lang);
        play_and_drain_sound_pack(&controller, &player, pres_id_2, lang);

        let traces = controller.runtime().ctx.traces.recent(8);
        assert_eq!(
            traces.len(),
            2,
            "{lang}: expected Turn 1 + Turn 2 replay traces"
        );
        let followup = &traces[0];
        assert_eq!(
            followup.trigger.as_deref(),
            Some("followup"),
            "{lang}: {followup:?}"
        );
        assert_eq!(followup.status, "ok", "{lang}: {followup:?}");
        assert!(followup.saw_input_transcript, "{lang}: {followup:?}");
        assert!(!followup.unrecognized_reply_blocked, "{lang}: {followup:?}");
        assert!(
            followup.room_response_filter.is_none(),
            "{lang}: {followup:?}"
        );
        assert_eq!(
            followup.input_transcript_class,
            Some(expected_class),
            "{lang}: {followup:?}"
        );
        assert!(followup.first_audio_ms.is_some(), "{lang}: {followup:?}");
        assert_eq!(followup.suppressed_audio_chunks, 0, "{lang}: {followup:?}");
        assert_eq!(followup.tools.len(), 1, "{lang}: {followup:?}");
        assert_eq!(
            followup.tools[0].tool, "sounds.replay",
            "{lang}: {followup:?}"
        );
        assert!(followup.tools[0].ok, "{lang}: {followup:?}");
        assert_eq!(
            followup.wake_feedback,
            Some(WakeFeedbackKind::Confirmed),
            "{lang}: {followup:?}"
        );
        assert!(followup.error_kind.is_none(), "{lang}: {followup:?}");

        handle.cancel(&controller);
    }
}

#[test]
fn wake_sound_barge_in_stops_sound_pack_and_gates_phantom_vs_confirmed_request() {
    for confirmed in [false, true] {
        let case = if confirmed {
            "barge_in_confirmed"
        } else {
            "barge_in_unrecognized_phantom"
        };
        let (_dir, controller) = duck_sound_controller();
        configure_household_locale(&controller);
        let player = Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let session = household_session(true);
        controller.inject_qa_voice(session.clone());

        let wake = wakeword::WakeDetection {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            engine: wakeword::WakeEngineKind::WhisperWake,
            language_hint: Some("en".into()),
            score: 0.91,
            threshold: 0.60,
            at_samples: 16_000,
            at: Duration::from_secs(1),
        };
        let handle = controller
            .start_live_voice_turn_with_wake(
                player.clone(),
                core_tx,
                ui_tx,
                Some("en".into()),
                Some(wake),
                Some("wake"),
            )
            .unwrap();

        // Turn 1: sounds.play -> spoken lead-in -> release Sound Pack boundary.
        session.push_ok(VoiceEvent::InputSpeechStarted);
        session.push_ok(VoiceEvent::InputSpeechEnded);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "What does a duck sound like?".into(),
        )));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "wake-duck-1".into(),
            name: "sounds".into(),
            arguments: json!({ "action": "play", "subject": "duck", "lang": "en" }),
        });
        assert!(
            wait_until(DEADLINE, || {
                session.tool_response_count.load(Ordering::Acquire) >= 1
                    && controller.runtime().ctx.sounds.active().is_some()
            }),
            "{case}: Turn 1 sounds.play did not complete"
        );
        let pres_id = controller
            .runtime()
            .ctx
            .sounds
            .active()
            .unwrap()
            .presentation_id;

        session.push_ok(VoiceEvent::OutputTranscript("Here's a duck.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![42u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);
        drain_leadin_to_sound_boundary(&controller, &player, 1, pres_id, case);

        // Start actual Sound Pack playback on headless mixer and render a few blocks mid-clip.
        assert!(
            controller
                .voice_sound_boundary
                .compare_exchange(pres_id, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        );
        let active = controller.runtime().ctx.sounds.active().unwrap();
        let clip = Clip::from_file(Path::new(&active.audio_path)).unwrap();
        let source = player.play(&clip);
        let mid_samples = player.render_frames(MIXER_CHUNK_FRAMES, 2);
        assert!(
            mid_samples.iter().any(|&s| s != 0) && player.is_active(source),
            "{case}: duck Sound Pack must be actively playing before barge-in"
        );

        // Local barge-in mid-Sound-Pack: must interrupt provider and stop Sound Pack audio.
        handle.local_barge_in(&controller);
        assert!(
            wait_until(DEADLINE, || {
                session.interrupt_calls.load(Ordering::Acquire) >= 1
                    && controller.runtime().ctx.traces.recent(8).len() >= 2
                    && controller
                        .runtime()
                        .ctx
                        .sounds
                        .active()
                        .is_some_and(|s| s.presentation_id == pres_id && s.audio_stopped)
            }),
            "{case}: local barge-in did not interrupt session and stop active Sound Pack"
        );
        assert_eq!(session.interrupt_calls.load(Ordering::Acquire), 1);

        // Mirror `MediaBridge::prepare_sound` stopping the mixer source once `audio_stopped` is set,
        // and drain any short anti-click fade-out before checking post-barge-in mixer silence.
        player.stop(source);
        for _ in 0..20 {
            let _ = player.render_frames(MIXER_CHUNK_FRAMES, 2);
            if !player.is_active(source) {
                break;
            }
        }
        assert!(
            !player.is_active(source),
            "{case}: stopped Sound Pack source did not retire cleanly"
        );
        let _ = core_rx.try_iter().count();
        let _ = ui_rx.try_iter().count();

        // Paired server acknowledgment for local barge-in.
        session.push_ok(VoiceEvent::Interrupted);

        if !confirmed {
            // Post-barge-in VAD-only endpoint without transcript + 4 repeated phantom turns.
            session.push_ok(VoiceEvent::InputSpeechStarted);
            session.push_ok(VoiceEvent::InputSpeechEnded);
            push_four_repeated_phantom_turns(&session, case, "Here's a duck.");

            let close_elapsed = wait_for_bounded_quiet_close(
                &controller,
                &session,
                &player,
                &core_rx,
                &ui_rx,
                3,
                case,
            );
            assert!(
                close_elapsed < Duration::from_millis(3_500),
                "{case}: post-barge-in bounded close took too long ({close_elapsed:?})"
            );
            assert_eq!(
                session.tool_response_count.load(Ordering::Acquire),
                1,
                "{case}: phantom tool executed after barge-in"
            );

            let traces = controller.runtime().ctx.traces.recent(8);
            assert_eq!(
                traces.len(),
                3,
                "{case}: expected Turn 1 + interrupted + blocked barge-in"
            );
            let blocked = &traces[0];
            let interrupted = &traces[1];

            assert_eq!(interrupted.status, "interrupted", "{case}: {interrupted:?}");
            assert_eq!(interrupted.barge_in_source, BargeInSource::LocalVad);
            assert!(interrupted.barge_in_count >= 1);

            assert_eq!(
                blocked.trigger.as_deref(),
                Some("barge_in"),
                "{case}: {blocked:?}"
            );
            assert_eq!(blocked.status, "not_addressed", "{case}: {blocked:?}");
            assert!(blocked.unrecognized_reply_blocked);
            assert_eq!(blocked.room_response_filter, Some(Admission::Pending));
            assert!(blocked.first_audio_ms.is_none());
            assert!(blocked.tools.is_empty());
            assert!(blocked.suppressed_audio_chunks >= 8);
            assert_eq!(
                blocked.wake_feedback,
                Some(WakeFeedbackKind::NotAddressedFollowup)
            );
            assert_eq!(blocked.wake_engine.as_deref(), Some("whisper_wake"));
            assert!(blocked.error_kind.is_none());
        } else {
            // Confirmed post-barge-in request must speak cleanly after paired server Interrupted.
            session.push_ok(VoiceEvent::InputSpeechStarted);
            session.push_ok(VoiceEvent::InputSpeechEnded);
            session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
                "What time is it?".into(),
            )));
            session.push_ok(VoiceEvent::OutputTranscript("It is ten o'clock.".into()));
            session.push_ok(VoiceEvent::AudioPcm24k(vec![31u8; 4_800]));
            session.push_ok(VoiceEvent::TurnComplete);

            let mut saw_reply_audio = false;
            assert!(
                wait_until(DEADLINE, || {
                    if player
                        .render_frames(MIXER_CHUNK_FRAMES, 2)
                        .iter()
                        .any(|&s| s != 0)
                    {
                        saw_reply_audio = true;
                    }
                    controller.runtime().ctx.traces.recent(8).len() >= 3 && saw_reply_audio
                }),
                "{case}: confirmed barge-in reply did not complete and render audio"
            );

            let traces = controller.runtime().ctx.traces.recent(8);
            assert_eq!(traces.len(), 3);
            let barge_reply = &traces[0];
            let interrupted = &traces[1];

            assert_eq!(interrupted.status, "interrupted");
            assert_eq!(interrupted.barge_in_source, BargeInSource::LocalVad);

            assert_eq!(barge_reply.trigger.as_deref(), Some("barge_in"));
            assert_eq!(barge_reply.status, "ok");
            assert!(barge_reply.first_audio_ms.is_some());
            assert!(barge_reply.saw_input_transcript);
            assert!(!barge_reply.unrecognized_reply_blocked);
            assert_eq!(barge_reply.suppressed_audio_chunks, 0);
            assert_eq!(
                barge_reply.input_transcript_class,
                Some(TranscriptClass::En)
            );
            assert_eq!(barge_reply.wake_feedback, Some(WakeFeedbackKind::Confirmed));
            assert_eq!(barge_reply.wake_engine.as_deref(), Some("whisper_wake"));
            assert!(barge_reply.error_kind.is_none());
        }

        handle.cancel(&controller);
    }
}

#[test]
fn post_sound_adjacent_double_talk_discards_aside_and_serves_following_command() {
    for (lang, aside, command, reply, expected_class) in [
        (
            "en",
            "I put the towels in the other room.",
            "Again",
            "Again!",
            TranscriptClass::En,
        ),
        (
            "he",
            "לקחתי את הכביסה לחדר.",
            "עוד",
            "עוד פעם!",
            TranscriptClass::He,
        ),
        (
            "ru",
            "Я убрала бельё в шкаф.",
            "Ещё",
            "Ещё раз!",
            TranscriptClass::Ru,
        ),
    ] {
        let (_dir, controller) = duck_sound_controller();
        configure_household_locale(&controller);
        let player = Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let session = household_session(false);
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, Some(lang.into()))
            .unwrap();

        let pres_id_1 =
            run_turn1_duck_sound_and_drain(&controller, &session, &player, &core_rx, &ui_rx, lang);

        // Background speaker delivers a declarative aside; provider speculatively emits audio,
        // caption, and a duplicate sounds.play tool call.
        session.push_ok(VoiceEvent::InputSpeechStarted);
        session.push_ok(VoiceEvent::InputSpeechEnded);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(aside.into())));
        session.push_ok(VoiceEvent::OutputTranscript("Playing duck again!".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![55u8; 4_800]));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![55u8; 4_800]));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: format!("aside-duck-{lang}"),
            name: "sounds".into(),
            arguments: json!({ "action": "play", "subject": "duck", "lang": lang }),
        });
        session.push_ok(VoiceEvent::TurnComplete);

        // Wait for the provisional thinking retraction triggered by `Admission::Aside`,
        // proving the aside was classified and its speculative output is held silently.
        assert!(
            wait_until(Duration::from_millis(650), || {
                core_rx
                    .try_iter()
                    .any(|ev| matches!(ev, CoreEvent::QuackVoiceSpeechResumed))
            }),
            "{lang}: expected QuackVoiceSpeechResumed when aside retracted provisional EOS"
        );
        assert_eq!(
            session.tool_response_count.load(Ordering::Acquire),
            1,
            "{lang}: speculative aside tool must never execute"
        );
        assert!(
            player
                .render_frames(MIXER_CHUNK_FRAMES, 2)
                .iter()
                .all(|&s| s == 0),
            "{lang}: speculative aside audio must stay silent"
        );
        assert!(
            drain_non_empty_captions(&ui_rx).is_empty(),
            "{lang}: speculative aside caption must not reach UI"
        );
        assert!(
            !session.is_closed(),
            "{lang}: session must still accept an immediate real command"
        );

        // Adjacent user speech arrives directly without an intervening silence gap or
        // `InputSpeechStarted`: must discard the held aside events and serve `sounds.replay`.
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(command.into())));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: format!("real-replay-{lang}"),
            name: "sounds".into(),
            arguments: json!({ "action": "replay" }),
        });

        assert!(
            wait_until(DEADLINE, || {
                session.tool_response_count.load(Ordering::Acquire) >= 2
            }),
            "{lang}: genuine adjacent command {command:?} did not execute sounds.replay"
        );
        {
            let responses = session.tool_responses.lock().unwrap();
            assert_eq!(
                responses.len(),
                2,
                "{lang}: aside tool must never produce a response"
            );
            assert_eq!(responses[1].0, format!("real-replay-{lang}"));
            assert_eq!(responses[1].2["status"], "replaying");
        }
        let pres_id_2 = controller
            .runtime()
            .ctx
            .sounds
            .active()
            .expect("replayed duck sound active")
            .presentation_id;
        assert_ne!(pres_id_2, pres_id_1);

        session.push_ok(VoiceEvent::OutputTranscript(reply.into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![37u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);

        drain_leadin_to_sound_boundary(&controller, &player, 2, pres_id_2, lang);
        play_and_drain_sound_pack(&controller, &player, pres_id_2, lang);

        let traces = controller.runtime().ctx.traces.recent(8);
        assert_eq!(
            traces.len(),
            2,
            "{lang}: expected Turn 1 + Turn 2 replay traces"
        );
        let turn2 = &traces[0];
        assert_eq!(
            turn2.trigger.as_deref(),
            Some("followup"),
            "{lang}: {turn2:?}"
        );
        assert_eq!(turn2.status, "ok", "{lang}: {turn2:?}");
        assert!(turn2.first_audio_ms.is_some(), "{lang}: {turn2:?}");
        assert!(turn2.saw_input_transcript, "{lang}: {turn2:?}");
        assert!(!turn2.unrecognized_reply_blocked, "{lang}: {turn2:?}");
        assert_eq!(
            turn2.input_transcript_class,
            Some(expected_class),
            "{lang}: {turn2:?}"
        );
        assert!(
            turn2.suppressed_audio_chunks >= 2,
            "{lang}: discarded aside audio chunks must be accounted in suppressed_audio_chunks: {turn2:?}"
        );
        assert_eq!(
            turn2.tools.len(),
            1,
            "{lang}: only real sounds.replay may appear in trace"
        );
        assert_eq!(turn2.tools[0].tool, "sounds.replay");
        assert!(turn2.tools[0].ok);
        assert_eq!(turn2.wake_feedback, Some(WakeFeedbackKind::Confirmed));
        assert!(turn2.error_kind.is_none());

        handle.cancel(&controller);
    }
}

#[tokio::test]
async fn held_turn_completion_never_authorizes_a_second_buffered_response() {
    let session = ScriptedResultVoiceSession::new();
    session.register_batch(&["later"]);
    let mut trace = ActiveTurnTimer::start(1, 1).trace;
    let mut pending = PendingRecognition::default();
    for event in [
        VoiceEvent::AudioPcm24k(vec![1; 480]),
        VoiceEvent::TurnComplete,
        VoiceEvent::AudioPcm24k(vec![2; 480]),
        VoiceEvent::ToolCall {
            call_id: "later".into(),
            name: "sounds".into(),
            arguments: json!({"action":"play","subject":"duck"}),
        },
        VoiceEvent::TurnComplete,
    ] {
        assert!(pending.hold(event));
    }
    assert!(matches!(
        pending.pop(&mut trace, &session).await,
        Some(VoiceEvent::AudioPcm24k(_))
    ));
    assert!(matches!(
        pending.pop(&mut trace, &session).await,
        Some(VoiceEvent::TurnComplete)
    ));
    assert!(
        pending.pop(&mut trace, &session).await.is_none(),
        "late grant applied beyond the first response"
    );
    assert_eq!(trace.suppressed_audio_chunks, 1);
    assert!(pending.deadline().is_none());
    assert!(session.pending_batch_ids.lock().unwrap().is_empty());
}

#[test]
fn post_sound_leadin_survives_stray_audio_and_tools_during_slow_mixer_drain() {
    let (_dir, controller) = duck_sound_controller();
    let player = Player::headless(48_000);
    let (core_tx, core_rx) = std::sync::mpsc::channel();
    let (ui_tx, ui_rx) = std::sync::mpsc::channel();
    let session = household_session(false);
    controller.inject_qa_voice(session.clone());
    let handle = controller
        .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
        .unwrap();
    let id = request_duck(&controller, &session, "slow handoff");
    send_duck_intro(&session);
    assert!(wait_until(DEADLINE, || !controller
        .runtime()
        .ctx
        .traces
        .recent(1)
        .is_empty()
        && core_rx
            .try_iter()
            .any(|e| matches!(e, CoreEvent::QuackVoicePauseMic))));
    // The legitimate lead-in caption may settle while its audio drains.
    // Use distinct captions so any late output is unambiguously attributable.
    push_four_repeated_phantom_turns(&session, "tail", "A stray intro.");
    // Deliberately stall the mixer beyond the normal ASR deadline.
    assert!(
        !wait_until(Duration::from_millis(1050), || session.is_closed()),
        "unrequested output aborted the confirmed presentation"
    );
    assert_eq!(session.tool_response_count.load(Ordering::Acquire), 1);
    let captions = drain_non_empty_captions(&ui_rx);
    assert!(
        captions.iter().all(|s| s.trim() == "Here's a duck."),
        "{captions:?}"
    );
    drain_leadin_to_sound_boundary(&controller, &player, 1, id, "slow handoff");
    play_and_drain_sound_pack(&controller, &player, id, "slow handoff");
    handle.cancel(&controller);
}

#[test]
fn post_sound_trailing_coos_do_not_cancel_a_confirmed_sound_waiting_for_its_intro() {
    let (_dir, controller) = duck_sound_controller();
    let player = Player::headless(48_000);
    let (core_tx, _core_rx) = std::sync::mpsc::channel();
    let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
    let session = household_session(false);
    controller.inject_qa_voice(session.clone());
    let handle = controller
        .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
        .unwrap();
    let id = request_duck(&controller, &session, "coos");
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some("ba ba ba".into())));
    send_duck_intro(&session);
    drain_leadin_to_sound_boundary(&controller, &player, 1, id, "coos");
    assert_eq!(session.tool_response_count.load(Ordering::Acquire), 1);
    play_and_drain_sound_pack(&controller, &player, id, "coos");
    handle.cancel(&controller);
}

fn request_duck(
    controller: &QuackApplianceController,
    session: &ScriptedResultVoiceSession,
    context: &str,
) -> u64 {
    session.push_ok(VoiceEvent::InputSpeechStarted);
    session.push_ok(VoiceEvent::InputSpeechEnded);
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
        "What does a duck sound like?".into(),
    )));
    session.push_ok(VoiceEvent::ToolCall {
        call_id: "hh-duck-1".into(),
        name: "sounds".into(),
        arguments: json!({ "action": "play", "subject": "duck", "lang": "en" }),
    });

    assert!(
        wait_until(DEADLINE, || {
            session.tool_response_count.load(Ordering::Acquire) >= 1
                && controller.runtime().ctx.sounds.active().is_some()
        }),
        "{context}: Turn 1 sounds.play did not complete"
    );
    {
        let responses = session.tool_responses.lock().unwrap();
        assert_eq!(
            responses.len(),
            1,
            "{context}: expected exactly 1 Turn 1 tool response"
        );
        assert_eq!(responses[0].2["status"], "playing");
        assert_eq!(responses[0].2["lead_in"], "Here's a duck.");
    }
    let pres_id = controller
        .runtime()
        .ctx
        .sounds
        .active()
        .expect("duck sound presentation active after ToolDone")
        .presentation_id;

    pres_id
}

fn send_duck_intro(session: &ScriptedResultVoiceSession) {
    session.push_ok(VoiceEvent::OutputTranscript("Here's a duck.".into()));
    session.push_ok(VoiceEvent::AudioPcm24k(vec![42u8; 4_800]));
    session.push_ok(VoiceEvent::AudioPcm24k(vec![42u8; 4_800]));
    session.push_ok(VoiceEvent::TurnComplete);
}

/// Exercise the actual voice dispatcher, policy, event loop and service. A
/// provider suggestion is deliberately wrong and arrives before the words.
#[test]
fn game_speech_commits_only_the_visible_answer_in_en_he_ru() {
    for (lang, launch, answer, onward) in [
        ("en", "Tell me the little duck story", "meaddow", "continue"),
        ("he", "ספר לי את הרפתקת הברווזון", "תשובה שנייה", "המשך"),
        (
            "ru",
            "Расскажи приключение утёнка",
            "второй вариант",
            "дальше",
        ),
    ] {
        let (_dir, controller) = duck_sound_controller();
        configure_household_locale(&controller);
        let (core, _core_rx) = std::sync::mpsc::channel();
        let (ui, ui_rx) = std::sync::mpsc::channel();
        let session = household_session(true);
        controller.inject_qa_voice(session.clone());
        let player = Player::headless(48_000);
        let handle = controller
            .start_live_voice_turn(player.clone(), core, ui, None)
            .unwrap();
        let svc = &controller.runtime().ctx.canvas;
        let ready = |n: usize| {
            assert!(
                wait_until(DEADLINE, || {
                    let _ = player.render_frames(960, 2);
                    session.interrupt_calls.load(Ordering::Acquire) >= n
                        && controller.runtime().ctx.traces.recent(n).len() >= n
                }),
                "{lang}: move {n}, interrupts={} active={} progress={} closed={} traces={}",
                session.interrupt_calls.load(Ordering::Acquire),
                svc.snapshot().active,
                svc.snapshot().round_index,
                session.is_closed(),
                controller.runtime().ctx.traces.recent(n).len()
            );
            let frame = svc.snapshot();
            assert_eq!(frame.lang, lang);
            svc.set_render_state(frame.session_id, frame.round_id, "native");
            assert_eq!(
                svc.game_revision(),
                Some((frame.session_id, frame.round_id))
            );
            frame
        };
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(launch.into())));
        let first = ready(1);
        assert_eq!(first.round_index, 0);
        session.push_ok(VoiceEvent::InputSpeechStarted);
        session.push_ok(VoiceEvent::InputSpeechEnded);
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "early".into(),
            name: "canvas_interact".into(),
            arguments: json!({"command":"choose_branch","args":{"index":0}}),
        });
        session.push_ok(VoiceEvent::OutputTranscript("Left".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![71; 4_800]));
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(answer.into())));
        let middle = ready(2);
        assert_eq!(middle.round_id, first.round_id + 1);
        assert_eq!(middle.round_index, 2);
        assert_eq!(middle.score, 1);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(onward.into())));
        let ending = ready(3);
        assert_eq!(ending.round_id, middle.round_id + 1);
        assert_eq!(ending.round_index, 3);
        assert!(drain_non_empty_captions(&ui_rx).is_empty());
        assert_eq!(session.interrupt_calls.load(Ordering::Acquire), 3);
        handle.cancel(&controller);
    }
}

#[test]
fn game_aside_cannot_bind_the_next_answer_to_a_retired_question() {
    let (_dir, controller) = duck_sound_controller();
    configure_household_locale(&controller);
    let (core, core_rx) = std::sync::mpsc::channel();
    let (ui, _ui_rx) = std::sync::mpsc::channel();
    let session = household_session(true);
    controller.inject_qa_voice(session.clone());
    let handle = controller
        .start_live_voice_turn(Player::headless(48_000), core, ui, None)
        .unwrap();
    let svc = &controller.runtime().ctx.canvas;
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
        "Tell me the little duck story".into(),
    )));
    assert!(wait_until(DEADLINE, || controller
        .runtime()
        .ctx
        .traces
        .recent(1)
        .len()
        == 1));
    let first = svc.snapshot();
    svc.set_render_state(first.session_id, first.round_id, "native");
    session.push_ok(VoiceEvent::InputSpeechStarted);
    session.push_ok(VoiceEvent::InputSpeechEnded);
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
        "I put the towels in the other room.".into(),
    )));
    assert!(wait_until(DEADLINE, || core_rx
        .try_iter()
        .any(|ev| matches!(ev, CoreEvent::QuackVoiceSpeechResumed))));
    svc.game_event(
        first.session_id,
        first.round_id,
        "choose_branch",
        json!({"index":1}),
    )
    .unwrap();
    let next = svc.snapshot();
    svc.set_render_state(next.session_id, next.round_id, "native");
    assert_eq!(next.round_index, 2);
    session.push_ok(VoiceEvent::InputSpeechStarted);
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some("continue".into())));
    assert!(wait_until(DEADLINE, || svc.snapshot().round_index == 3));
    assert_eq!(session.interrupt_calls.load(Ordering::Acquire), 2);
    handle.cancel(&controller);
}

#[test]
fn game_local_turn_ignores_a_late_provider_launch_and_keeps_listening() {
    for requires_transcript in [true, false] {
        let (_dir, controller) = duck_sound_controller();
        configure_household_locale(&controller);
        let (core, _core_rx) = std::sync::mpsc::channel();
        let (ui, ui_rx) = std::sync::mpsc::channel();
        let mut mock = ScriptedResultVoiceSession::new();
        mock.requires_transcript = requires_transcript;
        mock.absorbs_subturn = true;
        let session = Arc::new(mock);
        controller.inject_qa_voice(session.clone());
        let player = Player::headless(48_000);
        let handle = controller
            .start_live_voice_turn(player.clone(), core, ui, None)
            .unwrap();
        let svc = &controller.runtime().ctx.canvas;
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "Tell me the little duck story".into(),
        )));
        assert!(wait_until(DEADLINE, || controller
            .runtime()
            .ctx
            .traces
            .recent(1)
            .len()
            == 1));
        let first = svc.snapshot();
        svc.set_render_state(first.session_id, first.round_id, "native");
        // A provider frame can contain the triggering transcript first, then
        // its endpoint and completion. None of these starts the next question.
        session.push_ok(VoiceEvent::InputSpeechEnded);
        session.push_ok(VoiceEvent::TurnComplete);
        for _ in 0..2 {
            session.push_ok(VoiceEvent::ToolCall {
                call_id: "stale".into(),
                name: "canvas_show".into(),
                arguments: json!({"pack_id":"builtin-guess-sound","lang":"en"}),
            });
            session.push_ok(VoiceEvent::OutputTranscript("Wrong turn".into()));
            session.push_ok(VoiceEvent::AudioPcm24k(vec![70; 4800]));
            session.push_ok(VoiceEvent::TurnComplete);
        }
        // Both the recognition deadline and the old stray-turn window are
        // too short to protect an entire narrated game.
        std::thread::sleep(Duration::from_millis(1000));
        assert!(
            !session.is_closed(),
            "a late response must not expire this session"
        );
        assert_eq!(
            svc.game_revision(),
            Some((first.session_id, first.round_id))
        );
        assert_eq!(controller.runtime().ctx.traces.recent(8).len(), 1);
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 0);
        assert!(drain_non_empty_captions(&ui_rx).is_empty());
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("two".into())));
        assert!(wait_until(DEADLINE, || svc.snapshot().score == 1));
        assert_eq!(svc.snapshot().round_index, 2);
        handle.cancel(&controller);
    }
}

#[test]
fn new_speech_after_a_display_move_keeps_early_tools_until_the_words_arrive() {
    for requires_transcript in [true, false] {
        let (_dir, controller) = duck_sound_controller();
        configure_household_locale(&controller);
        let (core, _core_rx) = std::sync::mpsc::channel();
        let (ui, _ui_rx) = std::sync::mpsc::channel();
        let mut mock = ScriptedResultVoiceSession::new();
        mock.requires_transcript = requires_transcript;
        mock.absorbs_subturn = true;
        let session = Arc::new(mock);
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(Player::headless(48_000), core, ui, None)
            .unwrap();
        let svc = &controller.runtime().ctx.canvas;
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "Tell me the little duck story".into(),
        )));
        assert!(wait_until(DEADLINE, || !controller
            .runtime()
            .ctx
            .traces
            .recent(1)
            .is_empty()));
        let first = svc.snapshot();
        svc.set_render_state(first.session_id, first.round_id, "native");
        if requires_transcript {
            session.push_ok(VoiceEvent::InputSpeechStarted);
        } else {
            session.push_ok(VoiceEvent::InputTranscriptSnapshot("What time".into()));
        }
        session.push_ok(VoiceEvent::InputSpeechEnded);
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "clock".into(),
            name: "clock_now".into(),
            arguments: json!({}),
        });
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 0);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "What time is it?".into(),
        )));
        assert!(
            wait_until(Duration::from_millis(1300), || session
                .tool_response_count
                .load(Ordering::Acquire)
                == 1),
            "a fresh clock request overtook ASR and was dropped"
        );
        assert_eq!(session.tool_responses.lock().unwrap()[0].1, "clock_now");
        assert_eq!(
            svc.game_revision(),
            Some((first.session_id, first.round_id))
        );
        handle.cancel(&controller);
    }
}

#[test]
fn game_spoken_answer_cannot_spill_onto_a_new_question_after_touch() {
    let (_dir, controller) = duck_sound_controller();
    configure_household_locale(&controller);
    let svc = &controller.runtime().ctx.canvas;
    let frame = svc
        .open_builtin_or_pack("builtin-guess-sound", "en", None)
        .unwrap();
    svc.set_render_state(frame.session_id, frame.round_id, "native");
    let (core, _core_rx) = std::sync::mpsc::channel();
    let (ui, _ui_rx) = std::sync::mpsc::channel();
    let session = household_session(true);
    controller.inject_qa_voice(session.clone());
    let handle = controller
        .start_live_voice_turn(Player::headless(48_000), core, ui, None)
        .unwrap();
    session.push_ok(VoiceEvent::InputSpeechStarted);
    session.push_ok(VoiceEvent::InputTranscript("option ".into()));
    assert!(wait_until(DEADLINE, || handle
        .saw_input_transcript
        .load(Ordering::Acquire)));
    svc.game_event(frame.session_id, frame.round_id, "next_round", json!({}))
        .unwrap();
    let next = svc.snapshot();
    svc.set_render_state(next.session_id, next.round_id, "native");
    assert_eq!(next.round_index, 1);
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
        "option three".into(),
    )));
    session.push_ok(VoiceEvent::ToolCall {
        call_id: "late".into(),
        name: "canvas_interact".into(),
        arguments: json!({"command":"select_answer","args":{"index":2}}),
    });
    assert!(wait_until(DEADLINE, || session
        .tool_response_count
        .load(Ordering::Acquire)
        == 1));
    assert_eq!(
        session.tool_responses.lock().unwrap()[0].2["error"],
        "choice_unclear"
    );
    session.push_ok(VoiceEvent::ToolCall {
        call_id: "late-next".into(),
        name: "canvas_interact".into(),
        arguments: json!({"command":"next_round"}),
    });
    assert!(wait_until(DEADLINE, || session
        .tool_response_count
        .load(Ordering::Acquire)
        == 2));
    assert_eq!(
        session.tool_responses.lock().unwrap()[1].2["error"],
        "choice_unclear"
    );
    assert_eq!(svc.snapshot().round_id, next.round_id);
    assert_eq!(svc.snapshot().score, 0);
    handle.cancel(&controller);
}

/// The server may start its answer before the recognizer finishes the
/// current words. Partial speech can buy time but cannot authorize an effect.
#[test]
fn valid_streamed_words_hold_early_audio_until_a_late_final_without_mic_only_permission() {
    let (_dir, controller) = duck_sound_controller();
    configure_household_locale(&controller);
    let (core, _core_rx) = std::sync::mpsc::channel();
    let (ui, ui_rx) = std::sync::mpsc::channel();
    let session = household_session(false);
    controller.inject_qa_voice(session.clone());
    let player = Player::headless(48_000);
    let handle = controller
        .start_live_voice_turn(player.clone(), core, ui, None)
        .unwrap();
    session.push_ok(VoiceEvent::InputTranscript("What time".into()));
    session.push_ok(VoiceEvent::OutputTranscript("It is noon.".into()));
    session.push_ok(VoiceEvent::AudioPcm24k(vec![101; 9600]));
    session.push_ok(VoiceEvent::TurnComplete);
    assert!(wait_until(DEADLINE, || handle
        .saw_input_transcript
        .load(Ordering::Acquire)));
    std::thread::sleep(Duration::from_millis(1010));
    assert!(drain_non_empty_captions(&ui_rx).is_empty());
    assert!(
        !session.is_closed(),
        "lost the current words before the final arrived"
    );
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
        "What time is it?".into(),
    )));
    assert!(wait_until(DEADLINE, || {
        let _ = player.render_frames(960, 2);
        !controller.runtime().ctx.traces.recent(1).is_empty()
    }));
    let last = &controller.runtime().ctx.traces.recent(1)[0];
    assert!(last.first_audio_ms.is_some());
    assert!(last.recognition_wait_ms.is_some_and(|t| t >= 900));
    assert!(last.tools.is_empty());
    handle.cancel(&controller);
}
