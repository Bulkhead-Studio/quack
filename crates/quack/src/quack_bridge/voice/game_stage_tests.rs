// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

// Layer 1 closed-loop seam & audio-timeline oracle tests for Stage-Led Game UX.
// Wires real `QuackApplianceController`, `CanvasService`, `VoiceInbox`, `CanvasUiState`/`CueQueue`,
// and headless `Player` PCM taps together (0 dB, $0, zero seam mocks) plus negative controls.

use super::*;
use crate::quack_bridge::canvas_ui::CanvasUiState;
use crate::ui::renderer::{Kind, prepare_fb};
use crate::ui::webview::canvas::CanvasAssetRoots;
use quack_agent::canvas::{BUILTIN_GUESS_SOUND_ID, QUIZ_REVEAL_BEAT};
use quack_agent::canvas_templates::FastPackPayload;
use quack_agent::duplex::{ToolTurnOutcome, TurnClosurePolicy, classify_turn_closure};
use quack_agent::pack_index::PackRecord;
use quack_agent::policy::CallerPrincipal;
use quack_agent::voice_facade::{
    MAX_FACADE_SCHEMA_BYTES, MAX_FACADE_TOOL_COUNT, measure_tool_definitions,
    voice_facade_tool_definitions,
};

const GAME_DEADLINE: Duration = Duration::from_secs(4);

fn stage_game_controller() -> (tempfile::TempDir, Arc<QuackApplianceController>) {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = crate::config::Config::default();
    cfg.paths.state_dir = dir.path().display().to_string();
    let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
    let controller =
        QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
    controller.runtime().ctx.set_locale(LocaleConfig {
        ui_language: "en".into(),
        spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
        follow_spoken_language: true,
    });

    // Install 4 real decodable sound packs so Guess the Sound deals real installed audio clues.
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 16_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    for (idx, (id, title_en, title_he, title_ru)) in [
        ("duck", "Duck", "ברווז", "Утка"),
        ("lion", "Lion", "אריה", "Лев"),
        ("cow", "Cow", "פרה", "Корова"),
        ("dog", "Dog", "כלב", "Собака"),
    ]
    .into_iter()
    .enumerate()
    {
        let pdir = controller.packs_dir().join(id);
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(
            pdir.join("pack.toml"),
            format!(
                "id = \"{id}\"\ntitle = \"{title_en}\"\n[titles]\nen = \"{title_en}\"\nhe = \"{title_he}\"\nru = \"{title_ru}\"\n"
            ),
        )
        .unwrap();
        image::RgbaImage::from_pixel(32, 32, image::Rgba([220, 180, 60, 255]))
            .save(pdir.join("visual.png"))
            .unwrap();
        let mut wav = hound::WavWriter::create(pdir.join("take1.wav"), spec).unwrap();
        let freq = 360.0 + (idx as f32) * 80.0;
        for i in 0..4_800 {
            let phase = i as f32 * std::f32::consts::TAU * freq / 16_000.0;
            wav.write_sample((phase.sin() * 12_000.0) as i16).unwrap();
        }
        wav.finalize().unwrap();
        controller
            .runtime()
            .ctx
            .pack_index
            .upsert(&PackRecord {
                canonical_id: id.into(),
                subject: id.into(),
                title: title_en.into(),
                category: "animals".into(),
                local_path: Some(pdir.display().to_string()),
                ..Default::default()
            })
            .unwrap();
    }
    (dir, controller)
}

fn game_voice_session() -> Arc<ScriptedResultVoiceSession> {
    let mut session = ScriptedResultVoiceSession::new();
    session.requires_transcript = true;
    session.absorbs_subturn = true;
    session = session
        .with_explicit_barge_in_interrupt()
        .with_drops_aborted_internally();
    session.push_ok(VoiceEvent::SessionReady);
    Arc::new(session)
}

fn wait_for(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    pred()
}

fn stage_ui_roots(dir: &tempfile::TempDir, controller: &QuackApplianceController) -> CanvasAssetRoots {
    CanvasAssetRoots {
        sounds_dir: controller.packs_dir().to_path_buf(),
        characters_dir: controller.characters_dir().to_path_buf(),
        canvas_dir: dir.path().join("canvas"),
    }
}

fn current_quiz_correct_and_wrong(controller: &QuackApplianceController) -> (String, String, String) {
    let snap = controller.runtime().ctx.canvas.snapshot();
    let Some(FastPackPayload::ChoiceQuiz(q)) = snap.payload.as_ref() else {
        panic!("expected ChoiceQuiz payload");
    };
    let round = &q.rounds[snap.round_index as usize];
    let correct = round
        .choices
        .iter()
        .find(|c| c.id == round.correct_choice_id)
        .unwrap();
    let wrong = round
        .choices
        .iter()
        .find(|c| c.id != round.correct_choice_id)
        .unwrap();
    (correct.id.clone(), correct.label.clone(), wrong.id.clone())
}

#[test]
fn stage_led_launch_and_rounds_zero_preemption_and_reveal_beat_timing() {
    let (dir, controller) = stage_game_controller();
    controller.set_qa_close_on_terminal_turn(true);

    let prepared = prepare_fb(Kind::Headless, std::path::Path::new(""), 0).unwrap();
    let screen = &prepared.screen;
    let player = Player::headless(48_000);
    let mut ui = CanvasUiState::new(stage_ui_roots(&dir, &controller));

    // Launch Guess the Sound via provider `canvas_show` tool call (non-shortcut phrasing).
    let session = game_voice_session();
    controller.inject_qa_voice(session.clone());
    let (core_tx, _core_rx) = std::sync::mpsc::channel();
    let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
    let handle = controller
        .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
        .unwrap();

    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
        "Let's do a quick round together please.".into(),
    )));
    session.push_ok(VoiceEvent::ToolCall {
        call_id: "show-quiz".into(),
        name: "canvas_show".into(),
        arguments: json!({ "brief": "Guess the sound", "pack_id": BUILTIN_GUESS_SOUND_ID, "lang": "en" }),
    });
    assert!(wait_for(GAME_DEADLINE, || {
        session.tool_response_count.load(Ordering::Acquire) == 1
    }));
    session.push_ok(VoiceEvent::OutputTranscript("Let's play!".into()));
    session.push_ok(VoiceEvent::AudioPcm24k(vec![32u8; 4_800]));
    session.push_ok(VoiceEvent::TurnComplete);

    // 1. Zero VoiceInbox mid-round/launch prompts -> impossible to race POST_TOOL_STRAY_TURN_WINDOW.
    assert_eq!(
        controller.runtime().ctx.voice_inbox.pending_count(),
        0,
        "ChoiceQuiz launch must emit zero VoiceInbox prompts"
    );

    // 2. Voice session drains short launch ack and closes the hot mic (`CloseMicPreserveSession`).
    assert!(
        wait_for(GAME_DEADLINE, || {
            let _ = player.render_frames(960, 2);
            session.is_closed()
        }),
        "Stage-Led game launch must close hot mic (CloseMicPreserveSession)"
    );
    assert!(
        controller.runtime().ctx.canvas.snapshot().active,
        "game must remain active after hot mic closes"
    );

    // 3. Round 1 clue plays cleanly on the headless mixer with 0 preemptions.
    let mut played_round1_clue = false;
    for _ in 0..400 {
        ui.poll(
            &controller,
            screen,
            &player,
            false,
            true,
            crate::core::Phase::Home,
            Instant::now(),
        );
        let _ = player.render_frames(480, 1);
        let (clues, _, _) = ui.game_audio_stats();
        if clues >= 1 && !controller.game_audio_active() {
            played_round1_clue = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(played_round1_clue, "Round 1 animal clue must play cleanly");
    assert_eq!(ui.clue_preempted_count(), 0, "Round 1 clue must never be preempted");

    // 4. Answer Round 1 correctly via real revision-stamped TouchUi seam:
    //    feedback earcon within <= 80 ms, green reveal held >= 900 ms BEFORE Round 2 deals.
    let (correct_id, _, _) = current_quiz_correct_and_wrong(&controller);
    let snap0 = controller.runtime().ctx.canvas.snapshot();
    let ans = controller.invoke_sync(
        CallerPrincipal::TouchUi,
        "canvas.interact",
        json!({
            "command": "select_answer",
            "session_id": snap0.session_id,
            "round_id": snap0.round_id,
            "args": { "id": correct_id }
        }),
    );
    assert!(ans.ok, "{:?}", ans.output);
    assert_eq!(ans.output["status"], "correct");
    assert_eq!(
        controller.runtime().ctx.voice_inbox.pending_count(),
        0,
        "correct answer must emit zero VoiceInbox prompts"
    );

    let answer_t0 = Instant::now();
    let mut saw_correct_audio_within_80ms = false;
    for step in 0..8 {
        let now = answer_t0 + Duration::from_millis(step * 10);
        ui.poll(&controller, screen, &player, false, true, crate::core::Phase::Home, now);
        let pcm = player.render_frames(480, 1);
        if pcm.iter().any(|&s| s.abs() > 100) {
            saw_correct_audio_within_80ms = true;
        }
    }
    assert!(
        saw_correct_audio_within_80ms,
        "correct answer must start 'correct' earcon within <= 80 ms"
    );
    assert_eq!(
        controller.runtime().ctx.canvas.snapshot().round_index,
        0,
        "Round 1 must stay visible during the reveal beat instead of jumping at t=0ms"
    );

    // At t + 850 ms: STILL holding Round 1 green reveal beat, and a revision-stamped toddler
    // double-tap targeting the reveal revision is absorbed cleanly without penalizing Round 2!
    ui.poll(
        &controller,
        screen,
        &player,
        false,
        true,
        crate::core::Phase::Home,
        answer_t0 + Duration::from_millis(850),
    );
    let reveal_snap = controller.runtime().ctx.canvas.snapshot();
    assert_eq!(
        reveal_snap.round_index, 0,
        "Round 1 reveal beat must hold >= 900 ms before dealing Round 2"
    );
    let dbl = controller.invoke_sync(
        CallerPrincipal::TouchUi,
        "canvas.interact",
        json!({
            "command": "select_answer",
            "session_id": reveal_snap.session_id,
            "round_id": reveal_snap.round_id,
            "args": { "index": 0 }
        }),
    );
    assert!(dbl.ok, "{:?}", dbl.output);
    assert_eq!(dbl.output["status"], "revealing");
    assert_eq!(controller.runtime().ctx.canvas.snapshot().round_index, 0);

    // At t + 1_150 ms: reveal completes -> Round 2 deals -> Clue 2 plays with 0 preemptions!
    let clues_before_r2 = ui.game_audio_stats().0;
    let mut sim_now = answer_t0 + QUIZ_REVEAL_BEAT + Duration::from_millis(50);
    ui.poll(&controller, screen, &player, false, true, crate::core::Phase::Home, sim_now);
    assert_eq!(
        controller.runtime().ctx.canvas.snapshot().round_index,
        1,
        "Round 2 must deal once the ~1.1 s reveal beat elapses"
    );
    let mut played_round2_clue = false;
    for _ in 0..400 {
        sim_now += Duration::from_millis(10);
        ui.poll(&controller, screen, &player, false, true, crate::core::Phase::Home, sim_now);
        let _ = player.render_frames(480, 1);
        if ui.game_audio_stats().0 > clues_before_r2 {
            played_round2_clue = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(played_round2_clue, "Round 2 animal clue must play after reveal beat");
    assert_eq!(
        ui.clue_preempted_count(),
        0,
        "zero ClueEvent::Preempted allowed across game launch and round transition"
    );
    assert_eq!(controller.runtime().ctx.voice_inbox.pending_count(), 0);
    handle.cancel(&controller);
}

#[test]
fn wrong_answer_calm_chime_and_dim_with_zero_tts_lecture() {
    let (dir, controller) = stage_game_controller();
    let prepared = prepare_fb(Kind::Headless, std::path::Path::new(""), 0).unwrap();
    let screen = &prepared.screen;
    let player = Player::headless(48_000);
    let mut ui = CanvasUiState::new(stage_ui_roots(&dir, &controller));

    let show = controller.invoke_sync(
        CallerPrincipal::TouchUi,
        "canvas.show",
        json!({ "pack_id": BUILTIN_GUESS_SOUND_ID, "lang": "en" }),
    );
    assert!(show.ok, "{:?}", show.output);
    for _ in 0..400 {
        ui.poll(
            &controller,
            screen,
            &player,
            false,
            true,
            crate::core::Phase::Home,
            Instant::now(),
        );
        let _ = player.render_frames(480, 1);
        if ui.game_audio_stats().0 >= 1 && !controller.game_audio_active() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    let (_, _, wrong_id) = current_quiz_correct_and_wrong(&controller);
    let snap = controller.runtime().ctx.canvas.snapshot();
    let res = controller.invoke_sync(
        CallerPrincipal::TouchUi,
        "canvas.interact",
        json!({
            "command": "select_answer",
            "session_id": snap.session_id,
            "round_id": snap.round_id,
            "args": { "id": wrong_id }
        }),
    );
    assert!(res.ok);
    assert_eq!(res.output["status"], "try_again");
    assert_eq!(
        controller.runtime().ctx.voice_inbox.pending_count(),
        0,
        "wrong answer must emit zero VoiceInbox TTS lectures"
    );

    let wrong_t0 = Instant::now();
    let mut saw_wrong_earcon = false;
    for step in 0..8 {
        ui.poll(
            &controller,
            screen,
            &player,
            false,
            true,
            crate::core::Phase::Home,
            wrong_t0 + Duration::from_millis(step * 10),
        );
        if player.render_frames(480, 1).iter().any(|&s| s.abs() > 100) {
            saw_wrong_earcon = true;
        }
    }
    assert!(saw_wrong_earcon, "wrong answer must play calm 'wrong' earcon within <= 80 ms");
    assert_eq!(controller.runtime().ctx.canvas.snapshot().round_index, 0);
}

#[test]
fn touch_launch_local_shortcut_and_provider_launch_full_game_parity() {
    let (_dir_t, ctrl_touch) = stage_game_controller();
    let (_dir_l, ctrl_local) = stage_game_controller();
    let (_dir_p, ctrl_provider) = stage_game_controller();
    ctrl_local.set_qa_close_on_terminal_turn(true);
    ctrl_provider.set_qa_close_on_terminal_turn(true);

    // 1. Touch launch
    assert!(
        ctrl_touch
            .invoke_sync(
                CallerPrincipal::TouchUi,
                "canvas.show",
                json!({ "pack_id": BUILTIN_GUESS_SOUND_ID, "lang": "en" }),
            )
            .ok
    );

    // 2. Local built-in shortcut launch ("Start the animal sound game please." -> no provider tool call needed)
    let session_l = game_voice_session();
    ctrl_local.inject_qa_voice(session_l.clone());
    let (core_tx, _core_rx) = std::sync::mpsc::channel();
    let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
    let player_l = Player::headless(48_000);
    let handle_l = ctrl_local
        .start_live_voice_turn(player_l.clone(), core_tx, ui_tx, None)
        .unwrap();
    session_l.push_ok(VoiceEvent::InputTranscriptComplete(Some(
        "Start the animal sound game please.".into(),
    )));
    session_l.push_ok(VoiceEvent::TurnComplete);
    assert!(
        wait_for(GAME_DEADLINE, || {
            let _ = player_l.render_frames(960, 2);
            ctrl_local.runtime().ctx.canvas.snapshot().active && session_l.is_closed()
        }),
        "local shortcut launch must open game and close hot mic without needing provider tool call"
    );

    // 3. Provider tool launch (non-shortcut utterance -> canvas_show tool call -> closes hot mic)
    let session_p = game_voice_session();
    ctrl_provider.inject_qa_voice(session_p.clone());
    let (core_tx, _core_rx) = std::sync::mpsc::channel();
    let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
    let player_p = Player::headless(48_000);
    let handle_p = ctrl_provider
        .start_live_voice_turn(player_p.clone(), core_tx, ui_tx, None)
        .unwrap();
    session_p.push_ok(VoiceEvent::InputTranscriptComplete(Some(
        "Let's play something fun together.".into(),
    )));
    session_p.push_ok(VoiceEvent::ToolCall {
        call_id: "show-1".into(),
        name: "canvas_show".into(),
        arguments: json!({ "brief": "Guess the sound", "pack_id": BUILTIN_GUESS_SOUND_ID, "lang": "en" }),
    });
    assert!(wait_for(GAME_DEADLINE, || {
        session_p.tool_response_count.load(Ordering::Acquire) == 1
    }));
    session_p.push_ok(VoiceEvent::TurnComplete);
    assert!(
        wait_for(GAME_DEADLINE, || {
            let _ = player_p.render_frames(960, 2);
            session_p.is_closed()
        }),
        "provider tool launch must converge to the exact same closed-mic Stage-Led state"
    );

    for ctrl in [&ctrl_touch, &ctrl_local, &ctrl_provider] {
        assert_eq!(ctrl.runtime().ctx.canvas.snapshot().summary_json()["host_mode"], "sfx_only");
        assert_eq!(ctrl.runtime().ctx.voice_inbox.pending_count(), 0);
    }
    handle_l.cancel(&ctrl_local);
    handle_p.cancel(&ctrl_provider);
}

#[test]
fn parent_coaching_never_hijacks_quiz_or_hits_three_strike_hangup() {
    let (_dir, controller) = stage_game_controller();
    let svc = &controller.runtime().ctx.canvas;
    let frame = svc
        .open_builtin_or_pack(BUILTIN_GUESS_SOUND_ID, "he", None)
        .unwrap();
    svc.set_render_state(frame.session_id, frame.round_id, "native");

    // Exercise REAL `conversation_end(reason="not_addressed")` settlement > MAX_SIDE_TALK_DISMISSALS (3)
    // plus attempted `sounds.play` hijacks on Hebrew/English coaching variants while a game is visible.
    let session = game_voice_session();
    controller.inject_qa_voice(session.clone());
    let (core_tx, _core_rx) = std::sync::mpsc::channel();
    let (ui_tx, ui_rx) = std::sync::mpsc::channel();
    let player = Player::headless(48_000);
    let handle = controller
        .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
        .unwrap();

    // Complete Turn 1 so session is in follow-up regime with confirmed turn > 0.
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some("מה השעה?".into())));
    session.push_ok(VoiceEvent::OutputTranscript("השעה שתיים.".into()));
    session.push_ok(VoiceEvent::AudioPcm24k(vec![20u8; 4_800]));
    session.push_ok(VoiceEvent::TurnComplete);
    assert!(wait_for(GAME_DEADLINE, || {
        let _ = player.render_frames(960, 2);
        controller.runtime().ctx.traces.recent(1).len() == 1
    }));
    while ui_rx.try_recv().is_ok() {}

    // 4 consecutive `conversation_end(not_addressed)` side-talk turns (> MAX_SIDE_TALK_DISMISSALS = 3)
    // MUST stay open with silent receipt while Stage-Led game is visible!
    let mut expected_tool_resps = 0usize;
    for i in 0..4usize {
        session.push_ok(VoiceEvent::InputSpeechStarted);
        session.push_ok(VoiceEvent::InputSpeechEnded);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(format!(
            "תראה איזה יופי {i}"
        ))));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: format!("aside-end-{i}"),
            name: "conversation_end".into(),
            arguments: json!({ "reason": "not_addressed" }),
        });
        expected_tool_resps += 1;
        assert!(
            wait_for(GAME_DEADLINE, || {
                session.tool_response_count.load(Ordering::Acquire) >= expected_tool_resps
            }),
            "side-talk turn {i} must receive ignored receipt"
        );
        session.push_ok(VoiceEvent::TurnComplete);
        assert!(wait_for(GAME_DEADLINE, || {
            let _ = player.render_frames(960, 2);
            !session.is_closed()
        }));
    }
    assert!(
        !session.is_closed(),
        "4 consecutive side-talk dismissals (>3) must NOT hang up during active Stage-Led game"
    );

    // 5 multilingual coaching questions (including "איך עושה כלב?" & "How does a dog sound?")
    // must produce 0 sounds.play hijacks and 0 TTS captions.
    for (idx, coaching) in [
        "היי, איזו חיה עושה את הקול הזה? זה כלב או פרה?",
        "איזה צליל עושה החיה?",
        "איזה צליל עושה כלב?",
        "איך עושה כלב?",
        "How does a dog sound?",
    ]
    .into_iter()
    .enumerate()
    {
        session.push_ok(VoiceEvent::InputSpeechStarted);
        session.push_ok(VoiceEvent::InputSpeechEnded);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(coaching.into())));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: format!("coach-snd-{idx}"),
            name: "sounds".into(),
            arguments: json!({ "action": "play", "subject": "dog", "lang": "he" }),
        });
        session.push_ok(VoiceEvent::OutputTranscript("הנה כלב!".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![90u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);
        let target_traces = 1 + 4 + idx + 1;
        let _ = wait_for(Duration::from_millis(300), || {
            let _ = player.render_frames(960, 2);
            controller.runtime().ctx.traces.recent(20).len() >= target_traces
        });
    }

    assert!(
        controller.runtime().ctx.sounds.active().is_none(),
        "parent coaching must NEVER hijack Guess the Sound with sounds.play"
    );
    assert_eq!(svc.snapshot().round_index, 0);
    assert_eq!(svc.snapshot().score, 0);
    assert!(!session.is_closed());
    let mut leaked = Vec::new();
    while let Ok(cmd) = ui_rx.try_recv() {
        if let UiCommand::Dialogue {
            update: DialogueUpdate::Answer(t),
            ..
        } = cmd
            && !t.trim().is_empty()
        {
            leaked.push(t);
        }
    }
    assert!(
        leaked.is_empty(),
        "parent coaching must emit 0 TTS replies, got captions: {leaked:?}"
    );
    handle.cancel(&controller);
}

#[test]
fn wake_prefixed_answers_addressed_screen_act_fencing_and_unrelated_query_yield() {
    let (_dir, controller) = stage_game_controller();
    let svc = &controller.runtime().ctx.canvas;

    // 1. Wake-prefixed direct answers resolve cleanly in EN, HE, and RU.
    for (lang, wake_prefix) in [
        ("en", "Hey Quack,"),
        ("en", "Quack"),
        ("he", "קוואק,"),
        ("he", "היי קוואק"),
        ("ru", "Эй Квак,"),
    ] {
        let frame = svc
            .open_builtin_or_pack(BUILTIN_GUESS_SOUND_ID, lang, None)
            .unwrap();
        svc.set_render_state(frame.session_id, frame.round_id, "native");
        let (_, correct_label, _) = current_quiz_correct_and_wrong(&controller);
        let utterance = format!("{wake_prefix} {correct_label}");
        assert!(
            svc.snapshot().resolve_spoken_choice(&utterance).is_some(),
            "wake-prefixed answer '{utterance}' ({lang}) must resolve directly"
        );
        let num_utterance = format!("{wake_prefix} 2");
        assert!(
            svc.snapshot().resolve_spoken_choice(&num_utterance).is_some(),
            "wake-prefixed numeric answer '{num_utterance}' ({lang}) must resolve directly"
        );
    }

    // 2. Addressed natural toddler phrasing unlocks real agentic `screen_act` EVEN when model omits
    //    `screen_gen` (bridge stamps speech-onset `screen_gen` atomically before worker dispatch!).
    let frame = svc
        .open_builtin_or_pack(BUILTIN_GUESS_SOUND_ID, "en", None)
        .unwrap();
    svc.set_render_state(frame.session_id, frame.round_id, "native");
    let (_, correct_label, _) = current_quiz_correct_and_wrong(&controller);
    let look = controller.invoke_sync(CallerPrincipal::MaintainerCli, "screen.look", json!({}));
    assert!(look.ok, "{:?}", look.output);
    let target_aff = look.output["affordances"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["label"].as_str() == Some(correct_label.as_str()))
        .expect("correct choice must appear in ScreenAffordances")["id"]
        .as_str()
        .unwrap()
        .to_string();

    let session = game_voice_session();
    controller.inject_qa_voice(session.clone());
    let (core_tx, _core_rx) = std::sync::mpsc::channel();
    let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
    let player = Player::headless(48_000);
    let handle = controller
        .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
        .unwrap();

    // Verify wake-prefixed comparison, contraction negation ("don't"), punctuation-free disjunction,
    // and stale numeric-string `screen_gen: "41"` are ALL REJECTED for `screen_act`!
    let mut expected_resps = 0usize;
    let look_gen = look.output["screen_gen"].as_u64().unwrap();
    let stale_gen_str = (look_gen + 99).to_string();
    for (idx, (utterance, args)) in [
        ("Hey Quack, is it a dog or a cow?", json!({ "id": target_aff })),
        ("Hey Quack, dog or cow", json!({ "id": target_aff })),
        ("Hey Quack, don't pick number one", json!({ "id": target_aff })),
        (
            "Hey Quack, the funny furry animal on screen!",
            json!({ "id": target_aff, "screen_gen": stale_gen_str }),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        session.push_ok(VoiceEvent::InputSpeechStarted);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(utterance.into())));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: format!("reject-act-{idx}"),
            name: "screen_act".into(),
            arguments: args,
        });
        expected_resps += 1;
        assert!(wait_for(GAME_DEADLINE, || {
            session.tool_response_count.load(Ordering::Acquire) == expected_resps
        }));
        assert_eq!(
            session.tool_responses.lock().unwrap()[expected_resps - 1].2["error"],
            "choice_unclear",
            "'{utterance}' must NOT unlock screen_act"
        );
        session.push_ok(VoiceEvent::TurnComplete);
        let want_traces = expected_resps;
        assert!(wait_for(GAME_DEADLINE, || {
            let _ = player.render_frames(960, 2);
            controller.runtime().ctx.traces.recent(10).len() >= want_traces
        }));
    }

    // Now verify genuine addressed natural answer ("Hey Quack, the funny furry animal on screen!") succeeds!
    session.push_ok(VoiceEvent::InputSpeechStarted);
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
        "Hey Quack, the funny furry animal on screen!".into(),
    )));
    session.push_ok(VoiceEvent::ToolCall {
        call_id: "addr-act".into(),
        name: "screen_act".into(),
        arguments: json!({ "id": target_aff }),
    });
    expected_resps += 1;
    assert!(wait_for(GAME_DEADLINE, || {
        session.tool_response_count.load(Ordering::Acquire) == expected_resps
    }));
    let resp = session.tool_responses.lock().unwrap()[expected_resps - 1].2.clone();
    assert_eq!(
        resp["status"], "done",
        "addressed natural toddler speech must succeed via screen_act, got {resp:?}"
    );
    assert_eq!(svc.snapshot().score, 1);

    // 3. Unrelated mid-game query (`clock.now`) answers cleanly AND closes hot mic (`CloseMicPreserveSession`)
    //    instead of reopening a 7 s hot-mic follow-up window over the active game!
    session.push_ok(VoiceEvent::TurnComplete);
    let want_traces_after_addr = expected_resps;
    assert!(wait_for(GAME_DEADLINE, || {
        let _ = player.render_frames(960, 2);
        controller.runtime().ctx.traces.recent(10).len() >= want_traces_after_addr
    }));
    handle.cancel(&controller);

    controller.set_qa_close_on_terminal_turn(true);
    let session_clock = game_voice_session();
    controller.inject_qa_voice(session_clock.clone());
    let (core_tx2, _core_rx2) = std::sync::mpsc::channel();
    let (ui_tx2, _ui_rx2) = std::sync::mpsc::channel();
    let handle_clock = controller
        .start_live_voice_turn(player.clone(), core_tx2, ui_tx2, None)
        .unwrap();
    let sid_before_query = svc.snapshot().session_id;
    session_clock.push_ok(VoiceEvent::InputTranscriptComplete(Some(
        "Hey Quack, what time is it?".into(),
    )));
    session_clock.push_ok(VoiceEvent::ToolCall {
        call_id: "mid-clock".into(),
        name: "clock_now".into(),
        arguments: json!({}),
    });
    assert!(wait_for(GAME_DEADLINE, || {
        session_clock.tool_response_count.load(Ordering::Acquire) == 1
    }));
    session_clock.push_ok(VoiceEvent::OutputTranscript("It is 6 PM.".into()));
    session_clock.push_ok(VoiceEvent::AudioPcm24k(vec![20u8; 4_800]));
    session_clock.push_ok(VoiceEvent::TurnComplete);
    assert!(
        wait_for(GAME_DEADLINE, || {
            let _ = player.render_frames(960, 2);
            session_clock.is_closed()
        }),
        "unrelated mid-game query (clock.now) must yield hot mic back to Stage-Led game"
    );
    assert!(svc.snapshot().active && svc.snapshot().session_id == sid_before_query);
    handle_clock.cancel(&controller);
}

#[test]
fn spotlight_story_memory_grid_creative_html_and_facade_bounds() {
    let (_dir, controller) = stage_game_controller();

    for (tool, args, receipt) in [
        (
            "canvas.show",
            json!({ "pack_id": "builtin-guess-sound" }),
            json!({ "status": "shown", "session": { "template_kind": "choice_quiz" } }),
        ),
        (
            "canvas.interact",
            json!({ "command": "select_answer" }),
            json!({ "status": "correct", "session": { "template_kind": "choice_quiz" } }),
        ),
        (
            "canvas.show",
            json!({ "pack_id": "builtin-sound-memory" }),
            json!({ "status": "shown", "session": { "template_kind": "memory_grid" } }),
        ),
        (
            "canvas.show",
            json!({ "pack_id": "builtin-duck-story" }),
            json!({ "status": "shown", "session": { "template_kind": "spotlight_story" } }),
        ),
        (
            "canvas.show",
            json!({ "brief": "Solar system", "tier": "creative" }),
            json!({ "status": "shown", "session": { "tier": "creative_html" } }),
        ),
        (
            "screen.act",
            json!({ "id": "e1" }),
            json!({ "status": "done", "result": { "status": "correct", "session": { "template_kind": "choice_quiz" } } }),
        ),
    ] {
        let outcome = ToolTurnOutcome::from_invocation(tool, &args, true, &receipt, false);
        assert_eq!(
            classify_turn_closure(&[outcome]),
            TurnClosurePolicy::CloseMicPreserveSession,
            "expected CloseMicPreserveSession for {tool} / {receipt}"
        );
    }

    let defs = voice_facade_tool_definitions(controller.runtime());
    let metrics = measure_tool_definitions(&defs);
    assert!(metrics.tool_count <= MAX_FACADE_TOOL_COUNT);
    assert!(metrics.schema_bytes <= MAX_FACADE_SCHEMA_BYTES);

    // 3. Creative HTML voice controls stay reachable via `screen_act` (not blocked by template-game gate).
    controller
        .runtime()
        .ctx
        .canvas
        .set_generator(Arc::new(quack_agent::FixtureCanvasGenerator));
    let shown = controller.invoke_sync(
        CallerPrincipal::TouchUi,
        "canvas.show",
        json!({ "brief": "volcano simulation", "creative": true, "wait": true }),
    );
    assert!(shown.ok, "{:?}", shown.output);
    let snap = controller.runtime().ctx.canvas.snapshot();
    assert_eq!(snap.tier, "creative_html");
    controller
        .runtime()
        .ctx
        .canvas
        .set_render_state(snap.session_id, snap.round_id, "wpe_live");
    let look = controller.invoke_sync(CallerPrincipal::MaintainerCli, "screen.look", json!({}));
    assert!(look.ok, "{:?}", look.output);
    let creative_aff = look.output["affordances"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["role"].as_str() == Some("button"))
        .expect("creative_html command affordance must exist")["id"]
        .as_str()
        .unwrap()
        .to_string();
    let session = game_voice_session();
    controller.inject_qa_voice(session.clone());
    let (core_tx, _core_rx) = std::sync::mpsc::channel();
    let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
    let player = Player::headless(48_000);
    let handle = controller
        .start_live_voice_turn(player, core_tx, ui_tx, None)
        .unwrap();
    session.push_ok(VoiceEvent::InputSpeechStarted);
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
        "Hey Quack, trigger the next step.".into(),
    )));
    session.push_ok(VoiceEvent::ToolCall {
        call_id: "creative-act".into(),
        name: "screen_act".into(),
        arguments: json!({ "id": creative_aff }),
    });
    assert!(wait_for(GAME_DEADLINE, || {
        session.tool_response_count.load(Ordering::Acquire) == 1
    }));
    let creative_resp = session.tool_responses.lock().unwrap()[0].2.clone();
    assert_eq!(
        creative_resp["status"], "done",
        "creative_html screen_act must stay reachable, got {creative_resp:?}"
    );
    handle.cancel(&controller);
}

/// Negative-control falsification proving our Layer 1 oracle catches real regressions loudly:
/// (a) late host speech mid-clue increments `clue_preempted_count() > 0`,
/// (b) stale-round `screen_act` after touch advance is rejected, and
/// (c) reveal-expiry stale tap stamped with reveal revision R arriving after `QUIZ_REVEAL_BEAT`
///     returns `stale_round` without touching Round 2!
#[test]
fn negative_control_falsification_catches_preemption_stale_round_and_reveal_expiry_race() {
    let (dir, controller) = stage_game_controller();
    let prepared = prepare_fb(Kind::Headless, std::path::Path::new(""), 0).unwrap();
    let screen = &prepared.screen;
    let player = Player::headless(48_000);
    let mut ui = CanvasUiState::new(stage_ui_roots(&dir, &controller));

    // (a) Late host `Phase::Speaking` mid-clue -> MUST trip preemption counter!
    let show = controller.invoke_sync(
        CallerPrincipal::TouchUi,
        "canvas.show",
        json!({ "pack_id": BUILTIN_GUESS_SOUND_ID, "lang": "en" }),
    );
    assert!(show.ok);
    let mut clue_active = false;
    for _ in 0..300 {
        ui.poll(
            &controller,
            screen,
            &player,
            false,
            true,
            crate::core::Phase::Home,
            Instant::now(),
        );
        if ui.game_audio_stats().0 >= 1 && controller.game_audio_active() {
            clue_active = true;
            break;
        }
        let _ = player.render_frames(48, 1);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(clue_active, "test setup requires clue playing on mixer");
    ui.poll(
        &controller,
        screen,
        &player,
        false,
        true,
        crate::core::Phase::Speaking,
        Instant::now() + Duration::from_millis(10),
    );
    assert!(ui.clue_preempted_count() >= 1);

    // (b) Stale-round `screen_act` after touch advance must be rejected (zero bleed onto Round 2).
    let svc = &controller.runtime().ctx.canvas;
    let frame = svc.open_builtin_or_pack(BUILTIN_GUESS_SOUND_ID, "en", None).unwrap();
    svc.set_render_state(frame.session_id, frame.round_id, "native");
    let session = game_voice_session();
    controller.inject_qa_voice(session.clone());
    let (core_tx, _core_rx) = std::sync::mpsc::channel();
    let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
    let handle = controller
        .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
        .unwrap();
    session.push_ok(VoiceEvent::InputSpeechStarted);
    session.push_ok(VoiceEvent::InputTranscript("Hey Quack, the ".into()));
    assert!(wait_for(GAME_DEADLINE, || {
        handle.saw_input_transcript.load(Ordering::Acquire)
    }));
    svc.game_event(frame.session_id, frame.round_id, "next_round", json!({}))
        .unwrap();
    let r2 = svc.snapshot();
    svc.set_render_state(r2.session_id, r2.round_id, "native");
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
        "Hey Quack, the funny furry one!".into(),
    )));
    session.push_ok(VoiceEvent::ToolCall {
        call_id: "stale-act".into(),
        name: "screen_act".into(),
        arguments: json!({ "id": "e1" }),
    });
    assert!(wait_for(GAME_DEADLINE, || {
        session.tool_response_count.load(Ordering::Acquire) == 1
    }));
    assert_eq!(
        session.tool_responses.lock().unwrap()[0].2["error"],
        "choice_unclear"
    );
    assert_eq!(svc.snapshot().round_id, r2.round_id);
    handle.cancel(&controller);

    // (c) P1-1 reveal-expiry stale-tap boundary: Round 1 enters reveal revision R; after 1.15 s
    //     (BEFORE UI wakeup ticks), a stale tap stamped R arrives -> MUST commit Round 2 cleanly
    //     and return `stale_round` without touching Round 2's score or missed_choices!
    let frame = svc.open_builtin_or_pack(BUILTIN_GUESS_SOUND_ID, "en", None).unwrap();
    svc.set_render_state(frame.session_id, frame.round_id, "native");
    let (correct_id, _, _) = current_quiz_correct_and_wrong(&controller);
    let ok = controller.invoke_sync(
        CallerPrincipal::TouchUi,
        "canvas.interact",
        json!({
            "command": "select_answer",
            "session_id": frame.session_id,
            "round_id": frame.round_id,
            "args": { "id": correct_id }
        }),
    );
    assert!(ok.ok && ok.output["status"] == "correct");
    let reveal_rev = svc.snapshot();
    assert!(reveal_rev.revealing.is_some());
    std::thread::sleep(QUIZ_REVEAL_BEAT + Duration::from_millis(30));
    let stale_tap = controller.invoke_sync(
        CallerPrincipal::TouchUi,
        "canvas.interact",
        json!({
            "command": "select_answer",
            "session_id": reveal_rev.session_id,
            "round_id": reveal_rev.round_id,
            "args": { "index": 0 }
        }),
    );
    assert!(stale_tap.ok);
    assert_eq!(
        stale_tap.output["status"], "stale_round",
        "stale tap arriving after reveal expiry must be rejected as stale_round, got {:?}",
        stale_tap.output
    );
    let after = svc.snapshot();
    assert_eq!(after.round_index, 1, "Round 2 must still advance cleanly");
    assert_eq!(after.score, 1, "stale tap must NOT increment Round 2 score");
    assert!(after.missed_choices.is_empty(), "stale tap must NOT mark a wrong choice on Round 2");
}
