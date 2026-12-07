// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Zero-training Open-Vocabulary Multilingual Wake Engine (`ZIPA` INT8 CTC + 3 ms STFT Wiener +
//! Window RMS Normalization + Exact Per-Phone Zero-Blank-Dilution Bayesian CTC + Siri Onset-FTM).
//!
//! Architecture on ThinkSmart View (8× Cortex-A53 @ 1.8 GHz, 2 GB RAM):
//! - **Idle CPU:** `0.0%` when the room is quiet (strictly VAD-gated via `set_speech_active`,
//!   with automatic RMS fallback for standalone/offline callers).
//! - **Active Speech CPU:** Runs `zipa-small-crctc-multi-lang-int8` (`67 MB`, `CC-BY-4.0`) on a
//!   dedicated background worker thread (`4` ORT threads → ~279 ms per 1.5 s window, RTF 0.186)
//!   every `360 ms` during speech + once `160 ms` after speech ends. Never blocks the real-time
//!   20 ms wake capture thread.
//! - **Live Zero-Training Phrase Updates:** Any phrase typed in Settings (`EN`, `HE`, `RU`,
//!   mixed-script) compiles via [`crate::g2p::compile_phrase`] in `< 1 ms` and swaps atomically
//!   without reloading the ONNX session.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::ctc_kws::{CompiledPhrase, CtcScoreResult, DEFAULT_ONSET_WEIGHT, score_compiled_phrase};
use crate::engine::{
    WakeDetection, WakeDetectorGroup, WakeEngine, WakeEngineKind, WakeSensitivityLevel,
    WakeSlotSpec,
};
use crate::fbank::KaldiFbank;
use crate::g2p::{calibrated_threshold, compile_phrase};
use crate::zipa_ffi::ZipaSession;
use crate::{Error, SAMPLE_RATE, Stats};

/// Rolling analysis window fed to ZIPA (`1.60 s` = `25,600` samples @ 16 kHz).
pub const OPEN_VOCAB_WINDOW_SAMPLES: usize = 25_600;
/// Stride between consecutive evaluations during continuous speech (`360 ms` = `5,760` samples).
const EVAL_HOP_SAMPLES: usize = 5_760;
/// Post-speech settling tail (`160 ms` = `2,560` samples) before final end-of-utterance check.
const POST_SPEECH_TAIL_SAMPLES: usize = 2_560;
/// Default ORT intra-op threads on 8-core Cortex-A53 (`4` threads -> ~279 ms / 1.5 s window).
const DEFAULT_ORT_THREADS: usize = 4;
/// Fallback RMS gate (`-48 dBFS`) when an external caller never calls `set_speech_active`.
const FALLBACK_ACTIVE_RMS: f32 = 0.004;
/// Per-slot refractory after emitting an open-vocab detection (`2.0 s` in samples).
const OPEN_VOCAB_REFRACTORY_SAMPLES: u64 = 32_000;

struct WorkerJob {
    pcm: Vec<i16>,
    at_samples: u64,
    generation: u64,
    sensitivity: WakeSensitivityLevel,
    media_playing: bool,
}

struct WorkerResult {
    generation: u64,
    detection: Option<WakeDetection>,
    cpu_s: f64,
    eval_ms: f64,
}

/// Shared runtime configuration hot-swappable without recreating the ONNX session.
struct SharedOpenVocabState {
    phrases: RwLock<Vec<CompiledPhrase>>,
    in_flight: AtomicBool,
    /// Monotonic generation bumped on reset, sensitivity/media change, or phrase hot-reload
    /// so in-flight jobs computed on stale audio/config are discarded before updating refractory.
    generation: AtomicU64,
    near_miss_log_at: Mutex<HashMap<String, Instant>>,
}

/// Discovers an installed ZIPA ONNX model file (`model.int8.onnx` or `model.onnx`) in standard
/// Quack locations or `QUACK_ZIPA_MODEL` env var.
pub fn find_zipa_model(state_dir: Option<&Path>, character_dir: Option<&Path>) -> Option<PathBuf> {
    if let Ok(env_path) = std::env::var("QUACK_ZIPA_MODEL") {
        let p = PathBuf::from(env_path.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(sd) = state_dir {
        dirs.push(sd.join("wakewords/zipa"));
        dirs.push(sd.join("models/zipa"));
    }
    if let Some(opt_root) = character_dir.and_then(|p| p.parent()).and_then(|p| p.parent()) {
        dirs.push(opt_root.join("wakewords/zipa"));
    }
    dirs.push(PathBuf::from("/opt/quack/wakewords/zipa"));
    dirs.push(PathBuf::from("/opt/home-companion/wakewords/zipa"));
    dirs.push(PathBuf::from("/usr/share/quack/wakewords/zipa"));

    for d in dirs {
        for name in ["model.int8.onnx", "model.onnx"] {
            let cand = d.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// Synchronous single-window ZIPA evaluator (used by offline parity tests & diagnostics).
pub struct ZipaSyncEvaluator {
    session: ZipaSession,
    fbank: KaldiFbank,
    lp_buf: Vec<f32>,
}

impl ZipaSyncEvaluator {
    pub fn open(
        model_path: &Path,
        ort_lib_path: Option<&Path>,
        intra_threads: usize,
    ) -> Result<Self, String> {
        let session = ZipaSession::open(model_path, ort_lib_path, intra_threads)?;
        Ok(Self {
            session,
            fbank: KaldiFbank::new(),
            lp_buf: Vec::with_capacity(256 * 128),
        })
    }

    /// Runs window RMS normalization + 3 ms STFT Wiener + Kaldi fbank + ZIPA INT8 CTC on `pcm`
    /// and scores every compiled phrase.
    pub fn score_phrases(
        &mut self,
        pcm: &[i16],
        phrases: &[CompiledPhrase],
        sensitivity: WakeSensitivityLevel,
        media_playing: bool,
    ) -> Result<Vec<(String, CtcScoreResult, f32)>, String> {
        let (n_frames, feats) = self.fbank.extract_denoised_pcm(pcm);
        if n_frames < 6 {
            return Ok(Vec::new());
        }
        let (out_frames, out_vocab) = self.session.run(&feats, n_frames, &mut self.lp_buf)?;
        let lp = &self.lp_buf[..out_frames * out_vocab];
        let mut out = Vec::with_capacity(phrases.len());
        for cp in phrases {
            let res = score_compiled_phrase(lp, out_frames, out_vocab, cp, DEFAULT_ONSET_WEIGHT);
            let slot_len = cp.pronunciations.first().map_or(6, Vec::len);
            let thr = calibrated_threshold(slot_len, sensitivity, media_playing);
            out.push((cp.phrase.clone(), res, thr));
        }
        Ok(out)
    }
}

/// Streaming VAD-gated multi-phrase Open-Vocabulary wake detector group (`WakeEngineKind::OpenVocab`).
pub struct OpenVocabGroup {
    model_path: PathBuf,
    shared: Arc<SharedOpenVocabState>,
    work_tx: Option<SyncSender<WorkerJob>>,
    result_rx: Receiver<WorkerResult>,
    worker: Option<JoinHandle<()>>,
    /// Circular 1.6 s rolling ring buffer of 16 kHz mono PCM16 audio.
    ring: Vec<i16>,
    ring_pos: usize,
    ring_filled: usize,
    /// Speech activity tracking (external WakeVadGate hint or built-in RMS fallback).
    speech_hint_seen: bool,
    speech_active: bool,
    had_speech_in_window: bool,
    samples_since_eval: usize,
    samples_since_speech_end: usize,
    pending_tail_eval: bool,
    sensitivity: WakeSensitivityLevel,
    media_playing: bool,
    last_hit_samples: Option<u64>,
    prev_hit_samples: Option<u64>,
    stats: Stats,
}

impl OpenVocabGroup {
    /// Constructs a live VAD-gated [`OpenVocabGroup`] from [`WakeSlotSpec`] entries whose
    /// `meta.path` points to a ZIPA ONNX model and `meta.phrase` is the user-typed wake text.
    pub fn new(slots: &[WakeSlotSpec]) -> Result<Self, Error> {
        let first = slots.first().ok_or_else(|| {
            Error::Model(PathBuf::from("open_vocab"), "no open-vocab slots".into())
        })?;
        let model_path = first.meta.path.clone();
        let sensitivity = first.sensitivity;

        let mut compiled = Vec::with_capacity(slots.len());
        for spec in slots {
            match compile_phrase(&spec.meta.phrase) {
                Ok(mut cp) => {
                    if !spec.meta.id.trim().is_empty() {
                        cp.id = spec.meta.id.clone();
                    }
                    if let Some(ref lang) = spec.meta.language_hint {
                        cp.language_hint = Some(lang.clone());
                    }
                    log::info!(
                        "wake slot {} (open_vocab ZIPA, zero-training): slots={} base_thr={:.2} lang={:?}",
                        crate::redacted_wake_id(&cp.id),
                        cp.pronunciations[0].len(),
                        cp.base_threshold,
                        cp.language_hint
                    );
                    compiled.push(cp);
                }
                Err(_) => {
                    log::warn!(
                        "wake_slot_load_error: skipping open-vocab slot {} (invalid_phrase)",
                        crate::redacted_wake_id(&spec.meta.id)
                    );
                }
            }
        }
        if compiled.is_empty() {
            return Err(Error::Model(
                model_path,
                "no valid compilable open-vocab wake phrases".into(),
            ));
        }

        let threads = std::env::var("QUACK_ZIPA_THREADS")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(DEFAULT_ORT_THREADS)
            .clamp(1, 8);
        let session = ZipaSession::open(&model_path, None, threads)
            .map_err(|e| Error::Model(model_path.clone(), e))?;

        let shared = Arc::new(SharedOpenVocabState {
            phrases: RwLock::new(compiled),
            in_flight: AtomicBool::new(false),
            generation: AtomicU64::new(1),
            near_miss_log_at: Mutex::new(HashMap::new()),
        });
        let worker_shared = Arc::clone(&shared);
        let (work_tx, work_rx) = mpsc::sync_channel::<WorkerJob>(1);
        let (result_tx, result_rx) = mpsc::channel::<WorkerResult>();

        let worker = std::thread::Builder::new()
            .name("wake-zipa".into())
            .spawn(move || {
                let mut session = session;
                let fbank = KaldiFbank::new();
                let mut lp_buf: Vec<f32> = Vec::with_capacity(256 * 128);

                while let Ok(job) = work_rx.recv() {
                    if job.generation != worker_shared.generation.load(Ordering::Acquire) {
                        worker_shared.in_flight.store(false, Ordering::Release);
                        continue;
                    }
                    let t0 = Instant::now();
                    let cpu0 = crate::cpu::thread_cpu_seconds();
                    let mut best_det: Option<WakeDetection> = None;

                    let (n_frames, feats) = fbank.extract_denoised_pcm(&job.pcm);
                    if n_frames >= 6
                        && job.generation == worker_shared.generation.load(Ordering::Acquire)
                    {
                        match session.run(&feats, n_frames, &mut lp_buf) {
                            Ok((out_frames, out_vocab))
                                if job.generation
                                    == worker_shared.generation.load(Ordering::Acquire) =>
                            {
                                let lp = &lp_buf[..out_frames * out_vocab];
                                let window_start_samples =
                                    job.at_samples.saturating_sub(job.pcm.len() as u64);
                                let phrases = worker_shared
                                    .phrases
                                    .read()
                                    .unwrap_or_else(|e| e.into_inner());
                                for cp in phrases.iter() {
                                    let res = score_compiled_phrase(
                                        lp,
                                        out_frames,
                                        out_vocab,
                                        cp,
                                        DEFAULT_ONSET_WEIGHT,
                                    );
                                    let slot_len = cp.pronunciations.first().map_or(6, Vec::len);
                                    let thr = calibrated_threshold(
                                        slot_len,
                                        job.sensitivity,
                                        job.media_playing,
                                    );
                                    if res.score >= thr {
                                        // Timestamp accurately at CTC match end (ZIPA frame = 20 ms = 320 samples).
                                        let offset_samples = (((res.end_frame + 1) as u64) * 320)
                                            .min(job.pcm.len() as u64);
                                        let match_at_samples = window_start_samples + offset_samples;
                                        let cand = WakeDetection {
                                            id: cp.id.clone(),
                                            phrase: cp.phrase.clone(),
                                            engine: WakeEngineKind::OpenVocab,
                                            language_hint: cp.language_hint.clone(),
                                            score: res.score,
                                            threshold: thr,
                                            at_samples: match_at_samples,
                                            at: Duration::from_secs_f64(
                                                match_at_samples as f64 / SAMPLE_RATE as f64,
                                            ),
                                        };
                                        if best_det
                                            .as_ref()
                                            .is_none_or(|cur| cand.margin() > cur.margin())
                                        {
                                            best_det = Some(cand);
                                        }
                                    } else if res.score >= thr - 0.35 {
                                        let now = Instant::now();
                                        let mut should_log = false;
                                        if let Ok(mut guard) = worker_shared.near_miss_log_at.lock()
                                        {
                                            let prev = guard.get(&cp.id).copied();
                                            if prev.is_none_or(|t| {
                                                now.duration_since(t) >= Duration::from_secs(2)
                                            }) {
                                                guard.insert(cp.id.clone(), now);
                                                should_log = true;
                                            }
                                        }
                                        if should_log {
                                            log::info!(
                                                "wake word {} (open_vocab): near miss score={:.3} (raw={:.3}, onset=-{:.3}, thr={:.3})",
                                                crate::redacted_wake_id(&cp.id),
                                                res.score,
                                                res.raw_ctc,
                                                res.onset_penalty,
                                                thr
                                            );
                                        }
                                    }
                                }
                            }
                            Ok(_) => {}
                            Err(e) => {
                                log::warn!("open_vocab ZIPA inference error: {e}");
                            }
                        }
                    }

                    let cpu_s = crate::cpu::thread_cpu_seconds() - cpu0;
                    let eval_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    worker_shared.in_flight.store(false, Ordering::Release);
                    if result_tx
                        .send(WorkerResult {
                            generation: job.generation,
                            detection: best_det,
                            cpu_s,
                            eval_ms,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .map_err(Error::Io)?;

        Ok(Self {
            model_path,
            shared,
            work_tx: Some(work_tx),
            result_rx,
            worker: Some(worker),
            ring: vec![0i16; OPEN_VOCAB_WINDOW_SAMPLES],
            ring_pos: 0,
            ring_filled: 0,
            speech_hint_seen: false,
            speech_active: false,
            had_speech_in_window: false,
            samples_since_eval: 0,
            samples_since_speech_end: 0,
            pending_tail_eval: false,
            sensitivity,
            media_playing: false,
            last_hit_samples: None,
            prev_hit_samples: None,
            stats: Stats::default(),
        })
    }

    /// Hot-reloads compiled wake phrases in `< 1 ms` without recreating the ONNX session.
    pub fn update_phrases(&self, phrases: Vec<CompiledPhrase>) {
        if let Ok(mut guard) = self.shared.phrases.write() {
            *guard = phrases;
        }
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
    }

    fn push_ring(&mut self, samples: &[i16]) {
        let cap = self.ring.len();
        for &s in samples {
            self.ring[self.ring_pos] = s;
            self.ring_pos = (self.ring_pos + 1) % cap;
        }
        self.ring_filled = (self.ring_filled + samples.len()).min(cap);
    }

    fn snapshot_ring(&self) -> Vec<i16> {
        let cap = self.ring.len();
        if self.ring_filled < cap {
            return self.ring[..self.ring_filled].to_vec();
        }
        let mut out = Vec::with_capacity(cap);
        out.extend_from_slice(&self.ring[self.ring_pos..]);
        out.extend_from_slice(&self.ring[..self.ring_pos]);
        out
    }

    /// Attempts to queue one inference job on the background worker without blocking.
    /// Returns `true` iff a job was actually accepted by the worker channel.
    fn maybe_dispatch(&mut self, at_samples: u64) -> bool {
        if self.ring_filled < 8_000 || self.shared.in_flight.load(Ordering::Acquire) {
            return false;
        }
        let Some(tx) = &self.work_tx else {
            return false;
        };
        let generation = self.shared.generation.load(Ordering::Acquire);
        let job = WorkerJob {
            pcm: self.snapshot_ring(),
            at_samples,
            generation,
            sensitivity: self.sensitivity,
            media_playing: self.media_playing,
        };
        self.shared.in_flight.store(true, Ordering::Release);
        if tx.try_send(job).is_err() {
            self.shared.in_flight.store(false, Ordering::Release);
            false
        } else {
            self.samples_since_eval = 0;
            true
        }
    }
}

impl Drop for OpenVocabGroup {
    fn drop(&mut self) {
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
        self.work_tx.take();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl WakeDetectorGroup for OpenVocabGroup {
    fn kind(&self) -> WakeEngineKind {
        WakeEngineKind::OpenVocab
    }

    fn prefers_pre_agc(&self) -> bool {
        true
    }

    fn try_update_phrases(&mut self, slots: &[WakeSlotSpec]) -> bool {
        if slots.is_empty()
            || slots
                .iter()
                .any(|s| s.meta.engine != WakeEngineKind::OpenVocab || s.meta.path != self.model_path)
        {
            return false;
        }
        let mut compiled = Vec::with_capacity(slots.len());
        for spec in slots {
            match compile_phrase(&spec.meta.phrase) {
                Ok(mut cp) => {
                    if !spec.meta.id.trim().is_empty() {
                        cp.id = spec.meta.id.clone();
                    }
                    if let Some(ref lang) = spec.meta.language_hint {
                        cp.language_hint = Some(lang.clone());
                    }
                    compiled.push(cp);
                }
                Err(_) => {
                    log::warn!(
                        "open_vocab hot-reload skipped invalid slot {}",
                        crate::redacted_wake_id(&spec.meta.id)
                    );
                }
            }
        }
        if compiled.is_empty() {
            return false;
        }
        if let Some(first) = slots.first() {
            self.sensitivity = first.sensitivity;
        }
        self.update_phrases(compiled);
        while self.result_rx.try_recv().is_ok() {}
        true
    }

    fn feed(&mut self, samples: &[i16], at_samples_start: u64) -> Result<Option<WakeDetection>, Error> {
        self.push_ring(samples);
        self.stats.samples += samples.len() as u64;
        let at_end = at_samples_start + samples.len() as u64;
        let cur_gen = self.shared.generation.load(Ordering::Acquire);

        // Drain any completed worker evaluations without blocking, discarding stale generations.
        let mut winner: Option<WakeDetection> = None;
        while let Ok(res) = self.result_rx.try_recv() {
            self.stats.invocations += 1;
            self.stats.cpu_s += res.cpu_s;
            if res.generation != cur_gen {
                continue;
            }
            if let Some(det) = res.detection {
                let inside_ref = self.last_hit_samples.is_some_and(|last| {
                    det.at_samples.saturating_sub(last) < OPEN_VOCAB_REFRACTORY_SAMPLES
                });
                if !inside_ref {
                    self.prev_hit_samples = self.last_hit_samples;
                    self.last_hit_samples = Some(det.at_samples);
                    self.stats.detections += 1;
                    log::info!(
                        "wake word {} (open_vocab ZIPA): score={:.3} thr={:.3} eval={:.0}ms",
                        crate::redacted_wake_id(&det.id),
                        det.score,
                        det.threshold,
                        res.eval_ms
                    );
                    if winner
                        .as_ref()
                        .is_none_or(|cur| det.margin() > cur.margin())
                    {
                        winner = Some(det);
                    }
                }
            }
        }

        // Determine active speech (external WakeVadGate hint or built-in RMS fallback).
        let active = if self.speech_hint_seen {
            self.speech_active
        } else {
            let rms = if samples.is_empty() {
                0.0
            } else {
                let sq: f64 = samples
                    .iter()
                    .map(|&s| {
                        let f = s as f64 / 32768.0;
                        f * f
                    })
                    .sum();
                (sq / samples.len() as f64).sqrt() as f32
            };
            rms >= FALLBACK_ACTIVE_RMS
        };

        self.samples_since_eval = self.samples_since_eval.saturating_add(samples.len());
        if active {
            self.had_speech_in_window = true;
            self.samples_since_speech_end = 0;
            self.pending_tail_eval = true;
            if self.samples_since_eval >= EVAL_HOP_SAMPLES {
                let _ = self.maybe_dispatch(at_end);
            }
        } else if self.pending_tail_eval {
            self.samples_since_speech_end =
                self.samples_since_speech_end.saturating_add(samples.len());
            if self.samples_since_speech_end >= POST_SPEECH_TAIL_SAMPLES {
                // Retry on subsequent frames if worker was busy or ring was still warming up,
                // expiring cleanly after 1.5 s of silence.
                if self.maybe_dispatch(at_end) || self.samples_since_speech_end >= 24_000 {
                    self.pending_tail_eval = false;
                    self.had_speech_in_window = false;
                }
            }
        }

        Ok(winner)
    }

    fn set_sensitivity(&mut self, sensitivity: WakeSensitivityLevel) {
        if self.sensitivity != sensitivity {
            self.sensitivity = sensitivity;
            self.shared.generation.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn set_media_playing(&mut self, playing: bool) {
        if self.media_playing != playing {
            self.media_playing = playing;
            self.shared.generation.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn set_speech_active(&mut self, active: bool) {
        self.speech_hint_seen = true;
        self.speech_active = active;
    }

    fn reset(&mut self) {
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
        self.ring.fill(0);
        self.ring_pos = 0;
        self.ring_filled = 0;
        self.had_speech_in_window = false;
        self.samples_since_eval = 0;
        self.samples_since_speech_end = 0;
        self.pending_tail_eval = false;
        self.last_hit_samples = None;
        self.prev_hit_samples = None;
        // Drain stale results already queued before the reset; any still in-flight worker result
        // carries the previous generation and will be dropped on arrival.
        while self.result_rx.try_recv().is_ok() {}
    }

    fn soft_reset(&mut self) {
        self.reset();
    }

    fn cancel_last_refractory(&mut self) {
        self.last_hit_samples = self.prev_hit_samples;
        self.stats.detections = self.stats.detections.saturating_sub(1);
    }

    fn stats(&self) -> Stats {
        self.stats
    }

    fn slot_count(&self) -> usize {
        self.shared
            .phrases
            .read()
            .map(|g| g.len())
            .unwrap_or(0)
    }

    fn recommended_pre_roll_frames(&self) -> usize {
        36 // 720 ms pre-roll covers 360 ms hop + ~279 ms async ZIPA inference + headroom cleanly
    }
}

pub struct OpenVocabEngine;

impl WakeEngine for OpenVocabEngine {
    fn kind(&self) -> WakeEngineKind {
        WakeEngineKind::OpenVocab
    }

    fn build_group(&self, slots: &[WakeSlotSpec]) -> Result<Box<dyn WakeDetectorGroup>, Error> {
        Ok(Box::new(OpenVocabGroup::new(slots)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires QUACK_ZIPA_MODEL and QUACK_ORT_LIB pointing at ARM64 ZIPA model + libonnxruntime.so"]
    fn real_audio_zipa_end_to_end_parity() {
        let model_path = PathBuf::from(
            std::env::var("QUACK_ZIPA_MODEL").expect("set QUACK_ZIPA_MODEL to model.int8.onnx"),
        );
        let ort_lib = std::env::var("QUACK_ORT_LIB").ok().map(PathBuf::from);
        let mut eval = ZipaSyncEvaluator::open(&model_path, ort_lib.as_deref(), 4)
            .expect("open ZIPA ONNX session");

        let phrases = vec![
            compile_phrase("Okay Alfred").unwrap(),
            compile_phrase("Hey Quack").unwrap(),
            compile_phrase("Computer").unwrap(),
            compile_phrase("שלום קוואק").unwrap(),
            compile_phrase("Привет Квак").unwrap(),
        ];

        // 1. Repo positive WAVs ("Okay Alfred"): English speakers (`amy`, `lessac`) must hit
        //    Okay Alfred cleanly; Italian-voice `paola` (which drops /fɹ/ -> /s/) must still rank
        //    Okay Alfred #1 with zero cross-phrase FPs across all 3 fixtures.
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        for (wav_rel, require_hit) in [
            ("fixtures/alfred/amy_okay_alfred.wav", true),
            ("fixtures/alfred/lessac_okay_alfred.wav", true),
            ("fixtures/alfred/paola_okay_alfred.wav", false),
        ] {
            let pcm = crate::wav::read_16k(&root.join(wav_rel), Some(0)).unwrap();
            let scores = eval
                .score_phrases(&pcm, &phrases, WakeSensitivityLevel::Normal, false)
                .expect("ZIPA score");
            let alfred = &scores[0];
            eprintln!(
                "RUST ZIPA POS [{wav_rel}]: Okay Alfred={:.3} (thr={:.3}, onset=-{:.3}) | Hey Quack={:.3} | Computer={:.3}",
                alfred.1.score,
                alfred.2,
                alfred.1.onset_penalty,
                scores[1].1.score,
                scores[2].1.score
            );
            if require_hit {
                assert!(
                    alfred.1.score >= alfred.2,
                    "{wav_rel}: expected Okay Alfred hit ({:.3} >= {:.3})",
                    alfred.1.score,
                    alfred.2
                );
            }
            for other in &scores[1..] {
                assert!(
                    alfred.1.score > other.1.score,
                    "{wav_rel}: expected Okay Alfred ({:.3}) to outrank {} ({:.3})",
                    alfred.1.score,
                    other.0,
                    other.1.score
                );
                assert!(
                    other.1.score < other.2,
                    "{wav_rel}: unexpected cross-phrase FP on {} ({:.3} >= {:.3})",
                    other.0,
                    other.1.score,
                    other.2
                );
            }
        }

        // 2. Repo negative WAVs: zero false accepts across all 5 multilingual phrases.
        let neg_dir = root.join("fixtures/negatives");
        if neg_dir.is_dir() {
            for entry in std::fs::read_dir(&neg_dir).unwrap().flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) != Some("wav") {
                    continue;
                }
                let pcm = crate::wav::read_16k(&p, Some(0)).unwrap();
                // Evaluate in 1.6 s sliding windows (0.8 s hop).
                let mut off = 0usize;
                while off < pcm.len() {
                    let end = (off + OPEN_VOCAB_WINDOW_SAMPLES).min(pcm.len());
                    let win = &pcm[off..end];
                    if win.len() >= 8_000 {
                        let scores = eval
                            .score_phrases(win, &phrases, WakeSensitivityLevel::Normal, false)
                            .expect("ZIPA neg score");
                        for (name, res, thr) in scores {
                            assert!(
                                res.score < thr,
                                "negative {} window [{off}..{end}] false-triggered {name} ({:.3} >= {:.3})",
                                p.display(),
                                res.score,
                                thr
                            );
                        }
                    }
                    if end == pcm.len() {
                        break;
                    }
                    off += 12_800;
                }
            }
        }

        // 3. Optional extra multilingual parity WAVs (`QUACK_ZIPA_EXTRA_WAVS_DIR`):
        //    files named `pos__<phrase>__*.wav` must trigger `<phrase>`, `neg__*.wav` must trigger none.
        if let Ok(extra_dir) = std::env::var("QUACK_ZIPA_EXTRA_WAVS_DIR") {
            let mut entries: Vec<PathBuf> = std::fs::read_dir(&extra_dir)
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("wav"))
                .collect();
            entries.sort();
            for p in entries {
                let fname = p.file_stem().unwrap().to_string_lossy().to_string();
                let pcm = crate::wav::read_16k(&p, Some(0)).unwrap();
                let scores = eval
                    .score_phrases(&pcm, &phrases, WakeSensitivityLevel::Normal, false)
                    .expect("ZIPA extra score");
                if let Some(rest) = fname.strip_prefix("pos__") {
                    let target_tag = rest.split("__").next().unwrap_or("");
                    let idx = match target_tag {
                        "hey_quack" => 1,
                        "computer" => 2,
                        "shalom_quack" => 3,
                        "privet_kvak" => 4,
                        _ => continue,
                    };
                    let (name, res, thr) = &scores[idx];
                    eprintln!(
                        "RUST ZIPA MULTILINGUAL POS [{fname}]: {name}={:.3} (raw={:.3}, onset=-{:.3}, thr={:.3})",
                        res.score, res.raw_ctc, res.onset_penalty, thr
                    );
                    assert!(
                        res.score >= *thr,
                        "expected {name} hit on {fname} ({:.3} >= {:.3})",
                        res.score,
                        thr
                    );
                } else if fname.starts_with("neg__") {
                    for (name, res, thr) in &scores {
                        assert!(
                            res.score < *thr,
                            "negative {fname} false-triggered {name} ({:.3} >= {:.3})",
                            res.score,
                            thr
                        );
                    }
                    let max_sc = scores
                        .iter()
                        .map(|(_, r, _)| r.score)
                        .fold(f32::NEG_INFINITY, f32::max);
                    eprintln!("RUST ZIPA NEG [{fname}]: max_score={max_sc:.3} (0 FP)");
                }
            }
        }
    }
}
