// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Hardware-agnostic [`BoardAcousticProfile`] schema and loader (`os/boards/<board>/acoustic-profile.json`).
//!
//! Replaces hardcoded board assumptions in offline `0 dB` voice/AEC3 evaluation with declarative
//! per-board JSON profiles plus optional measured speaker-to-microphone Hardware Transfer Function
//! (`htf.wav`) impulse responses produced by `tools/quack-board-calibrator.py`.

use crate::virtual_room::{
    MAX_DELAY_MS, MAX_RT60_MS, VirtualRoomProfile, VirtualSpatialKitchen, db_to_linear,
};
use crate::{CAPTURE_RATE, Error};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Embedded canonical profiles compiled straight from `os/boards/<board>/acoustic-profile.json`.
/// Zero duplicated constants in Rust: the board JSON files are the single source of truth.
const BUILTIN_QEMU_VIRT_JSON: &str =
    include_str!("../../../os/boards/qemu-virt/acoustic-profile.json");
const BUILTIN_THINKSMART_VIEW_JSON: &str =
    include_str!("../../../os/boards/thinksmart-view/acoustic-profile.json");
const BUILTIN_THINKSMART_VIEW_HTF_WAV: &[u8] =
    include_bytes!("../../../os/boards/thinksmart-view/htf.wav");

/// Maximum measured HTF length in samples (`MAX_RT60_MS` at `CAPTURE_RATE`).
pub const MAX_HTF_SAMPLES: usize = (MAX_RT60_MS as usize * CAPTURE_RATE as usize) / 1000;
/// Upper bound on an `htf.wav` file size before opening/allocating samples (8 MiB).
pub const MAX_HTF_WAV_BYTES: u64 = 8 * 1024 * 1024;
/// Upper bound on input frames accepted from an `htf.wav` before decoding or resampling.
pub const MAX_HTF_INPUT_FRAMES: usize = 4 * 192_000;
const MIN_HTF_WAV_RATE: u32 = 8_000;
const MAX_HTF_WAV_RATE: u32 = 192_000;
const MAX_HTF_WAV_CHANNELS: u16 = 8;

/// Resolved preset operating parameters shared by [`BoardAcousticProfile::to_room_profile`]
/// and [`BoardAcousticProfile::try_to_spatial_kitchen`].
struct ResolvedPreset {
    coupling_db: f32,
    nonlinear_drive: f32,
    delay_ms: u32,
    rt60_ms: u32,
    direct_to_reverb_db: f32,
    noise_dbfs: f32,
    seed: u64,
    htf: Option<Vec<f32>>,
    use_measured_override: bool,
}

/// Whether a board's acoustic profile is still parametric or backed by a daytime hardware sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationStatus {
    Parametric,
    Measured,
}

/// Speaker-to-microphone coupling & relative chassis lag for one capture channel.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SpeakerChannelCoupling {
    pub mic_channel: u16,
    pub coupling_db: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<u32>,
    #[serde(default)]
    pub extra_delay_samples: f32,
}

/// Named acoustic preset inside [`BoardAcousticProfile::presets`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoomPresetSpec {
    pub coupling_db: f32,
    pub nonlinear_drive: f32,
    pub delay_ms: u32,
    pub rt60_ms: u32,
    pub direct_to_reverb_db: f32,
    pub noise_dbfs: f32,
    pub seed: u64,
    #[serde(default)]
    pub htf_wav: Option<String>,
}

/// Measured calibration summary populated by `tools/quack-board-calibrator.py`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MeasuredCalibration {
    pub htf_wav: Option<String>,
    pub measured_at_utc: Option<String>,
    pub volume_levels_pct: Vec<u32>,
    pub bulk_delay_ms: Option<u32>,
    pub coupling_db: Option<f32>,
    pub nonlinear_drive: Option<f32>,
    pub thd_pct_by_volume: BTreeMap<String, f32>,
    pub rt60_ms: Option<u32>,
    pub direct_to_reverb_db: Option<f32>,
    pub noise_dbfs: Option<f32>,
}

/// Declarative per-board acoustic profile (`os/boards/<board>/acoustic-profile.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BoardAcousticProfile {
    pub schema_version: u32,
    pub board: String,
    #[serde(default)]
    pub description: String,
    pub calibration_status: CalibrationStatus,
    pub sample_rate_hz: u32,
    pub mic_channels: u16,
    pub mic_spacing_m: f32,
    pub speed_of_sound_mps: f32,
    pub default_preset: String,
    #[serde(default)]
    pub speaker_channels: Vec<SpeakerChannelCoupling>,
    pub presets: BTreeMap<String, RoomPresetSpec>,
    #[serde(default)]
    pub measured: MeasuredCalibration,
    /// Directory containing the loaded `acoustic-profile.json` (used to resolve relative `htf.wav`).
    #[serde(skip)]
    base_dir: Option<PathBuf>,
    /// Preloaded measured Hardware Transfer Function samples (`16 kHz` mono), if configured.
    #[serde(skip)]
    loaded_htf: Option<Vec<f32>>,
    /// Compile-time embedded HTF payloads for built-in boards (independent of CWD or disk state).
    #[serde(skip)]
    embedded_htf_files: BTreeMap<String, &'static [u8]>,
    /// Exact raw bytes of the loaded `acoustic-profile.json` for authoritative provenance hashing.
    #[serde(skip)]
    raw_json_bytes: Vec<u8>,
}

impl BoardAcousticProfile {
    /// Parses a JSON profile from text and validates all schema invariants.
    pub fn from_json_str(json: &str, base_dir: Option<&Path>) -> Result<Self, Error> {
        let mut prof: Self = serde_json::from_str(json)
            .map_err(|e| Error::Unsupported(format!("invalid acoustic-profile.json: {e}")))?;
        prof.base_dir = base_dir.map(Path::to_path_buf);
        prof.raw_json_bytes = json.as_bytes().to_vec();
        prof.validate()?;
        if let Some(rel) = prof.measured.htf_wav.as_deref().filter(|s| !s.trim().is_empty()) {
            let htf_path = prof.resolve_relative_path(rel)?;
            prof.loaded_htf = Some(read_htf_wav(&htf_path)?);
        }
        Ok(prof)
    }

    /// Loads `acoustic-profile.json` (and optional sibling `htf.wav`) from an explicit file path.
    pub fn load_from_file(path: &Path) -> Result<Self, Error> {
        let raw_bytes = std::fs::read(path)?;
        let text = String::from_utf8(raw_bytes.clone())
            .map_err(|e| Error::Unsupported(format!("non-utf8 acoustic-profile.json: {e}")))?;
        let mut prof = Self::from_json_str(&text, path.parent())?;
        prof.raw_json_bytes = raw_bytes;
        Ok(prof)
    }

    /// Loads one of the built-in repo profiles (`qemu-virt` or `thinksmart-view`) purely from
    /// compile-time embedded `os/boards/<board>/acoustic-profile.json` and embedded `htf.wav` bytes,
    /// producing identical results regardless of CWD or local disk directory state.
    pub fn builtin(board: &str) -> Result<Self, Error> {
        let board = board.trim();
        let (json, embedded_files): (&str, Vec<(&str, &'static [u8])>) = match board {
            "qemu-virt" => (BUILTIN_QEMU_VIRT_JSON, Vec::new()),
            "thinksmart-view" => (
                BUILTIN_THINKSMART_VIEW_JSON,
                vec![("htf.wav", BUILTIN_THINKSMART_VIEW_HTF_WAV)],
            ),
            other => {
                return Err(Error::Unsupported(format!(
                    "unknown built-in acoustic board '{other}' (expected qemu-virt or thinksmart-view, or pass a file path)"
                )));
            }
        };
        let mut prof: Self = serde_json::from_str(json)
            .map_err(|e| Error::Unsupported(format!("invalid acoustic-profile.json: {e}")))?;
        prof.raw_json_bytes = json.as_bytes().to_vec();
        for (rel, bytes) in embedded_files {
            prof.embedded_htf_files.insert(rel.to_string(), bytes);
        }
        prof.validate()?;
        if let Some(rel) = prof
            .measured
            .htf_wav
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            prof.loaded_htf = Some(prof.load_htf_rel(rel)?);
        }
        Ok(prof)
    }

    /// Loads `os/boards/<board>/acoustic-profile.json` from disk (searching `QUACK_BOARDS_DIR`,
    /// workspace `os/boards/`, cwd `os/boards/`, and `/usr/share/quack/boards/`), falling back
    /// to [`Self::builtin`] when running an isolated test binary outside a repo checkout.
    pub fn load_board(board: &str) -> Result<Self, Error> {
        let board = board.trim();
        if board.is_empty()
            || board.contains('/')
            || board.contains('\\')
            || board.contains("..")
        {
            return Err(Error::Unsupported(format!(
                "invalid board identifier '{board}'"
            )));
        }
        let mut roots: Vec<PathBuf> = Vec::new();
        if let Ok(env_dir) = std::env::var("QUACK_BOARDS_DIR")
            && !env_dir.trim().is_empty()
        {
            roots.push(PathBuf::from(env_dir.trim()));
        }
        roots.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../os/boards"));
        roots.push(PathBuf::from("os/boards"));
        roots.push(PathBuf::from("/usr/share/quack/boards"));

        for root in roots {
            let candidate = root.join(board).join("acoustic-profile.json");
            if candidate.is_file() {
                return Self::load_from_file(&candidate);
            }
        }
        Self::builtin(board)
    }

    /// Resolves the active board acoustic profile from environment overrides:
    /// 1. `QUACK_BOARD_ACOUSTIC_PROFILE` (explicit JSON file path)
    /// 2. `QUACK_BOARD` (board name under `os/boards/<board>/acoustic-profile.json`)
    /// 3. Default `"thinksmart-view"`
    pub fn from_env_or_default() -> Result<Self, Error> {
        if let Ok(path) = std::env::var("QUACK_BOARD_ACOUSTIC_PROFILE")
            && !path.trim().is_empty()
        {
            return Self::load_from_file(Path::new(path.trim()));
        }
        if let Ok(board) = std::env::var("QUACK_BOARD")
            && !board.trim().is_empty()
        {
            return Self::load_board(board.trim());
        }
        Self::load_board("thinksmart-view")
    }

    /// Returns the preloaded measured HTF samples, if `measured.htf_wav` was present.
    pub fn measured_htf(&self) -> Option<&[f32]> {
        self.loaded_htf.as_deref()
    }

    /// Returns the exact raw bytes of the loaded `acoustic-profile.json`.
    pub fn raw_json_bytes(&self) -> &[u8] {
        &self.raw_json_bytes
    }

    /// Resolves the active preset name and returns the exact raw bytes of `acoustic-profile.json`
    /// plus the exact raw bytes of any active `htf.wav` (embedded or on disk) used by that preset.
    pub fn resolved_preset_artifacts(
        &self,
        preset: Option<&str>,
    ) -> Result<(String, &[u8], Option<Vec<u8>>), Error> {
        let name = preset.unwrap_or(&self.default_preset);
        let spec = self.presets.get(name).ok_or_else(|| {
            Error::Unsupported(format!(
                "board '{}' has no acoustic preset '{}' (available: {})",
                self.board,
                name,
                self.presets
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })?;
        let is_default_preset = name == self.default_preset;
        let explicit_htf = spec.htf_wav.as_deref().filter(|s| !s.trim().is_empty());
        let use_measured_override = is_default_preset
            && explicit_htf.is_none()
            && self.calibration_status == CalibrationStatus::Measured;
        let htf_rel = if let Some(rel) = explicit_htf {
            Some(rel)
        } else if use_measured_override {
            self.measured
                .htf_wav
                .as_deref()
                .filter(|s| !s.trim().is_empty())
        } else {
            None
        };
        let htf_bytes = if let Some(rel) = htf_rel {
            let p = Path::new(rel);
            if p.is_absolute()
                || p.components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err(Error::Unsupported(format!(
                    "board '{}': unsafe htf_wav relative path '{}'",
                    self.board, rel
                )));
            }
            if let Some(bytes) = self.embedded_htf_files.get(rel) {
                Some(bytes.to_vec())
            } else {
                let resolved = self.resolve_relative_path(rel)?;
                Some(std::fs::read(&resolved)?)
            }
        } else {
            None
        };
        Ok((name.to_string(), &self.raw_json_bytes, htf_bytes))
    }

    fn load_htf_rel(&self, rel: &str) -> Result<Vec<f32>, Error> {
        let p = Path::new(rel);
        if p.is_absolute()
            || p.components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(Error::Unsupported(format!(
                "board '{}': unsafe htf_wav relative path '{}'",
                self.board, rel
            )));
        }
        if let Some(bytes) = self.embedded_htf_files.get(rel) {
            return read_htf_wav_reader(std::io::Cursor::new(*bytes), "<embedded htf.wav>");
        }
        if self.measured.htf_wav.as_deref() == Some(rel)
            && let Some(preloaded) = &self.loaded_htf
        {
            return Ok(preloaded.clone());
        }
        let resolved = self.resolve_relative_path(rel)?;
        read_htf_wav(&resolved)
    }

    /// Single shared preset resolution helper used by both [`Self::to_room_profile`] and
    /// [`Self::try_to_spatial_kitchen`] so monaural and spatial views never diverge.
    fn resolve_preset(&self, preset: Option<&str>) -> Result<ResolvedPreset, Error> {
        let name = preset.unwrap_or(&self.default_preset);
        let spec = self.presets.get(name).ok_or_else(|| {
            Error::Unsupported(format!(
                "board '{}' has no acoustic preset '{}' (available: {})",
                self.board,
                name,
                self.presets
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })?;

        let is_default_preset = name == self.default_preset;
        let explicit_htf = spec.htf_wav.as_deref().filter(|s| !s.trim().is_empty());
        // Apply measured parameter overrides ONLY on the default preset when it leaves `htf_wav`
        // unset (`null`). When a preset declares an explicit `htf_wav` (or is a non-default stress
        // preset), honor every declared preset parameter verbatim without overriding DRR/delay/drive.
        let use_measured_override = is_default_preset
            && explicit_htf.is_none()
            && self.calibration_status == CalibrationStatus::Measured;
        let coupling_db = if use_measured_override {
            self.measured.coupling_db.unwrap_or(spec.coupling_db)
        } else {
            spec.coupling_db
        };
        let nonlinear_drive = if use_measured_override {
            self.measured.nonlinear_drive.unwrap_or(spec.nonlinear_drive)
        } else {
            spec.nonlinear_drive
        };
        let delay_ms = if use_measured_override {
            self.measured.bulk_delay_ms.unwrap_or(spec.delay_ms)
        } else {
            spec.delay_ms
        };
        let rt60_ms = if use_measured_override {
            self.measured.rt60_ms.unwrap_or(spec.rt60_ms)
        } else {
            spec.rt60_ms
        };
        let direct_to_reverb_db = if use_measured_override {
            self.measured
                .direct_to_reverb_db
                .unwrap_or(spec.direct_to_reverb_db)
        } else {
            spec.direct_to_reverb_db
        };
        let noise_dbfs = if use_measured_override {
            self.measured.noise_dbfs.unwrap_or(spec.noise_dbfs)
        } else {
            spec.noise_dbfs
        };

        let htf = if let Some(rel) = explicit_htf {
            Some(self.load_htf_rel(rel)?)
        } else if use_measured_override {
            self.loaded_htf.clone()
        } else {
            None
        };

        Ok(ResolvedPreset {
            coupling_db,
            nonlinear_drive,
            delay_ms,
            rt60_ms,
            direct_to_reverb_db,
            noise_dbfs,
            seed: spec.seed,
            htf,
            use_measured_override,
        })
    }

    /// Converts a named preset (or [`Self::default_preset`] when `preset` is `None`) into a
    /// [`VirtualRoomProfile`].
    pub fn to_room_profile(&self, preset: Option<&str>) -> Result<VirtualRoomProfile, Error> {
        let resolved = self.resolve_preset(preset)?;
        Ok(VirtualRoomProfile {
            coupling_gain: db_to_linear(resolved.coupling_db),
            nonlinear_drive: resolved.nonlinear_drive,
            delay_ms: resolved.delay_ms,
            rt60_ms: resolved.rt60_ms,
            direct_to_reverb_db: resolved.direct_to_reverb_db,
            noise_dbfs: resolved.noise_dbfs,
            seed: resolved.seed,
            measured_htf: resolved.htf,
        })
    }

    /// Fallible spatial simulator constructor sharing the exact preset resolution logic of
    /// [`Self::to_room_profile`] so explicit preset `htf_wav` and `direct_to_reverb_db` match.
    pub fn try_to_spatial_kitchen(
        &self,
        preset: Option<&str>,
    ) -> Result<VirtualSpatialKitchen, Error> {
        let resolved = self.resolve_preset(preset)?;
        let raw_ch0 = self
            .speaker_channels
            .iter()
            .find(|c| c.mic_channel == 0)
            .copied()
            .unwrap_or(SpeakerChannelCoupling {
                mic_channel: 0,
                coupling_db: resolved.coupling_db,
                delay_ms: None,
                extra_delay_samples: 0.0,
            });
        let raw_ch1 = self
            .speaker_channels
            .iter()
            .find(|c| c.mic_channel == 1)
            .copied()
            .unwrap_or(SpeakerChannelCoupling {
                mic_channel: 1,
                coupling_db: raw_ch0.coupling_db - 3.5,
                delay_ms: None,
                extra_delay_samples: 6.5,
            });
        // Preserve relative inter-mic speaker coupling delta and physical chassis lag while
        // anchoring ch0 coupling to the resolved preset's operating volume when not using raw
        // measured-only overrides.
        let (ch0, ch1) = if resolved.use_measured_override {
            (raw_ch0, raw_ch1)
        } else {
            let rel_db = raw_ch1.coupling_db - raw_ch0.coupling_db;
            (
                SpeakerChannelCoupling {
                    coupling_db: resolved.coupling_db,
                    ..raw_ch0
                },
                SpeakerChannelCoupling {
                    coupling_db: resolved.coupling_db + rel_db,
                    ..raw_ch1
                },
            )
        };
        Ok(VirtualSpatialKitchen::from_board_geometry(
            self.mic_spacing_m,
            self.speed_of_sound_mps,
            [ch0, ch1],
            resolved.nonlinear_drive,
            resolved.delay_ms,
            resolved.direct_to_reverb_db,
            resolved.htf,
        ))
    }

    /// Builds a [`VirtualSpatialKitchen`] matching this board's default preset, microphone
    /// geometry, measured dual-mic asymmetry, and HTF.
    pub fn to_spatial_kitchen(&self) -> VirtualSpatialKitchen {
        self.try_to_spatial_kitchen(None)
            .expect("validated board acoustic profile default preset must build spatial kitchen")
    }

    fn resolve_relative_path(&self, rel: &str) -> Result<PathBuf, Error> {
        let p = Path::new(rel);
        if p.is_absolute() {
            return Err(Error::Unsupported(format!(
                "board '{}': htf_wav path must be relative to the board directory, got '{}'",
                self.board, rel
            )));
        }
        if p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(Error::Unsupported(format!(
                "board '{}': htf_wav path must not escape board directory: '{}'",
                self.board, rel
            )));
        }
        let base = self.base_dir.as_deref().ok_or_else(|| {
            Error::Unsupported(format!(
                "board '{}': cannot resolve relative htf_wav '{}' without a base directory",
                self.board, rel
            ))
        })?;
        let base_canon = std::fs::canonicalize(base)?;
        let cand_canon = std::fs::canonicalize(base.join(p))?;
        if !cand_canon.starts_with(&base_canon) {
            return Err(Error::Unsupported(format!(
                "board '{}': htf_wav path '{}' escapes board directory after canonicalization",
                self.board, rel
            )));
        }
        Ok(cand_canon)
    }

    fn validate(&self) -> Result<(), Error> {
        if self.schema_version != 1 {
            return Err(Error::Unsupported(format!(
                "unsupported acoustic-profile schema_version {} (expected 1)",
                self.schema_version
            )));
        }
        if self.board.trim().is_empty() {
            return Err(Error::Unsupported("acoustic-profile board must be non-empty".into()));
        }
        if self.sample_rate_hz != CAPTURE_RATE {
            return Err(Error::Unsupported(format!(
                "board '{}': sample_rate_hz={} unsupported (expected {})",
                self.board, self.sample_rate_hz, CAPTURE_RATE
            )));
        }
        if !(1..=8).contains(&self.mic_channels) {
            return Err(Error::Unsupported(format!(
                "board '{}': mic_channels={} out of range 1..=8",
                self.board, self.mic_channels
            )));
        }
        if !self.mic_spacing_m.is_finite() || self.mic_spacing_m <= 0.0 || self.mic_spacing_m > 2.0 {
            return Err(Error::Unsupported(format!(
                "board '{}': invalid mic_spacing_m={}",
                self.board, self.mic_spacing_m
            )));
        }
        if !self.speed_of_sound_mps.is_finite() || !(250.0..=450.0).contains(&self.speed_of_sound_mps) {
            return Err(Error::Unsupported(format!(
                "board '{}': invalid speed_of_sound_mps={}",
                self.board, self.speed_of_sound_mps
            )));
        }
        if !self.presets.contains_key(&self.default_preset) {
            return Err(Error::Unsupported(format!(
                "board '{}': default_preset '{}' not found in presets",
                self.board, self.default_preset
            )));
        }
        for (name, p) in &self.presets {
            if !p.coupling_db.is_finite()
                || !p.nonlinear_drive.is_finite()
                || p.nonlinear_drive < 0.0
                || p.delay_ms > MAX_DELAY_MS
                || p.rt60_ms > MAX_RT60_MS
                || !p.direct_to_reverb_db.is_finite()
                || !p.noise_dbfs.is_finite()
            {
                return Err(Error::Unsupported(format!(
                    "board '{}': invalid preset '{}'",
                    self.board, name
                )));
            }
        }
        let mut seen_ch = std::collections::BTreeSet::new();
        for ch in &self.speaker_channels {
            if ch.mic_channel >= self.mic_channels || !seen_ch.insert(ch.mic_channel) {
                return Err(Error::Unsupported(format!(
                    "board '{}': invalid or duplicate speaker_channels mic_channel={}",
                    self.board, ch.mic_channel
                )));
            }
            if !ch.coupling_db.is_finite()
                || !ch.extra_delay_samples.is_finite()
                || ch.extra_delay_samples.abs() > 160.0
                || ch.delay_ms.is_some_and(|d| d > MAX_DELAY_MS)
            {
                return Err(Error::Unsupported(format!(
                    "board '{}': invalid speaker_channels entry for ch {}",
                    self.board, ch.mic_channel
                )));
            }
        }
        if let Some(d) = self.measured.bulk_delay_ms
            && d > MAX_DELAY_MS
        {
            return Err(Error::Unsupported(format!(
                "board '{}': measured bulk_delay_ms={} exceeds {MAX_DELAY_MS}",
                self.board, d
            )));
        }
        if let Some(c) = self.measured.coupling_db
            && !c.is_finite()
        {
            return Err(Error::Unsupported(format!(
                "board '{}': non-finite measured coupling_db",
                self.board
            )));
        }
        if let Some(d) = self.measured.nonlinear_drive
            && (!d.is_finite() || d < 0.0)
        {
            return Err(Error::Unsupported(format!(
                "board '{}': invalid measured nonlinear_drive={d}",
                self.board
            )));
        }
        if let Some(rt) = self.measured.rt60_ms
            && rt > MAX_RT60_MS
        {
            return Err(Error::Unsupported(format!(
                "board '{}': measured rt60_ms={rt} exceeds {MAX_RT60_MS}",
                self.board
            )));
        }
        if let Some(drr) = self.measured.direct_to_reverb_db
            && (!drr.is_finite() || !(-20.0..=40.0).contains(&drr))
        {
            return Err(Error::Unsupported(format!(
                "board '{}': invalid measured direct_to_reverb_db={drr}",
                self.board
            )));
        }
        if let Some(n) = self.measured.noise_dbfs
            && (!n.is_finite() || !(-120.0..=-10.0).contains(&n))
        {
            return Err(Error::Unsupported(format!(
                "board '{}': invalid measured noise_dbfs={n}",
                self.board
            )));
        }
        for (vol, &thd) in &self.measured.thd_pct_by_volume {
            if !thd.is_finite() || thd < 0.0 {
                return Err(Error::Unsupported(format!(
                    "board '{}': invalid measured thd_pct_by_volume['{vol}']={thd}",
                    self.board
                )));
            }
        }
        Ok(())
    }
}

/// Reads a measured speaker-to-mic Hardware Transfer Function (`htf.wav`) as 16 kHz mono `f32`.
///
/// Supports both 32-bit IEEE float WAV (recommended for deconvolved impulse responses) and
/// 16/24/32-bit integer PCM WAV. Bounds file size, channel count, sample rate, and frame count
/// before allocating or resampling.
pub fn read_htf_wav(path: &Path) -> Result<Vec<f32>, Error> {
    let file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    let label = path.display().to_string();
    if meta.len() < 44 || meta.len() > MAX_HTF_WAV_BYTES {
        return Err(Error::Unsupported(format!(
            "{label}: HTF wav size {} outside [44, {MAX_HTF_WAV_BYTES}] bytes",
            meta.len()
        )));
    }
    read_htf_wav_reader(std::io::BufReader::new(file), &label)
}

fn read_htf_wav_reader<R: std::io::Read>(reader_in: R, label: &str) -> Result<Vec<f32>, Error> {
    let limited = reader_in.take(MAX_HTF_WAV_BYTES + 1);
    let mut reader = hound::WavReader::new(limited).map_err(|e| match e {
        hound::Error::IoError(io) => Error::Io(io),
        e => Error::Unsupported(format!("{label}: {e}")),
    })?;
    let spec = reader.spec();
    let ch = spec.channels as usize;
    if !(1..=MAX_HTF_WAV_CHANNELS).contains(&spec.channels) {
        return Err(Error::Unsupported(format!(
            "{label}: unsupported channel count {}",
            spec.channels
        )));
    }
    if !(MIN_HTF_WAV_RATE..=MAX_HTF_WAV_RATE).contains(&spec.sample_rate) {
        return Err(Error::Unsupported(format!(
            "{label}: unsupported sample rate {} Hz (expected {MIN_HTF_WAV_RATE}..={MAX_HTF_WAV_RATE})",
            spec.sample_rate
        )));
    }
    let frames = reader.duration() as usize;
    if frames == 0 || frames > MAX_HTF_INPUT_FRAMES {
        return Err(Error::Unsupported(format!(
            "{label}: frame count {frames} outside 1..={MAX_HTF_INPUT_FRAMES}"
        )));
    }
    let raw_ch0: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => {
            if spec.bits_per_sample != 32 {
                return Err(Error::Unsupported(format!(
                    "{label}: unsupported float bit depth {}",
                    spec.bits_per_sample
                )));
            }
            let interleaved: Vec<f32> = reader
                .samples::<f32>()
                .collect::<Result<_, _>>()
                .map_err(|e| Error::Unsupported(format!("{label}: {e}")))?;
            interleaved.chunks_exact(ch).map(|f| f[0]).collect()
        }
        hound::SampleFormat::Int => {
            let scale = match spec.bits_per_sample {
                16 => 32768.0f32,
                24 => 8_388_608.0f32,
                32 => 2_147_483_648.0f32,
                b => {
                    return Err(Error::Unsupported(format!(
                        "{label}: unsupported PCM bit depth {b}"
                    )));
                }
            };
            let interleaved: Vec<i32> = reader
                .samples::<i32>()
                .collect::<Result<_, _>>()
                .map_err(|e| Error::Unsupported(format!("{label}: {e}")))?;
            interleaved
                .chunks_exact(ch)
                .map(|f| f[0] as f32 / scale)
                .collect()
        }
    };

    if raw_ch0.is_empty() {
        return Err(Error::Unsupported(format!("{label}: empty HTF wav")));
    }
    if raw_ch0.iter().any(|v| !v.is_finite()) {
        return Err(Error::Unsupported(format!(
            "{label}: HTF wav contains NaN or Inf samples"
        )));
    }

    let mut samples = if spec.sample_rate == CAPTURE_RATE {
        raw_ch0
    } else {
        let peak = raw_ch0
            .iter()
            .map(|v| v.abs())
            .fold(0.0f32, f32::max)
            .max(1e-9);
        let as_i16: Vec<i16> = raw_ch0
            .iter()
            .map(|&v| ((v / peak) * 32767.0).round().clamp(-32768.0, 32767.0) as i16)
            .collect();
        crate::resample::resample_clip(&as_i16, spec.sample_rate, CAPTURE_RATE)
            .into_iter()
            .map(|s| (s as f32 / 32767.0) * peak)
            .collect()
    };

    if samples.len() > MAX_HTF_SAMPLES {
        samples.truncate(MAX_HTF_SAMPLES);
    }
    let energy: f64 = samples.iter().map(|&v| (v as f64) * (v as f64)).sum();
    if !energy.is_finite() || energy <= 1e-12 {
        return Err(Error::Unsupported(format!("{label}: HTF wav has zero energy")));
    }
    Ok(samples)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtual_room::VirtualAcousticRoom;

    fn write_f32_wav(path: &Path, samples: &[f32], rate: u32) {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: rate,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut w = hound::WavWriter::create(path, spec).unwrap();
        for &s in samples {
            w.write_sample(s).unwrap();
        }
        w.finalize().unwrap();
    }

    fn write_i16_wav(path: &Path, samples: &[i16], rate: u32) {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(path, spec).unwrap();
        for &s in samples {
            w.write_sample(s).unwrap();
        }
        w.finalize().unwrap();
    }

    #[test]
    fn loads_repo_board_profiles_with_expected_defaults() {
        let qemu = BoardAcousticProfile::load_board("qemu-virt").expect("load qemu-virt");
        assert_eq!(qemu.board, "qemu-virt");
        assert_eq!(qemu.calibration_status, CalibrationStatus::Parametric);
        let q_room = qemu.to_room_profile(None).expect("qemu default preset");
        assert_eq!(q_room.delay_ms, 60);
        assert_eq!(q_room.nonlinear_drive, 0.0);
        assert!(q_room.measured_htf.is_none());

        let ts = BoardAcousticProfile::load_board("thinksmart-view").expect("load thinksmart-view");
        assert_eq!(ts.board, "thinksmart-view");
        assert_eq!(ts.calibration_status, CalibrationStatus::Measured);
        assert!(ts.measured_htf().is_some());
        let ts_living = ts.to_room_profile(Some("living_room_75pct")).unwrap();
        let ts_raw = ts.to_room_profile(Some("measured_sweep")).unwrap();
        let ts_reverb = ts
            .to_room_profile(Some("kitchen_reverberant_75pct"))
            .unwrap();
        assert!(ts_living.measured_htf.is_some());
        assert_eq!(ts_living.delay_ms, 70);
        assert!((ts_living.nonlinear_drive - 1.8).abs() < 1e-5);
        assert!(ts_raw.measured_htf.is_some());
        assert_eq!(ts_raw.delay_ms, ts.measured.bulk_delay_ms.unwrap());
        assert!((ts_raw.nonlinear_drive - ts.measured.nonlinear_drive.unwrap()).abs() < 1e-4);
        // Non-default reverberant kitchen stress preset retains its declared worst-case parameters.
        assert!(ts_reverb.measured_htf.is_none());
        assert_eq!(ts_reverb.rt60_ms, 500);
        assert!((ts_reverb.nonlinear_drive - 1.8).abs() < 1e-5);
        assert!((ts_reverb.direct_to_reverb_db - 0.0).abs() < 1e-5);
    }

    #[test]
    fn plugs_in_custom_board_with_measured_float_and_pcm_htf_without_rust_changes() {
        let dir = std::env::temp_dir().join(format!(
            "quack-board-profile-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Synthetic known 2-tap impulse response: direct + 10-sample reflection (-6 dB).
        let mut htf = vec![0.0f32; 64];
        htf[0] = 0.8;
        htf[10] = -0.4;
        write_f32_wav(&dir.join("htf.wav"), &htf, CAPTURE_RATE);

        let profile_json = r#"{
          "schema_version": 1,
          "board": "radxa-zero3-custom",
          "description": "Custom third-party board with measured htf.wav",
          "calibration_status": "measured",
          "sample_rate_hz": 16000,
          "mic_channels": 2,
          "mic_spacing_m": 0.09,
          "speed_of_sound_mps": 343.0,
          "default_preset": "living_room_75pct",
          "speaker_channels": [
            { "mic_channel": 0, "coupling_db": -6.0206, "extra_delay_samples": 0.0 },
            { "mic_channel": 1, "coupling_db": -9.0, "extra_delay_samples": 2.0 }
          ],
          "presets": {
            "living_room_75pct": {
              "coupling_db": -12.0,
              "nonlinear_drive": 0.0,
              "delay_ms": 50,
              "rt60_ms": 200,
              "direct_to_reverb_db": 3.0,
              "noise_dbfs": -120.0,
              "seed": 42,
              "htf_wav": null
            }
          },
          "measured": {
            "htf_wav": "htf.wav",
            "measured_at_utc": "2026-12-27T10:00:00Z",
            "volume_levels_pct": [35, 65, 85],
            "bulk_delay_ms": 25,
            "coupling_db": -6.0206,
            "nonlinear_drive": 1.4,
            "thd_pct_by_volume": { "35": 1.1, "65": 4.8, "85": 9.2 },
            "rt60_ms": 180,
            "direct_to_reverb_db": 4.2,
            "noise_dbfs": -120.0
          }
        }"#;
        let json_path = dir.join("acoustic-profile.json");
        std::fs::write(&json_path, profile_json).unwrap();

        let board = BoardAcousticProfile::load_from_file(&json_path).expect("load custom board");
        assert_eq!(board.board, "radxa-zero3-custom");
        assert!(board.measured_htf().is_some());
        let mut room = VirtualAcousticRoom::from_board_profile(&board, None).unwrap();
        assert!(room.uses_measured_htf());
        assert_eq!(room.delay_samples(), 400); // 25 ms @ 16 kHz

        // Feed single impulse and verify exact bulk delay + exact measured HTF ratio + nonlinearity.
        let mut far = vec![0i16; 600];
        far[5] = 24_000;
        let mic = room.process_frame(&far, &[]);
        // Peak at 5 + 400 = 405, negative reflection at 415 with -0.5 amplitude ratio.
        let direct = mic[405] as f32;
        let refl = mic[415] as f32;
        assert!(direct > 6000.0, "expected strong direct tap at 405, got {direct}");
        assert!(
            ((refl / direct) + 0.5).abs() < 0.02,
            "expected measured HTF reflection ratio -0.5, got {}",
            refl / direct
        );
        assert!(mic[..405].iter().all(|&s| s == 0));

        // Verify 16-bit PCM htf.wav also loads cleanly.
        let mut htf16 = vec![0i16; 32];
        htf16[0] = 20_000;
        htf16[4] = 10_000;
        let p16 = dir.join("htf16.wav");
        write_i16_wav(&p16, &htf16, CAPTURE_RATE);
        let loaded16 = read_htf_wav(&p16).expect("read 16-bit htf");
        assert_eq!(loaded16.len(), 32);
        assert!((loaded16[4] / loaded16[0] - 0.5).abs() < 1e-3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_invalid_schema_and_path_traversal() {
        assert!(BoardAcousticProfile::from_json_str(r#"{"schema_version":99}"#, None).is_err());
        let traversal = BUILTIN_QEMU_VIRT_JSON.replace(r#""htf_wav": null"#, r#""htf_wav": "../escape.wav""#);
        assert!(BoardAcousticProfile::from_json_str(&traversal, Some(Path::new("/tmp"))).is_err());
        assert!(BoardAcousticProfile::load_board("../etc").is_err());

        // Reject invalid speaker_channels and invalid measured fields.
        let bad_ch = BUILTIN_QEMU_VIRT_JSON.replace(r#""mic_channel": 1"#, r#""mic_channel": 9"#);
        assert!(BoardAcousticProfile::from_json_str(&bad_ch, None).is_err());
        let bad_drr = BUILTIN_QEMU_VIRT_JSON.replace(r#""direct_to_reverb_db": null"#, r#""direct_to_reverb_db": 99.0"#);
        assert!(BoardAcousticProfile::from_json_str(&bad_drr, None).is_err());
        let bad_noise = BUILTIN_QEMU_VIRT_JSON.replace(r#""noise_dbfs": null"#, r#""noise_dbfs": 5.0"#);
        assert!(BoardAcousticProfile::from_json_str(&bad_noise, None).is_err());

        // Reject zero-energy, NaN, out-of-range-rate WAVs and symlink escape outside board dir.
        let dir = std::env::temp_dir().join(format!("quack-bp-neg-{}", std::process::id()));
        let outside = std::env::temp_dir().join(format!("quack-bp-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        write_f32_wav(&dir.join("zero.wav"), &vec![0.0; 64], CAPTURE_RATE);
        assert!(read_htf_wav(&dir.join("zero.wav")).is_err());
        write_f32_wav(&dir.join("nan.wav"), &[1.0, f32::NAN, 0.0], CAPTURE_RATE);
        assert!(read_htf_wav(&dir.join("nan.wav")).is_err());
        write_f32_wav(&dir.join("badrate.wav"), &[1.0, 0.2], 1_000);
        assert!(read_htf_wav(&dir.join("badrate.wav")).is_err());

        write_f32_wav(&outside.join("secret.wav"), &[1.0, 0.2, 0.0], CAPTURE_RATE);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("secret.wav"), dir.join("link.wav")).unwrap();
            let link_json = BUILTIN_QEMU_VIRT_JSON.replace(r#""htf_wav": null"#, r#""htf_wav": "link.wav""#);
            let prof = BoardAcousticProfile::from_json_str(&link_json, Some(&dir));
            assert!(prof.is_err(), "symlink escaping board directory must fail canonical containment");
        }

        // Spatial vs monaural parity: default preset with explicit htf_wav (not measured.htf_wav)
        // must load identical HTF and preserve explicit preset DRR in BOTH room and spatial views.
        write_f32_wav(&dir.join("preset_htf.wav"), &[0.9, -0.3, 0.1, 0.0], CAPTURE_RATE);
        let parity_json = r#"{
          "schema_version": 1,
          "board": "parity-board",
          "calibration_status": "parametric",
          "sample_rate_hz": 16000,
          "mic_channels": 2,
          "mic_spacing_m": 0.14,
          "speed_of_sound_mps": 343.0,
          "default_preset": "custom_explicit",
          "speaker_channels": [
            { "mic_channel": 0, "coupling_db": -12.0, "extra_delay_samples": 0.0 },
            { "mic_channel": 1, "coupling_db": -14.0, "extra_delay_samples": 2.5 }
          ],
          "presets": {
            "custom_explicit": {
              "coupling_db": -10.0,
              "nonlinear_drive": 1.2,
              "delay_ms": 55,
              "rt60_ms": 240,
              "direct_to_reverb_db": 6.5,
              "noise_dbfs": -60.0,
              "seed": 7,
              "htf_wav": "preset_htf.wav"
            }
          },
          "measured": {
            "direct_to_reverb_db": 0.5
          }
        }"#;
        let p_board = BoardAcousticProfile::from_json_str(parity_json, Some(&dir)).unwrap();
        let p_room = p_board.to_room_profile(None).unwrap();
        let p_spatial = p_board.try_to_spatial_kitchen(None).unwrap();
        assert!(p_room.measured_htf.is_some());
        assert!(p_spatial.uses_measured_htf());
        assert!((p_room.direct_to_reverb_db - 6.5).abs() < 1e-5);
        assert!((p_spatial.direct_to_reverb_db() - 6.5).abs() < 1e-5);

        // Builtin resolves embedded HTF consistently without disk directory state and exposes exact bytes.
        let b_ts = BoardAcousticProfile::builtin("thinksmart-view").unwrap();
        assert!(b_ts.to_room_profile(None).unwrap().measured_htf.is_some());
        assert!(b_ts.try_to_spatial_kitchen(None).unwrap().uses_measured_htf());
        let (ts_preset, ts_json_bytes, ts_htf_bytes) = b_ts.resolved_preset_artifacts(None).unwrap();
        assert_eq!(ts_preset, b_ts.default_preset);
        assert_eq!(ts_json_bytes, BUILTIN_THINKSMART_VIEW_JSON.as_bytes());
        assert_eq!(ts_htf_bytes.as_deref(), Some(BUILTIN_THINKSMART_VIEW_HTF_WAV));
        let (rev_preset, _, rev_htf) = b_ts
            .resolved_preset_artifacts(Some("kitchen_reverberant_75pct"))
            .unwrap();
        assert_eq!(rev_preset, "kitchen_reverberant_75pct");
        assert!(rev_htf.is_none());

        let (p_name, p_json_bytes, p_htf_bytes) = p_board.resolved_preset_artifacts(None).unwrap();
        assert_eq!(p_name, "custom_explicit");
        assert_eq!(p_json_bytes, parity_json.as_bytes());
        assert_eq!(
            p_htf_bytes.unwrap(),
            std::fs::read(dir.join("preset_htf.wav")).unwrap()
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
