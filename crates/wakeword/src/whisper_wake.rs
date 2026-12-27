// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! High-accuracy, low-latency Multilingual Wake Engine (`WhisperWake`) built on the 12 MB MIT
//! `whisper-tiny` ONNX encoder (`tiny-encoder.int8.onnx`).
//!
//! Architecture on ThinkSmart View (8x Cortex-A53 @ 1.8 GHz, 2 GB RAM):
//! - **Acoustic Backbone:** `tiny-encoder.int8.onnx` (`12 MB`, `MIT`, trained on 680k h of noisy
//!   multilingual audio) executed via `dlopen` ONNX Runtime (`~63 ms` per 1.2 s window).
//! - **Representation:** 5-bin temporal pyramid (`3,840` dims, L2-normalized) over concatenated
//!   top-2 encoder cross-V layers (`[cv[3], cv[2]]`, `768` dims/frame) across `1.0 s` windows
//!   (`200 ms` hop).
//! - **Phrase Probes (`.qwake`):** `~15.4 KB` L2-regularized logistic hyperplanes compiled from
//!   multi-voice synthetic TTS + auto-generated phonetic hard negatives against a noise-matched
//!   EN/HE/RU background negative bank (or on-device enrollment via `enroll.rs`).
//! - **Online Household Adaptation:** Optional safety-gated MAP logistic refinement (`~40 ms` in
//!   pure Rust) that tilts the local hyperplane toward confirmed household turns and suppresses
//!   real `not_addressed` false wakes while enforcing strict negative-bank margin and drift guards.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::engine::{
    WakeAdaptationStats, WakeDetection, WakeDetectorGroup, WakeEngine, WakeEngineKind,
    WakeFeedback, WakeSensitivityLevel, WakeSlotSpec,
};
use crate::ort_ffi::OrtSession;
pub use crate::whisper_bank::NegativeEmbeddingBank;
pub use crate::whisper_mel::{
    WHISPER_EMBED_DIMS, WHISPER_HIDDEN_DIMS, WHISPER_HOP_ENC_FRAMES, WHISPER_HOP_LENGTH,
    WHISPER_N_FFT, WHISPER_N_MELS, WHISPER_PAD, WHISPER_PYRAMID_BINS, WHISPER_WIN_ENC_FRAMES,
    WHISPER_WIN_MEL_FRAMES, WhisperMelExtractor, extract_pyramid_windows,
};
use crate::whisper_mel::fnv1a_64;
use crate::whisper_probes::{
    PendingTurnProbe, QTURN_PENDING_MAX_SAMPLES, ReflexCommandDetection, ReflexCommandKind,
    ReflexCommandMask, TurnProbeVerdict, WHISPER_QCMD_REFRACTORY_SAMPLES, WhisperCommandBank,
    WhisperTurnProbe, load_optional_pack_probes, redacted_qcmd_id,
};
use crate::{Error, SAMPLE_RATE, Stats};

/// Rolling ring buffer fed to the background encoder worker (`1.20 s` = `19,200` samples @ 16 kHz).
pub const WHISPER_WAKE_WINDOW_SAMPLES: usize = 19_200;
/// Minimum buffered speech before first evaluation (`0.70 s` = `11,200` samples).
const MIN_DISPATCH_SAMPLES: usize = 11_200;
/// Minimum accumulated active speech (`350 ms` = `5,600` samples) before first periodic dispatch
/// so brief unvoiced coughs/clinks/chatter glitches never waste ONNX inferences.
const MIN_SPEECH_BURST_SAMPLES: usize = 5_600;
/// Minimum accumulated active speech (`300 ms` = `4,800` samples) required to schedule a
/// post-speech tail evaluation.
const MIN_TAIL_SPEECH_SAMPLES: usize = 4_800;
/// Hop between consecutive active-speech evaluations (`200 ms` = `3,200` samples).
const EVAL_HOP_SAMPLES: usize = 3_200;
/// Backed-off eval hop during sustained continuous non-wake chatter (`400 ms` = `6,400` samples),
/// halving ONNX encoder CPU without sacrificing utterance-onset or post-pause recall.
const SUSTAINED_CHATTER_EVAL_HOP_SAMPLES: usize = 6_400;
/// Capped backed-off eval hop while external media plays (`250 ms` = `4,000` samples @ 16 kHz)
/// so a `1.0 s` `"Hey Quack"` peak over sustained playback never slips between `400 ms` hops.
const MEDIA_CHATTER_EVAL_HOP_SAMPLES: usize = 4_000;
/// Energy jump (`+4.0 dB` above active media RMS EMA) that immediately restores the `200 ms`
/// onset hop during continuous active playback when foreground speech enters over music bleed.
const MEDIA_HOP_ONSET_JUMP_DB: f32 = 4.0;
/// Minimum active media duration (`200 ms` = `3,200` samples) before EMA onset jumps reset hop,
/// paired with an absolute floor (`-42.0 dBFS`) so near-silence fluctuations never reset hop.
const MEDIA_HOP_EMA_WARMUP_SAMPLES: usize = 3_200;
const MEDIA_HOP_ONSET_MIN_DBFS: f32 = -42.0;
/// Continuous uninterrupted active-speech duration (`2,500 ms` = `40,000` samples @ 16 kHz)
/// before backing off from 200 ms to 400 ms hop when no near-miss scores occurred recently.
const SUSTAINED_CHATTER_TRIGGER_SAMPLES: usize = 40_000;
/// Score proximity to trigger threshold (`score >= threshold - 0.15`) that immediately holds or
/// restores the full `200 ms` eval hop.
const HOP_BACKOFF_NEAR_MISS_MARGIN: f32 = 0.15;
/// Hold window (`1,500 ms` = `24,000` samples @ 16 kHz) keeping `200 ms` hop active after any
/// near-miss score.
const HOP_BACKOFF_NEAR_MISS_HOLD_SAMPLES: u64 = 24_000;
/// Post-speech settling tail (`120 ms` = `1,920` samples) for final end-of-utterance check.
const POST_SPEECH_TAIL_SAMPLES: usize = 1_920;
/// Extended inter-syllable speech-credit bridge (`280 ms` = `4,480` samples @ 16 kHz) while
/// external media plays so `120–240 ms` AEC3 double-talk dips between `"Hey"` and `"Quack"`
/// preserve accumulated burst credit instead of zeroing `active_speech_samples`.
const MEDIA_INTER_SYLLABLE_BRIDGE_SAMPLES: usize = 4_480;
/// Capped residual burst credit (`150 ms` = `2,400` samples) retained across the media
/// inter-syllable bridge after a tail evaluation fires at `120 ms`, letting a second syllable
/// arriving within `280 ms` reach `MIN_SPEECH_BURST_SAMPLES` while blocking `< 150 ms` blips.
const MEDIA_POST_TAIL_CARRY_SAMPLES: usize = MIN_TAIL_SPEECH_SAMPLES / 2;
/// Per-slot refractory after emitting a detection (`1.8 s` = `28,800` samples).
const WHISPER_REFRACTORY_SAMPLES: u64 = 28_800;
/// Default ORT intra-op threads on 8-core Cortex-A53 (`4` threads with `allow_spinning=0` ->
/// Pareto-optimal latency vs total multi-thread CPU across 1/2/4-thread ARM64 benchmarks).
const DEFAULT_ORT_THREADS: usize = 4;
/// Fallback RMS gate (`-42 dBFS`) when an external caller never calls `set_speech_active`.
const FALLBACK_ACTIVE_RMS: f32 = 0.008;
/// Near-miss `info` log band below threshold (rate-limited to once per `NEAR_MISS_LOG_COOLDOWN`).
const NEAR_MISS_LOG_MARGIN: f32 = 0.55;
const NEAR_MISS_LOG_COOLDOWN: Duration = Duration::from_secs(2);

/// Maximum number of confirmed household positive turns and false-wake negatives retained per slot.
const MAX_ADAPT_POSITIVES: usize = 24;
const MAX_ADAPT_FALSE_WAKES: usize = 24;
/// Maximum L2 drift from the shipped base hyperplane allowed during online adaptation.
const MAX_ADAPT_DRIFT: f32 = 3.0;
/// Minimum cosine alignment with the shipped base hyperplane required for any adapted probe.
/// Prevents misattributed false-wake feedback from rotating the detector away from the wake phrase.
pub const ADAPT_MIN_BASE_COSINE: f32 = 0.90;
/// Maximum allowed drop in logit score along the canonical base wake direction (`u_base`).
/// Guarantees online adaptation can never deafen the appliance to real wake-word utterances.
pub const ADAPT_MAX_BASE_SCORE_DROP: f32 = 0.20;
/// Maximum allowed downward shift in scalar probe bias (`base.bias - cand.bias`).
/// Depressing the global intercept uniformly penalizes every real wake utterance across the room;
/// false-wake suppression must tilt the 3,840-dim hyperplane direction instead.
pub const ADAPT_MAX_BIAS_DROP: f32 = 0.12;
/// Strict minimum headroom below `base.threshold` required for every row in `neg_bank`.
pub const ADAPT_NEG_BANK_MIN_MARGIN: f32 = 0.55;
/// Maximum upward rise in `neg_bank` max score allowed relative to the unadapted base probe.
pub const ADAPT_NEG_BANK_MAX_RISE: f32 = 0.15;
/// Tighter barrier onset rise inside the convex optimizer so updates converge below the hard cap.
const ADAPT_NEG_BANK_BARRIER_RISE: f32 = 0.10;
/// Maximum age of a pending wake embedding eligible to receive voice-turn feedback.
const FEEDBACK_MAX_AGE: Duration = Duration::from_secs(90);
/// Upper bound on the positive threshold boost applied during active media playback.
/// Media bleed already lowers WhisperWake embedding similarity (while `WakeVadGate` and spatial
/// speech gating block unvoiced music), so legacy `.qwake` headers carrying `media_delta = +0.10`
/// are capped here so YouTube/Music wakes stay responsive.
pub const WHISPER_WAKE_MAX_MEDIA_DELTA: f32 = 0.02;
/// Residual pre-AGC media bleed ceiling (`-38.0 dBFS`) below which AEC3 echo suppression is clean
/// enough to omit the stacked `WHISPER_WAKE_MAX_MEDIA_DELTA` (`+0.02`) penalty.
pub const WHISPER_WAKE_LOW_BLEED_DBFS: f32 = -38.0;
/// Hysteresis exit ceiling (`-36.0 dBFS`) preventing low-bleed toggling around `-38.0 dBFS`.
const WHISPER_WAKE_LOW_BLEED_EXIT_DBFS: f32 = -36.0;

const QWAKE_MAGIC: &[u8; 4] = b"QWK1";
const QWAKE_VERSION: u32 = 1;
/// Version 2 `.qwake` payload persisted in `whisper-adapted/` carrying bounded household
/// adaptation history (`pos_embs`, `fp_embs`, `last_max_neg_margin`) behind the same `FNV-1a`
/// checksum so adaptation state survives reboots/deploys atomically in a single file.
const QWAKE_VERSION_ADAPTED: u32 = 2;
/// Hard ceiling on deserialized embedding entries per list in `QWK1` v2 files to bound memory.
const MAX_PERSISTED_HISTORY_ENTRIES: usize = 256;

/// Discovered WhisperWake model pack paths on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhisperWakePack {
    pub dir: PathBuf,
    pub encoder_path: PathBuf,
    pub neg_bank_path: Option<PathBuf>,
    pub presets_dir: PathBuf,
    pub adapted_dir: Option<PathBuf>,
}

/// Discovers a complete WhisperWake pack. An explicit override takes priority over
/// the two canonical installation directories and the development locations.
pub fn find_whisper_wake_pack(
    state_dir: Option<&Path>,
    character_dir: Option<&Path>,
) -> Option<WhisperWakePack> {
    let override_dir = std::env::var("QUACK_WHISPER_WAKE_DIR").ok();
    let override_dir = override_dir.as_deref().map(str::trim)
        .filter(|dir| !dir.is_empty()).map(Path::new);
    discover_whisper_wake_pack(
        override_dir,
        ["/usr/share/quack", "/opt/quack"].map(Path::new),
        state_dir,
        character_dir,
    )
}

fn discover_whisper_wake_pack(
    override_dir: Option<&Path>,
    canonical_roots: [&Path; 2],
    state_dir: Option<&Path>,
    character_dir: Option<&Path>,
) -> Option<WhisperWakePack> {
    let mut dirs = Vec::new();
    dirs.extend(override_dir.map(Path::to_path_buf));
    dirs.extend(canonical_roots.map(|root| root.join("wakewords/whisper-wake")));
    if let Some(sd) = state_dir {
        dirs.push(sd.join("wakewords/whisper-wake"));
        dirs.push(sd.join("models/whisper-wake"));
    }
    if let Some(opt_root) = character_dir.and_then(Path::parent).and_then(Path::parent) {
        dirs.push(opt_root.join("wakewords/whisper-wake"));
    }

    let nonempty_file = |p: &Path| p.metadata().is_ok_and(|m| m.is_file() && m.len() > 0);
    dirs.into_iter().find_map(|dir| {
        let encoder_path = dir.join("tiny-encoder.int8.onnx");
        let neg_bank_path = dir.join("neg_bank.qnb1");
        let presets_dir = dir.join("presets");
        if !nonempty_file(&encoder_path) || !nonempty_file(&neg_bank_path) {
            return None;
        }
        let has_preset = fs::read_dir(&presets_dir).ok()?.flatten().any(|entry| {
            let path = entry.path();
            path.extension().is_some_and(|ext| ext == "qwake") && nonempty_file(&path)
        });
        has_preset.then(|| WhisperWakePack {
            dir,
            encoder_path,
            neg_bank_path: Some(neg_bank_path),
            presets_dir,
            adapted_dir: state_dir.map(|sd| sd.join("wakewords/whisper-adapted")),
        })
    })
}

impl WhisperWakePack {
    /// Finds the canonical base `.qwake` probe for `id` or canonicalized `phrase`.
    ///
    /// Always prefers shipped canonical presets in `presets_dir` over `adapted_dir` so startup
    /// recall-guard validation compares any persisted adapted probe against the true unadapted
    /// base, falling back to `adapted_dir` only for custom on-device probes with no shipped preset.
    pub fn find_probe_for(&self, id: &str, phrase: &str) -> Option<PathBuf> {
        let mut names = Vec::new();
        let slug_id = sanitize_probe_slug(id);
        if !slug_id.is_empty() {
            names.push(format!("{slug_id}.qwake"));
        }
        let slug_phrase = sanitize_probe_slug(phrase);
        if !slug_phrase.is_empty() && slug_phrase != slug_id {
            names.push(format!("{slug_phrase}.qwake"));
        }
        // Also match canonical custom_phrase_id (handles non-ASCII Hebrew/Russian hashes!).
        let custom_id = custom_phrase_id(phrase);
        let custom_file = format!("{custom_id}.qwake");
        if !names.contains(&custom_file) {
            names.push(custom_file);
        }

        for f in &names {
            let p = self.presets_dir.join(f);
            if p.is_file() {
                return Some(p);
            }
        }
        if let Some(ref adapted) = self.adapted_dir {
            for f in &names {
                let p = adapted.join(f);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
        // Fallback: scan presets_dir matching exact case-insensitive phrase header.
        let target = phrase.trim().to_lowercase();
        if !target.is_empty()
            && let Ok(entries) = fs::read_dir(&self.presets_dir)
        {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) == Some("qwake")
                    && let Ok(probe) = WhisperPhraseProbe::load(&p)
                    && probe.phrase.trim().to_lowercase() == target
                {
                    return Some(p);
                }
            }
        }
        None
    }

    /// Lists all valid shipped preset `.qwake` probes in `presets_dir` (sorted deterministically).
    pub fn list_presets(&self) -> Vec<(PathBuf, WhisperPhraseProbe)> {
        let mut paths = Vec::new();
        if let Ok(entries) = fs::read_dir(&self.presets_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) == Some("qwake") {
                    paths.push(p);
                }
            }
        }
        paths.sort();
        let mut out = Vec::new();
        for p in paths {
            match WhisperPhraseProbe::load(&p) {
                Ok(probe) => out.push((p, probe)),
                Err(_) => log::warn!("skipping invalid WhisperWake preset (load_error)"),
            }
        }
        out
    }

    /// Returns the optional `.qturn` end-of-turn pause probe (`probes/turn.qturn`) when present.
    pub fn turn_probe_path(&self) -> Option<PathBuf> {
        let p = self.dir.join("probes/turn.qturn");
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.len() > 0)
            .then_some(p)
    }

    /// Returns the optional `.qcmd` reflex command bank (`probes/reflex.qcmd`) when present.
    pub fn cmd_bank_path(&self) -> Option<PathBuf> {
        let p = self.dir.join("probes/reflex.qcmd");
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.len() > 0)
            .then_some(p)
    }
}

/// Generates a stable, collision-free lowercase ASCII slug ID for a custom wake phrase.
pub fn custom_phrase_id(phrase: &str) -> String {
    let canonical = phrase.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut slug = String::with_capacity(canonical.len() + 12);
    let mut prev_us = false;
    let mut has_non_space_punct = false;
    for ch in canonical.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_us = false;
        } else if ch.is_whitespace() {
            if !prev_us && !slug.is_empty() {
                slug.push('_');
                prev_us = true;
            }
        } else {
            if !ch.is_alphabetic() {
                has_non_space_punct = true;
            }
            if !prev_us && !slug.is_empty() {
                slug.push('_');
                prev_us = true;
            }
        }
    }
    let slug = slug.trim_matches('_');
    if !slug.is_empty() && canonical.is_ascii() && !has_non_space_punct {
        format!("phrase_{slug}")
    } else {
        // Deterministic FNV-1a 32-bit hash over canonical lowercase phrase so non-ASCII scripts
        // and punctuation variants (`good morning` vs `good-morning`) never collide.
        let mut h: u32 = 0x811c_9dc5;
        for b in canonical.to_lowercase().as_bytes() {
            h ^= *b as u32;
            h = h.wrapping_mul(0x0100_0193);
        }
        if slug.is_empty() {
            format!("phrase_{h:08x}")
        } else {
            format!("phrase_{slug}_{h:04x}", h = h & 0xffff)
        }
    }
}

fn sanitize_probe_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_us = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_us = false;
        } else if !prev_us && !out.is_empty() {
            out.push('_');
            prev_us = true;
        }
    }
    out.trim_matches('_').to_string()
}

/// Compiled L2-regularized linear hyperplane for one wake phrase (`~15.4 KB` on disk).
#[derive(Debug, Clone, PartialEq)]
pub struct WhisperPhraseProbe {
    pub id: String,
    pub phrase: String,
    pub language_hint: Option<String>,
    pub dims: usize,
    pub n_bins: usize,
    pub win_mel_frames: usize,
    pub threshold: f32,
    pub media_delta: f32,
    pub sens_delta: f32,
    pub bias: f32,
    pub weights: Vec<f32>,
}

impl WhisperPhraseProbe {
    /// Scores one L2-normalized temporal-pyramid embedding (`w · x + b`).
    #[inline]
    pub fn score_embedding(&self, emb: &[f32]) -> f32 {
        if emb.len() != self.weights.len() {
            return f32::NEG_INFINITY;
        }
        let mut acc = self.bias as f64;
        for (&w, &x) in self.weights.iter().zip(emb.iter()) {
            acc += (w as f64) * (x as f64);
        }
        acc as f32
    }

    /// Returns the effective media-playback threshold boost clamped to
    /// `0.0..=WHISPER_WAKE_MAX_MEDIA_DELTA` (`<= +0.02`).
    #[inline]
    pub fn effective_media_delta(&self) -> f32 {
        if self.media_delta.is_finite() {
            self.media_delta.clamp(0.0, WHISPER_WAKE_MAX_MEDIA_DELTA)
        } else {
            0.0
        }
    }

    /// Computes effective trigger threshold for the current household sensitivity and media state.
    ///
    /// Media bleed already lowers WhisperWake embedding similarity while `WakeVadGate` and
    /// spatial speech gating block unvoiced music, so positive `media_delta` is capped at
    /// [`WHISPER_WAKE_MAX_MEDIA_DELTA`] (`+0.02`) rather than imposing a punitive `+0.10` penalty.
    pub fn effective_threshold(
        &self,
        sensitivity: WakeSensitivityLevel,
        media_playing: bool,
    ) -> f32 {
        self.effective_threshold_with_bleed(sensitivity, media_playing, false)
    }

    /// Computes effective trigger threshold with residual-bleed awareness: when `media_playing`
    /// is `true` and `low_media_bleed` confirms AEC3 already holds pre-AGC bleed below
    /// [`WHISPER_WAKE_LOW_BLEED_DBFS`] (`-38 dBFS`), omits the stacked `media_delta` boost so
    /// AEC3-attenuated far-field speech over music is not over-penalized.
    pub fn effective_threshold_with_bleed(
        &self,
        sensitivity: WakeSensitivityLevel,
        media_playing: bool,
        low_media_bleed: bool,
    ) -> f32 {
        let sens = match sensitivity {
            WakeSensitivityLevel::Less => self.sens_delta,
            WakeSensitivityLevel::Normal => 0.0,
            WakeSensitivityLevel::More => -self.sens_delta,
        };
        let media = if media_playing && !low_media_bleed {
            self.effective_media_delta()
        } else {
            0.0
        };
        self.threshold + sens + media
    }

    fn encode_qwake_prefix(&self, version: u32, extra_bytes: usize) -> Result<Vec<u8>, String> {
        if self.weights.len() != self.dims || self.dims == 0 || self.dims > 16_384 {
            return Err(format!("invalid probe dims {}", self.dims));
        }
        let id_b = self.id.as_bytes();
        let ph_b = self.phrase.as_bytes();
        let lg_b = self.language_hint.as_deref().unwrap_or("").as_bytes();
        if id_b.len() > 128 || ph_b.len() > 256 || lg_b.len() > 32 {
            return Err("probe metadata string exceeds length cap".into());
        }
        let mut buf = Vec::with_capacity(
            48 + id_b.len() + ph_b.len() + lg_b.len() + self.dims * 4 + extra_bytes + 8,
        );
        buf.extend_from_slice(QWAKE_MAGIC);
        buf.extend_from_slice(&version.to_le_bytes());
        buf.extend_from_slice(&(self.dims as u32).to_le_bytes());
        buf.extend_from_slice(&(self.n_bins as u32).to_le_bytes());
        buf.extend_from_slice(&(self.win_mel_frames as u32).to_le_bytes());
        buf.extend_from_slice(&self.threshold.to_le_bytes());
        buf.extend_from_slice(&self.media_delta.to_le_bytes());
        buf.extend_from_slice(&self.sens_delta.to_le_bytes());
        buf.extend_from_slice(&self.bias.to_le_bytes());
        buf.extend_from_slice(&(id_b.len() as u16).to_le_bytes());
        buf.extend_from_slice(&(ph_b.len() as u16).to_le_bytes());
        buf.extend_from_slice(&(lg_b.len() as u16).to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(id_b);
        buf.extend_from_slice(ph_b);
        buf.extend_from_slice(lg_b);
        for &w in &self.weights {
            buf.extend_from_slice(&w.to_le_bytes());
        }
        Ok(buf)
    }

    /// Serializes this probe into the checksummed `QWK1` binary format.
    pub fn to_bytes(&self) -> Result<Vec<u8>, String> {
        let mut buf = self.encode_qwake_prefix(QWAKE_VERSION, 0)?;
        let csum = fnv1a_64(&buf);
        buf.extend_from_slice(&csum.to_le_bytes());
        Ok(buf)
    }

    /// Parses and checksum-verifies a `QWK1` (v1 base or v2 adapted) binary probe.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        let (probe, _) = parse_qwake_with_history(bytes)?;
        Ok(probe)
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let data = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        Self::from_bytes(&data)
    }

    /// Writes atomically (temp file + rename) so concurrent boots never read a half-written probe.
    pub fn save_atomic(&self, path: &Path) -> Result<(), String> {
        let bytes = self.to_bytes()?;
        write_atomic_bytes(path, &bytes)
    }
}

/// Optional footer tag inside `QWK1` v2 trailers binding persisted adaptation to its canonical base.
const QWAKE_BASE_TAG: [u8; 4] = *b"BASE";

/// Stable 64-bit fingerprint of a canonical base probe's geometry, bias, and weights.
fn base_probe_fingerprint(base: &WhisperPhraseProbe) -> u64 {
    let mut bytes = Vec::with_capacity(8 + base.weights.len() * 4);
    bytes.extend_from_slice(&(base.dims as u32).to_le_bytes());
    bytes.extend_from_slice(&base.bias.to_le_bytes());
    for &w in &base.weights {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    fnv1a_64(&bytes)
}

fn base_path_matches_base(base_path: Option<&Path>, base: &WhisperPhraseProbe) -> bool {
    let Some(bp) = base_path else {
        return true;
    };
    WhisperPhraseProbe::load(bp)
        .map(|disk| disk.dims == base.dims && disk.weights == base.weights && disk.bias == base.bias)
        .unwrap_or(false)
}

/// Bounded household adaptation history embedded inside persisted `QWK1` v2 adapted probes.
#[derive(Debug, Clone, Default, PartialEq)]
struct PersistedAdaptHistory {
    pos_embs: Vec<Vec<f32>>,
    fp_embs: Vec<Vec<f32>>,
    last_max_neg_margin: Option<f32>,
    base_fingerprint: Option<u64>,
}

fn write_atomic_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("qwake.tmp.{}", std::process::id()));
    fs::write(&tmp, bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("rename {} -> {}: {e}", tmp.display(), path.display())
    })
}

fn parse_qwake_v2_history(
    trailer: &[u8],
    expected_dims: usize,
) -> (PersistedAdaptHistory, usize) {
    if trailer.len() < 12 {
        return (
            PersistedAdaptHistory::default(),
            usize::from(!trailer.is_empty()),
        );
    }
    let margin_raw = f32::from_le_bytes(trailer[0..4].try_into().unwrap());
    let last_max_neg_margin = margin_raw.is_finite().then_some(margin_raw);
    let pos_count = u32::from_le_bytes(trailer[4..8].try_into().unwrap()) as usize;
    let fp_count = u32::from_le_bytes(trailer[8..12].try_into().unwrap()) as usize;
    if pos_count > MAX_PERSISTED_HISTORY_ENTRIES || fp_count > MAX_PERSISTED_HISTORY_ENTRIES {
        return (PersistedAdaptHistory::default(), 1);
    }

    let mut off = 12usize;
    let mut dropped = 0usize;

    let read_list = |count: usize,
                     off: &mut usize,
                     max_keep: usize,
                     dropped: &mut usize|
     -> Option<Vec<Vec<f32>>> {
        let mut out = Vec::with_capacity(count.min(max_keep));
        for _ in 0..count {
            let len_end = off.checked_add(4)?;
            if len_end > trailer.len() {
                return None;
            }
            let vec_len =
                u32::from_le_bytes(trailer[*off..len_end].try_into().unwrap()) as usize;
            *off = len_end;
            if vec_len > 16_384 {
                return None;
            }
            let byte_len = vec_len.checked_mul(4)?;
            let data_end = off.checked_add(byte_len)?;
            if data_end > trailer.len() {
                return None;
            }
            if vec_len != expected_dims {
                *off = data_end;
                *dropped += 1;
                continue;
            }
            let mut emb = Vec::with_capacity(vec_len);
            let mut all_finite = true;
            for chunk in trailer[*off..data_end].chunks_exact(4) {
                let v = f32::from_le_bytes(chunk.try_into().unwrap());
                if !v.is_finite() {
                    all_finite = false;
                    break;
                }
                emb.push(v);
            }
            *off = data_end;
            if all_finite {
                out.push(emb);
            } else {
                *dropped += 1;
            }
        }
        if out.len() > max_keep {
            let excess = out.len() - max_keep;
            out.drain(..excess);
            *dropped += excess;
        }
        Some(out)
    };

    let Some(pos_embs) = read_list(pos_count, &mut off, MAX_ADAPT_POSITIVES, &mut dropped) else {
        return (PersistedAdaptHistory::default(), dropped.max(1));
    };
    let Some(fp_embs) = read_list(fp_count, &mut off, MAX_ADAPT_FALSE_WAKES, &mut dropped) else {
        return (
            PersistedAdaptHistory {
                pos_embs,
                fp_embs: Vec::new(),
                last_max_neg_margin,
                base_fingerprint: None,
            },
            dropped.max(1),
        );
    };
    let mut base_fingerprint = None;
    if trailer.len().saturating_sub(off) == 12 && trailer[off..off + 4] == QWAKE_BASE_TAG {
        base_fingerprint = Some(u64::from_le_bytes(
            trailer[off + 4..off + 12].try_into().unwrap(),
        ));
        off += 12;
    }
    if off != trailer.len() {
        dropped += 1;
    }
    (
        PersistedAdaptHistory {
            pos_embs,
            fp_embs,
            last_max_neg_margin,
            base_fingerprint,
        },
        dropped,
    )
}

fn parse_qwake_with_history(
    bytes: &[u8],
) -> Result<(WhisperPhraseProbe, PersistedAdaptHistory), String> {
    if bytes.len() < 52 {
        return Err("qwake file truncated".into());
    }
    if &bytes[0..4] != QWAKE_MAGIC {
        return Err("invalid qwake magic".into());
    }
    let body = &bytes[..bytes.len() - 8];
    let expected = u64::from_le_bytes(bytes[bytes.len() - 8..].try_into().unwrap());
    let actual = fnv1a_64(body);
    if actual != expected {
        return Err(format!(
            "qwake checksum mismatch ({actual:#x} != {expected:#x})"
        ));
    }
    let rd_u32 = |o: usize| u32::from_le_bytes(body[o..o + 4].try_into().unwrap());
    let rd_f32 = |o: usize| f32::from_le_bytes(body[o..o + 4].try_into().unwrap());
    let rd_u16 = |o: usize| u16::from_le_bytes(body[o..o + 2].try_into().unwrap());

    let version = rd_u32(4);
    if version != QWAKE_VERSION && version != QWAKE_VERSION_ADAPTED {
        return Err(format!("unsupported qwake version {version}"));
    }
    let dims = rd_u32(8) as usize;
    let n_bins = rd_u32(12) as usize;
    let win_mel_frames = rd_u32(16) as usize;
    if dims == 0 || dims > 16_384 || n_bins == 0 || n_bins > 16 || win_mel_frames < 20 {
        return Err(format!(
            "invalid qwake geometry dims={dims} n_bins={n_bins} win={win_mel_frames}"
        ));
    }
    let threshold = rd_f32(20);
    let media_delta = rd_f32(24);
    let sens_delta = rd_f32(28);
    let bias = rd_f32(32);
    if !threshold.is_finite()
        || !media_delta.is_finite()
        || !sens_delta.is_finite()
        || !bias.is_finite()
    {
        return Err("non-finite scalar in qwake header".into());
    }
    let id_len = rd_u16(36) as usize;
    let ph_len = rd_u16(38) as usize;
    let lg_len = rd_u16(40) as usize;
    let weights_bytes = dims
        .checked_mul(4)
        .ok_or_else(|| "qwake weights size overflow".to_string())?;
    let need = 44usize
        .checked_add(id_len)
        .and_then(|v| v.checked_add(ph_len))
        .and_then(|v| v.checked_add(lg_len))
        .and_then(|v| v.checked_add(weights_bytes))
        .ok_or_else(|| "qwake payload length overflow".to_string())?;
    if version == QWAKE_VERSION {
        if body.len() != need {
            return Err(format!(
                "qwake payload size mismatch ({} != {need})",
                body.len()
            ));
        }
    } else if body.len() < need {
        return Err(format!(
            "qwake payload size mismatch ({} < {need})",
            body.len()
        ));
    }
    let mut off = 44;
    let id = std::str::from_utf8(&body[off..off + id_len])
        .map_err(|_| "invalid utf-8 in qwake id")?
        .to_string();
    off += id_len;
    let phrase = std::str::from_utf8(&body[off..off + ph_len])
        .map_err(|_| "invalid utf-8 in qwake phrase")?
        .to_string();
    off += ph_len;
    let lang_raw = std::str::from_utf8(&body[off..off + lg_len])
        .map_err(|_| "invalid utf-8 in qwake language_hint")?;
    let language_hint = (!lang_raw.is_empty()).then(|| lang_raw.to_string());
    off += lg_len;

    let mut weights = Vec::with_capacity(dims);
    for chunk in body[off..need].chunks_exact(4) {
        let w = f32::from_le_bytes(chunk.try_into().unwrap());
        if !w.is_finite() {
            return Err("non-finite weight in qwake".into());
        }
        weights.push(w);
    }

    let history = if version == QWAKE_VERSION_ADAPTED {
        let (h, dropped) = parse_qwake_v2_history(&body[need..], dims);
        if dropped > 0 {
            let safe_id = crate::redacted_wake_id(&id);
            log::warn!(
                event = "whisper_wake_history_sanitized",
                id = safe_id,
                dropped = dropped as u64;
                "whisper_wake: sanitized {dropped} malformed/excess persisted adaptation embedding(s) for {safe_id}"
            );
        }
        h
    } else {
        PersistedAdaptHistory::default()
    };

    Ok((
        WhisperPhraseProbe {
            id,
            phrase,
            language_hint,
            dims,
            n_bins,
            win_mel_frames,
            threshold,
            media_delta,
            sens_delta,
            bias,
            weights,
        },
        history,
    ))
}

fn encode_qwake_with_history(
    probe: &WhisperPhraseProbe,
    history: &PersistedAdaptHistory,
) -> Result<Vec<u8>, String> {
    let pos_valid: Vec<&[f32]> = history
        .pos_embs
        .iter()
        .filter(|e| e.len() == probe.dims && e.iter().all(|v| v.is_finite()))
        .map(Vec::as_slice)
        .collect();
    let pos_slice = if pos_valid.len() > MAX_ADAPT_POSITIVES {
        &pos_valid[pos_valid.len() - MAX_ADAPT_POSITIVES..]
    } else {
        &pos_valid[..]
    };
    let fp_valid: Vec<&[f32]> = history
        .fp_embs
        .iter()
        .filter(|e| e.len() == probe.dims && e.iter().all(|v| v.is_finite()))
        .map(Vec::as_slice)
        .collect();
    let fp_slice = if fp_valid.len() > MAX_ADAPT_FALSE_WAKES {
        &fp_valid[fp_valid.len() - MAX_ADAPT_FALSE_WAKES..]
    } else {
        &fp_valid[..]
    };
    let margin = history.last_max_neg_margin.filter(|m| m.is_finite());
    if pos_slice.is_empty()
        && fp_slice.is_empty()
        && margin.is_none()
        && history.base_fingerprint.is_none()
    {
        return probe.to_bytes();
    }
    let fp_extra = if history.base_fingerprint.is_some() {
        12usize
    } else {
        0
    };
    let extra_bytes = 12usize
        .saturating_add(fp_extra)
        .saturating_add(
            pos_slice
                .len()
                .saturating_add(fp_slice.len())
                .saturating_mul(4usize.saturating_add(probe.dims.saturating_mul(4))),
        );
    let mut buf = probe.encode_qwake_prefix(QWAKE_VERSION_ADAPTED, extra_bytes)?;
    buf.extend_from_slice(&margin.unwrap_or(f32::NAN).to_le_bytes());
    buf.extend_from_slice(&(pos_slice.len() as u32).to_le_bytes());
    buf.extend_from_slice(&(fp_slice.len() as u32).to_le_bytes());
    for &emb in pos_slice {
        buf.extend_from_slice(&(emb.len() as u32).to_le_bytes());
        for &x in emb {
            buf.extend_from_slice(&x.to_le_bytes());
        }
    }
    for &emb in fp_slice {
        buf.extend_from_slice(&(emb.len() as u32).to_le_bytes());
        for &x in emb {
            buf.extend_from_slice(&x.to_le_bytes());
        }
    }
    if let Some(fp) = history.base_fingerprint {
        buf.extend_from_slice(&QWAKE_BASE_TAG);
        buf.extend_from_slice(&fp.to_le_bytes());
    }
    let csum = fnv1a_64(&buf);
    buf.extend_from_slice(&csum.to_le_bytes());
    Ok(buf)
}

fn load_qwake_with_history(
    path: &Path,
) -> Result<(WhisperPhraseProbe, PersistedAdaptHistory), String> {
    let data = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    parse_qwake_with_history(&data)
}

fn save_adapted_probe_atomic(
    path: &Path,
    probe: &WhisperPhraseProbe,
    history: &PersistedAdaptHistory,
) -> Result<(), String> {
    let bytes = encode_qwake_with_history(probe, history)?;
    write_atomic_bytes(path, &bytes)
}

/// Pure-Rust margin-centered MAP logistic solver (Barzilai-Borwein gradient descent with Armijo
/// backtracking). Zero BLAS dependencies; solves `512 x 3840` in `~25-50 ms` on Cortex-A53.
///
/// Minimizes the strictly convex objective anchored to `(w_prior, b_prior)`:
/// - Prior: `0.5 * lam * (||w - w_prior||^2 + (b - b_prior)^2)`
/// - Positives: `pos_weight * softplus(pos_margin - (x·w + b - threshold))`
/// - False-wake hard negatives: `hard_neg_weight * softplus((x·w + b - threshold) + neg_margin)`
/// - Background negative bank: quadratic barrier `0.5 * neg_bank_weight * max(0, x·w + b - (threshold - bank_margin))^2`
///   so already-safe background rows exert zero downward bias drag while any encroaching negative
///   hits a stiff wall.
#[allow(clippy::too_many_arguments)]
pub fn solve_map_logreg(
    dims: usize,
    w_prior: &[f32],
    b_prior: f32,
    threshold: f32,
    pos_embs: &[Vec<f32>],
    pos_weight: f64,
    hard_neg_embs: &[Vec<f32>],
    hard_neg_weight: f64,
    neg_bank: Option<&NegativeEmbeddingBank>,
    neg_bank_weight: f64,
    lam: f64,
    max_iters: usize,
) -> Result<(Vec<f32>, f32), String> {
    let bank_cap = (threshold as f64) - (ADAPT_NEG_BANK_MIN_MARGIN as f64);
    solve_map_logreg_with_bank_cap(
        dims,
        w_prior,
        b_prior,
        threshold,
        pos_embs,
        pos_weight,
        hard_neg_embs,
        hard_neg_weight,
        neg_bank,
        neg_bank_weight,
        bank_cap,
        lam,
        max_iters,
    )
}

#[allow(clippy::too_many_arguments)]
fn solve_map_logreg_with_bank_cap(
    dims: usize,
    w_prior: &[f32],
    b_prior: f32,
    threshold: f32,
    pos_embs: &[Vec<f32>],
    pos_weight: f64,
    hard_neg_embs: &[Vec<f32>],
    hard_neg_weight: f64,
    neg_bank: Option<&NegativeEmbeddingBank>,
    neg_bank_weight: f64,
    bank_cap: f64,
    lam: f64,
    max_iters: usize,
) -> Result<(Vec<f32>, f32), String> {
    if w_prior.len() != dims || dims == 0 {
        return Err("invalid prior dimension".into());
    }
    if let Some(nb) = neg_bank
        && nb.dims != dims
    {
        return Err(format!("neg_bank dims {} != probe dims {dims}", nb.dims));
    }

    const POS_MARGIN: f64 = 1.5;
    const NEG_MARGIN: f64 = 1.0;
    let thr = threshold as f64;

    let mut w: Vec<f64> = w_prior.iter().map(|&x| x as f64).collect();
    let mut b: f64 = b_prior as f64;
    let mut grad_w = vec![0.0f64; dims];
    let mut prev_w = vec![0.0f64; dims];
    let mut prev_g = vec![0.0f64; dims];
    let mut prev_b = b;
    let mut prev_gb = 0.0f64;

    let eval_obj_and_grad = |w_cur: &[f64], b_cur: f64, gw: &mut [f64]| -> (f64, f64) {
        // Regularize bias 4x tighter than weights so false-wake suppression rotates the 3,840-dim
        // hyperplane direction rather than dragging the global intercept down across all real wakes.
        let lam_b = lam * 4.0;
        let b_diff = b_cur - b_prior as f64;
        let mut obj = 0.5 * lam_b * b_diff * b_diff;
        let mut gb = lam_b * b_diff;
        for d in 0..dims {
            let diff = w_cur[d] - w_prior[d] as f64;
            obj += 0.5 * lam * diff * diff;
            gw[d] = lam * diff;
        }
        // Confirmed household positives: push score >= threshold + POS_MARGIN.
        for x in pos_embs {
            if x.len() != dims {
                continue;
            }
            let mut z = b_cur;
            for d in 0..dims {
                z += (x[d] as f64) * w_cur[d];
            }
            let u = POS_MARGIN - (z - thr); // want u <= 0
            let uc = u.clamp(-30.0, 30.0);
            let loss = if u > 0.0 {
                u + (-u).exp().ln_1p()
            } else {
                u.exp().ln_1p()
            };
            let sig = 1.0 / (1.0 + (-uc).exp());
            obj += pos_weight * loss;
            let err = -pos_weight * sig;
            gb += err;
            for d in 0..dims {
                gw[d] += err * (x[d] as f64);
            }
        }
        // Real false-wake hard negatives: push score <= threshold - NEG_MARGIN.
        for x in hard_neg_embs {
            if x.len() != dims {
                continue;
            }
            let mut z = b_cur;
            for d in 0..dims {
                z += (x[d] as f64) * w_cur[d];
            }
            let u = (z - thr) + NEG_MARGIN; // want u <= 0
            let uc = u.clamp(-30.0, 30.0);
            let loss = if u > 0.0 {
                u + (-u).exp().ln_1p()
            } else {
                u.exp().ln_1p()
            };
            let sig = 1.0 / (1.0 + (-uc).exp());
            obj += hard_neg_weight * loss;
            let err = hard_neg_weight * sig;
            gb += err;
            for d in 0..dims {
                gw[d] += err * (x[d] as f64);
            }
        }
        // Background negative bank: quadratic barrier ONLY when score > threshold - BANK_MARGIN.
        if let Some(nb) = neg_bank {
            for r in 0..nb.num_rows() {
                let row = &nb.data[r * dims..(r + 1) * dims];
                let sc = nb.scales[r] as f64;
                let mut dot = 0.0f64;
                for d in 0..dims {
                    dot += (row[d] as f64) * w_cur[d];
                }
                let z = dot * sc + b_cur;
                let excess = z - bank_cap;
                if excess > 0.0 {
                    obj += 0.5 * neg_bank_weight * excess * excess;
                    let err = neg_bank_weight * excess;
                    gb += err;
                    let err_sc = err * sc;
                    for d in 0..dims {
                        gw[d] += err_sc * (row[d] as f64);
                    }
                }
            }
        }
        (obj, gb)
    };

    let (mut cur_obj, mut gb) = eval_obj_and_grad(&w, b, &mut grad_w);
    let mut step = 1.0 / (lam + 10.0);
    let mut cand_w = vec![0.0f64; dims];
    let mut cand_g = vec![0.0f64; dims];

    for iter in 0..max_iters.max(1) {
        let gnorm2: f64 = grad_w.iter().map(|&g| g * g).sum::<f64>() + gb * gb;
        if gnorm2.sqrt() < 1e-4 {
            break;
        }
        if iter > 0 {
            let mut sy = (b - prev_b) * (gb - prev_gb);
            let mut ss = (b - prev_b) * (b - prev_b);
            for d in 0..dims {
                let ds = w[d] - prev_w[d];
                let dy = grad_w[d] - prev_g[d];
                sy += ds * dy;
                ss += ds * ds;
            }
            if sy > 1e-12 && ss > 1e-16 {
                step = (ss / sy).clamp(1e-5, 10.0);
            }
        }

        // Backtracking line search ensuring strict monotone descent.
        let mut alpha = step;
        let mut accepted = false;
        for _ in 0..8 {
            for d in 0..dims {
                cand_w[d] = w[d] - alpha * grad_w[d];
            }
            let cand_b = b - alpha * gb;
            let (cand_obj, cand_gb) = eval_obj_and_grad(&cand_w, cand_b, &mut cand_g);
            if cand_obj <= cur_obj - 1e-4 * alpha * gnorm2 {
                prev_w.copy_from_slice(&w);
                prev_g.copy_from_slice(&grad_w);
                prev_b = b;
                prev_gb = gb;
                w.copy_from_slice(&cand_w);
                grad_w.copy_from_slice(&cand_g);
                b = cand_b;
                gb = cand_gb;
                cur_obj = cand_obj;
                accepted = true;
                break;
            }
            alpha *= 0.4;
        }
        if !accepted {
            break;
        }
    }

    Ok((w.into_iter().map(|x| x as f32).collect(), b as f32))
}

/// Outcome of a safety-gated online household adaptation step.
#[derive(Debug, Clone, PartialEq)]
pub enum AdaptationOutcome {
    Updated {
        drift_l2: f32,
        max_neg_score: f32,
        threshold: f32,
    },
    RejectedSafetyGate(String),
}

fn check_adapted_probe_recall_guard(
    base_probe: &WhisperPhraseProbe,
    cand_w: &[f32],
    cand_b: f32,
) -> Result<(), String> {
    let base_norm = base_probe
        .weights
        .iter()
        .map(|&x| (x as f64).powi(2))
        .sum::<f64>()
        .sqrt();
    let cand_norm = cand_w
        .iter()
        .map(|&x| (x as f64).powi(2))
        .sum::<f64>()
        .sqrt();
    if !base_norm.is_finite() || !cand_norm.is_finite() || base_norm < 1e-6 || cand_norm < 1e-6 {
        return Err("degenerate probe weight norm".into());
    }
    let dot: f64 = cand_w
        .iter()
        .zip(base_probe.weights.iter())
        .map(|(&a, &b)| (a as f64) * (b as f64))
        .sum();
    let cosine = (dot / (base_norm * cand_norm)) as f32;
    if !cosine.is_finite() || cosine < ADAPT_MIN_BASE_COSINE {
        return Err(format!(
            "base cosine {cosine:.3} fell below recall guard {ADAPT_MIN_BASE_COSINE:.2}"
        ));
    }
    let bias_drop = base_probe.bias - cand_b;
    if !bias_drop.is_finite() || bias_drop > ADAPT_MAX_BIAS_DROP {
        return Err(format!(
            "probe bias dropped by {bias_drop:.3} > recall guard {ADAPT_MAX_BIAS_DROP:.2}"
        ));
    }
    let base_canon_score = base_norm + (base_probe.bias as f64);
    let cand_canon_score = (dot / base_norm) + (cand_b as f64);
    let canon_drop = (base_canon_score - cand_canon_score) as f32;
    if !canon_drop.is_finite() || canon_drop > ADAPT_MAX_BASE_SCORE_DROP {
        return Err(format!(
            "canonical base score dropped by {canon_drop:.3} > recall guard {ADAPT_MAX_BASE_SCORE_DROP:.2}"
        ));
    }
    Ok(())
}

/// Safety-gated MAP adaptation of `base_probe` using confirmed household positive turns and
/// `not_addressed` false-wake embeddings against `neg_bank`.
///
/// Enforces strict non-drifting negative-bank bounds (`max_neg <= base.threshold - 0.55` AND
/// `max_neg <= base_max_neg + 0.15`), dampens `pos_weight` as false-wake count grows or negative
/// headroom tightens, and backs off automatically if an initial solve encroaches on the guard.
pub fn adapt_probe_online(
    base_probe: &WhisperPhraseProbe,
    pos_embs: &[Vec<f32>],
    fp_embs: &[Vec<f32>],
    neg_bank: Option<&NegativeEmbeddingBank>,
) -> Result<(WhisperPhraseProbe, AdaptationOutcome), String> {
    if pos_embs.is_empty() && fp_embs.is_empty() {
        return Ok((
            base_probe.clone(),
            AdaptationOutcome::RejectedSafetyGate("no adaptation samples".into()),
        ));
    }

    let base_max_neg = neg_bank.map_or(f32::NEG_INFINITY, |nb| {
        nb.max_score(&base_probe.weights, base_probe.bias)
    });
    let neg_margin_ceiling = base_probe.threshold - ADAPT_NEG_BANK_MIN_MARGIN;
    let neg_drift_ceiling = if base_max_neg.is_finite() {
        base_max_neg + ADAPT_NEG_BANK_MAX_RISE
    } else {
        f32::INFINITY
    };
    let hard_neg_ceiling = neg_margin_ceiling.min(neg_drift_ceiling);
    let barrier_cap = if base_max_neg.is_finite() {
        (neg_margin_ceiling as f64).min((base_max_neg + ADAPT_NEG_BANK_BARRIER_RISE) as f64)
    } else {
        neg_margin_ceiling as f64
    };

    // Dampen positive pull as confirmed history accumulates, when false wakes are present, or
    // when the base probe's negative-bank headroom is already tight.
    let count_scale = 1.0 / (1.0 + 0.25 * (pos_embs.len().saturating_sub(3) as f64));
    let fp_damp = 1.0 / (1.0 + 0.20 * (fp_embs.len() as f64));
    let headroom = if base_max_neg.is_finite() {
        (neg_margin_ceiling - base_max_neg).max(0.0) as f64
    } else {
        1.0
    };
    let margin_damp = (headroom / 0.35).clamp(0.20, 1.0);
    let mut pos_weight = (4.0 * count_scale * fp_damp * margin_damp).clamp(0.25, 4.0);
    let hard_neg_weight = 8.0;
    let mut neg_bank_weight = 80.0;

    let mut new_w = Vec::new();
    let mut new_b = base_probe.bias;
    let mut max_neg = f32::NEG_INFINITY;
    for attempt in 0..3 {
        let (cand_w, cand_b) = solve_map_logreg_with_bank_cap(
            base_probe.dims,
            &base_probe.weights,
            base_probe.bias,
            base_probe.threshold,
            pos_embs,
            pos_weight,
            fp_embs,
            hard_neg_weight,
            neg_bank,
            neg_bank_weight,
            barrier_cap,
            12.0,
            40,
        )?;
        let cand_max_neg = neg_bank.map_or(f32::NEG_INFINITY, |nb| nb.max_score(&cand_w, cand_b));
        new_w = cand_w;
        new_b = cand_b;
        max_neg = cand_max_neg;
        if neg_bank.is_none() || (max_neg.is_finite() && max_neg <= hard_neg_ceiling) {
            break;
        }
        if attempt < 2 {
            pos_weight = (pos_weight * 0.30).max(0.05);
            neg_bank_weight *= 2.0;
        }
    }

    // Safety Gate 1: L2 drift cap prevents runaway updates from noisy sessions.
    let drift_l2 = new_w
        .iter()
        .zip(base_probe.weights.iter())
        .map(|(&a, &b)| ((a - b) as f64).powi(2))
        .sum::<f64>()
        .sqrt() as f32;
    if !drift_l2.is_finite() || drift_l2 > MAX_ADAPT_DRIFT {
        return Ok((
            base_probe.clone(),
            AdaptationOutcome::RejectedSafetyGate(format!(
                "drift {drift_l2:.3} exceeds cap {MAX_ADAPT_DRIFT:.1}"
            )),
        ));
    }

    // Safety Gate 2: Strict negative-bank margin AND drift invariance guard.
    if neg_bank.is_some()
        && (!max_neg.is_finite()
            || max_neg > neg_margin_ceiling
            || (base_max_neg.is_finite() && max_neg > neg_drift_ceiling))
    {
        return Ok((
            base_probe.clone(),
            AdaptationOutcome::RejectedSafetyGate(format!(
                "neg_bank max {max_neg:.3} exceeds guard (cap {hard_neg_ceiling:.3}, base {base_max_neg:.3}, thr {:.3})",
                base_probe.threshold
            )),
        ));
    }

    // Safety Gate 3: Positive-recall retention floor ensures misattributed false-wake feedback
    // can never rotate or depress the hyperplane enough to deafen the unit to real wake speech.
    if let Err(reason) = check_adapted_probe_recall_guard(base_probe, &new_w, new_b) {
        return Ok((
            base_probe.clone(),
            AdaptationOutcome::RejectedSafetyGate(reason),
        ));
    }

    let mut adapted = base_probe.clone();
    adapted.weights = new_w;
    adapted.bias = new_b;
    Ok((
        adapted,
        AdaptationOutcome::Updated {
            drift_l2,
            max_neg_score: max_neg,
            threshold: base_probe.threshold,
        },
    ))
}

/// Synchronous single-window evaluator for offline parity tests, CLI verification, and enrollment.
pub struct WhisperWakeSyncEvaluator {
    session: OrtSession,
    mel: WhisperMelExtractor,
    hidden_buf: Vec<f32>,
}

impl WhisperWakeSyncEvaluator {
    pub fn open(
        encoder_path: &Path,
        ort_lib_path: Option<&Path>,
        intra_threads: usize,
    ) -> Result<Self, String> {
        let session = OrtSession::open(encoder_path, ort_lib_path, intra_threads)?;
        Ok(Self {
            session,
            mel: WhisperMelExtractor::new(),
            hidden_buf: Vec::with_capacity(300 * WHISPER_HIDDEN_DIMS),
        })
    }

    /// Encodes `pcm` (16 kHz mono) into 5-bin temporal-pyramid embeddings `(start_enc, end_enc, vec)`.
    pub fn extract_embeddings(&mut self, pcm: &[i16]) -> Result<Vec<(usize, usize, Vec<f32>)>, String> {
        let (t_even, mel) = self.mel.extract_pcm(pcm);
        if t_even < 6 {
            return Ok(Vec::new());
        }
        let (te, dims) = self
            .session
            .run_whisper_enc(&mel, t_even, &mut self.hidden_buf)?;
        Ok(extract_pyramid_windows(
            &self.hidden_buf[..te * dims],
            te,
            dims,
            WHISPER_WIN_ENC_FRAMES,
            WHISPER_HOP_ENC_FRAMES,
            WHISPER_PYRAMID_BINS,
        ))
    }

    /// Scores every probe against the max-scoring temporal-pyramid window in `pcm`.
    /// Returns `(phrase_id, best_score, effective_threshold, best_end_enc_frame, best_embedding)`.
    pub fn score_probes(
        &mut self,
        pcm: &[i16],
        probes: &[WhisperPhraseProbe],
        sensitivity: WakeSensitivityLevel,
        media_playing: bool,
    ) -> Result<Vec<(String, f32, f32, usize, Option<Vec<f32>>)>, String> {
        let windows = self.extract_embeddings(pcm)?;
        let mut out = Vec::with_capacity(probes.len());
        for p in probes {
            let thr = p.effective_threshold(sensitivity, media_playing);
            let mut best_score = f32::NEG_INFINITY;
            let mut best_end = 0usize;
            let mut best_emb: Option<Vec<f32>> = None;
            for &(_, end_enc, ref emb) in &windows {
                let s = p.score_embedding(emb);
                if s > best_score {
                    best_score = s;
                    best_end = end_enc;
                    best_emb = Some(emb.clone());
                }
            }
            out.push((p.id.clone(), best_score, thr, best_end, best_emb));
        }
        Ok(out)
    }
}

enum WorkerJobKind {
    WakeAndCmd {
        sensitivity: WakeSensitivityLevel,
        media_playing: bool,
        low_media_bleed: bool,
        cmd_mask: ReflexCommandMask,
        cmd_epoch: u64,
        cmd_armed_at_samples: u64,
    },
    TurnProbe {
        seq: u64,
    },
}

struct WorkerJob {
    pcm: Vec<i16>,
    at_samples: u64,
    generation: u64,
    kind: WorkerJobKind,
}

struct WorkerResult {
    generation: u64,
    detection: Option<(WakeDetection, Vec<f32>)>,
    cmd_detection: Option<(ReflexCommandDetection, u64)>,
    turn_verdict: Option<(u64, TurnProbeVerdict)>,
    best_margin: f32,
    at_samples: u64,
    worker_cpu_s: f64,
    pool_cpu_s: f64,
    eval_ms: f64,
}

/// Deterministic eval-hop backoff controller for sustained continuous ambient chatter:
/// runs at `200 ms` (`EVAL_HOP_SAMPLES`) for utterance onset and `< 2.5 s` utterances, backs off
/// to `400 ms` (`SUSTAINED_CHATTER_EVAL_HOP_SAMPLES`) in quiet rooms — or caps at `250 ms`
/// (`MEDIA_CHATTER_EVAL_HOP_SAMPLES`) while external media plays — once continuous active speech
/// exceeds `2.5 s` with no near-miss (`score >= threshold - 0.15`) in the last `1.5 s`, and
/// immediately restores `200 ms` on any silence gap, near-miss score, or `+4.0 dB` foreground
/// onset energy jump over media bleed.
#[derive(Debug, Default, Clone, Copy)]
struct ChatterEvalHopController {
    continuous_speech_samples: usize,
    last_near_miss_at_samples: Option<u64>,
    media_rms_ema_dbfs: Option<f32>,
    media_ema_samples: usize,
}

impl ChatterEvalHopController {
    fn reset(&mut self) {
        self.continuous_speech_samples = 0;
        self.last_near_miss_at_samples = None;
        self.media_rms_ema_dbfs = None;
        self.media_ema_samples = 0;
    }

    fn on_eval_result(&mut self, at_samples: u64, best_margin: f32) {
        if best_margin.is_finite() && best_margin >= -HOP_BACKOFF_NEAR_MISS_MARGIN {
            self.last_near_miss_at_samples = Some(at_samples);
        }
    }

    #[cfg(test)]
    fn on_audio(&mut self, speech_active: bool, n_samples: usize) {
        self.on_audio_with_media(speech_active, n_samples, false, f32::NEG_INFINITY);
    }

    fn on_audio_with_media(
        &mut self,
        speech_active: bool,
        n_samples: usize,
        media_playing: bool,
        frame_rms_dbfs: f32,
    ) {
        if speech_active {
            if media_playing && frame_rms_dbfs.is_finite() {
                if let Some(ema) = self.media_rms_ema_dbfs {
                    let onset_jump = self.media_ema_samples >= MEDIA_HOP_EMA_WARMUP_SAMPLES
                        && frame_rms_dbfs >= MEDIA_HOP_ONSET_MIN_DBFS
                        && frame_rms_dbfs >= ema + MEDIA_HOP_ONSET_JUMP_DB;
                    if onset_jump {
                        self.continuous_speech_samples = 0;
                    }
                    let alpha = if frame_rms_dbfs > ema { 0.05 } else { 0.02 };
                    self.media_rms_ema_dbfs = Some(ema + alpha * (frame_rms_dbfs - ema));
                } else {
                    self.media_rms_ema_dbfs = Some(frame_rms_dbfs);
                }
                self.media_ema_samples = self.media_ema_samples.saturating_add(n_samples);
            } else if !media_playing {
                self.media_rms_ema_dbfs = None;
                self.media_ema_samples = 0;
            }
            self.continuous_speech_samples =
                self.continuous_speech_samples.saturating_add(n_samples);
        } else {
            self.continuous_speech_samples = 0;
            self.media_rms_ema_dbfs = None;
            self.media_ema_samples = 0;
        }
    }

    #[cfg(test)]
    fn current_hop_samples(&self, at_samples: u64) -> usize {
        self.current_hop_samples_with_media(at_samples, false)
    }

    fn current_hop_samples_with_media(&self, at_samples: u64, media_playing: bool) -> usize {
        if self.continuous_speech_samples <= SUSTAINED_CHATTER_TRIGGER_SAMPLES {
            return EVAL_HOP_SAMPLES;
        }
        let recent_near_miss = self.last_near_miss_at_samples.is_some_and(|t| {
            at_samples.saturating_sub(t) < HOP_BACKOFF_NEAR_MISS_HOLD_SAMPLES
        });
        if recent_near_miss {
            EVAL_HOP_SAMPLES
        } else if media_playing {
            MEDIA_CHATTER_EVAL_HOP_SAMPLES
        } else {
            SUSTAINED_CHATTER_EVAL_HOP_SAMPLES
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DispatchRequest {
    None,
    Periodic,
    Tail,
}

/// Deterministic speech-burst & inter-syllable bridge dispatch gate for [`WhisperWakeGroup`].
#[derive(Debug, Default)]
struct WhisperSpeechDispatchGate {
    active_speech_samples: usize,
    samples_since_eval: usize,
    samples_since_speech_end: usize,
    pending_tail_eval: bool,
    hop_controller: ChatterEvalHopController,
}

impl WhisperSpeechDispatchGate {
    fn reset(&mut self) {
        self.active_speech_samples = 0;
        self.samples_since_eval = 0;
        self.samples_since_speech_end = 0;
        self.pending_tail_eval = false;
        self.hop_controller.reset();
    }

    fn reset_hop(&mut self) {
        self.hop_controller.reset();
    }

    fn on_eval_result(&mut self, at_samples: u64, best_margin: f32) {
        self.hop_controller.on_eval_result(at_samples, best_margin);
    }

    fn plan_step(
        &mut self,
        active: bool,
        n_samples: usize,
        at_end: u64,
        media_playing: bool,
        frame_rms_dbfs: f32,
    ) -> DispatchRequest {
        self.samples_since_eval = self.samples_since_eval.saturating_add(n_samples);
        self.hop_controller
            .on_audio_with_media(active, n_samples, media_playing, frame_rms_dbfs);
        if active {
            self.samples_since_speech_end = 0;
            self.active_speech_samples = self
                .active_speech_samples
                .saturating_add(n_samples)
                .min(WHISPER_WAKE_WINDOW_SAMPLES);
            if self.active_speech_samples >= MIN_TAIL_SPEECH_SAMPLES {
                self.pending_tail_eval = true;
            }
            let eval_hop = self
                .hop_controller
                .current_hop_samples_with_media(at_end, media_playing);
            if self.active_speech_samples >= MIN_SPEECH_BURST_SAMPLES
                && self.samples_since_eval >= eval_hop
            {
                return DispatchRequest::Periodic;
            }
        } else if self.pending_tail_eval {
            self.samples_since_speech_end =
                self.samples_since_speech_end.saturating_add(n_samples);
            if self.samples_since_speech_end >= POST_SPEECH_TAIL_SAMPLES {
                return DispatchRequest::Tail;
            }
        } else {
            self.samples_since_speech_end =
                self.samples_since_speech_end.saturating_add(n_samples);
            let reset_after = if media_playing {
                MEDIA_INTER_SYLLABLE_BRIDGE_SAMPLES
            } else {
                POST_SPEECH_TAIL_SAMPLES
            };
            if self.samples_since_speech_end >= reset_after {
                self.active_speech_samples = 0;
            }
        }
        DispatchRequest::None
    }

    fn complete_step(&mut self, req: DispatchRequest, dispatched: bool, media_playing: bool) {
        if dispatched {
            self.samples_since_eval = 0;
        }
        if req == DispatchRequest::Tail
            && (dispatched || self.samples_since_speech_end >= 16_000)
        {
            self.pending_tail_eval = false;
            self.active_speech_samples = if media_playing
                && self.samples_since_speech_end < MEDIA_INTER_SYLLABLE_BRIDGE_SAMPLES
            {
                self.active_speech_samples.min(MEDIA_POST_TAIL_CARRY_SAMPLES)
            } else {
                0
            };
        }
    }

    #[cfg(test)]
    fn step<F>(
        &mut self,
        active: bool,
        n_samples: usize,
        at_end: u64,
        media_playing: bool,
        frame_rms_dbfs: f32,
        mut try_dispatch: F,
    ) -> bool
    where
        F: FnMut(u64) -> bool,
    {
        let req = self.plan_step(active, n_samples, at_end, media_playing, frame_rms_dbfs);
        let dispatched = if req != DispatchRequest::None {
            try_dispatch(at_end)
        } else {
            false
        };
        self.complete_step(req, dispatched, media_playing);
        dispatched
    }
}

struct ProbeSlotState {
    base: WhisperPhraseProbe,
    active: WhisperPhraseProbe,
    pos_embs: Vec<Vec<f32>>,
    fp_embs: Vec<Vec<f32>>,
    base_path: Option<PathBuf>,
    persist_path: Option<PathBuf>,
    has_persisted_adaptation: bool,
    last_max_neg_margin: Option<f32>,
    adapt_rev: u64,
}

struct PendingTrigger {
    phrase_id: String,
    embedding: Vec<f32>,
    captured_at: Instant,
    reload_epoch: u64,
}

struct SharedWhisperWakeState {
    slots: RwLock<Vec<ProbeSlotState>>,
    // Strict lock ordering: `adapt_lock` -> `persist_lock` -> `slots`.
    // `reload_slots_into_shared` runs on the wake thread and never acquires `adapt_lock`,
    // only taking `persist_lock` around its brief commit so stale feedback workers cannot
    // resurrect deleted or re-enrolled `.adapted.qwake` files.
    adapt_lock: Mutex<()>,
    persist_lock: Mutex<()>,
    adapt_revision: AtomicU64,
    reload_epoch: AtomicU64,
    neg_bank_path: Option<PathBuf>,
    turn_probe: Option<Arc<WhisperTurnProbe>>,
    cmd_bank: Option<Arc<WhisperCommandBank>>,
    in_flight: AtomicBool,
    generation: AtomicU64,
    last_trigger: Mutex<Option<PendingTrigger>>,
    near_miss_log_at: Mutex<HashMap<String, Instant>>,
    adapt_pos: AtomicU32,
    adapt_fp: AtomicU32,
    adapt_max_neg_margin_bits: AtomicU32,
    pool_cpu: Mutex<crate::cpu::PoolCpuMeter>,
}

impl SharedWhisperWakeState {
    #[cfg(test)]
    fn new(loaded_slots: Vec<ProbeSlotState>, neg_bank_path: Option<PathBuf>) -> Self {
        Self::with_probes(loaded_slots, neg_bank_path, None, None)
    }

    fn with_probes(
        loaded_slots: Vec<ProbeSlotState>,
        neg_bank_path: Option<PathBuf>,
        turn_probe: Option<Arc<WhisperTurnProbe>>,
        cmd_bank: Option<Arc<WhisperCommandBank>>,
    ) -> Self {
        let shared = Self {
            slots: RwLock::new(loaded_slots),
            adapt_lock: Mutex::new(()),
            persist_lock: Mutex::new(()),
            adapt_revision: AtomicU64::new(0),
            reload_epoch: AtomicU64::new(0),
            neg_bank_path,
            turn_probe,
            cmd_bank,
            in_flight: AtomicBool::new(false),
            generation: AtomicU64::new(1),
            last_trigger: Mutex::new(None),
            near_miss_log_at: Mutex::new(HashMap::new()),
            adapt_pos: AtomicU32::new(0),
            adapt_fp: AtomicU32::new(0),
            adapt_max_neg_margin_bits: AtomicU32::new(f32::NAN.to_bits()),
            pool_cpu: Mutex::new(crate::cpu::PoolCpuMeter::new("wake-whisper")),
        };
        if let Ok(guard) = shared.slots.read() {
            sync_adapt_telemetry(&shared, &guard);
        }
        shared
    }

    fn adaptation_stats(&self) -> WakeAdaptationStats {
        let bits = self.adapt_max_neg_margin_bits.load(Ordering::Acquire);
        let margin = f32::from_bits(bits);
        WakeAdaptationStats {
            adapt_pos: self.adapt_pos.load(Ordering::Acquire),
            adapt_fp: self.adapt_fp.load(Ordering::Acquire),
            adapt_max_neg_margin: margin.is_finite().then_some(margin),
        }
    }
}

fn log_whisper_wake_near_miss(phrase_id: &str, score: f32, thr: f32, media_playing: bool) {
    let safe_id = crate::redacted_wake_id(phrase_id);
    let margin = score - thr;
    log::info!(
        event = "whisper_wake_near_miss",
        id = safe_id,
        engine = "whisper_wake",
        score = score as f64,
        threshold = thr as f64,
        margin = margin as f64,
        media = media_playing;
        "wake word {} (whisper_wake): near miss score={:.3} thr={:.3} (margin={:+.3}) media={}",
        safe_id,
        score,
        thr,
        margin,
        media_playing
    );
}

fn sync_adapt_telemetry(shared: &SharedWhisperWakeState, slots: &[ProbeSlotState]) {
    let total_pos: u32 = slots
        .iter()
        .map(|s| s.pos_embs.len().min(u32::MAX as usize) as u32)
        .sum();
    let total_fp: u32 = slots
        .iter()
        .map(|s| s.fp_embs.len().min(u32::MAX as usize) as u32)
        .sum();
    let min_margin = slots
        .iter()
        .filter_map(|s| s.last_max_neg_margin)
        .filter(|m| m.is_finite())
        .fold(f32::INFINITY, f32::min);
    shared.adapt_pos.store(total_pos, Ordering::Release);
    shared.adapt_fp.store(total_fp, Ordering::Release);
    shared.adapt_max_neg_margin_bits.store(
        if min_margin.is_finite() {
            min_margin.to_bits()
        } else {
            f32::NAN.to_bits()
        },
        Ordering::Release,
    );
}

fn purge_degraded_persisted_probe(
    phrase_id: &str,
    path: &Path,
    base_path: Option<&Path>,
    reason: &str,
) {
    let safe_id = crate::redacted_wake_id(phrase_id);
    log::warn!(
        "whisper_wake_self_heal: purging degraded persisted adapted probe for {} ({reason}); resetting to canonical base",
        safe_id
    );
    if base_path.is_some_and(|bp| bp == path) {
        return;
    }
    if let Err(err) = fs::remove_file(path) {
        log::warn!(
            "whisper_wake_self_heal: failed to remove degraded persisted probe for {} ({:?})",
            safe_id,
            err.kind()
        );
    }
}

struct LoadedAdaptedProbe {
    probe: WhisperPhraseProbe,
    is_adapted: bool,
    history: PersistedAdaptHistory,
}

fn load_validated_adapted_probe(
    base: &WhisperPhraseProbe,
    persist_path: Option<&Path>,
    base_path: Option<&Path>,
) -> LoadedAdaptedProbe {
    let fallback = || LoadedAdaptedProbe {
        probe: base.clone(),
        is_adapted: false,
        history: PersistedAdaptHistory::default(),
    };
    let Some(path) = persist_path.filter(|p| p.is_file()) else {
        return fallback();
    };
    if base_path.is_some_and(|bp| bp == path) {
        return fallback();
    }
    let (cand, history) = match load_qwake_with_history(path) {
        Ok(loaded) => loaded,
        Err(reason) => {
            purge_degraded_persisted_probe(&base.id, path, base_path, &reason);
            return fallback();
        }
    };
    if cand.dims != base.dims || cand.weights.len() != base.weights.len() {
        purge_degraded_persisted_probe(&base.id, path, base_path, "geometry mismatch");
        return fallback();
    }
    if let Some(fp) = history.base_fingerprint
        && fp != base_probe_fingerprint(base)
    {
        purge_degraded_persisted_probe(&base.id, path, base_path, "base probe changed");
        return fallback();
    }
    let drift_l2 = cand
        .weights
        .iter()
        .zip(base.weights.iter())
        .map(|(&a, &b)| ((a - b) as f64).powi(2))
        .sum::<f64>()
        .sqrt() as f32;
    if !drift_l2.is_finite() || drift_l2 > MAX_ADAPT_DRIFT {
        purge_degraded_persisted_probe(
            &base.id,
            path,
            base_path,
            &format!("drift={drift_l2:.3} > {MAX_ADAPT_DRIFT:.1}"),
        );
        return fallback();
    }
    if let Err(reason) = check_adapted_probe_recall_guard(base, &cand.weights, cand.bias) {
        purge_degraded_persisted_probe(&base.id, path, base_path, &reason);
        return fallback();
    }
    LoadedAdaptedProbe {
        probe: cand,
        is_adapted: true,
        history,
    }
}

/// Self-heals a slot whose active adapted probe fails the canonical recall guard (e.g. legacy
/// poisoned false-wake state): clears `fp_embs`, re-derives from canonical `base + pos_embs`
/// when positives exist (or resets cleanly to `base`), and updates/removes disk persistence.
fn self_heal_slot_if_degraded(
    slot: &mut ProbeSlotState,
    neg_bank: Option<&NegativeEmbeddingBank>,
) -> bool {
    let Err(reason) =
        check_adapted_probe_recall_guard(&slot.base, &slot.active.weights, slot.active.bias)
    else {
        return false;
    };
    let cleared_fp = slot.fp_embs.len();
    let kept_pos = slot.pos_embs.len();
    slot.fp_embs.clear();
    let rebuilt = if !slot.pos_embs.is_empty() {
        match adapt_probe_online(&slot.base, &slot.pos_embs, &[], neg_bank) {
            Ok((adapted, AdaptationOutcome::Updated { max_neg_score, threshold, .. })) => {
                let margin = max_neg_score.is_finite().then_some(threshold - max_neg_score);
                if let Some(ref p) = slot.persist_path {
                    let history = PersistedAdaptHistory {
                        pos_embs: slot.pos_embs.clone(),
                        fp_embs: Vec::new(),
                        last_max_neg_margin: margin,
                        base_fingerprint: Some(base_probe_fingerprint(&slot.base)),
                    };
                    if save_adapted_probe_atomic(p, &adapted, &history).is_ok() {
                        slot.has_persisted_adaptation = true;
                    }
                }
                slot.last_max_neg_margin = margin;
                Some(adapted)
            }
            _ => None,
        }
    } else {
        None
    };
    if let Some(adapted) = rebuilt {
        slot.active = adapted;
    } else {
        slot.active = slot.base.clone();
        slot.last_max_neg_margin = None;
        slot.has_persisted_adaptation = false;
        if let Some(ref p) = slot.persist_path {
            let _ = fs::remove_file(p);
        }
    }
    log::warn!(
        "whisper_wake_self_heal: recovered recall-degraded slot {} (reason={reason}, cleared_fp={cleared_fp}, kept_pos={kept_pos})",
        crate::redacted_wake_id(&slot.base.id)
    );
    true
}

/// Evaluates one household feedback embedding against a candidate copy of `(pos_embs, fp_embs)`
/// before committing so `RejectedSafetyGate` or solver errors atomically roll back without ever
/// wedging a bad embedding into slot state or telemetry.
#[cfg(test)]
fn apply_feedback_to_shared(
    shared: &SharedWhisperWakeState,
    phrase_id: &str,
    is_confirmed: bool,
    embedding: Vec<f32>,
) -> Option<AdaptationOutcome> {
    apply_feedback_to_shared_at_epoch(shared, phrase_id, is_confirmed, embedding, None)
}

fn apply_feedback_to_shared_at_epoch(
    shared: &SharedWhisperWakeState,
    phrase_id: &str,
    is_confirmed: bool,
    embedding: Vec<f32>,
    expected_reload_epoch: Option<u64>,
) -> Option<AdaptationOutcome> {
    if embedding.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let _adapt_guard = shared.adapt_lock.lock().unwrap_or_else(|e| e.into_inner());
    let start_reload_epoch =
        expected_reload_epoch.unwrap_or_else(|| shared.reload_epoch.load(Ordering::Acquire));
    if shared.reload_epoch.load(Ordering::Acquire) != start_reload_epoch {
        return None;
    }
    let neg_bank = shared
        .neg_bank_path
        .as_deref()
        .and_then(|p| NegativeEmbeddingBank::load(p).ok());
    if shared.reload_epoch.load(Ordering::Acquire) != start_reload_epoch {
        return None;
    }

    // Self-heal first if the slot somehow holds a recall-degraded probe before applying feedback.
    let needs_self_heal = {
        let guard = shared.slots.read().unwrap_or_else(|e| e.into_inner());
        guard.iter().find(|s| s.base.id == phrase_id).is_some_and(|s| {
            check_adapted_probe_recall_guard(&s.base, &s.active.weights, s.active.bias).is_err()
        })
    };
    if needs_self_heal {
        let _persist_guard = shared.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        if shared.reload_epoch.load(Ordering::Acquire) != start_reload_epoch {
            return None;
        }
        let mut guard = shared.slots.write().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.iter_mut().find(|s| s.base.id == phrase_id)
            && base_path_matches_base(slot.base_path.as_deref(), &slot.base)
            && self_heal_slot_if_degraded(slot, neg_bank.as_ref())
        {
            let rev = shared.adapt_revision.fetch_add(1, Ordering::AcqRel) + 1;
            slot.adapt_rev = rev;
            sync_adapt_telemetry(shared, &guard);
        }
    }

    let snapshot = {
        let guard = shared.slots.read().unwrap_or_else(|e| e.into_inner());
        let slot = guard.iter().find(|s| s.base.id == phrase_id)?;
        if embedding.len() != slot.base.dims {
            return None;
        }
        let mut cand_pos = slot.pos_embs.clone();
        let mut cand_fp = slot.fp_embs.clone();
        if is_confirmed {
            if cand_pos.len() >= MAX_ADAPT_POSITIVES {
                cand_pos.remove(0);
            }
            cand_pos.push(embedding);
        } else {
            if cand_fp.len() >= MAX_ADAPT_FALSE_WAKES {
                cand_fp.remove(0);
            }
            cand_fp.push(embedding);
        }
        (
            slot.base.clone(),
            cand_pos,
            cand_fp,
            slot.base_path.clone(),
            slot.persist_path.clone(),
            slot.has_persisted_adaptation,
        )
    };
    let (base, cand_pos, cand_fp, base_path, persist_path, had_persisted_adaptation) = snapshot;
    match adapt_probe_online(&base, &cand_pos, &cand_fp, neg_bank.as_ref()) {
        Ok((mut adapted, AdaptationOutcome::Updated { drift_l2, max_neg_score, threshold })) => {
            let pos_len = cand_pos.len();
            let fp_len = cand_fp.len();
            let margin = max_neg_score.is_finite().then_some(threshold - max_neg_score);
            {
                let _persist_guard =
                    shared.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
                if shared.reload_epoch.load(Ordering::Acquire) != start_reload_epoch {
                    return None;
                }
                if !base_path_matches_base(base_path.as_deref(), &base) {
                    return None;
                }
                if had_persisted_adaptation
                    && persist_path.as_ref().is_some_and(|p| !p.exists())
                {
                    return None;
                }
                {
                    let guard = shared.slots.read().unwrap_or_else(|e| e.into_inner());
                    let Some(slot) = guard.iter().find(|s| {
                        s.base.id == phrase_id
                            && s.base.weights == base.weights
                            && s.base.bias == base.bias
                            && s.persist_path == persist_path
                    }) else {
                        return None;
                    };
                    adapted.phrase = slot.base.phrase.clone();
                    adapted.language_hint = slot.base.language_hint.clone();
                }
                let mut persisted_ok = false;
                if let Some(ref p) = persist_path {
                    let history = PersistedAdaptHistory {
                        pos_embs: cand_pos.clone(),
                        fp_embs: cand_fp.clone(),
                        last_max_neg_margin: margin,
                        base_fingerprint: Some(base_probe_fingerprint(&base)),
                    };
                    if save_adapted_probe_atomic(p, &adapted, &history).is_err() {
                        log::warn!(
                            "whisper_wake persist adapted probe failed for {} (io_error)",
                            crate::redacted_wake_id(phrase_id)
                        );
                    } else {
                        // Re-verify canonical base on disk after write so an out-of-band delete or
                        // re-enrollment racing the rename cannot leave a stale adapted file behind.
                        if !base_path_matches_base(base_path.as_deref(), &base) {
                            let _ = fs::remove_file(p);
                            return None;
                        }
                        persisted_ok = true;
                    }
                }
                let mut guard = shared.slots.write().unwrap_or_else(|e| e.into_inner());
                if let Some(slot) = guard.iter_mut().find(|s| {
                    s.base.id == phrase_id
                        && s.base.weights == base.weights
                        && s.base.bias == base.bias
                        && s.persist_path == persist_path
                }) {
                    let rev = shared.adapt_revision.fetch_add(1, Ordering::AcqRel) + 1;
                    slot.active = adapted;
                    slot.pos_embs = cand_pos;
                    slot.fp_embs = cand_fp;
                    slot.has_persisted_adaptation |= persisted_ok;
                    slot.last_max_neg_margin = margin;
                    slot.adapt_rev = rev;
                }
                sync_adapt_telemetry(shared, &guard);
            }
            log::info!(
                "whisper_wake adapted {} (confirmed={}, pos={}, fp={}, drift={:.3}, max_neg={:.3} < thr={:.3})",
                crate::redacted_wake_id(phrase_id),
                is_confirmed,
                pos_len,
                fp_len,
                drift_l2,
                max_neg_score,
                threshold
            );
            Some(AdaptationOutcome::Updated {
                drift_l2,
                max_neg_score,
                threshold,
            })
        }
        Ok((_, AdaptationOutcome::RejectedSafetyGate(reason))) => {
            log::info!(
                "whisper_wake skipped adaptation for {} (candidate rolled back, confirmed={}): {reason}",
                crate::redacted_wake_id(phrase_id),
                is_confirmed
            );
            Some(AdaptationOutcome::RejectedSafetyGate(reason))
        }
        Err(_) => {
            log::warn!(
                "whisper_wake online adaptation error for {} (candidate rolled back)",
                crate::redacted_wake_id(phrase_id)
            );
            None
        }
    }
}

fn build_probe_slot_from_spec(
    spec: &WakeSlotSpec,
    log_slot: bool,
) -> Result<ProbeSlotState, Error> {
    let probe_path = spec.meta.cluster_paths.first().ok_or_else(|| {
        Error::Model(
            spec.meta.path.clone(),
            format!(
                "whisper_wake slot {} missing .qwake probe path",
                spec.meta.id
            ),
        )
    })?;
    let persist_path = spec.meta.cluster_paths.get(1).cloned();
    let mut base =
        WhisperPhraseProbe::load(probe_path).map_err(|e| Error::Model(probe_path.clone(), e))?;
    if !spec.meta.id.trim().is_empty() {
        base.id = spec.meta.id.clone();
    }
    if !spec.meta.phrase.trim().is_empty() {
        base.phrase = spec.meta.phrase.clone();
    }
    if spec.meta.language_hint.is_some() {
        base.language_hint = spec.meta.language_hint.clone();
    }
    let loaded =
        load_validated_adapted_probe(&base, persist_path.as_deref(), Some(probe_path.as_path()));
    if log_slot {
        let safe_id = crate::redacted_wake_id(&base.id);
        log::info!(
            event = "whisper_wake_slot_loaded",
            id = safe_id,
            adapted = loaded.is_adapted,
            adapt_pos = loaded.history.pos_embs.len() as u64,
            adapt_fp = loaded.history.fp_embs.len() as u64;
            "wake slot {} (whisper_wake 12MB MIT): dims={} thr={:.2} media_delta=+{:.2} adapted={} adapt_pos={} adapt_fp={} lang={:?}",
            safe_id,
            base.dims,
            loaded.probe.threshold,
            loaded.probe.effective_media_delta(),
            loaded.is_adapted,
            loaded.history.pos_embs.len(),
            loaded.history.fp_embs.len(),
            base.language_hint
        );
    }
    Ok(ProbeSlotState {
        base,
        active: loaded.probe,
        pos_embs: loaded.history.pos_embs,
        fp_embs: loaded.history.fp_embs,
        base_path: Some(probe_path.clone()),
        persist_path,
        has_persisted_adaptation: loaded.is_adapted,
        last_max_neg_margin: loaded.history.last_max_neg_margin,
        adapt_rev: 0,
    })
}

fn reload_slots_into_shared(shared: &SharedWhisperWakeState, slots: &[WakeSlotSpec]) -> bool {
    let start_rev = shared.adapt_revision.load(Ordering::Acquire);
    let mut next = Vec::with_capacity(slots.len());
    for spec in slots {
        let Ok(slot) = build_probe_slot_from_spec(spec, false) else {
            return false;
        };
        next.push(slot);
    }
    let _persist_guard = shared.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut guard = shared.slots.write().unwrap_or_else(|e| e.into_inner());
    shared.reload_epoch.fetch_add(1, Ordering::AcqRel);
    // Preserve any feedback or self-heal updates published for unchanged slots while reload was
    // reading from disk, and clean up any stale adapted file only when its canonical base was
    // deleted or replaced on disk (never when a wake word is merely toggled off / switched).
    if shared.adapt_revision.load(Ordering::Acquire) != start_rev {
        for slot in &mut next {
            if let Some(cur) = guard.iter().find(|cur| {
                cur.adapt_rev > start_rev
                    && cur.base.id == slot.base.id
                    && cur.base.weights == slot.base.weights
                    && cur.base.bias == slot.base.bias
                    && cur.persist_path == slot.persist_path
            }) {
                let mut merged_active = cur.active.clone();
                merged_active.phrase = slot.base.phrase.clone();
                merged_active.language_hint = slot.base.language_hint.clone();
                slot.active = merged_active;
                slot.pos_embs = cur.pos_embs.clone();
                slot.fp_embs = cur.fp_embs.clone();
                slot.has_persisted_adaptation = cur.has_persisted_adaptation;
                slot.last_max_neg_margin = cur.last_max_neg_margin;
                slot.adapt_rev = cur.adapt_rev;
            }
        }
    }
    for cur in guard.iter() {
        let Some(ref p) = cur.persist_path else {
            continue;
        };
        let replaced_by_new_base = next.iter().any(|s| {
            s.persist_path.as_deref() == Some(p.as_path())
                && (s.base.weights != cur.base.weights || s.base.bias != cur.base.bias)
        });
        let base_deleted_or_changed = !base_path_matches_base(cur.base_path.as_deref(), &cur.base);
        if replaced_by_new_base || base_deleted_or_changed {
            let _ = fs::remove_file(p);
            if replaced_by_new_base {
                for slot in &mut next {
                    if slot.persist_path.as_deref() == Some(p.as_path())
                        && (slot.base.weights != cur.base.weights
                            || slot.base.bias != cur.base.bias)
                    {
                        slot.active = slot.base.clone();
                        slot.pos_embs.clear();
                        slot.fp_embs.clear();
                        slot.has_persisted_adaptation = false;
                        slot.last_max_neg_margin = None;
                    }
                }
            }
        }
    }
    *guard = next;
    sync_adapt_telemetry(shared, &guard);
    true
}

/// Streaming VAD-gated multi-phrase `WhisperWake` detector group (`WakeEngineKind::WhisperWake`).
pub struct WhisperWakeGroup {
    encoder_path: PathBuf,
    shared: Arc<SharedWhisperWakeState>,
    work_tx: Option<SyncSender<WorkerJob>>,
    result_rx: Receiver<WorkerResult>,
    worker: Option<JoinHandle<()>>,
    ring: Vec<i16>,
    ring_pos: usize,
    ring_filled: usize,
    speech_hint_seen: bool,
    speech_active: bool,
    dispatch_gate: WhisperSpeechDispatchGate,
    sensitivity: WakeSensitivityLevel,
    media_playing: bool,
    low_media_bleed: bool,
    cmd_mask: ReflexCommandMask,
    cmd_epoch: u64,
    cmd_armed_at_samples: u64,
    last_hit_samples: Option<u64>,
    prev_hit_samples: Option<u64>,
    last_cmd_hit_samples: [Option<u64>; 4],
    prev_cmd_hit_samples: [Option<u64>; 4],
    pending_cmd: Option<(ReflexCommandDetection, u64)>,
    pending_turn_req: Option<PendingTurnProbe>,
    pending_turn_verdict: Option<(u64, TurnProbeVerdict)>,
    last_ring_at_samples: u64,
    stats: Stats,
}

impl WhisperWakeGroup {
    /// Builds a `WhisperWakeGroup` from [`WakeSlotSpec`] slots whose `meta.path` points at
    /// `tiny-encoder.int8.onnx` and `meta.cluster_paths[0]` points at the compiled `.qwake` probe
    /// (with optional `cluster_paths[1]` = adapted probe persistence path).
    pub fn new(slots: &[WakeSlotSpec]) -> Result<Self, Error> {
        let first = slots.first().ok_or_else(|| {
            Error::Model(PathBuf::from("whisper_wake"), "no whisper_wake slots".into())
        })?;
        let encoder_path = first.meta.path.clone();
        let sensitivity = first.sensitivity;

        let neg_bank_path = encoder_path
            .parent()
            .map(|p| p.join("neg_bank.qnb1"))
            .filter(|p| p.is_file());
        let (turn_probe, cmd_bank) = load_optional_pack_probes(
            &encoder_path,
            WHISPER_EMBED_DIMS,
            WHISPER_PYRAMID_BINS,
            WHISPER_WIN_MEL_FRAMES,
        );

        let mut loaded_slots = Vec::with_capacity(slots.len());
        for spec in slots {
            loaded_slots.push(build_probe_slot_from_spec(spec, true)?);
        }
        Self::from_loaded_slots(
            encoder_path,
            loaded_slots,
            neg_bank_path,
            sensitivity,
            turn_probe,
            cmd_bank,
        )
    }

    /// Builds a live-testing `WhisperWakeGroup` directly from in-memory [`WhisperPhraseProbe`]s
    /// (used by Step 3 of on-device wake-word enrollment before saving `.qwake` to disk).
    pub fn from_in_memory(
        encoder_path: PathBuf,
        probes: Vec<WhisperPhraseProbe>,
        neg_bank_path: Option<PathBuf>,
        sensitivity: WakeSensitivityLevel,
    ) -> Result<Self, Error> {
        Self::from_in_memory_with_probes(
            encoder_path,
            probes,
            neg_bank_path,
            sensitivity,
            None,
            None,
        )
    }

    /// Builds a `WhisperWakeGroup` from in-memory probes with explicit `.qturn` / `.qcmd` heads.
    pub fn from_in_memory_with_probes(
        encoder_path: PathBuf,
        probes: Vec<WhisperPhraseProbe>,
        neg_bank_path: Option<PathBuf>,
        sensitivity: WakeSensitivityLevel,
        turn_probe: Option<WhisperTurnProbe>,
        cmd_bank: Option<WhisperCommandBank>,
    ) -> Result<Self, Error> {
        let loaded_slots: Vec<ProbeSlotState> = probes
            .into_iter()
            .map(|probe| ProbeSlotState {
                active: probe.clone(),
                base: probe,
                pos_embs: Vec::new(),
                fp_embs: Vec::new(),
                base_path: None,
                persist_path: None,
                has_persisted_adaptation: false,
                last_max_neg_margin: None,
                adapt_rev: 0,
            })
            .collect();
        Self::from_loaded_slots(
            encoder_path,
            loaded_slots,
            neg_bank_path,
            sensitivity,
            turn_probe.map(Arc::new),
            cmd_bank.map(Arc::new),
        )
    }

    fn from_loaded_slots(
        encoder_path: PathBuf,
        loaded_slots: Vec<ProbeSlotState>,
        neg_bank_path: Option<PathBuf>,
        sensitivity: WakeSensitivityLevel,
        turn_probe: Option<Arc<WhisperTurnProbe>>,
        cmd_bank: Option<Arc<WhisperCommandBank>>,
    ) -> Result<Self, Error> {
        if loaded_slots.is_empty() {
            return Err(Error::Model(
                encoder_path,
                "no valid whisper_wake probes loaded".into(),
            ));
        }

        let threads = std::env::var("QUACK_WHISPER_WAKE_THREADS")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(DEFAULT_ORT_THREADS)
            .clamp(1, 8);

        let turn_probe = turn_probe.filter(|p| {
            p.matches_geometry(
                WHISPER_EMBED_DIMS,
                WHISPER_PYRAMID_BINS,
                WHISPER_WIN_MEL_FRAMES,
            )
        });
        let cmd_bank = cmd_bank.filter(|b| {
            b.matches_geometry(
                WHISPER_EMBED_DIMS,
                WHISPER_PYRAMID_BINS,
                WHISPER_WIN_MEL_FRAMES,
            )
        });
        let shared = Arc::new(SharedWhisperWakeState::with_probes(
            loaded_slots,
            neg_bank_path,
            turn_probe,
            cmd_bank,
        ));
        let worker_shared = Arc::clone(&shared);
        let worker_enc_path = encoder_path.clone();
        let (work_tx, work_rx) = mpsc::sync_channel::<WorkerJob>(1);
        let (result_tx, result_rx) = mpsc::channel::<WorkerResult>();
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), String>>(1);

        // Open `OrtSession` inside the named `"wake-whisper"` thread so all ONNX Runtime
        // intra-op pool threads inherit `comm="wake-whisper"` on Linux and are cleanly metered
        // by `PoolCpuMeter` without misattributing unrelated app threads.
        let worker = std::thread::Builder::new()
            .name("wake-whisper".into())
            .spawn(move || {
                if let Ok(mut meter) = worker_shared.pool_cpu.lock() {
                    meter.bind_worker_thread();
                }
                let mut session = match OrtSession::open(&worker_enc_path, None, threads) {
                    Ok(s) => {
                        let _ = init_tx.send(Ok(()));
                        s
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };
                // Baseline any one-time session-creation CPU before eval metering starts.
                if let Ok(mut meter) = worker_shared.pool_cpu.lock() {
                    let _ = meter.sample_from_worker();
                }
                let mel_ext = WhisperMelExtractor::new();
                let mut hidden_buf: Vec<f32> = Vec::with_capacity(128 * WHISPER_HIDDEN_DIMS);

                while let Ok(job) = work_rx.recv() {
                    if job.generation != worker_shared.generation.load(Ordering::Acquire) {
                        worker_shared.in_flight.store(false, Ordering::Release);
                        continue;
                    }
                    let t0 = Instant::now();
                    let mut best_det: Option<(WakeDetection, Vec<f32>)> = None;
                    let mut cmd_det: Option<(ReflexCommandDetection, u64)> = None;
                    let mut turn_verdict: Option<(u64, TurnProbeVerdict)> = None;
                    let mut best_margin = f32::NEG_INFINITY;

                    let padded_turn;
                    let pcm_slice: &[i16] = match job.kind {
                        WorkerJobKind::TurnProbe { .. } if job.pcm.len() < MIN_DISPATCH_SAMPLES => {
                            padded_turn = [
                                vec![0i16; MIN_DISPATCH_SAMPLES - job.pcm.len()],
                                job.pcm.clone(),
                            ]
                            .concat();
                            padded_turn.as_slice()
                        }
                        _ => job.pcm.as_slice(),
                    };

                    let (t_even, mel) = mel_ext.extract_pcm(pcm_slice);
                    if t_even >= 6
                        && job.generation == worker_shared.generation.load(Ordering::Acquire)
                    {
                        match session.run_whisper_enc(&mel, t_even, &mut hidden_buf) {
                            Ok((te, dims))
                                if job.generation
                                    == worker_shared.generation.load(Ordering::Acquire) =>
                            {
                                let windows = extract_pyramid_windows(
                                    &hidden_buf[..te * dims],
                                    te,
                                    dims,
                                    WHISPER_WIN_ENC_FRAMES,
                                    WHISPER_HOP_ENC_FRAMES,
                                    WHISPER_PYRAMID_BINS,
                                );
                                match job.kind {
                                    WorkerJobKind::WakeAndCmd {
                                        sensitivity,
                                        media_playing,
                                        low_media_bleed,
                                        cmd_mask,
                                        cmd_epoch,
                                        cmd_armed_at_samples,
                                    } => {
                                        let window_start_samples =
                                            job.at_samples.saturating_sub(job.pcm.len() as u64);
                                        let slots = worker_shared
                                            .slots
                                            .read()
                                            .unwrap_or_else(|e| e.into_inner());
                                        for slot in slots.iter() {
                                            let p = &slot.active;
                                            let thr = p.effective_threshold_with_bleed(
                                                sensitivity,
                                                media_playing,
                                                low_media_bleed,
                                            );
                                            let mut best_score = f32::NEG_INFINITY;
                                            let mut best_end_enc = 0usize;
                                            let mut best_emb: Option<&[f32]> = None;
                                            for &(_, end_enc, ref emb) in &windows {
                                                let sc = p.score_embedding(emb);
                                                if sc > best_score {
                                                    best_score = sc;
                                                    best_end_enc = end_enc;
                                                    best_emb = Some(emb.as_slice());
                                                }
                                            }
                                            if best_score.is_finite() {
                                                best_margin = best_margin.max(best_score - thr);
                                            }
                                            if best_score >= thr {
                                                // 1 Whisper encoder frame = 20 ms = 320 samples @ 16 kHz.
                                                let offset_samples = ((best_end_enc as u64) * 320)
                                                    .min(job.pcm.len() as u64);
                                                let match_at_samples =
                                                    window_start_samples + offset_samples;
                                                let cand = WakeDetection {
                                                    id: p.id.clone(),
                                                    phrase: p.phrase.clone(),
                                                    engine: WakeEngineKind::WhisperWake,
                                                    language_hint: p.language_hint.clone(),
                                                    score: best_score,
                                                    threshold: thr,
                                                    at_samples: match_at_samples,
                                                    at: Duration::from_secs_f64(
                                                        match_at_samples as f64
                                                            / SAMPLE_RATE as f64,
                                                    ),
                                                };
                                                if best_det
                                                    .as_ref()
                                                    .is_none_or(|(cur, _)| {
                                                        cand.margin() > cur.margin()
                                                    })
                                                    && let Some(emb) = best_emb
                                                {
                                                    best_det = Some((cand, emb.to_vec()));
                                                }
                                            } else if best_score >= thr - NEAR_MISS_LOG_MARGIN {
                                                let now = Instant::now();
                                                let mut should_log = false;
                                                if let Ok(mut guard) =
                                                    worker_shared.near_miss_log_at.lock()
                                                {
                                                    let prev = guard.get(&p.id).copied();
                                                    if prev.is_none_or(|t| {
                                                        now.duration_since(t)
                                                            >= NEAR_MISS_LOG_COOLDOWN
                                                    }) {
                                                        guard.insert(p.id.clone(), now);
                                                        should_log = true;
                                                    }
                                                }
                                                if should_log {
                                                    log_whisper_wake_near_miss(
                                                        &p.id,
                                                        best_score,
                                                        thr,
                                                        media_playing,
                                                    );
                                                }
                                            }
                                        }
                                        if !cmd_mask.is_empty()
                                            && let Some(bank) = worker_shared.cmd_bank.as_deref()
                                        {
                                            cmd_det = bank
                                                .score_windows_since(
                                                    &windows,
                                                    window_start_samples,
                                                    job.pcm.len(),
                                                    cmd_armed_at_samples,
                                                    cmd_mask,
                                                    sensitivity,
                                                    media_playing,
                                                    low_media_bleed,
                                                )
                                                .map(|det| (det, cmd_epoch));
                                        }
                                    }
                                    WorkerJobKind::TurnProbe { seq } => {
                                        if let Some(probe) = worker_shared.turn_probe.as_deref()
                                            && let Some((_, _, emb)) = windows.last()
                                            && let Some(verdict) =
                                                probe.score_embedding(emb, job.at_samples)
                                        {
                                            turn_verdict = Some((seq, verdict));
                                        }
                                    }
                                }
                            }
                            Ok(_) => {}
                            Err(e) => {
                                log::warn!("whisper_wake inference error: {e}");
                            }
                        }
                    }

                    let (worker_cpu_s, pool_cpu_s) = worker_shared
                        .pool_cpu
                        .lock()
                        .map(|mut meter| meter.sample_from_worker())
                        .unwrap_or((0.0, 0.0));
                    let eval_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    worker_shared.in_flight.store(false, Ordering::Release);
                    if result_tx
                        .send(WorkerResult {
                            generation: job.generation,
                            detection: best_det,
                            cmd_detection: cmd_det,
                            turn_verdict,
                            best_margin,
                            at_samples: job.at_samples,
                            worker_cpu_s,
                            pool_cpu_s,
                            eval_ms,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .map_err(Error::Io)?;

        match init_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let _ = worker.join();
                return Err(Error::Model(encoder_path, e));
            }
            Err(_) => {
                let _ = worker.join();
                return Err(Error::Model(
                    encoder_path,
                    "wake-whisper worker exited during ORT initialization".into(),
                ));
            }
        }

        Ok(Self {
            encoder_path,
            shared,
            work_tx: Some(work_tx),
            result_rx,
            worker: Some(worker),
            ring: vec![0i16; WHISPER_WAKE_WINDOW_SAMPLES],
            ring_pos: 0,
            ring_filled: 0,
            speech_hint_seen: false,
            speech_active: false,
            dispatch_gate: WhisperSpeechDispatchGate::default(),
            sensitivity,
            media_playing: false,
            low_media_bleed: false,
            cmd_mask: ReflexCommandMask::NONE,
            cmd_epoch: 0,
            cmd_armed_at_samples: 0,
            last_hit_samples: None,
            prev_hit_samples: None,
            last_cmd_hit_samples: [None; 4],
            prev_cmd_hit_samples: [None; 4],
            pending_cmd: None,
            pending_turn_req: None,
            pending_turn_verdict: None,
            last_ring_at_samples: 0,
            stats: Stats::default(),
        })
    }

    fn try_dispatch_turn_probe(&mut self, seq: u64) -> bool {
        if self.shared.turn_probe.is_none()
            || self.ring_filled < MIN_TAIL_SPEECH_SAMPLES
            || self.shared.in_flight.load(Ordering::Acquire)
        {
            return false;
        }
        let Some(tx) = &self.work_tx else {
            return false;
        };
        let generation = self.shared.generation.load(Ordering::Acquire);
        let job = WorkerJob {
            pcm: self.snapshot_ring(),
            at_samples: self.last_ring_at_samples,
            generation,
            kind: WorkerJobKind::TurnProbe { seq },
        };
        self.shared.in_flight.store(true, Ordering::Release);
        if tx.try_send(job).is_err() {
            self.shared.in_flight.store(false, Ordering::Release);
            false
        } else {
            true
        }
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

    fn maybe_dispatch(&mut self, at_samples: u64) -> bool {
        if self.ring_filled < MIN_DISPATCH_SAMPLES || self.shared.in_flight.load(Ordering::Acquire)
        {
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
            kind: WorkerJobKind::WakeAndCmd {
                sensitivity: self.sensitivity,
                media_playing: self.media_playing,
                low_media_bleed: self.low_media_bleed,
                cmd_mask: self.cmd_mask,
                cmd_epoch: self.cmd_epoch,
                cmd_armed_at_samples: self.cmd_armed_at_samples,
            },
        };
        self.shared.in_flight.store(true, Ordering::Release);
        if tx.try_send(job).is_err() {
            self.shared.in_flight.store(false, Ordering::Release);
            false
        } else {
            true
        }
    }
}

impl Drop for WhisperWakeGroup {
    fn drop(&mut self) {
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
        self.shared.reload_epoch.fetch_add(1, Ordering::AcqRel);
        self.work_tx.take();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl WakeDetectorGroup for WhisperWakeGroup {
    fn kind(&self) -> WakeEngineKind {
        WakeEngineKind::WhisperWake
    }

    fn prefers_pre_agc(&self) -> bool {
        true
    }

    fn try_update_phrases(&mut self, slots: &[WakeSlotSpec]) -> bool {
        if slots.is_empty()
            || slots
                .iter()
                .any(|s| s.meta.engine != WakeEngineKind::WhisperWake || s.meta.path != self.encoder_path)
        {
            return false;
        }
        if !reload_slots_into_shared(&self.shared, slots) {
            return false;
        }
        if let Some(first) = slots.first() {
            self.sensitivity = first.sensitivity;
        }
        self.dispatch_gate.reset_hop();
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
        while self.result_rx.try_recv().is_ok() {}
        true
    }

    fn record_feedback(&mut self, feedback: WakeFeedback) {
        let (phrase_id, is_confirmed) = match feedback {
            WakeFeedback::Confirmed { phrase_id } => (phrase_id, true),
            WakeFeedback::RejectedFalseWake { phrase_id } => (phrase_id, false),
        };
        let cur_reload_epoch = self.shared.reload_epoch.load(Ordering::Acquire);
        let pending = self
            .shared
            .last_trigger
            .lock()
            .ok()
            .and_then(|mut g| g.take())
            .filter(|t| {
                t.phrase_id == phrase_id
                    && t.reload_epoch == cur_reload_epoch
                    && t.captured_at.elapsed() <= FEEDBACK_MAX_AGE
            });
        let Some(trigger) = pending else {
            return;
        };

        // Run the 40 ms MAP solve off the 20 ms real-time wake thread!
        let shared = Arc::clone(&self.shared);
        let _ = std::thread::Builder::new()
            .name("wake-adapt".into())
            .spawn(move || {
                let _ = apply_feedback_to_shared_at_epoch(
                    &shared,
                    &phrase_id,
                    is_confirmed,
                    trigger.embedding,
                    Some(trigger.reload_epoch),
                );
            });
    }

    fn feed(&mut self, samples: &[i16], at_samples_start: u64) -> Result<Option<WakeDetection>, Error> {
        self.push_ring(samples);
        self.stats.samples += samples.len() as u64;
        let at_end = at_samples_start + samples.len() as u64;
        self.last_ring_at_samples = at_end;
        let cur_gen = self.shared.generation.load(Ordering::Acquire);

        let mut winner: Option<WakeDetection> = None;
        while let Ok(res) = self.result_rx.try_recv() {
            self.stats.invocations += 1;
            self.stats.cpu_s += res.worker_cpu_s + res.pool_cpu_s;
            if res.generation != cur_gen {
                continue;
            }
            if let Some((seq, verdict)) = res.turn_verdict {
                log::debug!(
                    event = "whisper_qturn_verdict",
                    seq = seq,
                    label = verdict.label.as_str(),
                    p_incomplete = verdict.p_incomplete as f64,
                    p_complete = verdict.p_complete as f64,
                    should_hold = verdict.should_hold,
                    eval_ms = res.eval_ms;
                    "whisper_qturn seq={seq}: {} (p_inc={:.2} p_comp={:.2} hold={} eval={:.0}ms)",
                    verdict.label.as_str(),
                    verdict.p_incomplete,
                    verdict.p_complete,
                    verdict.should_hold,
                    res.eval_ms
                );
                self.pending_turn_verdict = Some((seq, verdict));
                continue;
            }
            self.dispatch_gate
                .on_eval_result(res.at_samples, res.best_margin);
            if let Some((cmd, epoch)) = res.cmd_detection
                && epoch == self.cmd_epoch
                && self.cmd_mask.contains_kind(cmd.kind)
                && cmd.at_samples >= self.cmd_armed_at_samples
            {
                let cidx = cmd.kind.index();
                let inside_ref = self.last_cmd_hit_samples[cidx].is_some_and(|last| {
                    cmd.at_samples.saturating_sub(last) < WHISPER_QCMD_REFRACTORY_SAMPLES
                });
                if !inside_ref {
                    self.prev_cmd_hit_samples[cidx] = self.last_cmd_hit_samples[cidx];
                    self.last_cmd_hit_samples[cidx] = Some(cmd.at_samples);
                    let safe_id = redacted_qcmd_id(&cmd.id);
                    log::info!(
                        event = "whisper_qcmd_detected",
                        id = safe_id,
                        command = cmd.kind.as_str(),
                        score = cmd.score as f64,
                        threshold = cmd.threshold as f64,
                        eval_ms = res.eval_ms;
                        "whisper_qcmd {} ({}): score={:.3} thr={:.3} eval={:.0}ms",
                        safe_id,
                        cmd.kind.as_str(),
                        cmd.score,
                        cmd.threshold,
                        res.eval_ms
                    );
                    if self
                        .pending_cmd
                        .as_ref()
                        .is_none_or(|(cur, _)| cmd.margin() > cur.margin())
                    {
                        self.pending_cmd = Some((cmd, epoch));
                    }
                }
            }
            if let Some((det, emb)) = res.detection {
                let inside_ref = self.last_hit_samples.is_some_and(|last| {
                    det.at_samples.saturating_sub(last) < WHISPER_REFRACTORY_SAMPLES
                });
                if !inside_ref {
                    self.prev_hit_samples = self.last_hit_samples;
                    self.last_hit_samples = Some(det.at_samples);
                    self.stats.detections += 1;
                    if let Ok(mut guard) = self.shared.last_trigger.lock() {
                        *guard = Some(PendingTrigger {
                            phrase_id: det.id.clone(),
                            embedding: emb,
                            captured_at: Instant::now(),
                            reload_epoch: self.shared.reload_epoch.load(Ordering::Acquire),
                        });
                    }
                    let total_cpu_ms = (res.worker_cpu_s + res.pool_cpu_s) * 1000.0;
                    let safe_id = crate::redacted_wake_id(&det.id);
                    log::info!(
                        event = "whisper_wake_detected",
                        id = safe_id,
                        score = det.score as f64,
                        threshold = det.threshold as f64,
                        eval_ms = res.eval_ms,
                        worker_cpu_ms = res.worker_cpu_s * 1000.0,
                        pool_cpu_ms = res.pool_cpu_s * 1000.0,
                        eval_total_cpu_ms = total_cpu_ms;
                        "wake word {} (whisper_wake 12MB): score={:.3} thr={:.3} eval={:.0}ms total_cpu={:.1}ms",
                        safe_id,
                        det.score,
                        det.threshold,
                        res.eval_ms,
                        total_cpu_ms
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

        if let Some(pending) = self.pending_turn_req {
            if at_end > pending.deadline_samples {
                self.pending_turn_req = None;
            } else if self.try_dispatch_turn_probe(pending.seq) {
                self.pending_turn_req = None;
            }
        }

        let need_rms = !self.speech_hint_seen || (self.media_playing && self.speech_active);
        let (frame_rms, frame_rms_dbfs) = if need_rms && !samples.is_empty() {
            let sq: f64 = samples
                .iter()
                .map(|&s| {
                    let f = s as f64 / 32768.0;
                    f * f
                })
                .sum();
            let rms = (sq / samples.len() as f64).sqrt() as f32;
            let dbfs = if rms > 0.0 {
                20.0 * rms.log10()
            } else {
                f32::NEG_INFINITY
            };
            (rms, dbfs)
        } else {
            (0.0, f32::NEG_INFINITY)
        };
        let active = if self.speech_hint_seen {
            self.speech_active
        } else {
            frame_rms >= FALLBACK_ACTIVE_RMS
        };

        let req = self.dispatch_gate.plan_step(
            active,
            samples.len(),
            at_end,
            self.media_playing,
            frame_rms_dbfs,
        );
        let dispatched = if req != DispatchRequest::None {
            self.maybe_dispatch(at_end)
        } else {
            false
        };
        self.dispatch_gate
            .complete_step(req, dispatched, self.media_playing);

        Ok(winner)
    }

    fn set_sensitivity(&mut self, sensitivity: WakeSensitivityLevel) {
        if self.sensitivity != sensitivity {
            self.sensitivity = sensitivity;
            self.dispatch_gate.reset_hop();
            self.shared.generation.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn set_media_playing(&mut self, playing: bool) {
        if self.media_playing != playing {
            self.media_playing = playing;
            if !playing {
                self.low_media_bleed = false;
            }
            self.shared.generation.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn set_media_bleed_dbfs(&mut self, bleed_dbfs: f32) {
        let next = if !bleed_dbfs.is_finite() {
            false
        } else if self.low_media_bleed {
            bleed_dbfs <= WHISPER_WAKE_LOW_BLEED_EXIT_DBFS
        } else {
            bleed_dbfs < WHISPER_WAKE_LOW_BLEED_DBFS
        };
        self.low_media_bleed = next;
    }

    fn set_speech_active(&mut self, active: bool) {
        self.speech_hint_seen = true;
        self.speech_active = active;
    }

    fn has_cmd_bank(&self) -> bool {
        self.shared.cmd_bank.is_some()
    }

    fn has_cmd_kind(&self, kind: ReflexCommandKind) -> bool {
        self.shared
            .cmd_bank
            .as_deref()
            .is_some_and(|bank| bank.has_kind(kind))
    }

    fn set_reflex_context(&mut self, mask: ReflexCommandMask, epoch: u64) {
        if self.cmd_mask != mask || self.cmd_epoch != epoch {
            self.cmd_mask = mask;
            self.cmd_epoch = epoch;
            self.cmd_armed_at_samples = self.last_ring_at_samples;
            self.pending_cmd = None;
        }
    }

    fn take_reflex_command(&mut self) -> Option<(ReflexCommandDetection, u64)> {
        self.pending_cmd.take()
    }

    fn cancel_last_reflex_refractory(&mut self, kind: ReflexCommandKind) {
        let idx = kind.index();
        self.last_cmd_hit_samples[idx] = self.prev_cmd_hit_samples[idx];
    }

    fn has_turn_probe(&self) -> bool {
        self.shared.turn_probe.is_some()
    }

    fn request_turn_probe(&mut self, seq: u64) -> bool {
        if self.shared.turn_probe.is_none() || self.work_tx.is_none() {
            return false;
        }
        if self.try_dispatch_turn_probe(seq) {
            self.pending_turn_req = None;
            true
        } else {
            self.pending_turn_req = Some(PendingTurnProbe {
                seq,
                deadline_samples: self
                    .last_ring_at_samples
                    .saturating_add(QTURN_PENDING_MAX_SAMPLES),
            });
            true
        }
    }

    fn cancel_turn_probe(&mut self) {
        self.pending_turn_req = None;
    }

    fn take_turn_probe_verdict(&mut self) -> Option<(u64, TurnProbeVerdict)> {
        self.pending_turn_verdict.take()
    }

    fn reset(&mut self) {
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
        self.ring.fill(0);
        self.ring_pos = 0;
        self.ring_filled = 0;
        self.dispatch_gate.reset();
        self.last_hit_samples = None;
        self.prev_hit_samples = None;
        self.last_cmd_hit_samples = [None; 4];
        self.prev_cmd_hit_samples = [None; 4];
        self.cmd_armed_at_samples = self.last_ring_at_samples;
        self.pending_cmd = None;
        self.pending_turn_req = None;
        self.pending_turn_verdict = None;
        while self.result_rx.try_recv().is_ok() {}
    }

    fn soft_reset(&mut self) {
        self.reset();
    }

    fn cancel_last_refractory(&mut self) {
        self.last_hit_samples = self.prev_hit_samples;
        self.stats.detections = self.stats.detections.saturating_sub(1);
    }

    fn adaptation_stats(&self) -> WakeAdaptationStats {
        self.shared.adaptation_stats()
    }

    fn stats(&self) -> Stats {
        let mut s = self.stats;
        if let Ok(mut meter) = self.shared.pool_cpu.lock() {
            s.cpu_s = s.cpu_s.max(meter.sample_external_total_s());
        }
        s
    }

    fn slot_count(&self) -> usize {
        self.shared
            .slots
            .read()
            .map(|g| g.len())
            .unwrap_or(0)
    }

    fn recommended_pre_roll_frames(&self) -> usize {
        28 // 560 ms pre-roll covers 400 ms chatter-backoff hop + ~63 ms Whisper-tiny encoder + headroom cleanly
    }
}

pub struct WhisperWakeEngine;

impl WakeEngine for WhisperWakeEngine {
    fn kind(&self) -> WakeEngineKind {
        WakeEngineKind::WhisperWake
    }

    fn build_group(&self, slots: &[WakeSlotSpec]) -> Result<Box<dyn WakeDetectorGroup>, Error> {
        Ok(Box::new(WhisperWakeGroup::new(slots)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::whisper_mel::reflect_index;
    use std::f32::consts::PI;

    #[test]
    fn discovery_requires_an_encoder_negative_bank_and_preset() {
        let temp = DiscoveryFixture::new();
        let root = &temp.0;
        let share = root.join("share");
        let opt = root.join("opt");
        let incomplete = root.join("incomplete");
        let complete = opt.join("wakewords/whisper-wake");
        fs::create_dir_all(incomplete.join("presets")).unwrap();
        fs::write(incomplete.join("tiny-encoder.int8.onnx"), b"encoder").unwrap();
        let discover = || discover_whisper_wake_pack(Some(&incomplete), [&share, &opt], None, None);
        assert!(discover().is_none());
        fs::write(incomplete.join("neg_bank.qnb1"), b"").unwrap();
        fs::write(incomplete.join("presets/hey_quack.qwake"), b"preset").unwrap();
        assert!(discover().is_none());

        write_discovery_pack(&complete);
        fs::write(incomplete.join("neg_bank.qnb1"), b"bank").unwrap();
        fs::remove_file(incomplete.join("presets/hey_quack.qwake")).unwrap();
        assert_eq!(discover().unwrap().dir, complete);
    }

    #[test]
    fn canonical_installations_take_priority_over_development_locations() {
        let temp = DiscoveryFixture::new();
        let root = &temp.0;
        let share = root.join("share");
        let opt = root.join("opt");
        let state = root.join("state");
        let char_root = root.join("character-root");
        let char_dir = char_root.join("characters/quack");
        let share_pack = share.join("wakewords/whisper-wake");
        let opt_pack = opt.join("wakewords/whisper-wake");
        for pack in [&share_pack, &opt_pack, &state.join("wakewords/whisper-wake"),
            &char_root.join("wakewords/whisper-wake")] {
            write_discovery_pack(pack);
        }
        let discover = || discover_whisper_wake_pack(None, [&share, &opt], Some(&state), Some(&char_dir));
        assert_eq!(discover().unwrap().dir, share_pack);
        fs::remove_file(share_pack.join("neg_bank.qnb1")).unwrap();
        assert_eq!(discover().unwrap().dir, opt_pack);
    }

    struct DiscoveryFixture(PathBuf);

    impl DiscoveryFixture {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "quack-whisper-discovery-{}-{:?}", std::process::id(), std::thread::current().id(),
            ));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for DiscoveryFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_discovery_pack(dir: &Path) {
        fs::create_dir_all(dir.join("presets")).unwrap();
        fs::write(dir.join("tiny-encoder.int8.onnx"), b"encoder").unwrap();
        fs::write(dir.join("neg_bank.qnb1"), b"bank").unwrap();
        fs::write(dir.join("presets/hey_quack.qwake"), b"preset").unwrap();
    }

    #[test]
    fn reflect_index_matches_numpy_reflect_semantics() {
        // numpy.pad([0, 1, 2, 3], (3, 3), mode="reflect") == [3, 2, 1, 0, 1, 2, 3, 2, 1, 0]
        let got: Vec<usize> = (-3..=6).map(|p| reflect_index(p, 4)).collect();
        assert_eq!(got, vec![3, 2, 1, 0, 1, 2, 3, 2, 1, 0]);
    }

    #[test]
    fn whisper_mel_extractor_outputs_normalized_range_and_even_frames() {
        let ext = WhisperMelExtractor::new();
        let pcm: Vec<i16> = (0..16_000)
            .map(|i| {
                let t = i as f32 / 16_000.0;
                ((2.0 * PI * 440.0 * t).sin() * 8_000.0) as i16
            })
            .collect();
        let (t_even, mel) = ext.extract_pcm(&pcm);
        assert_eq!(t_even, 100);
        assert_eq!(mel.len(), WHISPER_N_MELS * t_even);
        let max_v = mel.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let min_v = mel.iter().copied().fold(f32::INFINITY, f32::min);
        // After max-8 clamp and (x + 4) / 4, dynamic range is strictly <= 2.0 and finite.
        assert!(max_v.is_finite() && min_v.is_finite());
        assert!((max_v - min_v) <= 2.001, "range [{min_v}, {max_v}]");
        // Peak energy bin near 440 Hz (Slaney bin 11 -> ~447 Hz) must exceed 6 kHz quiet bins.
        let e440: f32 = (0..t_even).map(|t| mel[11 * t_even + t]).sum::<f32>() / t_even as f32;
        let e6k: f32 = (0..t_even).map(|t| mel[74 * t_even + t]).sum::<f32>() / t_even as f32;
        assert!(e440 > e6k + 1.0, "440Hz={e440:.3} vs 6kHz={e6k:.3}");
    }

    #[test]
    fn qwake_and_qnb1_roundtrip_and_reject_corruption() {
        let probe = WhisperPhraseProbe {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            language_hint: None,
            dims: 32,
            n_bins: 4,
            win_mel_frames: 100,
            threshold: 0.55,
            media_delta: 0.10,
            sens_delta: 0.25,
            bias: -0.42,
            weights: (0..32).map(|i| (i as f32 - 16.0) * 0.05).collect(),
        };
        let mut bytes = probe.to_bytes().unwrap();
        let parsed = WhisperPhraseProbe::from_bytes(&bytes).unwrap();
        assert_eq!(parsed, probe);
        // Flip one bit -> checksum must reject cleanly.
        bytes[22] ^= 0x01;
        assert!(WhisperPhraseProbe::from_bytes(&bytes).is_err());

        let embs = vec![
            vec![0.5f32, -0.5, 0.5, -0.5],
            vec![-0.8f32, 0.2, 0.1, 0.5],
        ];
        let bank = NegativeEmbeddingBank::from_embeddings(&embs).unwrap();
        let mut nb_bytes = bank.to_bytes();
        let nb2 = NegativeEmbeddingBank::from_bytes(&nb_bytes).unwrap();
        assert_eq!(nb2.num_rows(), 2);
        assert_eq!(nb2.dims, 4);
        let w = [1.0f32, -1.0, 0.5, -0.5];
        let exact = 0.5 * 1.0 + (-0.5) * (-1.0) + 0.5 * 0.5 + (-0.5) * (-0.5);
        assert!((nb2.score_row(0, &w, 0.0) - exact).abs() < 0.02);
        nb_bytes[18] ^= 0x80;
        assert!(NegativeEmbeddingBank::from_bytes(&nb_bytes).is_err());
    }

    #[test]
    fn online_map_adaptation_boosts_confirmed_speaker_suppresses_false_wake_and_guards_neg_bank() {
        let dims = 64;
        let mut w_base = vec![0.0f32; dims];
        w_base[0] = 2.0;
        w_base[1] = 2.0;
        let base = WhisperPhraseProbe {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            language_hint: None,
            dims,
            n_bins: 5,
            win_mel_frames: 100,
            threshold: 0.60,
            media_delta: 0.10,
            sens_delta: 0.25,
            bias: -0.50,
            weights: w_base,
        };
        let norm = |mut v: Vec<f32>| -> Vec<f32> {
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            for x in &mut v {
                *x /= n + 1e-8;
            }
            v
        };
        // Background negative bank lives on orthogonal axes 10..50 -> scores ~ -0.50 << 0.60.
        let neg_rows: Vec<Vec<f32>> = (10..50)
            .map(|k| {
                let mut v = vec![0.0f32; dims];
                v[k] = 1.0;
                v
            })
            .collect();
        let bank = NegativeEmbeddingBank::from_embeddings(&neg_rows).unwrap();

        // Confirmed speaker has accented feature along axis 2 (+ axis 0/1); false wake triggers axis 3.
        let mut pos_v = vec![0.0f32; dims];
        pos_v[0] = 0.45;
        pos_v[1] = 0.35;
        pos_v[2] = 0.82;
        let pos_emb = norm(pos_v);

        let mut fp_v = vec![0.0f32; dims];
        fp_v[0] = 0.55;
        fp_v[1] = 0.10;
        fp_v[3] = 0.83;
        let fp_emb = norm(fp_v);

        let before_pos = base.score_embedding(&pos_emb);
        let before_fp = base.score_embedding(&fp_emb);

        let (adapted, outcome) = adapt_probe_online(
            &base,
            &[pos_emb.clone(), pos_emb.clone(), pos_emb.clone()],
            &[fp_emb.clone()],
            Some(&bank),
        )
        .unwrap();
        assert!(
            matches!(outcome, AdaptationOutcome::Updated { .. }),
            "expected safe update, got {outcome:?}"
        );
        let after_pos = adapted.score_embedding(&pos_emb);
        let after_fp = adapted.score_embedding(&fp_emb);
        assert!(
            after_pos > before_pos + 0.15,
            "confirmed speaker score must rise ({before_pos:.3} -> {after_pos:.3})"
        );
        assert!(
            after_fp < before_fp - 0.15,
            "false-wake sound score must drop ({before_fp:.3} -> {after_fp:.3})"
        );
        let base_max_neg = bank.max_score(&base.weights, base.bias);
        let adapted_max_neg = bank.max_score(&adapted.weights, adapted.bias);
        assert!(
            adapted_max_neg <= base.threshold - ADAPT_NEG_BANK_MIN_MARGIN + 1e-4,
            "negative bank {adapted_max_neg:.3} must stay <= thr - 0.55 ({:.3})",
            base.threshold - ADAPT_NEG_BANK_MIN_MARGIN
        );
        assert!(
            adapted_max_neg <= base_max_neg + ADAPT_NEG_BANK_MAX_RISE + 1e-4,
            "negative bank {adapted_max_neg:.3} must stay <= base_max_neg + 0.15 ({:.3})",
            base_max_neg + ADAPT_NEG_BANK_MAX_RISE
        );

        // Safety gate test: if someone feeds a background-negative vector as a fake positive,
        // the safety gate must reject any update where neg_bank breaches the margin/drift guard!
        let mut strict_base = base.clone();
        strict_base.threshold = -0.45; // right above existing neg_bank (-0.50)!
        let bad_pos = vec![neg_rows[0].clone(); 8];
        let (_kept, rejected) =
            adapt_probe_online(&strict_base, &bad_pos, &[], Some(&bank)).unwrap();
        assert!(
            matches!(rejected, AdaptationOutcome::RejectedSafetyGate(_)),
            "poisoning negative bank must be rejected by safety gate, got {rejected:?}"
        );
    }

    #[test]
    fn online_map_adaptation_never_drifts_neg_bank_over_50_steps() {
        let dims = 64;
        let mut w_base = vec![0.0f32; dims];
        w_base[0] = 2.2;
        w_base[1] = 1.8;
        let base = WhisperPhraseProbe {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            language_hint: None,
            dims,
            n_bins: 5,
            win_mel_frames: 100,
            threshold: 1.05,
            media_delta: 0.10,
            sens_delta: 0.25,
            bias: -0.10,
            weights: w_base,
        };
        let norm = |mut v: Vec<f32>| -> Vec<f32> {
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            for x in &mut v {
                *x /= n + 1e-8;
            }
            v
        };

        // Background negative bank with non-trivial room-channel overlap on axis 4 and axis 0.
        let neg_rows: Vec<Vec<f32>> = (0..40)
            .map(|k| {
                let mut v = vec![0.0f32; dims];
                v[10 + (k % 40)] = 0.96;
                v[0] = if k % 5 == 0 { 0.05 } else { -0.02 };
                v[4] = if k % 4 == 0 { 0.25 } else { 0.0 };
                norm(v)
            })
            .collect();
        let bank = NegativeEmbeddingBank::from_embeddings(&neg_rows).unwrap();
        let base_max_neg = bank.max_score(&base.weights, base.bias);

        let mut pos_buf: Vec<Vec<f32>> = Vec::new();
        let mut fp_buf: Vec<Vec<f32>> = Vec::new();
        let mut active = base.clone();
        let mut updated_steps = 0usize;

        // 50-step sequence: 20 pure-positive turns (maximum upward bias pressure) followed by
        // 30 interleaved confirmed positives and false-wake rejections (sawtooth stress).
        for step in 0..50usize {
            let is_pos = step < 20 || (step % 3) != 0;
            if is_pos {
                let mut v = vec![0.0f32; dims];
                v[0] = 0.42 + 0.04 * ((step % 4) as f32 - 1.5);
                v[1] = 0.36 + 0.03 * ((step % 3) as f32 - 1.0);
                v[2] = 0.72;
                // Shared room-reverb overlap with negative bank axes 4 and 10..17.
                v[4] = 0.30;
                v[10 + (step % 8)] = 0.22;
                if pos_buf.len() >= MAX_ADAPT_POSITIVES {
                    pos_buf.remove(0);
                }
                pos_buf.push(norm(v));
            } else {
                let mut v = vec![0.0f32; dims];
                v[0] = 0.58;
                v[1] = 0.12;
                v[3] = 0.75;
                v[10 + (step % 6)] = 0.25;
                if fp_buf.len() >= MAX_ADAPT_FALSE_WAKES {
                    fp_buf.remove(0);
                }
                fp_buf.push(norm(v));
            }

            let (next_probe, outcome) =
                adapt_probe_online(&base, &pos_buf, &fp_buf, Some(&bank)).unwrap();
            if matches!(outcome, AdaptationOutcome::Updated { .. }) {
                active = next_probe;
                updated_steps += 1;
            }
            let cur_max_neg = bank.max_score(&active.weights, active.bias);
            assert!(
                cur_max_neg <= base.threshold - ADAPT_NEG_BANK_MIN_MARGIN + 1e-4,
                "step {step}: neg_bank max {cur_max_neg:.3} breached thr - 0.55 ({:.3})",
                base.threshold - ADAPT_NEG_BANK_MIN_MARGIN
            );
            assert!(
                cur_max_neg <= base_max_neg + ADAPT_NEG_BANK_MAX_RISE + 1e-4,
                "step {step}: neg_bank max {cur_max_neg:.3} drifted above base + 0.15 ({:.3})",
                base_max_neg + ADAPT_NEG_BANK_MAX_RISE
            );
        }
        assert!(
            updated_steps >= 25,
            "expected healthy non-drifting adaptation updates across 50 steps, got {updated_steps}"
        );
    }

    #[test]
    fn online_map_adaptation_and_load_reject_recall_deafening_fp_poisoning() {
        let dims = 64;
        let mut w_base = vec![0.0f32; dims];
        w_base[0] = 2.2;
        w_base[1] = 1.8;
        let base = WhisperPhraseProbe {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            language_hint: None,
            dims,
            n_bins: 5,
            win_mel_frames: 100,
            threshold: 1.171,
            media_delta: 0.10,
            sens_delta: 0.25,
            bias: -0.10,
            weights: w_base,
        };
        let norm = |mut v: Vec<f32>| -> Vec<f32> {
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            for x in &mut v {
                *x /= n + 1e-8;
            }
            v
        };
        // Live-incident regression: 3 real "Hey Quack" wake embeddings misattributed as
        // false wakes (`pos=0, fp=3`) must NEVER be allowed to deafen the canonical wake direction.
        let real_wake = norm(base.weights.clone());
        let before = base.score_embedding(&real_wake);
        let (kept, outcome) = adapt_probe_online(
            &base,
            &[],
            &[real_wake.clone(), real_wake.clone(), real_wake.clone()],
            None,
        )
        .unwrap();
        assert!(
            matches!(outcome, AdaptationOutcome::RejectedSafetyGate(_)),
            "3 misattributed real wakes as FP must be rejected by recall guard, got {outcome:?}"
        );
        assert_eq!(kept.score_embedding(&real_wake), before);

        // Startup loader must also ignore a previously persisted deafened probe (`drift ~ 0.90`).
        let dir = std::env::temp_dir().join(format!("quack-ww-recall-guard-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let persisted = dir.join("hey_quack.qwake");
        let mut poisoned = base.clone();
        poisoned.weights[0] -= 0.70;
        poisoned.weights[1] -= 0.56;
        poisoned.bias -= 0.25;
        poisoned.save_atomic(&persisted).unwrap();

        let loaded = load_validated_adapted_probe(&base, Some(&persisted), None);
        assert!(
            !persisted.exists(),
            "startup self-heal must purge recall-degraded persisted probe from disk"
        );
        let _ = fs::remove_dir_all(&dir);
        assert!(
            !loaded.is_adapted,
            "persisted recall-degraded probe must be rejected on startup load"
        );
        assert_eq!(loaded.probe.weights, base.weights);
        assert_eq!(loaded.probe.bias, base.bias);
        assert!(loaded.history.pos_embs.is_empty());
        assert!(loaded.history.fp_embs.is_empty());
    }

    #[test]
    fn effective_threshold_caps_legacy_media_delta_for_media_wake_recall() {
        let probe = WhisperPhraseProbe {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            language_hint: None,
            dims: 8,
            n_bins: 5,
            win_mel_frames: 100,
            threshold: 0.543,
            media_delta: 0.10,
            sens_delta: 0.15,
            bias: -0.20,
            weights: vec![0.5; 8],
        };
        assert!((probe.effective_media_delta() - WHISPER_WAKE_MAX_MEDIA_DELTA).abs() < 1e-6);
        let quiet_thr = probe.effective_threshold(WakeSensitivityLevel::Normal, false);
        let media_thr = probe.effective_threshold(WakeSensitivityLevel::Normal, true);
        assert!((quiet_thr - 0.543).abs() < 1e-6);
        assert!(
            (media_thr - (0.543 + WHISPER_WAKE_MAX_MEDIA_DELTA)).abs() < 1e-6,
            "legacy media_delta=0.10 must cap at +{WHISPER_WAKE_MAX_MEDIA_DELTA:.2}, got media_thr={media_thr:.3}"
        );
        assert!(
            media_thr - quiet_thr <= 0.02 + 1e-6,
            "media threshold boost must stay <= +0.02, got +{:.3}",
            media_thr - quiet_thr
        );

        let mut zero_delta = probe.clone();
        zero_delta.media_delta = 0.0;
        assert!(
            (zero_delta.effective_threshold(WakeSensitivityLevel::Normal, true) - 0.543).abs()
                < 1e-6
        );
        assert!(
            (probe.effective_threshold(WakeSensitivityLevel::More, true)
                - (0.543 - 0.15 + WHISPER_WAKE_MAX_MEDIA_DELTA))
                .abs()
                < 1e-6
        );
        assert!(
            (probe.effective_threshold(WakeSensitivityLevel::Less, true)
                - (0.543 + 0.15 + WHISPER_WAKE_MAX_MEDIA_DELTA))
                .abs()
                < 1e-6
        );
    }

    #[test]
    fn rejected_safety_gate_rolls_back_candidate_fp_embedding_atomically() {
        let dims = 64;
        let mut w_base = vec![0.0f32; dims];
        w_base[0] = 2.2;
        w_base[1] = 1.8;
        let base = WhisperPhraseProbe {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            language_hint: None,
            dims,
            n_bins: 5,
            win_mel_frames: 100,
            threshold: 1.171,
            media_delta: 0.10,
            sens_delta: 0.25,
            bias: -0.10,
            weights: w_base,
        };
        let norm = |mut v: Vec<f32>| -> Vec<f32> {
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            for x in &mut v {
                *x /= n + 1e-8;
            }
            v
        };
        let dir = std::env::temp_dir().join(format!(
            "quack-ww-atomic-rollback-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let persist_path = dir.join("hey_quack.qwake");

        let shared = SharedWhisperWakeState {
            slots: RwLock::new(vec![ProbeSlotState {
                active: base.clone(),
                base: base.clone(),
                pos_embs: Vec::new(),
                fp_embs: Vec::new(),
                base_path: None,
                persist_path: Some(persist_path.clone()),
                has_persisted_adaptation: false,
                last_max_neg_margin: None,
                adapt_rev: 0,
            }]),
            adapt_lock: Mutex::new(()),
            persist_lock: Mutex::new(()),
            adapt_revision: AtomicU64::new(0),
            reload_epoch: AtomicU64::new(0),
            neg_bank_path: None,
            turn_probe: None,
            cmd_bank: None,
            in_flight: AtomicBool::new(false),
            generation: AtomicU64::new(1),
            last_trigger: Mutex::new(None),
            near_miss_log_at: Mutex::new(HashMap::new()),
            adapt_pos: AtomicU32::new(0),
            adapt_fp: AtomicU32::new(0),
            adapt_max_neg_margin_bits: AtomicU32::new(f32::NAN.to_bits()),
            pool_cpu: Mutex::new(crate::cpu::PoolCpuMeter::new("wake-whisper")),
        };

        // Feed a real canonical wake embedding misattributed as a false wake:
        // recall guard must reject it AND roll back `fp_embs` + telemetry atomically!
        let real_wake = norm(base.weights.clone());
        let outcome = apply_feedback_to_shared(&shared, "hey_quack", false, real_wake);
        assert!(
            matches!(outcome, Some(AdaptationOutcome::RejectedSafetyGate(_))),
            "poisoning canonical-wake FP must be rejected by recall guard, got {outcome:?}"
        );
        {
            let guard = shared.slots.read().unwrap();
            assert!(
                guard[0].fp_embs.is_empty(),
                "rejected FP embedding must be rolled back atomically, not left stuck in fp_embs"
            );
            assert_eq!(guard[0].active.weights, base.weights);
            assert_eq!(guard[0].active.bias, base.bias);
        }
        assert_eq!(shared.adapt_fp.load(Ordering::Acquire), 0);
        assert!(!persist_path.exists());

        // Subsequent confirmed positive wake adapts cleanly without being blocked by the rolled-back FP.
        let mut pos_v = vec![0.0f32; dims];
        pos_v[0] = 0.50;
        pos_v[1] = 0.40;
        pos_v[2] = 0.77;
        let pos_emb = norm(pos_v);
        let pos_outcome = apply_feedback_to_shared(&shared, "hey_quack", true, pos_emb);
        assert!(
            matches!(pos_outcome, Some(AdaptationOutcome::Updated { .. })),
            "confirmed wake after rolled-back FP must adapt cleanly, got {pos_outcome:?}"
        );
        {
            let guard = shared.slots.read().unwrap();
            assert_eq!(guard[0].pos_embs.len(), 1);
            assert_eq!(guard[0].fp_embs.len(), 0);
        }
        assert_eq!(shared.adapt_pos.load(Ordering::Acquire), 1);
        assert_eq!(shared.adapt_fp.load(Ordering::Acquire), 0);
        assert!(persist_path.is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_load_and_slot_self_heal_reset_poisoned_fp_state_and_rederive_from_positives() {
        let dims = 64;
        let mut w_base = vec![0.0f32; dims];
        w_base[0] = 2.2;
        w_base[1] = 1.8;
        let base = WhisperPhraseProbe {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            language_hint: None,
            dims,
            n_bins: 5,
            win_mel_frames: 100,
            threshold: 0.543,
            media_delta: 0.10,
            sens_delta: 0.25,
            bias: -0.10,
            weights: w_base,
        };
        let norm = |mut v: Vec<f32>| -> Vec<f32> {
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            for x in &mut v {
                *x /= n + 1e-8;
            }
            v
        };
        let dir = std::env::temp_dir().join(format!(
            "quack-ww-self-heal-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let presets_dir = dir.join("presets");
        let adapted_dir = dir.join("whisper-adapted");
        fs::create_dir_all(&presets_dir).unwrap();
        fs::create_dir_all(&adapted_dir).unwrap();
        let base_path = presets_dir.join("hey_quack.qwake");
        let adapted_path = adapted_dir.join("hey_quack.qwake");
        base.save_atomic(&base_path).unwrap();

        let mut poisoned = base.clone();
        poisoned.weights[0] -= 0.70;
        poisoned.weights[1] -= 0.56;
        poisoned.bias -= 0.25;
        poisoned.save_atomic(&adapted_path).unwrap();

        // 1. Pack lookup MUST return the canonical preset path, never the poisoned adapted file.
        let pack = WhisperWakePack {
            dir: dir.clone(),
            encoder_path: dir.join("tiny-encoder.int8.onnx"),
            neg_bank_path: None,
            presets_dir: presets_dir.clone(),
            adapted_dir: Some(adapted_dir.clone()),
        };
        assert_eq!(
            pack.find_probe_for("hey_quack", "Hey Quack").as_deref(),
            Some(base_path.as_path()),
            "find_probe_for must return canonical preset base over adapted_dir so startup recall guard cannot be bypassed"
        );

        // 2. Startup loader validates against canonical base and purges the poisoned adapted file.
        let loaded =
            load_validated_adapted_probe(&base, Some(&adapted_path), Some(&base_path));
        assert!(!loaded.is_adapted);
        assert_eq!(loaded.probe.weights, base.weights);
        assert!(loaded.history.pos_embs.is_empty());
        assert!(loaded.history.fp_embs.is_empty());
        assert!(
            !adapted_path.exists(),
            "poisoned adapted probe must be deleted on startup self-heal"
        );
        assert!(
            base_path.is_file(),
            "canonical shipped base preset must remain untouched"
        );

        // 3. In-memory slot self-heal: clears poisoned fp_embs and re-derives cleanly from canonical
        //    base + pos_embs while passing the recall guard.
        let mut pos_v = vec![0.0f32; dims];
        pos_v[0] = 0.48;
        pos_v[1] = 0.38;
        pos_v[2] = 0.79;
        let pos_emb = norm(pos_v);
        let real_wake = norm(base.weights.clone());
        let before_pos = base.score_embedding(&pos_emb);
        let mut slot = ProbeSlotState {
            base: base.clone(),
            active: poisoned,
            pos_embs: vec![pos_emb.clone(), pos_emb.clone()],
            fp_embs: vec![real_wake.clone(), real_wake],
            base_path: None,
            persist_path: Some(adapted_path.clone()),
            has_persisted_adaptation: false,
            last_max_neg_margin: None,
            adapt_rev: 0,
        };
        assert!(self_heal_slot_if_degraded(&mut slot, None));
        assert!(
            slot.fp_embs.is_empty(),
            "self-heal must clear poisoned fp_embs"
        );
        assert_eq!(
            slot.pos_embs.len(),
            2,
            "self-heal must preserve confirmed pos_embs"
        );
        assert!(
            check_adapted_probe_recall_guard(&slot.base, &slot.active.weights, slot.active.bias)
                .is_ok(),
            "re-derived probe must pass canonical recall guard"
        );
        assert!(
            slot.active.score_embedding(&pos_emb) > before_pos,
            "re-derived probe must retain positive adaptation gain"
        );
        assert!(adapted_path.is_file());
        let healed_reload =
            load_validated_adapted_probe(&base, Some(&adapted_path), Some(&base_path));
        assert!(healed_reload.is_adapted);
        assert_eq!(healed_reload.history.pos_embs.len(), 2);
        assert!(healed_reload.history.fp_embs.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recall_guard_and_startup_self_heal_purge_bias_depressed_probe() {
        // Reproduces live reference-unit degradation where bias dropped by -0.253 and canonical
        // score dropped by 0.3495 (just under legacy 0.35), causing repeated wake near-misses while
        // escaping the old startup self-heal check.
        let dims = 64;
        let mut w_base = vec![0.0f32; dims];
        w_base[0] = 8.0;
        w_base[1] = 7.5;
        let base = WhisperPhraseProbe {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            language_hint: None,
            dims,
            n_bins: 5,
            win_mel_frames: 100,
            threshold: 0.5429,
            media_delta: 0.10,
            sens_delta: 0.25,
            bias: -2.8835,
            weights: w_base,
        };
        let mut bias_depressed = base.clone();
        bias_depressed.bias = base.bias - 0.2531;
        bias_depressed.weights[0] -= 0.06;
        bias_depressed.weights[1] -= 0.06;
        let err = check_adapted_probe_recall_guard(
            &base,
            &bias_depressed.weights,
            bias_depressed.bias,
        )
        .expect_err("bias drop of 0.253 must fail recall guard");
        assert!(
            err.contains("bias dropped"),
            "expected bias recall guard error, got: {err}"
        );

        let dir = std::env::temp_dir().join(format!(
            "quack-ww-bias-guard-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let persisted = dir.join("hey_quack.qwake");
        bias_depressed.save_atomic(&persisted).unwrap();

        let loaded = load_validated_adapted_probe(&base, Some(&persisted), None);
        assert!(!loaded.is_adapted);
        assert!(!persisted.exists(), "startup self-heal must delete bias-depressed adapted probe");
        assert_eq!(loaded.probe.bias, base.bias);
        assert_eq!(loaded.probe.weights, base.weights);
        let _ = fs::remove_dir_all(&dir);
    }

    fn encode_raw_v2_for_test(
        probe: &WhisperPhraseProbe,
        margin_raw: f32,
        pos_embs: &[Vec<f32>],
        fp_embs: &[Vec<f32>],
    ) -> Vec<u8> {
        let mut buf = probe
            .encode_qwake_prefix(QWAKE_VERSION_ADAPTED, 0)
            .unwrap();
        buf.extend_from_slice(&margin_raw.to_le_bytes());
        buf.extend_from_slice(&(pos_embs.len() as u32).to_le_bytes());
        buf.extend_from_slice(&(fp_embs.len() as u32).to_le_bytes());
        for emb in pos_embs {
            buf.extend_from_slice(&(emb.len() as u32).to_le_bytes());
            for &x in emb {
                buf.extend_from_slice(&x.to_le_bytes());
            }
        }
        for emb in fp_embs {
            buf.extend_from_slice(&(emb.len() as u32).to_le_bytes());
            for &x in emb {
                buf.extend_from_slice(&x.to_le_bytes());
            }
        }
        let csum = fnv1a_64(&buf);
        buf.extend_from_slice(&csum.to_le_bytes());
        buf
    }

    #[test]
    fn persisted_adaptation_history_survives_reboot_and_hot_reload_without_reset() {
        let dims = 64;
        let mut w_base = vec![0.0f32; dims];
        w_base[0] = 2.0;
        w_base[1] = 2.0;
        let base = WhisperPhraseProbe {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            language_hint: None,
            dims,
            n_bins: 5,
            win_mel_frames: 100,
            threshold: 0.60,
            media_delta: 0.10,
            sens_delta: 0.25,
            bias: -0.50,
            weights: w_base,
        };
        let norm = |mut v: Vec<f32>| -> Vec<f32> {
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            for x in &mut v {
                *x /= n + 1e-8;
            }
            v
        };
        let dir = std::env::temp_dir().join(format!(
            "quack-ww-adapt-persist-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let presets_dir = dir.join("presets");
        let adapted_dir = dir.join("whisper-adapted");
        fs::create_dir_all(&presets_dir).unwrap();
        fs::create_dir_all(&adapted_dir).unwrap();
        let base_path = presets_dir.join("hey_quack.qwake");
        let persist_path = adapted_dir.join("hey_quack.qwake");
        let neg_bank_path = dir.join("neg_bank.qnb1");
        base.save_atomic(&base_path).unwrap();

        let neg_rows: Vec<Vec<f32>> = (10..50)
            .map(|k| {
                let mut v = vec![0.0f32; dims];
                v[k] = 1.0;
                v
            })
            .collect();
        let bank = NegativeEmbeddingBank::from_embeddings(&neg_rows).unwrap();
        fs::write(&neg_bank_path, bank.to_bytes()).unwrap();

        let spec = WakeSlotSpec {
            meta: crate::engine::WakeModelMeta {
                id: "hey_quack".into(),
                phrase: "Hey Quack".into(),
                engine: WakeEngineKind::WhisperWake,
                path: dir.join("tiny-encoder.int8.onnx"),
                cluster_paths: vec![base_path.clone(), persist_path.clone()],
                language_hint: None,
                user_recorded: false,
                voice_clusters: 0,
                read_only: true,
            },
            detector_cfg: crate::DetectorConfig::default(),
            sensitivity: WakeSensitivityLevel::Normal,
        };

        let make_pos = |ax: usize, a0: f32, a1: f32, a2: f32, extra: f32| -> Vec<f32> {
            let mut v = vec![0.0f32; dims];
            v[0] = a0;
            v[1] = a1;
            v[2] = a2;
            v[ax] = extra;
            norm(v)
        };
        let make_fp = |ax: usize, a0: f32, a1: f32, a_fp: f32| -> Vec<f32> {
            let mut v = vec![0.0f32; dims];
            v[0] = a0;
            v[1] = a1;
            v[ax] = a_fp;
            norm(v)
        };

        let pos_0 = make_pos(4, 0.45, 0.35, 0.82, 0.0);
        let pos_1 = make_pos(4, 0.48, 0.36, 0.78, 0.16);
        let pos_2 = make_pos(5, 0.44, 0.38, 0.79, 0.17);
        let pos_3 = make_pos(6, 0.46, 0.37, 0.78, 0.18);
        let fp_0 = make_fp(3, 0.35, 0.10, 0.93);
        let fp_1 = make_fp(7, 0.30, 0.12, 0.94);

        // 1. Pre-reboot session: adapt with N=3 positive + M=2 false-wake embeddings.
        let initial_slot = build_probe_slot_from_spec(&spec, false).unwrap();
        let pre_reboot = SharedWhisperWakeState::new(vec![initial_slot], Some(neg_bank_path.clone()));
        assert_eq!(pre_reboot.adaptation_stats().adapt_pos, 0);
        assert_eq!(pre_reboot.adaptation_stats().adapt_fp, 0);

        for (is_pos, emb) in [
            (true, pos_0.clone()),
            (true, pos_1.clone()),
            (true, pos_2.clone()),
            (false, fp_0.clone()),
            (false, fp_1.clone()),
        ] {
            let out = apply_feedback_to_shared(&pre_reboot, "hey_quack", is_pos, emb);
            assert!(
                matches!(out, Some(AdaptationOutcome::Updated { .. })),
                "expected safe adaptation update (is_pos={is_pos}), got {out:?}"
            );
        }
        let pre_stats = pre_reboot.adaptation_stats();
        assert_eq!(pre_stats.adapt_pos, 3);
        assert_eq!(pre_stats.adapt_fp, 2);
        assert!(pre_stats.adapt_max_neg_margin.is_some());
        let pre_active = pre_reboot.slots.read().unwrap()[0].active.clone();

        // Standard WhisperPhraseProbe::load still reads the persisted v2 adapted file cleanly.
        let plain_loaded = WhisperPhraseProbe::load(&persist_path).unwrap();
        assert_eq!(plain_loaded, pre_active);

        // 2. Simulated cold reboot: load fresh state from specs -> telemetry & history restore immediately.
        let rebooted_slot = build_probe_slot_from_spec(&spec, false).unwrap();
        let rebooted =
            SharedWhisperWakeState::new(vec![rebooted_slot], Some(neg_bank_path.clone()));
        let boot_stats = rebooted.adaptation_stats();
        assert_eq!(boot_stats.adapt_pos, 3);
        assert_eq!(boot_stats.adapt_fp, 2);
        assert_eq!(boot_stats.adapt_max_neg_margin, pre_stats.adapt_max_neg_margin);
        {
            let guard = rebooted.slots.read().unwrap();
            assert_eq!(guard[0].active, pre_active);
            assert_eq!(guard[0].pos_embs, vec![pos_0.clone(), pos_1.clone(), pos_2.clone()]);
            assert_eq!(guard[0].fp_embs, vec![fp_0.clone(), fp_1.clone()]);
        }

        // 3. Simulated hot-reload (`try_update_phrases` path): restores history & telemetry identically.
        let hot_target = SharedWhisperWakeState::new(
            vec![ProbeSlotState {
                active: base.clone(),
                base: base.clone(),
                pos_embs: Vec::new(),
                fp_embs: Vec::new(),
                base_path: None,
                persist_path: None,
                has_persisted_adaptation: false,
                last_max_neg_margin: None,
                adapt_rev: 0,
            }],
            Some(neg_bank_path.clone()),
        );
        assert_eq!(hot_target.adaptation_stats().adapt_pos, 0);
        assert!(reload_slots_into_shared(&hot_target, std::slice::from_ref(&spec)));
        let hot_stats = hot_target.adaptation_stats();
        assert_eq!(hot_stats.adapt_pos, 3);
        assert_eq!(hot_stats.adapt_fp, 2);
        {
            let guard = hot_target.slots.read().unwrap();
            assert_eq!(guard[0].pos_embs.len(), 3);
            assert_eq!(guard[0].fp_embs.len(), 2);
        }

        // 4. Post-reboot positive confirmation produces adapt_pos = N + 1 (4, NOT 1!) and preserves prior history.
        let post_out = apply_feedback_to_shared(&rebooted, "hey_quack", true, pos_3.clone());
        assert!(
            matches!(post_out, Some(AdaptationOutcome::Updated { .. })),
            "post-reboot confirmed wake must adapt cleanly, got {post_out:?}"
        );
        let post_stats = rebooted.adaptation_stats();
        assert_eq!(post_stats.adapt_pos, 4, "post-reboot adapt_pos must be N+1 (4), not reset to 1");
        assert_eq!(post_stats.adapt_fp, 2);
        {
            let guard = rebooted.slots.read().unwrap();
            assert_eq!(
                guard[0].pos_embs,
                vec![pos_0, pos_1, pos_2, pos_3],
                "all prior household embeddings must be preserved across reboot"
            );
            assert_eq!(guard[0].fp_embs, vec![fp_0, fp_1]);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_hot_reload_preserves_accepted_adaptation_history() {
        let dims = 64;
        let norm = |mut v: Vec<f32>| -> Vec<f32> {
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            for x in &mut v {
                *x /= n + 1e-8;
            }
            v
        };
        let mut w_base = vec![0.0f32; dims];
        w_base[0] = 2.0;
        w_base[1] = 2.0;
        let base = WhisperPhraseProbe {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            language_hint: Some("en".into()),
            dims,
            n_bins: 5,
            win_mel_frames: 100,
            threshold: 0.60,
            media_delta: 0.10,
            sens_delta: 0.25,
            bias: -0.50,
            weights: w_base,
        };

        let dir = std::env::temp_dir().join(format!(
            "quack-ww-reload-race-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let base_path = dir.join("hey_quack.qwake");
        let persist_path = dir.join("hey_quack.adapted.qwake");
        fs::write(&base_path, base.to_bytes().unwrap()).unwrap();

        let spec = WakeSlotSpec {
            meta: crate::engine::WakeModelMeta {
                id: "hey_quack".into(),
                phrase: "Hey Quack".into(),
                engine: WakeEngineKind::WhisperWake,
                path: base_path.clone(),
                cluster_paths: vec![base_path.clone(), persist_path.clone()],
                language_hint: Some("en".into()),
                user_recorded: false,
                voice_clusters: 0,
                read_only: true,
            },
            detector_cfg: crate::DetectorConfig::default(),
            sensitivity: WakeSensitivityLevel::Normal,
        };

        let make_pos = |extra_idx: usize, a: f32, b: f32, c: f32, d: f32| -> Vec<f32> {
            let mut v = vec![0.0f32; dims];
            v[0] = a;
            v[1] = b;
            v[2] = c;
            v[extra_idx] = d;
            norm(v)
        };
        let pos_0 = make_pos(4, 0.45, 0.35, 0.82, 0.0);
        let pos_1 = make_pos(4, 0.48, 0.36, 0.78, 0.16);
        let pos_2 = make_pos(5, 0.44, 0.38, 0.79, 0.17);
        let pos_3 = make_pos(6, 0.46, 0.37, 0.78, 0.18);

        let initial_slot = build_probe_slot_from_spec(&spec, false).unwrap();
        let shared = SharedWhisperWakeState::new(vec![initial_slot], None);
        for emb in [pos_0.clone(), pos_1.clone(), pos_2.clone()] {
            assert!(matches!(
                apply_feedback_to_shared(&shared, "hey_quack", true, emb),
                Some(AdaptationOutcome::Updated { .. })
            ));
        }

        let fifo = dir.join("second.qwake");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let mut second = spec.clone();
        second.meta.id = "second".into();
        second.meta.cluster_paths = vec![fifo.clone()];

        std::thread::scope(|scope| {
            let reload =
                scope.spawn(|| reload_slots_into_shared(&shared, &[spec.clone(), second]));
            // Opening the FIFO writer synchronizes with the reload thread after it has already
            // loaded `spec` (with 3 positives) from disk and blocked on `second`.
            let mut writer = fs::File::create(&fifo).unwrap();
            assert!(matches!(
                apply_feedback_to_shared(&shared, "hey_quack", true, pos_3.clone()),
                Some(AdaptationOutcome::Updated { .. })
            ));
            std::io::Write::write_all(&mut writer, &base.to_bytes().unwrap()).unwrap();
            drop(writer);
            assert!(reload.join().unwrap());
        });

        assert_eq!(shared.adaptation_stats().adapt_pos, 4);
        assert!(matches!(
            apply_feedback_to_shared(&shared, "hey_quack", true, pos_1.clone()),
            Some(AdaptationOutcome::Updated { .. })
        ));
        let (_, disk_history) = load_qwake_with_history(&persist_path).unwrap();
        assert_eq!(disk_history.pos_embs.len(), 5);
        assert!(
            disk_history.pos_embs.contains(&pos_3),
            "concurrent hot-reload must not erase accepted adaptation history"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unavailable_negative_bank_clears_memory_and_disk_margin_consistently() {
        let dims = 64;
        let norm = |mut v: Vec<f32>| -> Vec<f32> {
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            for x in &mut v {
                *x /= n + 1e-8;
            }
            v
        };
        let mut w_base = vec![0.0f32; dims];
        w_base[0] = 2.0;
        w_base[1] = 2.0;
        let base = WhisperPhraseProbe {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            language_hint: None,
            dims,
            n_bins: 5,
            win_mel_frames: 100,
            threshold: 0.60,
            media_delta: 0.10,
            sens_delta: 0.25,
            bias: -0.50,
            weights: w_base,
        };
        let dir = std::env::temp_dir().join(format!(
            "quack-ww-margin-sync-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let base_path = dir.join("hey_quack.qwake");
        let persist_path = dir.join("hey_quack.adapted.qwake");
        let neg_bank_path = dir.join("neg.bin");
        fs::write(&base_path, base.to_bytes().unwrap()).unwrap();
        let mut neg_v = vec![0.0f32; dims];
        neg_v[8] = 1.0;
        let bank = NegativeEmbeddingBank::from_embeddings(&[neg_v]).unwrap();
        fs::write(&neg_bank_path, bank.to_bytes()).unwrap();

        let spec = WakeSlotSpec {
            meta: crate::engine::WakeModelMeta {
                id: "hey_quack".into(),
                phrase: "Hey Quack".into(),
                engine: WakeEngineKind::WhisperWake,
                path: base_path.clone(),
                cluster_paths: vec![base_path, persist_path.clone()],
                language_hint: None,
                user_recorded: false,
                voice_clusters: 0,
                read_only: true,
            },
            detector_cfg: crate::DetectorConfig::default(),
            sensitivity: WakeSensitivityLevel::Normal,
        };
        let slot = build_probe_slot_from_spec(&spec, false).unwrap();
        let shared = SharedWhisperWakeState::new(vec![slot], Some(neg_bank_path.clone()));
        let mut pos_a = vec![0.0f32; dims];
        pos_a[0] = 0.45;
        pos_a[1] = 0.35;
        pos_a[2] = 0.82;
        assert!(matches!(
            apply_feedback_to_shared(&shared, "hey_quack", true, norm(pos_a)),
            Some(AdaptationOutcome::Updated { .. })
        ));
        assert!(shared.adaptation_stats().adapt_max_neg_margin.is_some());

        // Remove negative bank so the next update has `margin = None` on disk and in memory.
        fs::remove_file(&neg_bank_path).unwrap();
        let mut pos_b = vec![0.0f32; dims];
        pos_b[0] = 0.48;
        pos_b[1] = 0.36;
        pos_b[2] = 0.78;
        pos_b[4] = 0.16;
        assert!(matches!(
            apply_feedback_to_shared(&shared, "hey_quack", true, norm(pos_b)),
            Some(AdaptationOutcome::Updated { .. })
        ));
        let (_, disk_history) = load_qwake_with_history(&persist_path).unwrap();
        assert_eq!(disk_history.last_max_neg_margin, None);
        assert_eq!(shared.adaptation_stats().adapt_max_neg_margin, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn stale_feedback_after_delete_or_reenroll_reload_never_resurrects_adapted_file() {
        let dims = 64;
        let norm = |mut v: Vec<f32>| -> Vec<f32> {
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            for x in &mut v {
                *x /= n + 1e-8;
            }
            v
        };
        let mut w_base = vec![0.0f32; dims];
        w_base[0] = 2.0;
        w_base[1] = 2.0;
        let base_v1 = WhisperPhraseProbe {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            language_hint: Some("en".into()),
            dims,
            n_bins: 5,
            win_mel_frames: 100,
            threshold: 0.60,
            media_delta: 0.10,
            sens_delta: 0.25,
            bias: -0.50,
            weights: w_base.clone(),
        };
        let mut w_base_v2 = w_base;
        w_base_v2[2] = 0.25;
        let base_v2 = WhisperPhraseProbe {
            weights: w_base_v2,
            ..base_v1.clone()
        };

        let dir = std::env::temp_dir().join(format!(
            "quack-ww-stale-resurrect-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let base_path = dir.join("hey_quack.qwake");
        let persist_path = dir.join("hey_quack.adapted.qwake");
        let neg_fifo = dir.join("neg.fifo");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&neg_fifo)
                .status()
                .unwrap()
                .success()
        );
        fs::write(&base_path, base_v1.to_bytes().unwrap()).unwrap();

        let spec = WakeSlotSpec {
            meta: crate::engine::WakeModelMeta {
                id: "hey_quack".into(),
                phrase: "Hey Quack".into(),
                engine: WakeEngineKind::WhisperWake,
                path: base_path.clone(),
                cluster_paths: vec![base_path.clone(), persist_path.clone()],
                language_hint: Some("en".into()),
                user_recorded: false,
                voice_clusters: 0,
                read_only: true,
            },
            detector_cfg: crate::DetectorConfig::default(),
            sensitivity: WakeSensitivityLevel::Normal,
        };
        let make_pos = |extra_idx: usize, a: f32, b: f32, c: f32, d: f32| -> Vec<f32> {
            let mut v = vec![0.0f32; dims];
            v[0] = a;
            v[1] = b;
            v[2] = c;
            v[extra_idx] = d;
            norm(v)
        };
        let pos_0 = make_pos(4, 0.45, 0.35, 0.82, 0.0);
        let pos_1 = make_pos(4, 0.48, 0.36, 0.78, 0.16);
        let pos_2 = make_pos(5, 0.44, 0.38, 0.79, 0.17);
        let pos_3 = make_pos(6, 0.46, 0.37, 0.78, 0.18);

        // Seed 3 persisted positives first without the blocking FIFO.
        let seed_shared = SharedWhisperWakeState::new(
            vec![build_probe_slot_from_spec(&spec, false).unwrap()],
            None,
        );
        for emb in [pos_0, pos_1, pos_2] {
            assert!(matches!(
                apply_feedback_to_shared(&seed_shared, "hey_quack", true, emb),
                Some(AdaptationOutcome::Updated { .. })
            ));
        }
        assert!(persist_path.exists());

        // Case 1: In-flight feedback worker blocks on `neg_fifo` while user deletes the adapted
        // file and hot-reloads the same base. Old worker must abort without resurrecting disk/mem.
        let shared_reset = SharedWhisperWakeState::new(
            vec![build_probe_slot_from_spec(&spec, false).unwrap()],
            Some(neg_fifo.clone()),
        );
        assert_eq!(shared_reset.adaptation_stats().adapt_pos, 3);
        let mut neg_v = vec![0.0f32; dims];
        neg_v[8] = 1.0;
        let bank_bytes = NegativeEmbeddingBank::from_embeddings(&[neg_v])
            .unwrap()
            .to_bytes();

        std::thread::scope(|scope| {
            let stale_worker = scope.spawn(|| {
                apply_feedback_to_shared(&shared_reset, "hey_quack", true, pos_3.clone())
            });
            let mut writer = fs::File::create(&neg_fifo).unwrap();
            fs::remove_file(&persist_path).unwrap();
            assert!(reload_slots_into_shared(
                &shared_reset,
                std::slice::from_ref(&spec)
            ));
            assert_eq!(shared_reset.adaptation_stats().adapt_pos, 0);
            std::io::Write::write_all(&mut writer, &bank_bytes).unwrap();
            drop(writer);
            assert!(
                stale_worker.join().unwrap().is_none(),
                "stale feedback worker must abort after reset reload"
            );
        });
        assert!(
            !persist_path.exists(),
            "stale feedback worker must not resurrect deleted adapted file"
        );
        assert_eq!(shared_reset.adaptation_stats().adapt_pos, 0);

        // Case 2: Re-enrollment replaces base_v1 with base_v2 and deletes adapted file while a
        // stale worker for base_v1 is paused on `neg_fifo`. Must not write base_v1 adaptation.
        let shared_reenroll = SharedWhisperWakeState::new(
            vec![build_probe_slot_from_spec(&spec, false).unwrap()],
            Some(neg_fifo.clone()),
        );
        std::thread::scope(|scope| {
            let stale_worker = scope.spawn(|| {
                apply_feedback_to_shared(&shared_reenroll, "hey_quack", true, pos_3.clone())
            });
            let mut writer = fs::File::create(&neg_fifo).unwrap();
            fs::write(&base_path, base_v2.to_bytes().unwrap()).unwrap();
            assert!(reload_slots_into_shared(
                &shared_reenroll,
                std::slice::from_ref(&spec)
            ));
            std::io::Write::write_all(&mut writer, &bank_bytes).unwrap();
            drop(writer);
            assert!(
                stale_worker.join().unwrap().is_none(),
                "stale feedback worker must abort after re-enrollment reload"
            );
        });
        assert!(
            !persist_path.exists(),
            "stale feedback worker must not write base_v1 adaptation onto base_v2 persist_path"
        );
        assert_eq!(
            shared_reenroll.slots.read().unwrap()[0].base.weights,
            base_v2.weights
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn switching_wake_word_off_preserves_adapted_file_and_fingerprint_blocks_stale_v1() {
        let dims = 64;
        let norm = |mut v: Vec<f32>| -> Vec<f32> {
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            for x in &mut v {
                *x /= n + 1e-8;
            }
            v
        };
        let mut w_v1 = vec![0.0f32; dims];
        w_v1[0] = 2.0;
        w_v1[1] = 2.0;
        let base_v1 = WhisperPhraseProbe {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            language_hint: Some("en".into()),
            dims,
            n_bins: 5,
            win_mel_frames: 100,
            threshold: 0.60,
            media_delta: 0.10,
            sens_delta: 0.25,
            bias: -0.50,
            weights: w_v1.clone(),
        };
        let mut w_v2 = w_v1.clone();
        w_v2[2] = 0.25;
        let base_v2 = WhisperPhraseProbe {
            weights: w_v2,
            ..base_v1.clone()
        };
        let mut w_other = vec![0.0f32; dims];
        w_other[3] = 2.0;
        w_other[4] = 2.0;
        let other_base = WhisperPhraseProbe {
            id: "computer".into(),
            phrase: "Computer".into(),
            weights: w_other,
            ..base_v1.clone()
        };

        let dir = std::env::temp_dir().join(format!(
            "quack-ww-toggle-fp-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let base_path = dir.join("hey_quack.qwake");
        let persist_path = dir.join("hey_quack.adapted.qwake");
        let other_fifo = dir.join("computer.qwake");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&other_fifo)
                .status()
                .unwrap()
                .success()
        );
        fs::write(&base_path, base_v1.to_bytes().unwrap()).unwrap();

        let quack_spec = WakeSlotSpec {
            meta: crate::engine::WakeModelMeta {
                id: "hey_quack".into(),
                phrase: "Hey Quack".into(),
                engine: WakeEngineKind::WhisperWake,
                path: base_path.clone(),
                cluster_paths: vec![base_path.clone(), persist_path.clone()],
                language_hint: Some("en".into()),
                user_recorded: false,
                voice_clusters: 0,
                read_only: true,
            },
            detector_cfg: crate::DetectorConfig::default(),
            sensitivity: WakeSensitivityLevel::Normal,
        };
        let other_spec = WakeSlotSpec {
            meta: crate::engine::WakeModelMeta {
                id: "computer".into(),
                phrase: "Computer".into(),
                engine: WakeEngineKind::WhisperWake,
                path: other_fifo.clone(),
                cluster_paths: vec![other_fifo.clone()],
                language_hint: Some("en".into()),
                user_recorded: false,
                voice_clusters: 0,
                read_only: true,
            },
            detector_cfg: crate::DetectorConfig::default(),
            sensitivity: WakeSensitivityLevel::Normal,
        };
        let mut pos_v = vec![0.0f32; dims];
        pos_v[0] = 0.45;
        pos_v[1] = 0.35;
        pos_v[2] = 0.82;
        let pos_0 = norm(pos_v);

        // 1. Toggling off / switching away from `hey_quack` while its feedback commits concurrently
        //    must NOT delete `hey_quack.adapted.qwake` because `hey_quack.qwake` is still on disk.
        let shared = SharedWhisperWakeState::new(
            vec![build_probe_slot_from_spec(&quack_spec, false).unwrap()],
            None,
        );
        let epoch_before_switch = shared.reload_epoch.load(Ordering::Acquire);
        std::thread::scope(|scope| {
            let switch =
                scope.spawn(|| reload_slots_into_shared(&shared, std::slice::from_ref(&other_spec)));
            let mut writer = fs::File::create(&other_fifo).unwrap();
            assert!(matches!(
                apply_feedback_to_shared_at_epoch(
                    &shared,
                    "hey_quack",
                    true,
                    pos_0.clone(),
                    Some(epoch_before_switch),
                ),
                Some(AdaptationOutcome::Updated { .. })
            ));
            std::io::Write::write_all(&mut writer, &other_base.to_bytes().unwrap()).unwrap();
            drop(writer);
            assert!(switch.join().unwrap());
        });
        assert!(
            persist_path.exists(),
            "switching away from a wake word must preserve its persisted adaptation file"
        );

        // 2. A stale trigger captured before reload cannot cross into a newer enrollment epoch.
        assert!(
            apply_feedback_to_shared_at_epoch(
                &shared,
                "hey_quack",
                true,
                pos_0.clone(),
                Some(epoch_before_switch),
            )
            .is_none(),
            "queued feedback from a prior reload epoch must abort"
        );

        // 3. Re-enrolling with base_v2 rejects and purges any base_v1 adapted file via base_fingerprint.
        fs::write(&base_path, base_v2.to_bytes().unwrap()).unwrap();
        let loaded_v2 =
            load_validated_adapted_probe(&base_v2, Some(&persist_path), Some(&base_path));
        assert!(
            !loaded_v2.is_adapted && loaded_v2.history.pos_embs.is_empty(),
            "base_v2 must never load a base_v1 adapted file"
        );
        assert!(
            !persist_path.exists(),
            "mismatched base_v1 adapted file must be purged on load"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_v1_adapted_qwake_without_history_loads_cleanly_with_zero_counts() {
        let dims = 64;
        let mut w_base = vec![0.0f32; dims];
        w_base[0] = 2.0;
        w_base[1] = 2.0;
        let base = WhisperPhraseProbe {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            language_hint: None,
            dims,
            n_bins: 5,
            win_mel_frames: 100,
            threshold: 0.60,
            media_delta: 0.10,
            sens_delta: 0.25,
            bias: -0.50,
            weights: w_base,
        };
        let mut pos_v = vec![0.0f32; dims];
        pos_v[0] = 0.45;
        pos_v[1] = 0.35;
        pos_v[2] = 0.82;
        let n = pos_v.iter().map(|x| x * x).sum::<f32>().sqrt();
        for x in &mut pos_v {
            *x /= n + 1e-8;
        }
        let (adapted, outcome) = adapt_probe_online(&base, &[pos_v], &[], None).unwrap();
        assert!(matches!(outcome, AdaptationOutcome::Updated { .. }));

        let dir = std::env::temp_dir().join(format!(
            "quack-ww-legacy-v1-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let presets_dir = dir.join("presets");
        let adapted_dir = dir.join("whisper-adapted");
        fs::create_dir_all(&presets_dir).unwrap();
        fs::create_dir_all(&adapted_dir).unwrap();
        let base_path = presets_dir.join("hey_quack.qwake");
        let persist_path = adapted_dir.join("hey_quack.qwake");
        base.save_atomic(&base_path).unwrap();
        // Write legacy v1 QWK1 adapted probe lacking embedded history trailer.
        adapted.save_atomic(&persist_path).unwrap();

        let loaded = load_validated_adapted_probe(&base, Some(&persist_path), Some(&base_path));
        assert!(loaded.is_adapted, "legacy v1 adapted probe must remain active");
        assert_eq!(loaded.probe, adapted);
        assert!(loaded.history.pos_embs.is_empty());
        assert!(loaded.history.fp_embs.is_empty());
        assert_eq!(loaded.history.last_max_neg_margin, None);

        let spec = WakeSlotSpec {
            meta: crate::engine::WakeModelMeta {
                id: "hey_quack".into(),
                phrase: "Hey Quack".into(),
                engine: WakeEngineKind::WhisperWake,
                path: dir.join("tiny-encoder.int8.onnx"),
                cluster_paths: vec![base_path, persist_path],
                language_hint: None,
                user_recorded: false,
                voice_clusters: 0,
                read_only: true,
            },
            detector_cfg: crate::DetectorConfig::default(),
            sensitivity: WakeSensitivityLevel::Normal,
        };
        let slot = build_probe_slot_from_spec(&spec, false).unwrap();
        let shared = SharedWhisperWakeState::new(vec![slot], None);
        let stats = shared.adaptation_stats();
        assert_eq!(stats.adapt_pos, 0);
        assert_eq!(stats.adapt_fp, 0);
        assert_eq!(stats.adapt_max_neg_margin, None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_persisted_adaptation_embeddings_are_sanitized_safely_on_load() {
        let dims = 64;
        let mut w_base = vec![0.0f32; dims];
        w_base[0] = 2.0;
        w_base[1] = 2.0;
        let base = WhisperPhraseProbe {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            language_hint: None,
            dims,
            n_bins: 5,
            win_mel_frames: 100,
            threshold: 0.60,
            media_delta: 0.10,
            sens_delta: 0.25,
            bias: -0.50,
            weights: w_base,
        };
        let valid_pos_1 = vec![0.125f32; dims];
        let valid_pos_2 = vec![-0.125f32; dims];
        let valid_fp_1 = vec![0.0625f32; dims];
        let wrong_dim_short = vec![0.1f32; dims / 2];
        let wrong_dim_long = vec![0.1f32; dims + 16];
        let mut nan_emb = vec![0.1f32; dims];
        nan_emb[7] = f32::NAN;
        let mut inf_emb = vec![0.1f32; dims];
        inf_emb[3] = f32::INFINITY;
        let mut neg_inf_emb = vec![0.1f32; dims];
        neg_inf_emb[11] = f32::NEG_INFINITY;

        let dir = std::env::temp_dir().join(format!(
            "quack-ww-sanitize-history-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let persist_path = dir.join("hey_quack.qwake");

        // 1. Mixed valid + wrong-dim + NaN/Inf embeddings + non-finite margin -> only valid entries survive.
        let raw_bytes = encode_raw_v2_for_test(
            &base,
            f32::INFINITY,
            &[
                valid_pos_1.clone(),
                wrong_dim_short,
                nan_emb,
                inf_emb,
                valid_pos_2.clone(),
            ],
            &[wrong_dim_long, neg_inf_emb, valid_fp_1.clone()],
        );
        fs::write(&persist_path, &raw_bytes).unwrap();

        let loaded = load_validated_adapted_probe(&base, Some(&persist_path), None);
        assert!(loaded.is_adapted, "valid probe with sanitized history must load cleanly");
        assert_eq!(loaded.history.pos_embs, vec![valid_pos_1, valid_pos_2]);
        assert_eq!(loaded.history.fp_embs, vec![valid_fp_1]);
        assert_eq!(loaded.history.last_max_neg_margin, None);

        // 2. Oversized valid history is capped to MAX_ADAPT_POSITIVES / MAX_ADAPT_FALSE_WAKES (newest kept).
        let many_pos: Vec<Vec<f32>> = (0..(MAX_ADAPT_POSITIVES + 5))
            .map(|i| vec![(i as f32) * 0.01; dims])
            .collect();
        let many_fp: Vec<Vec<f32>> = (0..(MAX_ADAPT_FALSE_WAKES + 3))
            .map(|i| vec![-(i as f32) * 0.01; dims])
            .collect();
        let over_cap_bytes = encode_raw_v2_for_test(&base, 0.75, &many_pos, &many_fp);
        fs::write(&persist_path, &over_cap_bytes).unwrap();
        let capped = load_validated_adapted_probe(&base, Some(&persist_path), None);
        assert!(capped.is_adapted);
        assert_eq!(capped.history.pos_embs.len(), MAX_ADAPT_POSITIVES);
        assert_eq!(capped.history.pos_embs.as_slice(), &many_pos[5..]);
        assert_eq!(capped.history.fp_embs.len(), MAX_ADAPT_FALSE_WAKES);
        assert_eq!(capped.history.fp_embs.as_slice(), &many_fp[3..]);
        assert_eq!(capped.history.last_max_neg_margin, Some(0.75));

        // 3. Truncated v2 history trailer (valid checksum) degrades gracefully to empty history without crashing.
        let mut truncated = base
            .encode_qwake_prefix(QWAKE_VERSION_ADAPTED, 4)
            .unwrap();
        truncated.extend_from_slice(&[1, 2, 3, 4]);
        let csum = fnv1a_64(&truncated);
        truncated.extend_from_slice(&csum.to_le_bytes());
        fs::write(&persist_path, &truncated).unwrap();
        let degraded = load_validated_adapted_probe(&base, Some(&persist_path), None);
        assert!(degraded.is_adapted);
        assert!(degraded.history.pos_embs.is_empty());
        assert!(degraded.history.fp_embs.is_empty());
        assert_eq!(degraded.history.last_max_neg_margin, None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_phrase_id_is_stable_and_collision_free() {
        assert_eq!(custom_phrase_id("Hello Computer"), "phrase_hello_computer");
        assert_eq!(custom_phrase_id("  hello   computer "), "phrase_hello_computer");
        assert_ne!(
            custom_phrase_id("good morning"),
            custom_phrase_id("good-morning")
        );
        let he = custom_phrase_id("שלום קוואק");
        let ru = custom_phrase_id("Привет Квак");
        assert!(he.starts_with("phrase_"));
        assert!(ru.starts_with("phrase_"));
        assert_ne!(he, ru);
    }

    #[test]
    fn near_miss_log_includes_media_flag_in_kv_and_message() {
        use std::sync::{Mutex as StdMutex, OnceLock};

        #[derive(Debug, Clone)]
        struct CapturedLog {
            msg: String,
            kvs: Vec<(String, String)>,
        }

        struct CaptureLogger;
        static CAPTURED: OnceLock<StdMutex<Vec<CapturedLog>>> = OnceLock::new();
        static LOGGER: CaptureLogger = CaptureLogger;

        struct KvCollect(Vec<(String, String)>);
        impl<'kvs> log::kv::VisitSource<'kvs> for KvCollect {
            fn visit_pair(
                &mut self,
                key: log::kv::Key<'kvs>,
                value: log::kv::Value<'kvs>,
            ) -> Result<(), log::kv::Error> {
                self.0.push((key.as_str().to_string(), value.to_string()));
                Ok(())
            }
        }

        impl log::Log for CaptureLogger {
            fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
                metadata.level() <= log::Level::Info
            }
            fn log(&self, record: &log::Record<'_>) {
                if !self.enabled(record.metadata()) {
                    return;
                }
                let mut collector = KvCollect(Vec::new());
                let _ = record.key_values().visit(&mut collector);
                let store = CAPTURED.get_or_init(|| StdMutex::new(Vec::new()));
                if let Ok(mut g) = store.lock() {
                    g.push(CapturedLog {
                        msg: record.args().to_string(),
                        kvs: collector.0,
                    });
                }
            }
            fn flush(&self) {}
        }

        let _ = log::set_logger(&LOGGER);
        log::set_max_level(log::LevelFilter::Info);
        let store = CAPTURED.get_or_init(|| StdMutex::new(Vec::new()));
        store.lock().unwrap().clear();

        log_whisper_wake_near_miss("hey_quack", 0.512, 0.543, true);
        log_whisper_wake_near_miss("my_private_phrase", 0.490, 0.520, false);

        let logs: Vec<CapturedLog> = store
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.msg.contains("(whisper_wake): near miss"))
            .cloned()
            .collect();
        assert_eq!(logs.len(), 2, "expected 2 near-miss logs, got {logs:?}");

        assert!(
            logs[0].msg.contains("media=true"),
            "expected media=true in text log: {}",
            logs[0].msg
        );
        assert!(
            logs[0]
                .kvs
                .iter()
                .any(|(k, v)| k == "media" && v == "true"),
            "expected structured kv media=true, got {:?}",
            logs[0].kvs
        );
        assert!(
            logs[0]
                .kvs
                .iter()
                .any(|(k, v)| k == "event" && v == "whisper_wake_near_miss"),
            "expected structured kv event=whisper_wake_near_miss, got {:?}",
            logs[0].kvs
        );

        assert!(
            logs[1].msg.contains("media=false"),
            "expected media=false in text log: {}",
            logs[1].msg
        );
        assert!(
            logs[1].msg.contains("custom_phrase") && !logs[1].msg.contains("my_private_phrase"),
            "custom phrase must stay redacted in near-miss log: {}",
            logs[1].msg
        );
        assert!(
            logs[1]
                .kvs
                .iter()
                .any(|(k, v)| k == "media" && v == "false"),
            "expected structured kv media=false, got {:?}",
            logs[1].kvs
        );
    }

    #[test]
    fn ort_session_disables_spinning_and_meters_pool_cpu() {
        let enc_path = std::env::var("QUACK_WHISPER_WAKE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/wake-pack"))
            .join("tiny-encoder.int8.onnx");
        let ort_lib = std::env::var("QUACK_ORT_LIB")
            .ok()
            .map(PathBuf::from)
            .filter(|p| p.is_file())
            .or_else(|| {
                let p = PathBuf::from("/ort-lib/libonnxruntime.so");
                p.is_file().then_some(p)
            });
        if !enc_path.is_file() || ort_lib.is_none() {
            eprintln!(
                "skipping live ORT spin/pool test (encoder={} ort={:?})",
                enc_path.display(),
                ort_lib
            );
            return;
        }
        let ort_lib = ort_lib.unwrap();

        let (tx, rx) = mpsc::channel();
        let handle = std::thread::Builder::new()
            .name("wake-ort-test".into())
            .spawn(move || {
                let mut meter = crate::cpu::PoolCpuMeter::new("wake-ort-test");
                meter.bind_worker_thread();
                let mut session = OrtSession::open(&enc_path, Some(&ort_lib), 4)
                    .expect("open ORT session with allow_spinning=0");
                let mut mel = vec![0.0f32; 80 * 120];
                for (i, v) in mel.iter_mut().enumerate() {
                    *v = ((i % 97) as f32 - 48.0) * 0.02;
                }
                let mut hidden = Vec::with_capacity(64 * WHISPER_HIDDEN_DIMS);
                // Warmup + baseline.
                let _ = session
                    .run_whisper_enc(&mel, 120, &mut hidden)
                    .expect("warmup ORT run");
                std::thread::sleep(Duration::from_millis(100));
                let _ = meter.sample_from_worker();
                let base_w = meter.worker_cpu_s();
                let base_p = meter.pool_cpu_s();

                for i in 0..8usize {
                    mel[0] = i as f32 * 0.01;
                    let (te, dims) = session
                        .run_whisper_enc(&mel, 120, &mut hidden)
                        .expect("ORT run");
                    assert_eq!(te, 60);
                    assert_eq!(dims, WHISPER_HIDDEN_DIMS);
                    std::thread::sleep(Duration::from_millis(120));
                }
                std::thread::sleep(Duration::from_millis(250));
                let _ = meter.sample_from_worker();
                let worker_s = (meter.worker_cpu_s() - base_w).max(0.0);
                let pool_s = (meter.pool_cpu_s() - base_p).max(0.0);
                tx.send((worker_s, pool_s)).unwrap();
            })
            .unwrap();
        handle.join().unwrap();
        let (worker_s, pool_s) = rx.recv().unwrap();
        let ratio = if worker_s > 1e-4 {
            pool_s / worker_s
        } else {
            0.0
        };
        eprintln!(
            "ORT allow_spinning=0 regression: worker={:.2}ms pool={:.2}ms total={:.2}ms pool/worker={:.2}x",
            worker_s * 1000.0,
            pool_s * 1000.0,
            (worker_s + pool_s) * 1000.0,
            ratio
        );
        assert!(worker_s > 0.0, "worker CPU must be > 0");
        // Without allow_spinning=0, pool/worker ratio is ~8x-10x on ARM64 Linux.
        assert!(
            ratio < 3.5,
            "ORT pool/worker CPU ratio must collapse well below spinning baseline (~8-10x), got {ratio:.2}x (worker={:.2}ms, pool={:.2}ms)",
            worker_s * 1000.0,
            pool_s * 1000.0
        );
    }

    #[test]
    #[ignore = "requires QUACK_WHISPER_WAKE_DIR pointing at built WhisperWake pack + libonnxruntime"]
    fn real_audio_whisper_wake_end_to_end_parity() {
        let dir = PathBuf::from(
            std::env::var("QUACK_WHISPER_WAKE_DIR")
                .expect("set QUACK_WHISPER_WAKE_DIR to built whisper-wake pack"),
        );
        let enc_path = dir.join("tiny-encoder.int8.onnx");
        let ort_lib = std::env::var("QUACK_ORT_LIB").ok().map(PathBuf::from);
        let mut eval = WhisperWakeSyncEvaluator::open(&enc_path, ort_lib.as_deref(), 4)
            .expect("open Whisper-tiny encoder ONNX session");

        let pack = WhisperWakePack {
            dir: dir.clone(),
            encoder_path: enc_path,
            neg_bank_path: Some(dir.join("neg_bank.qnb1")).filter(|p| p.is_file()),
            presets_dir: dir.join("presets"),
            adapted_dir: None,
        };
        let probes: Vec<WhisperPhraseProbe> =
            pack.list_presets().into_iter().map(|(_, p)| p).collect();
        assert!(!probes.is_empty(), "expected compiled .qwake presets in {}", dir.display());

        // 1. Built-in repo positive WAVs ("Okay Alfred"): English speakers (`amy`, `lessac`, unseen
        //    Piper voices) must hit `okay_alfred` cleanly; Italian-voice `paola` (which drops
        //    `/fɹ/` -> `/s/`) must still rank `okay_alfred` #1 with zero cross-phrase FPs.
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        if let Some(alfred_idx) = probes.iter().position(|p| p.id == "okay_alfred") {
            for (wav_rel, require_hit) in [
                ("fixtures/alfred/amy_okay_alfred.wav", true),
                ("fixtures/alfred/lessac_okay_alfred.wav", true),
                ("fixtures/alfred/paola_okay_alfred.wav", false),
            ] {
                let pcm = crate::wav::read_16k(&root.join(wav_rel), Some(0)).unwrap();
                let scores = eval
                    .score_probes(&pcm, &probes, WakeSensitivityLevel::Normal, false)
                    .expect("whisper_wake score");
                let (_, sc, thr, _, _) = &scores[alfred_idx];
                eprintln!("RUST WHISPER_WAKE POS [{wav_rel}]: okay_alfred={sc:.3} (thr={thr:.3})");
                if require_hit {
                    assert!(
                        sc >= thr,
                        "{wav_rel}: expected okay_alfred hit ({sc:.3} >= {thr:.3})"
                    );
                }
                for (i, (id, other_sc, other_thr, _, _)) in scores.iter().enumerate() {
                    if i != alfred_idx {
                        assert!(
                            sc > other_sc,
                            "{wav_rel}: expected okay_alfred ({sc:.3}) to outrank {id} ({other_sc:.3})"
                        );
                        assert!(
                            other_sc < other_thr,
                            "{wav_rel}: unexpected cross-phrase FP on {id} ({other_sc:.3} >= {other_thr:.3})"
                        );
                    }
                }
            }
        }

        // 2. Repo negative WAVs: zero false accepts across ALL compiled probes.
        let neg_dir = root.join("fixtures/negatives");
        if neg_dir.is_dir() {
            for entry in fs::read_dir(&neg_dir).unwrap().flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) != Some("wav") {
                    continue;
                }
                let pcm = crate::wav::read_16k(&p, Some(0)).unwrap();
                let mut off = 0usize;
                while off < pcm.len() {
                    let end = (off + WHISPER_WAKE_WINDOW_SAMPLES).min(pcm.len());
                    let win = &pcm[off..end];
                    if win.len() >= 8_000 {
                        let scores = eval
                            .score_probes(win, &probes, WakeSensitivityLevel::Normal, false)
                            .expect("whisper_wake neg");
                        for (id, sc, thr, _, _) in scores {
                            assert!(
                                sc < thr,
                                "negative {} window [{off}..{end}] false-triggered {id} ({sc:.3} >= {thr:.3})",
                                p.display()
                            );
                        }
                    }
                    if end == pcm.len() {
                        break;
                    }
                    off += 9_600;
                }
            }
        }

        // 3. Optional extra unseen-accent / multilingual / noisy WAVs (`QUACK_WHISPER_EXTRA_WAVS_DIR`).
        if let Ok(extra_dir) = std::env::var("QUACK_WHISPER_EXTRA_WAVS_DIR") {
            let mut entries: Vec<PathBuf> = fs::read_dir(&extra_dir)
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
                    .score_probes(&pcm, &probes, WakeSensitivityLevel::Normal, false)
                    .expect("whisper_wake extra");
                if let Some(rest) = fname.strip_prefix("pos__") {
                    let target_id = rest.split("__").next().unwrap_or("");
                    if let Some((_, sc, thr, _, _)) = scores.iter().find(|(id, ..)| id == target_id)
                    {
                        eprintln!("RUST WHISPER_WAKE EXTRA POS [{fname}]: {target_id}={sc:.3} (thr={thr:.3})");
                        assert!(
                            sc >= thr,
                            "expected {target_id} hit on {fname} ({sc:.3} >= {thr:.3})"
                        );
                    }
                } else if fname.starts_with("neg__") {
                    for (id, sc, thr, _, _) in &scores {
                        assert!(
                            sc < thr,
                            "negative {fname} false-triggered {id} ({sc:.3} >= {thr:.3})"
                        );
                    }
                    let max_sc = scores.iter().map(|(_, s, ..)| *s).fold(f32::NEG_INFINITY, f32::max);
                    eprintln!("RUST WHISPER_WAKE EXTRA NEG [{fname}]: max_score={max_sc:.3} (0 FP)");
                }
            }
        }
    }

    #[test]
    fn chatter_eval_hop_backoff_halves_sustained_low_score_evals_and_restores_on_pause_or_near_miss()
    {
        let mut hop = ChatterEvalHopController::default();
        let frame = 320usize; // 20 ms @ 16 kHz
        let mut at = 0u64;

        // (a) Onset & <= 2.5 s (125 x 20 ms = 40,000 samples) run at full 200 ms hop.
        let mut onset_dispatches = 0usize;
        let mut since_eval = 0usize;
        for _ in 0..125 {
            at += frame as u64;
            since_eval += frame;
            hop.on_audio(true, frame);
            assert_eq!(hop.current_hop_samples(at), EVAL_HOP_SAMPLES);
            if since_eval >= hop.current_hop_samples(at) {
                onset_dispatches += 1;
                since_eval = 0;
                hop.on_eval_result(at, -0.45);
            }
        }
        assert_eq!(
            onset_dispatches, 12,
            "2.5 s continuous speech at 200 ms hop must dispatch 12 evals"
        );

        // (b) Next 4.0 s (200 x 20 ms) of continuous low-score chatter backs off to 400 ms hop,
        //     cutting eval frequency in half (10 evals vs 20 evals at 200 ms).
        let mut chatter_dispatches = 0usize;
        since_eval = 0;
        for _ in 0..200 {
            at += frame as u64;
            since_eval += frame;
            hop.on_audio(true, frame);
            assert_eq!(
                hop.current_hop_samples(at),
                SUSTAINED_CHATTER_EVAL_HOP_SAMPLES
            );
            if since_eval >= hop.current_hop_samples(at) {
                chatter_dispatches += 1;
                since_eval = 0;
                hop.on_eval_result(at, -0.35);
            }
        }
        assert_eq!(
            chatter_dispatches, 10,
            "4.0 s sustained low-score chatter must halve evals to 10 (400 ms hop)"
        );

        // (c1) Near-miss (`score >= threshold - 0.15`, i.e. margin = -0.12) immediately restores
        //      200 ms hop for 1.5 s (24,000 samples), then gracefully returns to 400 ms if quiet.
        hop.on_eval_result(at, -0.12);
        assert_eq!(hop.current_hop_samples(at), EVAL_HOP_SAMPLES);
        assert_eq!(
            hop.current_hop_samples(at + HOP_BACKOFF_NEAR_MISS_HOLD_SAMPLES - 1),
            EVAL_HOP_SAMPLES
        );
        assert_eq!(
            hop.current_hop_samples(at + HOP_BACKOFF_NEAR_MISS_HOLD_SAMPLES),
            SUSTAINED_CHATTER_EVAL_HOP_SAMPLES
        );

        // (c2) Any silence gap (`speech_active == false`) immediately restores 200 ms hop for the
        //      next utterance's onset.
        at += HOP_BACKOFF_NEAR_MISS_HOLD_SAMPLES;
        assert_eq!(
            hop.current_hop_samples(at),
            SUSTAINED_CHATTER_EVAL_HOP_SAMPLES
        );
        hop.on_audio(false, frame);
        at += frame as u64;
        hop.on_audio(true, frame);
        at += frame as u64;
        assert_eq!(hop.current_hop_samples(at), EVAL_HOP_SAMPLES);
    }

    #[test]
    fn whisper_speech_dispatch_gate_bridges_160ms_media_dip_and_suppresses_steady_bleed() {
        let frame = 320usize; // 20 ms @ 16 kHz

        // 1. Media playing: "Hey" (240 ms = 12 frames) -> 160 ms AEC3 dip (8 frames inactive) ->
        //    "Quack" (260 ms = 13 frames) -> 140 ms trailing silence must preserve burst credit
        //    across the 160 ms dip and dispatch both periodic and tail evaluations.
        let mut media_gate = WhisperSpeechDispatchGate::default();
        let mut at = 0u64;
        let mut media_dispatches = 0usize;
        for _ in 0..12 {
            at += frame as u64;
            if media_gate.step(true, frame, at, true, -32.0, |_| true) {
                media_dispatches += 1;
            }
        }
        assert_eq!(media_dispatches, 0, "240 ms 'Hey' alone is below 350 ms burst floor");
        for _ in 0..8 {
            at += frame as u64;
            if media_gate.step(false, frame, at, true, -36.5, |_| true) {
                media_dispatches += 1;
            }
        }
        assert_eq!(media_dispatches, 0, "160 ms AEC3 dip must not dispatch prematurely");
        for _ in 0..13 {
            at += frame as u64;
            if media_gate.step(true, frame, at, true, -33.0, |_| true) {
                media_dispatches += 1;
            }
        }
        assert!(
            media_dispatches >= 1,
            "'Quack' after 160 ms media dip must carry over 'Hey' burst credit and dispatch, got {media_dispatches}"
        );
        let before_tail = media_dispatches;
        for _ in 0..7 {
            at += frame as u64;
            if media_gate.step(false, frame, at, true, -36.5, |_| true) {
                media_dispatches += 1;
            }
        }
        assert_eq!(
            media_dispatches,
            before_tail + 1,
            "post-speech tail eval must fire once after 'Quack' ends"
        );

        // 2. Pure steady music bleed (inactive gate for 10 s) and isolated 200 ms blips
        //    separated by >= 300 ms inactive bleed must dispatch 0 times.
        let mut bleed_gate = WhisperSpeechDispatchGate::default();
        let mut bleed_dispatches = 0usize;
        for _ in 0..500 {
            at += frame as u64;
            if bleed_gate.step(false, frame, at, true, -36.5, |_| true) {
                bleed_dispatches += 1;
            }
        }
        for _ in 0..3 {
            for _ in 0..10 {
                at += frame as u64;
                if bleed_gate.step(true, frame, at, true, -35.0, |_| true) {
                    bleed_dispatches += 1;
                }
            }
            for _ in 0..15 {
                at += frame as u64;
                if bleed_gate.step(false, frame, at, true, -36.5, |_| true) {
                    bleed_dispatches += 1;
                }
            }
        }
        assert_eq!(
            bleed_dispatches, 0,
            "pure steady bleed and isolated 200 ms blips separated by 300 ms must not dispatch ONNX"
        );

        // 3. Quiet mode preserves the 120 ms reset so short non-media glitches never accumulate.
        let mut quiet_gate = WhisperSpeechDispatchGate::default();
        let mut quiet_dispatches = 0usize;
        for _ in 0..12 {
            at += frame as u64;
            if quiet_gate.step(true, frame, at, false, -32.0, |_| true) {
                quiet_dispatches += 1;
            }
        }
        for _ in 0..8 {
            at += frame as u64;
            if quiet_gate.step(false, frame, at, false, -55.0, |_| true) {
                quiet_dispatches += 1;
            }
        }
        for _ in 0..13 {
            at += frame as u64;
            if quiet_gate.step(true, frame, at, false, -32.0, |_| true) {
                quiet_dispatches += 1;
            }
        }
        assert_eq!(
            quiet_dispatches, 0,
            "quiet mode must keep 120 ms reset on < 300 ms isolated bursts"
        );
    }

    #[test]
    fn chatter_eval_hop_caps_media_backoff_and_resets_on_foreground_onset_jump() {
        let mut hop = ChatterEvalHopController::default();
        let frame = 320usize;
        let mut at = 0u64;

        // Sustain 3.0 s (150 x 20 ms) of continuous -36 dBFS media bleed with low scores:
        // hop must cap at 250 ms (MEDIA_CHATTER_EVAL_HOP_SAMPLES), never backing off to 400 ms.
        for _ in 0..150 {
            at += frame as u64;
            hop.on_audio_with_media(true, frame, true, -36.0);
        }
        assert_eq!(
            hop.current_hop_samples_with_media(at, true),
            MEDIA_CHATTER_EVAL_HOP_SAMPLES,
            "media-active chatter hop must cap at 250 ms instead of 400 ms"
        );
        assert_eq!(
            hop.current_hop_samples_with_media(at, false),
            SUSTAINED_CHATTER_EVAL_HOP_SAMPLES,
            "non-media sustained chatter must keep full 400 ms backoff"
        );

        // Fresh foreground speech onset jump (+5.5 dB above -36 dBFS EMA) immediately snaps hop
        // back to 200 ms (EVAL_HOP_SAMPLES) so a 1.0 s "Hey Quack" peak is never skipped.
        at += frame as u64;
        hop.on_audio_with_media(true, frame, true, -30.5);
        assert_eq!(
            hop.current_hop_samples_with_media(at, true),
            EVAL_HOP_SAMPLES,
            "foreground onset energy jump over media bleed must immediately restore 200 ms hop"
        );
    }

    #[test]
    fn effective_threshold_with_bleed_omits_media_delta_when_aec_bleed_is_low() {
        let probe = WhisperPhraseProbe {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            language_hint: None,
            dims: 8,
            n_bins: 5,
            win_mel_frames: 100,
            threshold: 0.543,
            media_delta: 0.10,
            sens_delta: 0.15,
            bias: -0.20,
            weights: vec![0.5; 8],
        };
        let high_bleed_thr =
            probe.effective_threshold_with_bleed(WakeSensitivityLevel::Normal, true, false);
        let low_bleed_thr =
            probe.effective_threshold_with_bleed(WakeSensitivityLevel::Normal, true, true);
        assert!((high_bleed_thr - (0.543 + WHISPER_WAKE_MAX_MEDIA_DELTA)).abs() < 1e-6);
        assert!(
            (low_bleed_thr - 0.543).abs() < 1e-6,
            "low-bleed media (< -38 dBFS) must not stack +{WHISPER_WAKE_MAX_MEDIA_DELTA:.2}, got {low_bleed_thr:.3}"
        );
    }
}
