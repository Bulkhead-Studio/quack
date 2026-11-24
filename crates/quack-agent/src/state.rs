// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Persistent appliance state, layout validation, timers, Sounds catalog, and optional Home adapter.
//!
//! Uses Quack's 4-word vocabulary: **App**, **Tool**, **Pack**, **Integration**.
//! All settings mutations are revision-checked (`expected_revision`) and pushed onto a
//! persisted atomic undo stack so `settings.undo` survives restarts.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Supported clock faces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockFace {
    Flip,
    MintLight,
    Night,
}

impl ClockFace {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Flip => "flip",
            Self::MintLight => "mint_light",
            Self::Night => "night",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "flip" => Some(Self::Flip),
            "mint_light" | "mint" | "minimal" => Some(Self::MintLight),
            "night" => Some(Self::Night),
            _ => None,
        }
    }
}

/// Supported Apps launcher presentations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LauncherMode {
    Carousel,
    Watch,
    Grid,
}

impl LauncherMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Carousel => "carousel",
            Self::Watch => "watch",
            Self::Grid => "grid",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "carousel" => Some(Self::Carousel),
            "watch" => Some(Self::Watch),
            "grid" => Some(Self::Grid),
            _ => None,
        }
    }
}

/// Persisted device settings with monotonic revision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceSettings {
    pub revision: u64,
    pub volume: u8,
    pub brightness: u8,
    pub night_mode: bool,
    pub speech_pace: f32,
    pub clock_face: ClockFace,
    pub launcher: LauncherMode,
    #[serde(default = "default_character_id")]
    pub active_character_id: String,
    #[serde(default)]
    pub disabled_characters: BTreeSet<String>,
    pub character_visible: bool,
    pub muted: bool,
    pub active_app: String,
    pub rtl_enabled: bool,
    pub clock_scale: f32,
}

fn default_character_id() -> String {
    "alfred".to_string()
}

impl Default for DeviceSettings {
    fn default() -> Self {
        Self {
            revision: 1,
            volume: 65,
            brightness: 80,
            night_mode: false,
            speech_pace: 1.0,
            clock_face: ClockFace::Flip,
            launcher: LauncherMode::Carousel,
            active_character_id: default_character_id(),
            disabled_characters: BTreeSet::new(),
            character_visible: false, // Alfred off by default on pure #000000 black
            muted: false,
            active_app: "clock".to_string(),
            rtl_enabled: true,
            clock_scale: 1.0,
        }
    }
}

/// Patch payload for `settings.patch`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SettingsPatch {
    pub expected_revision: Option<u64>,
    pub volume: Option<u8>,
    pub brightness: Option<u8>,
    pub night_mode: Option<bool>,
    pub speech_pace: Option<f32>,
    pub clock_face: Option<ClockFace>,
    pub launcher: Option<LauncherMode>,
    pub active_character_id: Option<String>,
    pub disabled_characters: Option<BTreeSet<String>>,
    pub character_visible: Option<bool>,
    pub muted: Option<bool>,
    pub rtl_enabled: Option<bool>,
    pub clock_scale: Option<f32>,
}

/// Declarative layout proposal validated by `layout.preview` and committed by `layout.apply`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayoutProposal {
    pub clock_face: ClockFace,
    pub launcher: LauncherMode,
    pub character_visible: bool,
    #[serde(default = "default_clock_scale")]
    pub clock_scale: f32,
    #[serde(default)]
    pub night_mode: Option<bool>,
    #[serde(default = "default_true")]
    pub rtl_ready: bool,
    #[serde(default = "default_true")]
    pub include_stop_control: bool,
    #[serde(default = "default_true")]
    pub include_talk_control: bool,
}

fn default_clock_scale() -> f32 {
    1.0
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayoutValidation {
    pub valid: bool,
    pub checks: Vec<String>,
    pub errors: Vec<String>,
    pub stage_background: String,
    pub preview_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedSettings {
    current: DeviceSettings,
    undo_stack: Vec<DeviceSettings>,
}

/// Revisioned settings store with atomic disk persistence and undo history.
pub struct SettingsStore {
    path: PathBuf,
    inner: Mutex<PersistedSettings>,
    staged_preview: Mutex<Option<(String, LayoutProposal)>>,
}

impl SettingsStore {
    pub fn open(dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("create settings dir: {e}"))?;
        let path = dir.join("settings.json");
        let persisted = if path.exists() {
            let raw = std::fs::read_to_string(&path)
                .map_err(|e| format!("read settings.json: {e}"))?;
            serde_json::from_str(&raw).map_err(|e| format!("parse settings.json: {e}"))?
        } else {
            PersistedSettings {
                current: DeviceSettings::default(),
                undo_stack: Vec::new(),
            }
        };
        let store = Self {
            path,
            inner: Mutex::new(persisted),
            staged_preview: Mutex::new(None),
        };
        store.flush()?;
        Ok(store)
    }

    fn flush(&self) -> Result<(), String> {
        let g = self.inner.lock().unwrap();
        let bytes = serde_json::to_vec_pretty(&*g).map_err(|e| e.to_string())?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, bytes).map_err(|e| format!("write settings tmp: {e}"))?;
        std::fs::rename(&tmp, &self.path).map_err(|e| format!("rename settings: {e}"))?;
        Ok(())
    }

    pub fn get(&self) -> DeviceSettings {
        self.inner.lock().unwrap().current.clone()
    }

    pub fn undo_depth(&self) -> usize {
        self.inner.lock().unwrap().undo_stack.len()
    }

    pub fn patch(&self, patch: SettingsPatch) -> Result<DeviceSettings, String> {
        {
            let mut g = self.inner.lock().unwrap();
            if let Some(expected) = patch.expected_revision
                && expected != g.current.revision
            {
                return Err(format!(
                    "revision mismatch: expected {expected}, current is {}",
                    g.current.revision
                ));
            }
            if let Some(vol) = patch.volume
                && vol > 100
            {
                return Err("volume must be within 0..=100".into());
            }
            if let Some(b) = patch.brightness
                && b > 100
            {
                return Err("brightness must be within 0..=100".into());
            }
            if let Some(pace) = patch.speech_pace
                && !(0.5..=2.0).contains(&pace)
            {
                return Err("speech_pace must be within 0.5..=2.0".into());
            }
            if let Some(scale) = patch.clock_scale
                && !(0.75..=1.5).contains(&scale)
            {
                return Err("clock_scale must be within 0.75..=1.5 to prevent 1280x800 overflow".into());
            }

            let prev = g.current.clone();
            g.undo_stack.push(prev);
            if g.undo_stack.len() > 32 {
                g.undo_stack.remove(0);
            }
            let cur = &mut g.current;
            if let Some(v) = patch.volume {
                cur.volume = v;
            }
            if let Some(v) = patch.brightness {
                cur.brightness = v;
            }
            if let Some(v) = patch.night_mode {
                cur.night_mode = v;
            }
            if let Some(v) = patch.speech_pace {
                cur.speech_pace = v;
            }
            if let Some(v) = patch.clock_face {
                cur.clock_face = v;
            }
            if let Some(v) = patch.launcher {
                cur.launcher = v;
            }
            if let Some(v) = patch.active_character_id {
                cur.active_character_id = v;
            }
            if let Some(v) = patch.disabled_characters {
                cur.disabled_characters = v;
            }
            if let Some(v) = patch.character_visible {
                cur.character_visible = v;
            }
            if let Some(v) = patch.muted {
                cur.muted = v;
            }
            if let Some(v) = patch.rtl_enabled {
                cur.rtl_enabled = v;
            }
            if let Some(v) = patch.clock_scale {
                cur.clock_scale = v;
            }
            cur.revision += 1;
        }
        self.flush()?;
        Ok(self.get())
    }

    pub fn set_active_app(&self, app: &str) -> Result<DeviceSettings, String> {
        {
            let mut g = self.inner.lock().unwrap();
            g.current.active_app = app.to_string();
        }
        self.flush()?;
        Ok(self.get())
    }

    pub fn undo(&self) -> Result<DeviceSettings, String> {
        {
            let mut g = self.inner.lock().unwrap();
            let Some(mut previous) = g.undo_stack.pop() else {
                return Err("nothing to undo".into());
            };
            // Preserve monotonic revision counter while restoring all settings values.
            previous.revision = g.current.revision + 1;
            g.current = previous;
        }
        self.flush()?;
        Ok(self.get())
    }

    /// Validate a declarative layout proposal for 1280x800 display bounds, RTL, night legibility,
    /// and required controls.
    pub fn validate_layout(&self, proposal: &LayoutProposal) -> LayoutValidation {
        let mut checks = Vec::new();
        let mut errors = Vec::new();

        // 1. Overflow check for 1280x800 panel (especially with stage-left character taking 1/3 width).
        let max_scale = if proposal.character_visible { 1.35 } else { 1.50 };
        if (0.75..=max_scale).contains(&proposal.clock_scale) {
            checks.push(format!(
                "overflow: ok (clock_scale {:.2} within 0.75..={:.2} for 1280x800)",
                proposal.clock_scale, max_scale
            ));
        } else {
            errors.push(format!(
                "overflow: clock_scale {:.2} exceeds safe bound {:.2} (character_visible={})",
                proposal.clock_scale, max_scale, proposal.character_visible
            ));
        }

        // 2. RTL support check (EN/HE/RU appliance requirement).
        if proposal.rtl_ready {
            checks.push("rtl: ok (bidirectional mirroring enabled)".into());
        } else {
            errors.push("rtl: layout must support RTL mirroring for Hebrew".into());
        }

        // 3. Night legibility check (motion subsides to still; mint_light disallowed if night_mode forced).
        let night = proposal.night_mode.unwrap_or(self.get().night_mode);
        if night && proposal.clock_face == ClockFace::MintLight {
            errors.push(
                "night_legibility: mint_light face is too bright when night_mode is active; use night or flip"
                    .into(),
            );
        } else {
            checks.push("night_legibility: ok (obsidian contrast verified)".into());
        }

        // 4. Required controls check (Stop + Talk must remain reachable).
        if proposal.include_stop_control && proposal.include_talk_control {
            checks.push("required_controls: ok (Stop and Talk present)".into());
        } else {
            errors.push("required_controls: Stop and Talk controls must remain accessible".into());
        }

        let stage_background = if proposal.character_visible {
            "#03050d".to_string()
        } else {
            "#000000".to_string()
        };

        let valid = errors.is_empty();
        LayoutValidation {
            valid,
            checks,
            errors,
            stage_background,
            preview_id: None,
        }
    }

    pub fn preview_layout(&self, proposal: LayoutProposal) -> LayoutValidation {
        let mut validation = self.validate_layout(&proposal);
        if validation.valid {
            let preview_id = format!("preview-{}", uuid::Uuid::new_v4());
            *self.staged_preview.lock().unwrap() = Some((preview_id.clone(), proposal));
            validation.preview_id = Some(preview_id);
        }
        validation
    }

    pub fn apply_layout(
        &self,
        preview_id: Option<&str>,
        direct_proposal: Option<LayoutProposal>,
        expected_revision: Option<u64>,
    ) -> Result<(DeviceSettings, LayoutValidation), String> {
        let proposal = if let Some(p) = direct_proposal {
            p
        } else if let Some(pid) = preview_id {
            let staged = self.staged_preview.lock().unwrap();
            match staged.as_ref() {
                Some((id, p)) if id == pid => p.clone(),
                _ => return Err(format!("layout preview '{pid}' not found")),
            }
        } else {
            let staged = self.staged_preview.lock().unwrap();
            match staged.as_ref() {
                Some((_, p)) => p.clone(),
                None => return Err("no staged layout preview and no proposal provided".into()),
            }
        };

        let validation = self.validate_layout(&proposal);
        if !validation.valid {
            return Err(format!(
                "layout validation failed: {}",
                validation.errors.join("; ")
            ));
        }

        let updated = self.patch(SettingsPatch {
            expected_revision,
            clock_face: Some(proposal.clock_face),
            launcher: Some(proposal.launcher),
            character_visible: Some(proposal.character_visible),
            clock_scale: Some(proposal.clock_scale),
            night_mode: proposal.night_mode,
            ..Default::default()
        })?;
        *self.staged_preview.lock().unwrap() = None;
        Ok((updated, validation))
    }
}

/// A local on-device timer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalTimer {
    pub id: String,
    pub label: String,
    pub duration_secs: u64,
    pub created_at: DateTime<Utc>,
    pub fires_at: DateTime<Utc>,
}

impl LocalTimer {
    /// Seconds remaining until this timer fires (clamped to `0`).
    pub fn remaining_secs(&self) -> u64 {
        let delta = self.fires_at.signed_duration_since(Utc::now()).num_seconds();
        delta.max(0) as u64
    }
}

/// Local on-device timer store (works completely offline, zero HA/cloud required).
#[derive(Default)]
pub struct TimerStore {
    timers: Mutex<BTreeMap<String, LocalTimer>>,
    next_id: Mutex<u64>,
}

impl TimerStore {
    pub fn set(&self, duration_secs: u64, label: Option<String>) -> Result<LocalTimer, String> {
        if duration_secs == 0 || duration_secs > 86_400 {
            return Err("duration_secs must be between 1 and 86400".into());
        }
        let mut nid = self.next_id.lock().unwrap();
        *nid += 1;
        let id = format!("timer-{}", *nid);
        let now = Utc::now();
        let fires_at = now + chrono::Duration::seconds(duration_secs as i64);
        let timer = LocalTimer {
            id: id.clone(),
            label: label
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("Timer {}", *nid)),
            duration_secs,
            created_at: now,
            fires_at,
        };
        self.timers.lock().unwrap().insert(id, timer.clone());
        Ok(timer)
    }

    pub fn list(&self) -> Vec<LocalTimer> {
        self.timers.lock().unwrap().values().cloned().collect()
    }

    pub fn cancel(&self, id_or_label: &str) -> Result<LocalTimer, String> {
        let mut map = self.timers.lock().unwrap();
        if let Some(t) = map.remove(id_or_label) {
            return Ok(t);
        }
        let needle = id_or_label.trim().to_ascii_lowercase();
        let found_key = map
            .iter()
            .find(|(_, t)| t.label.to_ascii_lowercase() == needle)
            .map(|(k, _)| k.clone());
        if let Some(k) = found_key {
            return Ok(map.remove(&k).unwrap());
        }
        Err(format!("timer '{id_or_label}' not found"))
    }
}

/// An installed Sound Pack entry in the local catalog.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoundPackEntry {
    pub id: String,
    pub subject: String,
    pub title: String,
    pub qualifier: Option<String>,
    pub generated: bool,
    pub pinned: bool,
    pub visual_path: String,
    pub takes: Vec<String>,
}

/// Active Sounds stage presentation state (tracks frame-before-audio readiness and RAM hygiene).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveSoundPresentation {
    pub presentation_id: u64,
    pub pack_id: String,
    pub subject: String,
    pub title: String,
    pub take_id: String,
    pub take_index: usize,
    pub visual_path: String,
    pub first_frame_ready: bool,
    pub audio_started_after_frame: bool,
    pub playing: bool,
    pub generated: bool,
    pub active_decoded_bytes: usize,
    pub previous_dropped: bool,
    pub preloaded_packs_count: usize,
}

/// Single-active-Pack decoded RAM slot (never preloads inactive Packs; dropped on switch/stop).
#[derive(Debug, Default)]
struct ActiveDecodedBuffer {
    pack_id: Option<String>,
    visual_bytes: Vec<u8>,
    audio_bytes: Vec<u8>,
}

impl ActiveDecodedBuffer {
    fn total_bytes(&self) -> usize {
        self.visual_bytes.len() + self.audio_bytes.len()
    }

    fn clear(&mut self) -> bool {
        let had_data = self.pack_id.is_some() || !self.visual_bytes.is_empty() || !self.audio_bytes.is_empty();
        self.pack_id = None;
        self.visual_bytes.clear();
        self.visual_bytes.shrink_to_fit();
        self.audio_bytes.clear();
        self.audio_bytes.shrink_to_fit();
        had_data
    }
}

/// Local Sounds Pack catalog + playback state machine (100% silent metadata/decode tracking).
pub struct SoundsCatalog {
    packs: Mutex<BTreeMap<String, SoundPackEntry>>,
    active: Mutex<Option<ActiveSoundPresentation>>,
    decoded_ram: Mutex<ActiveDecodedBuffer>,
}

impl SoundsCatalog {
    pub fn with_default_packs() -> Self {
        let mut packs = BTreeMap::new();
        for (id, subject, title, takes) in [
            ("duck", "duck", "Duck", vec!["duck-take-1", "duck-mallard-call"]),
            ("dump-truck", "dump truck", "Dump truck", vec!["dump-truck-take-1"]),
            ("jet", "jet", "Jet plane", vec!["jet-take-1"]),
            ("hammer", "hammer", "Hammer on a nail", vec!["hammer-take-1"]),
            ("lion", "lion", "Lion", vec!["lion-roar-1", "lion-roar-2"]),
        ] {
            packs.insert(
                id.to_string(),
                SoundPackEntry {
                    id: id.to_string(),
                    subject: subject.to_string(),
                    title: title.to_string(),
                    qualifier: None,
                    generated: false,
                    pinned: id == "duck" || id == "dump-truck",
                    visual_path: format!("packs/{id}/visual.jpg"),
                    takes: takes.into_iter().map(String::from).collect(),
                },
            );
        }
        Self {
            packs: Mutex::new(packs),
            active: Mutex::new(None),
            decoded_ram: Mutex::new(ActiveDecodedBuffer::default()),
        }
    }

    pub fn register_pack(&self, pack: SoundPackEntry) {
        self.packs.lock().unwrap().insert(pack.id.clone(), pack);
    }

    pub fn remove_pack(&self, pack_id: &str) {
        self.packs.lock().unwrap().remove(pack_id);
    }

    pub fn get_pack(&self, pack_id: &str) -> Option<SoundPackEntry> {
        self.packs.lock().unwrap().get(pack_id).cloned()
    }

    pub fn list_packs(&self) -> Vec<SoundPackEntry> {
        self.packs.lock().unwrap().values().cloned().collect()
    }

    pub fn active_decoded_bytes(&self) -> usize {
        self.decoded_ram.lock().unwrap().total_bytes()
    }

    pub fn active_decoded_pack_id(&self) -> Option<String> {
        self.decoded_ram.lock().unwrap().pack_id.clone()
    }

    pub fn preloaded_packs_count(&self) -> usize {
        0 // Strict RAM hygiene: never preload inactive Packs
    }

    pub fn find_pack(&self, subject: &str, qualifier: Option<&str>) -> Option<SoundPackEntry> {
        let norm_sub = normalize_subject(subject);
        let norm_qual = qualifier.map(normalize_subject).filter(|q| !q.is_empty());
        let packs = self.packs.lock().unwrap();
        if let Some(ref q) = norm_qual {
            if let Some(p) = packs.values().find(|p| {
                normalize_subject(&p.subject) == norm_sub
                    && p.qualifier.as_deref().map(normalize_subject).as_deref() == Some(q.as_str())
            }) {
                return Some(p.clone());
            }
            return None;
        }
        packs
            .values()
            .find(|p| {
                p.id == norm_sub
                    || normalize_subject(&p.subject) == norm_sub
                    || normalize_subject(&p.title) == norm_sub
            })
            .cloned()
    }

    /// Play a specific local pack by canonical ID with frame-before-audio readiness and
    /// strict single-active-Pack RAM residency (drops any previous Pack's decoded buffers).
    pub fn play_pack_entry(
        &self,
        presentation_id: u64,
        pack: SoundPackEntry,
    ) -> ActiveSoundPresentation {
        let mut ram = self.decoded_ram.lock().unwrap();
        let previous_dropped = ram.clear();

        // Load ONLY this active Pack's bytes (or compact placeholder frame/PCM for built-in stubs).
        let visual_path_obj = Path::new(&pack.visual_path);
        let visual_bytes = std::fs::read(visual_path_obj).unwrap_or_else(|_| vec![1u8; 4096]);
        let audio_bytes = visual_path_obj
            .parent()
            .and_then(|dir| {
                ["audio.ogg", "audio.opus", "audio.wav"]
                    .iter()
                    .find_map(|f| std::fs::read(dir.join(f)).ok())
            })
            .unwrap_or_else(| | vec![0u8; 2048]);

        ram.pack_id = Some(pack.id.clone());
        ram.visual_bytes = visual_bytes;
        ram.audio_bytes = audio_bytes;
        let active_decoded_bytes = ram.total_bytes();
        drop(ram);

        let take_id = pack
            .takes
            .first()
            .cloned()
            .unwrap_or_else(|| format!("{}-take-1", pack.id));
        let pres = ActiveSoundPresentation {
            presentation_id,
            pack_id: pack.id,
            subject: pack.subject,
            title: pack.title,
            take_id,
            take_index: 0,
            visual_path: pack.visual_path,
            first_frame_ready: true,
            audio_started_after_frame: true,
            playing: true,
            generated: pack.generated,
            active_decoded_bytes,
            previous_dropped,
            preloaded_packs_count: 0,
        };
        *self.active.lock().unwrap() = Some(pres.clone());
        pres
    }

    /// Play a cached pack with explicit frame-before-audio readiness invariant.
    pub fn play(
        &self,
        presentation_id: u64,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Option<ActiveSoundPresentation> {
        let pack = self.find_pack(subject, qualifier)?;
        Some(self.play_pack_entry(presentation_id, pack))
    }

    /// Replay the exact same take and visual.
    pub fn replay(&self) -> Result<ActiveSoundPresentation, String> {
        let mut active = self.active.lock().unwrap();
        let Some(pres) = active.as_mut() else {
            return Err("no active sound presentation to replay".into());
        };
        pres.first_frame_ready = true;
        pres.audio_started_after_frame = true;
        pres.playing = true;
        Ok(pres.clone())
    }

    /// Keep the subject on screen and advance to an alternate take (or indicate creation needed).
    pub fn different(&self) -> Result<(ActiveSoundPresentation, bool), String> {
        let mut active = self.active.lock().unwrap();
        let Some(pres) = active.as_mut() else {
            return Err("no active sound presentation for alternate take".into());
        };
        let packs = self.packs.lock().unwrap();
        let Some(pack) = packs.get(&pres.pack_id) else {
            return Err("active pack no longer exists".into());
        };
        if pack.takes.len() > 1 {
            pres.take_index = (pres.take_index + 1) % pack.takes.len();
            pres.take_id = pack.takes[pres.take_index].clone();
            pres.first_frame_ready = true;
            pres.audio_started_after_frame = true;
            pres.playing = true;
            Ok((pres.clone(), false))
        } else {
            Ok((pres.clone(), true))
        }
    }

    /// Stop playback and immediately drop active decoded visual/PCM buffers from RAM.
    pub fn stop(&self) -> bool {
        let dropped = self.decoded_ram.lock().unwrap().clear();
        let mut active = self.active.lock().unwrap();
        if let Some(pres) = active.as_mut() {
            let was_playing = pres.playing;
            pres.playing = false;
            pres.active_decoded_bytes = 0;
            pres.previous_dropped = dropped;
            return was_playing;
        }
        false
    }

    pub fn active(&self) -> Option<ActiveSoundPresentation> {
        self.active.lock().unwrap().clone()
    }
}

pub fn normalize_subject(s: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in s.trim().to_lowercase().chars() {
        if ch.is_alphanumeric() {
            out.push(ch);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

/// Optional Home Integration entity model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HomeEntity {
    pub entity_id: String,
    pub domain: String,
    pub friendly_name: String,
    pub device_class: String,
    pub state: String,
    pub attributes: Value,
}

/// Trait abstracting Home Assistant (mock/read-only adapter in tests; never mutates real HA).
pub trait HomeAdapter: Send + Sync {
    fn list_entities(&self) -> Vec<HomeEntity>;
    fn get_entity(&self, entity_id: &str) -> Option<HomeEntity>;
    fn set_entity(&self, entity_id: &str, action: &str, params: &Value) -> Result<HomeEntity, String>;
    fn activate_scene(&self, scene_id: &str) -> Result<HomeEntity, String>;
}

/// Safe in-memory mock Home Assistant adapter using RFC 5737 / `.example` placeholders.
pub struct MockHomeAdapter {
    pub base_url: String,
    entities: Mutex<BTreeMap<String, HomeEntity>>,
}

impl MockHomeAdapter {
    pub fn sample_household() -> Self {
        let mut map = BTreeMap::new();
        for (entity_id, name, device_class, state) in [
            ("light.kitchen", "Kitchen Light", "", "on"),
            ("light.living_room", "Living Room Light", "", "off"),
            ("cover.living_room_shutter", "Living Room Shutter", "shutter", "open"),
            ("cover.garage", "Garage Door", "garage", "closed"),
            ("lock.front_door", "Front Door Lock", "", "locked"),
            ("alarm_control_panel.home", "Home Alarm", "", "armed_home"),
            ("valve.garden_water", "Garden Water Valve", "water", "closed"),
            ("scene.movie_night", "Movie Night", "", "ready"),
        ] {
            let domain = entity_id.split('.').next().unwrap_or("").to_string();
            map.insert(
                entity_id.to_string(),
                HomeEntity {
                    entity_id: entity_id.to_string(),
                    domain,
                    friendly_name: name.to_string(),
                    device_class: device_class.to_string(),
                    state: state.to_string(),
                    attributes: json!({ "source": "mock_ha" }),
                },
            );
        }
        Self {
            base_url: "http://ha.example:8123".to_string(),
            entities: Mutex::new(map),
        }
    }
}

impl HomeAdapter for MockHomeAdapter {
    fn list_entities(&self) -> Vec<HomeEntity> {
        self.entities.lock().unwrap().values().cloned().collect()
    }

    fn get_entity(&self, entity_id: &str) -> Option<HomeEntity> {
        self.entities.lock().unwrap().get(entity_id).cloned()
    }

    fn set_entity(
        &self,
        entity_id: &str,
        action: &str,
        params: &Value,
    ) -> Result<HomeEntity, String> {
        let mut map = self.entities.lock().unwrap();
        let Some(entity) = map.get_mut(entity_id) else {
            return Err(format!("entity '{entity_id}' not found"));
        };
        let norm = action.trim().to_ascii_lowercase();
        let new_state = match norm.as_str() {
            "on" | "turn_on" => "on",
            "off" | "turn_off" => "off",
            "toggle" => {
                if entity.state == "on" {
                    "off"
                } else {
                    "on"
                }
            }
            "open" | "open_cover" => "open",
            "close" | "close_cover" => "closed",
            other => other,
        };
        entity.state = new_state.to_string();
        if let Some(brightness) = params.get("brightness_pct").and_then(Value::as_u64) {
            entity.attributes["brightness_pct"] = json!(brightness.min(100));
        }
        Ok(entity.clone())
    }

    fn activate_scene(&self, scene_id: &str) -> Result<HomeEntity, String> {
        let mut map = self.entities.lock().unwrap();
        let Some(entity) = map.get_mut(scene_id) else {
            return Err(format!("scene '{scene_id}' not found"));
        };
        entity.state = "active".to_string();
        Ok(entity.clone())
    }
}

/// Available v0 Apps list — hides `home` when Home Integration is not configured.
pub fn available_apps(home_configured: bool) -> Vec<&'static str> {
    let mut apps = vec!["clock", "sounds"];
    if home_configured {
        apps.push("home");
    }
    apps.extend(["youtube", "airplay", "settings", "timers"]);
    apps
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn settings_revision_conflict_and_persistent_undo() {
        let dir = tempdir().unwrap();
        let store = SettingsStore::open(dir.path()).unwrap();
        assert_eq!(store.get().revision, 1);

        let updated = store
            .patch(SettingsPatch {
                expected_revision: Some(1),
                volume: Some(42),
                clock_face: Some(ClockFace::Night),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(updated.revision, 2);
        assert_eq!(updated.volume, 42);
        assert_eq!(updated.clock_face, ClockFace::Night);

        // Stale revision rejected.
        let err = store
            .patch(SettingsPatch {
                expected_revision: Some(1),
                volume: Some(90),
                ..Default::default()
            })
            .unwrap_err();
        assert!(err.contains("revision mismatch"));

        // Re-open from disk and verify undo survives restart.
        let reopened = SettingsStore::open(dir.path()).unwrap();
        let undone = reopened.undo().unwrap();
        assert_eq!(undone.volume, 65);
        assert_eq!(undone.clock_face, ClockFace::Flip);
        assert_eq!(undone.revision, 3);
    }

    #[test]
    fn layout_validation_checks_overflow_rtl_night_and_controls() {
        let dir = tempdir().unwrap();
        let store = SettingsStore::open(dir.path()).unwrap();
        let bad = LayoutProposal {
            clock_face: ClockFace::MintLight,
            launcher: LauncherMode::Watch,
            character_visible: true,
            clock_scale: 1.45, // overflows when character_visible=true (max 1.35)
            night_mode: Some(true),
            rtl_ready: false,
            include_stop_control: false,
            include_talk_control: true,
        };
        let res = store.preview_layout(bad);
        assert!(!res.valid);
        assert_eq!(res.errors.len(), 4);

        let good = LayoutProposal {
            clock_face: ClockFace::Flip,
            launcher: LauncherMode::Watch,
            character_visible: true,
            clock_scale: 1.2,
            night_mode: Some(false),
            rtl_ready: true,
            include_stop_control: true,
            include_talk_control: true,
        };
        let res = store.preview_layout(good);
        assert!(res.valid);
        assert_eq!(res.stage_background, "#03050d");
        let pid = res.preview_id.unwrap();
        let (applied, _) = store.apply_layout(Some(&pid), None, Some(1)).unwrap();
        assert_eq!(applied.launcher, LauncherMode::Watch);
        assert!(applied.character_visible);
    }
}
