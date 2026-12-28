// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Hardware-agnostic acoustic probe heads stacked onto `WhisperWake`'s existing 12 MB MIT
//! `tiny-encoder.int8.onnx` backbone (zero extra encoder RAM or ONNX sessions):
//!
//! - **`.qturn` (`QTR1`, ~45 KB):** 3-class end-of-turn pause probe (`Incomplete` / `Complete` /
//!   `Noise`) evaluated on-demand once per confirmed speech pause (`100 ms` after local VAD EOS)
//!   so `ListeningAudioGate` bridges natural mid-thought pauses (`650–850 ms`) while leaving
//!   finished turns at `0 ms` added latency.
//! - **`.qcmd` (`QCM1`, ~216 KB):** Context-armed per-language reflex command bank (`Stop`,
//!   `Snooze`, `VolUp`, `VolDown` across EN / HE / RU) scored in `~0.04 ms` on the exact same
//!   temporal-pyramid embeddings already computed during `MicMode::Wake`.

use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::engine::WakeSensitivityLevel;
use crate::whisper_mel::fnv1a_64;
use crate::SAMPLE_RATE;

/// Maximum legal `.qturn` file size: 48-byte header + 3 × 16,384 × 4-byte weights + 8-byte checksum.
pub const QTURN_MAX_FILE_BYTES: usize = 48 + QTURN_NUM_CLASSES * 16_384 * 4 + 8;
/// Maximum legal `.qcmd` file size: 24-byte header + 64 × (24 + 64 + 16 + 16,384×4) + 8-byte checksum.
pub const QCMD_MAX_FILE_BYTES: usize = 24 + QCMD_MAX_ENTRIES * (24 + 64 + 16 + 16_384 * 4) + 8;
/// Maximum wait (`200 ms` @ 16 kHz) for a retained `.qturn` pause request when the worker is busy.
pub(crate) const QTURN_PENDING_MAX_SAMPLES: u64 = 3_200;

/// One bounded pending `.qturn` request retained when the async Whisper worker is busy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PendingTurnProbe {
    pub seq: u64,
    pub deadline_samples: u64,
}

fn read_bounded(path: &Path, max_bytes: usize) -> Result<Vec<u8>, String> {
    let f = fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    if let Ok(meta) = f.metadata()
        && meta.len() > max_bytes as u64
    {
        return Err(format!(
            "{} exceeds max allowed size ({} > {max_bytes} B)",
            path.display(),
            meta.len()
        ));
    }
    let mut buf = Vec::new();
    f.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if buf.len() > max_bytes {
        return Err(format!(
            "{} exceeds max allowed size (> {max_bytes} B)",
            path.display()
        ));
    }
    Ok(buf)
}

pub const QTURN_MAGIC: &[u8; 4] = b"QTR1";
pub const QTURN_VERSION: u32 = 1;
pub const QTURN_NUM_CLASSES: usize = 3;
pub const QTURN_MIN_HOLD_MS: u32 = 200;
pub const QTURN_MAX_HOLD_MS: u32 = 900;
pub const QTURN_DEFAULT_MAX_HOLD_MS: u32 = 700;

pub const QCMD_MAGIC: &[u8; 4] = b"QCM1";
pub const QCMD_VERSION: u32 = 1;
pub const QCMD_MAX_ENTRIES: usize = 64;

/// Per-command refractory after emitting a `.qcmd` reflex (`1.8 s` = `28,800` samples @ 16 kHz).
pub const WHISPER_QCMD_REFRACTORY_SAMPLES: u64 = 28_800;
/// Cap on the positive media threshold boost carried in `.qcmd` entries (`<= +0.25`).
pub const WHISPER_QCMD_MAX_MEDIA_DELTA: f32 = 0.25;
/// Cap on per-level sensitivity offset carried in `.qcmd` entries (`<= 0.50`).
pub const WHISPER_QCMD_MAX_SENS_DELTA: f32 = 0.50;

/// Canonical 3-way class predicted by [`WhisperTurnProbe`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnProbeLabel {
    /// Speaker paused mid-thought / trailing conjunction / continuation prosody.
    Incomplete = 0,
    /// Speaker finished the request with terminal prosody.
    Complete = 1,
    /// Non-speech / ambient room noise.
    Noise = 2,
}

impl TurnProbeLabel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Incomplete => "incomplete",
            Self::Complete => "complete",
            Self::Noise => "noise",
        }
    }
}

/// Zero-PII output of one on-demand `.qturn` pause evaluation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TurnProbeVerdict {
    pub label: TurnProbeLabel,
    pub p_incomplete: f32,
    pub p_complete: f32,
    pub p_noise: f32,
    /// `true` strictly when `p_incomplete >= hold_prob_threshold`,
    /// `p_incomplete - p_complete >= hold_margin`, and `p_incomplete >= p_noise`.
    pub should_hold: bool,
    /// Clamped bounded pause-hold duration in milliseconds (`200..=900 ms`).
    pub max_hold_ms: u32,
    pub at_samples: u64,
}

/// Compiled 3-class linear end-of-turn pause probe (`QTR1`, `~45 KB` on disk).
#[derive(Debug, Clone, PartialEq)]
pub struct WhisperTurnProbe {
    pub dims: usize,
    pub n_bins: usize,
    pub win_mel_frames: usize,
    pub hold_prob_threshold: f32,
    pub hold_margin: f32,
    pub max_hold_ms: u32,
    pub biases: [f32; QTURN_NUM_CLASSES],
    /// Row-major `[3 * dims]` weights (`0 = Incomplete`, `1 = Complete`, `2 = Noise`).
    pub weights: Vec<f32>,
}

impl WhisperTurnProbe {
    /// Scores one L2-normalized `dims`-element temporal-pyramid embedding (`windows.last()`).
    pub fn score_embedding(&self, emb: &[f32], at_samples: u64) -> Option<TurnProbeVerdict> {
        if emb.len() != self.dims || self.weights.len() != QTURN_NUM_CLASSES * self.dims {
            return None;
        }
        let mut logits = [0.0f64; QTURN_NUM_CLASSES];
        for (c, slot) in logits.iter_mut().enumerate() {
            let row = &self.weights[c * self.dims..(c + 1) * self.dims];
            let mut acc = self.biases[c] as f64;
            for (&w, &x) in row.iter().zip(emb.iter()) {
                acc += (w as f64) * (x as f64);
            }
            if !acc.is_finite() {
                return None;
            }
            *slot = acc;
        }
        let max_z = logits[0].max(logits[1]).max(logits[2]);
        let e0 = (logits[0] - max_z).exp();
        let e1 = (logits[1] - max_z).exp();
        let e2 = (logits[2] - max_z).exp();
        let denom = e0 + e1 + e2;
        if !denom.is_finite() || denom <= 0.0 {
            return None;
        }
        let p_inc = (e0 / denom) as f32;
        let p_comp = (e1 / denom) as f32;
        let p_noise = (e2 / denom) as f32;
        let label = if p_inc >= p_comp && p_inc >= p_noise {
            TurnProbeLabel::Incomplete
        } else if p_comp >= p_noise {
            TurnProbeLabel::Complete
        } else {
            TurnProbeLabel::Noise
        };
        let hold_thr = self.hold_prob_threshold.clamp(0.0, 1.0);
        let hold_margin = self.hold_margin.clamp(0.0, 1.0);
        let should_hold = p_inc >= hold_thr
            && (p_inc - p_comp) >= hold_margin
            && p_inc >= p_noise;
        let max_hold_ms = self.max_hold_ms.clamp(QTURN_MIN_HOLD_MS, QTURN_MAX_HOLD_MS);
        Some(TurnProbeVerdict {
            label,
            p_incomplete: p_inc,
            p_complete: p_comp,
            p_noise,
            should_hold,
            max_hold_ms,
            at_samples,
        })
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, String> {
        if self.dims == 0
            || self.dims > 16_384
            || self.n_bins == 0
            || self.n_bins > 16
            || self.win_mel_frames < 20
            || self.weights.len() != QTURN_NUM_CLASSES * self.dims
        {
            return Err(format!("invalid qturn geometry dims={}", self.dims));
        }
        if !self.hold_prob_threshold.is_finite()
            || !self.hold_margin.is_finite()
            || self.biases.iter().any(|b| !b.is_finite())
            || self.weights.iter().any(|w| !w.is_finite())
        {
            return Err("non-finite value in qturn probe".into());
        }
        let mut buf = Vec::with_capacity(48 + self.weights.len() * 4 + 8);
        buf.extend_from_slice(QTURN_MAGIC);
        buf.extend_from_slice(&QTURN_VERSION.to_le_bytes());
        buf.extend_from_slice(&(self.dims as u32).to_le_bytes());
        buf.extend_from_slice(&(self.n_bins as u32).to_le_bytes());
        buf.extend_from_slice(&(self.win_mel_frames as u32).to_le_bytes());
        buf.extend_from_slice(&(QTURN_NUM_CLASSES as u32).to_le_bytes());
        buf.extend_from_slice(&self.hold_prob_threshold.to_le_bytes());
        buf.extend_from_slice(&self.hold_margin.to_le_bytes());
        buf.extend_from_slice(&self.max_hold_ms.to_le_bytes());
        for &b in &self.biases {
            buf.extend_from_slice(&b.to_le_bytes());
        }
        for &w in &self.weights {
            buf.extend_from_slice(&w.to_le_bytes());
        }
        let csum = fnv1a_64(&buf);
        buf.extend_from_slice(&csum.to_le_bytes());
        Ok(buf)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < 56 || &bytes[0..4] != QTURN_MAGIC {
            return Err("invalid qturn header".into());
        }
        let body = &bytes[..bytes.len() - 8];
        let expected = u64::from_le_bytes(bytes[bytes.len() - 8..].try_into().unwrap());
        let actual = fnv1a_64(body);
        if actual != expected {
            return Err(format!("qturn checksum mismatch ({actual:#x} != {expected:#x})"));
        }
        let rd_u32 = |o: usize| u32::from_le_bytes(body[o..o + 4].try_into().unwrap());
        let rd_f32 = |o: usize| f32::from_le_bytes(body[o..o + 4].try_into().unwrap());

        let version = rd_u32(4);
        if version != QTURN_VERSION {
            return Err(format!("unsupported qturn version {version}"));
        }
        let dims = rd_u32(8) as usize;
        let n_bins = rd_u32(12) as usize;
        let win_mel_frames = rd_u32(16) as usize;
        let n_classes = rd_u32(20) as usize;
        if dims == 0
            || dims > 16_384
            || n_bins == 0
            || n_bins > 16
            || win_mel_frames < 20
            || n_classes != QTURN_NUM_CLASSES
        {
            return Err(format!(
                "invalid qturn geometry dims={dims} n_bins={n_bins} win={win_mel_frames} classes={n_classes}"
            ));
        }
        let hold_prob_threshold = rd_f32(24);
        let hold_margin = rd_f32(28);
        let max_hold_ms = rd_u32(32).clamp(QTURN_MIN_HOLD_MS, QTURN_MAX_HOLD_MS);
        let biases = [rd_f32(36), rd_f32(40), rd_f32(44)];
        if !hold_prob_threshold.is_finite()
            || !(0.0..=1.0).contains(&hold_prob_threshold)
            || !hold_margin.is_finite()
            || !(0.0..=1.0).contains(&hold_margin)
            || biases.iter().any(|b| !b.is_finite())
        {
            return Err("invalid scalar in qturn header".into());
        }
        let weight_count = n_classes
            .checked_mul(dims)
            .ok_or_else(|| "qturn weight count overflow".to_string())?;
        let need = 48usize
            .checked_add(
                weight_count
                    .checked_mul(4)
                    .ok_or_else(|| "qturn weight bytes overflow".to_string())?,
            )
            .ok_or_else(|| "qturn size overflow".to_string())?;
        if body.len() != need {
            return Err(format!("qturn payload size mismatch ({} != {need})", body.len()));
        }
        let mut weights = Vec::with_capacity(weight_count);
        for chunk in body[48..need].chunks_exact(4) {
            let w = f32::from_le_bytes(chunk.try_into().unwrap());
            if !w.is_finite() {
                return Err("non-finite weight in qturn".into());
            }
            weights.push(w);
        }
        Ok(Self {
            dims,
            n_bins,
            win_mel_frames,
            hold_prob_threshold,
            hold_margin,
            max_hold_ms,
            biases,
            weights,
        })
    }

    pub fn matches_geometry(&self, dims: usize, n_bins: usize, win_mel_frames: usize) -> bool {
        self.dims == dims
            && self.n_bins == n_bins
            && self.win_mel_frames == win_mel_frames
            && self.weights.len() == QTURN_NUM_CLASSES * dims
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let data = read_bounded(path, QTURN_MAX_FILE_BYTES)?;
        Self::from_bytes(&data)
    }

    pub fn save_atomic(&self, path: &Path) -> Result<(), String> {
        let bytes = self.to_bytes()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
        let tmp = path.with_extension(format!("qturn.tmp.{}", std::process::id()));
        fs::write(&tmp, &bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        fs::rename(&tmp, path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("rename {} -> {}: {e}", tmp.display(), path.display())
        })
    }
}

/// Offline acoustic reflex command kinds armed strictly by appliance context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ReflexCommandKind {
    Stop = 1,
    VolUp = 2,
    VolDown = 3,
    Snooze = 4,
}

impl ReflexCommandKind {
    pub fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Stop),
            2 => Some(Self::VolUp),
            3 => Some(Self::VolDown),
            4 => Some(Self::Snooze),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::VolUp => "vol_up",
            Self::VolDown => "vol_down",
            Self::Snooze => "snooze",
        }
    }

    pub fn index(self) -> usize {
        (self as usize) - 1
    }
}

/// Context-arming bitmask controlling which `.qcmd` command categories are eligible to fire.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReflexCommandMask(u8);

impl ReflexCommandMask {
    pub const NONE: Self = Self(0);
    pub const STOP: Self = Self(1 << 0);
    pub const SNOOZE: Self = Self(1 << 1);
    pub const VOLUME: Self = Self(1 << 2);

    pub const fn from_bits(bits: u8) -> Self {
        Self(bits & 0b0000_0111)
    }

    pub const fn bits(self) -> u8 {
        self.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub const fn contains_kind(self, kind: ReflexCommandKind) -> bool {
        match kind {
            ReflexCommandKind::Stop => (self.0 & Self::STOP.0) != 0,
            ReflexCommandKind::Snooze => (self.0 & Self::SNOOZE.0) != 0,
            ReflexCommandKind::VolUp | ReflexCommandKind::VolDown => (self.0 & Self::VOLUME.0) != 0,
        }
    }
}

/// One focused per-language linear reflex probe inside [`WhisperCommandBank`].
#[derive(Debug, Clone, PartialEq)]
pub struct ReflexCommandEntry {
    pub kind: ReflexCommandKind,
    pub id: String,
    pub language_hint: Option<String>,
    pub threshold: f32,
    pub media_delta: f32,
    pub sens_delta: f32,
    pub bias: f32,
    pub weights: Vec<f32>,
}

impl ReflexCommandEntry {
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

    #[inline]
    pub fn effective_threshold(
        &self,
        sensitivity: WakeSensitivityLevel,
        media_playing: bool,
        low_media_bleed: bool,
    ) -> f32 {
        let sens_step = if self.sens_delta.is_finite() {
            self.sens_delta.clamp(0.0, WHISPER_QCMD_MAX_SENS_DELTA)
        } else {
            0.0
        };
        let sens = match sensitivity {
            WakeSensitivityLevel::Less => sens_step,
            WakeSensitivityLevel::Normal => 0.0,
            WakeSensitivityLevel::More => -sens_step,
        };
        let media = if media_playing && !low_media_bleed && self.media_delta.is_finite() {
            self.media_delta.clamp(0.0, WHISPER_QCMD_MAX_MEDIA_DELTA)
        } else {
            0.0
        };
        self.threshold + sens + media
    }
}

/// Emitted `.qcmd` acoustic reflex detection.
#[derive(Debug, Clone, PartialEq)]
pub struct ReflexCommandDetection {
    pub kind: ReflexCommandKind,
    pub id: String,
    pub language_hint: Option<String>,
    pub score: f32,
    pub threshold: f32,
    pub at_samples: u64,
    pub at: Duration,
}

impl ReflexCommandDetection {
    pub fn margin(&self) -> f32 {
        self.score - self.threshold
    }
}

/// Context-armed multi-language reflex command bank (`QCM1`, `~216 KB` for 14 EN/HE/RU probes).
#[derive(Debug, Clone, PartialEq)]
pub struct WhisperCommandBank {
    pub dims: usize,
    pub n_bins: usize,
    pub win_mel_frames: usize,
    pub entries: Vec<ReflexCommandEntry>,
}

impl WhisperCommandBank {
    /// Scores all entries enabled by `mask` against precomputed temporal-pyramid `windows`,
    /// returning the single highest-margin hit (if any) in `~0.04 ms`.
    #[allow(clippy::too_many_arguments)]
    pub fn score_windows(
        &self,
        windows: &[(usize, usize, Vec<f32>)],
        window_start_samples: u64,
        pcm_len: usize,
        mask: ReflexCommandMask,
        sensitivity: WakeSensitivityLevel,
        media_playing: bool,
        low_media_bleed: bool,
    ) -> Option<ReflexCommandDetection> {
        self.score_windows_since(
            windows,
            window_start_samples,
            pcm_len,
            0,
            mask,
            sensitivity,
            media_playing,
            low_media_bleed,
        )
    }

    /// Like [`Self::score_windows`], ignoring any window that starts before `min_start_samples`
    /// (`window_start_samples + start_enc * 320 < min_start_samples`) so pre-arming speech sitting
    /// in the rolling ring buffer can never overlap and fire a newly armed context.
    #[allow(clippy::too_many_arguments)]
    pub fn score_windows_since(
        &self,
        windows: &[(usize, usize, Vec<f32>)],
        window_start_samples: u64,
        pcm_len: usize,
        min_start_samples: u64,
        mask: ReflexCommandMask,
        sensitivity: WakeSensitivityLevel,
        media_playing: bool,
        low_media_bleed: bool,
    ) -> Option<ReflexCommandDetection> {
        if mask.is_empty() || windows.is_empty() {
            return None;
        }
        let mut best: Option<ReflexCommandDetection> = None;
        for entry in &self.entries {
            if !mask.contains_kind(entry.kind) {
                continue;
            }
            let thr = entry.effective_threshold(sensitivity, media_playing, low_media_bleed);
            let mut best_score = f32::NEG_INFINITY;
            let mut best_match_at = 0u64;
            for &(start_enc, end_enc, ref emb) in windows {
                let win_start_samples = window_start_samples + (start_enc as u64) * 320;
                if win_start_samples < min_start_samples {
                    continue;
                }
                let offset_samples = ((end_enc as u64) * 320).min(pcm_len as u64);
                let match_at_samples = window_start_samples + offset_samples;
                let sc = entry.score_embedding(emb);
                if sc > best_score {
                    best_score = sc;
                    best_match_at = match_at_samples;
                }
            }
            if best_score.is_finite() && best_score >= thr {
                let cand = ReflexCommandDetection {
                    kind: entry.kind,
                    id: entry.id.clone(),
                    language_hint: entry.language_hint.clone(),
                    score: best_score,
                    threshold: thr,
                    at_samples: best_match_at,
                    at: Duration::from_secs_f64(best_match_at as f64 / SAMPLE_RATE as f64),
                };
                if best.as_ref().is_none_or(|cur| cand.margin() > cur.margin()) {
                    best = Some(cand);
                }
            }
        }
        best
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, String> {
        if self.dims == 0
            || self.dims > 16_384
            || self.n_bins == 0
            || self.n_bins > 16
            || self.win_mel_frames < 20
            || self.entries.is_empty()
            || self.entries.len() > QCMD_MAX_ENTRIES
        {
            return Err(format!(
                "invalid qcmd geometry dims={} entries={}",
                self.dims,
                self.entries.len()
            ));
        }
        let mut buf = Vec::with_capacity(24 + self.entries.len() * (40 + self.dims * 4) + 8);
        buf.extend_from_slice(QCMD_MAGIC);
        buf.extend_from_slice(&QCMD_VERSION.to_le_bytes());
        buf.extend_from_slice(&(self.dims as u32).to_le_bytes());
        buf.extend_from_slice(&(self.n_bins as u32).to_le_bytes());
        buf.extend_from_slice(&(self.win_mel_frames as u32).to_le_bytes());
        buf.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for e in &self.entries {
            if e.weights.len() != self.dims {
                return Err(format!("qcmd entry {} dims mismatch", e.id));
            }
            if !e.threshold.is_finite()
                || !e.media_delta.is_finite()
                || !e.sens_delta.is_finite()
                || !e.bias.is_finite()
                || e.weights.iter().any(|w| !w.is_finite())
            {
                return Err(format!("non-finite scalar/weight in qcmd entry {}", e.id));
            }
            let id_b = e.id.as_bytes();
            let lg_b = e.language_hint.as_deref().unwrap_or("").as_bytes();
            if id_b.is_empty() || id_b.len() > 64 || lg_b.len() > 16 {
                return Err(format!("invalid qcmd metadata length for {}", e.id));
            }
            buf.push(e.kind as u8);
            buf.push(0);
            buf.extend_from_slice(&(id_b.len() as u16).to_le_bytes());
            buf.extend_from_slice(&(lg_b.len() as u16).to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&e.threshold.to_le_bytes());
            buf.extend_from_slice(&e.media_delta.to_le_bytes());
            buf.extend_from_slice(&e.sens_delta.to_le_bytes());
            buf.extend_from_slice(&e.bias.to_le_bytes());
            buf.extend_from_slice(id_b);
            buf.extend_from_slice(lg_b);
            for &w in &e.weights {
                buf.extend_from_slice(&w.to_le_bytes());
            }
        }
        let csum = fnv1a_64(&buf);
        buf.extend_from_slice(&csum.to_le_bytes());
        Ok(buf)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < 32 || &bytes[0..4] != QCMD_MAGIC {
            return Err("invalid qcmd header".into());
        }
        let body = &bytes[..bytes.len() - 8];
        let expected = u64::from_le_bytes(bytes[bytes.len() - 8..].try_into().unwrap());
        let actual = fnv1a_64(body);
        if actual != expected {
            return Err(format!("qcmd checksum mismatch ({actual:#x} != {expected:#x})"));
        }
        let rd_u32 = |o: usize| u32::from_le_bytes(body[o..o + 4].try_into().unwrap());
        let rd_u16 = |o: usize| u16::from_le_bytes(body[o..o + 2].try_into().unwrap());
        let rd_f32 = |o: usize| f32::from_le_bytes(body[o..o + 4].try_into().unwrap());

        let version = rd_u32(4);
        if version != QCMD_VERSION {
            return Err(format!("unsupported qcmd version {version}"));
        }
        let dims = rd_u32(8) as usize;
        let n_bins = rd_u32(12) as usize;
        let win_mel_frames = rd_u32(16) as usize;
        let n_entries = rd_u32(20) as usize;
        if dims == 0
            || dims > 16_384
            || n_bins == 0
            || n_bins > 16
            || win_mel_frames < 20
            || n_entries == 0
            || n_entries > QCMD_MAX_ENTRIES
        {
            return Err(format!(
                "invalid qcmd geometry dims={dims} n_bins={n_bins} win={win_mel_frames} n={n_entries}"
            ));
        }
        let w_bytes = dims
            .checked_mul(4)
            .ok_or_else(|| "qcmd weights overflow".to_string())?;
        let mut off = 24usize;
        let mut entries = Vec::with_capacity(n_entries);
        for _ in 0..n_entries {
            if off.checked_add(24).is_none_or(|end| end > body.len()) {
                return Err("qcmd entry header truncated".into());
            }
            let kind = ReflexCommandKind::from_u8(body[off])
                .ok_or_else(|| format!("unknown qcmd command kind {}", body[off]))?;
            let id_len = rd_u16(off + 2) as usize;
            let lang_len = rd_u16(off + 4) as usize;
            if id_len == 0 || id_len > 64 || lang_len > 16 {
                return Err("qcmd entry metadata length out of bounds".into());
            }
            let threshold = rd_f32(off + 8);
            let media_delta = rd_f32(off + 12);
            let sens_delta = rd_f32(off + 16);
            let bias = rd_f32(off + 20);
            if !threshold.is_finite()
                || !media_delta.is_finite()
                || !sens_delta.is_finite()
                || !bias.is_finite()
            {
                return Err("non-finite scalar in qcmd entry".into());
            }
            off += 24;
            let need = off
                .checked_add(id_len)
                .and_then(|v| v.checked_add(lang_len))
                .and_then(|v| v.checked_add(w_bytes))
                .ok_or_else(|| "qcmd entry length overflow".to_string())?;
            if need > body.len() {
                return Err("qcmd entry payload truncated".into());
            }
            let id = std::str::from_utf8(&body[off..off + id_len])
                .map_err(|_| "invalid utf-8 in qcmd id")?
                .to_string();
            off += id_len;
            let lang_raw = std::str::from_utf8(&body[off..off + lang_len])
                .map_err(|_| "invalid utf-8 in qcmd language_hint")?;
            let language_hint = (!lang_raw.is_empty()).then(|| lang_raw.to_string());
            off += lang_len;
            let mut weights = Vec::with_capacity(dims);
            for chunk in body[off..off + w_bytes].chunks_exact(4) {
                let w = f32::from_le_bytes(chunk.try_into().unwrap());
                if !w.is_finite() {
                    return Err("non-finite weight in qcmd entry".into());
                }
                weights.push(w);
            }
            off += w_bytes;
            entries.push(ReflexCommandEntry {
                kind,
                id,
                language_hint,
                threshold,
                media_delta,
                sens_delta,
                bias,
                weights,
            });
        }
        if off != body.len() {
            return Err(format!("qcmd trailing bytes ({off} != {})", body.len()));
        }
        Ok(Self {
            dims,
            n_bins,
            win_mel_frames,
            entries,
        })
    }

    pub fn has_kind(&self, kind: ReflexCommandKind) -> bool {
        self.entries.iter().any(|e| e.kind == kind)
    }

    /// How far the best entry of this `kind` scores above its limit anywhere in `windows`.
    pub(crate) fn best_over_limit(&self, windows: &[(usize, usize, Vec<f32>)], kind: ReflexCommandKind) -> f32 {
        self.entries
            .iter()
            .filter(|e| e.kind == kind)
            .flat_map(|e| windows.iter().map(|(_, _, emb)| e.score_embedding(emb) - e.threshold))
            .fold(f32::NEG_INFINITY, f32::max)
    }

    pub fn matches_geometry(&self, dims: usize, n_bins: usize, win_mel_frames: usize) -> bool {
        self.dims == dims
            && self.n_bins == n_bins
            && self.win_mel_frames == win_mel_frames
            && !self.entries.is_empty()
            && self.entries.iter().all(|e| e.weights.len() == dims)
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let data = read_bounded(path, QCMD_MAX_FILE_BYTES)?;
        Self::from_bytes(&data)
    }

    pub fn save_atomic(&self, path: &Path) -> Result<(), String> {
        let bytes = self.to_bytes()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
        let tmp = path.with_extension(format!("qcmd.tmp.{}", std::process::id()));
        fs::write(&tmp, &bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        fs::rename(&tmp, path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("rename {} -> {}: {e}", tmp.display(), path.display())
        })
    }
}

/// Left-zero-pads a trailing `.qturn` PCM slice to `min_samples` (matching Python `extract_last_turn_embedding`).
pub(crate) fn pad_turn_tail_pcm(pcm: &[i16], max_window: usize, min_samples: usize) -> Vec<i16> {
    let tail = if pcm.len() > max_window {
        &pcm[pcm.len() - max_window..]
    } else {
        pcm
    };
    if tail.len() < min_samples {
        let mut out = vec![0i16; min_samples - tail.len()];
        out.extend_from_slice(tail);
        out
    } else {
        tail.to_vec()
    }
}

impl crate::whisper_wake::WhisperWakeSyncEvaluator {
    /// Scores one `.qturn` pause probe over the trailing `1.20 s` window (left-zero-padded to
    /// `11,200` samples if shorter, matching Python `extract_last_turn_embedding`).
    pub fn score_turn_probe(
        &mut self,
        pcm: &[i16],
        probe: &WhisperTurnProbe,
    ) -> Result<Option<TurnProbeVerdict>, String> {
        let slice = pad_turn_tail_pcm(pcm, 19_200, 11_200);
        let windows = self.extract_embeddings(&slice)?;
        let Some((_, _, emb)) = windows.last() else {
            return Ok(None);
        };
        Ok(probe.score_embedding(emb, pcm.len() as u64))
    }

    /// Scores one `.qcmd` reflex command bank across all temporal-pyramid windows in `pcm`.
    pub fn score_command_bank(
        &mut self,
        pcm: &[i16],
        bank: &WhisperCommandBank,
        mask: ReflexCommandMask,
        sensitivity: WakeSensitivityLevel,
        media_playing: bool,
        low_media_bleed: bool,
    ) -> Result<Option<ReflexCommandDetection>, String> {
        let windows = self.extract_embeddings(pcm)?;
        Ok(bank.score_windows(
            &windows,
            0,
            pcm.len(),
            mask,
            sensitivity,
            media_playing,
            low_media_bleed,
        ))
    }
}

/// Loads and geometry-validates optional `.qturn` and `.qcmd` probes adjacent to `encoder_path`.
pub(crate) fn load_optional_pack_probes(
    encoder_path: &Path,
    expected_dims: usize,
    expected_bins: usize,
    expected_win_mel_frames: usize,
) -> (Option<Arc<WhisperTurnProbe>>, Option<Arc<WhisperCommandBank>>) {
    let Some(dir) = encoder_path.parent() else {
        return (None, None);
    };
    let turn_probe = {
        let p = dir.join("probes/turn.qturn");
        p.is_file()
            .then(|| match WhisperTurnProbe::load(&p) {
                Ok(probe)
                    if probe.matches_geometry(
                        expected_dims,
                        expected_bins,
                        expected_win_mel_frames,
                    ) =>
                {
                    log::info!(
                        event = "whisper_qturn_loaded",
                        dims = probe.dims as u64,
                        hold_thr = probe.hold_prob_threshold as f64,
                        max_hold_ms = probe.max_hold_ms as u64;
                        "loaded WhisperWake .qturn probe (dims={}, thr={:.2}, max_hold={}ms)",
                        probe.dims,
                        probe.hold_prob_threshold,
                        probe.max_hold_ms
                    );
                    Some(Arc::new(probe))
                }
                Ok(_) => {
                    log::warn!("skipping WhisperWake .qturn probe (geometry_mismatch)");
                    None
                }
                Err(_) => {
                    log::warn!("skipping invalid WhisperWake .qturn probe (load_error)");
                    None
                }
            })
            .flatten()
    };
    let cmd_bank = {
        let p = dir.join("probes/reflex.qcmd");
        p.is_file()
            .then(|| match WhisperCommandBank::load(&p) {
                Ok(bank)
                    if bank.matches_geometry(
                        expected_dims,
                        expected_bins,
                        expected_win_mel_frames,
                    ) =>
                {
                    log::info!(
                        event = "whisper_qcmd_loaded",
                        dims = bank.dims as u64,
                        entries = bank.entries.len() as u64;
                        "loaded WhisperWake .qcmd bank ({} probes, dims={})",
                        bank.entries.len(),
                        bank.dims
                    );
                    Some(Arc::new(bank))
                }
                Ok(_) => {
                    log::warn!("skipping WhisperWake .qcmd bank (geometry_mismatch)");
                    None
                }
                Err(_) => {
                    log::warn!("skipping invalid WhisperWake .qcmd bank (load_error)");
                    None
                }
            })
            .flatten()
    };
    (turn_probe, cmd_bank)
}

/// Zero-PII allowlist mapping known `.qcmd` probe IDs to stable static tags.
pub fn redacted_qcmd_id(id: &str) -> &'static str {
    match id.trim().to_ascii_lowercase().as_str() {
        "stop_en" => "stop_en",
        "stop_he_atzor" => "stop_he_atzor",
        "stop_he_tafsik" => "stop_he_tafsik",
        "stop_ru_stop" => "stop_ru_stop",
        "stop_ru_ostanovi" => "stop_ru_ostanovi",
        "snooze_en" => "snooze_en",
        "snooze_he" => "snooze_he",
        "snooze_ru" => "snooze_ru",
        "vol_up_en" => "vol_up_en",
        "vol_up_he" => "vol_up_he",
        "vol_up_ru" => "vol_up_ru",
        "vol_down_en" => "vol_down_en",
        "vol_down_he" => "vol_down_he",
        "vol_down_ru" => "vol_down_ru",
        _ => "custom_qcmd",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qturn_round_trip_checksum_and_scoring() {
        let dims = 8usize;
        let mut weights = vec![0.0f32; QTURN_NUM_CLASSES * dims];
        weights[0] = 3.0; // Incomplete direction = e_0
        weights[dims + 1] = 3.0; // Complete direction = e_1
        weights[2 * dims + 2] = 3.0; // Noise direction = e_2
        let probe = WhisperTurnProbe {
            dims,
            n_bins: 5,
            win_mel_frames: 100,
            hold_prob_threshold: 0.65,
            hold_margin: 0.20,
            max_hold_ms: 700,
            biases: [0.0, 0.0, 0.0],
            weights,
        };
        let bytes = probe.to_bytes().unwrap();
        let decoded = WhisperTurnProbe::from_bytes(&bytes).unwrap();
        assert_eq!(decoded, probe);

        let mut bad = bytes.clone();
        bad[50] ^= 0x11;
        assert!(WhisperTurnProbe::from_bytes(&bad).is_err());

        // Strong incomplete vector -> should_hold = true
        let mut e_inc = vec![0.0f32; dims];
        e_inc[0] = 1.0;
        let v_inc = decoded.score_embedding(&e_inc, 16_000).unwrap();
        assert_eq!(v_inc.label, TurnProbeLabel::Incomplete);
        assert!(v_inc.should_hold);
        assert_eq!(v_inc.max_hold_ms, 700);
        assert!(v_inc.p_incomplete > 0.85);

        // Strong complete vector -> should_hold = false
        let mut e_comp = vec![0.0f32; dims];
        e_comp[1] = 1.0;
        let v_comp = decoded.score_embedding(&e_comp, 32_000).unwrap();
        assert_eq!(v_comp.label, TurnProbeLabel::Complete);
        assert!(!v_comp.should_hold);

        // Borderline tie -> margin guard blocks should_hold
        let mut e_tie = vec![0.0f32; dims];
        e_tie[0] = 0.55;
        e_tie[1] = 0.45;
        let v_tie = decoded.score_embedding(&e_tie, 48_000).unwrap();
        assert!(!v_tie.should_hold);
    }

    #[test]
    fn qcmd_round_trip_mask_isolation_and_tie_break() {
        let dims = 8usize;
        let mut w_stop = vec![0.0f32; dims];
        w_stop[0] = 4.0;
        let mut w_up = vec![0.0f32; dims];
        w_up[1] = 4.0;
        let bank = WhisperCommandBank {
            dims,
            n_bins: 5,
            win_mel_frames: 100,
            entries: vec![
                ReflexCommandEntry {
                    kind: ReflexCommandKind::Stop,
                    id: "stop_he_atzor".into(),
                    language_hint: Some("he".into()),
                    threshold: 1.5,
                    media_delta: 0.05,
                    sens_delta: 0.20,
                    bias: 0.0,
                    weights: w_stop,
                },
                ReflexCommandEntry {
                    kind: ReflexCommandKind::VolUp,
                    id: "vol_up_ru".into(),
                    language_hint: Some("ru".into()),
                    threshold: 1.5,
                    media_delta: 0.05,
                    sens_delta: 0.20,
                    bias: 0.0,
                    weights: w_up,
                },
            ],
        };
        let bytes = bank.to_bytes().unwrap();
        let decoded = WhisperCommandBank::from_bytes(&bytes).unwrap();
        assert_eq!(decoded, bank);

        let mut bad = bytes.clone();
        let idx = bad.len() - 12;
        bad[idx] ^= 0xAA;
        assert!(WhisperCommandBank::from_bytes(&bad).is_err());

        let mut emb = vec![0.0f32; dims];
        emb[0] = 1.0; // fires stop_he_atzor (score 4.0 >= 1.5)
        emb[1] = 0.5; // fires vol_up_ru (score 2.0 >= 1.5)
        let wins = vec![(0usize, 50usize, emb)];

        // NONE mask fires nothing.
        assert!(decoded
            .score_windows(&wins, 0, 19_200, ReflexCommandMask::NONE, WakeSensitivityLevel::Normal, false, false)
            .is_none());
        // VOLUME-only mask fires vol_up_ru even though stop_he_atzor has higher margin.
        let vol_hit = decoded
            .score_windows(&wins, 0, 19_200, ReflexCommandMask::VOLUME, WakeSensitivityLevel::Normal, true, false)
            .unwrap();
        assert_eq!(vol_hit.kind, ReflexCommandKind::VolUp);
        assert_eq!(vol_hit.id, "vol_up_ru");
        // STOP | VOLUME mask picks stop_he_atzor by higher margin (2.5 vs 0.5).
        let stop_hit = decoded
            .score_windows(
                &wins,
                0,
                19_200,
                ReflexCommandMask::STOP.union(ReflexCommandMask::VOLUME),
                WakeSensitivityLevel::Normal,
                false,
                false,
            )
            .unwrap();
        assert_eq!(stop_hit.kind, ReflexCommandKind::Stop);
        assert_eq!(stop_hit.id, "stop_he_atzor");

        // Overlapping pre-arming window (start=0 < armed=1,600 < end=16,000) MUST be ignored so
        // pre-alarm speech in the ring buffer cannot dismiss a newly ringing alarm.
        assert!(
            decoded
                .score_windows_since(
                    &wins,
                    0,
                    19_200,
                    1_600,
                    ReflexCommandMask::STOP,
                    WakeSensitivityLevel::Normal,
                    false,
                    false,
                )
                .is_none(),
            "window spanning start < armed < end must be rejected"
        );
        // Window starting strictly at or after armed (start=10*320 = 3,200 >= 3,200) IS admitted.
        let post_arm_wins = vec![(10usize, 60usize, wins[0].2.clone())];
        assert!(
            decoded
                .score_windows_since(
                    &post_arm_wins,
                    0,
                    19_200,
                    3_200,
                    ReflexCommandMask::STOP,
                    WakeSensitivityLevel::Normal,
                    false,
                    false,
                )
                .is_some(),
            "window starting at or after armed boundary must be admitted"
        );
        assert!(decoded.has_kind(ReflexCommandKind::Stop));
        assert!(decoded.has_kind(ReflexCommandKind::VolUp));
        assert!(!decoded.has_kind(ReflexCommandKind::Snooze));
    }

    #[test]
    fn loaders_reject_oversized_files_before_parsing() {
        let dir = std::env::temp_dir().join(format!("quack-probe-oversize-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let big_turn = dir.join("huge.qturn");
        fs::write(&big_turn, vec![0u8; QTURN_MAX_FILE_BYTES + 16]).unwrap();
        let err = WhisperTurnProbe::load(&big_turn).unwrap_err();
        assert!(err.contains("exceeds max allowed size"), "unexpected err: {err}");
        let big_cmd = dir.join("huge.qcmd");
        fs::write(&big_cmd, vec![0u8; QCMD_MAX_FILE_BYTES + 16]).unwrap();
        let err = WhisperCommandBank::load(&big_cmd).unwrap_err();
        assert!(err.contains("exceeds max allowed size"), "unexpected err: {err}");
        let _ = fs::remove_dir_all(&dir);
    }
}
