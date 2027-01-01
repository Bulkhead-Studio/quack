// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

// Headless 0 dB household replay QA for transcribed sessions (`requires_transcript = true`,
// `absorbs_subturn = true`) covering real `sounds.play` -> spoken lead-in -> Sound Pack WAV
// playback & drain -> post-sound VAD-only loops, EN/HE/RU one-word follow-ups, wake barge-in,
// and adjacent double-talk.

use quack_agent::voice::room::Admission;

use super::*;

#[path = "household_replay_evening.rs"]
mod evening;
use evening::{
    configure_household_locale, drain_non_empty_captions, household_session, wait_until,
};

const DEADLINE: Duration = Duration::from_secs(4);
const MIXER_CHUNK_FRAMES: usize = 960;

#[test]
fn home_retries_toggle_each_light_once_and_a_new_request_can_toggle_again() {
    use quack_agent::state::{HomeAdapter, MockHomeAdapter};

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = crate::config::Config::default();
    cfg.paths.state_dir = dir.path().display().to_string();
    let home = Arc::new(MockHomeAdapter::sample_household());
    let mut runtime = quack_agent::QuackRuntimeConfig::new(dir.path().join("runtime"));
    runtime.home_adapter = Some(home.clone());
    runtime
        .safety
        .allowed_ha_entities
        .extend(["light.kitchen".into(), "light.living_room".into()]);
    let controller = QuackApplianceController::from_config_with_override(&cfg, Some(runtime)).unwrap();
    configure_household_locale(&controller);
    for (ask, kitchen, living) in [
        ("Toggle both lights.", "off", "on"),
        ("תחליף את המצב של שתי המנורות.", "on", "off"),
        ("Переключи обе лампы.", "off", "on"),
    ] {
        let session = household_session(false);
        controller.inject_qa_voice(session.clone());
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let handle = controller
            .start_live_voice_turn(Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(ask.into())));
        for (i, id) in ["light.kitchen", "light.living_room", "light.kitchen"]
            .iter()
            .enumerate()
        {
            session.push_ok(VoiceEvent::ToolCall {
                call_id: format!("switch-{i}"),
                name: "home_control".into(),
                arguments: json!({"action":"set", "entity_id":id, "command":if i==2 {"TOGGLE"} else {"toggle"}}),
            });
            assert!(wait_until(DEADLINE, || session
                .tool_response_count
                .load(Ordering::Acquire)
                == i + 1));
        }
        assert_eq!(home.get_entity("light.kitchen").unwrap().state, kitchen, "{ask}");
        assert_eq!(home.get_entity("light.living_room").unwrap().state, living);
        let replies = session.tool_responses.lock().unwrap();
        assert_eq!(replies[0].2["status"], "applied");
        assert_eq!(replies[1].2["status"], "applied");
        assert_eq!(replies[2].2["status"], "already_applied");
        drop(replies);
        let request = controller.runtime().ctx.sessions.current_turn_id();
        session.push_ok(VoiceEvent::TurnComplete);
        assert!(wait_until(DEADLINE, || {
            controller
                .runtime()
                .ctx
                .traces
                .recent(1)
                .first()
                .is_some_and(|trace| trace.turn_id == request && trace.status == "ok")
        }));
        let trace = &controller.runtime().ctx.traces.recent(1)[0];
        assert!(trace.home_retry_blocked);
        assert_eq!(trace.tools.len(), 2);
        assert!(!serde_json::to_string(trace).unwrap().contains("light."));
        handle.cancel(&controller);
    }
}

#[test]
fn pending_home_change_is_neither_consent_nor_success() {
    let (_dir, controller) = duck_sound_controller();
    let args = json!({"entity_id":"light.kitchen", "action":"toggle"});
    let mut guard = TurnToolLoopGuard::default();
    assert!(guard.check_and_record("home.set", &args).is_none());
    assert_eq!(guard.check_and_record("home.set", &args).unwrap()["ok"], false);
    let correction = json!({"entity_id":"light.kitchen", "action":"off"});
    assert!(guard.check_and_record("home.set", &correction).is_none());
    let scene = json!({"scene_id":"scene.movie_night"});
    assert!(guard.check_and_record("home.scene", &scene).is_none());
    assert_eq!(guard.check_and_record("home.scene", &scene).unwrap()["ok"], false);
    for (status, label) in [
        ("confirmation_required", "Confirm"),
        ("pending_confirmation", "Waiting for device"),
    ] {
        let res = ToolInvocationResult {
            tool: "home.set".into(),
            ok: true,
            duration_ms: 1,
            output: json!({"status":status}),
        };
        let (text, applied, undo) = build_committed_tool_pill(&res, &args, None, &[], controller.runtime());
        assert!(text.ends_with(label), "{text}");
        assert!(!applied && undo.is_none());
    }
}

#[tokio::test]
async fn music_ack_requires_a_started_dispatch_even_when_the_lookup_succeeded() {
    use crate::duplex::{ToolTurnOutcome, TurnClosurePolicy, VoiceAckMode};

    let dir = tempfile::tempdir().unwrap();
    let mut config = quack_agent::QuackRuntimeConfig::new(dir.path());
    config.allow_media_fixtures = true;
    let rt = QuackRuntime::new(config).unwrap();
    for (provider, query, started) in [
        ("apple_music", "Get Lucky by Daft Punk", false),
        ("youtube_music", "Cozy Kitchen Jazz & Rain", true),
    ] {
        let args = json!({"provider": provider, "query": query});
        let res = rt
            .invoke(CallerPrincipal::FamilyVoice, "music.play", args.clone())
            .await;
        assert!(res.ok, "{:?}", res.output);
        assert_eq!(res.output["dispatch"]["started"], started);
        let trace = rt.voice_tool_trace(&res, 10);
        let outcome = ToolTurnOutcome::from_invocation(&res.tool, &args, res.ok, &res.output, false);
        let outcomes = &[outcome];
        let (pill, ok, _) = build_committed_tool_pill(&res, &args, None, &[], &rt);
        let ack = crate::duplex::classify_voice_ack_for_media("", outcomes, &[], true);
        let close = crate::duplex::classify_turn_closure(outcomes);
        assert_eq!(
            (trace.status.as_deref(), ack, close, pill.as_str(), ok),
            if started {
                (
                    Some("ok"),
                    VoiceAckMode::Silent,
                    TurnClosurePolicy::CloseMicPreserveSession,
                    "Music · Playing",
                    true,
                )
            } else {
                (
                    Some("not_started"),
                    VoiceAckMode::Spoken,
                    TurnClosurePolicy::KeepBoundedFollowUp,
                    "Music · Use AirPlay",
                    false,
                )
            }
        );
    }
}

#[test]
fn music_candidate_pick_after_miss_stays_silent_and_preserves_resume_token() {
    use quack_agent::music::{
        AccountLinkChallenge, AccountLinkPoll, DiscoveryAdvertisement, MusicAccount,
        MusicAccountStore, MusicCapabilities, MusicError, MusicProvider, MusicProviderKind,
        MusicService, MusicTrack, MusicTransportAction, PlaybackDispatch,
    };

    struct ClassicalStubProvider {
        tracks: Vec<MusicTrack>,
        search_queries: Arc<Mutex<Vec<String>>>,
        played_ids: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl MusicProvider for ClassicalStubProvider {
        fn id(&self) -> &str {
            "youtube_music"
        }
        fn kind(&self) -> MusicProviderKind {
            MusicProviderKind::YouTubeMusic
        }
        fn display_name(&self) -> &str {
            "YouTube Music"
        }
        fn priority(&self) -> u8 {
            10
        }
        fn capabilities(&self) -> MusicCapabilities {
            MusicCapabilities::default()
        }
        fn discovery_info(&self) -> DiscoveryAdvertisement {
            DiscoveryAdvertisement {
                protocol: "test".into(),
                service_type: "test".into(),
                port: None,
                active: false,
                same_wifi_hint: String::new(),
            }
        }
        fn has_usable_backend(&self, _account: Option<&MusicAccount>) -> bool {
            true
        }
        async fn search(
            &self,
            query: &str,
            _limit: usize,
            _account: Option<&MusicAccount>,
        ) -> Result<Vec<MusicTrack>, MusicError> {
            self.search_queries.lock().unwrap().push(query.to_owned());
            Ok(self.tracks.clone())
        }
        async fn play(
            &self,
            track: &MusicTrack,
            _account: Option<&MusicAccount>,
        ) -> Result<PlaybackDispatch, MusicError> {
            self.played_ids.lock().unwrap().push(track.track_id.clone());
            Ok(PlaybackDispatch {
                started: true,
                mode: "native_audio_fixture".into(),
                message: format!("Playing {}", track.title),
                handoff_url: Some(track.play_uri.clone()),
            })
        }
        async fn control(
            &self,
            _action: MusicTransportAction,
            _account: Option<&MusicAccount>,
        ) -> Result<(), MusicError> {
            Ok(())
        }
        async fn start_account_link(
            &self,
            _label: Option<&str>,
            _lan_callback_url: Option<&str>,
        ) -> Result<AccountLinkChallenge, MusicError> {
            Err(MusicError::Unavailable("unused".into()))
        }
        async fn poll_account_link(
            &self,
            _challenge_id: &str,
        ) -> Result<AccountLinkPoll, MusicError> {
            Err(MusicError::Unavailable("unused".into()))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let track = MusicTrack {
        track_id: "qkSym500001".into(),
        provider_id: "youtube_music".into(),
        provider_kind: MusicProviderKind::YouTubeMusic,
        title: "Symphony No. 5 in C Minor, Op. 67: I. Allegro con brio".into(),
        artist: "Ludwig van Beethoven, Philharmonic Orchestra".into(),
        channel_id: None,
        album: Some("Beethoven: Symphonies Nos. 5 & 7".into()),
        duration_ms: Some(438_000),
        cover_url: None,
        play_uri: "https://music.youtube.com/watch?v=qkSym500001".into(),
    };
    let provider = Arc::new(ClassicalStubProvider {
        tracks: vec![track],
        search_queries: Arc::new(Mutex::new(Vec::new())),
        played_ids: Arc::new(Mutex::new(Vec::new())),
    });
    let music = Arc::new(MusicService::with_providers(
        vec![provider.clone() as Arc<dyn MusicProvider>],
        Arc::new(MusicAccountStore::open(&dir.path().join("music")).unwrap()),
        Some("youtube_music".into()),
        None,
    ));

    let mut cfg = crate::config::Config::default();
    cfg.paths.state_dir = dir.path().display().to_string();
    let mut runtime = quack_agent::QuackRuntimeConfig::new(dir.path().join("runtime"));
    runtime.allow_media_fixtures = true;
    runtime.music_service = Some(music);
    let controller =
        QuackApplianceController::from_config_with_override(&cfg, Some(runtime)).unwrap();
    configure_household_locale(&controller);
    controller.set_qa_close_on_terminal_turn(true);
    controller
        .runtime()
        .ctx
        .sessions
        .set_resume_token("warm-music-offer");

    let player = Player::headless(48_000);
    let (core_tx, core_rx) = std::sync::mpsc::channel();
    let (ui_tx, ui_rx) = std::sync::mpsc::channel();
    let session = household_session(false);
    controller.inject_qa_voice(session.clone());
    let handle = controller
        .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
        .unwrap();

    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
        "Play Beethoven 5th Symphony".into(),
    )));
    // Wait for speculative music prefetch to settle before invoking the tool so search
    // counts during the candidate pick are deterministic.
    assert!(wait_until(DEADLINE, || {
        !provider.search_queries.lock().unwrap().is_empty()
    }));

    session.push_ok(VoiceEvent::ToolCall {
        call_id: "music-miss-1".into(),
        name: "music".into(),
        arguments: json!({ "action": "play", "query": "Beethoven 5th Symphony" }),
    });
    assert!(wait_until(DEADLINE, || {
        session.tool_response_count.load(Ordering::Acquire) == 1
    }));

    let candidate_id = {
        let replies = session.tool_responses.lock().unwrap();
        assert_eq!(replies[0].0, "music-miss-1");
        let first = &replies[0].2;
        assert_eq!(first["code"], "no_confident_match", "first={first}");
        assert_eq!(first["retryable"], true, "first={first}");
        assert_eq!(first["candidates"][0]["id"], "qkSym500001", "first={first}");
        assert_eq!(
            first["candidates"][0]["title"],
            "Symphony No. 5 in C Minor, Op. 67: I. Allegro con brio"
        );
        first["candidates"][0]["id"]
            .as_str()
            .expect("offered candidate id")
            .to_owned()
    };
    let (pill_after_miss, _, _) = controller.voice_tool_pill_snapshot();
    assert!(
        !pill_after_miss.contains("Failed"),
        "offered candidates must keep pending pill instead of Failed: {pill_after_miss:?}"
    );
    assert!(
        provider.played_ids.lock().unwrap().is_empty(),
        "strict miss must not start playback before candidate pick"
    );
    let searches_after_miss = provider.search_queries.lock().unwrap().len();

    // Model selects the offered candidate id in the same turn.
    session.push_ok(VoiceEvent::ToolCall {
        call_id: "music-pick-1".into(),
        name: "music".into(),
        arguments: json!({ "action": "play", "query": candidate_id }),
    });
    assert!(wait_until(DEADLINE, || {
        session.tool_response_count.load(Ordering::Acquire) == 2
    }));

    {
        let replies = session.tool_responses.lock().unwrap();
        assert_eq!(replies[1].0, "music-pick-1");
        let second = &replies[1].2;
        assert_eq!(second["quiet_ack"], true, "second={second}");
        assert_eq!(second["dispatch"]["started"], true, "second={second}");
        assert_eq!(
            second["track"]["track_id"], "qkSym500001",
            "second={second}"
        );
    }
    assert_eq!(
        provider.search_queries.lock().unwrap().len(),
        searches_after_miss,
        "candidate pick must play directly from the offer slot with zero extra searches"
    );
    assert!(
        !provider
            .search_queries
            .lock()
            .unwrap()
            .iter()
            .any(|q| q == "qkSym500001"),
        "candidate id must never be re-searched"
    );
    assert_eq!(
        provider.played_ids.lock().unwrap().as_slice(),
        &["qkSym500001".to_string()]
    );
    let now_playing = controller.runtime().ctx.music.now_playing();
    assert!(now_playing.playing, "picked candidate must be playing");
    assert_eq!(now_playing.track_id.as_deref(), Some("qkSym500001"));
    assert_eq!(controller.voice_tool_pill_snapshot().0, "Music · Playing");

    // Trailing confirmation chatter must be suppressed while closing the mic and preserving
    // the warm resume token.
    session.push_ok(VoiceEvent::OutputTranscript(
        "Starting Beethoven's Fifth Symphony.".into(),
    ));
    session.push_ok(VoiceEvent::AudioPcm24k(vec![42u8; 4_800]));
    session.push_ok(VoiceEvent::TurnComplete);

    let mut saw_done = false;
    let mut saw_speaking = false;
    let mut saw_resume = false;
    assert!(
        wait_until(DEADLINE, || {
            for ev in core_rx.try_iter() {
                match ev {
                    CoreEvent::QuackVoiceSpeaking => saw_speaking = true,
                    CoreEvent::QuackVoiceResumeListening => saw_resume = true,
                    CoreEvent::QuackVoiceDone { ok: true, .. } => saw_done = true,
                    _ => {}
                }
            }
            assert!(
                player
                    .render_frames(MIXER_CHUNK_FRAMES, 2)
                    .iter()
                    .all(|&sample| sample == 0),
                "candidate pick silent ack must emit zero audio samples"
            );
            saw_done && session.is_closed()
        }),
        "candidate pick turn must close cleanly via CloseMicPreserveSession"
    );
    assert!(!saw_speaking, "candidate pick must stay silent");
    assert!(
        !saw_resume,
        "CloseMicPreserveSession must close mic instead of reopening follow-up listening"
    );
    assert!(
        drain_non_empty_captions(&ui_rx).is_empty(),
        "candidate pick must not render spoken error or chatter captions"
    );
    assert_eq!(
        controller.runtime().ctx.sessions.resume_token().as_deref(),
        Some("warm-music-offer"),
        "candidate pick silent close must preserve resume token"
    );
    assert_eq!(
        handle.completed_confirmed_turns(),
        1,
        "candidate pick recovery must record exactly one confirmed turn"
    );
    let traces = controller.runtime().ctx.traces.recent(2);
    assert_eq!(traces.len(), 1);
    assert_eq!(traces[0].status, "ok");
    assert_eq!(traces[0].tools.len(), 2);
    assert_eq!(traces[0].tools[0].tool, "music.play");
    assert!(!traces[0].tools[0].ok);
    assert_eq!(
        traces[0].tools[0].status.as_deref(),
        Some("no_confident_match")
    );
    assert_eq!(traces[0].tools[1].tool, "music.play");
    assert!(traces[0].tools[1].ok);
    assert_eq!(traces[0].tools[1].status.as_deref(), Some("ok"));
}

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
fn corrected_timer_retries_preserve_the_countdown_until_a_fresh_request() {
    for (request, label, retry) in [
        (
            "Set a timer for five minutes, actually four minutes.",
            "Red Pasta",
            " red   PASTA ",
        ),
        (
            "שים טיימר לחמש דקות, לא, בעצם ארבע דקות.",
            "אורז לבן",
            "אורז\u{2002}לבן",
        ),
        (
            "Поставь таймер на пять минут, нет, лучше на четыре минуты.",
            "Зелёный чай",
            "ЗЕЛЁНЫЙ\tчай",
        ),
    ] {
        let (_dir, controller) = duck_sound_controller();
        configure_household_locale(&controller);
        let timers = &controller.runtime().ctx.timers;
        for turn in 1..=2 {
            let (core_tx, _core_rx) = std::sync::mpsc::channel();
            let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
            let session = household_session(false);
            controller.inject_qa_voice(session.clone());
            let handle = controller
                .start_live_voice_turn(Player::headless(48_000), core_tx, ui_tx, None)
                .unwrap();
            session.push_ok(VoiceEvent::InputTranscriptComplete(Some(request.into())));
            let propose = |attempt: usize, seconds: u64, name: &str| {
                session.push_ok(VoiceEvent::ToolCall {
                    call_id: format!("set-{turn}-{attempt}"),
                    name: "timer".into(),
                    arguments: json!({"action":"set","duration_secs":seconds,"label":name}),
                });
                assert!(wait_until(DEADLINE, || session
                    .tool_response_count
                    .load(Ordering::Acquire)
                    == attempt));
            };
            propose(1, 300, label);
            let before = timers.list();
            assert_eq!(before.len(), turn, "{request}");
            for timer in &before {
                assert_eq!(timer.duration_secs, 240);
                assert_eq!(timer.label, label);
            }

            propose(2, 240, retry);
            assert_eq!(json!(timers.list()), json!(before), "{request}");
            let replies = session.tool_responses.lock().unwrap();
            assert_eq!(replies[1].2["deduplicated"], true);
            assert_eq!(replies[1].2["status"], "already_applied");
            drop(replies);
            handle.cancel(&controller);
        }
        let both = timers.list();
        assert_ne!(both[0].id, both[1].id);
    }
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
    let languages = [
        (
            "Tell a story",
            "Once",
            "What time is it?",
            "Noon.",
            TranscriptClass::En,
        ),
        ("ספר סיפור", "פעם", "מה השעה?", "צהריים.", TranscriptClass::He),
        (
            "Расскажи сказку",
            "Однажды",
            "Который час?",
            "Полдень.",
            TranscriptClass::Ru,
        ),
    ];
    for (story, start, ..) in languages {
        for (_, _, question, reply, script) in languages {
            for first_chunk_late in [false, true] {
                interrupt_then_ask(story, start, question, reply, script, first_chunk_late);
            }
        }
    }
}

fn interrupt_then_ask(
    story: &str,
    start: &str,
    question: &str,
    reply: &str,
    script: TranscriptClass,
    first_chunk_late: bool,
) {
    let (_dir, controller) = duck_sound_controller();
    configure_household_locale(&controller);
    let (core_tx, _core_rx) = std::sync::mpsc::channel();
    let (ui_tx, ui_rx) = std::sync::mpsc::channel();
    let session = household_session(true);
    controller.inject_qa_voice(session.clone());
    let player = Player::headless(48_000);
    let handle = controller
        .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
        .unwrap();
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(story.into())));
    session.push_ok(VoiceEvent::OutputTranscript(start.into()));
    assert!(wait_until(DEADLINE, || !drain_non_empty_captions(&ui_rx).is_empty()));
    // A caption can arrive before the mixer has received any audio.
    // Put the first packet explicitly on each side of the interruption.
    let first_chunk = || VoiceEvent::AudioPcm24k(vec![11; 4800]);
    if !first_chunk_late {
        session.push_ok(first_chunk());
        assert!(wait_until(DEADLINE, || player
            .render_frames(MIXER_CHUNK_FRAMES, 2)
            .iter()
            .any(|s| s.unsigned_abs() > 500)));
    }
    handle.local_barge_in(&controller);
    assert!(wait_until(DEADLINE, || session
        .interrupt_calls
        .load(Ordering::Acquire)
        == 1));
    session.register_batch(&["old"]);
    if first_chunk_late {
        session.push_ok(first_chunk());
    }
    session.push_ok(VoiceEvent::OutputTranscript("Stale tail.".into()));
    session.push_ok(VoiceEvent::AudioPcm24k(vec![7; 4800]));
    session.push_ok(VoiceEvent::ToolCall {
        call_id: "old".into(),
        name: "timer".into(),
        arguments: json!({"action":"set","duration_secs":180}),
    });
    session.push_ok(VoiceEvent::Interrupted);
    session.push_ok(VoiceEvent::InputSpeechEnded);
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(question.into())));
    session.push_ok(VoiceEvent::OutputTranscript(reply.into()));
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
    let [followup, interrupted] = traces.as_slice() else {
        panic!("expected two turns")
    };
    assert_eq!(interrupted.first_audio_ms.is_some(), !first_chunk_late);
    assert_eq!(
        followup.suppressed_audio_chunks,
        1 + u32::from(first_chunk_late)
    );
    assert!(followup.tools.is_empty() && interrupted.tools.is_empty());
    assert_eq!(followup.input_transcript_class, Some(script));
    assert_eq!(followup.output_transcript_class, Some(script));
    assert!(followup.first_audio_ms.is_some(), "{story} -> {question}");
    assert!(controller.runtime().ctx.timers.list().is_empty());
    assert!(session.pending_batch_ids.lock().unwrap().is_empty());
    let rendered = drain_non_empty_captions(&ui_rx);
    assert!(rendered.iter().all(|text| !text.contains("Stale")));
    assert!(
        rendered.iter().any(|text| text.contains(reply)),
        "{story} -> {question}"
    );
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
            name: "screen_act".into(),
            arguments: json!({ "id": "e1" }),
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
        name: "screen_act".into(),
        arguments: json!({ "id": "e3" }),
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
        name: "screen_act".into(),
        arguments: json!({ "id": "next_round" }),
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

#[test]
fn game_spoken_choice_commits_during_draining_followup_reply_in_en_he_ru() {
    for (lang, question, reply, answer, onward) in [
        (
            "en",
            "What time is it?",
            "It is noon.",
            "Explore the meadow.",
            "continue",
        ),
        ("he", "מה השעה?", "השעה שתים עשרה.", "תשובה שנייה", "המשך"),
        (
            "ru",
            "Который час?",
            "Сейчас полдень.",
            "второй вариант",
            "дальше",
        ),
    ] {
        for drain_first in [true, false] {
            let (_dir, controller) = duck_sound_controller();
            configure_household_locale(&controller);
            let svc = &controller.runtime().ctx.canvas;
            let first = svc
                .open_builtin_or_pack("builtin-duck-story", lang, None)
                .unwrap();
            svc.set_render_state(first.session_id, first.round_id, "native");
            assert_eq!(first.round_index, 0);
            let (core_tx, core_rx) = std::sync::mpsc::channel();
            let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
            let session = household_session(true);
            controller.inject_qa_voice(session.clone());
            let player = Player::headless(48_000);
            let handle = controller
                .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
                .unwrap();

            // Turn 1: a follow-on question while the game is visible.
            session.push_ok(VoiceEvent::InputTranscriptComplete(Some(question.into())));
            session.push_ok(VoiceEvent::OutputTranscript(reply.into()));
            session.push_ok(VoiceEvent::AudioPcm24k(vec![42; 24_000]));
            session.push_ok(VoiceEvent::TurnComplete);
            assert!(wait_until(DEADLINE, || {
                controller.runtime().ctx.traces.recent(1).len() == 1
            }));
            if drain_first {
                assert!(
                    wait_until(DEADLINE, || {
                        let _ = player.render_frames(MIXER_CHUNK_FRAMES, 2);
                        core_rx
                            .try_iter()
                            .any(|e| matches!(e, CoreEvent::QuackVoiceResumeListening))
                    }),
                    "{lang}: follow-on reply did not finish draining"
                );
            } else {
                // Render one non-zero block so Turn 1 playback is actively draining on the mixer.
                assert!(
                    wait_until(DEADLINE, || {
                        player
                            .render_frames(MIXER_CHUNK_FRAMES, 2)
                            .iter()
                            .any(|&s| s != 0)
                    }),
                    "{lang}: follow-on reply never started on headless mixer"
                );
                assert!(
                    !core_rx
                        .try_iter()
                        .any(|e| matches!(e, CoreEvent::QuackVoiceResumeListening)),
                    "{lang}: Turn 1 unexpectedly finished draining early"
                );
            }

            // Turn 2: speak a valid choice while the model speculatively guesses the wrong branch.
            session.push_ok(VoiceEvent::InputSpeechStarted);
            session.push_ok(VoiceEvent::InputSpeechEnded);
            session.push_ok(VoiceEvent::ToolCall {
                call_id: "wrong-guess".into(),
                name: "screen_act".into(),
                arguments: json!({ "id": "e1" }),
            });
            session.push_ok(VoiceEvent::InputTranscriptComplete(Some(answer.into())));
            assert!(
                wait_until(Duration::from_secs(2), || {
                    svc.snapshot().round_index == 2 && controller.runtime().ctx.traces.recent(2).len() == 2
                }),
                "{lang} (drain_first={drain_first}): spoken choice did not advance visible game \
                 (round_index={}, score={}, tool_responses={:?})",
                svc.snapshot().round_index,
                svc.snapshot().score,
                session.tool_responses.lock().unwrap(),
            );
            let middle = svc.snapshot();
            assert_eq!(middle.round_id, first.round_id + 1);
            assert_eq!(middle.score, 1);
            assert_eq!(
                session.tool_response_count.load(Ordering::Acquire),
                0,
                "{lang} (drain_first={drain_first}): speculative move must be discarded, not answered"
            );
            assert_eq!(session.interrupt_calls.load(Ordering::Acquire), 1);
            assert!(
                wait_until(DEADLINE, || {
                    let _ = player.render_frames(MIXER_CHUNK_FRAMES, 2);
                    core_rx
                        .try_iter()
                        .any(|e| matches!(e, CoreEvent::QuackVoiceResumeListening))
                }),
                "{lang} (drain_first={drain_first}): controller did not resume listening"
            );

            // The server can acknowledge the local interrupt before the new
            // input or after its final. Neither order may erase the new reply.
            if drain_first {
                session.push_ok(VoiceEvent::Interrupted);
            }
            session.push_ok(VoiceEvent::InputSpeechStarted);
            session.push_ok(VoiceEvent::InputSpeechEnded);
            session.push_ok(VoiceEvent::InputTranscriptComplete(Some(question.into())));
            if !drain_first {
                session.push_ok(VoiceEvent::Interrupted);
            }
            session.push_ok(VoiceEvent::OutputTranscript(reply.into()));
            session.push_ok(VoiceEvent::AudioPcm24k(vec![21; 4_800]));
            session.push_ok(VoiceEvent::TurnComplete);
            assert!(wait_until(DEADLINE, || {
                let _ = player.render_frames(MIXER_CHUNK_FRAMES, 2);
                core_rx
                    .try_iter()
                    .any(|e| matches!(e, CoreEvent::QuackVoiceResumeListening))
            }));
            let traces = controller.runtime().ctx.traces.recent(4);
            assert_eq!(traces.len(), 3);
            assert!(traces[0].first_audio_ms.is_some());
            assert!(!session.is_closed());
            // A further move still works on the newly rendered scene.
            svc.set_render_state(middle.session_id, middle.round_id, "native");
            session.push_ok(VoiceEvent::InputTranscriptComplete(Some(onward.into())));
            assert!(wait_until(DEADLINE, || svc.snapshot().round_index == 3));
            assert_eq!(svc.snapshot().round_id, middle.round_id + 1);
            handle.cancel(&controller);
        }
    }
}

#[test]
fn draining_question_interrupt_keeps_answer_invitation_without_admitting_asides() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Timing {
        Drained,
        Local,
        Server,
        SwitchLanguage,
        AnsweredThenInterrupted,
        Statement,
        MidStatement,
    }
    use Timing::*;
    let cases = [
        (
            "Check the hall",
            "Are we ready to go?",
            "The hall looks tidy.",
            "I put the bags upstairs.",
            "Thanks, got it.",
            "They brought the bags upstairs.",
            TranscriptClass::En,
        ),
        (
            "בדוק את השולחן",
            "הכול מוכן לארוחה?",
            "המטבח נראה מסודר.",
            "אני סידרתי את השולחן.",
            "מעולה, תודה.",
            "כבר שמתי את הקניות בארון.",
            TranscriptClass::He,
        ),
        (
            "Проверь комнату",
            "Всё готово перед сном?",
            "На кухне уже чисто.",
            "Я закрыл окно в спальне.",
            "Отлично, спасибо.",
            "Он закрыл окно в спальне.",
            TranscriptClass::Ru,
        ),
    ];
    for (i, &(prompt, question, statement, _, _, aside, _)) in cases.iter().enumerate() {
        for timing in [
            Drained,
            Local,
            Server,
            SwitchLanguage,
            Statement,
            MidStatement,
            AnsweredThenInterrupted,
        ] {
            let (_, _, _, answer, reply, _, script) = cases[if timing == SwitchLanguage {
                (i + 1) % cases.len()
            } else {
                i
            }];
            let (_dir, controller) = duck_sound_controller();
            configure_household_locale(&controller);
            let player = Player::headless(48_000);
            let (core_tx, core_rx) = std::sync::mpsc::channel();
            let (ui_tx, ui_rx) = std::sync::mpsc::channel();
            let session = household_session(true);
            controller.inject_qa_voice(session.clone());
            let handle = controller
                .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
                .unwrap();
            let traces = || controller.runtime().ctx.traces.recent(5);
            let drain = || {
                wait_until(DEADLINE, || {
                    let _ = player.render_frames(MIXER_CHUNK_FRAMES, 2);
                    core_rx
                        .try_iter()
                        .any(|e| matches!(e, CoreEvent::QuackVoiceResumeListening))
                })
            };
            let exchange = |words: &str, spoken: &str, complete: bool| {
                session.push_ok(VoiceEvent::InputSpeechEnded);
                session.push_ok(VoiceEvent::InputTranscriptComplete(Some(words.into())));
                if words == aside {
                    session.push_ok(VoiceEvent::ToolCall {
                        call_id: "wrong-turn".into(),
                        name: "timer".into(),
                        arguments: json!({"action":"set","duration_secs":180}),
                    });
                }
                session.push_ok(VoiceEvent::OutputTranscript(spoken.into()));
                session.push_ok(VoiceEvent::AudioPcm24k(vec![11; 4_800]));
                if complete {
                    session.push_ok(VoiceEvent::TurnComplete);
                }
            };
            exchange(
                prompt,
                if timing == Statement { statement } else { question },
                true,
            );
            assert!(wait_until(DEADLINE, || traces().len() == 1));
            if matches!(timing, Drained | MidStatement) {
                assert!(drain());
            }
            if timing == MidStatement {
                exchange(answer, reply, false);
                assert!(wait_until(DEADLINE, || drain_non_empty_captions(&ui_rx)
                    .iter()
                    .any(|c| c.contains(reply))));
            }
            if timing == AnsweredThenInterrupted {
                session.push_ok(VoiceEvent::InputSpeechStarted);
                session.push_ok(VoiceEvent::InputSpeechEnded);
                session.push_ok(VoiceEvent::InputTranscriptComplete(Some(answer.into())));
            }
            if timing != Drained {
                if !matches!(timing, Server | AnsweredThenInterrupted) {
                    handle.local_barge_in(&controller);
                    assert!(wait_until(DEADLINE, || session
                        .interrupt_calls
                        .load(Ordering::Acquire)
                        == 1
                        && traces().len() == 2));
                }
                session.push_ok(VoiceEvent::Interrupted);
                assert!(wait_until(DEADLINE, || traces().len() == 2));
            }
            let _ = drain_non_empty_captions(&ui_rx);
            if !matches!(timing, Statement | MidStatement | AnsweredThenInterrupted) {
                exchange(answer, reply, true);
                assert!(drain(), "{timing:?} {answer:?} did not resume listening");
                let latest = &traces()[0];
                assert_eq!(latest.status, "ok");
                assert!(latest.first_audio_ms.is_some() && !latest.unrecognized_reply_blocked);
                assert_eq!(latest.input_transcript_class, Some(script));
                assert_eq!(latest.output_transcript_class, Some(script));
                assert!(drain_non_empty_captions(&ui_rx).iter().any(|c| c.contains(reply)));
                if matches!(timing, Drained | SwitchLanguage) {
                    handle.cancel(&controller);
                    continue;
                }
                session.push_ok(VoiceEvent::InputSpeechStarted);
            }
            // A statement, even one that was interrupted, must retire the invitation.
            exchange(aside, "Unwanted side reply.", true);
            assert!(
                wait_until(DEADLINE, || {
                    assert!(
                        player
                            .render_frames(MIXER_CHUNK_FRAMES, 2)
                            .iter()
                            .all(|&v| v == 0)
                    );
                    session.is_closed() && traces()[0].unrecognized_reply_blocked
                }),
                "{timing:?} {aside:?} escaped the room filter"
            );
            let last = &traces()[0];
            assert_eq!(last.room_response_filter, Some(Admission::Aside));
            assert!(controller.runtime().ctx.timers.list().is_empty());
            assert!(last.tools.is_empty());
            assert!(last.first_audio_ms.is_none() && last.suppressed_audio_chunks > 0);
            assert!(
                drain_non_empty_captions(&ui_rx)
                    .iter()
                    .all(|c| !c.contains("Unwanted"))
            );
            handle.cancel(&controller);
        }
    }
}

fn multi_take_sound_controller(with_music: bool) -> (tempfile::TempDir, Arc<QuackApplianceController>) {
    let dir = tempfile::tempdir().unwrap();
    let packs_dir = dir.path().join("packs");
    let write_pack = |id: &str, en: &str, he: &str, ru: &str, takes: &[(&str, i16)]| {
        let pack_dir = packs_dir.join(id);
        std::fs::create_dir_all(&pack_dir).unwrap();
        image::RgbaImage::from_pixel(16, 16, image::Rgba([240, 200, 40, 255]))
            .save(pack_dir.join("visual.png"))
            .unwrap();
        let mut toml = format!(
            "id = \"{id}\"\nsubject = \"{id}\"\ntitle = \"{en}\"\n\
             [titles]\nen = \"{en}\"\nhe = \"{he}\"\nru = \"{ru}\"\n\
             [[images]]\nid = \"{id}-img-1\"\npath = \"visual.png\"\n"
        );
        for (take_id, amp) in takes {
            let wav = format!("{take_id}.wav");
            audio::wav::write_mono(&pack_dir.join(&wav), 24_000, &vec![*amp; 12_000]).unwrap();
            toml.push_str(&format!("[[takes]]\nid = \"{take_id}\"\npath = \"{wav}\"\n"));
        }
        std::fs::write(pack_dir.join("pack.toml"), toml).unwrap();
    };
    write_pack(
        "duck",
        "Duck",
        "ברווז",
        "Утка",
        &[("duck-take-1", 200), ("duck-take-2", 350)],
    );
    write_pack("cat", "Cat", "חתול", "Кошка", &[("cat-take-1", 250)]);
    // Unique polarity distinguishes the cow from the other packs and the voice marker.
    write_pack("cow", "Cow", "פרה", "Корова", &[("cow-take-1", -600)]);

    let mut cfg = crate::config::Config::default();
    cfg.paths.state_dir = dir.path().display().to_string();
    let mut rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
    rt_cfg.packs_dir = Some(packs_dir);
    rt_cfg.allow_media_fixtures = with_music;
    let controller = QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
    (dir, controller)
}

#[cfg(feature = "fbdev")]
#[derive(Clone, Copy, PartialEq)]
pub(super) enum SoundRequest {
    SilentComplete,
    SilentTimeout,
    StopThenCow,
    CowReplacesMusic,
    StopOnly,
}

/// Run the same compound request with two legal plans. A late sound after a bare
/// stop must still be fenced. Only the provider is scripted, the UI driver owns
/// the handoff and the silent mixer tap measures each side independently.
#[cfg(feature = "fbdev")]
pub(super) fn replay_sound_request(request: SoundRequest) {
    use crate::ui::renderer::{Kind, prepare_fb};
    use SoundRequest::*;

    let silent = matches!(request, SilentComplete | SilentTimeout);
    let (_dir, controller) = multi_take_sound_controller(!silent);
    configure_household_locale(&controller);
    let ctx = &controller.runtime().ctx;
    if !silent {
        let song = controller.invoke_sync(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({"provider":"youtube_music", "query":"Cozy Kitchen Jazz & Rain"}),
        );
        assert!(
            song.ok && ctx.music.now_playing().playing,
            "music fixture did not start"
        );
    }
    let player = Player::headless(48_000);
    player.set_silent_tap(true, 48_000 * 4);
    let (core_tx, core_rx) = std::sync::mpsc::channel();
    let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let screen = &prepared.screen;
    let session = household_session(false);
    controller.inject_qa_voice(session.clone());
    let handle = controller
        .start_live_voice_turn(player.clone(), core_tx.clone(), ui_tx, Some("en".into()))
        .unwrap();
    let text = match request {
        SilentComplete | SilentTimeout => "What sound does a cow make?",
        StopThenCow | CowReplacesMusic => "Stop the music and play a cow sound.",
        StopOnly => "Stop the music.",
    };
    session.push_ok(VoiceEvent::InputSpeechStarted);
    session.push_ok(VoiceEvent::InputSpeechEnded);
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(text.into())));
    let call = |id: &str, name: &str, arguments: Value| {
        session.push_ok(VoiceEvent::ToolCall {
            name: name.into(),
            call_id: id.into(),
            arguments,
        });
        assert!(
            wait_until(DEADLINE, || session
                .tool_responses
                .lock()
                .unwrap()
                .iter()
                .any(|(received, _, _)| received == id)),
            "missing {id} response"
        );
    };
    let stopped = || {
        let music = ctx.music.now_playing();
        assert!(!music.playing && !music.paused, "music must stay stopped");
    };
    if matches!(request, StopThenCow | StopOnly) {
        call("stop", "media_stop", json!({}));
        stopped();
    }
    // This exact same queued call is stale for StopOnly and required for StopThenCow.
    call(
        "cow",
        "sounds",
        json!({"action":"play", "subject":"cow", "lang":"en"}),
    );
    stopped();
    if request == StopOnly {
        assert!(
            ctx.sounds.active().is_none(),
            "stale cow was published after stop"
        );
    } else {
        let active = ctx
            .sounds
            .active()
            .expect("requested cow lost after media control");
        assert_eq!(active.pack_id, "cow");
        assert_eq!(active.take_id, "cow-take-1");
        assert!(active.visual_path.ends_with("cow/visual.png"));
        assert!(active.audio_path.ends_with("cow/cow-take-1.wav"));
        assert_eq!(
            session.tool_responses.lock().unwrap().last().unwrap().2["lead_in"],
            "Here's a cow."
        );
        if !silent {
            // Two 100 ms markers model a split provider utterance. Speech content
            // is checked separately against the provider's synthetic dialogue.
            session.push_ok(VoiceEvent::OutputTranscript("Here's a cow.".into()));
            for _ in 0..2 {
                let pcm = (0..2_400)
                    .flat_map(|i| {
                        let sample =
                            (8_000.0 * (std::f32::consts::TAU * i as f32 / 60.0).sin()) as i16;
                        sample.to_le_bytes()
                    })
                    .collect();
                session.push_ok(VoiceEvent::AudioPcm24k(pcm));
            }
        }
    }
    if request != SilentTimeout {
        session.push_ok(VoiceEvent::TurnComplete);
    }
    let mut driver = QuackUiDriver::new(controller.clone(), player.clone(), core_tx);
    driver.sync_now(screen);
    let mut starts = 0;
    assert!(
        wait_until(DEADLINE, || {
            driver.poll(screen, crate::core::Phase::Speaking);
            stopped();
            for event in core_rx.try_iter() {
                if let CoreEvent::QuackSoundStarted(_) = event {
                    starts += 1;
                    assert!(request != StopOnly, "a stale sound survived stop");
                    let frames = player.tap_snapshot().nonzero_frames;
                    assert!(
                        frames >= 48 * 60,
                        "sound released without an announcement ({frames} voice frames)"
                    );
                    let voice = player.tap_samples(0);
                    assert!(
                        voice.iter().any(|&s| s > 2) && voice.iter().any(|&s| s < -2),
                        "Sound Pack PCM cannot stand in for the voice marker"
                    );
                    if !silent {
                        assert!(
                            (48 * 180..=48 * 210).contains(&frames),
                            "intro truncated or repeated ({frames} frames)"
                        );
                    }
                    assert!(screen.get_sounds_fullbleed());
                    assert_eq!(screen.get_sounds_title().as_str(), "Cow");
                    assert!(screen.get_sounds_image().size().width > 0);
                    player.clear_tap();
                }
            }
            assert!(
                player
                    .render_frames(MIXER_CHUNK_FRAMES, 2)
                    .iter()
                    .all(|&s| s == 0)
            );
            let active = ctx.sounds.active();
            let traces = ctx.traces.recent(1);
            if request == StopOnly {
                assert!(active.is_none());
                return !traces.is_empty();
            }
            if silent && active.is_none() && traces.first().is_some_and(|t| t.status != "ok") {
                return true;
            }
            starts > 0 && active.is_some_and(|s| s.audio_stopped) && !traces.is_empty()
        }),
        "no settled sound outcome"
    );
    stopped();
    assert_eq!(controller.voice_sound_boundary.load(Ordering::Acquire), 0);
    if starts > 0 {
        assert_eq!(starts, 1);
        let pack = player.tap_samples(0);
        let cow_frames = pack.iter().filter(|&&s| s < -2).count();
        assert!(
            (48 * 450..=48 * 500).contains(&cow_frames),
            "wrong or truncated cow take ({cow_frames} frames)"
        );
        assert!(
            !pack.iter().any(|&s| s > 2),
            "foreign PCM overlapped the cow take"
        );
        let first = ctx.sounds.active().unwrap();
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("Again".into())));
        call("again", "sounds", json!({"action":"replay"}));
        let replay = ctx.sounds.active().unwrap();
        assert_ne!(replay.presentation_id, first.presentation_id);
        assert_eq!(replay.take_id, first.take_id);
        assert_eq!(
            session.tool_responses.lock().unwrap().last().unwrap().2["status"],
            "replaying"
        );
        stopped();
    } else {
        assert!(silent || request == StopOnly);
    }
    handle.cancel(&controller);
}

#[test]
fn spoken_sound_followups_preserve_same_take_and_switch_different_take_in_en_he_ru() {
    for (lang, ask_duck, repeat_text, diff_duck, diff_cat, diff_one, duck_intro, cat_intro, class) in [
        (
            "en",
            "What does a duck sound like?",
            "Again, please.",
            "The same duck, a different recording.",
            "The same cat, a different recording.",
            "A different one.",
            "Here's a duck.",
            "Here's a cat.",
            TranscriptClass::En,
        ),
        (
            "he",
            "איזה קול עושה ברווז?",
            "עוד פעם בבקשה.",
            "אותו ברווז, אבל הקלטה אחרת.",
            "אותו חתול, אבל הקלטה אחרת.",
            "אחד אחר.",
            "הנה ברווז.",
            "הנה חתול.",
            TranscriptClass::He,
        ),
        (
            "ru",
            "Какой звук издаёт утка?",
            "Ещё раз, пожалуйста.",
            "Та же утка, но другая запись.",
            "Та же кошка, но другая запись.",
            "Другой вариант.",
            "Вот утка.",
            "Вот кошка.",
            TranscriptClass::Ru,
        ),
    ] {
        let (_dir, controller) = multi_take_sound_controller(false);
        configure_household_locale(&controller);
        let player = Player::headless(48_000);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = household_session(false);
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, Some(lang.into()))
            .unwrap();

        let send_turn = |call_id: &str, text: &str, args: Value, expected_responses: usize| {
            session.push_ok(VoiceEvent::InputSpeechStarted);
            session.push_ok(VoiceEvent::InputSpeechEnded);
            session.push_ok(VoiceEvent::InputTranscriptComplete(Some(text.into())));
            session.push_ok(VoiceEvent::ToolCall {
                call_id: call_id.into(),
                name: "sounds".into(),
                arguments: args,
            });
            assert!(
                wait_until(DEADLINE, || {
                    session.tool_response_count.load(Ordering::Acquire) >= expected_responses
                }),
                "{lang}: timed out waiting for tool response #{expected_responses} ({call_id})"
            );
        };
        let finish_intro = |caption: &str| {
            session.push_ok(VoiceEvent::OutputTranscript(caption.into()));
            session.push_ok(VoiceEvent::AudioPcm24k(vec![42u8; 4_800]));
            session.push_ok(VoiceEvent::TurnComplete);
        };

        let sounds = &controller.runtime().ctx.sounds;
        let play = |n, words, args, intro: &str, status: &str| {
            send_turn(&format!("sound-{n}"), words, args, n);
            let active = sounds.active().unwrap();
            {
                let replies = session.tool_responses.lock().unwrap();
                let receipt = &replies[n - 1].2;
                assert_eq!(receipt["status"], status, "{lang} turn {n}");
                assert_eq!(receipt["lead_in"], intro);
            }
            finish_intro(intro);
            drain_leadin_to_sound_boundary(&controller, &player, n, active.presentation_id, lang);
            play_and_drain_sound_pack(&controller, &player, active.presentation_id, lang);
            active
        };
        let duck = json!({"action":"play","subject":"duck","lang":lang});
        let cat = json!({"action":"play","subject":"cat","lang":lang});
        let first = play(1, ask_duck, duck.clone(), duck_intro, "playing");
        // Deliberately propose a fresh play for "again" and an exact replay for "different".
        let repeat = play(2, repeat_text, duck.clone(), duck_intro, "replaying");
        assert_eq!(repeat.take_id, first.take_id);
        assert_eq!(repeat.audio_path, first.audio_path);
        assert_ne!(repeat.presentation_id, first.presentation_id);
        let other = play(
            3,
            diff_duck,
            json!({"action":"replay"}),
            duck_intro,
            "playing_alternate",
        );
        assert_eq!(other.pack_id, "duck");
        assert_ne!(other.take_id, repeat.take_id);
        assert_ne!(other.audio_path, repeat.audio_path);
        let single = play(4, diff_cat, cat.clone(), cat_intro, "playing");
        assert_eq!(single.pack_id, "cat");
        // One take cannot supply an alternate. No new presentation may start.
        send_turn("single", diff_one, cat, 5);
        let current = sounds.active().unwrap();
        assert_eq!(current.presentation_id, single.presentation_id);
        assert!(current.audio_stopped);
        let receipt = session.tool_responses.lock().unwrap()[4].2.clone();
        assert_eq!(receipt["status"], "no_alternate");
        assert_eq!(receipt["reply_lang"], lang);
        assert!(controller.runtime().ctx.jobs.list(None, Some("sounds.create")).jobs.is_empty());
        finish_intro(receipt["ask_parent"].as_str().unwrap());
        assert!(wait_until(DEADLINE, || {
            let _ = player.render_frames(MIXER_CHUNK_FRAMES, 2);
            controller.runtime().ctx.traces.recent(8).len() >= 5
        }));
        assert_eq!(controller.voice_sound_boundary.load(Ordering::Acquire), 0);
        sounds.close();
        assert_eq!(play(6, repeat_text, duck, duck_intro, "playing").pack_id, "duck");
        let traces = controller.runtime().ctx.traces.recent(8);
        assert_eq!(traces.len(), 6);
        assert_eq!(traces[4].tools[0].tool, "sounds.replay");
        assert_eq!(traces[3].tools[0].tool, "sounds.different");
        assert_eq!(traces[1].tools[0].tool, "sounds.different");
        assert_eq!(traces[4].input_transcript_class, Some(class));
        for (i, t) in traces.iter().rev().enumerate() {
            assert_eq!(
                t.sound_followup_corrected,
                matches!(i, 1 | 2 | 4),
                "{lang} turn {}",
                i + 1
            );
        }
        handle.cancel(&controller);
    }
}

#[test]
fn equivalent_alarm_writes_commit_once_per_request_and_distinct_targets_survive() {
    let (_dir, controller) = duck_sound_controller();
    configure_household_locale(&controller);
    let session = household_session(false);
    controller.inject_qa_voice(session.clone());
    let (core, _core_rx) = std::sync::mpsc::channel();
    let (ui, _ui_rx) = std::sync::mpsc::channel();
    let handle = controller
        .start_live_voice_turn(Player::headless(48_000), core, ui, None)
        .unwrap();
    let rt = controller.runtime();
    let runner = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let alarms = || {
        runner
            .block_on(rt.invoke(quack_agent::CallerPrincipal::FamilyVoice, "alarm.list", json!({})))
            .output["alarms"]
            .as_array()
            .unwrap()
            .clone()
    };
    let request = |text: &str, proposals: Vec<Value>| {
        let start = session.tool_response_count.load(Ordering::Acquire);
        let count = start + proposals.len();
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(text.into())));
        for (i, arguments) in proposals.into_iter().enumerate() {
            session.push_ok(VoiceEvent::ToolCall {
                call_id: format!("alarm-{}", start + i),
                name: "timer".into(),
                arguments,
            });
        }
        assert!(wait_until(DEADLINE, || session
            .tool_response_count
            .load(Ordering::Acquire)
            == count));
        let turn = rt.ctx.sessions.current_turn_id();
        session.push_ok(VoiceEvent::TurnComplete);
        assert!(wait_until(DEADLINE, || rt
            .ctx
            .traces
            .recent(1)
            .first()
            .is_some_and(|t| t.turn_id == turn && t.status == "ok")));
    };
    request(
        "Set alarms for school at seven and practice at eight.",
        vec![
            json!({"action":"alarm_set","time":"7:00 am","label":"School"}),
            json!({"action":"alarm_set","time":"07:00","days":"once","label":" school "}),
            json!({"action":"alarm_set","time":"08:00","label":"Practice"}),
        ],
    );
    let before = alarms();
    assert_eq!(before.len(), 2);
    let second = before[1]["id"].clone();
    // Parallel calls may use different references for the same stored alarm.
    request(
        "Переключи оба будильника.",
        vec![
            json!({"action":"alarm_toggle","label":"School"}),
            json!({"action":"alarm_toggle","time":"07:00"}),
            json!({"action":"alarm_toggle","id":second}),
            json!({"action":"alarm_toggle","label":"Practice"}),
        ],
    );
    assert!(alarms().iter().all(|a| a["on"] == false));
    request(
        "שנה שוב את השעון לשבע.",
        vec![json!({"action":"alarm_toggle","id":null,"time":"7:00 AM","label":""})],
    );
    let after = alarms();
    assert_eq!(after.len(), 2);
    assert_eq!(after[0]["on"], true);
    assert_eq!(after[1]["on"], false);
    handle.cancel(&controller);
}

#[test]
fn short_followup_owns_the_mixer_even_when_released_at_turn_complete() {
    // One low 1 s reply, then a distinct louder answer. Advancing the
    // headless mixer in 20 ms blocks tests what really reaches the speaker.
    // A silent follow-up must leave the original reply alone.
    for (caption, ms, tool, blocked) in [
        (None, 0, false, false),
        (Some("Ten thirty."), 100, false, false),
        (None, 40, false, false),
        (None, 100, false, false),
        (None, 40, true, false),
        (Some("Sure."), 100, true, false),
        (Some("functions.clock_now()"), 100, false, false),
        (Some("Ten thirty."), 100, false, true),
        (Some("Ten thirty."), 100, true, true),
    ] {
        let (_dir, controller) = duck_sound_controller();
        configure_household_locale(&controller);
        let player = Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = household_session(false);
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();
        let audio =
            |peak: i16, ms: usize| VoiceEvent::AudioPcm24k(peak.to_le_bytes().repeat(ms * 24));
        let render = || {
            player
                .render_frames(MIXER_CHUNK_FRAMES, 2)
                .iter()
                .map(|s| s.unsigned_abs())
                .max()
                .unwrap_or(0)
        };
        let completed = |n| controller.runtime().ctx.traces.recent(2).len() == n;

        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "Tell me a story.".into(),
        )));
        session.push_ok(VoiceEvent::OutputTranscript(
            "Once upon a time in a pond.".into(),
        ));
        session.push_ok(audio(1_000, 1_000));
        session.push_ok(VoiceEvent::TurnComplete);
        assert!(wait_until(DEADLINE, || completed(1) && render() >= 500));
        while core_rx.try_recv().is_ok() {}

        let clock = || VoiceEvent::ToolCall {
            call_id: "clock".into(),
            name: "clock_now".into(),
            arguments: json!({}),
        };
        if blocked && tool {
            // A legitimate call can arrive with rejected speech between the
            // first words and the final. Only the real result gets to speak.
            session.push_ok(VoiceEvent::InputTranscript("What time".into()));
            session.push_ok(VoiceEvent::ToolSpeechBlocked);
            session.push_ok(audio(12_000, 100));
            session.push_ok(clock());
        } else if blocked {
            session.push_ok(VoiceEvent::ToolSpeechBlocked);
        }
        let request = if ms == 0 { "Okay." } else { "What time is it?" };
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(request.into())));
        if tool {
            if !blocked {
                session.push_ok(clock());
            }
            assert!(wait_until(DEADLINE, || session
                .tool_response_count
                .load(Ordering::Acquire)
                == 1));
        }
        if let Some(text) = caption {
            session.push_ok(VoiceEvent::OutputTranscript(text.into()));
        }
        if ms > 0 {
            session.push_ok(audio(12_000, ms));
        }
        session.push_ok(VoiceEvent::TurnComplete);
        assert!(wait_until(DEADLINE, || completed(2)));
        let (mut old, mut new) = (0, 0);
        assert!(wait_until(DEADLINE, || {
            match render() {
                6_000.. => new += 1,
                400.. => old += 1,
                _ => {}
            }
            core_rx
                .try_iter()
                .any(|e| matches!(e, CoreEvent::QuackVoiceResumeListening))
        }));
        let msg = format!("{ms} ms, {caption:?}, tool={tool}, old={old}, new={new}");
        if ms == 0 || caption == Some("functions.clock_now()") {
            assert!(old >= 40 && new == 0, "{msg}");
        } else {
            assert!(old <= 1 && new == ms / 20, "{msg}");
        }
        assert!(handle.voice_stream.lock().unwrap().is_none(), "{msg}");
        assert_eq!(render(), 0, "{msg}");
        handle.cancel(&controller);
    }
}

#[tokio::test]
async fn a_delayed_drain_cannot_finish_the_next_speakers_stream() {
    let player = Player::headless(48_000);
    let open = || {
        Arc::new(player.open_voice_stream(StreamFormat {
            rate: 24_000,
            width: 2,
            channels: 1,
        }))
    };
    let shared_streams = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let slot = Arc::new(Mutex::new(VoiceStreamSlot::new(shared_streams.clone())));
    assert!(slot.lock().unwrap().install(open()));
    assert_eq!(shared_streams.load(Ordering::Acquire), 1);
    let cancel = Arc::new(AtomicBool::new(true));
    let retire = drain_voice_audio(slot.clone(), player.clone(), cancel, None);

    // The old drain was scheduled but hasn't been polled yet.
    let current = open();
    assert!(slot.lock().unwrap().install(current.clone()));
    retire.await;
    assert_eq!(
        shared_streams.load(Ordering::Acquire),
        1,
        "a retired drain must not clear voice_audio_streams owned by the replacement stream"
    );
    assert!(
        slot.lock()
            .unwrap()
            .clone_stream()
            .as_ref()
            .is_some_and(|s| Arc::ptr_eq(s, &current))
    );
    current.push(&[1; 4_800]).unwrap();
    current.abort();
}

#[test]
fn unrecognized_followup_expires_without_cutting_off_the_previous_answer() {
    for aside in [true, false] {
        let (_dir, controller) = duck_sound_controller();
        configure_household_locale(&controller);
        let player = Player::headless(48_000);
        let (core_tx, _events) = std::sync::mpsc::channel();
        let (ui_tx, _ui) = std::sync::mpsc::channel();
        let session = household_session(false);
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();
        let peak = || {
            player
                .render_frames(MIXER_CHUNK_FRAMES, 2)
                .iter()
                .map(|s| s.unsigned_abs())
                .max()
                .unwrap_or(0)
        };

        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "Tell me a story.".into(),
        )));
        session.push_ok(VoiceEvent::OutputTranscript("Once upon a time.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(
            1000i16.to_le_bytes().repeat(48_000),
        ));
        session.push_ok(VoiceEvent::TurnComplete);
        assert!(wait_until(DEADLINE, || controller
            .runtime()
            .ctx
            .traces
            .recent(1)
            .len()
            == 1
            && peak() >= 500));

        // Hold the speaker still. The eight hundred millisecond recognition
        // budget must still release the speculative call and discard its PCM.
        if aside {
            session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
                "They brought the bags upstairs.".into(),
            )));
        }
        let timer = |id: &str| VoiceEvent::ToolCall {
            call_id: id.into(),
            name: "timer".into(),
            arguments: json!({"action":"set","duration_secs":180}),
        };
        session.register_batch(&["early"]);
        session.push_ok(timer("early"));
        session.push_ok(VoiceEvent::AudioPcm24k(
            12_000i16.to_le_bytes().repeat(2400),
        ));
        session.push_ok(VoiceEvent::TurnComplete);
        assert!(wait_until(Duration::from_secs(2), || session
            .pending_batch_ids
            .lock()
            .unwrap()
            .is_empty()));
        assert!(
            !session.is_closed() && (500..2000).contains(&peak()),
            "aside={aside}"
        );
        if aside {
            // With no fresh request, close quietly after the old answer.
            let mut blocks = 0;
            assert!(wait_until(DEADLINE, || {
                let p = peak();
                assert!(p < 2_000);
                blocks += usize::from(p >= 400);
                session.is_closed()
            }));
            assert!(blocks >= 95);
        } else {
            // Neither a late command nor its audio can borrow fresh words.
            session.register_batch(&["late"]);
            session.push_ok(timer("late"));
            session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
                "What time is it?".into(),
            )));
            session.push_ok(VoiceEvent::OutputTranscript("It is noon.".into()));
            session.push_ok(VoiceEvent::AudioPcm24k(8_000i16.to_le_bytes().repeat(2400)));
            session.push_ok(VoiceEvent::TurnComplete);
            assert!(wait_until(DEADLINE, || peak() >= 4_000));
            assert!(session.pending_batch_ids.lock().unwrap().is_empty());
            assert!(!session.is_closed());
        }
        assert!(controller.runtime().ctx.timers.list().is_empty());
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 0);
        handle.cancel(&controller);
    }
}

#[test]
fn local_endpoint_can_read_the_clock_without_granting_other_actions() {
    for question in ["What time is it?", "מה השעה?", "Который час?"] {
        let (_dir, controller) = duck_sound_controller();
        configure_household_locale(&controller);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = household_session(false);
        controller.inject_qa_voice(session.clone());
        let player = Player::headless(48_000);
        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();
        session.push_ok(VoiceEvent::InputTranscript(question.into()));
        handle.mark_local_vad_eos();
        session.push_ok(VoiceEvent::InputLocalLookup);
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "unexpected".into(),
            name: "timer".into(),
            arguments: json!({"action":"set","duration_secs":60}),
        });
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "wanted".into(),
            name: "clock_now".into(),
            arguments: json!({}),
        });
        assert!(wait_until(DEADLINE, || session
            .tool_response_count
            .load(Ordering::Acquire)
            == 2));
        assert!(controller.runtime().ctx.timers.list().is_empty());
        let answers = session.tool_responses.lock().unwrap();
        assert_eq!(answers[0].2["ok"], false);
        assert_eq!(answers[1].1, "clock_now");
        assert!(answers[1].2["time_24h"].is_string());
        drop(answers);
        // Thinking resets the microphone gate. Until the reading arrives
        // the speaker must be able to continue the question.
        assert!(
            !core_rx
                .try_iter()
                .any(|ev| matches!(ev, CoreEvent::QuackVoiceThinking))
        );
        session.push_ok(VoiceEvent::OutputTranscript("12:00".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![11; 4800]));
        session.push_ok(VoiceEvent::TurnComplete);
        let mut rendered = false;
        assert!(wait_until(DEADLINE, || {
            rendered |= player
                .render_frames(MIXER_CHUNK_FRAMES, 2)
                .iter()
                .any(|&x| x != 0);
            rendered && !controller.runtime().ctx.traces.recent(1).is_empty()
        }));
        let trace = controller.runtime().ctx.traces.recent(1).remove(0);
        assert!(trace.local_vad_eos_ms.is_some() && trace.server_vad_eos_ms.is_none());
        assert!(serde_json::to_value(trace).unwrap()["local_lookup_ms"].is_number());
        handle.cancel(&controller);
    }
}

#[test]
fn a_local_lookup_cannot_speak_after_a_correction_or_veto_a_new_handoff() {
    for (before_call, delegated) in [(true, true), (true, false), (false, false)] {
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
        session.push_ok(VoiceEvent::InputTranscript("What time is it?".into()));
        handle.mark_local_vad_eos();
        session.push_ok(VoiceEvent::InputLocalLookup);
        if delegated {
            session.push_ok(VoiceEvent::InputTranscript(
                " actually set a timer for 1 minute".into(),
            ));
            session.push_ok(VoiceEvent::InputDelegated);
            session.push_ok(VoiceEvent::ToolCall {
                call_id: "timer".into(),
                name: "timer".into(),
                arguments: json!({"action":"set","duration_secs":60}),
            });
            assert!(wait_until(DEADLINE, || controller
                .runtime()
                .ctx
                .timers
                .list()
                .len()
                == 1));
            handle.cancel(&controller);
            continue;
        }
        let add_city = || session.push_ok(VoiceEvent::InputTranscript(" in London?".into()));
        if before_call {
            add_city();
        }
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "clock".into(),
            name: "clock_now".into(),
            arguments: json!({}),
        });
        assert!(wait_until(DEADLINE, || session
            .tool_response_count
            .load(Ordering::Acquire)
            == 1));
        if before_call {
            assert_eq!(
                session.tool_responses.lock().unwrap()[0].2["error"],
                "lookup_mismatch"
            );
        } else {
            assert!(session.tool_responses.lock().unwrap()[0].2["time_24h"].is_string());
            add_city();
        }
        session.push_ok(VoiceEvent::OutputTranscript("It's 12:00.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![11; 4800]));
        session.push_ok(VoiceEvent::TurnComplete);
        assert!(wait_until(DEADLINE, || {
            assert!(
                player
                    .render_frames(MIXER_CHUNK_FRAMES, 2)
                    .iter()
                    .all(|&x| x == 0)
            );
            !controller.runtime().ctx.traces.recent(1).is_empty()
        }));
        assert!(
            controller.runtime().ctx.traces.recent(1)[0]
                .first_audio_ms
                .is_none()
        );
        handle.cancel(&controller);
    }
}

/// The model ends the conversation over words the recognizer accepted.
fn push_conversation_end(
    session: &ScriptedResultVoiceSession,
    call_id: &str,
    words: &str,
    reason: &str,
) {
    session.push_ok(VoiceEvent::InputSpeechStarted);
    session.push_ok(VoiceEvent::InputSpeechEnded);
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(words.into())));
    session.push_ok(VoiceEvent::ToolCall {
        call_id: call_id.into(),
        name: "conversation_end".into(),
        arguments: json!({ "reason": reason }),
    });
}

fn receipt_for(session: &ScriptedResultVoiceSession, call_id: &str) -> Value {
    let find = || {
        let responses = session.tool_responses.lock().unwrap();
        let found = responses.iter().find(|(id, _, _)| id == call_id);
        found.map(|(_, _, output)| output.clone())
    };
    assert!(
        wait_until(DEADLINE, || find().is_some()),
        "{call_id}: the provider is still waiting for a receipt"
    );
    find().unwrap()
}

/// Plays one ignored utterance until the microphone is back, and returns its number in the row.
/// Grok, Codex and the local sessions queue `TurnComplete` for a silent receipt.
fn ignore_side_talk(
    session: &ScriptedResultVoiceSession,
    core_rx: &std::sync::mpsc::Receiver<CoreEvent>,
    call_id: &str,
    provider_completes: bool,
) -> u32 {
    push_conversation_end(session, call_id, "Mommy, look at that!", "not_addressed");
    let receipt = receipt_for(session, call_id);
    assert!(
        quack_agent::voice::is_silent_tool_response_payload(&receipt),
        "{call_id}: {receipt}"
    );
    assert_eq!(receipt["conversation_ended"], false, "{call_id}");
    if provider_completes {
        session.push_ok(VoiceEvent::TurnComplete);
    }
    let mut row = None;
    let resumed = wait_until(Duration::from_secs(6), || {
        for event in core_rx.try_iter() {
            match event {
                CoreEvent::QuackVoiceSideTalkIgnored { dismissals, at, .. } => {
                    assert!(at.is_some(), "{call_id}: no reply was playing");
                    row = Some(dismissals);
                }
                CoreEvent::QuackVoiceResumeListening => {
                    panic!("{call_id}: side talk opened a new follow-up window")
                }
                CoreEvent::QuackVoiceSpeaking
                | CoreEvent::QuackVoiceChimeAck
                | CoreEvent::QuackVoiceDone { .. } => {
                    panic!("{call_id}: side talk was answered or ended the conversation")
                }
                _ => {}
            }
        }
        row.is_some()
    });
    assert!(resumed, "{call_id}: the display never listened again");
    assert!(!session.is_closed(), "{call_id}");
    row.unwrap()
}

#[test]
fn side_talk_after_a_sound_never_ends_the_game() {
    // Gemini can leave out the completion that the other transports queue.
    for provider_completes in [true, false] {
        let case = if provider_completes {
            "completed"
        } else {
            "left_open"
        };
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
        let first =
            run_turn1_duck_sound_and_drain(&controller, &session, &player, &core_rx, &ui_rx, case);

        assert_eq!(
            ignore_side_talk(&session, &core_rx, "side-talk", provider_completes),
            1,
            "{case}"
        );
        assert!(
            !ui_rx.try_iter().any(|cmd| matches!(
                cmd,
                UiCommand::Dialogue {
                    update: DialogueUpdate::Complete { .. },
                    ..
                }
            )),
            "{case}: side talk was kept as an exchange"
        );

        // The next request needs no wake word.
        session.push_ok(VoiceEvent::InputSpeechStarted);
        session.push_ok(VoiceEvent::InputSpeechEnded);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("Again".into())));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "again".into(),
            name: "sounds".into(),
            arguments: json!({ "action": "replay" }),
        });
        assert_eq!(
            receipt_for(&session, "again")["status"],
            "replaying",
            "{case}"
        );
        let second = controller
            .runtime()
            .ctx
            .sounds
            .active()
            .expect("replayed duck sound must be active")
            .presentation_id;
        assert_ne!(second, first, "{case}");
        session.push_ok(VoiceEvent::OutputTranscript("Again!".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![33u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);
        drain_leadin_to_sound_boundary(&controller, &player, 3, second, case);
        play_and_drain_sound_pack(&controller, &player, second, case);

        let traces = controller.runtime().ctx.traces.recent(8);
        let [request, ignored, _] = traces.as_slice() else {
            panic!("{case}: expected three turns, got {traces:?}")
        };
        assert_eq!(ignored.status, "not_addressed", "{case}: {ignored:?}");
        assert_eq!(ignored.trigger.as_deref(), Some("followup"), "{case}");
        assert!(ignored.saw_input_transcript, "{case}: {ignored:?}");
        assert!(ignored.first_audio_ms.is_none(), "{case}: {ignored:?}");
        assert!(ignored.tools.is_empty(), "{case}: {ignored:?}");
        assert!(ignored.error_kind.is_none(), "{case}: {ignored:?}");
        assert_eq!(request.status, "ok", "{case}: {request:?}");
        assert_eq!(request.tools.len(), 1, "{case}: {request:?}");
        assert_eq!(request.tools[0].tool, "sounds.replay", "{case}");
        assert!(request.first_audio_ms.is_some(), "{case}: {request:?}");
        handle.cancel(&controller);
    }
}

#[test]
fn side_talk_right_after_a_wake_still_closes_at_once() {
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
    push_conversation_end(
        &session,
        "false-wake",
        "Mommy, look at that!",
        "not_addressed",
    );
    let elapsed = wait_for_bounded_quiet_close(
        &controller,
        &session,
        &player,
        &core_rx,
        &ui_rx,
        1,
        "false wake",
    );
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    assert_eq!(
        receipt_for(&session, "false-wake")["conversation_ended"],
        true
    );
    let trace = controller.runtime().ctx.traces.recent(1).pop().unwrap();
    assert_eq!(trace.status, "not_addressed", "{trace:?}");
    assert_eq!(trace.wake_feedback, Some(WakeFeedbackKind::RejectedFp));
    handle.cancel(&controller);
}

#[test]
fn a_fourth_side_talk_in_a_row_closes_and_a_request_in_between_starts_over() {
    for request_in_between in [false, true] {
        let case = if request_in_between {
            "request_in_between"
        } else {
            "in_a_row"
        };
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
        run_turn1_duck_sound_and_drain(&controller, &session, &player, &core_rx, &ui_rx, case);
        for n in 1..=3 {
            assert_eq!(
                ignore_side_talk(&session, &core_rx, &format!("side-talk-{n}"), true),
                n,
                "{case}"
            );
        }
        if request_in_between {
            session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
                "What time is it?".into(),
            )));
            session.push_ok(VoiceEvent::OutputTranscript("It is noon.".into()));
            session.push_ok(VoiceEvent::AudioPcm24k(vec![21u8; 4_800]));
            session.push_ok(VoiceEvent::TurnComplete);
            assert!(
                wait_until(DEADLINE, || {
                    let _ = player.render_frames(MIXER_CHUNK_FRAMES, 2);
                    core_rx
                        .try_iter()
                        .any(|ev| matches!(ev, CoreEvent::QuackVoiceResumeListening))
                }),
                "{case}: a real request must open a new follow-up window"
            );
            assert_eq!(
                ignore_side_talk(&session, &core_rx, "side-talk-4", true),
                1,
                "{case}"
            );
        } else {
            push_conversation_end(
                &session,
                "side-talk-4",
                "Mommy, look at that!",
                "not_addressed",
            );
            wait_for_bounded_quiet_close(&controller, &session, &player, &core_rx, &ui_rx, 5, case);
            assert_eq!(
                receipt_for(&session, "side-talk-4")["conversation_ended"],
                true
            );
            let last = controller.runtime().ctx.traces.recent(1).pop().unwrap();
            assert_eq!(last.status, "not_addressed", "{last:?}");
            assert_eq!(
                last.wake_feedback,
                Some(WakeFeedbackKind::NotAddressedFollowup)
            );
        }
        handle.cancel(&controller);
    }
}

#[test]
fn side_talk_over_a_question_lets_it_finish_and_leaves_it_open() {
    let (_dir, controller) = duck_sound_controller();
    configure_household_locale(&controller);
    let player = Player::headless(48_000);
    let (core_tx, core_rx) = std::sync::mpsc::channel();
    let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
    let session = household_session(false);
    controller.inject_qa_voice(session.clone());
    let handle = controller
        .start_live_voice_turn(player.clone(), core_tx, ui_tx, Some("en".into()))
        .unwrap();
    let traces = || controller.runtime().ctx.traces.recent(8);
    let audible = || {
        player
            .render_frames(MIXER_CHUNK_FRAMES, 2)
            .iter()
            .any(|&s| s != 0)
    };
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
        "Check the hall".into(),
    )));
    session.push_ok(VoiceEvent::OutputTranscript("Are we ready to go?".into()));
    session.push_ok(VoiceEvent::AudioPcm24k(vec![42u8; 24_000]));
    session.push_ok(VoiceEvent::TurnComplete);
    assert!(wait_until(DEADLINE, || traces().len() == 1));
    assert!(wait_until(DEADLINE, &audible));

    push_conversation_end(
        &session,
        "side-talk",
        "Mommy, look at that!",
        "not_addressed",
    );
    receipt_for(&session, "side-talk");
    session.push_ok(VoiceEvent::TurnComplete);
    assert!(wait_until(DEADLINE, || traces().len() == 2));
    assert_eq!(traces()[0].status, "not_addressed");
    let mut rest_played = false;
    assert!(wait_until(DEADLINE, || {
        rest_played |= audible();
        // No window was open yet, so the one after the question is whole.
        core_rx
            .try_iter()
            .any(|ev| matches!(ev, CoreEvent::QuackVoiceSideTalkIgnored { at: None, .. }))
    }));
    assert!(rest_played, "side talk cut the question short");

    // Only an open question admits a plain statement as an answer.
    session.push_ok(VoiceEvent::InputSpeechStarted);
    session.push_ok(VoiceEvent::InputSpeechEnded);
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
        "I put the bags upstairs.".into(),
    )));
    session.push_ok(VoiceEvent::OutputTranscript("Thanks, got it.".into()));
    session.push_ok(VoiceEvent::AudioPcm24k(vec![11u8; 4_800]));
    session.push_ok(VoiceEvent::TurnComplete);
    assert!(wait_until(DEADLINE, || traces().len() == 3));
    let answer = &traces()[0];
    assert_eq!(answer.status, "ok", "{answer:?}");
    assert!(answer.room_response_filter.is_none(), "{answer:?}");
    assert!(answer.first_audio_ms.is_some(), "{answer:?}");
    assert!(!session.is_closed());
    handle.cancel(&controller);
}

#[test]
fn goodbye_after_a_sound_still_closes() {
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
    run_turn1_duck_sound_and_drain(&controller, &session, &player, &core_rx, &ui_rx, "goodbye");
    push_conversation_end(&session, "goodbye", "That is all, goodbye.", "done");
    assert_eq!(receipt_for(&session, "goodbye")["conversation_ended"], true);
    let mut done = false;
    assert!(wait_until(DEADLINE, || {
        for event in core_rx.try_iter() {
            assert!(!matches!(
                event,
                CoreEvent::QuackVoiceSideTalkIgnored { .. }
            ));
            done |= matches!(event, CoreEvent::QuackVoiceDone { ok: true, .. });
        }
        done && session.is_closed()
    }));
    let trace = controller.runtime().ctx.traces.recent(1).pop().unwrap();
    assert_eq!(trace.status, "ok", "{trace:?}");
    assert_eq!(trace.tools[0].tool, "conversation.end");
    handle.cancel(&controller);
}

/// The window belongs to `Core`, so this one runs both halves.
#[test]
fn silence_after_side_talk_closes_when_the_sound_window_would_have() {
    let (_dir, controller) = duck_sound_controller();
    configure_household_locale(&controller);
    let player = Player::headless(48_000);
    let (core_tx, core_rx) = std::sync::mpsc::channel();
    let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
    let mut core = crate::core::Core::new(
        crate::core::CoreConfig {
            aec_enabled: true,
            ..Default::default()
        },
        crate::core::Deps {
            player: player.clone(),
            ui: ui_tx,
            mic: Arc::new(crate::core::MicControl::default()),
            audio: None,
            timers: crate::timers::Timers::in_memory(),
            alarms: crate::alarms::Alarms::in_memory(),
            settings: None,
            volume: None,
            wake_stats: Arc::new(std::sync::Mutex::new(None)),
            stop_flag: None,
            music: None,
        },
        Arc::clone(&controller),
        core_tx,
    );
    let session = household_session(false);
    controller.inject_qa_voice(session.clone());
    core.handle(CoreEvent::QuackWakeDetected(wakeword::WakeDetection {
        id: "hey_quack".into(),
        phrase: "Hey Quack".into(),
        engine: wakeword::WakeEngineKind::MicroWakeWord,
        language_hint: Some("en".into()),
        score: 0.94,
        threshold: 0.86,
        at_samples: 16_000,
        at: Duration::from_secs(1),
    }));
    assert!(core.state_snapshot().voice_session_live);

    let pres_id = request_duck(&controller, &session, "window");
    send_duck_intro(&session);
    drain_leadin_to_sound_boundary(&controller, &player, 1, pres_id, "window");
    play_and_drain_sound_pack(&controller, &player, pres_id, "window");
    while let Ok(event) = core_rx.try_recv() {
        core.handle(event);
    }
    // `MediaBridge` reports the source that played. Its end opens the nine-second window.
    let source = audio::SourceId(9_001);
    core.handle(CoreEvent::QuackSoundStarted(source));
    core.handle(CoreEvent::Audio(audio::AudioEvent::Finished(source)));
    let opened = Instant::now();

    push_conversation_end(
        &session,
        "side-talk",
        "Mommy, look at that!",
        "not_addressed",
    );
    receipt_for(&session, "side-talk");
    session.push_ok(VoiceEvent::TurnComplete);
    let mut saw_thinking = false;
    let mut ignored = false;
    assert!(wait_until(DEADLINE, || {
        while let Ok(event) = core_rx.try_recv() {
            saw_thinking |= matches!(event, CoreEvent::QuackVoiceThinking);
            ignored |= matches!(event, CoreEvent::QuackVoiceSideTalkIgnored { .. });
            core.handle(event);
        }
        ignored
    }));
    assert!(saw_thinking);
    assert_eq!(core.state_snapshot().phase, crate::core::Phase::Listening);

    // A window renewed by the side talk would be the seven seconds after a reply.
    for (after_ms, live) in [(8_500, true), (9_500, false)] {
        core.tick_timers_at(opened + Duration::from_millis(after_ms));
        assert_eq!(
            core.state_snapshot().voice_session_live,
            live,
            "{after_ms} ms after the sound"
        );
    }
    assert!(wait_until(DEADLINE, || session.is_closed()));
}

#[test]
fn genuine_request_immediately_after_uncompleted_side_talk_is_answered_not_swallowed() {
    for (requires_asr, late_original_turn_complete) in [(false, false), (true, true)] {
        let (_dir, controller) = duck_sound_controller();
        configure_household_locale(&controller);
        let player = Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let session = household_session(requires_asr);
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, Some("en".into()))
            .unwrap();

        // Turn 1: normal answered question.
        session.push_ok(VoiceEvent::InputSpeechStarted);
        session.push_ok(VoiceEvent::InputTranscript("What color is the sky?".into()));
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("What color is the sky?".into())));
        session.push_ok(VoiceEvent::OutputTranscript("Blue.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![24u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);
        assert!(wait_until(DEADLINE, || {
            let _ = player.render_frames(MIXER_CHUNK_FRAMES, 2);
            core_rx
                .try_iter()
                .any(|ev| matches!(ev, CoreEvent::QuackVoiceResumeListening))
        }));

        // Turn 2: side talk dismissed with conversation_end(not_addressed), provider OMITS TurnComplete.
        push_conversation_end(
            &session,
            "side-talk-open",
            "Pass the salt please.",
            "not_addressed",
        );
        assert_eq!(receipt_for(&session, "side-talk-open")["status"], "side_talk_ignored");

        // Within 3 s and WITHOUT an intervening Interrupted, user asks a genuine question.
        // When `late_original_turn_complete` is true, the delayed TurnComplete for Turn 2
        // arrives right after InputSpeechStarted and must be absorbed without wiping Turn 3.
        session.push_ok(VoiceEvent::InputSpeechStarted);
        if late_original_turn_complete {
            session.push_ok(VoiceEvent::TurnComplete);
        }
        session.push_ok(VoiceEvent::InputTranscript("What is two plus two?".into()));
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("What is two plus two?".into())));
        session.push_ok(VoiceEvent::OutputTranscript("Four.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![35u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);

        let mut nonzero = 0usize;
        let mut resumed = false;
        assert!(
            wait_until(DEADLINE, || {
                nonzero += player
                    .render_frames(MIXER_CHUNK_FRAMES, 2)
                    .into_iter()
                    .filter(|&v| v != 0)
                    .count();
                for ev in core_rx.try_iter() {
                    if matches!(ev, CoreEvent::QuackVoiceResumeListening) {
                        resumed = true;
                    }
                }
                resumed && nonzero > 0
            }),
            "requires_asr={requires_asr} late_tc={late_original_turn_complete}: new genuine question must speak audibly and resume"
        );
        let traces = controller.runtime().ctx.traces.recent(8);
        let [answer_turn, side_talk_turn, _] = traces.as_slice() else {
            panic!("expected 3 traces, got {traces:?}");
        };
        assert_eq!(side_talk_turn.status, "not_addressed");
        assert!(side_talk_turn.first_audio_ms.is_none());
        assert_eq!(answer_turn.status, "ok");
        assert!(answer_turn.first_audio_ms.is_some());
        assert!(drain_non_empty_captions(&ui_rx).iter().any(|c| c.contains("Four.")));
        handle.cancel(&controller);
    }
}

#[test]
fn dismissed_side_talk_preserves_active_word_game_quoted_command_protection() {
    let (_dir, controller) = duck_sound_controller();
    configure_household_locale(&controller);
    let player = Player::headless(48_000);
    let (core_tx, core_rx) = std::sync::mpsc::channel();
    let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
    let session = household_session(true);
    controller.inject_qa_voice(session.clone());
    let handle = controller
        .start_live_voice_turn(player.clone(), core_tx, ui_tx, Some("en".into()))
        .unwrap();

    // Turn 1: establish a quoted-command word game cue.
    session.push_ok(VoiceEvent::InputSpeechStarted);
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
        "When I say set a timer for two minutes, say rocket.".into(),
    )));
    session.push_ok(VoiceEvent::OutputTranscript("Ready!".into()));
    session.push_ok(VoiceEvent::AudioPcm24k(vec![18u8; 4_800]));
    session.push_ok(VoiceEvent::TurnComplete);
    assert!(wait_until(DEADLINE, || {
        let _ = player.render_frames(MIXER_CHUNK_FRAMES, 2);
        core_rx
            .try_iter()
            .any(|ev| matches!(ev, CoreEvent::QuackVoiceResumeListening))
    }));

    // Turn 2: an accepted unrelated utterance is dismissed as side talk.
    push_conversation_end(
        &session,
        "chatter",
        "Did you see the dog outside?",
        "not_addressed",
    );
    assert_eq!(receipt_for(&session, "chatter")["status"], "side_talk_ignored");
    session.push_ok(VoiceEvent::TurnComplete);
    assert!(wait_until(DEADLINE, || {
        core_rx
            .try_iter()
            .any(|ev| matches!(ev, CoreEvent::QuackVoiceSideTalkIgnored { .. }))
    }));

    // Turn 3: the quoted timer cue must still be protected from executing a real timer.
    session.push_ok(VoiceEvent::InputSpeechStarted);
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
        "Set a timer for two minutes.".into(),
    )));
    session.push_ok(VoiceEvent::ToolCall {
        call_id: "quoted-timer".into(),
        name: "timer".into(),
        arguments: json!({ "action": "set", "duration_secs": 120 }),
    });
    let receipt = receipt_for(&session, "quoted-timer");
    assert_eq!(receipt["error"], "word_game", "word game must still block timer: {receipt}");
    assert!(controller.runtime().ctx.timers.list().is_empty());
    handle.cancel(&controller);
}

#[test]
fn recognized_aside_with_not_addressed_call_stays_listening_on_followup() {
    #[derive(Clone, Copy, Debug)]
    enum AsideShape {
        AfterFinal,
        BeforeFinal,
        MixedBatchNotAddressedThenTimer,
        LateStandaloneTimerAfterDismissal,
    }
    for shape in [
        AsideShape::AfterFinal,
        AsideShape::BeforeFinal,
        AsideShape::MixedBatchNotAddressedThenTimer,
        AsideShape::LateStandaloneTimerAfterDismissal,
    ] {
        let (_dir, controller) = duck_sound_controller();
        configure_household_locale(&controller);
        let player = Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = household_session(true);
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, Some("en".into()))
            .unwrap();

        // Turn 1: normal answered question (no trailing `?`, so follow-up statements classify as Aside).
        session.push_ok(VoiceEvent::InputSpeechStarted);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("What color is grass?".into())));
        session.push_ok(VoiceEvent::OutputTranscript("Green.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![20u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);
        assert!(wait_until(DEADLINE, || {
            let _ = player.render_frames(MIXER_CHUNK_FRAMES, 2);
            core_rx
                .try_iter()
                .any(|ev| matches!(ev, CoreEvent::QuackVoiceResumeListening))
        }));

        // Turn 2: statement classified as Admission::Aside + model calls conversation_end(not_addressed).
        session.push_ok(VoiceEvent::InputSpeechStarted);
        let not_addressed = VoiceEvent::ToolCall {
            call_id: "aside-na".into(),
            name: "conversation_end".into(),
            arguments: json!({ "reason": "not_addressed" }),
        };
        let stray_timer = VoiceEvent::ToolCall {
            call_id: "aside-timer".into(),
            name: "timer".into(),
            arguments: json!({ "action": "set", "duration_secs": 120 }),
        };
        match shape {
            AsideShape::BeforeFinal => {
                session.push_ok(VoiceEvent::InputTranscript("They brought the bags".into()));
                session.push_ok(not_addressed);
                session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
                    "They brought the bags upstairs".into(),
                )));
            }
            AsideShape::AfterFinal => {
                session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
                    "They brought the bags upstairs".into(),
                )));
                session.push_ok(not_addressed);
            }
            AsideShape::MixedBatchNotAddressedThenTimer => {
                session.register_batch(&["aside-na", "aside-timer"]);
                session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
                    "They brought the bags upstairs".into(),
                )));
                session.push_ok(not_addressed);
                session.push_ok(stray_timer);
            }
            AsideShape::LateStandaloneTimerAfterDismissal => {
                session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
                    "They brought the bags upstairs".into(),
                )));
                session.push_ok(not_addressed);
                assert_eq!(
                    receipt_for(&session, "aside-na")["status"],
                    "side_talk_ignored",
                    "{shape:?}"
                );
                session.push_ok(stray_timer);
            }
        }
        assert_eq!(
            receipt_for(&session, "aside-na")["status"],
            "side_talk_ignored",
            "{shape:?}"
        );
        if matches!(
            shape,
            AsideShape::MixedBatchNotAddressedThenTimer | AsideShape::LateStandaloneTimerAfterDismissal
        ) {
            assert_eq!(
                receipt_for(&session, "aside-timer")["status"],
                "side_talk_ignored",
                "{shape:?}: stray timer on dismissed Aside must not execute"
            );
        }
        session.push_ok(VoiceEvent::TurnComplete);
        assert!(
            wait_until(DEADLINE, || {
                core_rx
                    .try_iter()
                    .any(|ev| matches!(ev, CoreEvent::QuackVoiceSideTalkIgnored { dismissals: 1, .. }))
            }),
            "{shape:?}: aside dismissal must keep listening"
        );
        assert!(!session.is_closed(), "{shape:?}");
        assert!(
            session.pending_batch_ids.lock().unwrap().is_empty(),
            "{shape:?}: batch siblings must be settled"
        );
        assert!(
            controller.runtime().ctx.timers.list().is_empty(),
            "{shape:?}: stray timer must never mutate timer state"
        );
        let traces = controller.runtime().ctx.traces.recent(4);
        assert_eq!(traces[0].status, "not_addressed");
        assert!(!traces[0].unrecognized_reply_blocked);
        handle.cancel(&controller);
    }
}

#[test]
fn late_timer_after_three_second_synthetic_side_talk_completion_is_blocked_without_fresh_speech() {
    let (_dir, controller) = duck_sound_controller();
    configure_household_locale(&controller);
    let player = Player::headless(48_000);
    let (core_tx, core_rx) = std::sync::mpsc::channel();
    let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
    // Explicit non-transcribing transport (requires_transcribed_input() == false, e.g. Gemini).
    let mut raw_session = ScriptedResultVoiceSession::new();
    raw_session.requires_transcript = false;
    raw_session.push_ok(VoiceEvent::SessionReady);
    let session = Arc::new(raw_session);
    assert!(!session.requires_transcribed_input());
    controller.inject_qa_voice(session.clone());
    let handle = controller
        .start_live_voice_turn(player.clone(), core_tx, ui_tx, Some("en".into()))
        .unwrap();

    // Turn 1: answered question.
    session.push_ok(VoiceEvent::InputSpeechStarted);
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some("What color is the sky?".into())));
    session.push_ok(VoiceEvent::OutputTranscript("Blue.".into()));
    session.push_ok(VoiceEvent::AudioPcm24k(vec![24u8; 4_800]));
    session.push_ok(VoiceEvent::TurnComplete);
    assert!(wait_until(DEADLINE, || {
        let _ = player.render_frames(MIXER_CHUNK_FRAMES, 2);
        core_rx
            .try_iter()
            .any(|ev| matches!(ev, CoreEvent::QuackVoiceResumeListening))
    }));

    // Turn 2: side talk dismissed without TurnComplete -> wait for 3 s synthetic completion.
    assert_eq!(ignore_side_talk(&session, &core_rx, "late-tail-na", false), 1);

    // Noise-only deltas (`.`, `<noise>`) must NOT disarm the post-timeout stale-tail fence,
    // and a subsequent late stray timer without fresh speech must still be rejected.
    session.push_ok(VoiceEvent::InputTranscript(".".into()));
    session.push_ok(VoiceEvent::InputTranscript("<noise>".into()));
    session.push_ok(VoiceEvent::ToolCall {
        call_id: "late-stray-timer".into(),
        name: "timer".into(),
        arguments: json!({ "action": "set", "duration_secs": 120 }),
    });
    assert_eq!(
        receipt_for(&session, "late-stray-timer")["status"],
        "side_talk_ignored",
        "late stray timer after synthetic side-talk rotation must be rejected without executing"
    );
    session.push_ok(VoiceEvent::TurnComplete);
    assert!(controller.runtime().ctx.timers.list().is_empty());
    assert!(!session.is_closed());
    handle.cancel(&controller);
}

#[test]
fn admitted_tool_speech_blocked_after_uncompleted_side_talk_does_not_swallow_turn_complete() {
    let (_dir, controller) = duck_sound_controller();
    configure_household_locale(&controller);
    let player = Player::headless(48_000);
    let (core_tx, core_rx) = std::sync::mpsc::channel();
    let (ui_tx, ui_rx) = std::sync::mpsc::channel();
    let session = household_session(true);
    controller.inject_qa_voice(session.clone());
    let handle = controller
        .start_live_voice_turn(player.clone(), core_tx, ui_tx, Some("en".into()))
        .unwrap();

    // Turn 1: answered question.
    session.push_ok(VoiceEvent::InputSpeechStarted);
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some("What color is the sky?".into())));
    session.push_ok(VoiceEvent::OutputTranscript("Blue.".into()));
    session.push_ok(VoiceEvent::AudioPcm24k(vec![24u8; 4_800]));
    session.push_ok(VoiceEvent::TurnComplete);
    assert!(wait_until(DEADLINE, || {
        let _ = player.render_frames(MIXER_CHUNK_FRAMES, 2);
        core_rx
            .try_iter()
            .any(|ev| matches!(ev, CoreEvent::QuackVoiceResumeListening))
    }));

    // Turn 2: side talk dismissed without TurnComplete.
    push_conversation_end(
        &session,
        "side-talk-before-tsb",
        "Pass the salt please.",
        "not_addressed",
    );
    assert_eq!(receipt_for(&session, "side-talk-before-tsb")["status"], "side_talk_ignored");

    // Turn 3: admitted request whose reply hits ToolSpeechBlocked + legitimate TurnComplete.
    session.push_ok(VoiceEvent::InputSpeechStarted);
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some("What time is it?".into())));
    session.push_ok(VoiceEvent::ToolSpeechBlocked);
    session.push_ok(VoiceEvent::TurnComplete);
    assert!(
        wait_until(DEADLINE, || {
            core_rx
                .try_iter()
                .any(|ev| matches!(ev, CoreEvent::QuackVoiceResumeListening))
        }),
        "legitimate TurnComplete after admitted ToolSpeechBlocked must not be swallowed"
    );

    // Turn 4: subsequent turn must speak cleanly (audio suppression was reset by Turn 3 TurnComplete).
    session.push_ok(VoiceEvent::InputSpeechStarted);
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some("What is two plus two?".into())));
    session.push_ok(VoiceEvent::OutputTranscript("Four.".into()));
    session.push_ok(VoiceEvent::AudioPcm24k(vec![35u8; 4_800]));
    session.push_ok(VoiceEvent::TurnComplete);
    let mut nonzero = 0usize;
    assert!(
        wait_until(DEADLINE, || {
            nonzero += player
                .render_frames(MIXER_CHUNK_FRAMES, 2)
                .into_iter()
                .filter(|&v| v != 0)
                .count();
            nonzero > 0
                && core_rx
                    .try_iter()
                    .any(|ev| matches!(ev, CoreEvent::QuackVoiceResumeListening))
        }),
        "turn after ToolSpeechBlocked must still produce audible output"
    );
    assert!(drain_non_empty_captions(&ui_rx).iter().any(|c| c.contains("Four.")));
    handle.cancel(&controller);
}
