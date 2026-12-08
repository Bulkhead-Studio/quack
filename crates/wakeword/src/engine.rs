// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Pluggable, multi-engine, multi-language wake-word architecture (`ARCHITECTURE.md`).
//!
//! Supports up to [`MAX_ACTIVE_WAKE_WORDS`] (4) simultaneous wake words/languages across
//! neural `microWakeWord v2` (`.tflite` with a single shared `MwwFrontend`) and on-device
//! `Rustpotter` (`.rpw` with shared MFCC/VAD and multi-speaker clusters).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::cpu::thread_cpu_seconds;
use crate::ffi;
use crate::rustpotter_ref::{
    RPW_DEFAULT_MFCC_SIZE, RPW_SPEECH_SAFE_AVG_THRESHOLD_FLOOR, RPW_SPEECH_SAFE_THRESHOLD_FLOOR,
    RustpotterSpotter, RustpotterSpotterConfig, WakewordRef,
};
use crate::window::{Rules, SlidingWindow};
use crate::{DetectorConfig, Error, FEATURES, Model, SAMPLE_RATE, Stats};

/// Hard cap on simultaneously active wake words / languages.
pub const MAX_ACTIVE_WAKE_WORDS: usize = 4;

/// Deterministic cutoff boost applied to `microWakeWord` slots while external media is playing
/// so speaker bleed cannot falsely trigger stop/wake models without a clear nearby utterance.
pub const MWW_MEDIA_CUTOFF_BOOST: f32 = 0.12;
/// Ceiling for the `microWakeWord` media-bleed cutoff boost (existing cutoffs already above
/// this ceiling are preserved without relaxation).
pub const MWW_MEDIA_CUTOFF_CAP: f32 = 0.96;

const MIN_AUTO_ARENA: usize = 32 * 1024;

/// Built-in and extensible wake engine backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeEngineKind {
    MicroWakeWord,
    Rustpotter,
    OpenVocab,
    WhisperWake,
    External,
}

impl WakeEngineKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MicroWakeWord => "micro_wake_word",
            Self::Rustpotter => "rustpotter",
            Self::OpenVocab => "open_vocab",
            Self::WhisperWake => "whisper_wake",
            Self::External => "external",
        }
    }
}

/// Post-turn household feedback routed back to adaptive wake engines (`WhisperWake`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeFeedback {
    /// Wake-triggered turn succeeded as an addressed user command.
    Confirmed { phrase_id: String },
    /// Wake-triggered turn ended immediately as `not_addressed` (false wake / side-talk).
    RejectedFalseWake { phrase_id: String },
}

/// Household-friendly 3-level wake sensitivity mapped consistently across engines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeSensitivityLevel {
    Less,
    #[default]
    Normal,
    More,
}

impl WakeSensitivityLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Less => "less",
            Self::Normal => "normal",
            Self::More => "more",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "less" | "low" => Some(Self::Less),
            "normal" | "medium" | "default" => Some(Self::Normal),
            "more" | "high" => Some(Self::More),
            _ => None,
        }
    }

    pub fn mww_cutoff(self, base: f32) -> f32 {
        match self {
            Self::Less => (base + 0.02).min(0.99).max(base),
            Self::Normal => base,
            Self::More => (base - 0.04).max(0.0),
        }
    }

    pub fn rustpotter_delta(self) -> f32 {
        match self {
            Self::Less => 0.04,
            Self::Normal => 0.0,
            Self::More => -0.04,
        }
    }
}

/// Engine-agnostic wake-word metadata surfaced to Discovery, Settings, Tools, and MCP.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeModelMeta {
    pub id: String,
    pub phrase: String,
    pub engine: WakeEngineKind,
    /// Primary artifact path (`.json` manifest for microWakeWord; `.rpw` or `.quack-wake.json` for Rustpotter).
    pub path: PathBuf,
    /// Additional speaker-cluster `.rpw` paths for multi-speaker Rustpotter wake words.
    #[serde(default)]
    pub cluster_paths: Vec<PathBuf>,
    /// Optional ISO-639-1 spoken language hint (e.g. `"en"`, `"he"`, `"ru"`).
    #[serde(default)]
    pub language_hint: Option<String>,
    /// True when created on-device in `<state_dir>/wakewords/` (deletable, supports `+ Voice`).
    #[serde(default)]
    pub user_recorded: bool,
    /// Number of speaker voice clusters (1..=3 for Rustpotter; 0 for speaker-independent neural).
    #[serde(default)]
    pub voice_clusters: u8,
    /// True when stored under read-only `/opt` or character directories.
    #[serde(default)]
    pub read_only: bool,
}

/// Runtime slot specification passed into [`WakeManager`].
#[derive(Debug, Clone)]
pub struct WakeSlotSpec {
    pub meta: WakeModelMeta,
    pub detector_cfg: DetectorConfig,
    pub sensitivity: WakeSensitivityLevel,
}

/// Enriched wake-word detection emitted by [`WakeManager`].
#[derive(Debug, Clone, PartialEq)]
pub struct WakeDetection {
    pub id: String,
    pub phrase: String,
    pub engine: WakeEngineKind,
    pub language_hint: Option<String>,
    pub score: f32,
    pub threshold: f32,
    pub at_samples: u64,
    pub at: Duration,
}

impl WakeDetection {
    /// Positive margin above threshold used for deterministic tie-breaking across concurrent slots.
    pub fn margin(&self) -> f32 {
        self.score - self.threshold
    }
}

/// Streaming multi-slot detector group for one engine kind (shares frontend DSP across slots).
pub trait WakeDetectorGroup: Send {
    fn kind(&self) -> WakeEngineKind;
    fn feed(&mut self, samples: &[i16], at_samples: u64) -> Result<Option<WakeDetection>, Error>;
    fn set_sensitivity(&mut self, sensitivity: WakeSensitivityLevel);
    fn reset(&mut self);
    /// Resets per-utterance streaming buffers / cool-off / refractory while keeping ambient DSP
    /// noise-floor estimators (e.g. microfrontend PCAN) warm across conversation turn boundaries.
    fn soft_reset(&mut self) {
        self.reset();
    }
    /// Rolls back cool-off and refractory on the slot(s) that emitted the last detection when an
    /// outer gate (`WakeVadGate`) suppressed it, avoiding a 1-2 s retry blackout.
    fn cancel_last_refractory(&mut self) {}
    /// Optional notification of whether external media playback is active so wake/stop
    /// engines can tighten thresholds against speaker bleed.
    fn set_media_playing(&mut self, _playing: bool) {}
    /// Optional voice-activity hint (`true` while room speech is active) so async VAD-gated
    /// engines stay at `0.0%` CPU during silence.
    fn set_speech_active(&mut self, _active: bool) {}
    /// Returns `true` when this engine prefers clean post-AEC3 pre-AGC2 audio (because it owns
    /// its own PCAN or window-RMS normalization) rather than AGC2-leveled uplink audio.
    fn prefers_pre_agc(&self) -> bool {
        false
    }
    /// Attempts an in-place zero-stall hot-update of open-vocabulary phrases without reloading
    /// weights or joining background worker threads.
    fn try_update_phrases(&mut self, _slots: &[WakeSlotSpec]) -> bool {
        false
    }
    /// Optional post-turn household feedback hook for safety-gated online adaptation.
    fn record_feedback(&mut self, _feedback: WakeFeedback) {}
    fn stats(&self) -> Stats;
    fn slot_count(&self) -> usize;
    /// Recommended pre-roll frames (20 ms each) so the first word after the wake phrase isn't clipped.
    fn recommended_pre_roll_frames(&self) -> usize {
        8
    }
}

/// Pluggable wake engine factory.
pub trait WakeEngine: Send + Sync {
    fn kind(&self) -> WakeEngineKind;
    fn build_group(&self, slots: &[WakeSlotSpec]) -> Result<Box<dyn WakeDetectorGroup>, Error>;
}

// ---------------------------------------------------------------------------
// Engine 1: Shared-frontend microWakeWord v2 group
// ---------------------------------------------------------------------------

struct MwwFrontendHandle(NonNull<ffi::MwwFrontend>);
// SAFETY: exclusively owned by one thread (`MicroWakeWordGroup`).
unsafe impl Send for MwwFrontendHandle {}

impl Drop for MwwFrontendHandle {
    fn drop(&mut self) {
        // SAFETY: allocated by `mww_frontend_new` and freed once.
        unsafe { ffi::mww_frontend_free(self.0.as_ptr()) }
    }
}

/// Computes the effective `microWakeWord` sliding-window cutoff from the manifest/config
/// `base_cutoff`, active household `sensitivity`, and `media_playing` state.
pub fn mww_effective_cutoff(
    base_cutoff: f32,
    sensitivity: WakeSensitivityLevel,
    media_playing: bool,
) -> f32 {
    let sens_cutoff = sensitivity.mww_cutoff(base_cutoff);
    if media_playing {
        (sens_cutoff + MWW_MEDIA_CUTOFF_BOOST)
            .min(MWW_MEDIA_CUTOFF_CAP)
            .max(sens_cutoff)
    } else {
        sens_cutoff
    }
}

struct MwwModelSlot {
    h: NonNull<ffi::MwwModel>,
    meta: WakeModelMeta,
    rules: Rules,
    base_cutoff: f32,
    sensitivity: WakeSensitivityLevel,
    media_playing: bool,
    cutoff: f32,
    arena_size: usize,
    arena_used: usize,
    stride: usize,
}

// SAFETY: exclusively owned by `MicroWakeWordGroup`.
unsafe impl Send for MwwModelSlot {}

impl Drop for MwwModelSlot {
    fn drop(&mut self) {
        // SAFETY: allocated by `mww_model_new` and freed once.
        unsafe { ffi::mww_model_free(self.h.as_ptr()) }
    }
}

impl MwwModelSlot {
    fn new(spec: &WakeSlotSpec, model: &Model) -> Result<Self, Error> {
        let micro = &model.manifest.micro;
        let cfg = &spec.detector_cfg;
        let (mut size, grow) = match cfg.arena_bytes {
            Some(n) => (n, false),
            None => (
                micro
                    .tensor_arena_size
                    .max(MIN_AUTO_ARENA)
                    .min(cfg.arena_max.max(1)),
                true,
            ),
        };
        let h = loop {
            // SAFETY: valid model slice; shim copies bytes and returns NULL on failure.
            let p = unsafe { ffi::mww_model_new(model.bytes.as_ptr(), model.bytes.len(), size) };
            if let Some(h) = NonNull::new(p) {
                break h;
            }
            // SAFETY: thread-local error query on the thread that called `mww_model_new`.
            let code = unsafe { ffi::mww_last_error() };
            let detail = ffi::last_message();
            match code {
                ffi::MWW_ERR_ARENA => {
                    let next = (size * 3 / 2).min(cfg.arena_max);
                    if !grow || next <= size {
                        return Err(Error::Arena(size));
                    }
                    size = next;
                }
                ffi::MWW_ERR_OPS => {
                    return Err(Error::Model(model.path.clone(), format!("ops: {detail}")));
                }
                ffi::MWW_ERR_MEMORY => {
                    return Err(Error::Model(model.path.clone(), "out of memory".into()));
                }
                _ => return Err(Error::Model(model.path.clone(), detail)),
            }
        };
        // SAFETY: valid handle.
        let (arena_used, stride) = unsafe {
            (
                ffi::mww_model_arena_used(h.as_ptr()),
                ffi::mww_model_stride(h.as_ptr()).max(1) as usize,
            )
        };
        let base_cutoff = cfg
            .cutoff
            .unwrap_or(micro.probability_cutoff)
            .clamp(0.0, 1.0);
        let sensitivity = spec.sensitivity;
        let media_playing = false;
        let cutoff = mww_effective_cutoff(base_cutoff, sensitivity, media_playing);
        let window = cfg.window.unwrap_or(micro.sliding_window_size).max(1);
        let cooloff = SlidingWindow::cooloff_invocations(
            cfg.cooloff.as_secs_f64(),
            micro.feature_step_size,
            stride,
        );
        let refractory_samples = (cfg.refractory.as_secs_f64() * SAMPLE_RATE as f64).round() as u64;
        log::info!(
            "wake slot {} (microWakeWord, shared frontend): arena {size} B ({arena_used} used), stride {stride}, cutoff {cutoff:.2}, lang={:?}",
            crate::redacted_wake_id(&spec.meta.id),
            spec.meta.language_hint
        );
        Ok(Self {
            h,
            meta: spec.meta.clone(),
            rules: Rules::new(SlidingWindow::new(cutoff, window, cooloff), refractory_samples),
            base_cutoff,
            sensitivity,
            media_playing,
            cutoff,
            arena_size: size,
            arena_used,
            stride,
        })
    }

    fn recompute_cutoff(&mut self) {
        let next = mww_effective_cutoff(self.base_cutoff, self.sensitivity, self.media_playing);
        if (next - self.cutoff).abs() > f32::EPSILON {
            self.rules.window.set_cutoff(next);
            self.cutoff = next;
        }
    }

    fn set_sensitivity(&mut self, sensitivity: WakeSensitivityLevel) {
        if self.sensitivity != sensitivity {
            self.sensitivity = sensitivity;
            self.recompute_cutoff();
        }
    }

    fn set_media_playing(&mut self, playing: bool) {
        if self.media_playing != playing {
            self.media_playing = playing;
            self.recompute_cutoff();
        }
    }

    fn reset(&mut self) {
        // SAFETY: valid handle.
        let rc = unsafe { ffi::mww_model_reset(self.h.as_ptr()) };
        if rc != 0 {
            log::warn!(
                "wake slot {}: model reset failed",
                crate::redacted_wake_id(&self.meta.id)
            );
        }
        self.rules.reset();
    }
}

struct MwwStepBucket {
    frontend: MwwFrontendHandle,
    slots: Vec<MwwModelSlot>,
}

/// Runs 1..=N `microWakeWord v2` models sharing a single `MwwFrontend` per `feature_step_size`.
pub struct MicroWakeWordGroup {
    buckets: Vec<MwwStepBucket>,
    last_hit_slots: Vec<(usize, usize)>,
    stats: Stats,
}

impl MicroWakeWordGroup {
    pub fn new(slots: &[WakeSlotSpec]) -> Result<Self, Error> {
        let mut by_step: BTreeMap<u32, Vec<MwwModelSlot>> = BTreeMap::new();
        for spec in slots {
            match Model::load(&spec.meta.path) {
                Ok(model) => {
                    let step_ms = model.manifest.micro.feature_step_size;
                    match MwwModelSlot::new(spec, &model) {
                        Ok(slot) => by_step.entry(step_ms).or_default().push(slot),
                        Err(e) => {
                            log::warn!(
                                "wake_slot_load_error: skipping microWakeWord slot {} ({})",
                                crate::redacted_wake_id(&spec.meta.id),
                                crate::redacted_error_kind(&e)
                            );
                        }
                    }
                }
                Err(e) => {
                    log::warn!(
                        "wake_slot_load_error: skipping microWakeWord slot {} ({})",
                        crate::redacted_wake_id(&spec.meta.id),
                        crate::redacted_error_kind(&e)
                    );
                }
            }
        }
        let mut buckets = Vec::with_capacity(by_step.len());
        for (step_ms, step_slots) in by_step {
            let step_i32 = i32::try_from(step_ms).map_err(|_| {
                Error::Manifest(PathBuf::from("micro_wake_word"), "step_ms out of range".into())
            })?;
            // SAFETY: valid step_ms.
            let fp = unsafe { ffi::mww_frontend_new(step_i32) };
            let frontend = NonNull::new(fp).map(MwwFrontendHandle).ok_or_else(|| {
                Error::Model(
                    PathBuf::from("micro_wake_word"),
                    format!("frontend init failed: {}", ffi::last_message()),
                )
            })?;
            buckets.push(MwwStepBucket {
                frontend,
                slots: step_slots,
            });
        }
        Ok(Self {
            buckets,
            last_hit_slots: Vec::new(),
            stats: Stats::default(),
        })
    }

    pub fn slot_arenas(&self) -> Vec<(String, usize, usize, usize)> {
        self.buckets
            .iter()
            .flat_map(|b| b.slots.iter())
            .map(|s| (s.meta.id.clone(), s.arena_used, s.arena_size, s.stride))
            .collect()
    }

    /// Returns `(id, peak_window_mean, cutoff, window_size)` for every loaded slot since creation/reset.
    pub fn slot_peak_window_means(&self) -> Vec<(String, f32, f32, usize)> {
        self.buckets
            .iter()
            .flat_map(|b| b.slots.iter())
            .map(|s| {
                (
                    s.meta.id.clone(),
                    s.rules.window.peak_window_mean(),
                    s.cutoff,
                    s.rules.window.size(),
                )
            })
            .collect()
    }

    /// Returns `(id, active_cutoff)` for every loaded slot.
    pub fn slot_cutoffs(&self) -> Vec<(String, f32)> {
        self.buckets
            .iter()
            .flat_map(|b| b.slots.iter())
            .map(|s| (s.meta.id.clone(), s.cutoff))
            .collect()
    }
}

impl WakeDetectorGroup for MicroWakeWordGroup {
    fn kind(&self) -> WakeEngineKind {
        WakeEngineKind::MicroWakeWord
    }

    fn prefers_pre_agc(&self) -> bool {
        true
    }

    fn feed(&mut self, samples: &[i16], at_samples_start: u64) -> Result<Option<WakeDetection>, Error> {
        let cpu0 = thread_cpu_seconds();
        let mut best: Option<WakeDetection> = None;
        let mut slice = [0i8; FEATURES];
        let mut invoke_err = false;

        let mut hit_slots: Vec<(usize, usize)> = Vec::new();
        for (b_idx, bucket) in self.buckets.iter_mut().enumerate() {
            let mut off = 0usize;
            while off < samples.len() {
                let mut consumed = 0usize;
                let rest = &samples[off..];
                // SAFETY: valid handle, live slice & output buffer.
                let frc = unsafe {
                    ffi::mww_frontend_process(
                        bucket.frontend.0.as_ptr(),
                        rest.as_ptr(),
                        rest.len(),
                        &mut consumed,
                        slice.as_mut_ptr(),
                    )
                };
                off += consumed.min(rest.len());
                if frc < 0 {
                    invoke_err = true;
                    break;
                }
                if frc == 0 {
                    break;
                }
                let at_samples = at_samples_start + off as u64;
                for (s_idx, slot) in bucket.slots.iter_mut().enumerate() {
                    let mut prob = 0u8;
                    // SAFETY: valid handle and slice of MWW_FEATURES int8 values.
                    let mrc = unsafe {
                        ffi::mww_model_push_slice(slot.h.as_ptr(), slice.as_ptr(), &mut prob)
                    };
                    if mrc < 0 {
                        invoke_err = true;
                        continue;
                    }
                    if mrc == 1 {
                        self.stats.invocations += 1;
                        let window_mean = slot.rules.push(prob, at_samples);
                        if let Some(mean) = slot.rules.window.take_near() {
                            log::info!(
                                "wake word {}: near miss, window mean {mean:.3}",
                                crate::redacted_wake_id(&slot.meta.id)
                            );
                        }
                        if let Some(mean) = window_mean {
                            self.stats.detections += 1;
                            hit_slots.push((b_idx, s_idx));
                            let candidate = WakeDetection {
                                id: slot.meta.id.clone(),
                                phrase: slot.meta.phrase.clone(),
                                engine: WakeEngineKind::MicroWakeWord,
                                language_hint: slot.meta.language_hint.clone(),
                                score: mean,
                                threshold: slot.cutoff,
                                at_samples,
                                at: Duration::from_secs_f64(at_samples as f64 / SAMPLE_RATE as f64),
                            };
                            if best
                                .as_ref()
                                .is_none_or(|cur| candidate.margin() > cur.margin())
                            {
                                best = Some(candidate);
                            }
                        }
                    }
                }
            }
        }
        if !hit_slots.is_empty() {
            self.last_hit_slots = hit_slots;
        }
        self.stats.samples += samples.len() as u64;
        self.stats.cpu_s += thread_cpu_seconds() - cpu0;
        if invoke_err {
            Err(Error::Invoke)
        } else {
            Ok(best)
        }
    }

    fn set_sensitivity(&mut self, sensitivity: WakeSensitivityLevel) {
        for bucket in &mut self.buckets {
            for slot in &mut bucket.slots {
                slot.set_sensitivity(sensitivity);
            }
        }
    }

    fn set_media_playing(&mut self, playing: bool) {
        for bucket in &mut self.buckets {
            for slot in &mut bucket.slots {
                slot.set_media_playing(playing);
            }
        }
    }

    fn reset(&mut self) {
        for bucket in &mut self.buckets {
            // SAFETY: valid handle.
            unsafe { ffi::mww_frontend_reset(bucket.frontend.0.as_ptr()) };
            for slot in &mut bucket.slots {
                slot.reset();
            }
        }
        self.last_hit_slots.clear();
    }

    fn soft_reset(&mut self) {
        // Reset model streaming tensors + sliding window + refractory WITHOUT calling
        // `mww_frontend_reset`, preserving converged PCAN ambient noise estimates.
        for bucket in &mut self.buckets {
            for slot in &mut bucket.slots {
                slot.reset();
            }
        }
        self.last_hit_slots.clear();
    }

    fn cancel_last_refractory(&mut self) {
        for (b_idx, s_idx) in self.last_hit_slots.drain(..) {
            if let Some(slot) = self.buckets.get_mut(b_idx).and_then(|b| b.slots.get_mut(s_idx)) {
                slot.rules.cancel_last_refractory();
                self.stats.detections = self.stats.detections.saturating_sub(1);
            }
        }
    }

    fn stats(&self) -> Stats {
        self.stats
    }

    fn slot_count(&self) -> usize {
        self.buckets.iter().map(|b| b.slots.len()).sum()
    }
}

pub struct MicroWakeWordEngine;

impl WakeEngine for MicroWakeWordEngine {
    fn kind(&self) -> WakeEngineKind {
        WakeEngineKind::MicroWakeWord
    }

    fn build_group(&self, slots: &[WakeSlotSpec]) -> Result<Box<dyn WakeDetectorGroup>, Error> {
        Ok(Box::new(MicroWakeWordGroup::new(slots)?))
    }
}

// ---------------------------------------------------------------------------
// Engine 2: Lean zero-alloc Rustpotter (.rpw) group with multi-speaker clusters
// ---------------------------------------------------------------------------

struct RustpotterDimBucket {
    spotter: RustpotterSpotter,
    metas: Vec<WakeModelMeta>,
}

/// Runs 1..=N `Rustpotter` `.rpw` wake words sharing one MFCC/VAD frontend per `mfcc_size`.
pub struct RustpotterGroup {
    buckets: Vec<RustpotterDimBucket>,
    stats: Stats,
}

impl RustpotterGroup {
    pub fn new(slots: &[WakeSlotSpec]) -> Result<Self, Error> {
        let mut by_dim: BTreeMap<u16, Vec<(WakeModelMeta, Vec<WakewordRef>, WakeSensitivityLevel)>> =
            BTreeMap::new();
        for spec in slots {
            let sidecar = spec
                .meta
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".quack-wake.json"))
                .then(|| {
                    std::fs::read_to_string(&spec.meta.path)
                        .ok()
                        .and_then(|raw| {
                            serde_json::from_str::<crate::enroll::QuackWakeSidecar>(&raw).ok()
                        })
                })
                .flatten();
            let legacy_sidecar_version = sidecar
                .as_ref()
                .map(|sc| sc.version)
                .filter(|&v| v < crate::enroll::QUACK_WAKE_SIDECAR_VERSION);
            let sidecar_th = sidecar
                .as_ref()
                .map(|sc| sc.calibrated_threshold)
                .filter(|v| v.is_finite() && *v > 0.0);
            let sidecar_avg_th = sidecar
                .as_ref()
                .map(|sc| sc.calibrated_avg_threshold)
                .filter(|v| v.is_finite() && *v > 0.0);
            let paths = if spec.meta.cluster_paths.is_empty() {
                vec![spec.meta.path.clone()]
            } else {
                spec.meta.cluster_paths.clone()
            };
            let mut clusters = Vec::new();
            let mut neg_pcm: Option<Vec<i16>> = None;
            for p in &paths {
                match WakewordRef::load_from_file(p) {
                    Ok(mut rpw) => {
                        if let Some(cut) = spec.detector_cfg.cutoff {
                            rpw.threshold = Some(cut);
                        } else if let Some(legacy_ver) = legacy_sidecar_version {
                            let neg = neg_pcm
                                .get_or_insert_with(crate::enroll::synthetic_kitchen_negative_pcm);
                            let (cal_th, cal_avg, pos_med, peak_neg) =
                                crate::rustpotter_ref::calibrate_cluster_thresholds(&rpw, neg);
                            // Never auto-downgrade a sidecar's existing threshold below the
                            // speech-safe floor (`0.52`), and preserve sane existing sidecar
                            // thresholds (`0.52..=0.62`) instead of pulling them down with
                            // synthetic negatives.
                            let existing_th = sidecar_th.or(rpw.threshold);
                            let th = match existing_th {
                                Some(ex) if (RPW_SPEECH_SAFE_THRESHOLD_FLOOR..=0.62).contains(&ex) => {
                                    ex.max(cal_th)
                                }
                                _ => cal_th.max(RPW_SPEECH_SAFE_THRESHOLD_FLOOR),
                            };
                            let existing_avg = sidecar_avg_th.or(rpw.avg_threshold);
                            let avg_th = match existing_avg {
                                Some(ex)
                                    if (RPW_SPEECH_SAFE_AVG_THRESHOLD_FLOOR..=0.48)
                                        .contains(&ex) =>
                                {
                                    ex.max(cal_avg)
                                }
                                _ => cal_avg.max(RPW_SPEECH_SAFE_AVG_THRESHOLD_FLOOR),
                            };
                            log::info!(
                                "wake_slot_recalibrated: {} legacy v{legacy_ver} -> th={th:.3} avg_th={avg_th:.3} (existing={existing_th:?}, pos_med={pos_med:.3}, peak_neg={peak_neg:.3})",
                                crate::redacted_wake_id(&spec.meta.id)
                            );
                            rpw.threshold = Some(th);
                            rpw.avg_threshold = Some(avg_th);
                        } else {
                            // Harden any previously saved v3 or bare `.rpw` cluster whose
                            // calibrated threshold fell below the speech-safe floor (`0.52`).
                            let th = rpw
                                .threshold
                                .or(sidecar_th)
                                .unwrap_or(RPW_SPEECH_SAFE_THRESHOLD_FLOOR)
                                .max(RPW_SPEECH_SAFE_THRESHOLD_FLOOR);
                            let avg_th = rpw
                                .avg_threshold
                                .or(sidecar_avg_th)
                                .unwrap_or(0.42)
                                .max(RPW_SPEECH_SAFE_AVG_THRESHOLD_FLOOR);
                            rpw.threshold = Some(th);
                            rpw.avg_threshold = Some(avg_th);
                        }
                        clusters.push(rpw);
                    }
                    Err(_) => {
                        log::warn!(
                            "wake_slot_load_error: skipping rustpotter cluster for {} (cluster_load_error)",
                            crate::redacted_wake_id(&spec.meta.id)
                        );
                    }
                }
            }
            if clusters.is_empty() {
                continue;
            }
            let dim = clusters[0].mfcc_size;
            clusters.retain(|c| c.mfcc_size == dim);
            by_dim
                .entry(dim)
                .or_default()
                .push((spec.meta.clone(), clusters, spec.sensitivity));
        }

        let mut buckets = Vec::with_capacity(by_dim.len());
        for (dim, entries) in by_dim {
            let mut spotter = RustpotterSpotter::new(RustpotterSpotterConfig {
                mfcc_size: dim,
                ..Default::default()
            });
            let mut metas = Vec::with_capacity(entries.len());
            let mut sens = WakeSensitivityLevel::Normal;
            for (meta, clusters, s) in entries {
                sens = s;
                let n_clusters = clusters.len();
                let first_th = clusters
                    .first()
                    .and_then(|c| c.threshold)
                    .unwrap_or(RPW_SPEECH_SAFE_THRESHOLD_FLOOR);
                let first_avg = clusters.first().and_then(|c| c.avg_threshold).unwrap_or(0.42);
                if spotter.add_slot(clusters).is_err() {
                    log::warn!(
                        "wake_slot_load_error: skipping rustpotter slot {} (slot_init_error)",
                        crate::redacted_wake_id(&meta.id)
                    );
                    continue;
                }
                log::info!(
                    "wake slot {} (rustpotter, shared MFCC dim={dim}): {n_clusters} voice cluster(s), th={first_th:.3}, avg_th={first_avg:.3}, lang={:?}",
                    crate::redacted_wake_id(&meta.id),
                    meta.language_hint
                );
                metas.push(meta);
            }
            spotter.set_sensitivity_delta(sens.rustpotter_delta());
            if !metas.is_empty() {
                buckets.push(RustpotterDimBucket { spotter, metas });
            }
        }
        Ok(Self {
            buckets,
            stats: Stats::default(),
        })
    }

    /// Construct a lightweight live-test group directly from in-memory `WakewordRef` clusters.
    pub fn from_in_memory(
        id: String,
        phrase: String,
        language_hint: Option<String>,
        clusters: Vec<WakewordRef>,
        sensitivity: WakeSensitivityLevel,
    ) -> Result<Self, Error> {
        let dim = clusters
            .first()
            .map(|c| c.mfcc_size)
            .unwrap_or(RPW_DEFAULT_MFCC_SIZE);
        let mut spotter = RustpotterSpotter::new(RustpotterSpotterConfig {
            mfcc_size: dim,
            ..Default::default()
        });
        spotter
            .add_slot(clusters)
            .map_err(|e| Error::Model(PathBuf::from(&id), e))?;
        spotter.set_sensitivity_delta(sensitivity.rustpotter_delta());
        let meta = WakeModelMeta {
            id,
            phrase,
            engine: WakeEngineKind::Rustpotter,
            path: PathBuf::new(),
            cluster_paths: Vec::new(),
            language_hint,
            user_recorded: true,
            voice_clusters: 1,
            read_only: false,
        };
        Ok(Self {
            buckets: vec![RustpotterDimBucket {
                spotter,
                metas: vec![meta],
            }],
            stats: Stats::default(),
        })
    }
}

impl WakeDetectorGroup for RustpotterGroup {
    fn kind(&self) -> WakeEngineKind {
        WakeEngineKind::Rustpotter
    }

    fn feed(&mut self, samples: &[i16], at_samples_start: u64) -> Result<Option<WakeDetection>, Error> {
        let cpu0 = thread_cpu_seconds();
        let mut best: Option<WakeDetection> = None;
        let at_samples = at_samples_start + samples.len() as u64;
        for bucket in &mut self.buckets {
            if let Some(hit) = bucket.spotter.feed_i16(samples)
                && let Some(meta) = bucket.metas.get(hit.slot_index)
            {
                self.stats.detections += 1;
                let candidate = WakeDetection {
                    id: meta.id.clone(),
                    phrase: meta.phrase.clone(),
                    engine: WakeEngineKind::Rustpotter,
                    language_hint: meta.language_hint.clone(),
                    score: hit.score,
                    threshold: hit.threshold,
                    at_samples,
                    at: Duration::from_secs_f64(at_samples as f64 / SAMPLE_RATE as f64),
                };
                if best
                    .as_ref()
                    .is_none_or(|cur| candidate.margin() > cur.margin())
                {
                    best = Some(candidate);
                }
            }
            if let Some(near) = bucket.spotter.take_near()
                && let Some(meta) = bucket.metas.get(near.slot_index)
            {
                log::info!(
                    "wake word {} (rustpotter): near miss, score={:.3}/{:.3} avg={:.3}/{:.3} frames={}",
                    crate::redacted_wake_id(&meta.id),
                    near.score,
                    near.threshold,
                    near.avg_score,
                    near.avg_threshold,
                    near.frames
                );
            }
        }
        self.stats.invocations = self.buckets.iter().map(|b| b.spotter.invocations).sum();
        self.stats.samples += samples.len() as u64;
        self.stats.cpu_s += thread_cpu_seconds() - cpu0;
        Ok(best)
    }

    fn set_sensitivity(&mut self, sensitivity: WakeSensitivityLevel) {
        let delta = sensitivity.rustpotter_delta();
        for bucket in &mut self.buckets {
            bucket.spotter.set_sensitivity_delta(delta);
        }
    }

    fn reset(&mut self) {
        for bucket in &mut self.buckets {
            bucket.spotter.reset();
        }
    }

    fn stats(&self) -> Stats {
        self.stats
    }

    fn slot_count(&self) -> usize {
        self.buckets.iter().map(|b| b.metas.len()).sum()
    }

    fn recommended_pre_roll_frames(&self) -> usize {
        20 // 400 ms pre-roll covers non-eager countdown cleanly
    }
}

pub struct RustpotterEngine;

impl WakeEngine for RustpotterEngine {
    fn kind(&self) -> WakeEngineKind {
        WakeEngineKind::Rustpotter
    }

    fn build_group(&self, slots: &[WakeSlotSpec]) -> Result<Box<dyn WakeDetectorGroup>, Error> {
        Ok(Box::new(RustpotterGroup::new(slots)?))
    }
}

// ---------------------------------------------------------------------------
// WakeManager: coordinates up to 4 concurrent active wake slots across engines
// ---------------------------------------------------------------------------

pub struct WakeManager {
    groups: Vec<Box<dyn WakeDetectorGroup>>,
    active_metas: Vec<WakeModelMeta>,
    total_samples: u64,
    refractory_samples: u64,
    last_reported: Option<u64>,
    prev_last_reported: Option<u64>,
    last_winner_group: Option<usize>,
    stats: Stats,
}

impl WakeManager {
    /// Builds a multi-engine [`WakeManager`] from up to [`MAX_ACTIVE_WAKE_WORDS`] slot specs.
    /// Individual corrupt/missing slots are logged and skipped without failing healthy slots.
    pub fn from_slots(slots: &[WakeSlotSpec], refractory: Duration) -> Result<Self, Error> {
        Self::from_slots_with_limit(slots, refractory, MAX_ACTIVE_WAKE_WORDS)
    }

    /// Builds a multi-engine [`WakeManager`] from up to `max_slots` slot specs (used by stop-word
    /// groups that combine bundled neural models with multilingual user `.rpw` drop-ins).
    pub fn from_slots_with_limit(
        slots: &[WakeSlotSpec],
        refractory: Duration,
        max_slots: usize,
    ) -> Result<Self, Error> {
        let cap = max_slots.max(1);
        let capped = &slots[..slots.len().min(cap)];
        if slots.len() > cap {
            log::warn!(
                "requested {} active slots; capping to limit={}",
                slots.len(),
                cap
            );
        }
        let mww_specs: Vec<WakeSlotSpec> = capped
            .iter()
            .filter(|s| s.meta.engine == WakeEngineKind::MicroWakeWord)
            .cloned()
            .collect();
        let rpw_specs: Vec<WakeSlotSpec> = capped
            .iter()
            .filter(|s| s.meta.engine == WakeEngineKind::Rustpotter)
            .cloned()
            .collect();
        let ov_specs: Vec<WakeSlotSpec> = capped
            .iter()
            .filter(|s| s.meta.engine == WakeEngineKind::OpenVocab)
            .cloned()
            .collect();
        let ww_specs: Vec<WakeSlotSpec> = capped
            .iter()
            .filter(|s| s.meta.engine == WakeEngineKind::WhisperWake)
            .cloned()
            .collect();

        let mut groups: Vec<Box<dyn WakeDetectorGroup>> = Vec::new();
        let mut loaded_metas: Vec<WakeModelMeta> = Vec::new();
        if !ww_specs.is_empty() {
            match crate::whisper_wake::WhisperWakeEngine.build_group(&ww_specs) {
                Ok(g) if g.slot_count() > 0 => {
                    loaded_metas.extend(ww_specs.iter().map(|s| s.meta.clone()));
                    groups.push(g);
                }
                Ok(_) => {}
                Err(e) => {
                    if mww_specs.is_empty() && rpw_specs.is_empty() && ov_specs.is_empty() {
                        return Err(e);
                    }
                    log::warn!(
                        "wake manager: whisper_wake group unavailable, continuing with fallback engines ({})",
                        crate::redacted_error_kind(&e)
                    );
                }
            }
        }
        if !mww_specs.is_empty() {
            let g = MicroWakeWordEngine.build_group(&mww_specs)?;
            if g.slot_count() > 0 {
                loaded_metas.extend(mww_specs.iter().map(|s| s.meta.clone()));
                groups.push(g);
            }
        }
        if !rpw_specs.is_empty() {
            let g = RustpotterEngine.build_group(&rpw_specs)?;
            if g.slot_count() > 0 {
                loaded_metas.extend(rpw_specs.iter().map(|s| s.meta.clone()));
                groups.push(g);
            }
        }
        if !ov_specs.is_empty() {
            match crate::open_vocab::OpenVocabEngine.build_group(&ov_specs) {
                Ok(g) if g.slot_count() > 0 => {
                    loaded_metas.extend(ov_specs.iter().map(|s| s.meta.clone()));
                    groups.push(g);
                }
                Ok(_) => {}
                Err(e) => {
                    // If other engines succeeded, log and degrade gracefully instead of aborting boot.
                    if groups.is_empty() {
                        return Err(e);
                    }
                    log::warn!(
                        "wake manager: open_vocab group unavailable, continuing with fallback engines ({})",
                        crate::redacted_error_kind(&e)
                    );
                }
            }
        }
        let active_metas = loaded_metas;
        Ok(Self {
            groups,
            active_metas,
            total_samples: 0,
            refractory_samples: (refractory.as_secs_f64() * SAMPLE_RATE as f64).round() as u64,
            last_reported: None,
            prev_last_reported: None,
            last_winner_group: None,
            stats: Stats::default(),
        })
    }

    pub fn from_groups(
        groups: Vec<Box<dyn WakeDetectorGroup>>,
        active_metas: Vec<WakeModelMeta>,
        refractory: Duration,
    ) -> Self {
        Self {
            groups,
            active_metas,
            total_samples: 0,
            refractory_samples: (refractory.as_secs_f64() * SAMPLE_RATE as f64).round() as u64,
            last_reported: None,
            prev_last_reported: None,
            last_winner_group: None,
            stats: Stats::default(),
        }
    }

    pub fn feed(&mut self, samples: &[i16]) -> Result<Option<WakeDetection>, Error> {
        self.feed_with_taps(samples, samples)
    }

    /// Feeds each active engine group its preferred audio tap (`pre_agc` for engines with built-in
    /// PCAN / window RMS normalization, `post_agc` for engines like `Rustpotter` whose absolute
    /// RMS gates are calibrated on AGC2-leveled audio).
    pub fn feed_with_taps(
        &mut self,
        post_agc: &[i16],
        pre_agc: &[i16],
    ) -> Result<Option<WakeDetection>, Error> {
        let start = self.total_samples;
        let mut winner: Option<(usize, WakeDetection)> = None;
        let mut last_err = None;
        for (g_idx, g) in self.groups.iter_mut().enumerate() {
            let tap = if g.prefers_pre_agc() { pre_agc } else { post_agc };
            match g.feed(tap, start) {
                Ok(Some(det)) => {
                    if winner
                        .as_ref()
                        .is_none_or(|(_, cur)| det.margin() > cur.margin())
                    {
                        winner = Some((g_idx, det));
                    }
                }
                Ok(None) => {}
                Err(e) => last_err = Some(e),
            }
        }
        self.total_samples += post_agc.len() as u64;
        self.stats.samples = self.total_samples;
        self.stats.invocations = self.groups.iter().map(|g| g.stats().invocations).sum();
        self.stats.cpu_s = self.groups.iter().map(|g| g.stats().cpu_s).sum();

        if let Some((g_idx, det)) = winner {
            if let Some(last) = self.last_reported
                && det.at_samples.saturating_sub(last) < self.refractory_samples
            {
                log::debug!(
                    "wake manager: suppressed detection {} inside global refractory",
                    crate::redacted_wake_id(&det.id)
                );
                return Ok(None);
            }
            self.prev_last_reported = self.last_reported;
            self.last_reported = Some(det.at_samples);
            self.last_winner_group = Some(g_idx);
            self.stats.detections += 1;
            return Ok(Some(det));
        }
        if let Some(e) = last_err {
            return Err(e);
        }
        Ok(None)
    }

    /// Attempts an in-place zero-stall hot-update when both the current manager and the incoming
    /// slots share a single hot-updatable engine group (`WhisperWake` or `OpenVocab`).
    pub fn try_hot_update_open_vocab(&mut self, slots: &[WakeSlotSpec]) -> bool {
        if self.groups.len() != 1
            || !matches!(
                self.groups[0].kind(),
                WakeEngineKind::OpenVocab | WakeEngineKind::WhisperWake
            )
        {
            return false;
        }
        let capped = &slots[..slots.len().min(MAX_ACTIVE_WAKE_WORDS)];
        if !self.groups[0].try_update_phrases(capped) {
            return false;
        }
        self.active_metas = capped.iter().map(|s| s.meta.clone()).collect();
        self.last_reported = None;
        self.prev_last_reported = None;
        self.last_winner_group = None;
        true
    }

    /// Delivers post-turn confirmation or false-wake feedback to adaptive wake groups.
    pub fn record_feedback(&mut self, feedback: WakeFeedback) {
        for g in &mut self.groups {
            g.record_feedback(feedback.clone());
        }
    }

    pub fn set_sensitivity(&mut self, sensitivity: WakeSensitivityLevel) {
        for g in &mut self.groups {
            g.set_sensitivity(sensitivity);
        }
    }

    pub fn set_media_playing(&mut self, playing: bool) {
        for g in &mut self.groups {
            g.set_media_playing(playing);
        }
    }

    pub fn set_speech_active(&mut self, active: bool) {
        for g in &mut self.groups {
            g.set_speech_active(active);
        }
    }

    pub fn reset(&mut self) {
        for g in &mut self.groups {
            g.reset();
        }
        self.last_reported = None;
        self.prev_last_reported = None;
        self.last_winner_group = None;
    }

    /// Resets per-utterance model/window/refractory state while preserving warm PCAN ambient
    /// noise estimates across conversation turns.
    pub fn soft_reset(&mut self) {
        for g in &mut self.groups {
            g.soft_reset();
        }
        self.last_reported = None;
        self.prev_last_reported = None;
        self.last_winner_group = None;
    }

    /// Rolls back global + winning-group refractory and cool-off when an outer gate (`WakeVadGate`)
    /// suppresses a detection so an immediate voiced retry is never deafened.
    pub fn cancel_last_refractory(&mut self) {
        self.last_reported = self.prev_last_reported;
        if let Some(g_idx) = self.last_winner_group.take() {
            if let Some(g) = self.groups.get_mut(g_idx) {
                g.cancel_last_refractory();
            }
            self.stats.detections = self.stats.detections.saturating_sub(1);
        }
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    pub fn active_count(&self) -> usize {
        self.groups.iter().map(|g| g.slot_count()).sum()
    }

    pub fn active_metas(&self) -> &[WakeModelMeta] {
        &self.active_metas
    }

    pub fn recommended_pre_roll_frames(&self) -> usize {
        self.groups
            .iter()
            .map(|g| g.recommended_pre_roll_frames())
            .max()
            .unwrap_or(8)
    }

    pub fn is_empty(&self) -> bool {
        self.active_count() == 0
    }
}

/// Inspect a single microWakeWord v2 `.json` manifest into [`WakeModelMeta`].
pub fn inspect_mww_manifest(path: &Path, read_only: bool) -> Option<WakeModelMeta> {
    if path.extension().and_then(|e| e.to_str()) != Some("json") {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    if v.get("type").and_then(|t| t.as_str()) != Some("micro") {
        return None;
    }
    let model_file = v.get("model").and_then(|m| m.as_str())?;
    let tflite_path = path.parent()?.join(model_file);
    if !tflite_path.is_file() {
        return None;
    }
    let id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())?;
    let phrase = v
        .get("wake_word")
        .and_then(|w| w.as_str())
        .unwrap_or(&id)
        .trim()
        .to_string();
    let language_hint = if id == "hey_quack" {
        // `"Hey Quack"` is a universal multilingual proper brand wake phrase.
        None
    } else {
        v.get("trained_languages")
            .and_then(|l| l.as_array())
            .and_then(|arr| {
                if arr.len() == 1 {
                    arr[0].as_str().map(|s| s.trim().to_ascii_lowercase())
                } else {
                    None
                }
            })
            .filter(|s| !s.is_empty())
    };
    Some(WakeModelMeta {
        id,
        phrase,
        engine: WakeEngineKind::MicroWakeWord,
        path: path.to_path_buf(),
        cluster_paths: Vec::new(),
        language_hint,
        user_recorded: false,
        voice_clusters: 0,
        read_only,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Detector, wav};

    fn fixture_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    #[test]
    fn shared_frontend_matches_standalone_detector_bit_for_bit() {
        let manifest = fixture_root().join("fixtures/okay_alfred/okay_alfred.json");
        let wav_path = fixture_root().join("fixtures/alfred/amy_okay_alfred.wav");
        if !manifest.is_file() || !wav_path.is_file() {
            return;
        }
        let samples = wav::read_16k(&wav_path, Some(0)).unwrap();
        let model = Model::load(&manifest).unwrap();
        let mut standalone = Detector::new(&model, &DetectorConfig::default()).unwrap();
        let mut det_standalone = None;
        for c in samples.chunks(320) {
            if let Some(d) = standalone.feed(c).unwrap() {
                det_standalone = Some(d);
                break;
            }
        }
        let det_standalone = det_standalone.expect("standalone detection");

        let meta = inspect_mww_manifest(&manifest, true).unwrap();
        let spec = WakeSlotSpec {
            meta,
            detector_cfg: DetectorConfig::default(),
            sensitivity: WakeSensitivityLevel::Normal,
        };
        let mut mgr = WakeManager::from_slots(&[spec], Duration::from_secs(2)).unwrap();
        let mut det_shared = None;
        for c in samples.chunks(320) {
            if let Some(d) = mgr.feed(c).unwrap() {
                det_shared = Some(d);
                break;
            }
        }
        let det_shared = det_shared.expect("shared frontend detection");
        assert_eq!(det_shared.at_samples, det_standalone.at_samples);
        assert!((det_shared.score - det_standalone.probability).abs() < 1e-6);
        assert_eq!(det_shared.language_hint.as_deref(), Some("en"));
    }

    #[test]
    fn four_concurrent_slots_and_corrupt_slot_isolation() {
        let alfred = fixture_root().join("fixtures/okay_alfred/okay_alfred.json");
        let stop = fixture_root().join("../../wakewords/en/stop.json");
        let basta = fixture_root().join("../../wakewords/stopwords/basta.json");
        let wav_path = fixture_root().join("fixtures/alfred/amy_okay_alfred.wav");
        if !alfred.is_file() || !stop.is_file() || !basta.is_file() || !wav_path.is_file() {
            return;
        }
        let bad = WakeSlotSpec {
            meta: WakeModelMeta {
                id: "broken_slot".into(),
                phrase: "Broken".into(),
                engine: WakeEngineKind::MicroWakeWord,
                path: PathBuf::from("/nonexistent/broken.json"),
                cluster_paths: Vec::new(),
                language_hint: None,
                user_recorded: false,
                voice_clusters: 0,
                read_only: false,
            },
            detector_cfg: DetectorConfig::default(),
            sensitivity: WakeSensitivityLevel::Normal,
        };
        let make_spec = |p: &Path| WakeSlotSpec {
            meta: inspect_mww_manifest(p, true).unwrap(),
            detector_cfg: DetectorConfig::default(),
            sensitivity: WakeSensitivityLevel::Normal,
        };
        let mut mgr = WakeManager::from_slots(
            &[bad, make_spec(&alfred), make_spec(&stop), make_spec(&basta)],
            Duration::from_secs(2),
        )
        .unwrap();
        // Corrupt slot skipped, 3 valid slots share 1 frontend cleanly.
        assert_eq!(mgr.active_count(), 3);

        let samples = wav::read_16k(&wav_path, Some(0)).unwrap();
        let hit = samples
            .chunks(320)
            .find_map(|c| mgr.feed(c).unwrap())
            .expect("expected okay_alfred hit among concurrent slots");
        assert_eq!(hit.id, "okay_alfred");
    }

    #[test]
    fn legacy_v2_sidecar_auto_recalibrates_on_load_and_sensitivity_delta_is_004() {
        use crate::enroll::{QuackWakeSidecar, inspect_rustpotter_entry, synthetic_kitchen_negative_pcm};

        assert!((WakeSensitivityLevel::More.rustpotter_delta() - (-0.04)).abs() < 1e-6);
        assert!((WakeSensitivityLevel::Normal.rustpotter_delta() - 0.0).abs() < 1e-6);
        assert!((WakeSensitivityLevel::Less.rustpotter_delta() - 0.04).abs() < 1e-6);

        let dir = std::env::temp_dir().join(format!(
            "quack-legacy-v2-recal-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let make_take = |f0: f32, f1: f32, ms: usize| -> Vec<i16> {
            let n = (SAMPLE_RATE as usize * ms) / 1000;
            let mut out = Vec::with_capacity(n);
            let mut phase = 0.0f32;
            for i in 0..n {
                let t = i as f32 / n as f32;
                let env = (t * std::f32::consts::PI).sin().powf(0.4);
                let syl = 0.4 + 0.6 * (3.0 * std::f32::consts::PI * t).sin().abs();
                let f = f0 + (f1 - f0) * t;
                phase += std::f32::consts::TAU * f / SAMPLE_RATE as f32;
                let s = (phase.sin() + 0.4 * (2.3 * phase).sin()) * 0.7 * env * syl * 0.34;
                out.push((s * 32767.0).clamp(-32767.0, 32767.0) as i16);
            }
            out
        };
        let t1 = make_take(240.0, 920.0, 820);
        let t2 = make_take(244.0, 928.0, 835);
        let t3 = make_take(238.0, 915.0, 810);
        let t4 = make_take(242.0, 924.0, 828);

        // Persist an over-tight legacy v2 `.rpw` + `.quack-wake.json` (`th=0.538`).
        let legacy_rpw = WakewordRef::build_from_pcm_takes(
            "hey_quack".into(),
            &[&t1, &t2, &t3, &t4],
            Some(0.538),
            Some(0.398),
            RPW_DEFAULT_MFCC_SIZE,
        )
        .unwrap();
        let rpw_path = dir.join("hey_quack.rpw");
        legacy_rpw.save_to_file(&rpw_path).unwrap();
        let sidecar = QuackWakeSidecar {
            version: 2,
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            engine: WakeEngineKind::Rustpotter,
            language_hint: Some("en".into()),
            clusters: vec!["hey_quack.rpw".into()],
            calibrated_threshold: 0.538,
            calibrated_avg_threshold: 0.398,
            created_unix: 1_700_000_000,
        };
        let sidecar_path = dir.join("hey_quack.quack-wake.json");
        std::fs::write(
            &sidecar_path,
            serde_json::to_string_pretty(&sidecar).unwrap(),
        )
        .unwrap();

        let meta = inspect_rustpotter_entry(&sidecar_path, true, false).unwrap();
        let spec = WakeSlotSpec {
            meta,
            detector_cfg: DetectorConfig::default(),
            sensitivity: WakeSensitivityLevel::Normal,
        };
        let mut group = RustpotterGroup::new(&[spec]).unwrap();
        assert_eq!(group.slot_count(), 1);

        // Replay the phrase and verify the emitted detection NEVER downgrades the legacy
        // v2 `0.538` sidecar below `0.52` (in fact preserves `>= 0.538`).
        let mut stream = vec![0i16; 16_000];
        stream.extend_from_slice(&make_take(241.0, 922.0, 825));
        stream.extend(std::iter::repeat_n(0i16, 24_000));
        let mut at = 0u64;
        let mut hit = None;
        for chunk in stream.chunks(320) {
            if let Some(d) = group.feed(chunk, at).unwrap() {
                hit = Some(d);
                break;
            }
            at += chunk.len() as u64;
        }
        let det = hit.expect("legacy v2 sidecar must detect without downgrading below 0.52");
        assert!(
            det.threshold >= 0.538 - 1e-4,
            "legacy v2 sidecar (0.538) must NEVER auto-downgrade below 0.538/0.52 (got {:.3})",
            det.threshold
        );

        // Also verify an under-calibrated v3 sidecar (`0.458`, which caused kitchen chatter FPs)
        // is automatically hardened to `>= 0.52` on load.
        let low_sidecar = QuackWakeSidecar {
            version: crate::enroll::QUACK_WAKE_SIDECAR_VERSION,
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            engine: WakeEngineKind::Rustpotter,
            language_hint: Some("en".into()),
            clusters: vec!["hey_quack.rpw".into()],
            calibrated_threshold: 0.458,
            calibrated_avg_threshold: 0.35,
            created_unix: 1_700_000_000,
        };
        let low_rpw = WakewordRef::build_from_pcm_takes(
            "hey_quack".into(),
            &[&t1, &t2, &t3, &t4],
            Some(0.458),
            Some(0.35),
            RPW_DEFAULT_MFCC_SIZE,
        )
        .unwrap();
        low_rpw.save_to_file(&rpw_path).unwrap();
        std::fs::write(
            &sidecar_path,
            serde_json::to_string_pretty(&low_sidecar).unwrap(),
        )
        .unwrap();
        let low_meta = inspect_rustpotter_entry(&sidecar_path, true, false).unwrap();
        assert_eq!(low_meta.language_hint, None, "hey_quack must be multilingual (language_hint=None)");
        let mut low_group = RustpotterGroup::new(&[WakeSlotSpec {
            meta: low_meta,
            detector_cfg: DetectorConfig::default(),
            sensitivity: WakeSensitivityLevel::Normal,
        }])
        .unwrap();
        let mut low_at = 0u64;
        let low_det = stream
            .chunks(320)
            .find_map(|c| {
                let d = low_group.feed(c, low_at).unwrap();
                low_at += c.len() as u64;
                d
            })
            .expect("hardened v3 sidecar must still detect clean wake");
        assert!(
            low_det.threshold >= RPW_SPEECH_SAFE_THRESHOLD_FLOOR - 1e-4,
            "under-calibrated 0.458 sidecar must be hardened to >= 0.52 (got {:.3})",
            low_det.threshold
        );

        // Zero false positives on synthetic kitchen negative clip.
        group.reset();
        let neg = synthetic_kitchen_negative_pcm();
        let mut neg_at = 0u64;
        for chunk in neg.chunks(320) {
            let fp = group.feed(chunk, neg_at).unwrap();
            assert!(fp.is_none(), "false positive on negative clip: {fp:?}");
            neg_at += chunk.len() as u64;
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "manual release-mode timing benchmark"]
    fn four_concurrent_hybrid_slots_measure_realtime_budget() {
        use crate::enroll::{build_calibrated_cluster, save_enrolled_wakeword};
        let alfred = fixture_root().join("fixtures/okay_alfred/okay_alfred.json");
        let nabu = fixture_root().join("fixtures/okay_nabu/okay_nabu.json");
        let dir = std::env::temp_dir().join(format!("quack-wake-bench-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        // Build two four-take templates from synthetic sweeps.
        let make_take = |f0: f32, f1: f32| -> Vec<i16> {
            (0..12_800)
                .map(|i| {
                    let t = i as f32 / 16_000.0;
                    let f = f0 + (f1 - f0) * (i as f32 / 12_800.0);
                    let env = (std::f32::consts::PI * (i as f32 / 12_800.0)).sin().powf(0.4);
                    (0.28 * env * (std::f32::consts::TAU * f * t).sin() * 32767.0) as i16
                })
                .collect()
        };
        let he_takes: Vec<Vec<i16>> = (0..4)
            .map(|k| make_take(280.0 + k as f32 * 4.0, 880.0 + k as f32 * 6.0))
            .collect();
        let ru_takes: Vec<Vec<i16>> = (0..4)
            .map(|k| make_take(420.0 + k as f32 * 5.0, 220.0 + k as f32 * 3.0))
            .collect();
        let he_slices: Vec<&[i16]> = he_takes.iter().map(Vec::as_slice).collect();
        let ru_slices: Vec<&[i16]> = ru_takes.iter().map(Vec::as_slice).collect();
        let (rpw_he, _, _, _) = build_calibrated_cluster("quack_he", &he_slices).unwrap();
        let (rpw_ru, _, _, _) = build_calibrated_cluster("quack_ru", &ru_slices).unwrap();
        let meta_he = save_enrolled_wakeword(
            &dir,
            "quack_he",
            "היי קוואק",
            Some("he".into()),
            &rpw_he,
            false,
            1_700_000_000,
        )
        .unwrap();
        let meta_ru = save_enrolled_wakeword(
            &dir,
            "quack_ru",
            "Привет Квак",
            Some("ru".into()),
            &rpw_ru,
            false,
            1_700_000_000,
        )
        .unwrap();

        let mww_slot = |p: &Path| WakeSlotSpec {
            meta: inspect_mww_manifest(p, true).unwrap(),
            detector_cfg: DetectorConfig::default(),
            sensitivity: WakeSensitivityLevel::Normal,
        };
        let rpw_slot = |meta: WakeModelMeta| WakeSlotSpec {
            meta,
            detector_cfg: DetectorConfig::default(),
            sensitivity: WakeSensitivityLevel::Normal,
        };

        // Ten seconds per workload: near silence and a synthetic speech-band signal.
        let quiet_frame = vec![8i16; 320];
        let speech_frames: Vec<Vec<i16>> = (0..500)
            .map(|fi| {
                (0..320)
                    .map(|i| {
                        let t = (fi * 320 + i) as f32 / 16_000.0;
                        let s = 0.18 * (std::f32::consts::TAU * 220.0 * t).sin()
                            + 0.14 * (std::f32::consts::TAU * 710.0 * t).sin()
                            + 0.08 * (std::f32::consts::TAU * 1650.0 * t).sin();
                        (s * 32767.0) as i16
                    })
                    .collect()
            })
            .collect();

        let bench = |slots: &[WakeSlotSpec], frames: &[Vec<i16>]| -> f64 {
            let mut mgr = WakeManager::from_slots(slots, Duration::from_secs(2)).unwrap();
            assert_eq!(mgr.active_count(), slots.len());
            let t0 = std::time::Instant::now();
            for f in frames {
                let _ = mgr.feed(f).unwrap();
            }
            // Elapsed processing time as a percentage of the input audio duration.
            t0.elapsed().as_secs_f64() / 10.0 * 100.0
        };
        let quiet_frames: Vec<Vec<i16>> = vec![quiet_frame; 500];

        let pct_1mww_quiet = bench(&[mww_slot(&alfred)], &quiet_frames);
        let pct_2mww_quiet = bench(&[mww_slot(&alfred), mww_slot(&nabu)], &quiet_frames);
        let hybrid4 = [
            mww_slot(&alfred),
            mww_slot(&nabu),
            rpw_slot(meta_he),
            rpw_slot(meta_ru),
        ];
        let pct_4hybrid_quiet = bench(&hybrid4, &quiet_frames);
        let pct_4hybrid_speech = bench(&hybrid4, &speech_frames);

        eprintln!(
            "10s wake benchmark (elapsed/audio time): 1xMWW={pct_1mww_quiet:.2}%, \
             2xMWW(shared)={pct_2mww_quiet:.2}%, \
             4xHybrid(2xMWW+2xRPW quiet)={pct_4hybrid_quiet:.2}%, \
             4xHybrid(2xMWW+2xRPW speech-band tones)={pct_4hybrid_speech:.2}%"
        );
        assert!(
            pct_4hybrid_quiet < 100.0 && pct_4hybrid_speech < 100.0,
            "4-slot hybrid exceeded real-time: quiet={pct_4hybrid_quiet:.2}%, speech={pct_4hybrid_speech:.2}%"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn builtin_hey_quack_and_snooze_mww_models_load_within_arena_and_pass_eval() {
        use crate::enroll::synthetic_kitchen_negative_pcm;

        let root = fixture_root();
        let hey_quack_manifest = root.join("../../wakewords/hey_quack.json");
        let snooze_manifest = root.join("../../wakewords/quickphrases/snooze.json");
        assert!(
            hey_quack_manifest.is_file(),
            "missing built-in hey_quack manifest: {}",
            hey_quack_manifest.display()
        );
        assert!(
            snooze_manifest.is_file(),
            "missing built-in snooze manifest: {}",
            snooze_manifest.display()
        );

        let hq_model = Model::load(&hey_quack_manifest).expect("load hey_quack.tflite");
        let sn_model = Model::load(&snooze_manifest).expect("load snooze.tflite");
        assert!(
            hq_model.bytes.len() <= 61_440,
            "hey_quack.tflite exceeds 60 KiB: {} B",
            hq_model.bytes.len()
        );
        assert!(
            sn_model.bytes.len() <= 61_440,
            "snooze.tflite exceeds 60 KiB: {} B",
            sn_model.bytes.len()
        );

        let hq_meta = inspect_mww_manifest(&hey_quack_manifest, true).expect("inspect hey_quack");
        let sn_meta = inspect_mww_manifest(&snooze_manifest, true).expect("inspect snooze");
        assert_eq!(hq_meta.id, "hey_quack");
        assert_eq!(hq_meta.language_hint, None, "hey_quack must be multilingual (language_hint=None)");
        assert_eq!(sn_meta.id, "snooze");

        let specs = vec![
            WakeSlotSpec {
                meta: hq_meta.clone(),
                detector_cfg: DetectorConfig::default(),
                sensitivity: WakeSensitivityLevel::Normal,
            },
            WakeSlotSpec {
                meta: sn_meta.clone(),
                detector_cfg: DetectorConfig::default(),
                sensitivity: WakeSensitivityLevel::Normal,
            },
        ];
        let mut group = MicroWakeWordGroup::new(&specs).expect("build MicroWakeWordGroup");
        assert_eq!(group.slot_count(), 2);
        for (id, arena_used, arena_size, stride) in group.slot_arenas() {
            eprintln!(
                "builtin MWW slot {id}: arena_used={arena_used} B (alloc={arena_size} B), stride={stride}"
            );
            assert!(
                arena_used <= 32_768,
                "slot {id} exceeded 32 KiB TFLM tensor arena budget: {arena_used} B"
            );
        }

        // Zero false triggers on 10s silence, 10s synthetic kitchen negatives, and repo fixtures.
        let silence = vec![0i16; SAMPLE_RATE as usize * 10];
        let mut at = 0u64;
        for c in silence.chunks(320) {
            let det = group.feed(c, at).unwrap();
            assert!(det.is_none(), "false detection on silence: {det:?}");
            at += c.len() as u64;
        }
        group.reset();
        let kitchen = synthetic_kitchen_negative_pcm();
        at = 0;
        for c in kitchen.chunks(320) {
            let det = group.feed(c, at).unwrap();
            assert!(det.is_none(), "false detection on synthetic kitchen audio: {det:?}");
            at += c.len() as u64;
        }
        for neg_name in ["fuori1.wav", "fuori2.wav", "fuori3.wav", "ora.wav"] {
            let p = root.join("fixtures/negatives").join(neg_name);
            if !p.is_file() {
                continue;
            }
            group.reset();
            let mut stream = vec![0i16; SAMPLE_RATE as usize];
            stream.extend_from_slice(&wav::read_16k(&p, Some(0)).unwrap());
            stream.extend(std::iter::repeat_n(0i16, SAMPLE_RATE as usize));
            at = 0;
            for c in stream.chunks(320) {
                let det = group.feed(c, at).unwrap();
                assert!(det.is_none(), "false detection on fixture {neg_name}: {det:?}");
                at += c.len() as u64;
            }
        }

        // Optional full held-out multi-accent + multi-minute negative suite via QUACK_MWW_EVAL_DIR
        // (contains `heldout_eval_hey_quack/{positives,negatives}` and `heldout_eval_snooze/...`).
        if let Ok(eval_root) = std::env::var("QUACK_MWW_EVAL_DIR") {
            let eval_base = PathBuf::from(eval_root);
            for (target, meta) in [("hey_quack", hq_meta), ("snooze", sn_meta)] {
                let target_dir = eval_base.join(format!("heldout_eval_{target}"));
                let pos_dir = target_dir.join("positives");
                let neg_dir = target_dir.join("negatives");
                if !pos_dir.is_dir() || !neg_dir.is_dir() {
                    continue;
                }
                let mut slot_group = MicroWakeWordGroup::new(&[WakeSlotSpec {
                    meta,
                    detector_cfg: DetectorConfig::default(),
                    sensitivity: WakeSensitivityLevel::Normal,
                }])
                .unwrap();

                let mut pos_files: Vec<PathBuf> = std::fs::read_dir(&pos_dir)
                    .unwrap()
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("wav"))
                    .collect();
                pos_files.sort();
                let mut hits = 0usize;
                let mut misses = Vec::new();
                for pf in &pos_files {
                    slot_group.reset();
                    let samples = wav::read_16k(pf, Some(0)).unwrap();
                    let mut offset = 0u64;
                    let mut detected = false;
                    for c in samples.chunks(320) {
                        if slot_group.feed(c, offset).unwrap().is_some() {
                            detected = true;
                            break;
                        }
                        offset += c.len() as u64;
                    }
                    if detected {
                        hits += 1;
                    } else {
                        misses.push(pf.file_name().unwrap().to_string_lossy().into_owned());
                    }
                }
                let recall_pct = (hits as f64) * 100.0 / (pos_files.len().max(1) as f64);

                let mut neg_files: Vec<PathBuf> = std::fs::read_dir(&neg_dir)
                    .unwrap()
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("wav"))
                    .collect();
                neg_files.sort();
                let mut false_accepts = 0usize;
                let mut neg_total_s = 0.0f64;
                let mut peak_neg_win = 0.0f32;
                let mut slot_cutoff = 0.0f32;
                for nf in &neg_files {
                    slot_group.reset();
                    let samples = wav::read_16k(nf, Some(0)).unwrap();
                    neg_total_s += samples.len() as f64 / SAMPLE_RATE as f64;
                    let mut offset = 0u64;
                    for c in samples.chunks(320) {
                        if let Some(fp) = slot_group.feed(c, offset).unwrap() {
                            false_accepts += 1;
                            eprintln!(
                                "FALSE ACCEPT [{target}] in {} at {:.2}s (score={:.3} >= {:.3})",
                                nf.file_name().unwrap().to_string_lossy(),
                                fp.at.as_secs_f64(),
                                fp.score,
                                fp.threshold
                            );
                        }
                        offset += c.len() as u64;
                    }
                    for (_, pk, cut, _) in slot_group.slot_peak_window_means() {
                        peak_neg_win = peak_neg_win.max(pk);
                        slot_cutoff = cut;
                    }
                }
                eprintln!(
                    "MWW C++ TFLM EVAL [{target}]: held-out recall = {hits}/{} ({recall_pct:.1}%), \
                     hard-negative false accepts = {false_accepts} across {neg_total_s:.1}s ({} streams), \
                     peak_neg_window={peak_neg_win:.3} vs cutoff={slot_cutoff:.2} (margin={:+.3}), misses={misses:?}",
                    pos_files.len(),
                    neg_files.len(),
                    slot_cutoff - peak_neg_win
                );
                assert!(
                    recall_pct >= 92.0,
                    "[{target}] held-out multi-accent recall {recall_pct:.1}% < 92.0% (misses={misses:?})"
                );
                assert_eq!(
                    false_accepts, 0,
                    "[{target}] expected 0 false accepts across {neg_total_s:.1}s hard-negative suite, got {false_accepts}"
                );
                assert!(
                    peak_neg_win <= slot_cutoff - 0.12,
                    "[{target}] insufficient negative window margin: peak={peak_neg_win:.3} > cutoff-0.12 ({:.3})",
                    slot_cutoff - 0.12
                );
            }
        }
    }

    #[test]
    fn builtin_hey_quack_and_snooze_zero_fa_on_agc2_room_torture() {
        // Deterministic PRNG (xorshift64*) for reproducible AGC2-pumped room torture streams.
        struct Rng(u64);
        impl Rng {
            fn next_u64(&mut self) -> u64 {
                self.0 ^= self.0 >> 12;
                self.0 ^= self.0 << 25;
                self.0 ^= self.0 >> 27;
                self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
            }
            fn f32(&mut self) -> f32 {
                ((self.next_u64() >> 40) as f32) / ((1u64 << 24) as f32)
            }
            fn signed(&mut self) -> f32 {
                self.f32() * 2.0 - 1.0
            }
        }

        // Calibrated WebRTC GainController2 AdaptiveDigital-style 10 ms gain processor matching
        // `crates/audio/src/apm.rs` (`headroom_db=6.0`, `max_gain_db=14.0`, `initial_gain_db=2.0`,
        // `max_gain_change_db_per_second=9.0`, `max_output_noise_level_dbfs=-38.0`).
        fn apply_calibrated_agc2(raw: &[f32]) -> Vec<i16> {
            let frame = 160usize;
            let headroom_target_rms = 10.0f32.powf((-14.0) / 20.0); // ~6 dB headroom
            let max_output_noise_rms = 10.0f32.powf((-38.0) / 20.0);
            let speech_gate_rms = 10.0f32.powf((-34.0) / 20.0);
            let max_gain_db = 14.0f32;
            let max_gain_step_up = 9.0f32 / 100.0; // 9 dB/s = 0.09 dB per 10 ms frame
            let mut gain_db = 2.0f32; // initial_gain_db
            let mut env_rms = 1e-4f32;
            let mut out = Vec::with_capacity(raw.len());
            for chunk in raw.chunks(frame) {
                let rms = (chunk.iter().map(|&x| x * x).sum::<f32>() / chunk.len().max(1) as f32
                    + 1e-10)
                    .sqrt();
                let alpha = if rms > env_rms { 0.25 } else { 0.04 };
                env_rms = (1.0 - alpha) * env_rms + alpha * rms;
                let target_rms = if env_rms < speech_gate_rms {
                    max_output_noise_rms
                } else {
                    headroom_target_rms
                };
                let desired_db = (20.0 * (target_rms / env_rms.max(1e-5)).log10())
                    .clamp(0.0, max_gain_db);
                let delta = (desired_db - gain_db).clamp(-0.25, max_gain_step_up);
                gain_db += delta;
                let g = 10.0f32.powf(gain_db / 20.0);
                for &x in chunk {
                    let y = ((x * g) * 1.05).tanh() / 1.05;
                    out.push((y.clamp(-0.98, 0.98) * 32767.0).round() as i16);
                }
            }
            out
        }

        let sr = SAMPLE_RATE as usize;
        let seg_s = 40usize;
        let n = sr * seg_s;
        let mut rng = Rng(0x51a3_c0de_2026_0045);

        let make_pink_floor = |rng: &mut Rng, len: usize, scale: f32| -> Vec<f32> {
            let mut b0 = 0.0f32;
            let mut b1 = 0.0f32;
            let mut v = Vec::with_capacity(len);
            for _ in 0..len {
                let w = rng.signed();
                b0 = 0.96 * b0 + 0.04 * w;
                b1 = 0.78 * b1 + 0.22 * w;
                v.push((0.55 * b0 + 0.35 * b1 + 0.10 * w) * scale);
            }
            v
        };

        // 1. Quiet room pink/brown/HVAC/fridge hum + 19-20 kHz ultrasonic aliasing sidebands.
        let mut s1 = make_pink_floor(&mut rng, n, 0.008);
        for (i, sample) in s1.iter_mut().enumerate() {
            let t = i as f32 / sr as f32;
            let env = 0.5 + 0.5 * (std::f32::consts::TAU * 0.13 * t).sin();
            let hum = 0.002 * (std::f32::consts::TAU * 60.0 * t).sin()
                + 0.0012 * (std::f32::consts::TAU * 120.0 * t).sin();
            // Simulated 19.2 kHz carrier aliased down through 48->16 kHz FIR3_TAPS sidebands
            let alias = 0.003
                * (1.0 + 0.35 * (std::f32::consts::TAU * 1.7 * t).sin())
                * (std::f32::consts::TAU * 3200.0 * t).sin();
            *sample = *sample * (0.45 + 0.55 * env) + hum + alias;
        }

        // 2. Office quiet floor + keyboard typing bursts + mouse clicks + chair creaks.
        let mut s2 = make_pink_floor(&mut rng, n, 0.006);
        let mut pos = sr / 2;
        while pos + 4000 < n {
            if rng.f32() < 0.65 {
                for _ in 0..8 {
                    if pos + 400 >= n {
                        break;
                    }
                    let f = 1400.0 + rng.f32() * 3400.0;
                    for k in 0..320 {
                        let tt = k as f32 / sr as f32;
                        let env = (-tt / 0.005).exp();
                        s2[pos + k] +=
                            (0.7 * rng.signed() + 0.4 * (std::f32::consts::TAU * f * tt).sin())
                                * env
                                * 0.09;
                    }
                    pos += 1100 + (rng.f32() * 2200.0) as usize;
                }
                pos += sr / 2;
            } else {
                let dur = 2400;
                let f0 = 180.0 + rng.f32() * 280.0;
                let mut ph = 0.0f32;
                for k in 0..dur {
                    let tt = k as f32 / sr as f32;
                    let fc = f0 * (1.0 + 0.35 * (std::f32::consts::TAU * 5.0 * tt).sin());
                    ph += std::f32::consts::TAU * fc / sr as f32;
                    let env = (std::f32::consts::PI * k as f32 / dur as f32).sin();
                    s2[pos + k] += (0.5 * ph.sin() + 0.3 * (2.05 * ph).sin()) * env * 0.07;
                }
                pos += dur + sr / 3;
            }
        }

        // 3. Coughs, throat-clears, footsteps, and cloth rustles on quiet floor.
        let mut s3 = make_pink_floor(&mut rng, n, 0.007);
        pos = sr;
        while pos + 6400 < n {
            let dur = 4000;
            let mut lp = 0.0f32;
            let mut hp_prev = 0.0f32;
            for k in 0..dur {
                let tt = k as f32 / sr as f32;
                let w = rng.signed();
                lp = 0.65 * lp + 0.35 * w;
                let bp = lp - hp_prev;
                hp_prev = 0.92 * hp_prev + 0.08 * lp;
                let env = (std::f32::consts::PI * k as f32 / dur as f32).sin()
                    * (0.6 + 0.4 * (std::f32::consts::TAU * 9.0 * tt).sin());
                s3[pos + k] += bp * env * 0.25;
            }
            pos += dur + sr;
        }

        // 4. Kitchen fridge hum + dish/cup clinks + timer alarm bells.
        let mut s4 = make_pink_floor(&mut rng, n, 0.008);
        pos = sr / 2;
        while pos + 4800 < n {
            let f1 = 1900.0 + rng.f32() * 2600.0;
            let f2 = 3400.0 + rng.f32() * 2800.0;
            for k in 0..2000 {
                let tt = k as f32 / sr as f32;
                let env = (-tt / 0.025).exp();
                s4[pos + k] += (0.5 * (std::f32::consts::TAU * f1 * tt).sin()
                    + 0.35 * (std::f32::consts::TAU * f2 * tt).sin())
                    * env
                    * 0.18;
            }
            pos += sr;
        }

        // 5. Modulated broadband hiss + 100..550 ms broadband bursts (the hardest AGC2 pumping pattern).
        let mut s5 = make_pink_floor(&mut rng, n, 0.012);
        for (i, sample) in s5.iter_mut().enumerate() {
            let t = i as f32 / sr as f32;
            let f_mod = 0.8 + 1.8 * (std::f32::consts::TAU * 0.05 * t).sin();
            let mod_env = 0.30 + 0.70 * (std::f32::consts::TAU * f_mod * t).sin().max(0.0);
            *sample *= mod_env;
        }
        pos = sr;
        while pos + 8800 < n {
            let dur = 1600 + (rng.f32() * 6400.0) as usize;
            let mut lp = 0.0f32;
            for k in 0..dur {
                let w = rng.signed();
                lp = 0.5 * lp + 0.5 * w;
                let env = (std::f32::consts::PI * k as f32 / dur as f32).sin();
                s5[pos + k] += lp * env * 0.14;
            }
            pos += dur + (sr / 2) + (rng.f32() * sr as f32) as usize;
        }

        // 6. Repo negative/cross-phrase speech fixtures embedded in quiet room floor + AGC2 pump.
        let root = fixture_root();
        let mut s6 = make_pink_floor(&mut rng, n, 0.006);
        let mut cur = sr;
        for rel in [
            "fixtures/negatives/fuori1.wav",
            "fixtures/negatives/fuori2.wav",
            "fixtures/negatives/fuori3.wav",
            "fixtures/negatives/ora.wav",
            "fixtures/alfred/amy_okay_alfred.wav",
        ] {
            let p = root.join(rel);
            if !p.is_file() {
                continue;
            }
            let samples = wav::read_16k(&p, Some(0)).unwrap();
            for &v in &samples {
                if cur < n {
                    s6[cur] += (v as f32 / 32768.0) * 0.35;
                    cur += 1;
                }
            }
            cur += sr;
        }

        let streams: Vec<(&str, Vec<i16>)> = vec![
            ("quiet_room_hvac_ultrasonic_agc2", apply_calibrated_agc2(&s1)),
            ("office_keyboard_creaks_agc2", apply_calibrated_agc2(&s2)),
            ("coughs_footsteps_rustles_agc2", apply_calibrated_agc2(&s3)),
            ("kitchen_dishes_bells_agc2", apply_calibrated_agc2(&s4)),
            ("modulated_hiss_bursts_agc2", apply_calibrated_agc2(&s5)),
            ("speech_fixtures_agc2", apply_calibrated_agc2(&s6)),
        ];

        let hq_meta =
            inspect_mww_manifest(&root.join("../../wakewords/hey_quack.json"), true).unwrap();
        let sn_meta = inspect_mww_manifest(
            &root.join("../../wakewords/quickphrases/snooze.json"),
            true,
        )
        .unwrap();
        let mut group = MicroWakeWordGroup::new(&[
            WakeSlotSpec {
                meta: hq_meta,
                detector_cfg: DetectorConfig::default(),
                sensitivity: WakeSensitivityLevel::Normal,
            },
            WakeSlotSpec {
                meta: sn_meta,
                detector_cfg: DetectorConfig::default(),
                sensitivity: WakeSensitivityLevel::Normal,
            },
        ])
        .unwrap();

        let mut fa_by_id: BTreeMap<String, usize> = BTreeMap::new();
        let mut peak_by_id: BTreeMap<String, f32> = BTreeMap::new();
        let mut cfg_by_id: BTreeMap<String, (f32, usize)> = BTreeMap::new();

        for (sname, pcm) in &streams {
            group.reset();
            let mut at = 0u64;
            for chunk in pcm.chunks(320) {
                if let Some(det) = group.feed(chunk, at).unwrap() {
                    *fa_by_id.entry(det.id.clone()).or_default() += 1;
                    eprintln!(
                        "TORTURE FALSE ACCEPT [{}] in {sname} at {:.2}s (score={:.3} >= {:.3})",
                        det.id,
                        det.at.as_secs_f64(),
                        det.score,
                        det.threshold
                    );
                }
                at += chunk.len() as u64;
            }
            for (id, pk, cut, win) in group.slot_peak_window_means() {
                let entry = peak_by_id.entry(id.clone()).or_insert(0.0);
                *entry = entry.max(pk);
                cfg_by_id.insert(id, (cut, win));
            }
        }

        for (id, (cut, win)) in &cfg_by_id {
            let fa = *fa_by_id.get(id).unwrap_or(&0);
            let pk = *peak_by_id.get(id).unwrap_or(&0.0);
            eprintln!(
                "AGC2 ROOM TORTURE (240s) [{id}]: FA={fa}, peak_window_mean={pk:.3}, \
                 cutoff={cut:.2}, window={win}, margin={:+.3}",
                cut - pk
            );
            let min_cut = if id == "hey_quack" { 0.82 } else { 0.88 };
            assert!(
                *win >= 6,
                "[{id}] sliding_window_size={win} < 6 (too short against room transients)"
            );
            assert!(
                *cut >= min_cut - 1e-4,
                "[{id}] cutoff={cut:.2} < required floor {min_cut:.2}"
            );
            assert_eq!(
                fa, 0,
                "[{id}] expected 0 false accepts across 240s AGC2 room torture, got {fa}"
            );
            assert!(
                pk <= cut - 0.12,
                "[{id}] peak negative window mean {pk:.3} violates >=0.12 safety margin below cutoff {cut:.2}"
            );
        }
    }

    #[test]
    fn wake_manager_emits_window_mean_and_soft_reset_and_cancel_refractory_work() {
        let root = fixture_root();
        let manifest = root.join("fixtures/okay_alfred/okay_alfred.json");
        let wav_path = root.join("fixtures/alfred/amy_okay_alfred.wav");
        if !manifest.is_file() || !wav_path.is_file() {
            return;
        }
        let samples = wav::read_16k(&wav_path, Some(0)).unwrap();
        let meta = inspect_mww_manifest(&manifest, true).unwrap();
        let spec = WakeSlotSpec {
            meta,
            detector_cfg: DetectorConfig::default(),
            sensitivity: WakeSensitivityLevel::Normal,
        };
        let mut mgr = WakeManager::from_slots(&[spec], Duration::from_secs(2)).unwrap();

        let mut first = None;
        for c in samples.chunks(320) {
            if let Some(d) = mgr.feed(c).unwrap() {
                first = Some(d);
                break;
            }
        }
        let first = first.expect("first detection");
        // Detection score must strictly exceed cutoff (since SlidingWindow fires when sum > threshold)
        // and stay <= 1.0 (window mean, never corrupted by decaying single-step prob < threshold).
        assert!(
            first.score > first.threshold && first.score <= 1.0,
            "window mean score {:.3} must exceed threshold {:.3}",
            first.score,
            first.threshold
        );

        // Cancelling refractory allows an immediate second utterance well inside the 2s refractory.
        mgr.cancel_last_refractory();
        let mut second = None;
        for c in samples.chunks(320) {
            if let Some(d) = mgr.feed(c).unwrap() {
                second = Some(d);
                break;
            }
        }
        assert!(
            second.is_some(),
            "cancel_last_refractory must allow immediate re-detection without 2s blackout"
        );

        // Soft reset clears model state while keeping frontend PCAN warm and detects cleanly again.
        mgr.soft_reset();
        let mut third = None;
        for c in samples.chunks(320) {
            if let Some(d) = mgr.feed(c).unwrap() {
                third = Some(d);
                break;
            }
        }
        assert!(third.is_some(), "soft_reset must preserve reliable wake detection");
    }

    #[test]
    fn mww_media_playing_boosts_cutoff_preserves_sensitivity_and_restores_cleanly() {
        let root = fixture_root();
        let stop_path = root.join("../../wakewords/en/stop.json");
        let basta_path = root.join("../../wakewords/stopwords/basta.json");
        let nabu_path = root.join("fixtures/okay_nabu/okay_nabu.json");
        assert!(stop_path.is_file(), "missing {}", stop_path.display());
        assert!(basta_path.is_file(), "missing {}", basta_path.display());
        assert!(nabu_path.is_file(), "missing {}", nabu_path.display());

        let make_spec = |p: &Path| WakeSlotSpec {
            meta: inspect_mww_manifest(p, true).unwrap(),
            detector_cfg: DetectorConfig {
                cooloff: Duration::ZERO,
                refractory: Duration::ZERO,
                ..DetectorConfig::default()
            },
            sensitivity: WakeSensitivityLevel::Normal,
        };
        let mut group = MicroWakeWordGroup::new(&[
            make_spec(&stop_path),
            make_spec(&basta_path),
            make_spec(&nabu_path),
        ])
        .unwrap();
        assert_eq!(group.slot_count(), 3);

        let cutoff_of = |g: &MicroWakeWordGroup, id: &str| -> f32 {
            g.slot_cutoffs()
                .into_iter()
                .find_map(|(slot_id, c)| (slot_id == id).then_some(c))
                .expect("slot present")
        };

        // Baseline quiet cutoffs (Normal, media_playing = false).
        assert!((cutoff_of(&group, "stop") - 0.80).abs() < 1e-5);
        assert!((cutoff_of(&group, "basta") - 0.90).abs() < 1e-5);
        assert!((cutoff_of(&group, "okay_nabu") - 0.97).abs() < 1e-5);

        // 1. set_media_playing(true) raises cutoff above base_cutoff, clamped to <= 0.96
        //    without ever relaxing manifests whose base cutoff already exceeds 0.96.
        group.set_media_playing(true);
        assert!(
            (cutoff_of(&group, "stop") - (0.80 + MWW_MEDIA_CUTOFF_BOOST)).abs() < 1e-5,
            "stop cutoff should rise to 0.92 under media playback"
        );
        assert!(
            (cutoff_of(&group, "basta") - MWW_MEDIA_CUTOFF_CAP).abs() < 1e-5,
            "basta cutoff should clamp at 0.96 under media playback"
        );
        assert!(
            (cutoff_of(&group, "okay_nabu") - 0.97).abs() < 1e-5,
            "okay_nabu (0.97) must not relax down to 0.96 under media playback"
        );

        // 2. Changing sensitivity while media_playing == true preserves the media boost.
        group.set_sensitivity(WakeSensitivityLevel::More);
        assert!((cutoff_of(&group, "stop") - (0.76 + MWW_MEDIA_CUTOFF_BOOST)).abs() < 1e-5);
        assert!((cutoff_of(&group, "basta") - MWW_MEDIA_CUTOFF_CAP).abs() < 1e-5);
        assert!((cutoff_of(&group, "okay_nabu") - MWW_MEDIA_CUTOFF_CAP).abs() < 1e-5);

        group.set_sensitivity(WakeSensitivityLevel::Less);
        assert!((cutoff_of(&group, "stop") - (0.82 + MWW_MEDIA_CUTOFF_BOOST)).abs() < 1e-5);
        assert!((cutoff_of(&group, "basta") - MWW_MEDIA_CUTOFF_CAP).abs() < 1e-5);
        assert!((cutoff_of(&group, "okay_nabu") - 0.99).abs() < 1e-5);

        // 3. set_media_playing(false) restores the exact active sensitivity cutoff.
        group.set_media_playing(false);
        assert!((cutoff_of(&group, "stop") - 0.82).abs() < 1e-5);
        assert!((cutoff_of(&group, "basta") - 0.92).abs() < 1e-5);
        assert!((cutoff_of(&group, "okay_nabu") - 0.99).abs() < 1e-5);

        group.set_sensitivity(WakeSensitivityLevel::Normal);
        assert!((cutoff_of(&group, "stop") - 0.80).abs() < 1e-5);
        assert!((cutoff_of(&group, "basta") - 0.90).abs() < 1e-5);
        assert!((cutoff_of(&group, "okay_nabu") - 0.97).abs() < 1e-5);

        // 4. SlidingWindow threshold tracks recompute_cutoff(): a 0.844 window (2026-12-08
        //    Kitchen media-bleed score) fires at quiet 0.80 but is rejected at media 0.92.
        let incident_probs: [u8; 10] = [215, 215, 215, 215, 215, 215, 215, 215, 216, 216];
        let mut quiet_hit = None;
        {
            let stop_slot = group
                .buckets
                .iter_mut()
                .flat_map(|b| b.slots.iter_mut())
                .find(|s| s.meta.id == "stop")
                .unwrap();
            for (idx, &p) in incident_probs.iter().enumerate() {
                quiet_hit = stop_slot.rules.push(p, idx as u64 * 480);
            }
        }
        let quiet_mean = quiet_hit.expect("0.844 score must trigger stop in quiet mode (0.80)");
        assert!(
            (quiet_mean - 0.844).abs() < 0.001,
            "expected ~0.844 mean, got {quiet_mean:.4}"
        );

        group.set_media_playing(true);
        {
            let stop_slot = group
                .buckets
                .iter_mut()
                .flat_map(|b| b.slots.iter_mut())
                .find(|s| s.meta.id == "stop")
                .unwrap();
            stop_slot.rules.reset();
            for (idx, &p) in incident_probs.iter().enumerate() {
                assert!(
                    stop_slot.rules.push(p, (idx as u64 + 100) * 480).is_none(),
                    "0.844 media-bleed window must be rejected under 0.92 media cutoff"
                );
            }
            // Genuine nearby utterance scoring ~0.961 still fires under media playback.
            let mut strong_hit = None;
            for idx in 0..10u64 {
                if let Some(m) = stop_slot.rules.push(245, (idx + 200) * 480) {
                    strong_hit = Some(m);
                }
            }
            assert!(
                strong_hit.is_some_and(|m| m > 0.92),
                "strong 0.961 utterance must still fire under 0.92 media cutoff"
            );

            // Idempotent per-frame set_media_playing(true) must not wipe near-miss tracking.
            stop_slot.rules.reset();
            for idx in 0..10u64 {
                assert!(stop_slot.rules.push(200, (idx + 300) * 480).is_none());
            }
        }
        group.set_media_playing(true);
        {
            let stop_slot = group
                .buckets
                .iter_mut()
                .flat_map(|b| b.slots.iter_mut())
                .find(|s| s.meta.id == "stop")
                .unwrap();
            for idx in 0..10u64 {
                assert!(stop_slot.rules.push(0, (idx + 400) * 480).is_none());
            }
            assert!(
                stop_slot.rules.window.take_near().is_some(),
                "idempotent set_media_playing(true) must not clear near-miss tracking"
            );
        }
    }
}
