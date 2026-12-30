// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Camera configuration, wall selection, and the shared voice/MCP tool interface.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adk_core::{AdkError, ErrorCategory, ErrorComponent, Result as AdkResult, Tool, ToolContext};
use async_trait::async_trait;
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use thiserror::Error;

pub use crate::cameras_providers::{
    CameraAggregator, CameraOverrideConfig, CameraPreset, CameraPresetStore, CameraProvider,
    CameraSourceConfig, CameraSourceRef, CamerasConfig, DEFAULT_CAMERA_REFRESH_SECONDS,
    Go2RtcProvider, HaCameraAuth, HaStreamPreference, HomeAssistantCameraProvider,
    HttpPluginProvider, ManualRtspProvider, ProviderBatch, ProviderCamera, ProviderHealth,
    StreamQuality, StreamTransport, glob_match, merge_provider_catalogs, resolve_env_secret,
    slugify_camera_id, strip_url_credentials,
};

pub const MAX_CAMERA_SLOTS: usize = 4;
pub const TOOL_NAMES: [&str; 12] = [
    "cameras.list",
    "cameras.open",
    "cameras.show",
    "cameras.set_layout",
    "cameras.select_slot",
    "cameras.set_audio",
    "cameras.back",
    "cameras.set_constant_monitor",
    "cameras.close",
    "cameras.save_preset",
    "cameras.delete_preset",
    "cameras.refresh",
];

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RtspTransport {
    #[default]
    Tcp,
    Udp,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CameraSourceKind {
    #[default]
    Manual,
    HomeAssistant,
    #[serde(rename = "go2rtc")]
    Go2Rtc,
    LocalDevice,
    HttpPlugin,
}

impl CameraSourceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::HomeAssistant => "home_assistant",
            Self::Go2Rtc => "go2rtc",
            Self::LocalDevice => "local_device",
            Self::HttpPlugin => "http_plugin",
        }
    }

    pub const fn default_badge(self) -> &'static str {
        match self {
            Self::Manual => "Direct",
            Self::HomeAssistant => "HA",
            Self::Go2Rtc => "go2rtc",
            Self::LocalDevice => "Local",
            Self::HttpPlugin => "Plugin",
        }
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CameraDescriptor {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub main_url: String,
    pub sub_url: Option<String>,
    pub snapshot_url: Option<String>,
    #[serde(default)]
    pub rtsp_transport: RtspTransport,
    #[serde(default = "enabled")]
    pub has_audio: bool,
    #[serde(default = "enabled")]
    pub always_on: bool,
    #[serde(default)]
    pub source: CameraSourceKind,
    #[serde(default)]
    pub room: Option<String>,
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default)]
    pub external_id: Option<String>,
    #[serde(default)]
    pub source_badge: Option<String>,
    #[serde(default)]
    pub fallback_sources: Vec<CameraSourceRef>,
}

impl fmt::Debug for CameraDescriptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CameraDescriptor")
            .field("id", &self.id)
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

const fn enabled() -> bool {
    true
}

impl CameraDescriptor {
    pub fn stream_url(&self, layout: CameraLayout) -> Option<&str> {
        let main = Some(self.main_url.as_str()).filter(|url| !url.is_empty());
        let sub = self.sub_url.as_deref().filter(|url| !url.is_empty());
        if layout == CameraLayout::OneUp {
            main.or(sub)
        } else {
            sub.or(main)
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "u8", into = "u8")]
#[repr(u8)]
pub enum CameraLayout {
    #[default]
    OneUp = 1,
    TwoUp = 2,
    ThreeUp = 3,
    FourUp = 4,
}

impl CameraLayout {
    pub const fn slots(self) -> usize {
        self as usize
    }
}

impl TryFrom<u8> for CameraLayout {
    type Error = CameraError;

    fn try_from(count: u8) -> Result<Self, Self::Error> {
        match count {
            1 => Ok(Self::OneUp),
            2 => Ok(Self::TwoUp),
            3 => Ok(Self::ThreeUp),
            4 => Ok(Self::FourUp),
            _ => Err(CameraError::InvalidLayout),
        }
    }
}

impl From<CameraLayout> for u8 {
    fn from(layout: CameraLayout) -> Self {
        layout as u8
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CameraAudioMode {
    Solo,
    Unmute,
    Mute,
    MuteAll,
}

#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CameraStatus {
    #[default]
    Inactive,
    Connecting,
    Live,
    Offline,
    Snapshot,
    ShutterClosed,
    Asleep,
}

impl CameraStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inactive => "inactive",
            Self::Connecting => "connecting",
            Self::Live => "live",
            Self::Offline => "offline",
            Self::Snapshot => "snapshot",
            Self::ShutterClosed => "shutter_closed",
            Self::Asleep => "asleep",
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum CameraError {
    #[error("no cameras configured")]
    NoCameras,
    #[error("camera not found")]
    NotFound,
    #[error("camera name matches more than one camera")]
    Ambiguous,
    #[error("camera is outside the active wall")]
    NotVisible,
    #[error("camera has no audio")]
    NoAudio,
    #[error("choose a layout from 1 through 4")]
    InvalidLayout,
    #[error("choose a slot in the active layout")]
    InvalidSlot,
    #[error("choose distinct cameras that fit the layout")]
    InvalidSelection,
    #[error("camera IDs must be nonempty and unique")]
    InvalidId,
    #[error("invalid camera URL")]
    InvalidUrl,
    #[error("invalid camera URL environment placeholder")]
    InvalidPlaceholder,
    #[error("a camera URL environment variable is missing")]
    MissingVariable,
    #[error("could not discover camera streams")]
    Discovery,
    #[error("camera preset not found")]
    PresetNotFound,
    #[error("camera preset name must be nonempty")]
    InvalidPreset,
    #[error("camera provider unavailable")]
    ProviderUnavailable,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Selection {
    layout: CameraLayout,
    slots: Vec<String>,
}

/// Shared application state. Hold the caller's mutex only for a state transition or a read.
#[derive(Clone)]
pub struct CamerasState {
    configured: Vec<CameraDescriptor>,
    discovered: Vec<CameraDescriptor>,
    selection: Selection,
    previous_grid: Option<Selection>,
    unmuted: BTreeSet<String>,
    statuses: BTreeMap<String, CameraStatus>,
    open: bool,
    constant_monitor: bool,
    presets: Vec<CameraPreset>,
    preset_store: Option<Arc<CameraPresetStore>>,
    sources_health: Vec<ProviderHealth>,
}

impl PartialEq for CamerasState {
    fn eq(&self, other: &Self) -> bool {
        self.configured == other.configured
            && self.discovered == other.discovered
            && self.selection == other.selection
            && self.previous_grid == other.previous_grid
            && self.unmuted == other.unmuted
            && self.statuses == other.statuses
            && self.open == other.open
            && self.constant_monitor == other.constant_monitor
            && self.presets == other.presets
            && self.sources_health == other.sources_health
    }
}

impl Eq for CamerasState {}

impl Default for CamerasState {
    fn default() -> Self {
        Self {
            configured: Vec::new(),
            discovered: Vec::new(),
            selection: Selection::default(),
            previous_grid: None,
            unmuted: BTreeSet::new(),
            statuses: BTreeMap::new(),
            open: false,
            constant_monitor: true,
            presets: Vec::new(),
            preset_store: None,
            sources_health: Vec::new(),
        }
    }
}

impl CamerasState {
    pub fn new(configured: Vec<CameraDescriptor>) -> Result<Self, CameraError> {
        let mut ids = BTreeSet::new();
        if !configured
            .iter()
            .all(|cam| !cam.id.trim().is_empty() && ids.insert(&cam.id))
        {
            return Err(CameraError::InvalidId);
        }
        Ok(Self {
            configured,
            ..Self::default()
        })
    }

    pub fn attach_preset_store(&mut self, store: Arc<CameraPresetStore>) {
        if let Ok(loaded) = store.list() {
            self.presets = loaded;
        }
        self.preset_store = Some(store);
    }

    /// Replace the unified catalog produced by [`CameraAggregator::refresh_all`], preserving
    /// active slots, mute state, and statuses for all surviving camera IDs.
    pub fn replace_catalog(
        &mut self,
        merged: Vec<CameraDescriptor>,
        health: Vec<ProviderHealth>,
    ) {
        let mut ids = BTreeSet::new();
        self.configured.clear();
        self.discovered = merged
            .into_iter()
            .filter(|cam| !cam.id.trim().is_empty() && ids.insert(cam.id.clone()))
            .collect();
        self.sources_health = health;
        self.reconcile_after_catalog_change(&ids);
    }

    /// Refresh discovered entries after a successful discovery. Manual IDs take precedence.
    pub fn replace_discovered(&mut self, descriptors: Vec<CameraDescriptor>) {
        let mut ids: BTreeSet<_> = self.configured.iter().map(|cam| cam.id.clone()).collect();
        self.discovered = descriptors
            .into_iter()
            .filter(|cam| !cam.id.trim().is_empty() && ids.insert(cam.id.clone()))
            .collect();
        self.reconcile_after_catalog_change(&ids);
    }

    fn reconcile_after_catalog_change(&mut self, ids: &BTreeSet<String>) {
        self.selection.slots.retain(|id| ids.contains(id));
        if let Some(grid) = &mut self.previous_grid {
            grid.slots.retain(|id| ids.contains(id));
        }
        self.unmuted.retain(|id| ids.contains(id));
        self.statuses.retain(|id, _| ids.contains(id));
        if self.has_cameras() {
            if self.open {
                let mut selection = self.selection.clone();
                self.fill(&mut selection);
                self.selection = selection;
                self.retain_visible_audio();
            }
        } else {
            self.close();
        }
    }

    pub fn has_same_wall_selection(&self, other: &Self) -> bool {
        self.configured == other.configured && self.discovered == other.discovered
            && self.selection == other.selection && self.unmuted == other.unmuted
            && self.open == other.open && self.constant_monitor == other.constant_monitor
    }

    /// True when both active streams and picker UI metadata (presets) are unchanged.
    pub fn has_same_wall_ui(&self, other: &Self) -> bool {
        self.has_same_wall_selection(other) && self.presets == other.presets
    }

    pub fn presets(&self) -> &[CameraPreset] {
        &self.presets
    }

    pub fn sources_health(&self) -> &[ProviderHealth] {
        &self.sources_health
    }

    pub fn save_preset(
        &mut self,
        name: &str,
        cameras: Option<&[String]>,
        layout: Option<CameraLayout>,
        audio: Option<&[String]>,
    ) -> Result<CameraPreset, CameraError> {
        let clean_name = name.trim();
        if clean_name.is_empty() {
            return Err(CameraError::InvalidPreset);
        }
        let id = slugify_camera_id(clean_name);
        if id.is_empty() {
            return Err(CameraError::InvalidPreset);
        }
        let (final_layout, slots, unmuted) = if let Some(cam_names) = cameras {
            if cam_names.is_empty() || cam_names.len() > MAX_CAMERA_SLOTS {
                return Err(CameraError::InvalidSelection);
            }
            let resolved: Vec<String> = cam_names
                .iter()
                .map(|n| self.resolve(n).map(|c| c.id.clone()))
                .collect::<Result<_, _>>()?;
            let distinct: BTreeSet<_> = resolved.iter().collect();
            if distinct.len() != resolved.len() {
                return Err(CameraError::InvalidSelection);
            }
            let target_layout =
                layout.unwrap_or(CameraLayout::try_from(resolved.len() as u8)?);
            if resolved.len() > target_layout.slots() {
                return Err(CameraError::InvalidSelection);
            }
            let audio_ids = match audio {
                Some(names) => names
                    .iter()
                    .map(|n| {
                        let cam = self.resolve(n)?;
                        if !resolved.contains(&cam.id) {
                            return Err(CameraError::NotVisible);
                        }
                        if !cam.has_audio {
                            return Err(CameraError::NoAudio);
                        }
                        Ok(cam.id.clone())
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                None => Vec::new(),
            };
            (target_layout, resolved, audio_ids)
        } else {
            if !self.open || self.selection.slots.is_empty() {
                return Err(CameraError::NotVisible);
            }
            let target_layout = layout.unwrap_or(self.selection.layout);
            let slots: Vec<String> = self
                .selection
                .slots
                .iter()
                .take(target_layout.slots())
                .cloned()
                .collect();
            let audio_ids = match audio {
                Some(names) => names
                    .iter()
                    .map(|n| self.resolve(n).map(|c| c.id.clone()))
                    .collect::<Result<Vec<_>, _>>()?,
                None => self
                    .unmuted
                    .iter()
                    .filter(|id| slots.contains(id))
                    .cloned()
                    .collect(),
            };
            (target_layout, slots, audio_ids)
        };

        let preset = CameraPreset {
            id: id.clone(),
            name: clean_name.to_string(),
            layout: final_layout,
            slots,
            unmuted,
        };
        if let Some(store) = &self.preset_store {
            let _ = store.upsert(&preset);
        }
        if let Some(existing) = self.presets.iter_mut().find(|p| p.id == id) {
            *existing = preset.clone();
        } else {
            self.presets.push(preset.clone());
        }
        Ok(preset)
    }

    /// Pin the currently open wall view with either a custom name or an automatic clean label
    /// such as `"Nursery + Entrance"` or `"All 4"`.
    pub fn pin_current_view(&mut self, custom_name: Option<&str>) -> Result<CameraPreset, CameraError> {
        if !self.open || self.selection.slots.is_empty() {
            return Err(CameraError::NotVisible);
        }
        let auto_name = if let Some(name) = custom_name.map(str::trim).filter(|s| !s.is_empty()) {
            name.to_string()
        } else {
            let names: Vec<String> = self
                .active_slots()
                .map(|c| c.name.clone())
                .collect();
            match names.len() {
                0 => return Err(CameraError::NotVisible),
                1 => names[0].clone(),
                2 => format!("{} + {}", names[0], names[1]),
                n => format!("All {n}"),
            }
        };
        self.save_preset(&auto_name, None, None, None)
    }

    fn resolve_preset(&self, query: &str) -> Result<CameraPreset, CameraError> {
        let trimmed = query.trim();
        if let Some(p) = self.presets.iter().find(|p| p.id == trimmed) {
            return Ok(p.clone());
        }
        let q = normalize(trimmed);
        if q.is_empty() {
            return Err(CameraError::PresetNotFound);
        }
        let mut best: (usize, Option<&CameraPreset>, bool) = (0, None, false);
        for preset in &self.presets {
            let score = [&preset.id, &preset.name]
                .into_iter()
                .map(|label| match_score(&q, &normalize(label)))
                .max()
                .unwrap_or(0);
            if score > best.0 {
                best = (score, Some(preset), false);
            } else if score > 0 && score == best.0 {
                best.2 = true;
            }
        }
        if best.2 {
            return Err(CameraError::Ambiguous);
        }
        best.1.cloned().ok_or(CameraError::PresetNotFound)
    }

    pub fn open_preset(&mut self, query: &str) -> Result<(), CameraError> {
        let preset = self.resolve_preset(query)?;
        let available_slots: Vec<String> = preset
            .slots
            .iter()
            .filter(|id| self.camera(id).is_some())
            .cloned()
            .collect();
        if available_slots.is_empty() {
            return Err(CameraError::NotFound);
        }
        let available_audio: Vec<String> = preset
            .unmuted
            .iter()
            .filter(|id| {
                available_slots.contains(id)
                    && self.camera(id).is_some_and(|c| c.has_audio)
            })
            .cloned()
            .collect();
        self.open(
            Some(&available_slots),
            Some(preset.layout),
            Some(&available_audio),
        )
    }

    pub fn delete_preset(&mut self, query: &str) -> Result<(), CameraError> {
        let preset = self.resolve_preset(query)?;
        self.presets.retain(|p| p.id != preset.id);
        if let Some(store) = &self.preset_store {
            let _ = store.delete(&preset.id);
        }
        Ok(())
    }

    pub fn cameras(&self) -> impl Iterator<Item = &CameraDescriptor> {
        self.configured.iter().chain(&self.discovered)
    }

    pub fn has_cameras(&self) -> bool {
        self.cameras().next().is_some()
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn layout(&self) -> CameraLayout {
        self.selection.layout
    }

    pub fn constant_monitor(&self) -> bool {
        self.constant_monitor
    }

    pub fn set_constant_monitor(&mut self, enabled: bool) {
        self.constant_monitor = enabled;
    }

    pub fn active_slots(&self) -> impl Iterator<Item = &CameraDescriptor> {
        self.selection
            .slots
            .iter()
            .filter(|_| self.open)
            .filter_map(|id| self.camera(id))
    }

    pub fn is_unmuted(&self, id: &str) -> bool {
        self.open && self.unmuted.contains(id)
    }

    pub fn set_status(&mut self, id: &str, status: CameraStatus) {
        if self.open && self.selection.slots.iter().any(|slot| slot == id) {
            self.statuses.insert(id.into(), status);
        }
    }

    pub fn status(&self, id: &str) -> CameraStatus {
        self.statuses.get(id).copied().unwrap_or_default()
    }

    fn camera(&self, id: &str) -> Option<&CameraDescriptor> {
        self.cameras().find(|camera| camera.id == id)
    }

    pub fn resolve(&self, query: &str) -> Result<&CameraDescriptor, CameraError> {
        if let Some(camera) = self.camera(query.trim()) {
            return Ok(camera);
        }
        let query = normalize(query);
        if query.is_empty() {
            return Err(CameraError::NotFound);
        }
        let match_query = |q: &str| {
            let mut best = (0, None, false);
            for camera in self.cameras() {
                let score = [&camera.id, &camera.name]
                    .into_iter()
                    .chain(camera.room.iter())
                    .chain(&camera.aliases)
                    .map(|label| match_score(q, &normalize(label)))
                    .max()
                    .unwrap_or(0);
                if score > best.0 {
                    best = (score, Some(camera), false);
                } else if score > 0 && score == best.0 {
                    best.2 = true;
                }
            }
            best
        };
        let best = match_query(&query);
        if best.0 > 0 {
            return if best.2 {
                Err(CameraError::Ambiguous)
            } else {
                best.1.ok_or(CameraError::NotFound)
            };
        }
        let stripped: String = query
            .split_whitespace()
            .filter(|w| {
                !matches!(
                    *w,
                    "camera"
                        | "cameras"
                        | "cam"
                        | "cams"
                        | "the"
                        | "my"
                        | "view"
                        | "feed"
                        | "stream"
                        | "מצלמה"
                        | "מצלמת"
                        | "המצלמה"
                        | "של"
                        | "את"
                        | "камера"
                        | "камеру"
                )
            })
            .collect::<Vec<_>>()
            .join(" ");
        if !stripped.is_empty() && stripped != query {
            let fallback = match_query(&stripped);
            if fallback.2 {
                return Err(CameraError::Ambiguous);
            }
            if let Some(cam) = fallback.1 {
                return Ok(cam);
            }
        }
        Err(CameraError::NotFound)
    }

    pub fn open(
        &mut self,
        cameras: Option<&[String]>,
        layout: Option<CameraLayout>,
        audio: Option<&[String]>,
    ) -> Result<(), CameraError> {
        if !self.has_cameras() {
            return Err(CameraError::NoCameras);
        }
        if let Some([single]) = cameras
            && layout.is_none()
            && audio.is_none()
            && self.resolve(single).is_err()
            && self.resolve_preset(single).is_ok()
        {
            return self.open_preset(single);
        }
        let mut selection = self.selection.clone();
        if let Some(cameras) = cameras {
            if cameras.is_empty() || cameras.len() > MAX_CAMERA_SLOTS {
                return Err(CameraError::InvalidSelection);
            }
            selection.slots = cameras
                .iter()
                .map(|name| self.resolve(name).map(|cam| cam.id.clone()))
                .collect::<Result<_, _>>()?;
            let distinct: BTreeSet<_> = selection.slots.iter().collect();
            if distinct.len() != cameras.len() {
                return Err(CameraError::InvalidSelection);
            }
            selection.layout = layout.unwrap_or(CameraLayout::try_from(cameras.len() as u8)?);
            if selection.slots.len() > selection.layout.slots() {
                return Err(CameraError::InvalidSelection);
            }
        } else if let Some(layout) = layout {
            selection.layout = layout;
        }
        self.fill(&mut selection);

        let unmuted = audio
            .map(|names| {
                names
                    .iter()
                    .map(|name| {
                        let cam = self.resolve(name)?;
                        self.check_audio(cam, &selection)?;
                        Ok(cam.id.clone())
                    })
                    .collect::<Result<BTreeSet<_>, _>>()
            })
            .transpose()?;
        if let Some(unmuted) = unmuted {
            self.unmuted = unmuted;
        }
        if cameras.is_some() || layout.is_some() {
            self.previous_grid = None;
        }
        self.open = true;
        self.apply(selection);
        Ok(())
    }

    pub fn show(&mut self, name: &str, audio: Option<bool>) -> Result<(), CameraError> {
        let camera = self.resolve(name)?;
        let id = camera.id.clone();
        if audio == Some(true) && !camera.has_audio {
            return Err(CameraError::NoAudio);
        }
        if self.open && self.layout() != CameraLayout::OneUp {
            self.previous_grid = Some(self.selection.clone());
        }
        self.open = true;
        self.apply(Selection {
            layout: CameraLayout::OneUp,
            slots: vec![id.clone()],
        });
        match audio {
            Some(true) => {
                self.unmuted.insert(id);
            }
            Some(false) => {
                self.unmuted.remove(&id);
            }
            None => {}
        }
        Ok(())
    }

    pub fn set_layout(&mut self, layout: CameraLayout) -> Result<(), CameraError> {
        if !self.open {
            return self.open(None, Some(layout), None);
        }
        let mut selection = self
            .previous_grid
            .take()
            .filter(|grid| grid.layout == layout)
            .unwrap_or_else(|| self.selection.clone());
        selection.layout = layout;
        self.fill(&mut selection);
        self.apply(selection);
        Ok(())
    }

    pub fn select_slot(&mut self, slot: usize, name: &str) -> Result<(), CameraError> {
        if !self.open || slot >= self.layout().slots() || slot > self.selection.slots.len() {
            return Err(CameraError::InvalidSlot);
        }
        let id = self.resolve(name)?.id.clone();
        let mut selection = self.selection.clone();
        if let Some(existing) = selection.slots.iter().position(|camera| *camera == id) {
            if slot == selection.slots.len() {
                return Err(CameraError::InvalidSelection);
            }
            selection.slots.swap(existing, slot);
        } else if slot == selection.slots.len() {
            selection.slots.push(id);
        } else {
            selection.slots[slot] = id;
        }
        self.apply(selection);
        Ok(())
    }

    pub fn set_audio(
        &mut self,
        name: Option<&str>,
        mode: CameraAudioMode,
    ) -> Result<(), CameraError> {
        if mode == CameraAudioMode::MuteAll || (mode == CameraAudioMode::Mute && name.is_none()) {
            self.unmuted.clear();
            return Ok(());
        }
        if !self.open {
            return Err(CameraError::NotVisible);
        }
        let Some(name) = name.map(str::trim).filter(|s| !s.is_empty()) else {
            let active_ids: Vec<String> = self
                .active_slots()
                .map(|cam| cam.id.clone())
                .collect();
            if active_ids.is_empty() {
                return Err(CameraError::NotVisible);
            }
            if active_ids.len() == 1 {
                let id = active_ids[0].clone();
                let cam = self.camera(&id).ok_or(CameraError::NotFound)?;
                self.check_audio(cam, &self.selection)?;
                match mode {
                    CameraAudioMode::Solo => self.unmuted = BTreeSet::from([id]),
                    CameraAudioMode::Unmute => {
                        self.unmuted.insert(id);
                    }
                    CameraAudioMode::Mute => {
                        self.unmuted.remove(&id);
                    }
                    CameraAudioMode::MuteAll => unreachable!(),
                }
                return Ok(());
            }
            return match mode {
                CameraAudioMode::Unmute => {
                    let audible: BTreeSet<String> = self
                        .active_slots()
                        .filter(|cam| cam.has_audio)
                        .map(|cam| cam.id.clone())
                        .collect();
                    if audible.is_empty() {
                        return Err(CameraError::NoAudio);
                    }
                    self.unmuted.extend(audible);
                    Ok(())
                }
                CameraAudioMode::Solo => Err(CameraError::Ambiguous),
                CameraAudioMode::Mute | CameraAudioMode::MuteAll => unreachable!(),
            };
        };
        let camera = self.resolve(name)?;
        self.check_audio(camera, &self.selection)?;
        let id = camera.id.clone();
        match mode {
            CameraAudioMode::Solo => self.unmuted = BTreeSet::from([id]),
            CameraAudioMode::Unmute => {
                self.unmuted.insert(id);
            }
            CameraAudioMode::Mute => {
                self.unmuted.remove(&id);
            }
            CameraAudioMode::MuteAll => unreachable!(),
        }
        Ok(())
    }

    pub fn toggle_mix(&mut self, name: &str) -> Result<(), CameraError> {
        let mode = if self.is_unmuted(&self.resolve(name)?.id) {
            CameraAudioMode::Mute
        } else {
            CameraAudioMode::Unmute
        };
        self.set_audio(Some(name), mode)
    }

    /// Returns true when a focus view went back to its grid. Otherwise closes the wall.
    pub fn back(&mut self) -> bool {
        if let Some(mut grid) = self.previous_grid.take() {
            self.fill(&mut grid);
            self.apply(grid);
            true
        } else {
            self.close();
            false
        }
    }

    pub fn close(&mut self) {
        self.open = false;
        self.previous_grid = None;
        self.unmuted.clear();
        self.statuses.clear();
    }

    fn fill(&self, selection: &mut Selection) {
        selection.slots.truncate(selection.layout.slots());
        for camera in self.cameras() {
            if selection.slots.len() >= selection.layout.slots() {
                break;
            }
            if !selection.slots.contains(&camera.id) {
                selection.slots.push(camera.id.clone());
            }
        }
    }

    fn apply(&mut self, selection: Selection) {
        self.selection = selection;
        self.retain_visible_audio();
        self.statuses
            .retain(|id, _| self.selection.slots.contains(id));
    }

    fn retain_visible_audio(&mut self) {
        self.unmuted.retain(|id| self.selection.slots.contains(id));
    }

    fn check_audio(
        &self,
        camera: &CameraDescriptor,
        selection: &Selection,
    ) -> Result<(), CameraError> {
        if !selection.slots.contains(&camera.id) {
            return Err(CameraError::NotVisible);
        }
        if !camera.has_audio {
            return Err(CameraError::NoAudio);
        }
        Ok(())
    }

    /// Compact zero-URL, zero-credential summary for `# Live Device State` in the voice prompt.
    pub fn prompt_summary_line(&self) -> Option<String> {
        if !self.has_cameras() {
            return None;
        }
        let configured: Vec<String> = self
            .cameras()
            .take(8)
            .map(|c| match c.room.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
                Some(room) if !room.eq_ignore_ascii_case(&c.name) => {
                    format!("{} ({room})", c.name)
                }
                _ => c.name.clone(),
            })
            .collect();
        let presets: Vec<&str> = self.presets.iter().take(4).map(|p| p.name.as_str()).collect();
        let preset_part = if presets.is_empty() {
            String::new()
        } else {
            format!("; presets=[{}]", presets.join(", "))
        };
        if !self.open {
            return Some(format!(
                "configured=[{}]{preset_part}",
                configured.join(", ")
            ));
        }
        let slots: Vec<String> = self
            .active_slots()
            .enumerate()
            .map(|(idx, cam)| {
                let audio = if !cam.has_audio {
                    "no_audio"
                } else if self.is_unmuted(&cam.id) {
                    "unmuted"
                } else {
                    "muted"
                };
                format!("{}:{}({audio})", idx + 1, cam.name)
            })
            .collect();
        let monitor = if self.constant_monitor { "on" } else { "off" };
        Some(format!(
            "open layout={} slots=[{}] stay_on={monitor}; configured=[{}]{preset_part}",
            self.layout().slots(),
            slots.join(", "),
            configured.join(", ")
        ))
    }

    /// Public status for voice and MCP. Stream URLs and aliases stay in the local registry.
    pub fn status_json(&self) -> Value {
        let cameras: Vec<_> = self
            .cameras()
            .map(|camera| {
                json!({
                    "id": camera.id,
                    "name": camera.name,
                    "room": camera.room,
                    "status": self.status(&camera.id),
                    "has_audio": camera.has_audio,
                    "always_on": camera.always_on,
                    "source": camera.source,
                    "source_badge": camera.source_badge,
                    "unmuted": self.is_unmuted(&camera.id),
                })
            })
            .collect();
        let slots: Vec<_> = self.active_slots().map(|camera| &camera.id).collect();
        let presets: Vec<_> = self
            .presets
            .iter()
            .map(|preset| {
                json!({
                    "id": preset.id,
                    "name": preset.name,
                    "layout": preset.layout,
                    "slots": preset.slots,
                    "unmuted": preset.unmuted,
                })
            })
            .collect();
        json!({
            "open": self.open,
            "layout": self.layout(),
            "slots": slots,
            "constant_monitor": self.constant_monitor,
            "cameras": cameras,
            "presets": presets,
            "sources": self.sources_health,
        })
    }
}

fn normalize(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

fn match_score(query: &str, label: &str) -> usize {
    if label.is_empty() {
        return 0;
    }
    if query == label {
        return usize::MAX;
    }
    let words = format!(" {query} ");
    if words.contains(&format!(" {label} ")) {
        return 100 + label.chars().count();
    }
    let words = format!(" {label} ");
    if words.contains(&format!(" {query} ")) {
        return 2;
    }
    // One dropped, added or mistyped character in a complete name or alias.
    if query.chars().count() >= 4 && at_most_one_edit(query, label) {
        return 1;
    }
    0
}

fn at_most_one_edit(a: &str, b: &str) -> bool {
    let mut a = a.chars().peekable();
    let mut b = b.chars().peekable();
    while a.peek() == b.peek() {
        if a.next().is_none() {
            return true;
        }
        b.next();
    }
    a.clone().eq(b.clone().skip(1)) || a.clone().skip(1).eq(b.clone()) || a.skip(1).eq(b.skip(1))
}

/// Substitute each variable as one URL component, escaping delimiters in raw secrets.
/// Errors omit the template, the variable name, and the expanded value.
pub fn expand_url_secrets(template: &str) -> Result<String, CameraError> {
    expand_with(template, |name| std::env::var(name).ok())
}

fn expand_with(
    mut template: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<String, CameraError> {
    use fmt::Write;

    let mut url = String::new();
    while let Some((prefix, tail)) = template.split_once("${") {
        url.push_str(prefix);
        let (name, rest) = tail
            .split_once('}')
            .ok_or(CameraError::InvalidPlaceholder)?;
        let mut chars = name.bytes();
        if !chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
            || !chars.all(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            return Err(CameraError::InvalidPlaceholder);
        }
        for byte in lookup(name).ok_or(CameraError::MissingVariable)?.bytes() {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                url.push(char::from(byte));
            } else {
                write!(url, "%{byte:02X}").expect("writing a String cannot fail");
            }
        }
        template = rest;
    }
    url.push_str(template);
    Ok(url)
}

pub fn resolve_rtsp_url(template: &str) -> Result<Url, CameraError> {
    parse_rtsp_url_literal(&expand_url_secrets(template)?)
}

/// Parse an RTSP/RTSPS URL directly without `${ENV_VAR}` expansion (safe for untrusted plugin output).
pub fn parse_rtsp_url_literal(raw: &str) -> Result<Url, CameraError> {
    let url = Url::parse(raw).map_err(|_| CameraError::InvalidUrl)?;
    if !matches!(url.scheme(), "rtsp" | "rtsps") || url.host().is_none() || url.fragment().is_some()
    {
        return Err(CameraError::InvalidUrl);
    }
    Ok(url)
}

/// Parse an HTTP/HTTPS URL directly without `${ENV_VAR}` expansion (safe for untrusted plugin output).
pub fn parse_http_url_literal(raw: &str) -> Result<Url, CameraError> {
    let url = Url::parse(raw).map_err(|_| CameraError::InvalidUrl)?;
    if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
        return Err(CameraError::InvalidUrl);
    }
    Ok(url)
}

fn http_url(template: &str) -> Result<Url, CameraError> {
    parse_http_url_literal(&expand_url_secrets(template)?)
}

#[async_trait]
pub trait CameraSourceAdapter: Send + Sync {
    async fn discover(&self) -> Result<Vec<CameraDescriptor>, CameraError>;
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Go2RtcConfig {
    pub base_url: String,
    #[serde(default = "default_rtsp_port")]
    pub rtsp_port: u16,
}

impl fmt::Debug for Go2RtcConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Go2RtcConfig")
            .field("rtsp_port", &self.rtsp_port)
            .finish_non_exhaustive()
    }
}

const fn default_rtsp_port() -> u16 {
    8554
}

pub struct Go2RtcAdapter {
    client: Client,
    config: Go2RtcConfig,
}

impl Go2RtcAdapter {
    pub fn from_config(config: Go2RtcConfig) -> Self {
        Self::new(Client::new(), config)
    }

    pub fn new(client: Client, config: Go2RtcConfig) -> Self {
        Self { client, config }
    }
}

#[async_trait]
impl CameraSourceAdapter for Go2RtcAdapter {
    async fn discover(&self) -> Result<Vec<CameraDescriptor>, CameraError> {
        let base = http_url(&self.config.base_url)?;
        let endpoint = base
            .join("/api/streams")
            .map_err(|_| CameraError::InvalidUrl)?;
        let response = get_limited(&self.client, endpoint, 2 * 1024 * 1024)
            .await
            .map_err(|_| CameraError::Discovery)?;
        let streams = serde_json::from_slice(&response).map_err(|_| CameraError::Discovery)?;
        parse_go2rtc_streams(&base, self.config.rtsp_port, &streams)
    }
}

/// go2rtc exposes a map of names to stream objects. Producer URLs remain private.
pub fn parse_go2rtc_streams(
    base: &Url,
    rtsp_port: u16,
    streams: &Value,
) -> Result<Vec<CameraDescriptor>, CameraError> {
    let host = base.host().ok_or(CameraError::InvalidUrl)?;
    let rtsp =
        Url::parse(&format!("rtsp://{host}:{rtsp_port}/")).map_err(|_| CameraError::InvalidUrl)?;
    let stream_url = |name: &str| {
        let mut url = rtsp.clone();
        url.path_segments_mut()
            .expect("RTSP URL has a host")
            .push(name);
        url.to_string()
    };
    let streams = streams.as_object().ok_or(CameraError::Discovery)?;
    let mut result = Vec::new();
    for name in streams.keys() {
        if name.is_empty()
            || name
                .strip_suffix("_sub")
                .is_some_and(|main| streams.contains_key(main))
        {
            continue;
        }
        let sub = format!("{name}_sub");
        let mut snapshot = base
            .join("/api/frame.jpeg")
            .map_err(|_| CameraError::InvalidUrl)?;
        snapshot.query_pairs_mut().append_pair("src", name);
        result.push(CameraDescriptor {
            id: name.clone(),
            name: name.replace(['_', '-'], " "),
            aliases: Vec::new(),
            main_url: stream_url(name),
            sub_url: streams.contains_key(&sub).then(|| stream_url(&sub)),
            snapshot_url: Some(snapshot.to_string()),
            rtsp_transport: RtspTransport::Tcp,
            has_audio: true,
            always_on: true,
            source: CameraSourceKind::Go2Rtc,
            room: None,
            provider_id: None,
            external_id: Some(name.clone()),
            source_badge: None,
            fallback_sources: Vec::new(),
        });
    }
    result.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(result)
}

/// Fetch a configured snapshot for an off-UI-thread consumer.
pub async fn fetch_snapshot(template: &str) -> Result<Vec<u8>, CameraError> {
    static CLIENT: std::sync::OnceLock<Client> = std::sync::OnceLock::new();
    let url = http_url(template)?;
    if CLIENT.get().is_none() {
        let client = Client::builder()
            .build()
            .map_err(|_| CameraError::Discovery)?;
        let _ = CLIENT.set(client);
    }
    get_limited(
        CLIENT.get().expect("snapshot client initialized"),
        url,
        8 * 1024 * 1024,
    )
    .await
}

async fn get_limited(client: &Client, url: Url, limit: usize) -> Result<Vec<u8>, CameraError> {
    let mut response = client
        .get(url)
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|_| CameraError::Discovery)?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| CameraError::Discovery)? {
        if chunk.len() > limit - bytes.len() {
            return Err(CameraError::Discovery);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[derive(Deserialize)]
struct OpenArgs {
    cameras: Option<Vec<String>>,
    layout: Option<CameraLayout>,
    audio: Option<Vec<String>>,
    #[serde(default)]
    audio_all: Option<bool>,
    preset: Option<String>,
}

#[derive(Deserialize)]
struct SelectSlotArgs {
    slot: usize,
    camera: String,
}

#[derive(Deserialize)]
struct ConstantMonitorArgs {
    enabled: bool,
}

#[derive(Deserialize)]
struct SavePresetArgs {
    name: Option<String>,
    cameras: Option<Vec<String>>,
    layout: Option<CameraLayout>,
    audio: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct DeletePresetArgs {
    preset: String,
}

#[derive(Deserialize)]
struct ShowArgs {
    camera: String,
    audio: Option<bool>,
}

#[derive(Deserialize)]
struct LayoutArgs {
    layout: CameraLayout,
}

#[derive(Deserialize)]
struct AudioArgs {
    camera: Option<String>,
    mode: CameraAudioMode,
}

fn decode<T: DeserializeOwned>(args: Value) -> Result<T, String> {
    serde_json::from_value(args).map_err(|_| "invalid cameras tool arguments".into())
}

/// Executes the state transition shared by voice, MCP and CLI entry points.
pub fn handle_tool(state: &mut CamerasState, name: &str, args: Value) -> Result<Value, String> {
    let result = match name {
        "cameras.list" | "cameras.refresh" => Ok(()),
        "cameras.open" => {
            let args: OpenArgs = decode(args)?;
            let opened = if let Some(preset) = args.preset.as_deref() {
                state.open_preset(preset)
            } else {
                state.open(args.cameras.as_deref(), args.layout, args.audio.as_deref())
            };
            opened.and_then(|()| match args.audio_all {
                Some(true) => state.set_audio(None, CameraAudioMode::Unmute),
                Some(false) => state.set_audio(None, CameraAudioMode::MuteAll),
                None => Ok(()),
            })
        }
        "cameras.show" => {
            let args: ShowArgs = decode(args)?;
            state.show(&args.camera, args.audio)
        }
        "cameras.set_layout" => state.set_layout(decode::<LayoutArgs>(args)?.layout),
        "cameras.select_slot" => {
            let args: SelectSlotArgs = decode(args)?;
            if args.slot == 0 || args.slot > MAX_CAMERA_SLOTS {
                Err(CameraError::InvalidSlot)
            } else {
                state.select_slot(args.slot - 1, &args.camera)
            }
        }
        "cameras.set_audio" => {
            let args: AudioArgs = decode(args)?;
            state.set_audio(args.camera.as_deref(), args.mode)
        }
        "cameras.back" => {
            state.back();
            Ok(())
        }
        "cameras.set_constant_monitor" => {
            let args: ConstantMonitorArgs = decode(args)?;
            state.set_constant_monitor(args.enabled);
            Ok(())
        }
        "cameras.close" => {
            state.close();
            Ok(())
        }
        "cameras.save_preset" => {
            let args: SavePresetArgs = decode(args)?;
            if args.cameras.is_none() && args.layout.is_none() && args.audio.is_none() {
                state.pin_current_view(args.name.as_deref()).map(|_| ())
            } else {
                let title = args.name.as_deref().ok_or(CameraError::InvalidPreset.to_string())?;
                state
                    .save_preset(
                        title,
                        args.cameras.as_deref(),
                        args.layout,
                        args.audio.as_deref(),
                    )
                    .map(|_| ())
            }
        }
        "cameras.delete_preset" => {
            let args: DeletePresetArgs = decode(args)?;
            state.delete_preset(&args.preset)
        }
        _ => return Err("unknown cameras tool".into()),
    };
    result.map_err(|error| error.to_string())?;
    Ok(state.status_json())
}

/// Insert into the regular tool registry so the same policy applies to every caller.
pub fn camera_tools(state: Arc<Mutex<CamerasState>>) -> impl Iterator<Item = Arc<dyn Tool>> {
    camera_tools_with_aggregator(state, None)
}

/// Insert camera tools wired to a live multi-source [`CameraAggregator`] for `cameras.refresh`.
pub fn camera_tools_with_aggregator(
    state: Arc<Mutex<CamerasState>>,
    aggregator: Option<Arc<std::sync::RwLock<Option<Arc<CameraAggregator>>>>>,
) -> impl Iterator<Item = Arc<dyn Tool>> {
    TOOL_NAMES.into_iter().map(move |name| {
        Arc::new(CameraTool {
            name,
            state: Arc::clone(&state),
            aggregator: aggregator.clone(),
        }) as Arc<dyn Tool>
    })
}

struct CameraTool {
    name: &'static str,
    state: Arc<Mutex<CamerasState>>,
    aggregator: Option<Arc<std::sync::RwLock<Option<Arc<CameraAggregator>>>>>,
}

#[async_trait]
impl Tool for CameraTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        match self.name {
            "cameras.list" => {
                "List configured cameras, pinned presets, provider health, and the current monitor layout, status and audio."
            }
            "cameras.open" => {
                "Open Cameras with a saved preset name or optional camera names, 1–4 tiles and audio selection."
            }
            "cameras.show" => "Focus a named camera in one tile, with optional audio.",
            "cameras.set_layout" => "Change the camera wall to 1, 2, 3 or 4 tiles.",
            "cameras.select_slot" => "Assign a named camera to tile slot 1–4 on the open wall.",
            "cameras.set_audio" => "Solo, unmute or mute a camera, or mute all camera audio.",
            "cameras.back" => "Return from focused single camera to the previous multi-tile grid, or close the wall.",
            "cameras.set_constant_monitor" => "Keep the screen awake on the camera wall (true) or allow auto-dim (false).",
            "cameras.close" => "Close the camera wall and stop its streams.",
            "cameras.save_preset" => {
                "Save a named favorite camera wall preset (or pin the currently open wall)."
            }
            "cameras.delete_preset" => "Remove a saved camera wall preset by name or ID.",
            "cameras.refresh" => "Refresh cameras from all configured sources.",
            _ => unreachable!(),
        }
    }

    fn parameters_schema(&self) -> Option<Value> {
        let camera = json!({"type":"string"});
        let cameras = json!({"type":"array","items":camera});
        // Gemini Live's protobuf Schema.enum only accepts TYPE_STRING; keep layout as an
        // integer with explicit range guidance in the description so setup.tools never closes 1007.
        let layout = json!({"type":"integer","description":"Number of camera tiles to display: 1, 2, 3, or 4."});
        let (properties, required) = match self.name {
            "cameras.open" => (
                json!({"preset":camera,"cameras":cameras,"layout":layout,"audio":cameras}),
                json!([]),
            ),
            "cameras.show" => (
                json!({"camera":camera,"audio":{"type":"boolean"}}),
                json!(["camera"]),
            ),
            "cameras.set_layout" => (json!({"layout":layout}), json!(["layout"])),
            "cameras.select_slot" => (
                json!({"slot":{"type":"integer","description":"1-based tile slot: 1, 2, 3, or 4."},"camera":camera}),
                json!(["slot", "camera"]),
            ),
            "cameras.set_audio" => (
                json!({
                    "camera":camera,"mode":{"type":"string","enum":["solo","unmute","mute","mute_all"]}
                }),
                json!(["mode"]),
            ),
            "cameras.set_constant_monitor" => (
                json!({"enabled":{"type":"boolean"}}),
                json!(["enabled"]),
            ),
            "cameras.save_preset" => (
                json!({"name":camera,"cameras":cameras,"layout":layout,"audio":cameras}),
                json!([]),
            ),
            "cameras.delete_preset" => (json!({"preset":camera}), json!(["preset"])),
            _ => (json!({}), json!([])),
        };
        Some(json!({"type":"object","properties":properties,"required":required}))
    }

    fn is_read_only(&self) -> bool {
        self.name == "cameras.list"
    }

    fn is_concurrency_safe(&self) -> bool {
        self.is_read_only()
    }

    async fn execute(&self, _: Arc<dyn ToolContext>, args: Value) -> AdkResult<Value> {
        let tool_error = |message: String| {
            AdkError::new(
                ErrorComponent::Tool,
                ErrorCategory::InvalidInput,
                "quack.cameras",
                message,
            )
        };
        if self.name == "cameras.refresh"
            && let Some(agg_slot) = &self.aggregator
        {
            let agg = agg_slot.read().ok().and_then(|g| g.clone());
            if let Some(agg) = agg {
                let (merged, health) = agg.refresh_all().await;
                let mut state = self
                    .state
                    .lock()
                    .map_err(|_| tool_error("camera state unavailable".into()))?;
                state.replace_catalog(merged, health);
                return Ok(state.status_json());
            }
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| tool_error("camera state unavailable".into()))?;
        handle_tool(&mut state, self.name, args).map_err(tool_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> CamerasState {
        CamerasState::new(
            ["east", "west", "north", "south", "hall"]
                .into_iter()
                .map(|id| {
                    serde_json::from_value(json!({
                        "id": id, "name": format!("{id} camera"),
                        "aliases": if id == "east" { vec!["מזרח", "восток"] } else { vec![] },
                        "main_url": "rtsp://camera.example/main",
                        "sub_url": "rtsp://camera.example/sub",
                        "has_audio": id != "hall",
                    }))
                    .unwrap()
                })
                .collect(),
        )
        .unwrap()
    }

    #[test]
    fn layout_fills_unique_slots_and_focus_returns_to_grid() {
        let mut state = state();
        for count in 1..=4 {
            let layout = CameraLayout::try_from(count).unwrap();
            state.open(None, Some(layout), None).unwrap();
            assert_eq!(state.active_slots().count(), usize::from(count));
            let stream = state
                .active_slots()
                .next()
                .unwrap()
                .stream_url(layout)
                .unwrap();
            assert!(stream.ends_with(if count == 1 { "main" } else { "sub" }));
        }
        let ids = |state: &CamerasState| {
            state
                .active_slots()
                .map(|cam| cam.id.clone())
                .collect::<Vec<_>>()
        };
        state.select_slot(0, "south").unwrap();
        let grid = ids(&state);
        state.show("покажи восток", None).unwrap();
        assert_eq!(ids(&state), ["east"]);
        assert!(state.back());
        assert_eq!(ids(&state), grid);
        state.close();
        assert!(state.active_slots().next().is_none());
        state.open(None, None, None).unwrap();
        assert_eq!(ids(&state), grid);
    }

    #[test]
    fn mixed_audio_and_solo_change_only_the_intended_tiles() {
        let mut state = state();
        state.open(None, Some(CameraLayout::ThreeUp), None).unwrap();
        state
            .set_audio(Some("תראה מזרח"), CameraAudioMode::Solo)
            .unwrap();
        state.toggle_mix("west").unwrap();
        assert!(state.is_unmuted("east") && state.is_unmuted("west"));
        state
            .set_audio(Some("north"), CameraAudioMode::Solo)
            .unwrap();
        assert!(
            state.is_unmuted("north") && !state.is_unmuted("east") && !state.is_unmuted("west")
        );
        state.set_audio(None, CameraAudioMode::MuteAll).unwrap();
        assert!(!state.is_unmuted("north"));
        assert_eq!(
            state.set_audio(Some("south"), CameraAudioMode::Unmute),
            Err(CameraError::NotVisible)
        );
    }

    #[test]
    fn invalid_open_is_atomic_and_tool_result_omits_urls() {
        let mut state = state();
        assert!(CamerasState::default().open(None, None, None).is_err());
        let list = handle_tool(
            &mut state,
            "cameras.open",
            json!({"layout":2,"audio":["west"]}),
        )
        .unwrap();
        assert_eq!(list["layout"], 2);
        assert!(!list.to_string().contains("rtsp"));
        assert_eq!(
            state.open(Some(&["hall".into()]), None, Some(&["hall".into()])),
            Err(CameraError::NoAudio)
        );
        assert!(state.is_unmuted("west"));
        assert_eq!(state.layout(), CameraLayout::TwoUp);
        assert!(state.resolve("camera").is_err());
        assert!(matches!(
            state.resolve("eest camera"),
            Err(CameraError::Ambiguous)
        ));
        assert_eq!(state.resolve("eaxst camera").unwrap().id, "east");
    }

    #[test]
    fn go2rtc_streams_pair_substreams_and_escape_names() {
        let base = Url::parse("http://hub.example:1984").unwrap();
        let payload = json!({
            "north door": {"producers":[{"url":"private"}]},
            "north door_sub": {},
            "side": {},
            "solo_sub": {},
        });
        let cameras = parse_go2rtc_streams(&base, 8554, &payload).unwrap();
        assert_eq!(cameras.len(), 3);
        assert_eq!(cameras[0].main_url, "rtsp://hub.example:8554/north%20door");
        assert_eq!(
            cameras[0].sub_url.as_deref(),
            Some("rtsp://hub.example:8554/north%20door_sub")
        );
        assert_eq!(
            cameras[0].snapshot_url.as_deref(),
            Some("http://hub.example:1984/api/frame.jpeg?src=north+door")
        );
        assert!(!format!("{cameras:?}").contains("rtsp"));
        assert!(parse_go2rtc_streams(&base, 8554, &json!([])).is_err());
    }

    #[test]
    fn expands_url_secret_without_changing_url_boundaries() {
        let template = "rtsp://viewer:${CAM_PASS}@camera.example/main";
        let url = expand_with(template, |key| {
            (key == "CAM_PASS").then(|| "p@ss /%".into())
        })
        .unwrap();
        assert_eq!(url, "rtsp://viewer:p%40ss%20%2F%25@camera.example/main");
        assert_eq!(
            expand_with(template, |_| None),
            Err(CameraError::MissingVariable)
        );
        assert_eq!(
            expand_with("rtsp://${BAD-NAME}", |_| Some("value".into())),
            Err(CameraError::InvalidPlaceholder)
        );
    }

    #[test]
    fn presets_save_open_and_delete_round_trip_through_tools() {
        let mut state = state();
        handle_tool(
            &mut state,
            "cameras.open",
            json!({"cameras": ["east", "west"], "layout": 2, "audio": ["east"]}),
        )
        .unwrap();
        let saved = handle_tool(
            &mut state,
            "cameras.save_preset",
            json!({"name": "East + West"}),
        )
        .unwrap();
        assert_eq!(saved["presets"].as_array().unwrap().len(), 1);
        assert_eq!(saved["presets"][0]["id"], "east_west");
        handle_tool(&mut state, "cameras.close", json!({})).unwrap();
        assert!(!state.is_open());

        let opened = handle_tool(
            &mut state,
            "cameras.open",
            json!({"preset": "East + West"}),
        )
        .unwrap();
        assert_eq!(opened["open"], true);
        assert_eq!(opened["layout"], 2);
        assert_eq!(opened["slots"], json!(["east", "west"]));
        assert!(state.is_unmuted("east"));
        assert!(!state.is_unmuted("west"));

        let after_del = handle_tool(
            &mut state,
            "cameras.delete_preset",
            json!({"preset": "east_west"}),
        )
        .unwrap();
        assert!(after_del["presets"].as_array().unwrap().is_empty());
    }

    #[test]
    fn voice_controls_cover_multi_cam_audio_slot_layout_monitor_back_and_prompt_summary() {
        let mut state = CamerasState::new(vec![
            serde_json::from_value(json!({
                "id": "baby",
                "name": "Baby Camera",
                "room": "Nursery",
                "aliases": ["baby", "תינוק"],
                "main_url": "rtsp://camera.example/baby",
                "has_audio": true,
            }))
            .unwrap(),
            serde_json::from_value(json!({
                "id": "backyard",
                "name": "Backyard",
                "room": "Garden",
                "aliases": ["tapo", "חצר"],
                "main_url": "rtsp://camera.example/backyard",
                "has_audio": true,
            }))
            .unwrap(),
            serde_json::from_value(json!({
                "id": "gym",
                "name": "Gym Camera",
                "room": "Gym",
                "aliases": ["חדר כושר"],
                "main_url": "rtsp://camera.example/gym",
                "has_audio": true,
            }))
            .unwrap(),
        ])
        .unwrap();

        // Closed summary still lists configured cameras (and never leaks URLs).
        let closed_summary = state.prompt_summary_line().unwrap();
        assert!(closed_summary.contains("Baby Camera (Nursery)"));
        assert!(closed_summary.contains("Backyard (Garden)"));
        assert!(!closed_summary.contains("rtsp"));

        // Room name + filler stripping resolve naturally.
        handle_tool(
            &mut state,
            "cameras.show",
            json!({"camera": "the nursery cam", "audio": true}),
        )
        .unwrap();
        assert!(state.is_open());
        assert!(state.is_unmuted("baby"));

        // Implicit mute/unmute/solo target the sole active tile when camera is omitted.
        handle_tool(&mut state, "cameras.set_audio", json!({"mode": "mute"})).unwrap();
        assert!(!state.is_unmuted("baby"));
        handle_tool(&mut state, "cameras.set_audio", json!({"mode": "unmute"})).unwrap();
        assert!(state.is_unmuted("baby"));

        // Open multi-camera muted, switch tile 2, toggle constant monitor, focus & go back.
        handle_tool(
            &mut state,
            "cameras.open",
            json!({"cameras": ["baby", "backyard"], "audio_all": false}),
        )
        .unwrap();
        assert_eq!(state.layout(), CameraLayout::TwoUp);
        assert!(!state.is_unmuted("baby"));
        assert!(!state.is_unmuted("backyard"));

        handle_tool(
            &mut state,
            "cameras.select_slot",
            json!({"slot": 2, "camera": "gym"}),
        )
        .unwrap();
        let slots: Vec<_> = state.active_slots().map(|c| c.id.as_str()).collect();
        assert_eq!(slots, vec!["baby", "gym"]);

        // Unmute with no camera in multi-up unmutes all visible audible tiles; solo requires disambiguation.
        handle_tool(&mut state, "cameras.set_audio", json!({"mode": "unmute"})).unwrap();
        assert!(state.is_unmuted("baby") && state.is_unmuted("gym"));
        assert!(handle_tool(&mut state, "cameras.set_audio", json!({"mode": "solo"})).is_err());
        handle_tool(
            &mut state,
            "cameras.set_audio",
            json!({"camera": "gym", "mode": "solo"}),
        )
        .unwrap();
        assert!(!state.is_unmuted("baby") && state.is_unmuted("gym"));

        // Toggle constant monitor & verify open prompt summary reflects exact state.
        handle_tool(
            &mut state,
            "cameras.set_constant_monitor",
            json!({"enabled": false}),
        )
        .unwrap();
        assert!(!state.constant_monitor());
        let open_summary = state.prompt_summary_line().unwrap();
        assert!(open_summary.contains("open layout=2"));
        assert!(open_summary.contains("1:Baby Camera(muted)"));
        assert!(open_summary.contains("2:Gym Camera(unmuted)"));
        assert!(open_summary.contains("stay_on=off"));

        // Focus one camera and return to the 2-up grid via cameras.back.
        handle_tool(
            &mut state,
            "cameras.show",
            json!({"camera": "המצלמה של החצר", "audio": false}),
        )
        .unwrap();
        assert_eq!(state.layout(), CameraLayout::OneUp);
        handle_tool(&mut state, "cameras.back", json!({})).unwrap();
        assert_eq!(state.layout(), CameraLayout::TwoUp);

        // Close and reopen directly via set_layout.
        handle_tool(&mut state, "cameras.close", json!({})).unwrap();
        assert!(!state.is_open());
        handle_tool(&mut state, "cameras.set_layout", json!({"layout": 3})).unwrap();
        assert!(state.is_open());
        assert_eq!(state.layout(), CameraLayout::ThreeUp);
    }
}
