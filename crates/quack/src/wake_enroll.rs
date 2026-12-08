// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Off-UI-thread guided 3-step on-device wake-word enrollment worker (`WhisperWake` `.qwake`).
//!
//! Consumes 20 ms 16 kHz `CaptureFrame`s forwarded by `wake_thread` while `MicMode::Enroll` is
//! active, drives automatic hands-free utterance capture (ambient noise calibration → onset/offset
//! detection → quality gates → WhisperWake `.qwake` MAP probe compilation → live Step 3 testing
//! via [`wakeword::WhisperWakeGroup`]), and persists atomic `<id>.qwake` files into
//! `<state_dir>/wakewords/`.
//!
//! Privacy invariant: raw PCM take buffers stay in memory only during active capture and are
//! zeroed immediately after Whisper embedding extraction or cancellation (never written to disk).

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use audio::CaptureFrame;
use quack_agent::state::WakeEnrollSnapshot;
use wakeword::{
    MAX_VOICE_CLUSTERS, WakeDetectorGroup, WakeEnrollPreset, WakeModelMeta, WakeSensitivityLevel,
    WhisperPhraseProbe, WhisperWakeGroup, WhisperWakePack, compile_enrolled_qwake,
    estimate_ambient_floor_dbfs, find_whisper_wake_pack, localized_quack_presets, sanitize_wake_id,
    save_enrolled_qwake, trim_and_validate_take,
};

use crate::core::{MicControl, MicMode};

/// Number of clean takes captured per speaker enrollment pass.
pub const TAKES_PER_CLUSTER: usize = 4;
/// Number of 20 ms frames used for initial ambient noise floor estimation (500 ms).
const CALIBRATION_FRAMES: usize = 25;
/// Pre-onset ring buffer (10 × 20 ms = 200 ms) so leading consonants are never clipped.
const PRE_ONSET_FRAMES: usize = 10;
/// Consecutive frames above onset threshold to trigger capture (2 × 20 ms = 40 ms).
const ONSET_CONSECUTIVE_FRAMES: usize = 2;
/// Trailing quiet frames to end a take (21 × 20 ms = 420 ms).
const OFFSET_SILENCE_FRAMES: usize = 21;
/// Maximum raw capture length for a single take (160 × 20 ms = 3.2 s).
const MAX_CAPTURE_FRAMES: usize = 160;
/// Trailing speech-active hangover frames during live Step 3 testing (12 × 20 ms = 240 ms).
const TEST_SPEECH_HANGOVER_FRAMES: usize = 12;
/// Number of visual level-meter bars exposed to the Slint enrollment overlay.
const ENROLL_WAVE_BARS: usize = 16;

/// Live enrollment UI snapshot (polled cheaply by `QuackUiDriver` at 20 ms, zero I/O).
#[derive(Debug, Clone)]
pub struct WakeEnrollUiSnapshot {
    pub open: bool,
    pub step: i32,
    pub phase: String,
    pub phrase: String,
    pub language_code: String,
    pub language_label: String,
    pub presets: Vec<WakeEnrollPreset>,
    pub selected_preset_index: i32,
    pub custom_selected: bool,
    pub takes_done: i32,
    pub takes_total: i32,
    pub voice_clusters: i32,
    pub can_add_voice: bool,
    pub test_hits: i32,
    pub heard_flash: bool,
    pub can_save: bool,
    pub status_title: String,
    pub feedback: String,
    pub feedback_is_error: bool,
    pub wave: Vec<f32>,
}

impl Default for WakeEnrollUiSnapshot {
    fn default() -> Self {
        Self {
            open: false,
            step: 1,
            phase: "idle".into(),
            phrase: String::new(),
            language_code: "en".into(),
            language_label: "English".into(),
            presets: Vec::new(),
            selected_preset_index: 0,
            custom_selected: false,
            takes_done: 0,
            takes_total: TAKES_PER_CLUSTER as i32,
            voice_clusters: 0,
            can_add_voice: false,
            test_hits: 0,
            heard_flash: false,
            can_save: false,
            status_title: String::new(),
            feedback: String::new(),
            feedback_is_error: false,
            wave: vec![0.05; ENROLL_WAVE_BARS],
        }
    }
}

impl WakeEnrollUiSnapshot {
    pub fn to_agent_snapshot(&self) -> WakeEnrollSnapshot {
        let level = self.wave.last().copied().unwrap_or(0.0);
        WakeEnrollSnapshot {
            active: self.open,
            stage: self.phase.clone(),
            id: sanitize_wake_id(
                &self.phrase,
                (!self.language_code.trim().is_empty()).then_some(self.language_code.as_str()),
                &[],
            ),
            phrase: self.phrase.clone(),
            language_hint: (!self.language_code.trim().is_empty())
                .then(|| self.language_code.clone()),
            take_index: self.takes_done.clamp(0, u8::MAX as i32) as u8,
            takes_required: self.takes_total.clamp(1, u8::MAX as i32) as u8,
            voice_cluster: self.voice_clusters.clamp(0, u8::MAX as i32) as u8,
            heard_count: self.test_hits.max(0) as u32,
            level,
            prompt: self.status_title.clone(),
            hint: self.feedback.clone(),
            can_add_voice: self.can_add_voice,
            can_save: self.can_save,
            error: self.feedback_is_error.then(|| self.feedback.clone()),
        }
    }
}

/// Control commands sent to the background enrollment worker thread.
#[derive(Debug, Clone)]
enum EnrollCommand {
    Open {
        spoken_languages: Vec<String>,
        initial_phrase: Option<String>,
        initial_language: Option<String>,
        add_voice_target: Option<WakeModelMeta>,
    },
    SelectPreset(usize),
    SelectCustom {
        phrase: Option<String>,
        language: Option<String>,
    },
    StartRecording,
    AddAnotherVoice,
    ReRecord,
    Save,
    Cancel,
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerPhase {
    Idle,
    ChoosePreset,
    CalibratingNoise,
    WaitingForSpeech,
    CapturingTake,
    Testing,
    Error,
}

impl WorkerPhase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::ChoosePreset => "choose_preset",
            Self::CalibratingNoise => "calibrating",
            Self::WaitingForSpeech => "waiting",
            Self::CapturingTake => "recording",
            Self::Testing => "testing",
            Self::Error => "error",
        }
    }
}

/// Callback invoked after a newly recorded wake word is atomically saved to disk.
pub type OnSavedCallback = Arc<dyn Fn(String, String) + Send + Sync>;

trait EnrollProbeBackend: Send {
    fn compile(
        &self,
        id: &str,
        phrase: &str,
        language_hint: Option<String>,
        takes: &[&[i16]],
        existing_probe: Option<&WhisperPhraseProbe>,
    ) -> Result<(WhisperPhraseProbe, PathBuf, f32, f32), String>;

    fn build_tester(
        &self,
        probe: &WhisperPhraseProbe,
        encoder_path: &PathBuf,
    ) -> Result<Box<dyn WakeDetectorGroup>, String>;
}

struct WhisperEnrollBackend {
    wakewords_dir: PathBuf,
    whisper_pack: Arc<Mutex<Option<WhisperWakePack>>>,
}

impl WhisperEnrollBackend {
    fn resolve_pack(&self) -> Result<WhisperWakePack, String> {
        if let Some(pack) = self.whisper_pack.lock().unwrap().clone() {
            return Ok(pack);
        }
        let state_dir = self.wakewords_dir.parent();
        if let Some(pack) = find_whisper_wake_pack(state_dir, None) {
            *self.whisper_pack.lock().unwrap() = Some(pack.clone());
            return Ok(pack);
        }
        Err("WhisperWake pack is not installed on this device".into())
    }
}

impl EnrollProbeBackend for WhisperEnrollBackend {
    fn compile(
        &self,
        id: &str,
        phrase: &str,
        language_hint: Option<String>,
        takes: &[&[i16]],
        existing_probe: Option<&WhisperPhraseProbe>,
    ) -> Result<(WhisperPhraseProbe, PathBuf, f32, f32), String> {
        let pack = self.resolve_pack()?;
        let (probe, pos_med, neg_ceil) =
            compile_enrolled_qwake(id, phrase, language_hint, takes, &pack, existing_probe)?;
        Ok((probe, pack.encoder_path, pos_med, neg_ceil))
    }

    fn build_tester(
        &self,
        probe: &WhisperPhraseProbe,
        encoder_path: &PathBuf,
    ) -> Result<Box<dyn WakeDetectorGroup>, String> {
        let pack = self.resolve_pack().ok();
        let neg_bank_path = pack.and_then(|p| p.neg_bank_path);
        let group = WhisperWakeGroup::from_in_memory(
            encoder_path.clone(),
            vec![probe.clone()],
            neg_bank_path,
            WakeSensitivityLevel::Normal,
        )
        .map_err(|e| e.to_string())?;
        Ok(Box::new(group))
    }
}

/// Thread-safe handle owned by `QuackApplianceController` to drive on-device enrollment.
pub struct WakeEnrollController {
    cmd_tx: Sender<EnrollCommand>,
    snapshot: Arc<Mutex<WakeEnrollUiSnapshot>>,
    _worker: Mutex<Option<JoinHandle<()>>>,
}

impl WakeEnrollController {
    /// Spawns the background enrollment worker consuming `CaptureFrame`s from `frames_rx`.
    pub fn spawn(
        wakewords_dir: PathBuf,
        mic: Arc<MicControl>,
        frames_rx: Receiver<CaptureFrame>,
        ui_dirty: Arc<std::sync::atomic::AtomicBool>,
        on_saved: OnSavedCallback,
    ) -> Self {
        let pack = Arc::new(Mutex::new(find_whisper_wake_pack(
            wakewords_dir.parent(),
            None,
        )));
        Self::spawn_with_pack(wakewords_dir, pack, mic, frames_rx, ui_dirty, on_saved)
    }

    /// Spawns the background enrollment worker sharing the controller's discovered
    /// [`WhisperWakePack`] handle.
    pub fn spawn_with_pack(
        wakewords_dir: PathBuf,
        whisper_pack: Arc<Mutex<Option<WhisperWakePack>>>,
        mic: Arc<MicControl>,
        frames_rx: Receiver<CaptureFrame>,
        ui_dirty: Arc<std::sync::atomic::AtomicBool>,
        on_saved: OnSavedCallback,
    ) -> Self {
        let backend = Box::new(WhisperEnrollBackend {
            wakewords_dir: wakewords_dir.clone(),
            whisper_pack,
        });
        Self::spawn_with_backend(wakewords_dir, backend, mic, frames_rx, ui_dirty, on_saved)
    }

    fn spawn_with_backend(
        wakewords_dir: PathBuf,
        backend: Box<dyn EnrollProbeBackend>,
        mic: Arc<MicControl>,
        frames_rx: Receiver<CaptureFrame>,
        ui_dirty: Arc<std::sync::atomic::AtomicBool>,
        on_saved: OnSavedCallback,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let snapshot = Arc::new(Mutex::new(WakeEnrollUiSnapshot::default()));
        let snap_bg = Arc::clone(&snapshot);
        let worker = std::thread::Builder::new()
            .name("wake-enroll".into())
            .spawn(move || {
                let mut runner = EnrollWorker {
                    wakewords_dir,
                    backend,
                    mic,
                    ui_dirty,
                    on_saved,
                    snapshot: snap_bg,
                    phase: WorkerPhase::Idle,
                    presets: Vec::new(),
                    selected_preset: 0,
                    custom_selected: false,
                    target_id: None,
                    phrase: String::new(),
                    language_code: "en".into(),
                    language_label: "English".into(),
                    ambient_samples: Vec::new(),
                    ambient_floor_dbfs: -55.0,
                    pre_onset: VecDeque::with_capacity(PRE_ONSET_FRAMES + 1),
                    onset_streak: 0,
                    capture_buf: Vec::new(),
                    capture_frames: 0,
                    silence_streak: 0,
                    cluster_takes: Vec::new(),
                    compiled_probe: None,
                    compiled_encoder_path: None,
                    voice_count: 0,
                    live_tester: None,
                    test_speech_hangover: 0,
                    test_hits: 0,
                    last_hit_at: None,
                    feedback: String::new(),
                    feedback_is_error: false,
                    wave: VecDeque::from(vec![0.05; ENROLL_WAVE_BARS]),
                };
                runner.run(cmd_rx, frames_rx);
            })
            .expect("spawn wake-enroll worker");

        Self {
            cmd_tx,
            snapshot,
            _worker: Mutex::new(Some(worker)),
        }
    }

    pub fn snapshot(&self) -> WakeEnrollUiSnapshot {
        self.snapshot.lock().unwrap().clone()
    }

    pub fn open(
        &self,
        spoken_languages: Vec<String>,
        initial_phrase: Option<String>,
        initial_language: Option<String>,
    ) {
        let _ = self.cmd_tx.send(EnrollCommand::Open {
            spoken_languages,
            initial_phrase,
            initial_language,
            add_voice_target: None,
        });
    }

    pub fn open_add_voice(&self, spoken_languages: Vec<String>, target: WakeModelMeta) {
        let _ = self.cmd_tx.send(EnrollCommand::Open {
            spoken_languages,
            initial_phrase: Some(target.phrase.clone()),
            initial_language: target.language_hint.clone(),
            add_voice_target: Some(target),
        });
    }

    pub fn select_preset(&self, index: usize) {
        let _ = self.cmd_tx.send(EnrollCommand::SelectPreset(index));
    }

    pub fn select_custom(&self, phrase: Option<String>, language: Option<String>) {
        let _ = self.cmd_tx.send(EnrollCommand::SelectCustom { phrase, language });
    }

    pub fn start_recording(&self) {
        let _ = self.cmd_tx.send(EnrollCommand::StartRecording);
    }

    pub fn add_another_voice(&self) {
        let _ = self.cmd_tx.send(EnrollCommand::AddAnotherVoice);
    }

    pub fn re_record(&self) {
        let _ = self.cmd_tx.send(EnrollCommand::ReRecord);
    }

    pub fn save(&self) {
        let _ = self.cmd_tx.send(EnrollCommand::Save);
    }

    pub fn cancel(&self) {
        let _ = self.cmd_tx.send(EnrollCommand::Cancel);
    }
}

impl Drop for WakeEnrollController {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(EnrollCommand::Shutdown);
        if let Some(h) = self._worker.lock().unwrap().take() {
            let _ = h.join();
        }
    }
}

struct EnrollWorker {
    wakewords_dir: PathBuf,
    backend: Box<dyn EnrollProbeBackend>,
    mic: Arc<MicControl>,
    ui_dirty: Arc<std::sync::atomic::AtomicBool>,
    on_saved: OnSavedCallback,
    snapshot: Arc<Mutex<WakeEnrollUiSnapshot>>,
    phase: WorkerPhase,
    presets: Vec<WakeEnrollPreset>,
    selected_preset: usize,
    custom_selected: bool,
    target_id: Option<String>,
    phrase: String,
    language_code: String,
    language_label: String,
    ambient_samples: Vec<i16>,
    ambient_floor_dbfs: f32,
    pre_onset: VecDeque<Vec<i16>>,
    onset_streak: usize,
    capture_buf: Vec<i16>,
    capture_frames: usize,
    silence_streak: usize,
    cluster_takes: Vec<Vec<i16>>,
    compiled_probe: Option<WhisperPhraseProbe>,
    compiled_encoder_path: Option<PathBuf>,
    voice_count: usize,
    live_tester: Option<Box<dyn WakeDetectorGroup>>,
    test_speech_hangover: usize,
    test_hits: usize,
    last_hit_at: Option<Instant>,
    feedback: String,
    feedback_is_error: bool,
    wave: VecDeque<f32>,
}

impl EnrollWorker {
    fn run(&mut self, cmd_rx: Receiver<EnrollCommand>, frames_rx: Receiver<CaptureFrame>) {
        loop {
            while let Ok(cmd) = cmd_rx.try_recv() {
                if matches!(cmd, EnrollCommand::Shutdown) {
                    self.reset_to_idle();
                    return;
                }
                self.handle_command(cmd);
            }

            if self.phase == WorkerPhase::Idle
                || self.phase == WorkerPhase::ChoosePreset
                || self.phase == WorkerPhase::Error
            {
                while frames_rx.try_recv().is_ok() {}
                match cmd_rx.recv_timeout(Duration::from_millis(25)) {
                    Ok(EnrollCommand::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                        self.reset_to_idle();
                        return;
                    }
                    Ok(cmd) => self.handle_command(cmd),
                    Err(RecvTimeoutError::Timeout) => {}
                }
                continue;
            }

            match frames_rx.recv_timeout(Duration::from_millis(25)) {
                Ok(frame) => {
                    self.process_frame(frame);
                }
                Err(RecvTimeoutError::Timeout) => {
                    if self.phase == WorkerPhase::Testing {
                        self.poll_tester_async();
                    }
                    if self
                        .last_hit_at
                        .is_some_and(|t| t.elapsed() >= Duration::from_millis(1500))
                    {
                        self.last_hit_at = None;
                        self.publish_snapshot();
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.reset_to_idle();
                    return;
                }
            }
        }
    }

    fn poll_tester_async(&mut self) {
        if let Some(tester) = &mut self.live_tester
            && let Ok(Some(hit)) = tester.feed(&[], 0)
        {
            self.record_test_hit(hit.score);
            self.publish_snapshot();
        }
    }

    fn record_test_hit(&mut self, score: f32) {
        self.test_hits += 1;
        self.last_hit_at = Some(Instant::now());
        self.feedback = "Heard it!".into();
        self.feedback_is_error = false;
        log::info!(
            event = "wake_enroll_test_hit",
            id = wakeword::redacted_wake_id(&self.effective_id()),
            score = score as f64,
            hits = self.test_hits as u64;
            "enrollment test hit #{} (score {:.3})",
            self.test_hits,
            score
        );
    }

    fn handle_command(&mut self, cmd: EnrollCommand) {
        match cmd {
            EnrollCommand::Open {
                spoken_languages,
                initial_phrase,
                initial_language,
                add_voice_target,
            } => {
                self.zero_and_clear_buffers();
                self.compiled_probe = None;
                self.compiled_encoder_path = None;
                self.voice_count = 0;
                self.live_tester = None;
                self.test_speech_hangover = 0;
                self.test_hits = 0;
                self.last_hit_at = None;
                self.feedback.clear();
                self.feedback_is_error = false;
                self.presets = localized_quack_presets(&spoken_languages);
                self.selected_preset = 0;
                self.custom_selected = false;

                if let Some(target) = add_voice_target {
                    let probe_path = target
                        .cluster_paths
                        .first()
                        .cloned()
                        .unwrap_or_else(|| self.wakewords_dir.join(format!("{}.qwake", target.id)));
                    if let Ok(existing) = WhisperPhraseProbe::load(&probe_path) {
                        self.compiled_probe = Some(existing);
                        self.compiled_encoder_path = Some(target.path.clone());
                        self.voice_count = usize::from(target.voice_clusters.max(1));
                    }
                    if self.voice_count >= MAX_VOICE_CLUSTERS {
                        self.feedback = format!(
                            "Already has {MAX_VOICE_CLUSTERS} voices — re-record to replace"
                        );
                        self.feedback_is_error = true;
                        self.phase = WorkerPhase::Error;
                        self.publish_snapshot();
                        return;
                    }
                    self.target_id = Some(target.id);
                    self.phrase = target.phrase;
                    self.language_code = target.language_hint.unwrap_or_else(|| "en".into());
                    self.language_label = language_display_name(&self.language_code).into();
                    self.begin_recording_cluster();
                    return;
                }

                self.target_id = None;
                if let Some(phrase) = initial_phrase
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                {
                    if let Some(idx) = self
                        .presets
                        .iter()
                        .position(|p| p.phrase.eq_ignore_ascii_case(&phrase))
                    {
                        self.apply_preset(idx);
                    } else {
                        self.custom_selected = true;
                        self.phrase = phrase;
                        self.language_code = initial_language
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| {
                                self.presets
                                    .first()
                                    .map(|p| p.language_code.clone())
                                    .unwrap_or_else(|| "en".into())
                            });
                        self.language_label = language_display_name(&self.language_code).into();
                    }
                    self.begin_recording_cluster();
                } else {
                    self.apply_preset(0);
                    self.phase = WorkerPhase::ChoosePreset;
                    self.publish_snapshot();
                }
            }
            EnrollCommand::SelectPreset(idx) => {
                if self.phase == WorkerPhase::ChoosePreset && idx < self.presets.len() {
                    self.custom_selected = false;
                    self.apply_preset(idx);
                    self.publish_snapshot();
                }
            }
            EnrollCommand::SelectCustom { phrase, language } => {
                if self.phase == WorkerPhase::ChoosePreset {
                    self.custom_selected = true;
                    let lang = language
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| {
                            self.presets
                                .first()
                                .map(|p| p.language_code.clone())
                                .unwrap_or_else(|| "en".into())
                        });
                    self.language_code = lang;
                    self.language_label = "Custom".into();
                    self.phrase = phrase
                        .map(|p| p.trim().to_string())
                        .filter(|p| !p.is_empty())
                        .unwrap_or_else(|| "My Wake Word".into());
                    self.publish_snapshot();
                }
            }
            EnrollCommand::StartRecording => {
                if self.phase == WorkerPhase::ChoosePreset || self.phase == WorkerPhase::Error {
                    self.begin_recording_cluster();
                }
            }
            EnrollCommand::AddAnotherVoice => {
                if self.phase == WorkerPhase::Testing && self.voice_count < MAX_VOICE_CLUSTERS {
                    self.live_tester = None;
                    self.test_speech_hangover = 0;
                    self.begin_recording_cluster();
                }
            }
            EnrollCommand::ReRecord => {
                if self.phase != WorkerPhase::Idle {
                    self.compiled_probe = None;
                    self.compiled_encoder_path = None;
                    self.voice_count = 0;
                    self.live_tester = None;
                    self.test_speech_hangover = 0;
                    self.test_hits = 0;
                    self.last_hit_at = None;
                    self.begin_recording_cluster();
                }
            }
            EnrollCommand::Save => {
                if self.phase == WorkerPhase::Testing && self.compiled_probe.is_some() {
                    self.save_and_finish();
                }
            }
            EnrollCommand::Cancel | EnrollCommand::Shutdown => {
                self.reset_to_idle();
            }
        }
    }

    fn apply_preset(&mut self, idx: usize) {
        if let Some(p) = self.presets.get(idx) {
            self.selected_preset = idx;
            self.phrase = p.phrase.clone();
            self.language_code = p.language_code.clone();
            self.language_label = p.language_label.clone();
        } else {
            self.selected_preset = 0;
            self.phrase = "Hey Quack".into();
            self.language_code = "en".into();
            self.language_label = "English".into();
        }
    }

    fn begin_recording_cluster(&mut self) {
        self.zero_and_clear_buffers();
        self.feedback = "Listening to the room for a moment…".into();
        self.feedback_is_error = false;
        self.phase = WorkerPhase::CalibratingNoise;
        self.mic.set(MicMode::Enroll);
        self.publish_snapshot();
    }

    fn process_frame(&mut self, frame: CaptureFrame) {
        let bar = ((frame.level.rms_dbfs + 55.0) / 40.0).clamp(0.04, 1.0);
        if self.wave.len() >= ENROLL_WAVE_BARS {
            self.wave.pop_front();
        }
        self.wave.push_back(bar);

        match self.phase {
            WorkerPhase::CalibratingNoise => {
                self.ambient_samples.extend_from_slice(&frame.samples);
                if self.ambient_samples.len() >= CALIBRATION_FRAMES * frame.samples.len() {
                    self.ambient_floor_dbfs = estimate_ambient_floor_dbfs(&self.ambient_samples);
                    zero_i16(&mut self.ambient_samples);
                    self.ambient_samples.clear();
                    self.phase = WorkerPhase::WaitingForSpeech;
                    self.feedback = format!("Say \"{}\" naturally", self.phrase);
                    self.feedback_is_error = false;
                }
                self.publish_snapshot();
            }
            WorkerPhase::WaitingForSpeech => {
                let onset_db = (self.ambient_floor_dbfs + 10.0).max(-40.0);
                if self.pre_onset.len() >= PRE_ONSET_FRAMES {
                    if let Some(mut old) = self.pre_onset.pop_front() {
                        zero_i16(&mut old);
                    }
                }
                self.pre_onset.push_back(frame.samples.to_vec());

                if frame.level.rms_dbfs >= onset_db {
                    self.onset_streak += 1;
                    if self.onset_streak >= ONSET_CONSECUTIVE_FRAMES {
                        self.capture_buf.clear();
                        while let Some(mut pre) = self.pre_onset.pop_front() {
                            self.capture_buf.extend_from_slice(&pre);
                            zero_i16(&mut pre);
                        }
                        self.capture_frames = 1;
                        self.silence_streak = 0;
                        self.onset_streak = 0;
                        self.phase = WorkerPhase::CapturingTake;
                        self.feedback = "Hearing you…".into();
                        self.feedback_is_error = false;
                    }
                } else {
                    self.onset_streak = 0;
                }
                self.publish_snapshot();
            }
            WorkerPhase::CapturingTake => {
                self.capture_buf.extend_from_slice(&frame.samples);
                self.capture_frames += 1;
                let offset_db = (self.ambient_floor_dbfs + 6.0).max(-44.0);
                if frame.level.rms_dbfs < offset_db {
                    self.silence_streak += 1;
                } else {
                    self.silence_streak = 0;
                }

                if self.silence_streak >= OFFSET_SILENCE_FRAMES
                    || self.capture_frames >= MAX_CAPTURE_FRAMES
                {
                    self.finish_take();
                } else {
                    self.publish_snapshot();
                }
            }
            WorkerPhase::Testing => {
                let speech_gate_db = (self.ambient_floor_dbfs + 6.0).max(-42.0);
                if frame.level.rms_dbfs.is_finite() && frame.level.rms_dbfs >= speech_gate_db {
                    self.test_speech_hangover = TEST_SPEECH_HANGOVER_FRAMES;
                } else {
                    self.test_speech_hangover = self.test_speech_hangover.saturating_sub(1);
                }
                let speech_active = self.test_speech_hangover > 0;
                if let Some(tester) = &mut self.live_tester {
                    tester.set_speech_active(speech_active);
                    let at_samples = frame.index.saturating_mul(audio::FRAME_SAMPLES as u64);
                    match tester.feed(&frame.samples, at_samples) {
                        Ok(Some(hit)) => {
                            self.record_test_hit(hit.score);
                        }
                        Ok(None) => {}
                        Err(e) => {
                            log::warn!("wake_enroll live tester error: {e}");
                        }
                    }
                }
                self.publish_snapshot();
            }
            WorkerPhase::Idle | WorkerPhase::ChoosePreset | WorkerPhase::Error => {}
        }
    }

    fn finish_take(&mut self) {
        let reference = self.cluster_takes.first().map(|v| v.as_slice());
        let res = trim_and_validate_take(&self.capture_buf, self.ambient_floor_dbfs, reference);
        zero_i16(&mut self.capture_buf);
        self.capture_buf.clear();
        self.capture_frames = 0;
        self.silence_streak = 0;

        match res {
            Ok(validated) => {
                self.cluster_takes.push(validated.pcm);
                let done = self.cluster_takes.len();
                if done >= TAKES_PER_CLUSTER {
                    self.compile_probe_and_enter_testing();
                } else {
                    self.phase = WorkerPhase::WaitingForSpeech;
                    self.feedback = match done {
                        1 => "Great! Say it again".into(),
                        2 => "Step back an arm's length and say it again".into(),
                        _ => "One more time from a bit further back".into(),
                    };
                    self.feedback_is_error = false;
                    self.publish_snapshot();
                }
            }
            Err(reason) => {
                self.phase = WorkerPhase::WaitingForSpeech;
                self.feedback = reason.user_hint().into();
                self.feedback_is_error = true;
                self.publish_snapshot();
            }
        }
    }

    fn compile_probe_and_enter_testing(&mut self) {
        let id = self.effective_id();
        let lang_opt = (!self.language_code.trim().is_empty()).then(|| self.language_code.clone());
        let slices: Vec<&[i16]> = self.cluster_takes.iter().map(|v| v.as_slice()).collect();
        let built = self.backend.compile(
            &id,
            &self.phrase,
            lang_opt,
            &slices,
            self.compiled_probe.as_ref(),
        );
        // Zero raw PCM immediately (privacy invariant).
        for take in &mut self.cluster_takes {
            zero_i16(take);
        }
        self.cluster_takes.clear();

        match built {
            Ok((probe, encoder_path, pos_med, neg_max)) => {
                let next_voice = (self.voice_count + 1).min(MAX_VOICE_CLUSTERS);
                log::info!(
                    event = "wake_enroll_qwake_built",
                    id = wakeword::redacted_wake_id(&id),
                    voices = next_voice as u64,
                    threshold = probe.threshold as f64,
                    pos_med = pos_med as f64,
                    neg_max = neg_max as f64;
                    "WhisperWake .qwake compiled for {} (voices={next_voice}, thr={:.3}, pos={pos_med:.3}, neg={neg_max:.3})",
                    wakeword::redacted_wake_id(&id),
                    probe.threshold
                );
                match self.backend.build_tester(&probe, &encoder_path) {
                    Ok(tester) => {
                        self.compiled_probe = Some(probe);
                        self.compiled_encoder_path = Some(encoder_path);
                        self.voice_count = next_voice;
                        self.live_tester = Some(tester);
                        self.test_speech_hangover = 0;
                        self.test_hits = 0;
                        self.last_hit_at = None;
                        self.phase = WorkerPhase::Testing;
                        self.feedback = format!("Say \"{}\" now to test it", self.phrase);
                        self.feedback_is_error = false;
                        self.publish_snapshot();
                    }
                    Err(e) => {
                        self.feedback = format!("Couldn't start live test: {e}");
                        self.feedback_is_error = true;
                        self.phase = WorkerPhase::Error;
                        self.mic.set(MicMode::Wake);
                        self.publish_snapshot();
                    }
                }
            }
            Err(e) => {
                self.feedback = format!("Couldn't build wake word: {e}");
                self.feedback_is_error = true;
                self.phase = WorkerPhase::Error;
                self.mic.set(MicMode::Wake);
                self.publish_snapshot();
            }
        }
    }

    fn save_and_finish(&mut self) {
        let Some(ref probe) = self.compiled_probe else {
            return;
        };
        let encoder_path = self
            .compiled_encoder_path
            .clone()
            .unwrap_or_else(|| self.wakewords_dir.join("whisper-wake/tiny-encoder.int8.onnx"));
        match save_enrolled_qwake(&self.wakewords_dir, probe, &encoder_path) {
            Ok(saved_meta) => {
                log::info!(
                    event = "wake_enroll_saved",
                    id = wakeword::redacted_wake_id(&saved_meta.id),
                    voices = self.voice_count as u64;
                    "saved enrolled WhisperWake probe {} ({} voice(s))",
                    wakeword::redacted_wake_id(&saved_meta.id),
                    self.voice_count
                );
                let cb = Arc::clone(&self.on_saved);
                cb(saved_meta.id, saved_meta.phrase);
                self.reset_to_idle();
            }
            Err(e) => {
                self.feedback = format!("Couldn't save wake word: {e}");
                self.feedback_is_error = true;
                self.phase = WorkerPhase::Error;
                self.mic.set(MicMode::Wake);
                self.publish_snapshot();
            }
        }
    }

    fn effective_id(&self) -> String {
        if let Some(ref existing) = self.target_id {
            return existing.clone();
        }
        sanitize_wake_id(&self.phrase, Some(&self.language_code), &[])
    }

    fn zero_and_clear_buffers(&mut self) {
        zero_i16(&mut self.ambient_samples);
        self.ambient_samples.clear();
        while let Some(mut v) = self.pre_onset.pop_front() {
            zero_i16(&mut v);
        }
        zero_i16(&mut self.capture_buf);
        self.capture_buf.clear();
        for take in &mut self.cluster_takes {
            zero_i16(take);
        }
        self.cluster_takes.clear();
        self.onset_streak = 0;
        self.capture_frames = 0;
        self.silence_streak = 0;
    }

    fn reset_to_idle(&mut self) {
        self.zero_and_clear_buffers();
        self.compiled_probe = None;
        self.compiled_encoder_path = None;
        self.voice_count = 0;
        self.live_tester = None;
        self.test_speech_hangover = 0;
        self.target_id = None;
        self.test_hits = 0;
        self.last_hit_at = None;
        self.feedback.clear();
        self.feedback_is_error = false;
        self.phase = WorkerPhase::Idle;
        if self.mic.mode() == MicMode::Enroll {
            self.mic.set(MicMode::Wake);
            self.mic.request_reset();
        }
        self.publish_snapshot();
    }

    fn publish_snapshot(&self) {
        let open = self.phase != WorkerPhase::Idle;
        let step = match self.phase {
            WorkerPhase::Idle | WorkerPhase::ChoosePreset => 1,
            WorkerPhase::CalibratingNoise
            | WorkerPhase::WaitingForSpeech
            | WorkerPhase::CapturingTake => 2,
            WorkerPhase::Testing | WorkerPhase::Error => 3,
        };
        let takes_done = self.cluster_takes.len() as i32;
        let voice_clusters = self.voice_count as i32;
        let status_title = match self.phase {
            WorkerPhase::ChoosePreset => "Choose a wake phrase".into(),
            WorkerPhase::CalibratingNoise => "Checking room noise…".into(),
            WorkerPhase::WaitingForSpeech | WorkerPhase::CapturingTake => {
                let speaker_note = if voice_clusters > 0 {
                    format!(" · Voice {}", voice_clusters + 1)
                } else {
                    String::new()
                };
                format!(
                    "Take {} of {}{speaker_note}",
                    (takes_done + 1).min(TAKES_PER_CLUSTER as i32),
                    TAKES_PER_CLUSTER
                )
            }
            WorkerPhase::Testing => {
                if self.test_hits > 0 {
                    format!("Heard it! ({}×)", self.test_hits)
                } else {
                    "Try saying it now".into()
                }
            }
            WorkerPhase::Error => "Let's try that again".into(),
            WorkerPhase::Idle => String::new(),
        };
        let heard_flash = self
            .last_hit_at
            .is_some_and(|t| t.elapsed() < Duration::from_millis(1500));

        let next = WakeEnrollUiSnapshot {
            open,
            step,
            phase: self.phase.as_str().into(),
            phrase: self.phrase.clone(),
            language_code: self.language_code.clone(),
            language_label: self.language_label.clone(),
            presets: self.presets.clone(),
            selected_preset_index: self.selected_preset as i32,
            custom_selected: self.custom_selected,
            takes_done,
            takes_total: TAKES_PER_CLUSTER as i32,
            voice_clusters,
            can_add_voice: self.phase == WorkerPhase::Testing
                && self.voice_count < MAX_VOICE_CLUSTERS,
            test_hits: self.test_hits as i32,
            heard_flash,
            can_save: self.phase == WorkerPhase::Testing && self.compiled_probe.is_some(),
            status_title,
            feedback: self.feedback.clone(),
            feedback_is_error: self.feedback_is_error,
            wave: self.wave.iter().copied().collect(),
        };
        *self.snapshot.lock().unwrap() = next;
        self.ui_dirty
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

fn zero_i16(buf: &mut [i16]) {
    for s in buf {
        *s = 0;
    }
}

fn language_display_name(code: &str) -> &'static str {
    let base = code.trim().to_ascii_lowercase();
    let base = base.split(['-', '_']).next().unwrap_or("");
    match base {
        "en" => "English",
        "he" | "iw" => "עברית",
        "ru" => "Русский",
        "it" => "Italiano",
        "es" => "Español",
        "fr" => "Français",
        "de" => "Deutsch",
        "pt" => "Português",
        "ar" => "العربية",
        "ja" => "日本語",
        "zh" => "中文",
        "ko" => "한국어",
        _ => "Custom",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio::{FRAME_SAMPLES, Level};
    use std::sync::atomic::AtomicBool;
    use wakeword::{
        NegativeEmbeddingBank, Stats, WakeDetection, WakeEngineKind, WhisperMelExtractor,
        compile_probe_from_embeddings,
    };

    /// Deterministic pure-Rust test backend using WhisperMelExtractor + `compile_probe_from_embeddings`
    /// so `cargo test` verifies the full `.qwake` enrollment state machine without `libonnxruntime`.
    struct TestWhisperEnrollBackend {
        encoder_path: PathBuf,
    }

    fn mel_embedding(pcm: &[i16]) -> Vec<f32> {
        let ext = WhisperMelExtractor::new();
        let (t_even, mel) = ext.extract_pcm(pcm);
        let dims = 64;
        let mut out = vec![0.0f32; dims];
        if t_even > 0 {
            for b in 0..4 {
                let i0 = (b * t_even) / 4;
                let i1 = (((b + 1) * t_even) / 4).max(i0 + 1).min(t_even);
                for m in 0..16 {
                    let mel_bin = (m * 5).min(79);
                    let mut sum = 0.0f32;
                    for t in i0..i1 {
                        sum += mel[mel_bin * t_even + t];
                    }
                    out[b * 16 + m] = sum / ((i1 - i0) as f32);
                }
            }
        }
        let mean = out.iter().copied().sum::<f32>() / dims as f32;
        for x in &mut out {
            *x -= mean;
        }
        let norm = out.iter().map(|&x| x * x).sum::<f32>().sqrt();
        if norm > 1e-6 {
            for x in &mut out {
                *x /= norm;
            }
        }
        out
    }

    struct TestLiveProbeTester {
        probe: WhisperPhraseProbe,
        buf: Vec<i16>,
        speech_active: bool,
        fired: bool,
        stats: Stats,
    }

    impl WakeDetectorGroup for TestLiveProbeTester {
        fn kind(&self) -> WakeEngineKind {
            WakeEngineKind::WhisperWake
        }

        fn feed(
            &mut self,
            samples: &[i16],
            at_samples: u64,
        ) -> Result<Option<WakeDetection>, wakeword::Error> {
            self.stats.samples += samples.len() as u64;
            if self.speech_active && !samples.is_empty() {
                self.buf.extend_from_slice(samples);
                return Ok(None);
            }
            if !self.speech_active && !self.buf.is_empty() && !self.fired {
                // Trim excess hangover tail and pad 100 ms lead so mel framing matches validated takes.
                let trim_tail = (TEST_SPEECH_HANGOVER_FRAMES.saturating_sub(5)) * audio::FRAME_SAMPLES;
                let end = self.buf.len().saturating_sub(trim_tail).max(self.buf.len() / 2);
                let mut padded = vec![0i16; 1_600];
                padded.extend_from_slice(&self.buf[..end]);
                let emb = mel_embedding(&padded);
                let score = self.probe.score_embedding(&emb);
                self.stats.invocations += 1;
                self.buf.clear();
                if score >= self.probe.threshold {
                    self.fired = true;
                    self.stats.detections += 1;
                    return Ok(Some(WakeDetection {
                        id: self.probe.id.clone(),
                        phrase: self.probe.phrase.clone(),
                        engine: WakeEngineKind::WhisperWake,
                        language_hint: self.probe.language_hint.clone(),
                        score,
                        threshold: self.probe.threshold,
                        at_samples,
                        at: Duration::from_secs_f64(
                            at_samples as f64 / wakeword::SAMPLE_RATE as f64,
                        ),
                    }));
                }
            } else if !self.speech_active {
                self.buf.clear();
                self.fired = false;
            }
            Ok(None)
        }

        fn set_sensitivity(&mut self, _sensitivity: WakeSensitivityLevel) {}

        fn set_speech_active(&mut self, active: bool) {
            self.speech_active = active;
        }

        fn reset(&mut self) {
            self.buf.clear();
            self.fired = false;
        }

        fn stats(&self) -> Stats {
            self.stats
        }

        fn slot_count(&self) -> usize {
            1
        }
    }

    impl EnrollProbeBackend for TestWhisperEnrollBackend {
        fn compile(
            &self,
            id: &str,
            phrase: &str,
            language_hint: Option<String>,
            takes: &[&[i16]],
            existing_probe: Option<&WhisperPhraseProbe>,
        ) -> Result<(WhisperPhraseProbe, PathBuf, f32, f32), String> {
            let pos_embs: Vec<Vec<f32>> = takes.iter().map(|t| mel_embedding(t)).collect();
            let neg_rows: Vec<Vec<f32>> = (0..16)
                .map(|k| {
                    let mut v = vec![0.0f32; 64];
                    v[(k * 4 + 3) % 64] = -1.0;
                    v
                })
                .collect();
            let bank = NegativeEmbeddingBank::from_embeddings(&neg_rows)?;
            let (probe, pos_med, neg_ceil) = compile_probe_from_embeddings(
                id,
                phrase,
                language_hint,
                &pos_embs,
                &[],
                Some(&bank),
                existing_probe,
            )?;
            Ok((probe, self.encoder_path.clone(), pos_med, neg_ceil))
        }

        fn build_tester(
            &self,
            probe: &WhisperPhraseProbe,
            _encoder_path: &PathBuf,
        ) -> Result<Box<dyn WakeDetectorGroup>, String> {
            Ok(Box::new(TestLiveProbeTester {
                probe: probe.clone(),
                buf: Vec::new(),
                speech_active: false,
                fired: false,
                stats: Stats::default(),
            }))
        }
    }

    fn make_vocal_take(freq1: f32, freq2: f32, ms: usize) -> Vec<i16> {
        let mut out = Vec::new();
        let n = ms * 16;
        for i in 0..n {
            let t = i as f32 / 16_000.0;
            let env = (std::f32::consts::PI * (i as f32 / n as f32)).sin().powf(0.4);
            let f = freq1 + (freq2 - freq1) * (i as f32 / n as f32);
            let s = 0.28 * env * (std::f32::consts::TAU * f * t).sin();
            out.push((s * 32767.0) as i16);
        }
        out
    }

    fn send_pcm(tx: &mpsc::SyncSender<CaptureFrame>, pcm: &[i16], idx: &mut u64) {
        for chunk in pcm.chunks(FRAME_SAMPLES) {
            let mut padded = chunk.to_vec();
            padded.resize(FRAME_SAMPLES, 0);
            let level = Level::of(&padded);
            tx.send(CaptureFrame {
                samples: padded.into(),
                index: *idx,
                level,
            })
            .unwrap();
            *idx += 1;
        }
    }

    fn wait_until<F: Fn(&WakeEnrollUiSnapshot) -> bool>(
        ctrl: &WakeEnrollController,
        label: &str,
        cond: F,
    ) {
        let start = Instant::now();
        loop {
            let snap = ctrl.snapshot();
            if cond(&snap) {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "timed out waiting for {label}; last snapshot: phase={} takes={}/{} test_hits={} feedback={:?} err={}",
                snap.phase,
                snap.takes_done,
                snap.takes_total,
                snap.test_hits,
                snap.feedback,
                snap.feedback_is_error,
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn guided_enrollment_captures_four_takes_tests_live_and_saves_qwake() {
        let dir = std::env::temp_dir().join(format!("quack-enroll-worker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mic = Arc::new(MicControl::default());
        mic.set(MicMode::Wake);
        let (frame_tx, frame_rx) = mpsc::sync_channel(512);
        let dirty = Arc::new(AtomicBool::new(false));
        let saved: Arc<Mutex<Option<(String, String)>>> = Arc::new(Mutex::new(None));
        let saved_bg = Arc::clone(&saved);

        let backend = Box::new(TestWhisperEnrollBackend {
            encoder_path: dir.join("whisper-wake/tiny-encoder.int8.onnx"),
        });
        let ctrl = WakeEnrollController::spawn_with_backend(
            dir.clone(),
            backend,
            Arc::clone(&mic),
            frame_rx,
            dirty,
            Arc::new(move |id, phrase| {
                *saved_bg.lock().unwrap() = Some((id, phrase));
            }),
        );

        ctrl.open(vec!["en".into(), "he".into(), "ru".into()], None, None);
        wait_until(&ctrl, "choose_preset", |s| s.phase == "choose_preset");
        assert_eq!(ctrl.snapshot().presets.len(), 3);
        assert_eq!(ctrl.snapshot().presets[1].phrase, "היי קוואק");

        ctrl.select_preset(1);
        wait_until(&ctrl, "select_preset", |s| s.phrase == "היי קוואק");
        ctrl.start_recording();
        wait_until(&ctrl, "calibrating", |s| s.phase == "calibrating");
        assert_eq!(mic.mode(), MicMode::Enroll);

        let mut idx = 0u64;
        let quiet = vec![4i16; 9_600]; // 600 ms quiet floor
        send_pcm(&frame_tx, &quiet, &mut idx);
        wait_until(&ctrl, "waiting", |s| s.phase == "waiting");

        let silence_gap = vec![4i16; 9_600];
        let expected_prompts = [
            "Great! Say it again",
            "Step back an arm's length and say it again",
            "One more time from a bit further back",
        ];
        for k in 0..4 {
            let take = make_vocal_take(280.0 + k as f32 * 4.0, 900.0 + k as f32 * 8.0, 820);
            send_pcm(&frame_tx, &take, &mut idx);
            send_pcm(&frame_tx, &silence_gap, &mut idx);
            if k < 3 {
                wait_until(&ctrl, &format!("take {}", k + 1), |s| {
                    s.takes_done == (k + 1) as i32
                });
                assert_eq!(
                    ctrl.snapshot().feedback,
                    expected_prompts[k],
                    "unexpected Step 2 prompt after take {}",
                    k + 1
                );
            }
        }
        wait_until(&ctrl, "testing", |s| s.phase == "testing");
        assert!(ctrl.snapshot().can_save);
        assert!(ctrl.snapshot().can_add_voice);
        assert_eq!(ctrl.snapshot().voice_clusters, 1);

        let test_take = make_vocal_take(282.0, 904.0, 820);
        send_pcm(&frame_tx, &vec![4i16; 3_200], &mut idx);
        send_pcm(&frame_tx, &test_take, &mut idx);
        send_pcm(&frame_tx, &silence_gap, &mut idx);
        wait_until(&ctrl, "live_test_hit", |s| s.test_hits >= 1);

        ctrl.save();
        wait_until(&ctrl, "idle_after_save", |s| s.phase == "idle");
        assert_eq!(mic.mode(), MicMode::Wake);
        let (saved_id, saved_phrase) = saved.lock().unwrap().clone().expect("on_saved invoked");
        assert_eq!(saved_phrase, "היי קוואק");
        let qwake_file = dir.join(format!("{saved_id}.qwake"));
        assert!(qwake_file.is_file(), "expected .qwake probe at {}", qwake_file.display());
        let reloaded = WhisperPhraseProbe::load(&qwake_file).expect("reload saved .qwake");
        assert_eq!(reloaded.id, saved_id);
        assert_eq!(reloaded.phrase, "היי קוואק");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_restores_wake_mode_and_writes_nothing() {
        let dir = std::env::temp_dir().join(format!(
            "quack-enroll-cancel-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mic = Arc::new(MicControl::default());
        mic.set(MicMode::Wake);
        let (_frame_tx, frame_rx) = mpsc::sync_channel(64);
        let ctrl = WakeEnrollController::spawn(
            dir.clone(),
            Arc::clone(&mic),
            frame_rx,
            Arc::new(AtomicBool::new(false)),
            Arc::new(|_, _| {}),
        );

        ctrl.open(vec!["en".into()], Some("Hey Quack".into()), Some("en".into()));
        wait_until(&ctrl, "cancel_calibrating", |s| s.phase == "calibrating");
        assert_eq!(mic.mode(), MicMode::Enroll);

        ctrl.cancel();
        wait_until(&ctrl, "cancel_idle", |s| s.phase == "idle");
        assert_eq!(mic.mode(), MicMode::Wake);
        assert!(!dir.exists());
    }
}
