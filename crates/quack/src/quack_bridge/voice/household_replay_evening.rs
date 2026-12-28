// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Bridge-level interaction regression tests under `household_replay::evening::` plus shared
//! household replay test helpers.

use std::collections::VecDeque;
use std::sync::atomic::AtomicUsize;

use quack_agent::trace::WakeFeedbackKind;

use super::*;

pub(super) fn household_session(barge_in_aware: bool) -> Arc<ScriptedResultVoiceSession> {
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

pub(super) fn configure_household_locale(controller: &QuackApplianceController) {
    controller.runtime().ctx.set_locale(LocaleConfig {
        ui_language: "en".into(),
        spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
        follow_spoken_language: true,
    });
}

pub(super) fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    pred()
}

pub(super) fn drain_non_empty_captions(ui_rx: &std::sync::mpsc::Receiver<UiCommand>) -> Vec<String> {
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

fn music_fixture_controller() -> (tempfile::TempDir, Arc<QuackApplianceController>) {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = crate::config::Config::default();
    cfg.paths.state_dir = dir.path().display().to_string();
    let mut runtime = quack_agent::QuackRuntimeConfig::new(dir.path().join("runtime"));
    runtime.allow_media_fixtures = true;
    let controller =
        QuackApplianceController::from_config_with_override(&cfg, Some(runtime)).unwrap();
    configure_household_locale(&controller);
    controller.set_qa_close_on_terminal_turn(true);
    (dir, controller)
}

/// Transport mirroring `voice_modular.rs`: `interrupt()` clears its buffered capture PCM after a
/// brief async delay, proving that `VoiceUplink::AwaitInterruptBarrier` delivers replayed barge-in
/// onset frames strictly AFTER `session.interrupt().await` finishes.
struct ClearingInterruptVoice {
    events: Mutex<VecDeque<VoiceEvent>>,
    notify: tokio::sync::Notify,
    captured_pcm: Mutex<Vec<u8>>,
    interrupt_count: AtomicUsize,
    tool_responses: Mutex<Vec<(String, String, serde_json::Value)>>,
}

impl ClearingInterruptVoice {
    fn new() -> Self {
        let mut events = VecDeque::new();
        events.push_back(VoiceEvent::SessionReady);
        Self {
            events: Mutex::new(events),
            notify: tokio::sync::Notify::new(),
            captured_pcm: Mutex::new(Vec::new()),
            interrupt_count: AtomicUsize::new(0),
            tool_responses: Mutex::new(Vec::new()),
        }
    }

    fn push(&self, ev: VoiceEvent) {
        self.events.lock().unwrap().push_back(ev);
        self.notify.notify_one();
    }

    fn non_zero_pcm_bytes(&self) -> usize {
        self.captured_pcm
            .lock()
            .unwrap()
            .chunks_exact(2)
            .filter(|b| *b != [0, 0])
            .count()
            * 2
    }
}

#[async_trait::async_trait]
impl quack_agent::voice::VoiceSession for ClearingInterruptVoice {
    fn backend_name(&self) -> &'static str {
        "clearing-interrupt-qa"
    }
    fn requires_transcribed_input(&self) -> bool {
        true
    }
    fn absorbs_tool_call_subturn_complete(&self) -> bool {
        true
    }
    fn requires_explicit_local_barge_in_interrupt(&self) -> bool {
        true
    }
    fn drops_aborted_output_internally(&self) -> bool {
        true
    }
    async fn send_pcm16_16k(&self, pcm: &[u8]) -> Result<(), String> {
        self.captured_pcm.lock().unwrap().extend_from_slice(pcm);
        Ok(())
    }
    async fn commit_audio(&self) -> Result<(), String> {
        Ok(())
    }
    async fn send_text(&self, _: &str) -> Result<(), String> {
        Ok(())
    }
    async fn interrupt(&self) -> Result<(), String> {
        tokio::time::sleep(Duration::from_millis(25)).await;
        self.captured_pcm.lock().unwrap().clear();
        self.interrupt_count.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
    async fn send_tool_response(
        &self,
        call_id: &str,
        name: &str,
        response: serde_json::Value,
    ) -> Result<(), String> {
        self.tool_responses
            .lock()
            .unwrap()
            .push((call_id.to_string(), name.to_string(), response));
        Ok(())
    }
    async fn next_event(&self, timeout: Duration) -> Result<Option<VoiceEvent>, String> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(ev) = self.events.lock().unwrap().pop_front() {
                return Ok(Some(ev));
            }
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() || tokio::time::timeout(rem, notified).await.is_err() {
                return Ok(None);
            }
        }
    }
    async fn close(&self) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn music_play_silent_ack_ignores_uncorroborated_server_interrupt_and_keeps_mic_closed() {
    // Test BOTH event orders without requiring Core to have processed a monitoring frame first:
    // 1. Interrupt-first: server_vad Interrupted followed by playback-derived lyric transcript.
    // 2. Transcript-first: playback-derived lyric transcript BEFORE server_vad Interrupted.
    for transcript_first in [false, true] {
        let (_dir, controller) = music_fixture_controller();
        let player = Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = household_session(true);
        session.push_ok(VoiceEvent::ResumeToken("warm-music-token".into()));
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, Some("en".into()))
            .unwrap();

        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "Play morning jazz.".into(),
        )));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "music-play-1".into(),
            name: "music".into(),
            arguments: json!({
                "action": "play",
                "provider": "youtube_music",
                "query": "Cozy Kitchen Jazz & Rain"
            }),
        });
        assert!(
            wait_until(DEADLINE, || {
                session.tool_response_count.load(Ordering::Acquire) == 1
            }),
            "music.play tool call must complete (transcript_first={transcript_first})"
        );

        if transcript_first {
            session.push_ok(VoiceEvent::InputTranscript("Singing lyric".into()));
            session.push_ok(VoiceEvent::Interrupted);
        } else {
            session.push_ok(VoiceEvent::Interrupted);
            session.push_ok(VoiceEvent::InputTranscript("La la la".into()));
        }

        let mut saw_interrupted = false;
        let mut saw_resume = false;
        let mut done = None;
        assert!(
            wait_until(DEADLINE, || {
                for ev in core_rx.try_iter() {
                    match ev {
                        CoreEvent::QuackVoiceInterrupted => saw_interrupted = true,
                        CoreEvent::QuackVoiceResumeListening => saw_resume = true,
                        CoreEvent::QuackVoiceDone { ok, .. } => done = Some(ok),
                        _ => {}
                    }
                }
                done.is_some()
            }),
            "uncorroborated server_vad Interrupted + lyric transcript during music silent-ack must close cleanly (transcript_first={transcript_first})"
        );
        assert_eq!(done, Some(true));
        assert!(
            !saw_interrupted,
            "music bleed must not reopen Listening via QuackVoiceInterrupted (transcript_first={transcript_first})"
        );
        assert!(
            !saw_resume,
            "CloseMicPreserveSession must not reopen follow-up listening after music starts"
        );
        assert_eq!(
            controller.runtime().ctx.sessions.resume_token().as_deref(),
            Some("warm-music-token")
        );
        assert_eq!(handle.completed_confirmed_turns(), 1);
        assert_eq!(handle.wake_outcome(), 1);
        let traces = controller.runtime().ctx.traces.recent(2);
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].status, "ok");
        assert_eq!(traces[0].wake_feedback, Some(WakeFeedbackKind::Confirmed));
    }
}

#[test]
fn music_play_local_barge_in_still_hears_stop_and_never_emits_rejected_fp() {
    // 1. A real local interruption ("not that one, stop") right after music starts must still
    //    cancel the silent-ack close, execute music.stop successfully, and stop playback.
    {
        let (_dir, controller) = music_fixture_controller();
        let player = Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = household_session(true);
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, Some("en".into()))
            .unwrap();

        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "Play morning jazz.".into(),
        )));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "music-play-local-1".into(),
            name: "music".into(),
            arguments: json!({
                "action": "play",
                "provider": "youtube_music",
                "query": "Cozy Kitchen Jazz & Rain"
            }),
        });
        assert!(wait_until(DEADLINE, || {
            session.tool_response_count.load(Ordering::Acquire) == 1
        }));

        handle.local_barge_in(&controller);
        session.push_ok(VoiceEvent::Interrupted);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "Not that one, stop the music.".into(),
        )));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "music-stop-local-1".into(),
            name: "music".into(),
            arguments: json!({ "action": "stop", "provider": "youtube_music" }),
        });
        assert!(
            wait_until(DEADLINE, || {
                session.tool_response_count.load(Ordering::Acquire) == 2
            }),
            "real local barge-in right after music starts must still hear and execute stop"
        );
        {
            let responses = session.tool_responses.lock().unwrap();
            assert_eq!(responses[1].0, "music-stop-local-1");
            assert_ne!(
                responses[1].2["ok"],
                json!(false),
                "stop receipt failed: {:?}",
                responses[1].2
            );
        }
        assert!(
            !controller.runtime().ctx.music.now_playing().playing,
            "music.stop must actually stop playback"
        );
        assert!(
            wait_until(DEADLINE, || {
                core_rx
                    .try_iter()
                    .any(|ev| matches!(ev, CoreEvent::QuackVoiceDone { ok: true, .. }))
            }),
            "follow-up music.stop must close cleanly"
        );
        assert!(handle.completed_confirmed_turns() >= 1);
        assert_eq!(handle.wake_outcome(), 1);
    }

    // 2. If a confirmed music.play turn is interrupted before TurnComplete and the barge-in turn
    //    then ends as `not_addressed`, the session must NEVER emit `rejected_fp` wake feedback.
    {
        let (_dir, controller) = music_fixture_controller();
        let player = Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = household_session(true);
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, Some("en".into()))
            .unwrap();

        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "Play morning jazz.".into(),
        )));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "music-play-fp-1".into(),
            name: "music".into(),
            arguments: json!({
                "action": "play",
                "provider": "youtube_music",
                "query": "Cozy Kitchen Jazz & Rain"
            }),
        });
        assert!(wait_until(DEADLINE, || {
            session.tool_response_count.load(Ordering::Acquire) == 1
        }));

        handle.local_barge_in(&controller);
        session.push_ok(VoiceEvent::Interrupted);
        assert!(
            wait_until(DEADLINE, || {
                controller.runtime().ctx.traces.recent(2).len() == 1
            }),
            "interrupted music.play turn must push its trace before follow-up closes"
        );
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "Never mind.".into(),
        )));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "end-not-addressed-1".into(),
            name: "conversation_end".into(),
            arguments: json!({ "reason": "not_addressed" }),
        });
        assert!(
            wait_until(DEADLINE, || {
                core_rx
                    .try_iter()
                    .any(|ev| matches!(ev, CoreEvent::QuackVoiceDone { .. }))
            }),
            "not_addressed follow-up turn must close cleanly"
        );
        assert!(
            handle.completed_confirmed_turns() >= 1,
            "interrupted succeeded music.play turn must count as a confirmed turn"
        );
        assert_eq!(
            handle.wake_outcome(),
            1,
            "confirmed music wake must keep wake_outcome=1 instead of rejected_fp (2)"
        );
        let traces = controller.runtime().ctx.traces.recent(4);
        assert!(
            traces
                .iter()
                .all(|t| t.wake_feedback != Some(WakeFeedbackKind::RejectedFp)),
            "confirmed music wake must never record rejected_fp in any trace: {traces:?}"
        );
        assert!(
            traces.iter().any(|t| {
                t.status == "interrupted" && t.wake_feedback == Some(WakeFeedbackKind::Confirmed)
            }),
            "interrupted music.play turn must stamp wake_feedback=confirmed: {traces:?}"
        );
    }

    // 3. Late ASR: music.play succeeds BEFORE InputTranscriptComplete arrives, and an explicit
    //    FalseWake override arrives afterward -> must STILL confirm and NEVER stamp RejectedFp.
    {
        let (_dir, controller) = music_fixture_controller();
        let player = Player::headless(48_000);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let mut session = ScriptedResultVoiceSession::new();
        session.absorbs_subturn = true;
        session.push_ok(VoiceEvent::SessionReady);
        let session = Arc::new(session);
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, Some("en".into()))
            .unwrap();

        session.push_ok(VoiceEvent::ToolCall {
            call_id: "music-play-late-asr".into(),
            name: "music".into(),
            arguments: json!({
                "action": "play",
                "provider": "youtube_music",
                "query": "Cozy Kitchen Jazz & Rain"
            }),
        });
        assert!(wait_until(DEADLINE, || {
            session.tool_response_count.load(Ordering::Acquire) == 1
        }));
        assert!(
            wait_until(DEADLINE, || handle.completed_confirmed_turns() >= 1),
            "succeeded music.play before late ASR must publish confirmed turn immediately"
        );
        assert_eq!(handle.wake_outcome(), 1);
        handle.mark_wake_rejected_fp();
        handle.cancel(&controller);
        controller.flush_telemetry_sync();
        assert_eq!(handle.wake_outcome(), 1);
        let traces = controller.runtime().ctx.traces.recent(4);
        assert!(
            traces
                .iter()
                .all(|t| t.wake_feedback != Some(WakeFeedbackKind::RejectedFp)),
            "override_kind=3 must never stamp RejectedFp after a confirmed domain tool: {traces:?}"
        );
    }

    // 4. Out-of-household ASR with a tool call must NOT confirm wake (raw transcript is classified
    //    before sanitization discards rejected text).
    {
        let (_dir, controller) = music_fixture_controller();
        let player = Player::headless(48_000);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let mut session = ScriptedResultVoiceSession::new();
        session.absorbs_subturn = true;
        session.push_ok(VoiceEvent::SessionReady);
        let session = Arc::new(session);
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, Some("en".into()))
            .unwrap();

        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "こんにちは、音楽をかけて".into(),
        )));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "music-play-ooh".into(),
            name: "music".into(),
            arguments: json!({
                "action": "play",
                "provider": "youtube_music",
                "query": "Cozy Kitchen Jazz & Rain"
            }),
        });
        assert!(wait_until(DEADLINE, || {
            session.tool_response_count.load(Ordering::Acquire) == 1
        }));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            handle.completed_confirmed_turns(),
            0,
            "out-of-household transcript must never confirm wake even if a tool succeeded"
        );
        handle.cancel(&controller);
        controller.flush_telemetry_sync();
    }
}

#[test]
fn music_play_local_barge_in_replays_onset_pcm_strictly_after_session_interrupt() {
    let (_dir, controller) = music_fixture_controller();
    let player = Player::headless(48_000);
    let (core_tx, core_rx) = std::sync::mpsc::channel();
    let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
    let session = Arc::new(ClearingInterruptVoice::new());
    controller.inject_qa_voice(session.clone());
    let handle = controller
        .start_live_voice_turn(player, core_tx, ui_tx, Some("en".into()))
        .unwrap();
    handle.enable_silent_ack_local_vad_gate();

    session.push(VoiceEvent::InputTranscriptComplete(Some(
        "Play morning jazz.".into(),
    )));
    session.push(VoiceEvent::ToolCall {
        call_id: "music-play-replay-1".into(),
        name: "music".into(),
        arguments: json!({
            "action": "play",
            "provider": "youtube_music",
            "query": "Cozy Kitchen Jazz & Rain"
        }),
    });
    assert!(wait_until(DEADLINE, || {
        session.tool_responses.lock().unwrap().len() == 1 && handle.is_silent_ack_closing()
    }));

    // Build 10 non-zero 20 ms onset frames (6,400 bytes) representing the start of `"Stop!"`.
    let onset_frames: Vec<audio::CaptureFrame> = (0..10u64)
        .map(|i| {
            let samples = vec![5_000i16; 320];
            audio::CaptureFrame {
                level: audio::Level::of(&samples),
                samples: samples.into(),
                index: i,
            }
        })
        .collect();
    assert!(
        handle.try_claim_silent_ack_local_barge_in(&controller, &onset_frames),
        "atomic local barge-in claim must succeed during closing window"
    );
    // A concurrent stale playback transcript arriving after Core claimed barge-in must NOT
    // clear ClaimedByLocalBargeIn or release the replay barrier prematurely before interrupt().
    session.push(VoiceEvent::InputTranscript("Stale lyric".into()));

    // Wait for `session.interrupt()` (which sleeps 25 ms and clears its capture buffer!) to run,
    // then verify all 6,400 bytes of non-zero onset speech survived strictly AFTER `interrupt()`.
    assert!(
        wait_until(DEADLINE, || {
            session.interrupt_count.load(Ordering::Acquire) == 1
                && session.non_zero_pcm_bytes() >= onset_frames.len() * 640
        }),
        "replayed barge-in onset speech must arrive strictly after session.interrupt() clears stale capture (interrupts={}, non_zero_bytes={})",
        session.interrupt_count.load(Ordering::Acquire),
        session.non_zero_pcm_bytes()
    );

    session.push(VoiceEvent::InputTranscriptComplete(Some("Stop!".into())));
    session.push(VoiceEvent::ToolCall {
        call_id: "music-stop-replay-1".into(),
        name: "music".into(),
        arguments: json!({ "action": "stop", "provider": "youtube_music" }),
    });
    assert!(wait_until(DEADLINE, || {
        session.tool_responses.lock().unwrap().len() == 2
    }));
    {
        let responses = session.tool_responses.lock().unwrap();
        assert_eq!(responses[1].0, "music-stop-replay-1");
        assert_ne!(responses[1].2["ok"], json!(false));
    }
    assert!(!controller.runtime().ctx.music.now_playing().playing);
    assert!(wait_until(DEADLINE, || {
        core_rx
            .try_iter()
            .any(|ev| matches!(ev, CoreEvent::QuackVoiceDone { ok: true, .. }))
    }));
}

#[test]
fn bare_wake_fragment_detector_matches_multilingual_wake_phrases_and_rejects_room_chatter() {
    for wake_only in [
        "Hey Quack",
        "Hey, Quack!",
        "Quack.",
        "quack quack",
        "היי קוואק",
        "היי־קוואק",
        "הֵיי קְוָואק!",
        "קוואק",
        "Эй Квак",
        "Квак!",
    ] {
        assert!(
            not_addressed::is_bare_wake_fragment(wake_only),
            "expected bare wake fragment for {wake_only:?}"
        );
    }
    for non_wake in [
        "",
        "   ",
        "Hey!",
        "היי",
        "Эй",
        "Pass the salt please",
        "תעביר את המלח",
        "Передай соль",
        "Hey Quack set a timer",
        "היי קוואק מה השעה",
    ] {
        assert!(
            !not_addressed::is_bare_wake_fragment(non_wake),
            "must NOT treat {non_wake:?} as a bare wake fragment"
        );
    }
}

#[test]
fn bare_wake_fragment_not_addressed_keeps_listening_once_while_ambient_false_wake_closes() {
    // 1. Positive (EN, HE, RU, plus Kitchen mixed EN wake -> HE request): a bare wake phrase
    //    dismissed as `not_addressed` on Turn 1 keeps listening once with a fresh window (`at: None`)
    //    and fulfills the user's immediately following request.
    for (wake_tail, question, reply, script) in [
        ("Hey Quack", "What time is it?", "It is noon.", TranscriptClass::En),
        ("Hey Quack.", "מה השעה?", "עכשיו צהריים.", TranscriptClass::He),
        ("היי קוואק", "מה השעה?", "עכשיו צהריים.", TranscriptClass::He),
        ("Эй Квак", "Который час?", "Сейчас полдень.", TranscriptClass::Ru),
    ] {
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

        session.push_ok(VoiceEvent::InputSpeechStarted);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(wake_tail.into())));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "wake-tail-na".into(),
            name: "conversation_end".into(),
            arguments: json!({ "reason": "not_addressed" }),
        });
        assert_eq!(
            receipt_for(&session, "wake-tail-na")["status"],
            "side_talk_ignored",
            "bare wake tail {wake_tail:?} must keep listening once"
        );
        session.push_ok(VoiceEvent::TurnComplete);
        assert!(
            wait_until(DEADLINE, || {
                core_rx.try_iter().any(|ev| {
                    matches!(
                        ev,
                        CoreEvent::QuackVoiceSideTalkIgnored {
                            dismissals: 1,
                            at: None,
                            ..
                        }
                    )
                })
            }),
            "bare wake tail {wake_tail:?} must resume with a fresh listening window (at: None)"
        );
        assert!(!session.is_closed(), "session must remain open for {wake_tail:?}");

        // Immediately following real request succeeds cleanly.
        session.push_ok(VoiceEvent::InputSpeechStarted);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(question.into())));
        session.push_ok(VoiceEvent::OutputTranscript(reply.into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![28u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);
        assert!(
            wait_until(DEADLINE, || {
                let _ = player.render_frames(MIXER_CHUNK_FRAMES, 2);
                controller.runtime().ctx.traces.recent(4).len() >= 2
            }),
            "follow-up request after bare wake tail must complete for {wake_tail:?} -> {question:?}"
        );
        let traces = controller.runtime().ctx.traces.recent(4);
        assert_eq!(traces[0].status, "ok");
        assert_eq!(traces[0].input_transcript_class, Some(script));
        assert!(traces[0].first_audio_ms.is_some());
        assert_eq!(traces[1].status, "not_addressed");
        assert!(drain_non_empty_captions(&ui_rx).iter().any(|c| c.contains(reply)));
        handle.cancel(&controller);
    }

    // 2. Negative control: ambient false wakes (room chatter or empty) still close immediately.
    for chatter in ["Pass the salt please.", "תעביר את המלח.", "Передай соль.", ""] {
        let (_dir, controller) = duck_sound_controller();
        configure_household_locale(&controller);
        let player = Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = household_session(true);
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, None)
            .unwrap();

        session.push_ok(VoiceEvent::InputSpeechStarted);
        if !chatter.is_empty() {
            session.push_ok(VoiceEvent::InputTranscriptComplete(Some(chatter.into())));
        } else {
            session.push_ok(VoiceEvent::InputSpeechEnded);
        }
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "ambient-na".into(),
            name: "conversation_end".into(),
            arguments: json!({ "reason": "not_addressed" }),
        });
        assert!(
            wait_until(DEADLINE, || {
                core_rx
                    .try_iter()
                    .any(|ev| matches!(ev, CoreEvent::QuackVoiceDone { .. }))
            }),
            "ambient false wake {chatter:?} must close immediately"
        );
        handle.cancel(&controller);
    }

    // 3. Bounded 1-shot guard: a second `not_addressed` before any confirmed turn closes cleanly.
    let (_dir, controller) = duck_sound_controller();
    configure_household_locale(&controller);
    let player = Player::headless(48_000);
    let (core_tx, core_rx) = std::sync::mpsc::channel();
    let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
    let session = household_session(true);
    controller.inject_qa_voice(session.clone());
    let handle = controller
        .start_live_voice_turn(player, core_tx, ui_tx, None)
        .unwrap();

    session.push_ok(VoiceEvent::InputSpeechStarted);
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some("Hey Quack".into())));
    session.push_ok(VoiceEvent::ToolCall {
        call_id: "wake-tail-1".into(),
        name: "conversation_end".into(),
        arguments: json!({ "reason": "not_addressed" }),
    });
    assert_eq!(receipt_for(&session, "wake-tail-1")["status"], "side_talk_ignored");
    session.push_ok(VoiceEvent::TurnComplete);
    assert!(wait_until(DEADLINE, || {
        core_rx
            .try_iter()
            .any(|ev| matches!(ev, CoreEvent::QuackVoiceSideTalkIgnored { .. }))
    }));

    session.push_ok(VoiceEvent::InputSpeechStarted);
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some("Hey Quack".into())));
    session.push_ok(VoiceEvent::ToolCall {
        call_id: "wake-tail-2".into(),
        name: "conversation_end".into(),
        arguments: json!({ "reason": "not_addressed" }),
    });
    assert!(
        wait_until(DEADLINE, || {
            core_rx
                .try_iter()
                .any(|ev| matches!(ev, CoreEvent::QuackVoiceDone { .. }))
        }),
        "second unconfirmed not_addressed must close instead of looping"
    );
    handle.cancel(&controller);
}

#[test]
fn hebrew_sound_repair_with_barge_in_replaces_wrong_sound_without_stale_leak() {
    let dir = tempfile::tempdir().unwrap();
    let packs_dir = dir.path().join("packs");
    for (name, rgb, amp) in [
        ("owl", [80u8, 120, 210, 255], 120i16),
        ("duck", [240u8, 200, 40, 255], 220i16),
    ] {
        std::fs::create_dir_all(packs_dir.join(name)).unwrap();
        image::RgbaImage::from_pixel(16, 16, image::Rgba(rgb))
            .save(packs_dir.join(format!("{name}/visual.png")))
            .unwrap();
        audio::wav::write_mono(
            &packs_dir.join(format!("{name}/{name}-take-1.wav")),
            24_000,
            &vec![amp; 36_000],
        )
        .unwrap();
    }
    let mut cfg = crate::config::Config::default();
    cfg.paths.state_dir = dir.path().display().to_string();
    let mut rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
    rt_cfg.packs_dir = Some(packs_dir);
    let controller =
        QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
    configure_household_locale(&controller);
    let player = Player::headless(48_000);
    let (core_tx, core_rx) = std::sync::mpsc::channel();
    let (ui_tx, ui_rx) = std::sync::mpsc::channel();
    let session = household_session(true);
    controller.inject_qa_voice(session.clone());
    let handle = controller
        .start_live_voice_turn(player.clone(), core_tx, ui_tx, Some("he".into()))
        .unwrap();

    // Turn 1: misunderstood Hebrew request starts a competing "owl" Sound Pack, then user barges in.
    session.push_ok(VoiceEvent::InputSpeechStarted);
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some("תשמיע צליל של ברווז".into())));
    session.push_ok(VoiceEvent::ToolCall {
        call_id: "wrong-owl".into(),
        name: "sounds".into(),
        arguments: json!({ "action": "play", "subject": "owl", "lang": "he" }),
    });
    assert!(wait_until(DEADLINE, || {
        session.tool_response_count.load(Ordering::Acquire) == 1
    }));
    let owl_id = controller
        .runtime()
        .ctx
        .sounds
        .active()
        .expect("competing owl sound active")
        .presentation_id;
    session.push_ok(VoiceEvent::OutputTranscript("הנה ינשוף.".into()));
    session.push_ok(VoiceEvent::AudioPcm24k(vec![19u8; 4_800]));
    assert!(wait_until(DEADLINE, || {
        let _ = player.render_frames(MIXER_CHUNK_FRAMES, 2);
        !drain_non_empty_captions(&ui_rx).is_empty()
    }));

    handle.local_barge_in(&controller);
    assert!(wait_until(DEADLINE, || {
        session.interrupt_calls.load(Ordering::Acquire) == 1
    }));
    // Inject delayed stale caption + PCM from the interrupted turn before Interrupted lands.
    session.push_ok(VoiceEvent::OutputTranscript("הנה ינשוף ישן.".into()));
    session.push_ok(VoiceEvent::AudioPcm24k(vec![7u8; 4_800]));
    session.push_ok(VoiceEvent::Interrupted);

    // Turn 2: Hebrew repair request cleanly replaces "owl" with the "duck" Sound Pack.
    session.push_ok(VoiceEvent::InputSpeechStarted);
    session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
        "לא, תשמיע צליל של ברווז".into(),
    )));
    session.push_ok(VoiceEvent::ToolCall {
        call_id: "repair-duck".into(),
        name: "sounds".into(),
        arguments: json!({ "action": "play", "subject": "duck", "lang": "he" }),
    });
    assert!(wait_until(DEADLINE, || {
        session.tool_response_count.load(Ordering::Acquire) == 2
    }));
    let duck_id = controller
        .runtime()
        .ctx
        .sounds
        .active()
        .expect("repaired duck sound active")
        .presentation_id;
    assert_ne!(duck_id, owl_id, "repair must install a distinct replacement presentation");
    session.push_ok(VoiceEvent::OutputTranscript("הנה ברווז.".into()));
    session.push_ok(VoiceEvent::AudioPcm24k(vec![29u8; 4_800]));
    session.push_ok(VoiceEvent::TurnComplete);
    drain_leadin_to_sound_boundary(&controller, &player, 2, duck_id, "hebrew repair");
    play_and_drain_sound_pack(&controller, &player, duck_id, "hebrew repair");
    let captions = drain_non_empty_captions(&ui_rx);
    assert!(
        captions.iter().all(|c| !c.contains("ינשוף ישן")),
        "delayed stale caption must never reach UI after barge-in: {captions:?}"
    );
    assert!(
        captions.iter().any(|c| c.contains("הנה ברווז")),
        "repaired Hebrew sound lead-in must render cleanly: {captions:?}"
    );
    let traces = controller.runtime().ctx.traces.recent(3);
    assert!(
        traces[0].suppressed_audio_chunks >= 1,
        "delayed stale audio chunk from competing sound must be suppressed"
    );
    let _ = core_rx.try_iter().count();
    handle.cancel(&controller);
}
