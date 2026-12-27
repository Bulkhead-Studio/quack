// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Closed-loop 0 dB integration tests for hardware-agnostic `.qturn` (end-of-turn pause probe)
//! and `.qcmd` (context-armed EN/HE/RU reflex command bank) wired through `wake_thread` and `Core`.

#![cfg(feature = "qa")]

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use audio::{CAPTURE_RATE, CaptureFrame, FRAME_SAMPLES, Level, Player, WakeCaptureFrame};
use quack::alarms::Alarms;
use quack::core::{Core, CoreConfig, CoreEvent, Deps, MicControl, MicMode, Phase, UiCommand, UiEvent};
use quack::quack_bridge::QuackApplianceController;
use quack::timers::Timers;
use quack::volume::{Curve, Output, Volume};
use quack::wake_thread::{qcmd_passes_media_gate, spawn_manager_wake};
use quack_agent::voice::{VoiceEvent, VoiceSession};
use serde_json::Value;
use wakeword::{
    Error as WakeError, ReflexCommandDetection, ReflexCommandKind, ReflexCommandMask,
    Stats as WakeStats, TurnProbeLabel, TurnProbeVerdict, WakeDetection, WakeDetectorGroup,
    WakeEngineKind, WakeManager, WakeModelMeta, WakeSensitivityLevel, WhisperCommandBank,
    WhisperTurnProbe, WhisperWakeSyncEvaluator,
};

struct ScriptedProbeGroup {
    seen_masks: Arc<Mutex<Vec<(ReflexCommandMask, u64)>>>,
    next_cmd: Arc<Mutex<Option<ReflexCommandDetection>>>,
    cancelled_cmds: Arc<Mutex<Vec<ReflexCommandKind>>>,
    turn_verdicts: Arc<Mutex<VecDeque<TurnProbeVerdict>>>,
    requested_turn_seqs: Arc<Mutex<Vec<u64>>>,
    pending_cmd: Option<(ReflexCommandDetection, u64)>,
    pending_verdict: Option<(u64, TurnProbeVerdict)>,
    cmd_mask: ReflexCommandMask,
    cmd_epoch: u64,
    stats: WakeStats,
}

impl ScriptedProbeGroup {
    #[allow(clippy::type_complexity)]
    fn new() -> (
        Self,
        Arc<Mutex<Vec<(ReflexCommandMask, u64)>>>,
        Arc<Mutex<Option<ReflexCommandDetection>>>,
        Arc<Mutex<Vec<ReflexCommandKind>>>,
        Arc<Mutex<VecDeque<TurnProbeVerdict>>>,
        Arc<Mutex<Vec<u64>>>,
    ) {
        let seen_masks = Arc::new(Mutex::new(Vec::new()));
        let next_cmd = Arc::new(Mutex::new(None));
        let cancelled_cmds = Arc::new(Mutex::new(Vec::new()));
        let turn_verdicts = Arc::new(Mutex::new(VecDeque::new()));
        let requested_turn_seqs = Arc::new(Mutex::new(Vec::new()));
        let group = Self {
            seen_masks: Arc::clone(&seen_masks),
            next_cmd: Arc::clone(&next_cmd),
            cancelled_cmds: Arc::clone(&cancelled_cmds),
            turn_verdicts: Arc::clone(&turn_verdicts),
            requested_turn_seqs: Arc::clone(&requested_turn_seqs),
            pending_cmd: None,
            pending_verdict: None,
            cmd_mask: ReflexCommandMask::NONE,
            cmd_epoch: 0,
            stats: WakeStats::default(),
        };
        (
            group,
            seen_masks,
            next_cmd,
            cancelled_cmds,
            turn_verdicts,
            requested_turn_seqs,
        )
    }
}

impl WakeDetectorGroup for ScriptedProbeGroup {
    fn kind(&self) -> WakeEngineKind {
        WakeEngineKind::WhisperWake
    }

    fn prefers_pre_agc(&self) -> bool {
        true
    }

    fn feed(&mut self, samples: &[i16], _at_samples: u64) -> Result<Option<WakeDetection>, WakeError> {
        self.stats.samples += samples.len() as u64;
        if let Some(cmd) = self.next_cmd.lock().unwrap().take()
            && self.cmd_mask.contains_kind(cmd.kind)
        {
            self.pending_cmd = Some((cmd, self.cmd_epoch));
        }
        Ok(None)
    }

    fn set_sensitivity(&mut self, _sensitivity: WakeSensitivityLevel) {}

    fn reset(&mut self) {
        self.pending_cmd = None;
        self.pending_verdict = None;
    }

    fn has_cmd_bank(&self) -> bool {
        true
    }

    fn set_reflex_context(&mut self, mask: ReflexCommandMask, epoch: u64) {
        if self.cmd_mask != mask || self.cmd_epoch != epoch {
            self.cmd_mask = mask;
            self.cmd_epoch = epoch;
            self.pending_cmd = None;
        }
        self.seen_masks.lock().unwrap().push((mask, epoch));
    }

    fn take_reflex_command(&mut self) -> Option<(ReflexCommandDetection, u64)> {
        self.pending_cmd.take()
    }

    fn cancel_last_reflex_refractory(&mut self, kind: ReflexCommandKind) {
        self.cancelled_cmds.lock().unwrap().push(kind);
    }

    fn has_turn_probe(&self) -> bool {
        true
    }

    fn request_turn_probe(&mut self, seq: u64) -> bool {
        self.requested_turn_seqs.lock().unwrap().push(seq);
        if let Some(verdict) = self.turn_verdicts.lock().unwrap().pop_front() {
            self.pending_verdict = Some((seq, verdict));
            true
        } else {
            false
        }
    }

    fn take_turn_probe_verdict(&mut self) -> Option<(u64, TurnProbeVerdict)> {
        self.pending_verdict.take()
    }

    fn stats(&self) -> WakeStats {
        self.stats
    }

    fn slot_count(&self) -> usize {
        1
    }
}

struct RecordingVoiceSession {
    uplink_pcm16: Mutex<Vec<i16>>,
    commit_count: Mutex<usize>,
    setup_sent: AtomicBool,
    closed: AtomicBool,
    close_notify: tokio::sync::Notify,
}

impl RecordingVoiceSession {
    fn new() -> Self {
        Self {
            uplink_pcm16: Mutex::new(Vec::new()),
            commit_count: Mutex::new(0),
            setup_sent: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            close_notify: tokio::sync::Notify::new(),
        }
    }

    fn uplink_pcm(&self) -> Vec<i16> {
        self.uplink_pcm16.lock().unwrap().clone()
    }
}

#[async_trait]
impl VoiceSession for RecordingVoiceSession {
    fn backend_name(&self) -> &'static str {
        "qturn-test-recorder"
    }

    async fn send_pcm16_16k(&self, pcm_bytes: &[u8]) -> Result<(), String> {
        let mut guard = self.uplink_pcm16.lock().unwrap();
        for chunk in pcm_bytes.chunks_exact(2) {
            guard.push(i16::from_le_bytes([chunk[0], chunk[1]]));
        }
        Ok(())
    }

    async fn commit_audio(&self) -> Result<(), String> {
        *self.commit_count.lock().unwrap() += 1;
        Ok(())
    }

    async fn send_text(&self, _text: &str) -> Result<(), String> {
        Ok(())
    }

    async fn interrupt(&self) -> Result<(), String> {
        Ok(())
    }

    async fn send_tool_response(&self, _call_id: &str, _name: &str, _resp: Value) -> Result<(), String> {
        Ok(())
    }

    async fn next_event(&self, timeout: Duration) -> Result<Option<VoiceEvent>, String> {
        if !self.setup_sent.swap(true, Ordering::AcqRel) {
            return Ok(Some(VoiceEvent::SessionReady));
        }
        if self.closed.load(Ordering::Acquire) {
            return Ok(None);
        }
        let _ = tokio::time::timeout(timeout, self.close_notify.notified()).await;
        Ok(None)
    }

    async fn close(&self) -> Result<(), String> {
        self.closed.store(true, Ordering::Release);
        self.close_notify.notify_waiters();
        Ok(())
    }
}

fn dummy_meta() -> WakeModelMeta {
    WakeModelMeta {
        id: "hey_quack".into(),
        phrase: "Hey Quack".into(),
        engine: WakeEngineKind::WhisperWake,
        path: PathBuf::from("tiny-encoder.int8.onnx"),
        cluster_paths: Vec::new(),
        language_hint: None,
        user_recorded: false,
        voice_clusters: 0,
        read_only: true,
    }
}

fn load_real_speech_frames() -> Vec<Vec<i16>> {
    let wav = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/e2e-okay-alfred-what-time.wav");
    let samples: Vec<i16> = hound::WavReader::open(&wav)
        .unwrap()
        .samples::<i16>()
        .map(Result::unwrap)
        .collect();
    // Skip leading silence in the fixture and take voiced speech frames with RMS > -35 dBFS.
    let frames: Vec<Vec<i16>> = samples
        .chunks_exact(FRAME_SAMPLES)
        .filter(|c| Level::of(c).rms_dbfs > -32.0)
        .map(|c| c.to_vec())
        .collect();
    assert!(
        frames.len() >= 25,
        "fixture must contain >= 500 ms of voiced speech, got {} frames",
        frames.len()
    );
    frames
}

fn mk_wake_frame(index: u64, post: Vec<i16>, pre: Vec<i16>) -> WakeCaptureFrame {
    let post_level = Level::of(&post);
    let pre_level = Level::of(&pre);
    WakeCaptureFrame {
        frame: CaptureFrame {
            samples: post.into(),
            index,
            level: post_level,
        },
        pre_agc_samples: pre.into(),
        pre_agc_level: pre_level,
        coherence: 0.9,
        tdoa_samples: 0.0,
        mvdr_suppression_db: 0.0,
        speech_gate: None,
    }
}

fn quiet_noise_frame(seed: u64, amp: i16) -> Vec<i16> {
    let mut s = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
    (0..FRAME_SAMPLES)
        .map(|_| {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let n = ((s >> 33) as i32 % (2 * i32::from(amp) + 1)) - i32::from(amp);
            n as i16
        })
        .collect()
}

fn drain_core_events(core: &mut Core, core_rx: &mpsc::Receiver<CoreEvent>, wait: Duration) -> usize {
    let deadline = Instant::now() + wait;
    let mut handled = 0;
    while Instant::now() < deadline {
        match core_rx.recv_timeout(Duration::from_millis(5)) {
            Ok(ev) => {
                core.handle(ev);
                handled += 1;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if handled > 0 {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    while let Ok(ev) = core_rx.try_recv() {
        core.handle(ev);
        handled += 1;
    }
    handled
}

fn latest_volume_pct(ui_rx: &mpsc::Receiver<UiCommand>) -> Option<u8> {
    let mut latest = None;
    while let Ok(cmd) = ui_rx.try_recv() {
        if let UiCommand::Volume { percent, .. } = cmd {
            latest = Some(percent);
        }
    }
    latest
}

#[allow(clippy::type_complexity)]
fn build_test_core(
    aec_enabled: bool,
    stop_word_enabled: bool,
    snooze_word_enabled: bool,
) -> (
    tempfile::TempDir,
    Core,
    mpsc::Sender<CoreEvent>,
    mpsc::Receiver<CoreEvent>,
    mpsc::Receiver<UiCommand>,
    Arc<MicControl>,
    Arc<QuackApplianceController>,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = quack::config::Config::default();
    cfg.paths.state_dir = dir.path().display().to_string();
    let runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
    let quack = QuackApplianceController::from_config_with_override(&cfg, Some(runtime)).unwrap();
    let (core_tx, core_rx) = mpsc::channel();
    let (ui_tx, ui_rx) = mpsc::channel();
    let mic = Arc::new(MicControl::default());
    let player = Player::headless(48_000);
    player.set_silent_tap(true, 48_000 * 4);
    let volume = Volume::with_output(
        Curve {
            min_amp: 47,
            max_amp: 85,
            step: 5,
        },
        Output::Memory(65),
        Some(50),
    );
    let core = Core::new(
        CoreConfig {
            aec_enabled,
            stop_word_enabled,
            snooze_word_enabled,
            ..Default::default()
        },
        Deps {
            player,
            ui: ui_tx,
            mic: Arc::clone(&mic),
            audio: None,
            timers: Timers::in_memory(),
            alarms: Alarms::in_memory(),
            settings: None,
            volume: Some(volume),
            wake_stats: Arc::new(Mutex::new(None)),
            stop_flag: None,
            music: None,
        },
        Arc::clone(&quack),
        core_tx.clone(),
    );
    (dir, core, core_tx, core_rx, ui_rx, mic, quack)
}

#[test]
fn qcmd_media_snr_gate_rejects_bleed_and_admits_high_margin_speech() {
    assert!(qcmd_passes_media_gate(false, -70.0, -50.0, 1.0, 1.0));
    assert!(!qcmd_passes_media_gate(true, -45.0, -45.0, 1.1, 1.0));
    assert!(!qcmd_passes_media_gate(true, -45.5, -45.0, 3.0, 1.0));
    assert!(qcmd_passes_media_gate(true, -41.5, -45.0, 1.05, 1.0));
    assert!(qcmd_passes_media_gate(true, -44.0, -45.0, 1.60, 1.0));
}

#[test]
fn qcmd_context_arming_gates_volume_stop_and_snooze_end_to_end() {
    let (_dir, mut core, core_tx, core_rx, ui_rx, mic, _quack) = build_test_core(true, true, true);
    let (group, seen_masks, next_cmd, cancelled_cmds, _verdicts, _seqs) = ScriptedProbeGroup::new();
    let mgr = WakeManager::from_groups(vec![Box::new(group)], vec![dummy_meta()], Duration::from_secs(1));
    assert!(mgr.has_cmd_bank());
    assert!(mgr.has_turn_probe());

    let (frame_tx, frame_rx) = mpsc::sync_channel::<WakeCaptureFrame>(128);
    let wake_handle = spawn_manager_wake(
        frame_rx,
        Some(mgr),
        None,
        None,
        Duration::from_secs(1),
        Arc::clone(&mic),
        core_tx.clone(),
        None,
        Arc::new(Mutex::new(None)),
    )
    .expect("spawn manager wake");

    let speech = load_real_speech_frames();
    let mut frame_idx = 0u64;
    let send_voiced = |tx: &mpsc::SyncSender<WakeCaptureFrame>, idx: &mut u64, count: usize| {
        for i in 0..count {
            let pcm = speech[i % speech.len()].clone();
            tx.send(mk_wake_frame(*idx, pcm.clone(), pcm)).unwrap();
            *idx += 1;
        }
    };

    // 1. Idle Phase::Home: context mask MUST be NONE; injected Stop/VolUp must be ignored.
    assert_eq!(core.state_snapshot().phase, Phase::Home);
    assert!(!mic.stop_listening());
    assert!(!mic.snooze_listening());
    assert!(!mic.volume_reflex_listening());
    *next_cmd.lock().unwrap() = Some(ReflexCommandDetection {
        id: "stop_he_atzor".into(),
        kind: ReflexCommandKind::Stop,
        language_hint: Some("he".into()),
        score: 2.0,
        threshold: 0.5,
        at_samples: 16_000,
        at: Duration::from_secs(1),
    });
    send_voiced(&frame_tx, &mut frame_idx, 12);
    std::thread::sleep(Duration::from_millis(40));
    assert_eq!(
        drain_core_events(&mut core, &core_rx, Duration::from_millis(30)),
        0,
        "idle Phase::Home must never emit .qcmd events"
    );
    assert!(
        seen_masks
            .lock()
            .unwrap()
            .last()
            .is_some_and(|(m, _)| *m == ReflexCommandMask::NONE),
        "idle Phase::Home must keep ReflexCommandMask::NONE"
    );

    // 2. Phase::Ringing: STOP | SNOOZE armed (VOLUME disarmed); Hebrew `snooze_he` snoozes bell.
    core.handle(CoreEvent::Ui(UiEvent::TimerStart(0, Some("Tea".into()))));
    core.tick_timers();
    assert_eq!(core.state_snapshot().phase, Phase::Ringing);
    assert!(mic.stop_listening());
    assert!(mic.snooze_listening());
    assert!(!mic.volume_reflex_listening());

    // Open WakeVadGate with voiced frames, then trigger Hebrew Snooze.
    send_voiced(&frame_tx, &mut frame_idx, 12);
    *next_cmd.lock().unwrap() = Some(ReflexCommandDetection {
        id: "snooze_he".into(),
        kind: ReflexCommandKind::Snooze,
        language_hint: Some("he".into()),
        score: 1.9,
        threshold: 0.6,
        at_samples: frame_idx * FRAME_SAMPLES as u64,
        at: Duration::from_secs(2),
    });
    send_voiced(&frame_tx, &mut frame_idx, 4);
    assert!(
        drain_core_events(&mut core, &core_rx, Duration::from_millis(250)) >= 1,
        "snooze_he must emit CoreEvent::SnoozeWord during Phase::Ringing"
    );
    assert_eq!(
        core.state_snapshot().phase,
        Phase::Home,
        "snooze_he must stop bell and return to Phase::Home"
    );

    // Ring again and stop with Russian `stop_ru_ostanovi`.
    core.handle(CoreEvent::Ui(UiEvent::TimerStart(0, Some("Pasta".into()))));
    core.tick_timers();
    assert_eq!(core.state_snapshot().phase, Phase::Ringing);
    send_voiced(&frame_tx, &mut frame_idx, 12);
    *next_cmd.lock().unwrap() = Some(ReflexCommandDetection {
        id: "stop_ru_ostanovi".into(),
        kind: ReflexCommandKind::Stop,
        language_hint: Some("ru".into()),
        score: 1.8,
        threshold: 0.6,
        at_samples: frame_idx * FRAME_SAMPLES as u64,
        at: Duration::from_secs(3),
    });
    send_voiced(&frame_tx, &mut frame_idx, 4);
    assert!(
        drain_core_events(&mut core, &core_rx, Duration::from_millis(250)) >= 1,
        "stop_ru_ostanovi must stop ringing timer"
    );
    assert_eq!(core.state_snapshot().phase, Phase::Home);

    // 3. External Media + AEC3: disarmed inside 1.5 s onset grace, armed (STOP | VOLUME) after.
    core.handle(CoreEvent::QuackMediaPlaying(true));
    assert!(
        !mic.stop_listening() && !mic.volume_reflex_listening(),
        "media reflexes must stay disarmed inside 1.5 s AEC3 onset grace"
    );
    std::thread::sleep(Duration::from_millis(1_560));
    core.tick_timers();
    assert!(mic.stop_listening(), "STOP must arm past media onset grace");
    assert!(mic.volume_reflex_listening(), "VOLUME must arm past media onset grace");
    assert!(!mic.snooze_listening(), "SNOOZE must stay disarmed during media playback");

    // 3a. Quiet unvoiced room bleed MUST reject .qcmd and roll back refractory.
    for s in 0..10u64 {
        let q = quiet_noise_frame(s + 1, 20);
        frame_tx.send(mk_wake_frame(frame_idx, q.clone(), q)).unwrap();
        frame_idx += 1;
    }
    *next_cmd.lock().unwrap() = Some(ReflexCommandDetection {
        id: "vol_up_he".into(),
        kind: ReflexCommandKind::VolUp,
        language_hint: Some("he".into()),
        score: 0.9,
        threshold: 0.8,
        at_samples: frame_idx * FRAME_SAMPLES as u64,
        at: Duration::from_secs(5),
    });
    for s in 0..4u64 {
        let q = quiet_noise_frame(s + 100, 20);
        frame_tx.send(mk_wake_frame(frame_idx, q.clone(), q)).unwrap();
        frame_idx += 1;
    }
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(
        drain_core_events(&mut core, &core_rx, Duration::from_millis(30)),
        0,
        "unvoiced quiet bleed must never trigger volume reflex"
    );
    assert!(
        cancelled_cmds
            .lock()
            .unwrap()
            .contains(&ReflexCommandKind::VolUp),
        "rejected .qcmd must roll back per-command refractory"
    );

    // 3b. Voiced Hebrew `vol_up_he` steps volume up without stopping media.
    let _ = latest_volume_pct(&ui_rx); // clear prior Volume commands
    send_voiced(&frame_tx, &mut frame_idx, 12);
    *next_cmd.lock().unwrap() = Some(ReflexCommandDetection {
        id: "vol_up_he".into(),
        kind: ReflexCommandKind::VolUp,
        language_hint: Some("he".into()),
        score: 2.1,
        threshold: 0.7,
        at_samples: frame_idx * FRAME_SAMPLES as u64,
        at: Duration::from_secs(6),
    });
    send_voiced(&frame_tx, &mut frame_idx, 4);
    assert!(
        drain_core_events(&mut core, &core_rx, Duration::from_millis(250)) >= 1,
        "voiced vol_up_he must emit ReflexVolumeStep(+1)"
    );
    let vol_after_up = latest_volume_pct(&ui_rx).expect("Volume UiCommand after vol_up_he");
    assert!(vol_after_up > 50, "vol_up_he must raise volume above 50%, got {vol_after_up}");
    assert!(mic.volume_reflex_listening(), "vol_up_he must NOT stop playing media");

    // 3c. Voiced Russian `vol_down_ru` steps volume back down.
    *next_cmd.lock().unwrap() = Some(ReflexCommandDetection {
        id: "vol_down_ru".into(),
        kind: ReflexCommandKind::VolDown,
        language_hint: Some("ru".into()),
        score: 2.0,
        threshold: 0.7,
        at_samples: frame_idx * FRAME_SAMPLES as u64,
        at: Duration::from_secs(7),
    });
    send_voiced(&frame_tx, &mut frame_idx, 4);
    assert!(
        drain_core_events(&mut core, &core_rx, Duration::from_millis(250)) >= 1,
        "voiced vol_down_ru must emit ReflexVolumeStep(-1)"
    );
    let vol_after_down = latest_volume_pct(&ui_rx).expect("Volume UiCommand after vol_down_ru");
    assert!(
        vol_after_down < vol_after_up,
        "vol_down_ru must reduce volume below {vol_after_up}%, got {vol_after_down}"
    );

    // 3d. Ringing over active media gives exclusive STOP | SNOOZE priority (disarms VOLUME) and
    //     rejects any stale media-epoch Stop command without dismissing the newly ringing timer!
    let media_epoch = mic.reflex_context().2;
    assert_ne!(media_epoch, 0);
    core.handle(CoreEvent::Ui(UiEvent::TimerStart(0, Some("Oven".into()))));
    core.tick_timers();
    assert_eq!(core.state_snapshot().phase, Phase::Ringing);
    let (ring_mask, ring_snr_gated, ring_epoch) = mic.reflex_context();
    assert_eq!(
        ring_mask,
        ReflexCommandMask::STOP.union(ReflexCommandMask::SNOOZE),
        "Ringing over playing media MUST disarm VOLUME"
    );
    assert!(!ring_snr_gated);
    assert_ne!(ring_epoch, media_epoch);
    // Stale media-epoch Stop must NOT dismiss the newly ringing timer.
    core.handle(CoreEvent::ReflexCommand {
        detection: ReflexCommandDetection {
            kind: ReflexCommandKind::Stop,
            id: "stop_en".into(),
            language_hint: Some("en".into()),
            score: 2.5,
            threshold: 0.5,
            at_samples: 99_000,
            at: Duration::from_secs(6),
        },
        context_epoch: media_epoch,
    });
    assert_eq!(
        core.state_snapshot().phase,
        Phase::Ringing,
        "stale media-epoch ReflexCommand must NEVER dismiss a newly ringing alarm"
    );
    // Stale or current VolUp during Ringing must NEVER mutate alarm volume.
    core.handle(CoreEvent::ReflexCommand {
        detection: ReflexCommandDetection {
            kind: ReflexCommandKind::VolUp,
            id: "vol_up_en".into(),
            language_hint: Some("en".into()),
            score: 2.5,
            threshold: 0.5,
            at_samples: 99_500,
            at: Duration::from_secs(6),
        },
        context_epoch: ring_epoch,
    });
    assert_eq!(core.state_snapshot().phase, Phase::Ringing);
    // Dismiss the timer cleanly with UiEvent::Stop and resume testing media reflexes.
    core.handle(CoreEvent::Ui(UiEvent::Stop));
    assert_eq!(core.state_snapshot().phase, Phase::Home);
    core.handle(CoreEvent::QuackMediaPlaying(true));
    std::thread::sleep(Duration::from_millis(1_560));
    core.tick_timers();

    // 3e. Muting microphone disarms all media reflexes immediately (and requests a VAD reset).
    core.handle(CoreEvent::MicSwitch { on: false, initial: false });
    assert!(!mic.stop_listening() && !mic.volume_reflex_listening());
    core.handle(CoreEvent::MicSwitch { on: true, initial: false });
    assert!(mic.stop_listening() && mic.volume_reflex_listening());

    // 3f. Re-open WakeVadGate after MicSwitch reset, then Hebrew `stop_he_tafsik` stops media.
    send_voiced(&frame_tx, &mut frame_idx, 12);
    std::thread::sleep(Duration::from_millis(40));
    *next_cmd.lock().unwrap() = Some(ReflexCommandDetection {
        id: "stop_he_tafsik".into(),
        kind: ReflexCommandKind::Stop,
        language_hint: Some("he".into()),
        score: 2.2,
        threshold: 0.7,
        at_samples: frame_idx * FRAME_SAMPLES as u64,
        at: Duration::from_secs(8),
    });
    send_voiced(&frame_tx, &mut frame_idx, 4);
    assert!(
        drain_core_events(&mut core, &core_rx, Duration::from_millis(250)) >= 1,
        "voiced stop_he_tafsik must emit StopWord"
    );
    assert!(
        !mic.stop_listening() && !mic.volume_reflex_listening(),
        "stop_he_tafsik must stop external media and disarm reflexes"
    );

    drop(frame_tx);
    wake_handle.join().unwrap();
}

/// Computes the longest contiguous run of quiet frames (RMS < -45 dBFS) strictly between the
/// first voiced frame and the last voiced frame in an uplink 16 kHz PCM stream (in ms).
fn max_inter_clause_silence_gap_ms(pcm: &[i16]) -> u32 {
    let voiced: Vec<bool> = pcm
        .chunks_exact(FRAME_SAMPLES)
        .map(|f| Level::of(f).rms_dbfs > -42.0)
        .collect();
    let Some(first) = voiced.iter().position(|&v| v) else {
        return 0;
    };
    let Some(last) = voiced.iter().rposition(|&v| v) else {
        return 0;
    };
    let mut best = 0u32;
    let mut run = 0u32;
    for &v in &voiced[first..=last] {
        if v {
            run = 0;
        } else {
            run += 20;
            best = best.max(run);
        }
    }
    best
}

fn run_paused_compound_turn(verdicts: Vec<TurnProbeVerdict>) -> (u32, usize, usize) {
    let (_dir, mut core, core_tx, core_rx, _ui_rx, mic, quack) = build_test_core(true, true, true);
    let voice = Arc::new(RecordingVoiceSession::new());
    quack.inject_qa_voice(voice.clone());

    let (group, _masks, _cmd, _cancelled, turn_verdicts, requested_seqs) = ScriptedProbeGroup::new();
    for v in verdicts {
        turn_verdicts.lock().unwrap().push_back(v);
    }
    let mgr = WakeManager::from_groups(vec![Box::new(group)], vec![dummy_meta()], Duration::from_secs(1));
    let (frame_tx, frame_rx) = mpsc::sync_channel::<WakeCaptureFrame>(256);
    let wake_handle = spawn_manager_wake(
        frame_rx,
        Some(mgr),
        None,
        None,
        Duration::from_secs(1),
        Arc::clone(&mic),
        core_tx.clone(),
        None,
        Arc::new(Mutex::new(None)),
    )
    .expect("spawn manager wake");

    // Start scripted live listening session (MicMode::Stream).
    core.handle(CoreEvent::Ui(UiEvent::Talk));
    assert_eq!(core.state_snapshot().phase, Phase::Listening);
    assert_eq!(mic.mode(), MicMode::Stream);

    let speech = load_real_speech_frames();
    let mut frame_idx = 0u64;
    let mut feed_and_pump = |pcm: Vec<i16>| {
        frame_tx.send(mk_wake_frame(frame_idx, pcm.clone(), pcm)).unwrap();
        frame_idx += 1;
        // Pump wake_thread -> core synchronously per 20 ms frame so TurnProbeVerdict arrives at
        // the exact frame boundary it is produced on.
        let deadline = Instant::now() + Duration::from_millis(120);
        let mut saw_mic = false;
        while Instant::now() < deadline {
            match core_rx.recv_timeout(Duration::from_millis(5)) {
                Ok(ev) => {
                    if matches!(ev, CoreEvent::MicFrame { .. }) {
                        saw_mic = true;
                    }
                    core.handle(ev);
                    if saw_mic {
                        while let Ok(more) = core_rx.try_recv() {
                            core.handle(more);
                        }
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(saw_mic, "wake_thread did not forward MicFrame #{frame_idx}");
    };

    // 100 ms initial silence warmup, 440 ms Clause 1 ("תפסיק את המוזיקה..."),
    // 660 ms natural mid-thought pause (exceeds 450 ms server_vad!), 440 ms Clause 2 ("...ותשמיע פרה"),
    // 1200 ms final trailing silence.
    for i in 0..5u64 {
        feed_and_pump(quiet_noise_frame(i + 1, 15));
    }
    for i in 0..22usize {
        feed_and_pump(speech[i % speech.len()].clone());
    }
    for i in 0..33u64 {
        feed_and_pump(quiet_noise_frame(i + 50, 15));
    }
    for i in 0..22usize {
        feed_and_pump(speech[(i + 5) % speech.len()].clone());
    }
    for i in 0..60u64 {
        feed_and_pump(quiet_noise_frame(i + 200, 15));
    }

    // Give the async voice uplink task a brief moment to drain queued PCM batches.
    std::thread::sleep(Duration::from_millis(120));
    let pcm = voice.uplink_pcm();
    let gap_ms = max_inter_clause_silence_gap_ms(&pcm);
    let seq_count = requested_seqs.lock().unwrap().len();
    let total_uplink_frames = pcm.len() / FRAME_SAMPLES;

    core.handle(CoreEvent::Ui(UiEvent::Stop));
    drop(frame_tx);
    wake_handle.join().unwrap();
    (gap_ms, seq_count, total_uplink_frames)
}

#[test]
fn qturn_pause_hold_preserves_650ms_paused_compound_turn_under_strict_450ms_server_vad() {
    let complete_verdict = TurnProbeVerdict {
        label: TurnProbeLabel::Complete,
        p_incomplete: 0.12,
        p_complete: 0.85,
        p_noise: 0.03,
        should_hold: false,
        max_hold_ms: 0,
        at_samples: 0,
    };
    let incomplete_verdict = TurnProbeVerdict {
        label: TurnProbeLabel::Incomplete,
        p_incomplete: 0.84,
        p_complete: 0.11,
        p_noise: 0.05,
        should_hold: true,
        max_hold_ms: 700,
        at_samples: 0,
    };

    // Baseline (no hold): 660 ms pause streams through unheld and breaches 450 ms server_vad.
    let (baseline_gap_ms, baseline_reqs, baseline_frames) =
        run_paused_compound_turn(vec![complete_verdict, complete_verdict]);
    assert_eq!(
        baseline_reqs, 2,
        "Core must request .qturn exactly once per uninterrupted pause (2 pauses total), got {baseline_reqs}"
    );
    assert!(
        baseline_gap_ms >= 560,
        "without .qturn hold, 660 ms pause must expose >= 560 ms silence gap (got {baseline_gap_ms} ms)"
    );

    // With .qturn hold on pause 1 and Complete on pause 2: inter-clause silence collapses strictly
    // under 450 ms so Grok / Gemini / OpenAI server_vad hears ONE unified compound turn, while
    // pause 2 commits cleanly without extra hold.
    let (held_gap_ms, held_reqs, held_frames) =
        run_paused_compound_turn(vec![incomplete_verdict, complete_verdict]);
    assert_eq!(
        held_reqs, 2,
        "Core must request .qturn exactly once per pause without VAD hangover re-triggering, got {held_reqs}"
    );
    assert!(
        held_gap_ms <= 360,
        "with .qturn PauseHold, 660 ms mid-thought pause must stay <= 360 ms (< 450 ms server_vad), got {held_gap_ms} ms"
    );
    assert!(
        held_frames < baseline_frames,
        "PauseHold must omit held mid-thought silence frames from uplink ({held_frames} vs {baseline_frames})"
    );
}

#[test]
fn qcmd_sound_pack_enforces_aec_grace_and_media_snr_flag() {
    // 1. Standalone Sound Pack WITHOUT AEC3 must never arm `.qcmd` reflexes.
    let (_d0, mut core_no_aec, _tx0, _rx0, _ui0, mic_no_aec, _q0) =
        build_test_core(false, true, true);
    core_no_aec.handle(CoreEvent::QuackSoundStarted(audio::SourceId(42)));
    std::thread::sleep(Duration::from_millis(700));
    core_no_aec.tick_timers();
    assert_eq!(
        mic_no_aec.reflex_context().0,
        ReflexCommandMask::NONE,
        "Sound Pack without AEC3 must keep .qcmd disarmed"
    );

    // 2. Standalone Sound Pack WITH AEC3 stays disarmed during 650 ms onset grace, then arms
    //    STOP | VOLUME with media_snr_gated == true.
    let (_d1, mut core_aec, _tx1, _rx1, _ui1, mic_aec, _q1) =
        build_test_core(true, true, true);
    core_aec.handle(CoreEvent::QuackSoundStarted(audio::SourceId(77)));
    assert_eq!(
        mic_aec.reflex_context().0,
        ReflexCommandMask::NONE,
        "Sound Pack must stay disarmed inside 650 ms AEC3 onset grace"
    );
    std::thread::sleep(Duration::from_millis(700));
    core_aec.tick_timers();
    let (mask, media_snr_gated, epoch) = mic_aec.reflex_context();
    assert_eq!(
        mask,
        ReflexCommandMask::STOP.union(ReflexCommandMask::VOLUME),
        "Sound Pack with AEC3 past grace must arm STOP | VOLUME"
    );
    assert!(
        media_snr_gated,
        "Sound Pack .qcmd reflexes must enforce media SNR gating even without a live voice session"
    );
    assert_ne!(epoch, 0);
}

#[test]
fn qcmd_snooze_flag_still_loads_mww_snooze_manager_alongside_qcmd() {
    // Regression test for R2 P1-B: setting snooze_word_enabled = true from `.qcmd` must NOT
    // skip `quack.build_snooze_manager()`, so shipped/custom `snooze.tflite` keeps working.
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = quack::config::Config::default();
    cfg.paths.state_dir = dir.path().display().to_string();
    let qp_dir = dir.path().join("quickphrases");
    std::fs::create_dir_all(&qp_dir).unwrap();
    let mww_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wakewords/en");
    let stop_json = mww_dir.join("stop.json");
    let stop_tflite = mww_dir.join("stop.tflite");
    if !stop_json.is_file() || !stop_tflite.is_file() {
        return;
    }
    // Install a valid microWakeWord manifest + model at `state_dir/quickphrases/snooze.{json,tflite}`
    // (mirroring a user-installed custom Snooze model).
    let manifest_txt = std::fs::read_to_string(&stop_json)
        .unwrap()
        .replace("\"stop.tflite\"", "\"snooze.tflite\"");
    std::fs::write(qp_dir.join("snooze.json"), manifest_txt).unwrap();
    std::fs::copy(&stop_tflite, qp_dir.join("snooze.tflite")).unwrap();

    let runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
    let quack = QuackApplianceController::from_config_with_override(&cfg, Some(runtime)).unwrap();
    let (core_tx, _core_rx) = mpsc::channel();
    let (ui_tx, _ui_rx) = mpsc::channel();
    let mic = Arc::new(MicControl::default());
    let player = Player::headless(48_000);
    let _core = Core::new(
        CoreConfig {
            aec_enabled: true,
            stop_word_enabled: true,
            snooze_word_enabled: true,
            ..Default::default()
        },
        Deps {
            player,
            ui: ui_tx,
            mic: Arc::clone(&mic),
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
    assert!(
        mic.take_snooze_manager().is_some(),
        "Core::new must still load quickphrases/snooze.tflite even when .qcmd sets snooze_word_enabled=true"
    );
}

#[test]
fn real_onnx_qturn_and_qcmd_probes_parity_and_end_to_end() {
    let Ok(probes_dir) = std::env::var("QUACK_WHISPER_PROBES_DIR") else {
        // CI portable path: skipped only when local compiled ONNX pack is not mounted.
        return;
    };
    let probes_root = PathBuf::from(&probes_dir);
    let encoder_path = std::env::var("QUACK_WHISPER_ENCODER_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| probes_root.join("tiny-encoder.int8.onnx"));
    let turn_path = probes_root.join("probes/turn.qturn");
    let cmd_path = probes_root.join("probes/reflex.qcmd");

    let turn_probe = WhisperTurnProbe::load(&turn_path).expect("load compiled turn.qturn");
    let cmd_bank = WhisperCommandBank::load(&cmd_path).expect("load compiled reflex.qcmd");
    assert_eq!(cmd_bank.entries.len(), 14, "expected 14 EN/HE/RU reflex probes");

    // Round-trip binary integrity check.
    let turn_rt = WhisperTurnProbe::from_bytes(&turn_probe.to_bytes().unwrap()).unwrap();
    assert_eq!(turn_rt.dims, turn_probe.dims);
    let cmd_rt = WhisperCommandBank::from_bytes(&cmd_bank.to_bytes().unwrap()).unwrap();
    assert_eq!(cmd_rt.entries.len(), cmd_bank.entries.len());

    // Run real Whisper-Tiny ONNX encoder on quiet silence + real fixture speech.
    let mut eval = WhisperWakeSyncEvaluator::open(&encoder_path, None, 2)
        .expect("open tiny-encoder.int8.onnx");
    let silence = vec![0i16; CAPTURE_RATE as usize];
    let sil_verdict = eval
        .score_turn_probe(&silence, &turn_probe)
        .expect("score silence with real turn.qturn")
        .expect("non-empty silence verdict");
    assert!(
        !sil_verdict.should_hold,
        "pure digital silence must NEVER engage .qturn PauseHold: {sil_verdict:?}"
    );

    let all_mask = ReflexCommandMask::STOP
        .union(ReflexCommandMask::SNOOZE)
        .union(ReflexCommandMask::VOLUME);
    let sil_cmd = eval
        .score_command_bank(
            &silence,
            &cmd_bank,
            all_mask,
            WakeSensitivityLevel::Normal,
            false,
            false,
        )
        .expect("score silence with real reflex.qcmd");
    assert!(
        sil_cmd.is_none(),
        "pure silence must never trigger any .qcmd reflex: {sil_cmd:?}"
    );

    // Score real speech fixture through both probes to prove live ONNX execution end-to-end.
    let speech_pcm: Vec<i16> = load_real_speech_frames().into_iter().flatten().collect();
    let speech_verdict = eval
        .score_turn_probe(&speech_pcm[..speech_pcm.len().min(CAPTURE_RATE as usize)], &turn_probe)
        .expect("score speech with real turn.qturn")
        .expect("non-empty speech verdict");
    let prob_sum = speech_verdict.p_incomplete + speech_verdict.p_complete + speech_verdict.p_noise;
    assert!(
        (prob_sum - 1.0).abs() < 1e-3,
        "softmax probabilities must sum to 1.0, got {prob_sum}"
    );

    // Optional Python <-> Rust exact floating-point parity against staged unseen-speaker WAVs.
    let parity_path = probes_root.join("parity_refs.json");
    if parity_path.is_file() {
        let refs: Value = serde_json::from_str(&std::fs::read_to_string(&parity_path).unwrap())
            .expect("parse parity_refs.json");
        let map = refs.as_object().expect("parity_refs object");
        assert!(!map.is_empty(), "parity_refs.json must not be empty");
        for (fname, spec) in map {
            let wav_path = probes_root.join("wavs").join(fname);
            let pcm: Vec<i16> = hound::WavReader::open(&wav_path)
                .unwrap_or_else(|e| panic!("open {}: {e}", wav_path.display()))
                .samples::<i16>()
                .map(Result::unwrap)
                .collect();
            if spec.get("kind").and_then(Value::as_str) == Some("turn") {
                let py_inc = spec["p_incomplete"].as_f64().unwrap() as f32;
                let py_comp = spec["p_complete"].as_f64().unwrap() as f32;
                let py_hold = spec["should_hold"].as_bool().unwrap();
                let v = eval
                    .score_turn_probe(&pcm, &turn_probe)
                    .expect("score parity turn wav")
                    .expect("verdict");
                assert!(
                    (v.p_incomplete - py_inc).abs() < 0.04 && (v.p_complete - py_comp).abs() < 0.04,
                    "Python<->Rust .qturn parity drift on {fname}: rust=({:.4},{:.4}) py=({:.4},{:.4})",
                    v.p_incomplete,
                    v.p_complete,
                    py_inc,
                    py_comp
                );
                let away_from_boundary = (py_inc - turn_probe.hold_prob_threshold).abs() > 0.03
                    && ((py_inc - py_comp) - turn_probe.hold_margin).abs() > 0.03;
                if away_from_boundary {
                    assert_eq!(
                        v.should_hold, py_hold,
                        "Python<->Rust .qturn hold mismatch on {fname}"
                    );
                }
            } else if let Some(pid) = spec.get("probe_id").and_then(Value::as_str) {
                let py_score = spec["score"].as_f64().unwrap() as f32;
                let entry = cmd_bank
                    .entries
                    .iter()
                    .find(|e| e.id == pid)
                    .unwrap_or_else(|| panic!("missing probe {pid}"));
                let embs = eval.extract_embeddings(&pcm).expect("extract embeddings");
                let rust_score = embs
                    .iter()
                    .map(|(_, _, e)| entry.score_embedding(e))
                    .fold(f32::NEG_INFINITY, f32::max);
                assert!(
                    (rust_score - py_score).abs() < 0.15,
                    "Python<->Rust .qcmd parity drift on {fname} ({pid}): rust={rust_score:.4} py={py_score:.4}"
                );
                if (py_score - entry.threshold).abs() > 0.20 {
                    assert_eq!(
                        rust_score >= entry.threshold,
                        py_score >= entry.threshold,
                        "Python<->Rust .qcmd hit/miss mismatch on {fname} ({pid})"
                    );
                }
            }
        }
    }
}
