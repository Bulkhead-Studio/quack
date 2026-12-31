// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Core-level interaction regression tests covering:
//! 1. Music `CloseMicPreserveSession` silent-ack keeping the mic closed on music bleed alone
//!    (in both interrupt-first and transcript-first orders), preserving and replaying genuine
//!    human speech onset strictly after `session.interrupt()`, and preventing immediate
//!    Stop/FalseWake (even with late ASR) from emitting `RejectedFalseWake`.
//! 2. `on_local_barge_in` and `on_quack_wake` switching to `Phase::Listening` + `MicMode::Stream`
//!    without waiting on a persistence write lock, preserving detection -> rejection ordering,
//!    and flushing live-turn traces (including cancellation mid-`session.close()` and `Core::drop`
//!    inside a Tokio runtime) and wake telemetry cleanly on immediate shutdown.
//! 3. Strictly one-shot bounded local-EOS grace keeping locally confirmed speech (including short
//!    crisp commands) alive past `listen_deadline`, failing closed when Silero is absent, and
//!    ensuring silence, short clinks, earlier-speech-then-transient, and music close on time.

use std::collections::VecDeque;
use std::ffi::CString;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc::Receiver;

use quack_agent::trace::{
    ActiveTurnTimer, ToolTraceEntry, TraceStore, WakeTelemetryEvent, WakeTelemetryStore,
};
use quack_agent::voice::{VoiceEvent, VoiceSession};
use serde_json::json;

use super::*;

fn spawn_evening_core(
    allow_media_fixtures: bool,
) -> (
    tempfile::TempDir,
    Core,
    Receiver<CoreEvent>,
    Receiver<UiCommand>,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = crate::config::Config::default();
    config.paths.state_dir = dir.path().display().to_string();
    config.audio.backend = "null".into();
    let mut rt_cfg = quack_agent::QuackRuntimeConfig::new(dir.path().to_path_buf());
    rt_cfg.allow_media_fixtures = allow_media_fixtures;
    let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
        &config,
        Some(rt_cfg),
    )
    .unwrap();
    quack.set_qa_close_on_terminal_turn(true);
    let (core_tx, core_rx) = std::sync::mpsc::channel();
    let (ui, ui_rx) = std::sync::mpsc::channel();
    let core = Core::new(
        CoreConfig {
            aec_enabled: true,
            ..Default::default()
        },
        Deps {
            player: audio::Player::headless(48_000),
            ui,
            mic: Arc::new(MicControl::default()),
            audio: None,
            timers: Timers::in_memory(),
            alarms: Alarms::in_memory(),
            settings: None,
            volume: None,
            wake_stats: Arc::new(Mutex::new(None)),
            stop_flag: None,
            music: None,
        },
        quack,
        core_tx,
    );
    (dir, core, core_rx, ui_rx)
}

fn load_wav_16k(name: &str) -> Vec<i16> {
    let wav_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(name);
    hound::WavReader::open(&wav_path)
        .unwrap_or_else(|e| panic!("open fixture {name}: {e}"))
        .samples::<i16>()
        .map(Result::unwrap)
        .collect()
}

fn capture_frame(index: u64, samples: Vec<i16>) -> CaptureFrame {
    CaptureFrame {
        level: audio::Level::of(&samples),
        samples: samples.into(),
        index,
    }
}

/// Deterministic synthetic instrumental chord + bass pulse at ~`-18 dBFS` (no human speech).
fn synthetic_music_frame(index: u64) -> CaptureFrame {
    let mut samples = Vec::with_capacity(320);
    let base_t = (index as usize) * 320;
    for i in 0..320 {
        let t = (base_t + i) as f32 / 16_000.0;
        let chord = 0.35 * (2.0 * std::f32::consts::PI * 261.63 * t).sin()
            + 0.30 * (2.0 * std::f32::consts::PI * 329.63 * t).sin()
            + 0.25 * (2.0 * std::f32::consts::PI * 392.00 * t).sin()
            + 0.20 * (2.0 * std::f32::consts::PI * 130.81 * t).sin();
        let env = 0.85 + 0.15 * (2.0 * std::f32::consts::PI * 2.0 * t).sin();
        samples.push((chord * env * 4_200.0).clamp(-32767.0, 32767.0) as i16);
    }
    capture_frame(index, samples)
}

/// Short sharp ceramic/household clink (`60 ms` = `3 × 20 ms`, strictly `< 120 ms`).
fn synthetic_clink_frame(index: u64, frame_in_burst: usize) -> CaptureFrame {
    let mut samples = Vec::with_capacity(320);
    for i in 0..320 {
        let sample_idx = frame_in_burst * 320 + i;
        let t = sample_idx as f32 / 16_000.0;
        let decay = (-t * 75.0).exp();
        let sig = (2.0 * std::f32::consts::PI * 2_650.0 * t).sin()
            + 0.65 * (2.0 * std::f32::consts::PI * 5_180.0 * t).sin();
        samples.push((sig * decay * 9_500.0).clamp(-32767.0, 32767.0) as i16);
    }
    capture_frame(index, samples)
}

fn find_single_rotated_jsonl(dir: &Path, stem: &str) -> PathBuf {
    let prefix = format!("{stem}-");
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".jsonl"))
        })
        .unwrap_or_else(|| panic!("expected rotated {stem}-YYYY-MM-DD.jsonl in {}", dir.display()))
}

/// Replaces `path` with a POSIX FIFO so `append_jsonl_0600`'s `OpenOptions::open` blocks
/// deterministically while holding `persist_lock` until `unblock()` (or `Drop`) opens a reader.
/// An optional bounded watchdog guarantees a pre-fix build fails cleanly instead of hanging.
struct BlockingFifo {
    path: PathBuf,
    unblocked: Arc<AtomicBool>,
    watchdog_cancel: Arc<AtomicBool>,
    watchdog_fired: Arc<AtomicBool>,
    watchdog: Option<std::thread::JoinHandle<()>>,
}

impl BlockingFifo {
    fn create(path: PathBuf) -> Self {
        let _ = std::fs::remove_file(&path);
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo({}) failed", path.display());
        Self {
            path,
            unblocked: Arc::new(AtomicBool::new(false)),
            watchdog_cancel: Arc::new(AtomicBool::new(false)),
            watchdog_fired: Arc::new(AtomicBool::new(false)),
            watchdog: None,
        }
    }

    fn arm_watchdog(&mut self, after: Duration) {
        let path = self.path.clone();
        let unblocked = Arc::clone(&self.unblocked);
        let cancel = Arc::clone(&self.watchdog_cancel);
        let fired = Arc::clone(&self.watchdog_fired);
        self.watchdog = Some(std::thread::spawn(move || {
            let deadline = Instant::now() + after;
            while Instant::now() < deadline {
                if cancel.load(Ordering::Acquire) || unblocked.load(Ordering::Acquire) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            if !cancel.load(Ordering::Acquire) && !unblocked.load(Ordering::Acquire) {
                fired.store(true, Ordering::Release);
                Self::unblock_path(&path, &unblocked);
            }
        }));
    }

    fn watchdog_fired(&self) -> bool {
        self.watchdog_fired.load(Ordering::Acquire)
    }

    fn unblock_path(path: &Path, flag: &AtomicBool) {
        if flag.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut reader = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .ok();
        let _ = std::fs::remove_file(path);
        if let Some(ref mut file) = reader {
            let mut buf = [0u8; 4096];
            let deadline = Instant::now() + Duration::from_millis(250);
            while Instant::now() < deadline {
                match file.read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        }
    }

    fn unblock(&mut self) {
        self.watchdog_cancel.store(true, Ordering::Release);
        Self::unblock_path(&self.path, &self.unblocked);
        if let Some(handle) = self.watchdog.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for BlockingFifo {
    fn drop(&mut self) {
        self.unblock();
    }
}

fn wait_until_core(deadline: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + deadline;
    while Instant::now() < end {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    pred()
}

fn whisper_wake_detection() -> wakeword::WakeDetection {
    wakeword::WakeDetection {
        id: "hey_quack".into(),
        phrase: "Hey Quack".into(),
        engine: wakeword::WakeEngineKind::WhisperWake,
        score: 0.91,
        threshold: 0.55,
        language_hint: Some("en".into()),
        at: Duration::from_secs(1),
        at_samples: 16_000,
    }
}

fn sound_pack_playing_trace(turn_id: u64) -> quack_agent::trace::TurnTrace {
    let mut timer = ActiveTurnTimer::start(turn_id, turn_id);
    timer.trace.tools.push(ToolTraceEntry {
        tool: "sounds.play".into(),
        principal: "family_voice".into(),
        action_summary: Some("animal".into()),
        status: Some("playing".into()),
        error_code: None,
        started_ms: 120,
        duration_ms: 18,
        ok: true,
    });
    timer.finish("ok")
}

/// Scripted voice transport whose `close()` sleeps deliberately and publishes `in_close`, so
/// shutdown tests verify `Core::drop` bounds mid-`close()` cancellation and synchronizes with
/// the active voice task both outside and inside an entered Tokio runtime.
struct DelayedCloseVoice {
    close_delay: Duration,
    end_immediately: bool,
    sent_ready: AtomicBool,
    in_close: AtomicBool,
}

impl DelayedCloseVoice {
    fn new(close_delay: Duration, end_immediately: bool) -> Self {
        Self {
            close_delay,
            end_immediately,
            sent_ready: AtomicBool::new(false),
            in_close: AtomicBool::new(false),
        }
    }
}

#[async_trait::async_trait]
impl VoiceSession for DelayedCloseVoice {
    fn backend_name(&self) -> &'static str {
        "delayed-close-qa"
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
    async fn interrupt(&self) -> Result<(), String> {
        Ok(())
    }
    async fn send_tool_response(&self, _: &str, _: &str, _: serde_json::Value) -> Result<(), String> {
        Ok(())
    }
    async fn next_event(&self, timeout: Duration) -> Result<Option<VoiceEvent>, String> {
        if !self.sent_ready.swap(true, Ordering::AcqRel) {
            return Ok(Some(VoiceEvent::SessionReady));
        }
        if self.end_immediately {
            return Ok(None);
        }
        tokio::time::sleep(timeout).await;
        Ok(None)
    }
    async fn close(&self) -> Result<(), String> {
        self.in_close.store(true, Ordering::Release);
        tokio::time::sleep(self.close_delay).await;
        Ok(())
    }
}

/// Transport mirroring `voice_modular.rs`: `interrupt()` clears its buffered capture PCM after a
/// brief async delay so Core tests prove barge-in onset speech survives transport cancellation.
struct ClearingInterruptCoreVoice {
    events: Mutex<VecDeque<VoiceEvent>>,
    notify: tokio::sync::Notify,
    captured_pcm: Mutex<Vec<u8>>,
    interrupt_count: AtomicUsize,
    tool_responses: Mutex<Vec<(String, serde_json::Value)>>,
}

impl ClearingInterruptCoreVoice {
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

    fn responses(&self) -> Vec<(String, serde_json::Value)> {
        self.tool_responses.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl VoiceSession for ClearingInterruptCoreVoice {
    fn backend_name(&self) -> &'static str {
        "clearing-interrupt-core-qa"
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
        _call_id: &str,
        name: &str,
        response: serde_json::Value,
    ) -> Result<(), String> {
        self.tool_responses
            .lock()
            .unwrap()
            .push((name.to_string(), response));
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
fn evening_1_music_silent_ack_blocks_music_bleed_but_lets_real_voice_through() {
    // Subcase A: music plays on AudioRail::Media and transcript-first + server_vad Interrupted
    // arrive (even before Core processes any monitoring frame!) -> Core keeps the mic closed,
    // never leaks unconfirmed music PCM, and sends Confirmed wake feedback.
    {
        let (_dir, mut core, core_rx, _ui_rx) = spawn_evening_core(true);
        let session = Arc::new(crate::quack_qa::ScriptedVoice::default());
        session.push(VoiceEvent::SessionReady);
        session.push(VoiceEvent::ResumeToken("warm-core-music".into()));
        core.quack.inject_qa_voice(session.clone());

        core.handle(CoreEvent::QuackWakeDetected(whisper_wake_detection()));
        assert_eq!(core.phase, Phase::Listening);
        // Drain the default soft wake chime on AudioRail::Cue as hardware playback does while
        // the user speaks, so only AudioRail::Media is audible when music starts below.
        for _ in 0..60 {
            core.d.player.render_frames(480, 1);
        }
        assert!(core.d.player.non_media_output_rms_dbfs() <= -55.0);

        session.push(VoiceEvent::InputTranscriptComplete(Some(
            "Play morning jazz.".into(),
        )));
        session.push(VoiceEvent::ToolCall {
            call_id: "core-music-1".into(),
            name: "music".into(),
            arguments: json!({
                "action": "play",
                "provider": "youtube_music",
                "query": "Cozy Kitchen Jazz & Rain"
            }),
        });
        assert!(
            wait_until_core(Duration::from_secs(4), || {
                while let Ok(ev) = core_rx.try_recv() {
                    core.handle(ev);
                }
                core.phase == Phase::Thinking && session.responses().len() == 1
            }),
            "music.play must transition Core to Thinking and answer the tool call"
        );

        // Transcript-first playback bleed arriving BEFORE Core processes a single music frame!
        session.push(VoiceEvent::InputTranscript("Singing melody".into()));
        session.push(VoiceEvent::Interrupted);

        let music_clip = Arc::new(audio::Clip {
            samples: vec![6_000i16; 9_600],
        });
        core.d.player.play_on_rail(&music_clip, audio::AudioRail::Media);
        core.d.player.render_frames(480, 1);
        for idx in 0..15u64 {
            core.handle(CoreEvent::MicFrame {
                frame: synthetic_music_frame(idx),
                wake_preroll: false,
            });
        }
        assert_eq!(
            core.phase,
            Phase::Thinking,
            "music bleed alone must not trigger local silent-ack barge-in"
        );

        let mut reopened_listening = false;
        assert!(
            wait_until_core(Duration::from_secs(4), || {
                while let Ok(ev) = core_rx.try_recv() {
                    if matches!(
                        ev,
                        CoreEvent::QuackVoiceInterrupted | CoreEvent::QuackVoiceResumeListening
                    ) {
                        reopened_listening = true;
                    }
                    core.handle(ev);
                }
                core.phase == Phase::Home && core.quack_voice.is_none()
            }),
            "music alone must close cleanly to Phase::Home instead of reopening the mic"
        );
        assert!(
            !reopened_listening,
            "music bleed must never reopen Listening via QuackVoiceInterrupted"
        );
        assert_eq!(core.d.mic.mode(), MicMode::Wake);
        let feedback = core.d.mic.take_wake_feedback();
        assert!(
            feedback
                .iter()
                .any(|f| matches!(f, wakeword::WakeFeedback::Confirmed { .. })),
            "confirmed music wake must emit Confirmed wake feedback: {feedback:?}"
        );
        assert!(
            feedback
                .iter()
                .all(|f| !matches!(f, wakeword::WakeFeedback::RejectedFalseWake { .. })),
            "confirmed music wake must never emit RejectedFalseWake: {feedback:?}"
        );
    }

    // Subcase B: real human speech right after music starts is confirmed by local RoomVad inside
    // the 600 ms close window, replays the triggering onset speech strictly AFTER
    // `session.interrupt()` clears stale capture, and executes music.stop cleanly.
    {
        let (_dir, mut core, core_rx, _ui_rx) = spawn_evening_core(true);
        let session = Arc::new(ClearingInterruptCoreVoice::new());
        core.quack.inject_qa_voice(session.clone());

        core.handle(CoreEvent::QuackWakeDetected(whisper_wake_detection()));
        assert_eq!(core.phase, Phase::Listening);
        // Drain the default soft wake chime on AudioRail::Cue as hardware playback does while
        // the user speaks, so only AudioRail::Media is audible when music starts below.
        for _ in 0..60 {
            core.d.player.render_frames(480, 1);
        }
        assert!(core.d.player.non_media_output_rms_dbfs() <= -55.0);

        session.push(VoiceEvent::InputTranscriptComplete(Some(
            "Play morning jazz.".into(),
        )));
        session.push(VoiceEvent::ToolCall {
            call_id: "core-music-2".into(),
            name: "music".into(),
            arguments: json!({
                "action": "play",
                "provider": "youtube_music",
                "query": "Cozy Kitchen Jazz & Rain"
            }),
        });
        assert!(wait_until_core(Duration::from_secs(4), || {
            while let Ok(ev) = core_rx.try_recv() {
                core.handle(ev);
            }
            core.phase == Phase::Thinking && session.responses().len() == 1
        }));
        std::thread::sleep(Duration::from_millis(15));

        let music_clip = Arc::new(audio::Clip {
            samples: vec![6_000i16; 9_600],
        });
        core.d.player.play_on_rail(&music_clip, audio::AudioRail::Media);
        core.d.player.render_frames(480, 1);

        // Feed <= 560 ms (28 × 20 ms) of real human speech — strictly within the 600 ms close window.
        let speech = load_wav_16k("e2e-okay-alfred-what-time.wav");
        let active_start = speech
            .windows(320)
            .position(|w| audio::Level::of(w).rms_dbfs > -24.0)
            .unwrap();
        for (i, chunk) in speech[active_start..].chunks_exact(320).take(28).enumerate() {
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(i as u64, chunk.to_vec()),
                wake_preroll: false,
            });
            if core.phase == Phase::Listening {
                break;
            }
        }
        assert_eq!(
            core.phase,
            Phase::Listening,
            "real human speech within 560 ms after music starts must reopen Listening"
        );
        assert_eq!(core.d.mic.mode(), MicMode::Stream);
        assert!(core.quack_voice.is_some());

        // Verify the speech onset PCM survived strictly AFTER `session.interrupt()` cleared capture.
        assert!(
            wait_until_core(Duration::from_secs(4), || {
                session.interrupt_count.load(Ordering::Acquire) == 1
                    && session.non_zero_pcm_bytes() >= 640 * 4
            }),
            "triggering barge-in speech onset must be replayed strictly after session.interrupt() clears stale capture (interrupts={}, non_zero_bytes={})",
            session.interrupt_count.load(Ordering::Acquire),
            session.non_zero_pcm_bytes()
        );

        session.push(VoiceEvent::InputTranscriptComplete(Some(
            "Not that one, stop the music.".into(),
        )));
        session.push(VoiceEvent::ToolCall {
            call_id: "core-music-stop-2".into(),
            name: "music".into(),
            arguments: json!({ "action": "stop", "provider": "youtube_music" }),
        });
        assert!(
            wait_until_core(Duration::from_secs(4), || {
                while let Ok(ev) = core_rx.try_recv() {
                    core.handle(ev);
                }
                session.responses().len() == 2
            }),
            "interrupted music turn must execute the user's follow-up stop command"
        );
        let responses = session.responses();
        assert_ne!(
            responses[1].1["ok"],
            json!(false),
            "stop failed: {:?}",
            responses[1]
        );
        assert!(
            !core.quack.runtime().ctx.music.now_playing().playing,
            "follow-up music.stop must stop playback"
        );
        core.handle(CoreEvent::Ui(UiEvent::Stop));
    }

    // Subcase C: immediate Stop or FalseWake (< 4 s) right after music.play succeeds — EVEN WITH
    // LATE ASR (no InputTranscriptComplete yet!) — MUST emit Confirmed, never RejectedFalseWake.
    for ui_ev in [UiEvent::Stop, UiEvent::FalseWake] {
        let (_dir, mut core, core_rx, _ui_rx) = spawn_evening_core(true);
        let session = Arc::new(crate::quack_qa::ScriptedVoice::default());
        session.push(VoiceEvent::SessionReady);
        core.quack.inject_qa_voice(session.clone());

        core.handle(CoreEvent::QuackWakeDetected(whisper_wake_detection()));
        // Deliberately omit InputTranscriptComplete to reproduce late ASR!
        session.push(VoiceEvent::ToolCall {
            call_id: "core-music-imm-stop".into(),
            name: "music".into(),
            arguments: json!({
                "action": "play",
                "provider": "youtube_music",
                "query": "Cozy Kitchen Jazz & Rain"
            }),
        });
        assert!(wait_until_core(Duration::from_secs(4), || {
            while let Ok(ev) = core_rx.try_recv() {
                core.handle(ev);
            }
            session.responses().len() == 1
                && core
                    .quack_voice
                    .as_ref()
                    .is_some_and(|h| h.completed_confirmed_turns() >= 1)
        }));

        core.handle(CoreEvent::Ui(ui_ev.clone()));
        let feedback = core.d.mic.take_wake_feedback();
        assert!(
            feedback
                .iter()
                .any(|f| matches!(f, wakeword::WakeFeedback::Confirmed { .. })),
            "immediate {ui_ev:?} after late-ASR music.play must still emit Confirmed: {feedback:?}"
        );
        assert!(
            feedback
                .iter()
                .all(|f| !matches!(f, wakeword::WakeFeedback::RejectedFalseWake { .. })),
            "immediate {ui_ev:?} after late-ASR music.play must never emit RejectedFalseWake: {feedback:?}"
        );
    }
}

#[test]
fn evening_2_local_barge_in_and_wake_switch_to_listening_without_blocking_on_disk_io() {
    // Subcase A: on_local_barge_in switches to Listening + MicMode::Stream immediately while
    // another writer actively holds TracePersist::persist_lock inside disk I/O (verified via a
    // second probe thread waiting on persist_lock + asserting the safety watchdog never fires).
    {
        let (dir, mut core, _core_rx, ui_rx) = spawn_evening_core(false);
        let traces = Arc::clone(&core.quack.runtime().ctx.traces);
        traces.push(sound_pack_playing_trace(101));
        traces.flush_sync();

        let trace_daily_path = find_single_rotated_jsonl(dir.path(), "voice-traces");
        let mut fifo = BlockingFifo::create(trace_daily_path);
        fifo.arm_watchdog(Duration::from_millis(600));

        let traces_holder = Arc::clone(&traces);
        let holder_thread = std::thread::spawn(move || {
            traces_holder.push(ActiveTurnTimer::start(102, 102).finish("ok"));
        });
        assert!(wait_until_core(Duration::from_secs(2), || {
            traces.recent(4).len() == 2
        }));

        // Spawn a probe blocked on persist_lock to prove the write lock is actively held.
        let probe_done = Arc::new(AtomicBool::new(false));
        let probe_flag = Arc::clone(&probe_done);
        let traces_probe = Arc::clone(&traces);
        let probe_thread = std::thread::spawn(move || {
            traces_probe.flush_sync();
            probe_flag.store(true, Ordering::Release);
        });
        std::thread::sleep(Duration::from_millis(35));
        assert!(
            !probe_done.load(Ordering::Acquire),
            "persist_lock must be actively held by the FIFO writer before testing contention"
        );

        let session = Arc::new(crate::quack_qa::ScriptedVoice::default());
        session.push(VoiceEvent::SessionReady);
        core.quack.inject_qa_voice(session);
        core.start_conversation(VoiceTrigger::Talk, Some("en".into()), None);
        core.handle(CoreEvent::QuackVoiceThinking);
        core.handle(CoreEvent::QuackSoundStarted(SourceId(42)));
        assert_eq!(core.phase, Phase::Speaking);
        assert!(core.duplex.is_media_playing());
        while ui_rx.try_recv().is_ok() {}

        let started = Instant::now();
        core.handle(CoreEvent::LocalBargeIn {
            peak_prob: 0.96,
            sustained_ms: 280,
        });
        let elapsed = started.elapsed();

        assert!(
            !fifo.watchdog_fired(),
            "safety watchdog fired — on_local_barge_in blocked on trace persistence"
        );
        assert!(
            elapsed < Duration::from_millis(200),
            "on_local_barge_in stalled for {elapsed:?} while trace disk write held persist_lock"
        );
        assert!(
            !probe_done.load(Ordering::Acquire),
            "on_local_barge_in must return while persist_lock is still held by the blocked writer"
        );
        assert_eq!(core.phase, Phase::Listening);
        assert_eq!(core.d.mic.mode(), MicMode::Stream);
        assert!(
            ui_rx
                .try_iter()
                .any(|cmd| matches!(cmd, UiCommand::View(Phase::Listening))),
            "UI must transition to Listening immediately without waiting on trace persistence"
        );

        let read_start = Instant::now();
        let recent = traces.recent(4);
        assert!(
            read_start.elapsed() < Duration::from_millis(100),
            "traces.recent() blocked on lock held during disk write"
        );
        assert!(
            recent
                .iter()
                .any(|t| t.turn_id == 101 && t.sound_pack_barge_in),
            "in-memory Sound Pack barge-in tag must be immediately visible: {recent:?}"
        );

        fifo.unblock();
        holder_thread.join().unwrap();
        probe_thread.join().unwrap();
        assert!(probe_done.load(Ordering::Acquire));
        core.handle(CoreEvent::Ui(UiEvent::Stop));
        drop(core);

        let on_disk = TraceStore::load_jsonl(&dir.path().join("voice-traces.jsonl"), 0).unwrap();
        assert!(
            on_disk
                .iter()
                .any(|t| t.turn_id == 101 && t.sound_pack_barge_in),
            "tagged sound_pack_barge_in trace must be persisted to voice-traces.jsonl after stop"
        );
    }

    // Subcase B: on_quack_wake switches to Listening + MicMode::Stream immediately while
    // WakeTelemetryPersist::persist_lock is actively held by a blocked disk write.
    {
        let (dir, mut core, _core_rx, ui_rx) = spawn_evening_core(false);
        let wake_store = Arc::clone(&core.quack.runtime().ctx.wake_telemetry);
        wake_store.push(WakeTelemetryEvent::new("wake_seed"));
        wake_store.flush_sync();

        let wake_daily_path = find_single_rotated_jsonl(dir.path(), "wake-telemetry");
        let mut fifo = BlockingFifo::create(wake_daily_path);
        fifo.arm_watchdog(Duration::from_millis(600));

        let wake_holder = Arc::clone(&wake_store);
        let holder_thread = std::thread::spawn(move || {
            wake_holder.push(WakeTelemetryEvent::new("wake_in_flight"));
        });
        assert!(wait_until_core(Duration::from_secs(2), || {
            wake_store.total_events() >= 2
        }));

        let probe_done = Arc::new(AtomicBool::new(false));
        let probe_flag = Arc::clone(&probe_done);
        let wake_probe = Arc::clone(&wake_store);
        let probe_thread = std::thread::spawn(move || {
            wake_probe.flush_sync();
            probe_flag.store(true, Ordering::Release);
        });
        std::thread::sleep(Duration::from_millis(35));
        assert!(!probe_done.load(Ordering::Acquire));

        let session = Arc::new(crate::quack_qa::ScriptedVoice::default());
        session.push(VoiceEvent::SessionReady);
        core.quack.inject_qa_voice(session);
        while ui_rx.try_recv().is_ok() {}

        let started = Instant::now();
        core.handle(CoreEvent::QuackWakeDetected(whisper_wake_detection()));
        let elapsed = started.elapsed();

        assert!(!fifo.watchdog_fired());
        assert!(
            elapsed < Duration::from_millis(200),
            "on_quack_wake stalled for {elapsed:?} while wake-telemetry disk write held persist_lock"
        );
        assert!(
            !probe_done.load(Ordering::Acquire),
            "on_quack_wake must return while persist_lock is still held"
        );
        assert_eq!(core.phase, Phase::Listening);
        assert_eq!(core.d.mic.mode(), MicMode::Stream);
        assert!(
            ui_rx
                .try_iter()
                .any(|cmd| matches!(cmd, UiCommand::View(Phase::Listening))),
            "UI must enter Listening immediately on wake without waiting on wake-telemetry write"
        );

        let read_start = Instant::now();
        let recent = wake_store.recent(4);
        assert!(
            read_start.elapsed() < Duration::from_millis(100),
            "wake_telemetry.recent() blocked on lock held during disk write"
        );
        assert!(
            recent.iter().any(|e| e.kind == "wake_detected"),
            "wake_detected event must be recorded in memory: {recent:?}"
        );

        fifo.unblock();
        holder_thread.join().unwrap();
        probe_thread.join().unwrap();
        assert!(probe_done.load(Ordering::Acquire));
        core.handle(CoreEvent::Ui(UiEvent::Stop));
    }
}

#[test]
fn evening_2_traces_and_wake_telemetry_survive_immediate_shutdown_in_order() {
    // 1. Chronological traces, barge-in tag, live turn with delayed session.close(), and
    //    chronological wake events all survive immediate Core::drop — EVEN when Core::drop is
    //    invoked inside an entered Tokio runtime — across BOTH active and daily rotated JSONL.
    {
        let (dir, mut core, _core_rx, _ui_rx) = spawn_evening_core(false);
        let traces_path = core.quack.runtime().ctx.traces.jsonl_path().unwrap().to_path_buf();
        let wake_path = core
            .quack
            .runtime()
            .ctx
            .wake_telemetry
            .jsonl_path()
            .unwrap()
            .to_path_buf();

        {
            let rt_handle = core.quack.tokio_handle();
            let _rt = rt_handle.enter();
            core.quack
                .runtime()
                .ctx
                .traces
                .push(ActiveTurnTimer::start(201, 201).finish("ok"));
            core.quack
                .runtime()
                .ctx
                .traces
                .push(sound_pack_playing_trace(202));
            core.quack
                .runtime()
                .ctx
                .traces
                .push(ActiveTurnTimer::start(203, 203).finish("ok"));
        }

        let delayed = Arc::new(DelayedCloseVoice::new(Duration::from_millis(150), false));
        core.quack.inject_qa_voice(delayed);
        core.start_conversation(VoiceTrigger::Talk, Some("en".into()), None);
        let live_turn_id = core.quack_voice.as_ref().unwrap().turn_id();
        core.handle(CoreEvent::QuackVoiceThinking);
        core.handle(CoreEvent::QuackSoundStarted(SourceId(77)));
        core.handle(CoreEvent::LocalBargeIn {
            peak_prob: 0.94,
            sustained_ms: 260,
        });
        assert_eq!(core.phase, Phase::Listening);

        core.handle(CoreEvent::QuackVoiceThinking);
        for score in [0.61f32, 0.72, 0.83, 0.94] {
            let mut det = whisper_wake_detection();
            det.score = score;
            core.handle(CoreEvent::QuackWakeDetected(det));
        }

        // Drop Core while inside an entered Tokio runtime handle to prove Condvar waiting works
        // cleanly inside Tokio contexts too (never skipped).
        let outer_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _outer_guard = outer_rt.enter();
        drop(core);

        let saved_traces = TraceStore::load_jsonl(&traces_path, 0).unwrap();
        let saved_ids: Vec<u64> = saved_traces
            .iter()
            .map(|t| t.turn_id)
            .filter(|id| (201..=203).contains(id))
            .collect();
        assert_eq!(
            saved_ids,
            vec![201, 202, 203],
            "traces must not be lost or reordered on immediate shutdown"
        );
        assert!(
            saved_traces
                .iter()
                .find(|t| t.turn_id == 202)
                .is_some_and(|t| t.sound_pack_barge_in),
            "local barge-in tag on turn 202 must survive immediate shutdown"
        );
        assert!(
            saved_traces.iter().any(|t| t.turn_id == live_turn_id),
            "active live turn trace ({live_turn_id}) with delayed session.close() must survive shutdown: {saved_traces:?}"
        );
        let daily_traces = TraceStore::load_jsonl(
            &find_single_rotated_jsonl(dir.path(), "voice-traces"),
            0,
        )
        .unwrap();
        assert!(
            daily_traces.iter().any(|t| t.turn_id == live_turn_id),
            "live turn trace must also reach daily rotated archive on shutdown"
        );

        let saved_wakes = WakeTelemetryStore::load_jsonl(&wake_path, 0).unwrap();
        let probe_scores: Vec<f32> = saved_wakes
            .iter()
            .filter(|e| e.kind == "wake_detected")
            .filter_map(|e| e.score)
            .collect();
        assert_eq!(
            probe_scores,
            vec![0.61, 0.72, 0.83, 0.94],
            "wake telemetry events must not be lost or reordered on immediate shutdown"
        );
        drop(dir);
    }

    // 2. Cancellation arriving AFTER the worker already entered ordinary `session.close().await`
    //    (which stalls for 3 s) MUST still be bounded to 500 ms and persist the terminal trace.
    {
        let (dir, mut core, _core_rx, _ui_rx) = spawn_evening_core(false);
        let traces_path = core.quack.runtime().ctx.traces.jsonl_path().unwrap().to_path_buf();
        let stalled_close = Arc::new(DelayedCloseVoice::new(Duration::from_secs(3), true));
        core.quack.inject_qa_voice(stalled_close.clone());
        core.start_conversation(VoiceTrigger::Talk, Some("en".into()), None);
        let live_turn_id = core.quack_voice.as_ref().unwrap().turn_id();

        assert!(
            wait_until_core(Duration::from_secs(2), || {
                stalled_close.in_close.load(Ordering::Acquire)
            }),
            "worker must enter ordinary session.close() before shutdown cancellation arrives"
        );
        let drop_t0 = Instant::now();
        drop(core);
        assert!(
            drop_t0.elapsed() < Duration::from_millis(1_500),
            "mid-close cancellation must bound stalled session.close() to ~500 ms, took {:?}",
            drop_t0.elapsed()
        );
        let saved_traces = TraceStore::load_jsonl(&traces_path, 0).unwrap();
        assert!(
            saved_traces.iter().any(|t| t.turn_id == live_turn_id),
            "turn cancelled mid-session.close() must still flush its terminal trace to disk"
        );
        drop(dir);
    }

    // 3. Rejected wake admission (`voice_claim_suppressed`) must preserve exact chronological
    //    ordering (`wake_detected` BEFORE `voice_claim_suppressed`) in raw active AND daily JSONL.
    {
        use quack_agent::mobile_priority::VoiceClaimAction::Acquire;

        let (dir, mut core, _core_rx, _ui_rx) = spawn_evening_core(false);
        let wake_path = core
            .quack
            .runtime()
            .ctx
            .wake_telemetry
            .jsonl_path()
            .unwrap()
            .to_path_buf();
        let turn_uuid = "b55d7802-2d01-4ab9-b822-125e61df66b0".parse().unwrap();
        assert!(
            core.quack
                .runtime()
                .ctx
                .wake_arbitration
                .apply_claim("phone", turn_uuid, Acquire)
        );

        core.handle(CoreEvent::QuackWakeDetected(whisper_wake_detection()));
        assert_eq!(core.phase, Phase::Home);
        drop(core);

        let active_kinds: Vec<String> = WakeTelemetryStore::load_jsonl(&wake_path, 0)
            .unwrap()
            .into_iter()
            .map(|e| e.kind)
            .collect();
        assert_eq!(
            active_kinds,
            vec!["wake_detected", "voice_claim_suppressed"],
            "active wake-telemetry.jsonl must record wake_detected before voice_claim_suppressed"
        );
        let daily_kinds: Vec<String> = WakeTelemetryStore::load_jsonl(
            &find_single_rotated_jsonl(dir.path(), "wake-telemetry"),
            0,
        )
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
        assert_eq!(
            daily_kinds,
            vec!["wake_detected", "voice_claim_suppressed"],
            "daily rotated wake-telemetry JSONL must preserve wake_detected -> voice_claim_suppressed order"
        );
        drop(dir);
    }
}

#[test]
fn evening_3_local_eos_idle_grace_preserves_confirmed_speech_and_stays_bounded() {
    let speech = load_wav_16k("e2e-okay-alfred-what-time.wav");
    let active_start = speech
        .windows(320)
        .position(|w| audio::Level::of(w).rms_dbfs > -24.0)
        .unwrap();
    let silence = vec![0i16; 320];

    // Subcase A: initial wake listen where confirmed speech ends 180 ms before INITIAL_LISTEN_TIMEOUT.
    // Tick at +430 ms MUST keep Listening open, and tick past LOCAL_EOS_IDLE_GRACE MUST close cleanly.
    {
        let (_dir, mut core, _core_rx, _ui_rx) = spawn_evening_core(false);
        let session = Arc::new(crate::quack_qa::ScriptedVoice::default());
        session.push(VoiceEvent::SessionReady);
        core.quack.inject_qa_voice(session);
        core.start_conversation(VoiceTrigger::Wake, Some("en".into()), None);
        assert_eq!(core.phase, Phase::Listening);

        let now = Instant::now();
        core.duplex.set_listen_window_for_test(
            now - Duration::from_millis(11_820),
            now + Duration::from_millis(180),
        );
        core.duplex.set_no_speech_deadline_for_test(None);

        for (i, chunk) in speech[active_start..].chunks_exact(320).take(25).enumerate() {
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(i as u64, chunk.to_vec()),
                wake_preroll: false,
            });
        }
        assert!(core.listening_gate.is_speech_seen());
        for i in 0..10u64 {
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(100 + i, silence.clone()),
                wake_preroll: false,
            });
        }
        assert!(
            core.listening_gate
                .trailing_nonspeech_after_speech()
                .is_some_and(|n| n >= LOCAL_VAD_EOS_UNVOICED_FRAMES)
        );

        let eos_now = Instant::now();
        core.tick_at(eos_now + Duration::from_millis(430));
        assert_eq!(
            core.phase,
            Phase::Listening,
            "confirmed speech finishing right before INITIAL_LISTEN_TIMEOUT must not drop at +430 ms"
        );
        assert!(core.quack_voice.is_some());

        core.tick_at(eos_now + Duration::from_millis(1_500));
        assert_eq!(core.phase, Phase::Listening);
        core.tick_at(eos_now + Duration::from_millis(2_800));
        assert_eq!(
            core.phase,
            Phase::Home,
            "local-EOS grace must remain strictly bounded and close cleanly once expired"
        );
        assert!(core.quack_voice.is_none());
    }

    // Subcase B: post-Sound-Pack follow-up (`media_origin = true`) where confirmed speech ends
    // right before the follow-up deadline. Tick at +1.36 s MUST stay open, then close once bounded.
    {
        let (_dir, mut core, _core_rx, _ui_rx) = spawn_evening_core(false);
        let session = Arc::new(crate::quack_qa::ScriptedVoice::default());
        session.push(VoiceEvent::SessionReady);
        core.quack.inject_qa_voice(session);
        core.start_conversation(VoiceTrigger::Wake, Some("en".into()), None);
        core.resume_quack_listening(true);
        core.duplex.set_uplink_unmute_for_test(None);
        assert!(core.duplex.is_media_origin_followup());

        for (i, chunk) in speech[active_start..].chunks_exact(320).take(30).enumerate() {
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(i as u64, chunk.to_vec()),
                wake_preroll: false,
            });
            if core.duplex.is_followup_speech_confirmed() {
                break;
            }
        }
        assert!(core.duplex.is_followup_speech_confirmed());

        let now = Instant::now();
        core.duplex.set_listen_window_for_test(
            now - Duration::from_millis(12_000),
            now + Duration::from_millis(500),
        );
        core.duplex.set_no_speech_deadline_for_test(None);
        for i in 0..10u64 {
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(200 + i, silence.clone()),
                wake_preroll: false,
            });
        }

        let eos_now = Instant::now();
        core.tick_at(eos_now + Duration::from_millis(1_360));
        assert_eq!(
            core.phase,
            Phase::Listening,
            "confirmed post-sound follow-up speech must not drop 1.36 s after local EOS"
        );
        assert!(core.quack_voice.is_some());

        core.tick_at(eos_now + Duration::from_millis(3_100));
        assert_eq!(
            core.phase,
            Phase::Home,
            "post-sound local-EOS grace must remain bounded and close cleanly"
        );
        assert!(core.quack_voice.is_none());
    }

    // Subcase C: early speech (> 2.5 s before deadline) followed later by a short transient
    // (< 120 ms) MUST NOT inherit confirmation or renew grace past the deadline.
    {
        let (_dir, mut core, _core_rx, _ui_rx) = spawn_evening_core(false);
        let session = Arc::new(crate::quack_qa::ScriptedVoice::default());
        session.push(VoiceEvent::SessionReady);
        core.quack.inject_qa_voice(session);
        core.start_conversation(VoiceTrigger::Wake, Some("en".into()), None);

        let now = Instant::now();
        core.duplex.set_listen_window_for_test(
            now - Duration::from_secs(2),
            now + Duration::from_secs(5),
        );
        core.duplex.set_no_speech_deadline_for_test(None);

        // Real speech ends early (far from deadline -> zero grace armed) and enters PostSpeechGated.
        for (i, chunk) in speech[active_start..].chunks_exact(320).take(25).enumerate() {
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(i as u64, chunk.to_vec()),
                wake_preroll: false,
            });
        }
        for i in 0..35u64 {
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(100 + i, silence.clone()),
                wake_preroll: false,
            });
        }
        assert!(core.listening_gate.is_post_speech_gated());

        // Pin deadline 180 ms ahead, then wake Earshot out of PostSpeechGated for a single frame
        // (16..32 ms < 120 ms) followed by silence reaching EOS -> must NOT renew grace.
        let late_now = Instant::now();
        core.duplex.set_listen_window_for_test(
            late_now - Duration::from_secs(11),
            late_now + Duration::from_millis(180),
        );
        for (j, chunk) in speech[active_start..]
            .chunks_exact(320)
            .take(25)
            .enumerate()
        {
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(200 + j as u64, chunk.to_vec()),
                wake_preroll: false,
            });
            if !core.listening_gate.is_post_speech_gated() {
                break;
            }
        }
        assert!(!core.listening_gate.is_post_speech_gated());
        assert!(!core.listening_gate.is_freshly_locally_confirmed());
        for i in 0..10u64 {
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(240 + i, silence.clone()),
                wake_preroll: false,
            });
        }
        core.tick_at(late_now + Duration::from_millis(200));
        assert_eq!(
            core.phase,
            Phase::Home,
            "a short transient after earlier PostSpeechGated speech must not inherit confirmation or renew grace"
        );
    }

    // Subcase D: strictly one-shot per duplex epoch — a second qualifying EOS in the same epoch
    // CANNOT re-arm grace after the first grant was cleared/consumed.
    {
        let (_dir, mut core, _core_rx, _ui_rx) = spawn_evening_core(false);
        let session = Arc::new(crate::quack_qa::ScriptedVoice::default());
        session.push(VoiceEvent::SessionReady);
        core.quack.inject_qa_voice(session);
        core.start_conversation(VoiceTrigger::Wake, Some("en".into()), None);

        let now = Instant::now();
        core.duplex.set_listen_window_for_test(
            now - Duration::from_millis(11_500),
            now + Duration::from_millis(500),
        );
        core.duplex.set_no_speech_deadline_for_test(None);

        // First qualifying EOS near deadline consumes the single per-epoch grace grant.
        for (i, chunk) in speech[active_start..].chunks_exact(320).take(25).enumerate() {
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(i as u64, chunk.to_vec()),
                wake_preroll: false,
            });
        }
        for i in 0..10u64 {
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(100 + i, silence.clone()),
                wake_preroll: false,
            });
        }
        // User resumes before deadline (clearing deadline) and hits a second EOS in the SAME epoch.
        for (i, chunk) in speech[active_start..].chunks_exact(320).take(25).enumerate() {
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(200 + i as u64, chunk.to_vec()),
                wake_preroll: false,
            });
        }
        for i in 0..10u64 {
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(300 + i, silence.clone()),
                wake_preroll: false,
            });
        }
        core.tick_at(now + Duration::from_millis(520));
        assert_eq!(
            core.phase,
            Phase::Home,
            "a second EOS in the same duplex epoch must not re-arm one-shot local-EOS grace"
        );
    }

    // Subcase E: short crisp command (`e2e-stop-en.wav`) near INITIAL_LISTEN_TIMEOUT IS admitted
    // by the 128 ms @ 0.90 path, while missing Silero (`RoomVad::without_runtime`) fails closed
    // end-to-end on BOTH initial listening and post-sound follow-up.
    {
        let (_dir, mut core, _core_rx, _ui_rx) = spawn_evening_core(false);
        core.vad = crate::room_vad::RoomVad::without_runtime(audio::VadConfig::default());
        let session = Arc::new(crate::quack_qa::ScriptedVoice::default());
        session.push(VoiceEvent::SessionReady);
        core.quack.inject_qa_voice(session);
        core.start_conversation(VoiceTrigger::Wake, Some("en".into()), None);
        core.resume_quack_listening(true);
        core.duplex.set_uplink_unmute_for_test(None);

        for (i, chunk) in speech[active_start..].chunks_exact(320).take(30).enumerate() {
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(i as u64, chunk.to_vec()),
                wake_preroll: false,
            });
            if core.duplex.is_followup_speech_confirmed() {
                break;
            }
        }
        assert!(core.duplex.is_followup_speech_confirmed());
        let now = Instant::now();
        core.duplex.set_listen_window_for_test(
            now - Duration::from_secs(8),
            now + Duration::from_millis(180),
        );
        core.duplex.set_no_speech_deadline_for_test(None);
        for i in 0..10u64 {
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(100 + i, silence.clone()),
                wake_preroll: false,
            });
        }
        core.tick_at(now + Duration::from_millis(200));
        assert_eq!(
            core.phase,
            Phase::Home,
            "missing Silero must fail closed end-to-end even on a confirmed follow-up"
        );

        let stop_wav = load_wav_16k("e2e-stop-en.wav");
        let stop_start = stop_wav
            .windows(320)
            .position(|w| audio::Level::of(w).rms_dbfs > -24.0)
            .unwrap();
        let (_dir, mut core, _core_rx, _ui_rx) = spawn_evening_core(false);
        let session = Arc::new(crate::quack_qa::ScriptedVoice::default());
        session.push(VoiceEvent::SessionReady);
        core.quack.inject_qa_voice(session);
        core.start_conversation(VoiceTrigger::Wake, Some("en".into()), None);

        let now = Instant::now();
        core.duplex.set_listen_window_for_test(
            now - Duration::from_millis(11_820),
            now + Duration::from_millis(180),
        );
        core.duplex.set_no_speech_deadline_for_test(None);

        for (i, chunk) in stop_wav[stop_start..].chunks_exact(320).take(25).enumerate() {
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(i as u64, chunk.to_vec()),
                wake_preroll: false,
            });
        }
        for i in 0..10u64 {
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(100 + i, silence.clone()),
                wake_preroll: false,
            });
        }
        let eos_now = Instant::now();
        core.tick_at(eos_now + Duration::from_millis(430));
        assert_eq!(
            core.phase,
            Phase::Listening,
            "short crisp command ('Stop') near INITIAL_LISTEN_TIMEOUT must receive bounded local-EOS grace"
        );
    }
}

#[test]
fn evening_3_silence_clink_and_music_still_close_on_time() {
    let silence = vec![0i16; 320];

    // 1. Silence: closes strictly on time (0 ms grace).
    {
        let (_dir, mut core, _core_rx, _ui_rx) = spawn_evening_core(false);
        let session = Arc::new(crate::quack_qa::ScriptedVoice::default());
        session.push(VoiceEvent::SessionReady);
        core.quack.inject_qa_voice(session);
        core.start_conversation(VoiceTrigger::Wake, Some("en".into()), None);

        let now = Instant::now();
        core.duplex.set_listen_window_for_test(
            now - Duration::from_secs(11),
            now + Duration::from_millis(180),
        );
        core.duplex.set_no_speech_deadline_for_test(None);

        for i in 0..25u64 {
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(i, silence.clone()),
                wake_preroll: false,
            });
        }
        core.tick_at(now + Duration::from_millis(200));
        assert_eq!(
            core.phase,
            Phase::Home,
            "silence must close strictly on time with zero local-EOS grace"
        );
        assert!(core.quack_voice.is_none());
    }

    // 2. Short clink (< 120 ms transient): closes strictly on time (0 ms grace).
    {
        let (_dir, mut core, _core_rx, _ui_rx) = spawn_evening_core(false);
        let session = Arc::new(crate::quack_qa::ScriptedVoice::default());
        session.push(VoiceEvent::SessionReady);
        core.quack.inject_qa_voice(session);
        core.start_conversation(VoiceTrigger::Wake, Some("en".into()), None);

        let now = Instant::now();
        core.duplex.set_listen_window_for_test(
            now - Duration::from_secs(11),
            now + Duration::from_millis(180),
        );
        core.duplex.set_no_speech_deadline_for_test(None);

        for i in 0..4u64 {
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(i, silence.clone()),
                wake_preroll: false,
            });
        }
        for j in 0..3usize {
            core.handle(CoreEvent::MicFrame {
                frame: synthetic_clink_frame(10 + j as u64, j),
                wake_preroll: false,
            });
        }
        for i in 0..20u64 {
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(20 + i, silence.clone()),
                wake_preroll: false,
            });
        }
        core.tick_at(now + Duration::from_millis(200));
        assert_eq!(
            core.phase,
            Phase::Home,
            "short clink must close strictly on time with zero local-EOS grace"
        );
        assert!(core.quack_voice.is_none());
    }

    // 3a. Music in post-Sound-Pack follow-up (`media_origin = true`): closes strictly on time.
    {
        let (_dir, mut core, _core_rx, _ui_rx) = spawn_evening_core(false);
        let session = Arc::new(crate::quack_qa::ScriptedVoice::default());
        session.push(VoiceEvent::SessionReady);
        core.quack.inject_qa_voice(session);
        core.start_conversation(VoiceTrigger::Wake, Some("en".into()), None);
        core.resume_quack_listening(true);
        core.duplex.set_uplink_unmute_for_test(None);

        let now = Instant::now();
        core.duplex.set_listen_window_for_test(
            now - Duration::from_secs(8),
            now + Duration::from_millis(180),
        );
        core.duplex.set_no_speech_deadline_for_test(None);

        for i in 0..40u64 {
            core.handle(CoreEvent::MicFrame {
                frame: synthetic_music_frame(i),
                wake_preroll: false,
            });
        }
        for i in 0..15u64 {
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(50 + i, silence.clone()),
                wake_preroll: false,
            });
        }
        core.tick_at(now + Duration::from_millis(200));
        assert_eq!(
            core.phase,
            Phase::Home,
            "music during post-sound follow-up must close strictly on time"
        );
        assert!(core.quack_voice.is_none());
    }

    // 3b. Music in initial listening (`followup = false`): both continuous music and a music burst
    //     followed by silence must close strictly on time.
    for with_trailing_silence in [false, true] {
        let (_dir, mut core, _core_rx, _ui_rx) = spawn_evening_core(false);
        let session = Arc::new(crate::quack_qa::ScriptedVoice::default());
        session.push(VoiceEvent::SessionReady);
        core.quack.inject_qa_voice(session);
        core.start_conversation(VoiceTrigger::Wake, Some("en".into()), None);

        let now = Instant::now();
        core.duplex.set_listen_window_for_test(
            now - Duration::from_secs(11),
            now + Duration::from_millis(180),
        );
        core.duplex.set_no_speech_deadline_for_test(None);

        for i in 0..40u64 {
            core.handle(CoreEvent::MicFrame {
                frame: synthetic_music_frame(i),
                wake_preroll: false,
            });
        }
        if with_trailing_silence {
            for i in 0..15u64 {
                core.handle(CoreEvent::MicFrame {
                    frame: capture_frame(50 + i, silence.clone()),
                    wake_preroll: false,
                });
            }
        }
        core.tick_at(now + Duration::from_millis(200));
        assert_eq!(
            core.phase,
            Phase::Home,
            "music during initial listening (with_trailing_silence={with_trailing_silence}) must close strictly on time (detector={})",
            core.vad.detector(),
        );
        assert!(core.quack_voice.is_none());
    }
}

#[test]
fn in_flight_tool_in_thinking_holds_clinks_and_noise_locally_while_real_speech_barges_in_cleanly() {
    use quack_agent::youtube::{
        YouTubeCatalogProvider, YouTubeService, YouTubeVideo, YouTubeViewerBackend,
    };

    /// Slow catalog provider simulating a real YouTube / YouTube Music search RTT so
    /// `youtube.play` stays in flight during `Phase::Thinking` while `Core::on_mic` runs.
    struct SlowYouTubeProvider {
        delay: Duration,
        started: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl YouTubeCatalogProvider for SlowYouTubeProvider {
        async fn search(&self, _query: &str, _limit: usize) -> Result<Vec<YouTubeVideo>, String> {
            self.started.store(true, Ordering::Release);
            tokio::time::sleep(self.delay).await;
            Ok(vec![YouTubeVideo {
                category: "Music".into(),
                video_id: "qkSlowM0001".into(),
                title: "Paper Lantern — Mira Vale".into(),
                channel: "Mira Vale".into(),
                channel_id: Some("UCQuackFixture0000000001".into()),
                duration_secs: 180,
                thumb_url: "https://i.ytimg.com/vi/qkSlowM0001/hqdefault.jpg".into(),
            }])
        }
        async fn get_video(&self, _video_id: &str) -> Result<Option<YouTubeVideo>, String> {
            Ok(None)
        }
    }

    let spawn_with_slow_youtube = |delay: Duration, started: Arc<AtomicBool>| {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        config.audio.backend = "null".into();
        let mut rt_cfg = quack_agent::QuackRuntimeConfig::new(dir.path().to_path_buf());
        rt_cfg.allow_media_fixtures = true;
        rt_cfg.youtube_service = Some(Arc::new(
            YouTubeService::with_backend(
                Arc::new(SlowYouTubeProvider { delay, started }),
                YouTubeViewerBackend::WpeTv,
                None,
            )
            .unwrap(),
        ));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(rt_cfg),
        )
        .unwrap();
        quack.set_qa_close_on_terminal_turn(true);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui, ui_rx) = std::sync::mpsc::channel();
        let core = Core::new(
            CoreConfig {
                aec_enabled: true,
                ..Default::default()
            },
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            quack,
            core_tx,
        );
        (dir, core, core_rx, ui_rx)
    };

    // 1. Kitchen clinks & background noise during an in-flight media play tool must NOT leave
    //    the device (preventing Dec 29 18:43:03 cloud `server_vad` aborts), letting the tool
    //    complete cleanly.
    {
        let started = Arc::new(AtomicBool::new(false));
        let (_dir, mut core, _core_rx, _ui_rx) =
            spawn_with_slow_youtube(Duration::from_millis(350), Arc::clone(&started));
        let session = Arc::new(ClearingInterruptCoreVoice::new());
        core.quack.inject_qa_voice(session.clone());
        core.start_conversation(VoiceTrigger::Wake, Some("en".into()), None);
        core.set_phase(Phase::Thinking);

        session.push(VoiceEvent::InputTranscriptComplete(Some(
            "play Paper Lantern on YouTube".into(),
        )));
        session.push(VoiceEvent::ToolCall {
            call_id: "fc_slow_media_1".into(),
            name: "youtube".into(),
            arguments: json!({ "action": "play", "query": "Paper Lantern" }),
        });

        assert!(
            wait_until_core(Duration::from_secs(2), || {
                started.load(Ordering::Acquire)
                    && core
                        .quack_voice
                        .as_ref()
                        .is_some_and(|h| h.is_tool_in_flight())
            }),
            "slow youtube.play must be actively in flight"
        );
        session.captured_pcm.lock().unwrap().clear();

        // Feed sharp 60 ms kitchen clinks + background silence while the tool executes.
        for f in 0..3usize {
            core.handle(CoreEvent::MicFrame {
                frame: synthetic_clink_frame(10 + f as u64, f),
                wake_preroll: false,
            });
        }
        for i in 0..10u64 {
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(20 + i, vec![0i16; 320]),
                wake_preroll: false,
            });
        }
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(
            session.non_zero_pcm_bytes(),
            0,
            "unconfirmed clinks during in-flight tool execution must never reach cloud server_vad"
        );
        assert_eq!(
            session.interrupt_count.load(Ordering::Acquire),
            0,
            "clinks must not interrupt an in-flight tool call"
        );

        assert!(
            wait_until_core(Duration::from_secs(2), || !session.responses().is_empty()),
            "in-flight tool must finish cleanly without spurious interruption"
        );
        assert_eq!(session.responses()[0].0, "youtube");
        assert_eq!(
            session.responses()[0].1["status"],
            "playing",
            "unexpected tool response: {:?}",
            session.responses()[0].1
        );
        assert_eq!(
            core.quack
                .runtime()
                .ctx
                .youtube
                .playback_state()
                .video_id
                .as_deref(),
            Some("qkSlowM0001")
        );
    }

    // 2. Working neighbor: genuine human speech confirmed by local RoomVad during an in-flight
    //    tool MUST still barge in cleanly, invoke `session.interrupt()`, switch to
    //    `Phase::Listening`, and replay the speech onset strictly after `interrupt()` completes.
    let interrupt_at = |speech: &[i16], with_feedback: bool| {
        let started = Arc::new(AtomicBool::new(false));
        let (_dir, mut core, _core_rx, _ui_rx) =
            spawn_with_slow_youtube(Duration::from_secs(3), Arc::clone(&started));
        let session = Arc::new(ClearingInterruptCoreVoice::new());
        core.quack.inject_qa_voice(session.clone());
        core.start_conversation(VoiceTrigger::Wake, Some("en".into()), None);
        core.set_phase(Phase::Thinking);

        session.push(VoiceEvent::InputTranscriptComplete(Some(
            "play Paper Lantern on YouTube".into(),
        )));
        session.push(VoiceEvent::ToolCall {
            call_id: "fc_slow_media_2".into(),
            name: "youtube".into(),
            arguments: json!({ "action": "play", "query": "Paper Lantern" }),
        });

        assert!(
            wait_until_core(Duration::from_secs(2), || {
                started.load(Ordering::Acquire)
                    && core
                        .quack_voice
                        .as_ref()
                        .is_some_and(|h| h.is_tool_in_flight())
            }),
            "slow youtube.play must be actively in flight"
        );

        core.d.player.render_frames(48_000, 1); // drain wake feedback
        core.d.player.render_frames(960, 1); // first quiet period
        let onset = speech.iter().position(|s| s.unsigned_abs() > 500).unwrap() / 320;
        let mut idx = 100u64;
        let mut silenced = false;
        for (i, chunk) in speech.chunks(320).enumerate() {
            if core.phase == Phase::Listening {
                break;
            }
            if with_feedback && i >= onset {
                if i == onset {
                    core.tick_thinking_chime(Instant::now() + Duration::from_millis(1_501));
                    assert!(core.thinking_chime_source.is_some());
                }
                let rendered = core.d.player.render_frames(960, 1);
                if i == onset {
                    assert!(rendered.iter().any(|&s| s != 0));
                }
            }
            let mut frame = chunk.to_vec();
            frame.resize(320, 0);
            core.handle(CoreEvent::MicFrame {
                frame: capture_frame(idx, frame),
                wake_preroll: false,
            });
            idx += 1;
            if with_feedback && i >= onset {
                assert!(core.last_playback_active_at.is_none(), "cue must not arm media VAD");
                if core.vad.followup_candidate() && i < onset + 12 {
                    assert!(core.thinking_chime_source.is_none());
                    assert!(core.thinking_chime_due.is_none());
                    silenced = true;
                }
            }
        }
        assert!(!with_feedback || silenced, "speech must stop feedback promptly");
        if core.phase != Phase::Listening {
            return None;
        }
        assert!(
            wait_until_core(Duration::from_secs(2), || {
                session.interrupt_count.load(Ordering::Acquire) >= 1
                    && session.non_zero_pcm_bytes() > 0
            }),
            "local barge-in during in-flight tool must complete interrupt() and replay speech onset"
        );
        Some(idx)
    };
    let question = load_wav_16k("e2e-okay-alfred-what-time.wav");
    assert!(interrupt_at(&question, false).is_some());
    let stop = load_wav_16k("e2e-stop-en.wav");
    let baseline = interrupt_at(&stop, false);
    assert!(baseline.is_some(), "stop must interrupt the lookup");
    assert_eq!(interrupt_at(&stop, true), baseline);

    // If capture starts mid-command, only the guard can decide whether there is
    // enough speech to interrupt a tool. Feedback must never change that decision.
    let onset = stop.iter().position(|s| s.unsigned_abs() > 500).unwrap();
    let clipped = &stop[onset - 320..];
    let cold = interrupt_at(clipped, false);
    eprintln!("short command interrupt frame: full={baseline:?}, clipped={cold:?}");
    assert_eq!(interrupt_at(clipped, true), cold);
}
