// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Pure-Rust async `sounds.create` Pack pipeline + zero-overflow hot cache + archive re-hydration.
//!
//! Enforces:
//! - 128 MiB total Pack budget: 16 MiB staging cap + 112 MiB installed cap
//!   (including 32 MiB reserved for pinned Packs; LRU eviction of unpinned Packs only).
//! - Compact on-disk Pack format:
//!   - Visuals validated at full >= 1280x800 landscape 16:10-compatible aspect (`1.45..=1.85`)
//!     and stored compactly as JPEG (q82) or WebP so hundreds of Packs fit inside 112 MiB.
//!   - Audio validated for both `OggS` (Opus/Ogg compact container) and `RIFF`/`WAVE` PCM16.
//! - Deduplication / coalescing of identical pending `(subject, qualifier)` jobs.
//! - Parallel async visual + audio fetching/generation via pluggable `VisualProvider`
//!   and `AudioProvider` traits.
//! - Atomic staging -> installed swap preserving existing working Packs on failure/cancel,
//!   plus crash-recovery staging cleanup on startup.
//! - SQLite FTS5 Pack index (`packs` + `packs_fts`) stays synchronized on install, eviction
//!   (`local_path = NULL`, metadata + `archive_uri` preserved), and archive re-hydration.
//! - Safe ready prompt fenced by `turn_id` and `presentation_id`.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{ImageFormat, Rgb, RgbImage};
use serde::{Deserialize, Serialize};
pub use crate::security::sha256_hex;
use tokio::sync::broadcast;

use crate::decisions::{DecisionChoice, DecisionRequest, DecisionSelector};
use crate::jobs::{JobRegistry, JobStatus};
use crate::pack_index::{PackIndex, PackRecord, multilingual_aliases_for};
use crate::session::SessionManager;
use crate::state::{
    SoundImage, SoundPackEntry, SoundPackTomlManifest, SoundTake, SoundsCatalog,
    normalize_lang_tag, normalize_subject,
};

pub const TOTAL_BUDGET_BYTES: u64 = 128 * 1024 * 1024; // 128 MiB
pub const STAGING_CAP_BYTES: u64 = 16 * 1024 * 1024; // 16 MiB
pub const INSTALLED_CAP_BYTES: u64 = 112 * 1024 * 1024; // 112 MiB
pub const PINNED_RESERVE_BYTES: u64 = 32 * 1024 * 1024; // 32 MiB reserved for pinned Packs

pub const MIN_VISUAL_WIDTH: u32 = 1280;
pub const MIN_VISUAL_HEIGHT: u32 = 800;
pub const MIN_ASPECT_RATIO: f64 = 1.45;
pub const MAX_ASPECT_RATIO: f64 = 1.85;
pub const THUMB_WIDTH: u32 = 320;
pub const THUMB_HEIGHT: u32 = 200;

/// Configurable storage budget (defaults to 128 MiB = 16 MiB staging + 112 MiB installed).
#[derive(Debug, Clone, Copy)]
pub struct PackBudget {
    pub staging_cap_bytes: u64,
    pub installed_cap_bytes: u64,
    pub pinned_reserve_bytes: u64,
}

impl Default for PackBudget {
    fn default() -> Self {
        Self {
            staging_cap_bytes: STAGING_CAP_BYTES,
            installed_cap_bytes: INSTALLED_CAP_BYTES,
            pinned_reserve_bytes: PINNED_RESERVE_BYTES,
        }
    }
}

/// Fetched or generated visual payload.
#[derive(Debug, Clone)]
pub struct VisualAsset {
    pub bytes: Vec<u8>,
    pub extension: String, // "jpg", "webp", "png"
    pub generated: bool,
    pub provenance: String,
}

/// Fetched or generated audio payload (WAV PCM16 or Ogg/Opus).
#[derive(Debug, Clone)]
pub struct AudioAsset {
    pub bytes: Vec<u8>,
    pub generated: bool,
    pub provenance: String,
}

/// Pluggable async visual provider (licensed photos or cloud image generation).
#[async_trait]
pub trait VisualProvider: Send + Sync {
    async fn fetch_visual(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<VisualAsset, String>;

    /// Chains use this to avoid starting another attempt after the owning job is cancelled.
    async fn fetch_visual_for_job(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<VisualAsset, String> {
        if cancelled() {
            return Err("cancelled".into());
        }
        self.fetch_visual(subject, qualifier).await
    }
}

/// Pluggable async audio provider (field recordings or cloud SFX generation).
#[async_trait]
pub trait AudioProvider: Send + Sync {
    async fn fetch_audio(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<AudioAsset, String>;

    /// Chains use this to avoid starting another attempt after the owning job is cancelled.
    async fn fetch_audio_for_job(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<AudioAsset, String> {
        if cancelled() {
            return Err("cancelled".into());
        }
        self.fetch_audio(subject, qualifier).await
    }
}

/// Deterministic local fixture visual provider (generates a valid 1280x800 image in memory).
pub struct FixtureVisualProvider {
    pub width: u32,
    pub height: u32,
    pub generated: bool,
}

impl Default for FixtureVisualProvider {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 800,
            generated: true,
        }
    }
}

#[async_trait]
impl VisualProvider for FixtureVisualProvider {
    async fn fetch_visual(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<VisualAsset, String> {
        let bytes = encode_solid_jpeg(self.width, self.height, [14, 16, 22], 82)?;
        let label = match qualifier {
            Some(q) if !q.is_empty() => format!("{subject} ({q})"),
            _ => subject.to_string(),
        };
        Ok(VisualAsset {
            bytes,
            extension: "jpg".into(),
            generated: self.generated,
            provenance: format!("fixture-visual:{label}"),
        })
    }
}

/// Deterministic local fixture audio provider (generates valid silent/low-tone 16kHz PCM16 WAV).
pub struct FixtureAudioProvider {
    pub sample_rate: u32,
    pub duration_ms: u32,
    pub generated: bool,
}

impl Default for FixtureAudioProvider {
    fn default() -> Self {
        Self {
            sample_rate: 16_000,
            duration_ms: 400,
            generated: true,
        }
    }
}

#[async_trait]
impl AudioProvider for FixtureAudioProvider {
    async fn fetch_audio(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<AudioAsset, String> {
        let sample_count = (self.sample_rate as u64 * self.duration_ms as u64 / 1000) as usize;
        let mut pcm = Vec::with_capacity(sample_count);
        for i in 0..sample_count {
            let t = i as f32 / self.sample_rate as f32;
            let sample = ((2.0 * std::f32::consts::PI * 440.0 * t).sin() * 4000.0) as i16;
            pcm.push(sample);
        }
        let bytes = encode_pcm16_wav(&pcm, self.sample_rate, 1);
        let label = match qualifier {
            Some(q) if !q.is_empty() => format!("{subject} ({q})"),
            _ => subject.to_string(),
        };
        Ok(AudioAsset {
            bytes,
            generated: self.generated,
            provenance: format!("fixture-audio:{label}"),
        })
    }
}

/// Bounded HTTP provider ready for licensed media or cloud image/SFX endpoints.
pub struct BoundedHttpProvider {
    client: reqwest::Client,
    visual_endpoint: String,
    audio_endpoint: String,
    max_bytes: usize,
}

impl BoundedHttpProvider {
    pub fn new(
        visual_endpoint: impl Into<String>,
        audio_endpoint: impl Into<String>,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|e| format!("http client init: {e}"))?;
        Ok(Self {
            client,
            visual_endpoint: visual_endpoint.into(),
            audio_endpoint: audio_endpoint.into(),
            max_bytes,
        })
    }
}

#[async_trait]
impl VisualProvider for BoundedHttpProvider {
    async fn fetch_visual(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<VisualAsset, String> {
        let resp = self
            .client
            .get(&self.visual_endpoint)
            .query(&[("subject", subject), ("qualifier", qualifier.unwrap_or(""))])
            .send()
            .await
            .map_err(|e| format!("visual http error: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("visual http status {}", resp.status()));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("visual body error: {e}"))?;
        if bytes.len() > self.max_bytes {
            return Err(format!("visual exceeds max_bytes ({})", self.max_bytes));
        }
        Ok(VisualAsset {
            bytes: bytes.to_vec(),
            extension: "jpg".into(),
            generated: true,
            provenance: self.visual_endpoint.clone(),
        })
    }
}

#[async_trait]
impl AudioProvider for BoundedHttpProvider {
    async fn fetch_audio(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<AudioAsset, String> {
        let resp = self
            .client
            .get(&self.audio_endpoint)
            .query(&[("subject", subject), ("qualifier", qualifier.unwrap_or(""))])
            .send()
            .await
            .map_err(|e| format!("audio http error: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("audio http status {}", resp.status()));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("audio body error: {e}"))?;
        if bytes.len() > self.max_bytes {
            return Err(format!("audio exceeds max_bytes ({})", self.max_bytes));
        }
        Ok(AudioAsset {
            bytes: bytes.to_vec(),
            generated: true,
            provenance: self.audio_endpoint.clone(),
        })
    }
}

/// On-disk Pack manifest schema verified during staging validation and archive re-hydration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackManifest {
    pub schema_version: u32,
    pub id: String,
    pub subject: String,
    pub title: String,
    pub qualifier: Option<String>,
    pub generated: bool,
    pub pinned: bool,
    pub visual_file: String,
    #[serde(default)]
    pub thumb_file: Option<String>,
    pub audio_file: String,
    #[serde(default = "default_visual_format")]
    pub visual_format: String,
    #[serde(default = "default_audio_format")]
    pub audio_format: String,
    pub visual_sha256: String,
    #[serde(default)]
    pub thumb_sha256: Option<String>,
    #[serde(default)]
    pub thumb_bytes: u64,
    pub audio_sha256: String,
    pub width: u32,
    pub height: u32,
    pub sample_rate: u32,
    pub channels: u16,
    pub duration_ms: u64,
    pub provenance_visual: String,
    pub provenance_audio: String,
    pub total_bytes: u64,
    pub last_used_unix: u64,
}

fn default_visual_format() -> String {
    "jpeg".to_string()
}

fn default_audio_format() -> String {
    "wav".to_string()
}

/// Ready notification fenced by `turn_id` and `presentation_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadyPromptDecision {
    SurfacePrompt,
    BackgroundInstalledFenced,
    BackgroundInstalledQuiet,
}

/// Status of a `sounds.create` job.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreateJobState {
    Pending,
    Installed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateJobRecord {
    pub job_id: String,
    pub dedupe_key: String,
    pub subject: String,
    pub qualifier: Option<String>,
    pub origin_turn_id: u64,
    pub origin_presentation_id: u64,
    pub state: CreateJobState,
    pub pack_id: Option<String>,
    pub ready_decision: Option<ReadyPromptDecision>,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Validated WAV audio metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WavInfo {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub data_bytes: usize,
    pub duration_ms: u64,
}

/// Validated audio metadata supporting both WAV PCM16 and compact Ogg/Opus containers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioInfo {
    pub format: String, // "wav" | "opus" | "ogg"
    pub extension: String, // "wav" | "ogg"
    pub sample_rate: u32,
    pub channels: u16,
    pub duration_ms: u64,
}

/// Typed notification emitted when a background `sounds.create` job installs a Pack.
/// Bridge Integration consumes this at a safe audio boundary to announce readiness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackReadyEvent {
    pub pack_id: String,
    pub subject: String,
    pub title: String,
    #[serde(default)]
    pub titles: BTreeMap<String, String>,
    pub lang: String,
    #[serde(default)]
    pub is_new_take: bool,
}

impl PackReadyEvent {
    pub fn title_for_lang(&self, lang: &str) -> String {
        let base = normalize_lang_tag(lang);
        if let Some(t) = self.titles.get(&base).filter(|s| !s.trim().is_empty()) {
            return t.trim().to_string();
        }
        if let Some(t) = self.titles.get("en").filter(|s| !s.trim().is_empty()) {
            return t.trim().to_string();
        }
        self.title.clone()
    }

    /// Natural localized ready announcement (`"Hey, the [X] sound is ready!"`).
    pub fn announcement(&self, lang: &str) -> String {
        let base = normalize_lang_tag(lang);
        let name = self.title_for_lang(&base);
        match base.as_str() {
            "he" => format!("היי, הצליל של {name} מוכן!"),
            "ru" => format!("Эй, звук «{name}» готов!"),
            _ => format!("Hey, the {} sound is ready!", name.to_lowercase()),
        }
    }
}

/// Optional completion preference for a Sounds Pack job.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReadyPreference {
    #[default]
    Default,
    WhenConvenient,
    Quiet,
}

struct PendingCreate {
    job_id: String,
    ready_preference: ReadyPreference,
}

/// Optional localized metadata and take-append options for `sounds.create`.
#[derive(Debug, Clone, Default)]
pub struct CreatePackMetadata {
    pub titles: BTreeMap<String, String>,
    pub aliases: BTreeMap<String, Vec<String>>,
    pub lang: Option<String>,
    pub add_take: bool,
    pub ready_preference: ReadyPreference,
}

/// Pure-Rust async Pack creation, LRU cache, and archive re-hydration manager.
pub struct SoundsPipeline {
    root_dir: PathBuf,
    archive_dir: Option<PathBuf>,
    budget: PackBudget,
    visual_provider: Arc<dyn VisualProvider>,
    audio_provider: Arc<dyn AudioProvider>,
    decisions: Option<Arc<DecisionSelector>>,
    catalog: Arc<SoundsCatalog>,
    pack_index: Arc<PackIndex>,
    sessions: Arc<SessionManager>,
    job_registry: Arc<JobRegistry>,
    jobs: Arc<Mutex<HashMap<String, CreateJobRecord>>>,
    pending_by_key: Arc<Mutex<HashMap<String, PendingCreate>>>,
    ready_tx: broadcast::Sender<PackReadyEvent>,
    pending_ready: Arc<Mutex<VecDeque<PackReadyEvent>>>,
}

impl SoundsPipeline {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        root_dir: impl Into<PathBuf>,
        archive_dir: Option<PathBuf>,
        budget: PackBudget,
        visual_provider: Arc<dyn VisualProvider>,
        audio_provider: Arc<dyn AudioProvider>,
        catalog: Arc<SoundsCatalog>,
        pack_index: Arc<PackIndex>,
        sessions: Arc<SessionManager>,
        job_registry: Arc<JobRegistry>,
    ) -> Result<Self, String> {
        let root_dir = root_dir.into();
        std::fs::create_dir_all(&root_dir)
            .map_err(|e| format!("create packs root dir: {e}"))?;
        std::fs::create_dir_all(root_dir.join(".staging"))
            .map_err(|e| format!("create staging dir: {e}"))?;
        if let Some(ref adir) = archive_dir {
            std::fs::create_dir_all(adir).map_err(|e| format!("create archive dir: {e}"))?;
        }
        let (ready_tx, _) = broadcast::channel(32);
        let pipeline = Self {
            root_dir,
            archive_dir,
            budget,
            visual_provider,
            audio_provider,
            decisions: None,
            catalog,
            pack_index,
            sessions,
            job_registry,
            jobs: Arc::new(Mutex::new(HashMap::new())),
            pending_by_key: Arc::new(Mutex::new(HashMap::new())),
            ready_tx,
            pending_ready: Arc::new(Mutex::new(VecDeque::new())),
        };
        // Crash recovery: discard any orphaned staging directories left from prior crashes.
        let _ = pipeline.recover_staging();
        Ok(pipeline)
    }

    pub fn with_decisions(mut self, decisions: Option<Arc<DecisionSelector>>) -> Self {
        self.decisions = decisions;
        self
    }

    /// Subscribe to live `PackReadyEvent` notifications emitted as background packs finish.
    pub fn subscribe_ready(&self) -> broadcast::Receiver<PackReadyEvent> {
        self.ready_tx.subscribe()
    }

    /// Pop the next unread `PackReadyEvent` (non-blocking, safe for UI/Core polling).
    pub fn pop_ready_event(&self) -> Option<PackReadyEvent> {
        self.pending_ready.lock().unwrap().pop_front()
    }

    pub fn staging_dir(&self) -> PathBuf {
        self.root_dir.join(".staging")
    }

    /// Unified Pack install directory (`<packs_dir>/<id>/`) so newly created packs are
    /// immediately discoverable and playable with zero path mismatch.
    pub fn installed_dir(&self) -> PathBuf {
        self.root_dir.clone()
    }

    pub fn archive_dir(&self) -> Option<&Path> {
        self.archive_dir.as_deref()
    }

    /// Crash-recovery cleanup: remove all leftover staging directories without touching installed Packs.
    pub fn recover_staging(&self) -> Result<usize, String> {
        let mut removed = 0usize;
        for staging in [self.staging_dir(), self.root_dir.join("staging")] {
            if let Ok(entries) = std::fs::read_dir(&staging) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_dir() {
                        let _ = std::fs::remove_dir_all(&p);
                    } else {
                        let _ = std::fs::remove_file(&p);
                    }
                    removed += 1;
                }
            }
        }
        Ok(removed)
    }

    /// Enqueue a `sounds.create` job asynchronously, coalescing identical pending `(subject, qualifier)`.
    pub fn enqueue_create(
        self: &Arc<Self>,
        subject: &str,
        qualifier: Option<&str>,
        pinned: bool,
    ) -> Result<(CreateJobRecord, bool), String> {
        self.enqueue_create_with_metadata(
            subject,
            qualifier,
            pinned,
            CreatePackMetadata::default(),
        )
    }

    /// Enqueue a `sounds.create` job to append a brand-new `(visual, audio)` take onto an existing Pack.
    pub fn enqueue_create_new_take(
        self: &Arc<Self>,
        subject: &str,
        qualifier: Option<&str>,
        pinned: bool,
        lang: Option<String>,
    ) -> Result<(CreateJobRecord, bool), String> {
        self.enqueue_create_with_metadata(
            subject,
            qualifier,
            pinned,
            CreatePackMetadata {
                lang,
                add_take: true,
                ..Default::default()
            },
        )
    }

    fn canonicalize_create_subject(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        metadata: &CreatePackMetadata,
    ) -> (String, Option<String>) {
        // 1. Built-in multilingual alias map for common EN/HE/RU subjects so parallel
        //    requests in Hebrew/Russian & English coalesce into ONE creation job even
        //    before a pack is installed in packs.db.
        fn builtin_alias(raw: &str) -> Option<&'static str> {
            match raw.trim().to_lowercase().as_str() {
                "תרנגול" | "петух" | "rooster" | "cockerel" => Some("rooster"),
                "תרנגולת" | "תרנגול הודו" | "курица" | "hen" | "chicken" => Some("chicken"),
                "ברווז" | "утка" | "duck" => Some("duck"),
                "כלב" | "собака" | "dog" => Some("dog"),
                "חתול" | "חתולה" | "кошка" | "кот" | "cat" => Some("cat"),
                "פרה" | "корова" | "cow" => Some("cow"),
                "אריה" | "лев" | "lion" => Some("lion"),
                "פיל" | "слон" | "elephant" => Some("elephant"),
                "סוס" | "лошадь" | "horse" => Some("horse"),
                "כבשה" | "овца" | "sheep" => Some("sheep"),
                "חזיר" | "свинья" | "pig" => Some("pig"),
                "צפרדע" | "лягушка" | "frog" => Some("frog"),
                "ינשוף" | "сова" | "owl" => Some("owl"),
                "זאב" | "волк" | "wolf" => Some("wolf"),
                "דוב" | "медведь" | "bear" => Some("bear"),
                "קוף" | "обезьяна" | "monkey" => Some("monkey"),
                _ => None,
            }
        }

        let trimmed_sub = subject.trim();
        let trimmed_qual = qualifier.map(str::trim).filter(|q| !q.is_empty());

        // Check if an already-installed pack matches exact (subject, qualifier) or if the
        // qualifier itself is a canonical pack/alias (e.g. ("chicken", Some("rooster")) -> "rooster").
        // Never strip a real scene/variation qualifier (e.g. "in a cave") during sounds.create!
        if let Ok(Some(hit)) = self.pack_index.resolve_for_play(trimmed_sub, trimmed_qual) {
            let q = hit.qualifier.filter(|s| !s.trim().is_empty());
            return (hit.subject, q);
        }
        if let Some(q) = trimmed_qual {
            if let Ok(Some(hit)) = self.pack_index.resolve_for_play(q, None) {
                let hq = hit.qualifier.filter(|s| !s.trim().is_empty());
                return (hit.subject, hq);
            }
            if let Some(canon_q) = builtin_alias(q)
                && self.catalog.find_pack(canon_q, None).is_some()
            {
                return (canon_q.to_string(), None);
            }
        }
        if trimmed_qual.is_none()
            && let Some(existing) = self.catalog.find_pack(trimmed_sub, None)
        {
            return (existing.subject, existing.qualifier);
        }
        if let Some(canon) = builtin_alias(trimmed_sub) {
            return (canon.to_string(), trimmed_qual.map(String::from));
        }
        if let Some(en_title) = metadata
            .titles
            .get("en")
            .map(String::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            && !trimmed_sub.is_ascii()
        {
            return (en_title.to_lowercase(), trimmed_qual.map(String::from));
        }
        (trimmed_sub.to_string(), trimmed_qual.map(String::from))
    }

    /// Enqueue a `sounds.create` job with optional localized `titles`, `aliases`, and `add_take`.
    pub fn enqueue_create_with_metadata(
        self: &Arc<Self>,
        subject: &str,
        qualifier: Option<&str>,
        pinned: bool,
        metadata: CreatePackMetadata,
    ) -> Result<(CreateJobRecord, bool), String> {
        let (canon_subject, canon_qualifier) =
            self.canonicalize_create_subject(subject, qualifier, &metadata);
        let norm_subject = normalize_subject(&canon_subject);
        if norm_subject.is_empty() {
            return Err("subject must not be empty".into());
        }
        let norm_qual = canon_qualifier
            .as_deref()
            .map(normalize_subject)
            .filter(|q| !q.is_empty());
        let base_key = match &norm_qual {
            Some(q) => format!("{norm_subject}::{q}"),
            None => norm_subject.clone(),
        };
        let dedupe_key = if metadata.add_take {
            format!("{base_key}::new_take")
        } else {
            base_key
        };

        // Use the same lock order at enqueue and completion. A quiet request can
        // suppress the notification of a job that is still pending.
        let mut pending = self.pending_by_key.lock().unwrap();
        if let Some(existing) = pending.get_mut(&dedupe_key)
            && let Some(rec) = self.jobs.lock().unwrap().get(&existing.job_id).cloned()
            && matches!(rec.state, CreateJobState::Pending)
        {
            if metadata.ready_preference == ReadyPreference::Quiet {
                existing.ready_preference = ReadyPreference::Quiet;
            }
            return Ok((rec, true));
        }

        let job_id = format!("job-{}", uuid::Uuid::new_v4());
        let origin_turn_id = self.sessions.current_turn_id();
        let origin_presentation_id = self.sessions.current_presentation_id();
        let record = CreateJobRecord {
            job_id: job_id.clone(),
            dedupe_key: dedupe_key.clone(),
            subject: canon_subject,
            qualifier: canon_qualifier,
            origin_turn_id,
            origin_presentation_id,
            state: CreateJobState::Pending,
            pack_id: None,
            ready_decision: None,
            error: None,
            created_at: Utc::now(),
        };

        let display_label = match record.qualifier.as_deref() {
            Some(q) => format!("Creating \"{} {}\"", title_case(&record.subject), q),
            None if metadata.add_take => format!("Adding new take for \"{}\"", title_case(&record.subject)),
            None => format!("Creating \"{}\"", title_case(&record.subject)),
        };
        let _ = self.job_registry.register(
            &job_id,
            "sounds.create",
            display_label,
            "Queued…",
            0.05,
            origin_turn_id,
        );

        self.jobs
            .lock()
            .unwrap()
            .insert(job_id.clone(), record.clone());
        pending.insert(
            dedupe_key,
            PendingCreate {
                job_id: job_id.clone(),
                ready_preference: metadata.ready_preference,
            },
        );
        drop(pending);

        let this = Arc::clone(self);
        let subj = record.subject.clone();
        let qual = record.qualifier.clone();
        let jid = job_id.clone();
        tokio::spawn(async move {
            this.run_job(&jid, &subj, qual.as_deref(), pinned, metadata)
                .await;
        });

        Ok((record, false))
    }

    /// Execute a `sounds.create` job directly and wait for completion (useful for tests/CLI).
    pub async fn create_and_wait(
        self: &Arc<Self>,
        subject: &str,
        qualifier: Option<&str>,
        pinned: bool,
    ) -> Result<CreateJobRecord, String> {
        self.create_and_wait_with_metadata(
            subject,
            qualifier,
            pinned,
            CreatePackMetadata::default(),
        )
        .await
    }

    /// Execute a `sounds.create` job with metadata directly and wait for completion.
    pub async fn create_and_wait_with_metadata(
        self: &Arc<Self>,
        subject: &str,
        qualifier: Option<&str>,
        pinned: bool,
        metadata: CreatePackMetadata,
    ) -> Result<CreateJobRecord, String> {
        let (rec, _) = self.enqueue_create_with_metadata(subject, qualifier, pinned, metadata)?;
        for _ in 0..500 {
            if let Some(cur) = self.job_status(&rec.job_id)
                && !matches!(cur.state, CreateJobState::Pending)
            {
                return Ok(cur);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Err("sounds.create timed out".into())
    }

    /// Atomically re-hydrate an evicted Pack from the configured archive back into the
    /// 112 MiB hot cache (verifying manifest + SHA-256 + enforcing LRU budget before swap).
    pub async fn rehydrate_from_archive(&self, canonical_id: &str) -> Result<PackManifest, String> {
        if canonical_id.trim().is_empty()
            || canonical_id.contains('/')
            || canonical_id.contains('\\')
            || canonical_id.contains("..")
            || Path::new(canonical_id).is_absolute()
        {
            return Err(format!("invalid canonical pack id '{canonical_id}'"));
        }
        let rec = self
            .pack_index
            .get(canonical_id)?
            .ok_or_else(|| format!("pack '{canonical_id}' not found in FTS5 index"))?;

        let archive_path = if let Some(ref uri) = rec.archive_uri {
            if let Some(path_str) = uri.strip_prefix("file://") {
                PathBuf::from(path_str)
            } else {
                PathBuf::from(uri)
            }
        } else if let Some(ref adir) = self.archive_dir {
            adir.join(canonical_id)
        } else {
            return Err("rehydrate_unavailable: no archive configured for pack".into());
        };

        if !archive_path.is_dir() || !archive_path.join("manifest.json").is_file() {
            return Err(format!(
                "rehydrate_unavailable: archive directory '{}' missing",
                archive_path.display()
            ));
        }

        let stage_path = self
            .staging_dir()
            .join(format!("rehydrate-{canonical_id}-{}", uuid::Uuid::new_v4()));
        let res = self
            .rehydrate_via_staging(&archive_path, &stage_path, canonical_id, &rec.sha256)
            .await;
        if stage_path.exists() {
            let _ = tokio::fs::remove_dir_all(&stage_path).await;
        }
        res
    }

    async fn rehydrate_via_staging(
        &self,
        archive_path: &Path,
        stage_path: &Path,
        canonical_id: &str,
        expected_bundle_sha: &str,
    ) -> Result<PackManifest, String> {
        copy_dir_files(archive_path, stage_path)?;
        let mut manifest = verify_staged_pack(stage_path)?;
        if !expected_bundle_sha.is_empty() && !expected_bundle_sha.starts_with("builtin-") {
            let actual_bundle_sha = bundle_sha256(&manifest.visual_sha256, &manifest.audio_sha256);
            if actual_bundle_sha != expected_bundle_sha {
                return Err(format!(
                    "archive SHA-256 mismatch for '{canonical_id}': expected {expected_bundle_sha}, got {actual_bundle_sha}"
                ));
            }
        }
        manifest.last_used_unix = now_unix();
        let updated_manifest = serde_json::to_vec_pretty(&manifest)
            .map_err(|e| format!("serialize rehydrated manifest: {e}"))?;
        tokio::fs::write(stage_path.join("manifest.json"), &updated_manifest)
            .await
            .map_err(|e| format!("write rehydrated manifest: {e}"))?;

        // Enforce 112 MiB installed cap before atomic swap.
        self.evict_for_install(manifest.total_bytes, manifest.pinned, &manifest.id)?;

        let dest = self.installed_dir().join(&manifest.id);
        let backup = self.installed_dir().join(format!(".{}.prev", manifest.id));
        if backup.exists() {
            let _ = tokio::fs::remove_dir_all(&backup).await;
        }
        let had_existing = dest.exists();
        if had_existing {
            tokio::fs::rename(&dest, &backup)
                .await
                .map_err(|e| format!("backup existing pack: {e}"))?;
        }
        if let Err(e) = tokio::fs::rename(stage_path, &dest).await {
            if had_existing {
                let _ = tokio::fs::rename(&backup, &dest).await;
            }
            return Err(format!("atomic rehydrate rename failed: {e}"));
        }
        if had_existing {
            let _ = tokio::fs::remove_dir_all(&backup).await;
        }

        let thumb_path_str = manifest
            .thumb_file
            .as_deref()
            .map(|tf| dest.join(tf).display().to_string());
        self.pack_index.mark_rehydrated(
            &manifest.id,
            &dest.display().to_string(),
            thumb_path_str.as_deref(),
            manifest.total_bytes,
            manifest.last_used_unix,
        )?;
        let entry = SoundPackEntry::from_pack_dir(&dest).unwrap_or_else(|_| {
            let vp = dest.join(&manifest.visual_file).display().to_string();
            let ap = dest.join(&manifest.audio_file).display().to_string();
            let mut titles = BTreeMap::new();
            titles.insert("en".into(), manifest.title.clone());
            SoundPackEntry {
                id: manifest.id.clone(),
                subject: manifest.subject.clone(),
                title: manifest.title.clone(),
                titles,
                qualifier: manifest.qualifier.clone(),
                generated: manifest.generated,
                pinned: manifest.pinned,
                visual_path: vp.clone(),
                images: vec![SoundImage::new(format!("{}-img-1", manifest.id), vp)],
                takes: vec![SoundTake::new(format!("{}-take-1", manifest.id), ap)],
            }
        });
        self.catalog.register_pack(entry);

        Ok(manifest)
    }

    /// Toggle pin status on a Pack in SQLite FTS5, on-disk manifest (if locally installed),
    /// and live SoundsCatalog so favorites are protected from 112 MiB LRU eviction.
    pub fn set_pinned(&self, canonical_id: &str, pinned: bool) -> Result<PackRecord, String> {
        let updated = self.pack_index.set_pinned(canonical_id, pinned)?;
        let manifest_path = self.installed_dir().join(canonical_id).join("manifest.json");
        if manifest_path.is_file()
            && let Ok(raw) = std::fs::read_to_string(&manifest_path)
            && let Ok(mut manifest) = serde_json::from_str::<PackManifest>(&raw)
        {
            manifest.pinned = pinned;
            if let Ok(bytes) = serde_json::to_vec_pretty(&manifest) {
                let tmp = manifest_path.with_extension("json.tmp");
                let _ = std::fs::write(&tmp, bytes);
                let _ = std::fs::rename(&tmp, &manifest_path);
            }
        }
        if let Some(mut entry) = self.catalog.get_pack(canonical_id) {
            entry.pinned = pinned;
            self.catalog.register_pack(entry);
        }
        Ok(updated)
    }

    pub fn cancel_job(&self, job_id: &str) {
        let _ = self.job_registry.cancel(job_id);
    }

    pub fn job_status(&self, job_id: &str) -> Option<CreateJobRecord> {
        self.jobs.lock().unwrap().get(job_id).cloned()
    }

    async fn run_job(
        &self,
        job_id: &str,
        subject: &str,
        qualifier: Option<&str>,
        pinned: bool,
        metadata: CreatePackMetadata,
    ) {
        let stage_path = self.staging_dir().join(job_id);
        let is_new_take = metadata.add_take;
        let lang = metadata
            .lang
            .as_deref()
            .map(normalize_lang_tag)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "en".to_string());
        let result = self
            .execute_pipeline(job_id, &stage_path, subject, qualifier, pinned, &metadata)
            .await;

        // Always clean up staging path if still present (failure, cancellation, or leftover).
        if stage_path.exists() {
            let _ = tokio::fs::remove_dir_all(&stage_path).await;
        }

        let mut ready_event = None;
        {
            let mut pending = self.pending_by_key.lock().unwrap();
            let mut jobs = self.jobs.lock().unwrap();
            if let Some(rec) = jobs.get_mut(job_id) {
                let preference = pending.get(&rec.dedupe_key)
                    .map_or(ReadyPreference::Default, |entry| entry.ready_preference);
                if let Ok((manifest, _, _)) = &result {
                    self.job_registry.mark_ready(job_id, &manifest.id);
                }
                let result = if self.is_cancelled(job_id) {
                    Err("cancelled".into())
                } else {
                    result
                };
                let delivery = self.decisions.as_ref().filter(|_| {
                    result.is_ok() && preference == ReadyPreference::WhenConvenient
                });
                if delivery.is_none() {
                    pending.remove(&rec.dedupe_key);
                }
                match result {
                    Ok((manifest, titles, ready_decision)) => {
                        rec.state = CreateJobState::Installed;
                        rec.pack_id = Some(manifest.id.clone());
                        rec.ready_decision = Some(if preference == ReadyPreference::Quiet {
                            ReadyPromptDecision::BackgroundInstalledQuiet
                        } else {
                            ready_decision
                        });
                        rec.error = None;
                        let title = titles
                            .get(&lang)
                            .or_else(|| titles.get("en"))
                            .cloned()
                            .unwrap_or_else(|| manifest.title.clone());
                        if preference != ReadyPreference::Quiet {
                            ready_event = Some((
                                PackReadyEvent {
                                    pack_id: manifest.id,
                                    subject: manifest.subject,
                                    title,
                                    titles,
                                    lang,
                                    is_new_take,
                                },
                                delivery.map(|decisions| (
                                    decisions,
                                    rec.dedupe_key.clone(),
                                    rec.origin_turn_id,
                                    rec.origin_presentation_id,
                                )),
                            ));
                        }
                    }
                    Err(err) if err == "cancelled" => {
                        let _ = self.job_registry.cancel(job_id);
                        rec.state = CreateJobState::Cancelled;
                        rec.error = Some(err);
                    }
                    Err(err) => {
                        self.job_registry.mark_failed(job_id, &err);
                        rec.state = CreateJobState::Failed;
                        rec.error = Some(err);
                    }
                }
            }
        }
        // Pack installation and Jobs readiness are already committed. Only delivery may wait.
        if let Some((evt, delivery)) = ready_event {
            if let Some((decisions, dedupe_key, origin_turn, origin_presentation)) = delivery {
                let decision_turn = self.sessions.current_turn_id();
                let decision_presentation = self.sessions.current_presentation_id();
                let request = DecisionRequest {
                    goal: "Choose whether to queue a brief Sounds Pack ready announcement for an idle moment or leave it quietly available in Jobs.".into(),
                    context: BTreeMap::from([
                        ("same_turn".into(), (decision_turn == origin_turn).to_string()),
                        (
                            "same_presentation".into(),
                            (decision_presentation == origin_presentation).to_string(),
                        ),
                        ("new_take".into(), evt.is_new_take.to_string()),
                    ]),
                    choices: vec![
                        DecisionChoice::new("announce", "Queue the usual brief ready announcement for an idle moment."),
                        DecisionChoice::new("quiet", "Make the result available in Jobs without a ready announcement."),
                    ],
                };
                let choice = decisions.select(&request).await;
                let mut pending = self.pending_by_key.lock().unwrap();
                let superseded = pending.get(&dedupe_key).is_none_or(|entry| entry.job_id != job_id);
                if !superseded {
                    pending.remove(&dedupe_key);
                }
                if superseded || choice.is_some_and(|choice| {
                    choice == "quiet"
                        || !self.sessions.can_surface_async_result(decision_turn, decision_presentation)
                }) {
                    if let Some(rec) = self.jobs.lock().unwrap().get_mut(job_id) {
                        rec.ready_decision = Some(ReadyPromptDecision::BackgroundInstalledQuiet);
                    }
                    return;
                }
                self.queue_ready_event(evt);
            } else {
                self.queue_ready_event(evt);
            }
        }
    }

    fn queue_ready_event(&self, event: PackReadyEvent) {
        let norm_id = normalize_subject(&event.pack_id);
        let norm_subj = normalize_subject(&event.subject);
        let mut queue = self.pending_ready.lock().unwrap();
        // Dedupe by canonical pack_id or normalized subject so the same pack never emits
        // duplicate ready notifications or cards.
        let duplicate = queue.iter().any(|existing| {
            (!norm_id.is_empty() && normalize_subject(&existing.pack_id) == norm_id)
                || (!norm_subj.is_empty() && normalize_subject(&existing.subject) == norm_subj)
        });
        if duplicate {
            return;
        }
        if queue.len() >= 16 {
            queue.pop_front();
        }
        queue.push_back(event.clone());
        drop(queue);
        let _ = self.ready_tx.send(event);
    }

    fn is_cancelled(&self, job_id: &str) -> bool {
        self.job_registry.is_cancelled(job_id)
    }

    async fn execute_pipeline(
        &self,
        job_id: &str,
        stage_path: &Path,
        subject: &str,
        qualifier: Option<&str>,
        pinned: bool,
        metadata: &CreatePackMetadata,
    ) -> Result<(PackManifest, BTreeMap<String, String>, ReadyPromptDecision), String> {
        if self.is_cancelled(job_id) {
            return Err("cancelled".into());
        }

        // 1. Fetch/generate visual + audio in parallel.
        self.job_registry.update_stage(
            job_id,
            JobStatus::Running,
            "Generating visual & sound…",
            0.35,
        );
        let cancelled = || self.is_cancelled(job_id);
        let (visual, audio) = tokio::try_join!(
            self.visual_provider.fetch_visual_for_job(subject, qualifier, &cancelled),
            self.audio_provider.fetch_audio_for_job(subject, qualifier, &cancelled),
        )?;

        if self.is_cancelled(job_id) {
            return Err("cancelled".into());
        }

        // 2. Validate decoded image dimensions (MUST be landscape >= 1280x800 & 16:10-compatible),
        //    compact visual to compressed JPEG (q82) unless already WebP/JPEG, AND generate a
        //    compact 320x200 JPEG thumbnail (`thumb.jpg`, ~10-25 KB) for the Grid Library.
        self.job_registry
            .update_stage(job_id, JobStatus::Running, "Validating…", 0.80);
        let (width, height, compact_visual_bytes, visual_ext, visual_format, thumb_bytes_vec) =
            validate_and_compact_visual_with_thumb(&visual.bytes)?;
        let thumb_bytes = thumb_bytes_vec.len() as u64;

        // 3. Validate audio (supports both Ogg/Opus compact container and RIFF/WAVE PCM16).
        let audio_info = validate_audio_bytes(&audio.bytes)?;

        // 4. Enforce 16 MiB staging cap BEFORE writing/installing (including thumbnail bytes).
        let staged_bytes =
            compact_visual_bytes.len() as u64 + thumb_bytes + audio.bytes.len() as u64 + 4096;
        let current_staging = dir_size_bytes(&self.staging_dir());
        if current_staging + staged_bytes > self.budget.staging_cap_bytes {
            return Err(format!(
                "staging budget exceeded: {} + {} > {} bytes",
                current_staging, staged_bytes, self.budget.staging_cap_bytes
            ));
        }

        // 5. Write files + thumbnail + manifest into staging and re-verify SHA-256 checksums on disk.
        tokio::fs::create_dir_all(stage_path)
            .await
            .map_err(|e| format!("create stage dir: {e}"))?;

        let visual_file = format!("visual.{visual_ext}");
        let thumb_file = "thumb.jpg".to_string();
        let audio_file = format!("audio.{}", audio_info.extension);
        let visual_sha256 = sha256_hex(&compact_visual_bytes);
        let thumb_sha256 = sha256_hex(&thumb_bytes_vec);
        let audio_sha256 = sha256_hex(&audio.bytes);

        let pack_id = match qualifier.map(normalize_subject).filter(|q| !q.is_empty()) {
            Some(q) => format!("{}-{}", normalize_subject(subject), q),
            None => normalize_subject(subject),
        };
        let title = match qualifier.filter(|q| !q.trim().is_empty()) {
            Some(q) => format!("{} ({})", title_case(subject), q.trim()),
            None => title_case(subject),
        };

        let existing_dest = self.installed_dir().join(&pack_id);
        let mut toml_images: Vec<SoundImage> = Vec::new();
        let mut toml_takes: Vec<SoundTake> = Vec::new();
        let mut titles: BTreeMap<String, String> = BTreeMap::new();
        let mut aliases_map: BTreeMap<String, Vec<String>> = BTreeMap::new();

        // When adding a new take to an existing pack on disk, carry over existing files & manifest lists.
        if metadata.add_take && existing_dest.is_dir() {
            let _ = copy_dir_files(&existing_dest, stage_path);
            if let Ok(prev_toml_raw) = std::fs::read_to_string(existing_dest.join("pack.toml"))
                && let Ok(prev) = toml::from_str::<SoundPackTomlManifest>(&prev_toml_raw)
            {
                titles = prev.titles;
                aliases_map = prev.aliases;
                toml_images = prev.images;
                toml_takes = prev.takes;
            } else if let Ok(prev_entry) = SoundPackEntry::from_pack_dir(&existing_dest) {
                titles = prev_entry.titles;
                for img in prev_entry.images {
                    let rel = Path::new(&img.path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&visual_file)
                        .to_string();
                    toml_images.push(SoundImage {
                        path: rel,
                        thumb_path: img.thumb_path.and_then(|p| {
                            Path::new(&p)
                                .file_name()
                                .and_then(|n| n.to_str())
                                .map(String::from)
                        }),
                        ..img
                    });
                }
                for take in prev_entry.takes {
                    let rel = Path::new(&take.path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&audio_file)
                        .to_string();
                    toml_takes.push(SoundTake { path: rel, ..take });
                }
            }
        }

        for (k, v) in &metadata.titles {
            let tag = normalize_lang_tag(k);
            if !tag.is_empty() && !v.trim().is_empty() {
                titles.insert(tag, v.trim().to_string());
            }
        }
        titles.entry("en".into()).or_insert_with(|| title.clone());
        let (default_en, default_he, default_ru) = multilingual_aliases_for(subject);
        for (lang_key, default_str) in [
            ("en", default_en.as_str()),
            ("he", default_he.as_str()),
            ("ru", default_ru.as_str()),
        ] {
            let entry = aliases_map.entry(lang_key.into()).or_default();
            if entry.is_empty() && !default_str.is_empty() {
                for tok in default_str.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    entry.push(tok.to_string());
                }
            }
        }
        for (k, list) in &metadata.aliases {
            let tag = normalize_lang_tag(k);
            if !tag.is_empty() {
                let entry = aliases_map.entry(tag).or_default();
                for item in list {
                    let clean = item.trim().to_string();
                    if !clean.is_empty() && !entry.contains(&clean) {
                        entry.push(clean);
                    }
                }
            }
        }

        let new_img_idx = toml_images.len() + 1;
        let new_take_idx = toml_takes.len() + 1;
        let staged_visual_name = if metadata.add_take && !toml_images.is_empty() {
            format!("visual-{new_img_idx}.{visual_ext}")
        } else {
            visual_file.clone()
        };
        let staged_audio_name = if metadata.add_take && !toml_takes.is_empty() {
            format!("take-{new_take_idx}.{}", audio_info.extension)
        } else {
            audio_file.clone()
        };

        tokio::fs::write(stage_path.join(&staged_visual_name), &compact_visual_bytes)
            .await
            .map_err(|e| format!("write staged visual: {e}"))?;
        if !stage_path.join(&visual_file).exists() {
            tokio::fs::write(stage_path.join(&visual_file), &compact_visual_bytes)
                .await
                .map_err(|e| format!("write staged primary visual: {e}"))?;
        }
        tokio::fs::write(stage_path.join(&thumb_file), &thumb_bytes_vec)
            .await
            .map_err(|e| format!("write staged thumb: {e}"))?;
        tokio::fs::write(stage_path.join(&staged_audio_name), &audio.bytes)
            .await
            .map_err(|e| format!("write staged audio: {e}"))?;
        if !stage_path.join(&audio_file).exists() {
            tokio::fs::write(stage_path.join(&audio_file), &audio.bytes)
                .await
                .map_err(|e| format!("write staged primary audio: {e}"))?;
        }

        let new_img_id = format!("{pack_id}-img-{new_img_idx}");
        toml_images.push(SoundImage {
            id: new_img_id.clone(),
            path: staged_visual_name.clone(),
            thumb_path: Some(thumb_file.clone()),
            caption: None,
            generated: visual.generated,
            provenance: Some(visual.provenance.clone()),
        });
        toml_takes.push(SoundTake {
            id: format!("{pack_id}-take-{new_take_idx}"),
            path: staged_audio_name.clone(),
            labels: BTreeMap::new(),
            image_id: Some(new_img_id),
            duration_ms: audio_info.duration_ms,
            generated: audio.generated,
            provenance: Some(audio.provenance.clone()),
        });

        let toml_manifest = SoundPackTomlManifest {
            schema_version: 2,
            id: pack_id.clone(),
            subject: subject.trim().to_string(),
            title: title.clone(),
            titles: titles.clone(),
            aliases: aliases_map.clone(),
            qualifier: qualifier
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from),
            category: None,
            thumb: None,
            tags: match qualifier.map(str::trim).filter(|s| !s.is_empty()) {
                Some(q) => vec![
                    q.to_string(),
                    if visual.generated || audio.generated {
                        "generated".into()
                    } else {
                        "curated".into()
                    },
                ],
                None => vec![if visual.generated || audio.generated {
                    "generated".into()
                } else {
                    "curated".into()
                }],
            },
            generated: visual.generated || audio.generated,
            pinned,
            images: toml_images,
            takes: toml_takes,
        };
        let toml_text =
            toml::to_string_pretty(&toml_manifest).map_err(|e| format!("serialize pack.toml: {e}"))?;
        tokio::fs::write(stage_path.join("pack.toml"), toml_text.as_bytes())
            .await
            .map_err(|e| format!("write staged pack.toml: {e}"))?;

        let mut manifest = PackManifest {
            schema_version: 1,
            id: pack_id.clone(),
            subject: subject.trim().to_string(),
            title: title.clone(),
            qualifier: qualifier
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from),
            generated: visual.generated || audio.generated,
            pinned,
            visual_file: visual_file.clone(),
            thumb_file: Some(thumb_file.clone()),
            audio_file: audio_file.clone(),
            visual_format: visual_format.clone(),
            audio_format: audio_info.format.clone(),
            visual_sha256: if metadata.add_take && stage_path.join(&visual_file).is_file() {
                sha256_hex(&std::fs::read(stage_path.join(&visual_file)).unwrap_or_else(|_| compact_visual_bytes.clone()))
            } else {
                visual_sha256.clone()
            },
            thumb_sha256: Some(thumb_sha256),
            thumb_bytes,
            audio_sha256: if metadata.add_take && stage_path.join(&audio_file).is_file() {
                sha256_hex(&std::fs::read(stage_path.join(&audio_file)).unwrap_or_else(|_| audio.bytes.clone()))
            } else {
                audio_sha256.clone()
            },
            width,
            height,
            sample_rate: audio_info.sample_rate,
            channels: audio_info.channels,
            duration_ms: audio_info.duration_ms,
            provenance_visual: visual.provenance,
            provenance_audio: audio.provenance,
            total_bytes: 0,
            last_used_unix: now_unix(),
        };
        let manifest_bytes =
            serde_json::to_vec_pretty(&manifest).map_err(|e| format!("serialize manifest: {e}"))?;
        manifest.total_bytes = compact_visual_bytes.len() as u64
            + thumb_bytes
            + audio.bytes.len() as u64
            + manifest_bytes.len() as u64;
        let final_manifest_bytes =
            serde_json::to_vec_pretty(&manifest).map_err(|e| format!("serialize manifest: {e}"))?;
        tokio::fs::write(stage_path.join("manifest.json"), &final_manifest_bytes)
            .await
            .map_err(|e| format!("write staged manifest: {e}"))?;

        // Re-verify manifest + checksums from staging disk before atomic swap.
        verify_staged_pack(stage_path)?;

        if self.is_cancelled(job_id) {
            return Err("cancelled".into());
        }

        // 6. Optional archive sync (before moving staging so archive is always complete & verified).
        let archive_uri = if let Some(ref adir) = self.archive_dir {
            let arch_dest = adir.join(&pack_id);
            let arch_tmp = adir.join(format!(".{pack_id}.tmp-{}", uuid::Uuid::new_v4()));
            copy_dir_files(stage_path, &arch_tmp)?;
            if arch_dest.exists() {
                let _ = std::fs::remove_dir_all(&arch_dest);
            }
            std::fs::rename(&arch_tmp, &arch_dest)
                .map_err(|e| format!("atomic archive sync: {e}"))?;
            Some(format!("file://{}", arch_dest.display()))
        } else {
            None
        };

        // 7. Enforce 112 MiB installed cap (with 32 MiB reserved for pinned Packs) via LRU eviction
        // of unpinned packs ONLY — preserving SQLite FTS5 rows with `local_path = NULL`!
        self.evict_for_install(manifest.total_bytes, manifest.pinned, &pack_id)?;

        // 8. Atomic install directly into `<packs_dir>/<pack_id>` preserving working packs on error.
        let dest = self.installed_dir().join(&pack_id);
        let backup = self.installed_dir().join(format!(".{pack_id}.prev"));
        if backup.exists() {
            let _ = tokio::fs::remove_dir_all(&backup).await;
        }
        let had_existing = dest.exists();
        if had_existing {
            tokio::fs::rename(&dest, &backup)
                .await
                .map_err(|e| format!("backup existing pack: {e}"))?;
        }
        if let Err(e) = tokio::fs::rename(stage_path, &dest).await {
            if had_existing {
                let _ = tokio::fs::rename(&backup, &dest).await;
            }
            return Err(format!("atomic install rename failed: {e}"));
        }
        if had_existing {
            let _ = tokio::fs::remove_dir_all(&backup).await;
        }

        // 9. Update SQLite FTS5 Pack index + live hot Sounds catalog.
        let aliases_en = aliases_map
            .get("en")
            .map(|v| v.join(", "))
            .filter(|s| !s.is_empty())
            .unwrap_or(default_en);
        let aliases_he = aliases_map
            .get("he")
            .map(|v| v.join(", "))
            .filter(|s| !s.is_empty())
            .unwrap_or(default_he);
        let aliases_ru = aliases_map
            .get("ru")
            .map(|v| v.join(", "))
            .filter(|s| !s.is_empty())
            .unwrap_or(default_ru);
        let tags = match &manifest.qualifier {
            Some(q) => format!("{q} {}", if manifest.generated { "generated" } else { "curated" }),
            None => if manifest.generated { "generated" } else { "curated" }.to_string(),
        };
        self.pack_index.upsert(&PackRecord {
            canonical_id: manifest.id.clone(),
            subject: manifest.subject.clone(),
            title: manifest.title.clone(),
            aliases_en,
            aliases_he,
            aliases_ru,
            qualifier: manifest.qualifier.clone().unwrap_or_default(),
            tags,
            generated: manifest.generated,
            pinned: manifest.pinned,
            size_bytes: manifest.total_bytes,
            last_played_at: manifest.last_used_unix,
            local_path: Some(dest.display().to_string()),
            thumb_path: manifest
                .thumb_file
                .as_deref()
                .map(|tf| dest.join(tf).display().to_string()),
            archive_uri,
            sha256: bundle_sha256(&manifest.visual_sha256, &manifest.audio_sha256),
            visual_format: manifest.visual_format.clone(),
            audio_format: manifest.audio_format.clone(),
        })?;

        let entry = SoundPackEntry::from_pack_dir(&dest).unwrap_or_else(|_| {
            let vp = dest.join(&manifest.visual_file).display().to_string();
            let ap = dest.join(&manifest.audio_file).display().to_string();
            SoundPackEntry {
                id: manifest.id.clone(),
                subject: manifest.subject.clone(),
                title: manifest.title.clone(),
                titles: titles.clone(),
                qualifier: manifest.qualifier.clone(),
                generated: manifest.generated,
                pinned: manifest.pinned,
                visual_path: vp.clone(),
                images: vec![SoundImage::new(format!("{}-img-1", manifest.id), vp)],
                takes: vec![SoundTake::new(format!("{}-take-1", manifest.id), ap)],
            }
        });
        self.catalog.register_pack(entry);

        // 10. Turn-ID & Presentation-ID fencing for Ready prompt.
        let (orig_turn, orig_pres) = {
            let jobs = self.jobs.lock().unwrap();
            let rec = jobs.get(job_id).unwrap();
            (rec.origin_turn_id, rec.origin_presentation_id)
        };
        let decision = if self.sessions.can_surface_async_result(orig_turn, orig_pres) {
            ReadyPromptDecision::SurfacePrompt
        } else {
            ReadyPromptDecision::BackgroundInstalledFenced
        };

        Ok((manifest, titles, decision))
    }

    /// Enforce installed cap & pinned reserve by LRU-evicting unpinned local media files only.
    /// Preserves SQLite `packs` + `packs_fts` metadata rows with `local_path = NULL` (and `archive_uri` intact).
    fn evict_for_install(
        &self,
        incoming_bytes: u64,
        incoming_pinned: bool,
        incoming_id: &str,
    ) -> Result<(), String> {
        let mut installed = self.load_installed_manifests();
        installed.retain(|(m, _)| m.id != incoming_id);

        // Reflect live pin toggles from SQLite `pack_index` so pinning protects Packs immediately.
        for (m, _) in &mut installed {
            if let Ok(Some(rec)) = self.pack_index.get(&m.id) {
                m.pinned = rec.pinned;
            }
        }

        let pinned_bytes: u64 = installed
            .iter()
            .filter(|(m, _)| m.pinned)
            .map(|(m, _)| m.total_bytes)
            .sum();
        let mut unpinned: Vec<(PackManifest, PathBuf)> = installed
            .into_iter()
            .filter(|(m, _)| !m.pinned)
            .collect();
        let mut unpinned_bytes: u64 = unpinned.iter().map(|(m, _)| m.total_bytes).sum();

        let max_unpinned = self
            .budget
            .installed_cap_bytes
            .saturating_sub(pinned_bytes.max(self.budget.pinned_reserve_bytes));

        if incoming_pinned {
            if pinned_bytes + incoming_bytes > self.budget.installed_cap_bytes {
                return Err(format!(
                    "installed cap exceeded by pinned packs ({} + {} > {})",
                    pinned_bytes, incoming_bytes, self.budget.installed_cap_bytes
                ));
            }
        } else if incoming_bytes > max_unpinned {
            return Err(format!(
                "unpinned pack ({incoming_bytes} B) exceeds unpinned budget ({max_unpinned} B; {} B reserved for pins)",
                self.budget.pinned_reserve_bytes
            ));
        }

        // Oldest last_used_unix first (LRU), enriched by SQLite `last_played_at` if newer.
        unpinned.sort_by_key(|(m, _)| {
            let db_ts = self
                .pack_index
                .get(&m.id)
                .ok()
                .flatten()
                .map(|r| r.last_played_at)
                .unwrap_or(0);
            m.last_used_unix.max(db_ts)
        });

        let target_total = self.budget.installed_cap_bytes;
        while (pinned_bytes + unpinned_bytes + incoming_bytes > target_total)
            || (!incoming_pinned && unpinned_bytes + incoming_bytes > max_unpinned)
        {
            if let Some((victim, path)) = unpinned.first().cloned() {
                let _ = std::fs::remove_dir_all(&path);
                self.catalog.remove_pack(&victim.id);
                // Preserve SQLite FTS5 metadata row + archive_uri with local_path = NULL!
                let _ = self.pack_index.mark_evicted(&victim.id);
                unpinned_bytes = unpinned_bytes.saturating_sub(victim.total_bytes);
                unpinned.remove(0);
            } else {
                return Err(format!(
                    "insufficient installed budget: pinned packs ({pinned_bytes} B) cannot be evicted"
                ));
            }
        }
        Ok(())
    }

    pub fn load_installed_manifests(&self) -> Vec<(PackManifest, PathBuf)> {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(self.installed_dir()) else {
            return out;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_dir() {
                continue;
            }
            if let Some(name) = p.file_name().and_then(|n| n.to_str())
                && (name.starts_with('.') || name == "staging" || name == "archive")
            {
                continue;
            }
            let manifest_path = p.join("manifest.json");
            if let Ok(raw) = std::fs::read_to_string(&manifest_path)
                && let Ok(m) = serde_json::from_str::<PackManifest>(&raw)
            {
                out.push((m, p));
            }
        }
        out
    }
}

pub const MAX_IMAGE_DIMENSION: u32 = 12_000;
pub const MAX_IMAGE_PIXELS: u64 = 64_000_000;

/// Inspect encoded image header dimensions before decoding full pixels to block decompression bombs.
pub(crate) fn check_image_header_bounds(bytes: &[u8], label: &str) -> Result<(u32, u32), String> {
    if bytes.is_empty() {
        return Err(format!("invalid or undecodable {label}: empty image payload"));
    }
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("unrecognized {label} header: {e}"))?;
    let (width, height) = reader
        .into_dimensions()
        .map_err(|e| format!("invalid {label} header: {e}"))?;
    if width == 0
        || height == 0
        || width > MAX_IMAGE_DIMENSION
        || height > MAX_IMAGE_DIMENSION
        || (u64::from(width) * u64::from(height)) > MAX_IMAGE_PIXELS
    {
        return Err(format!(
            "{label} dimensions {width}x{height} exceed safe bounds"
        ));
    }
    Ok((width, height))
}

fn resolve_safe_stage_path(stage_dir: &Path, rel: &str) -> Result<PathBuf, String> {
    let trimmed = rel.trim();
    if trimmed.is_empty() {
        return Err("staged asset path must not be empty".into());
    }
    let rel_path = Path::new(trimmed);
    if rel_path.is_absolute()
        || rel_path.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        return Err(format!("staged asset path '{rel}' escapes stage directory"));
    }
    let canonical_stage = std::fs::canonicalize(stage_dir)
        .map_err(|e| format!("canonicalize stage dir: {e}"))?;
    let candidate = stage_dir.join(rel_path);
    let canonical_target = std::fs::canonicalize(&candidate)
        .map_err(|e| format!("resolve staged asset '{rel}': {e}"))?;
    if !canonical_target.starts_with(&canonical_stage) {
        return Err(format!(
            "staged asset path '{rel}' escapes stage directory via symlink"
        ));
    }
    Ok(canonical_target)
}

/// Validate decoded image dimensions: MUST be landscape >= 1280x800 and 16:10-compatible.
pub fn validate_visual_bytes(bytes: &[u8]) -> Result<(u32, u32), String> {
    check_image_header_bounds(bytes, "visual asset")?;
    let img = image::load_from_memory(bytes)
        .map_err(|e| format!("invalid or undecodable image asset: {e}"))?;
    let w = img.width();
    let h = img.height();
    if w < h {
        return Err(format!(
            "visual asset must be landscape, got portrait {w}x{h}"
        ));
    }
    if w < MIN_VISUAL_WIDTH || h < MIN_VISUAL_HEIGHT {
        return Err(format!(
            "visual asset {w}x{h} below minimum {MIN_VISUAL_WIDTH}x{MIN_VISUAL_HEIGHT}"
        ));
    }
    let ratio = w as f64 / h as f64;
    if !(MIN_ASPECT_RATIO..=MAX_ASPECT_RATIO).contains(&ratio) {
        return Err(format!(
            "visual asset {w}x{h} aspect ratio {ratio:.2} outside 16:10-compatible range {MIN_ASPECT_RATIO:.2}..={MAX_ASPECT_RATIO:.2}"
        ));
    }
    Ok((w, h))
}

/// Validate visual dimensions, compact PNGs into JPEG (q82), and generate a 320x200 JPEG thumbnail.
pub fn validate_and_compact_visual_with_thumb(
    bytes: &[u8],
) -> Result<(u32, u32, Vec<u8>, String, String, Vec<u8>), String> {
    let format = image::guess_format(bytes)
        .map_err(|e| format!("unknown image format: {e}"))?;
    check_image_header_bounds(bytes, "visual asset")?;
    let img = image::load_from_memory(bytes)
        .map_err(|e| format!("invalid or undecodable image asset: {e}"))?;
    let w = img.width();
    let h = img.height();
    if w < h {
        return Err(format!(
            "visual asset must be landscape, got portrait {w}x{h}"
        ));
    }
    if w < MIN_VISUAL_WIDTH || h < MIN_VISUAL_HEIGHT {
        return Err(format!(
            "visual asset {w}x{h} below minimum {MIN_VISUAL_WIDTH}x{MIN_VISUAL_HEIGHT}"
        ));
    }
    let ratio = w as f64 / h as f64;
    if !(MIN_ASPECT_RATIO..=MAX_ASPECT_RATIO).contains(&ratio) {
        return Err(format!(
            "visual asset {w}x{h} aspect ratio {ratio:.2} outside 16:10-compatible range {MIN_ASPECT_RATIO:.2}..={MAX_ASPECT_RATIO:.2}"
        ));
    }

    // Generate compact 320x200 JPEG thumbnail (~10-25 KB) using Triangle resampling.
    let thumb_rgb = img
        .resize_to_fill(THUMB_WIDTH, THUMB_HEIGHT, FilterType::Triangle)
        .to_rgb8();
    let mut thumb_out = Vec::new();
    let mut thumb_enc = JpegEncoder::new_with_quality(&mut thumb_out, 80);
    thumb_enc
        .encode(
            thumb_rgb.as_raw(),
            thumb_rgb.width(),
            thumb_rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| format!("thumbnail jpeg encode: {e}"))?;

    match format {
        ImageFormat::WebP => Ok((w, h, bytes.to_vec(), "webp".into(), "webp".into(), thumb_out)),
        ImageFormat::Jpeg => Ok((w, h, bytes.to_vec(), "jpg".into(), "jpeg".into(), thumb_out)),
        _ => {
            let rgb = img.to_rgb8();
            let mut out = Vec::new();
            let mut enc = JpegEncoder::new_with_quality(&mut out, 82);
            enc.encode(
                rgb.as_raw(),
                rgb.width(),
                rgb.height(),
                image::ExtendedColorType::Rgb8,
            )
            .map_err(|e| format!("compact jpeg encode: {e}"))?;
            Ok((w, h, out, "jpg".into(), "jpeg".into(), thumb_out))
        }
    }
}

/// Validate visual dimensions and compact PNGs into JPEG (q82) while keeping WebP/JPEG compact.
pub fn validate_and_compact_visual(
    bytes: &[u8],
) -> Result<(u32, u32, Vec<u8>, String, String), String> {
    let (w, h, compact, ext, fmt, _) = validate_and_compact_visual_with_thumb(bytes)?;
    Ok((w, h, compact, ext, fmt))
}

/// Validate audio bytes supporting both compact `OggS` (Opus/Ogg) and `RIFF`/`WAVE` PCM16.
pub fn validate_audio_bytes(bytes: &[u8]) -> Result<AudioInfo, String> {
    if bytes.len() >= 4 && &bytes[0..4] == b"OggS" {
        return validate_ogg_opus_bytes(bytes);
    }
    let wav = validate_wav_bytes(bytes)?;
    Ok(AudioInfo {
        format: "wav".into(),
        extension: "wav".into(),
        sample_rate: wav.sample_rate,
        channels: wav.channels,
        duration_ms: wav.duration_ms,
    })
}

/// Validate compact Ogg/Opus container (`OggS` page capture pattern + `OpusHead` or audio payload).
pub fn validate_ogg_opus_bytes(bytes: &[u8]) -> Result<AudioInfo, String> {
    if bytes.len() < 32 || &bytes[0..4] != b"OggS" {
        return Err("invalid OggS header".into());
    }
    if bytes[4] != 0 {
        return Err(format!("unsupported Ogg version {}", bytes[4]));
    }
    let page_segments = bytes[26] as usize;
    let payload_start = 27 + page_segments;
    if page_segments == 0 || payload_start >= bytes.len() {
        return Err("truncated Ogg page segment table".into());
    }
    let payload = &bytes[payload_start..];
    if payload.len() >= 19 && &payload[0..8] == b"OpusHead" {
        let channels = payload[9].max(1) as u16;
        let sample_rate = u32::from_le_bytes(payload[12..16].try_into().unwrap());
        let rate = if sample_rate >= 8000 { sample_rate } else { 48_000 };
        // Conservative duration estimate from compressed byte size when granule isn't decoded.
        let est_ms = ((bytes.len() as u64 * 8) / 24).max(100);
        return Ok(AudioInfo {
            format: "opus".into(),
            extension: "ogg".into(),
            sample_rate: rate,
            channels,
            duration_ms: est_ms,
        });
    }
    Ok(AudioInfo {
        format: "ogg".into(),
        extension: "ogg".into(),
        sample_rate: 48_000,
        channels: 1,
        duration_ms: ((bytes.len() as u64 * 8) / 24).max(100),
    })
}

/// Validate RIFF/WAVE PCM header and non-empty frames.
pub fn validate_wav_bytes(bytes: &[u8]) -> Result<WavInfo, String> {
    if bytes.len() < 44 {
        return Err("WAV payload too short (<44 bytes)".into());
    }
    if &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("invalid WAV magic (expected RIFF/WAVE)".into());
    }
    let mut offset = 12usize;
    let mut sample_rate = 0u32;
    let mut channels = 0u16;
    let mut bits_per_sample = 0u16;
    let mut audio_format = 0u16;
    let mut data_bytes = 0usize;
    let mut found_fmt = false;
    let mut found_data = false;

    while offset + 8 <= bytes.len() {
        let chunk_id = &bytes[offset..offset + 4];
        let chunk_size =
            u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()) as usize;
        offset += 8;
        if offset + chunk_size > bytes.len() {
            return Err("truncated WAV chunk".into());
        }
        if chunk_id == b"fmt " {
            if chunk_size < 16 {
                return Err("invalid WAV fmt chunk".into());
            }
            audio_format = u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap());
            channels = u16::from_le_bytes(bytes[offset + 2..offset + 4].try_into().unwrap());
            sample_rate = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap());
            bits_per_sample =
                u16::from_le_bytes(bytes[offset + 14..offset + 16].try_into().unwrap());
            found_fmt = true;
        } else if chunk_id == b"data" {
            data_bytes = chunk_size;
            found_data = true;
        }
        offset += chunk_size + (chunk_size % 2);
    }

    if !found_fmt || !found_data {
        return Err("WAV missing fmt or data chunk".into());
    }
    if audio_format != 1 {
        return Err(format!(
            "WAV must be linear PCM (format=1), got {audio_format}"
        ));
    }
    if channels == 0 || sample_rate < 8000 || bits_per_sample != 16 {
        return Err(format!(
            "unsupported WAV PCM format: rate={sample_rate}, ch={channels}, bits={bits_per_sample}"
        ));
    }
    if data_bytes == 0 || data_bytes % (channels as usize * 2) != 0 {
        return Err("WAV contains no valid PCM16 frames".into());
    }
    let bytes_per_sec = sample_rate as u64 * channels as u64 * 2;
    let duration_ms = (data_bytes as u64 * 1000) / bytes_per_sec.max(1);
    if duration_ms == 0 {
        return Err("WAV duration must be > 0 ms".into());
    }
    Ok(WavInfo {
        sample_rate,
        channels,
        bits_per_sample,
        data_bytes,
        duration_ms,
    })
}

/// Verify staged Pack manifest, file presence, and SHA-256 checksums on disk.
pub fn verify_staged_pack(stage_dir: &Path) -> Result<PackManifest, String> {
    let raw = std::fs::read_to_string(stage_dir.join("manifest.json"))
        .map_err(|e| format!("read staged manifest: {e}"))?;
    let manifest: PackManifest =
        serde_json::from_str(&raw).map_err(|e| format!("parse staged manifest: {e}"))?;
    if manifest.schema_version != 1 || manifest.id.is_empty() || manifest.subject.is_empty() {
        return Err("invalid pack manifest schema".into());
    }
    let visual_path = resolve_safe_stage_path(stage_dir, &manifest.visual_file)
        .map_err(|e| format!("read staged visual: {e}"))?;
    let audio_path = resolve_safe_stage_path(stage_dir, &manifest.audio_file)
        .map_err(|e| format!("read staged audio: {e}"))?;
    let visual_bytes =
        std::fs::read(&visual_path).map_err(|e| format!("read staged visual: {e}"))?;
    let audio_bytes =
        std::fs::read(&audio_path).map_err(|e| format!("read staged audio: {e}"))?;
    if sha256_hex(&visual_bytes) != manifest.visual_sha256 {
        return Err("visual SHA-256 checksum mismatch".into());
    }
    if sha256_hex(&audio_bytes) != manifest.audio_sha256 {
        return Err("audio SHA-256 checksum mismatch".into());
    }
    if let Some(ref tf) = manifest.thumb_file {
        let thumb_path = resolve_safe_stage_path(stage_dir, tf)
            .map_err(|e| format!("read staged thumb: {e}"))?;
        let tb = std::fs::read(&thumb_path).map_err(|e| format!("read staged thumb: {e}"))?;
        if let Some(ref expected_sha) = manifest.thumb_sha256
            && sha256_hex(&tb) != *expected_sha
        {
            return Err("thumbnail SHA-256 checksum mismatch".into());
        }
        check_image_header_bounds(&tb, "staged thumbnail")?;
        let timg = image::load_from_memory(&tb)
            .map_err(|e| format!("invalid staged thumbnail: {e}"))?;
        if timg.width() != THUMB_WIDTH || timg.height() != THUMB_HEIGHT {
            return Err(format!(
                "thumbnail dimensions {}x{} do not match {THUMB_WIDTH}x{THUMB_HEIGHT}",
                timg.width(),
                timg.height()
            ));
        }
    }
    let (w, h) = validate_visual_bytes(&visual_bytes)?;
    if w != manifest.width || h != manifest.height {
        return Err("manifest dimensions do not match decoded visual".into());
    }
    let _ = validate_audio_bytes(&audio_bytes)?;
    Ok(manifest)
}

/// Encode a solid RGB PNG of arbitrary dimensions.
pub fn encode_solid_png(width: u32, height: u32, rgb: [u8; 3]) -> Result<Vec<u8>, String> {
    let img = RgbImage::from_pixel(width, height, Rgb(rgb));
    let mut buf = std::io::Cursor::new(Vec::new());
    img.write_to(&mut buf, ImageFormat::Png)
        .map_err(|e| format!("encode png: {e}"))?;
    Ok(buf.into_inner())
}

/// Encode a compact JPEG of arbitrary dimensions at `quality` (1..=100).
pub fn encode_solid_jpeg(
    width: u32,
    height: u32,
    rgb: [u8; 3],
    quality: u8,
) -> Result<Vec<u8>, String> {
    let img = RgbImage::from_pixel(width, height, Rgb(rgb));
    let mut out = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut out, quality);
    enc.encode(
        img.as_raw(),
        width,
        height,
        image::ExtendedColorType::Rgb8,
    )
    .map_err(|e| format!("encode jpeg: {e}"))?;
    Ok(out)
}

/// Construct a minimal valid Ogg/Opus (`OggS` + `OpusHead`) fixture for compact audio tests.
pub fn encode_minimal_ogg_opus_fixture(sample_rate: u32, channels: u8, payload_len: usize) -> Vec<u8> {
    let mut opus_head = Vec::with_capacity(19);
    opus_head.extend_from_slice(b"OpusHead");
    opus_head.push(1); // version
    opus_head.push(channels.max(1));
    opus_head.extend_from_slice(&312u16.to_le_bytes()); // pre-skip
    opus_head.extend_from_slice(&sample_rate.to_le_bytes());
    opus_head.extend_from_slice(&0i16.to_le_bytes()); // output gain
    opus_head.push(0); // mapping family

    let extra_len = payload_len.max(64).min(200);
    let mut out = Vec::with_capacity(28 + opus_head.len() + extra_len);
    out.extend_from_slice(b"OggS");
    out.push(0); // version
    out.push(2); // BOS
    out.extend_from_slice(&0u64.to_le_bytes()); // granule
    out.extend_from_slice(&1u32.to_le_bytes()); // serial
    out.extend_from_slice(&0u32.to_le_bytes()); // seq
    out.extend_from_slice(&0u32.to_le_bytes()); // crc placeholder
    out.push(2); // 2 segments
    out.push(opus_head.len() as u8);
    out.push(extra_len as u8);
    out.extend_from_slice(&opus_head);
    out.resize(out.len() + extra_len, 0x55);
    out
}

/// Encode signed 16-bit PCM samples as a standard RIFF/WAVE file.
pub fn encode_pcm16_wav(samples: &[i16], sample_rate: u32, channels: u16) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let byte_rate = sample_rate * channels as u32 * 2;
    let block_align = channels * 2;
    let riff_size = 36 + data_bytes;

    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

pub fn bundle_sha256(visual_sha: &str, audio_sha: &str) -> String {
    sha256_hex(format!("{visual_sha}:{audio_sha}").as_bytes())
}

fn copy_dir_files(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("create dir {}: {e}", dst.display()))?;
    for entry in std::fs::read_dir(src)
        .map_err(|e| format!("read dir {}: {e}", src.display()))?
        .flatten()
    {
        let p = entry.path();
        if p.is_file() {
            std::fs::copy(&p, dst.join(entry.file_name()))
                .map_err(|e| format!("copy {}: {e}", p.display()))?;
        }
    }
    Ok(())
}

fn dir_size_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                total += dir_size_bytes(&p);
            } else if let Ok(meta) = p.metadata() {
                total += meta.len();
            }
        }
    }
    total
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn title_case(s: &str) -> String {
    let trimmed = s.trim();
    let mut chars = trimmed.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    struct SlowVisualProvider(Duration);
    #[async_trait]
    impl VisualProvider for SlowVisualProvider {
        async fn fetch_visual(
            &self,
            _subject: &str,
            _qualifier: Option<&str>,
        ) -> Result<VisualAsset, String> {
            tokio::time::sleep(self.0).await;
            Ok(VisualAsset {
                bytes: encode_solid_png(1280, 800, [20, 20, 30])?,
                extension: "png".into(),
                generated: true,
                provenance: "slow-fixture".into(),
            })
        }
    }

    struct OggAudioProvider;
    #[async_trait]
    impl AudioProvider for OggAudioProvider {
        async fn fetch_audio(
            &self,
            _subject: &str,
            _qualifier: Option<&str>,
        ) -> Result<AudioAsset, String> {
            Ok(AudioAsset {
                bytes: encode_minimal_ogg_opus_fixture(48_000, 1, 128),
                generated: true,
                provenance: "fixture-ogg-opus".into(),
            })
        }
    }

    #[tokio::test]
    async fn rejects_portrait_and_small_assets_like_254x660_and_compacts_valid_png_to_jpeg() {
        let portrait = encode_solid_png(254, 660, [50, 50, 50]).unwrap();
        let err = validate_visual_bytes(&portrait).unwrap_err();
        assert!(err.contains("landscape"), "expected landscape error, got: {err}");

        let square = encode_solid_png(1280, 1280, [50, 50, 50]).unwrap();
        let err = validate_visual_bytes(&square).unwrap_err();
        assert!(err.contains("aspect ratio"), "expected aspect error, got: {err}");

        let tiny = encode_solid_png(640, 400, [50, 50, 50]).unwrap();
        let err = validate_visual_bytes(&tiny).unwrap_err();
        assert!(err.contains("below minimum"), "expected min-size error, got: {err}");

        let ok_png = encode_solid_png(1280, 800, [10, 12, 16]).unwrap();
        let (w, h, compact, ext, fmt) = validate_and_compact_visual(&ok_png).unwrap();
        assert_eq!((w, h), (1280, 800));
        assert_eq!(ext, "jpg");
        assert_eq!(fmt, "jpeg");
        assert!(!compact.is_empty());

        let ogg = encode_minimal_ogg_opus_fixture(48_000, 1, 128);
        let ainfo = validate_audio_bytes(&ogg).unwrap();
        assert_eq!(ainfo.format, "opus");
        assert_eq!(ainfo.extension, "ogg");
    }

    #[tokio::test]
    async fn deduplicates_pending_jobs_and_fences_ready_prompt() {
        let dir = tempdir().unwrap();
        let catalog = Arc::new(SoundsCatalog::with_default_packs());
        let pack_index = Arc::new(PackIndex::open_in_memory().unwrap());
        let sessions = Arc::new(SessionManager::default());
        let _t1 = sessions.begin_turn();
        let _p1 = sessions.begin_presentation();

        let pipeline = Arc::new(
            SoundsPipeline::new(
                dir.path(),
                None,
                PackBudget::default(),
                Arc::new(SlowVisualProvider(Duration::from_millis(80))),
                Arc::new(OggAudioProvider),
                catalog.clone(),
                pack_index.clone(),
                sessions.clone(),
                Arc::new(JobRegistry::new()),
            )
            .unwrap(),
        );

        let (j1, coalesced1) = pipeline
            .enqueue_create("duck", Some("in a cave"), false)
            .unwrap();
        let (j2, coalesced2) = pipeline
            .enqueue_create("Duck", Some("in a cave"), false)
            .unwrap();
        assert!(!coalesced1);
        assert!(coalesced2);
        assert_eq!(j1.job_id, j2.job_id);

        // Advance turn while job is in flight -> ready prompt MUST be fenced!
        let _t2 = sessions.begin_turn();
        let mut done = pipeline.job_status(&j1.job_id).unwrap();
        for _ in 0..300 {
            done = pipeline.job_status(&j1.job_id).unwrap();
            if !matches!(done.state, CreateJobState::Pending) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            matches!(done.state, CreateJobState::Installed),
            "state={:?} err={:?}",
            done.state,
            done.error
        );
        assert_eq!(
            done.ready_decision,
            Some(ReadyPromptDecision::BackgroundInstalledFenced)
        );
        assert!(catalog.find_pack("duck", Some("in a cave")).is_some());
        // Verify SQLite FTS5 indexed the newly created pack with compact formats.
        let hit = pack_index
            .search("in a cave", 5)
            .unwrap()
            .matches
            .into_iter()
            .find(|m| m.canonical_id == "duck-in-a-cave")
            .unwrap();
        assert_eq!(hit.visual_format, "jpeg");
        assert_eq!(hit.audio_format, "opus");
    }

    #[tokio::test]
    async fn lru_eviction_preserves_fts5_metadata_and_archive_rehydrates_cleanly() {
        let dir = tempdir().unwrap();
        let archive_dir = dir.path().join("archive");
        // Create an orphan staging directory to verify crash-recovery cleanup.
        std::fs::create_dir_all(dir.path().join("staging/orphan-crash")).unwrap();
        std::fs::write(dir.path().join("staging/orphan-crash/part"), b"junk").unwrap();

        let catalog = Arc::new(SoundsCatalog::with_default_packs());
        let pack_index = Arc::new(PackIndex::open(&dir.path().join("packs.db")).unwrap());
        let sessions = Arc::new(SessionManager::default());
        let _ = sessions.begin_turn();

        // Compact 1280x800 q82 JPEG (~28.5 KiB) + Ogg/Opus (~175 B) + manifest (~650 B) ≈ ~29.5 KiB per pack.
        // Budget: 100 KiB installed, 35 KiB pinned reserve -> allows 1 pinned + 2 unpinned before LRU eviction!
        let pipeline = Arc::new(
            SoundsPipeline::new(
                dir.path(),
                Some(archive_dir.clone()),
                PackBudget {
                    staging_cap_bytes: STAGING_CAP_BYTES,
                    installed_cap_bytes: 115_000,
                    pinned_reserve_bytes: 38_000,
                },
                Arc::new(FixtureVisualProvider::default()),
                Arc::new(OggAudioProvider),
                catalog.clone(),
                pack_index.clone(),
                sessions,
                Arc::new(JobRegistry::new()),
            )
            .unwrap(),
        );
        // Orphan staging dir must have been cleaned on startup.
        assert!(!dir.path().join("staging/orphan-crash").exists());

        // Install 1 pinned pack + 3 unpinned packs, forcing LRU eviction of `frog`.
        let p_pin = pipeline.create_and_wait("owl", None, true).await.unwrap();
        assert!(matches!(p_pin.state, CreateJobState::Installed), "{p_pin:?}");
        tokio::time::sleep(Duration::from_secs(1)).await;
        let p_u1 = pipeline.create_and_wait("frog", None, false).await.unwrap();
        assert!(matches!(p_u1.state, CreateJobState::Installed), "{p_u1:?}");
        tokio::time::sleep(Duration::from_secs(1)).await;
        let p_u2 = pipeline.create_and_wait("whale", None, false).await.unwrap();
        assert!(matches!(p_u2.state, CreateJobState::Installed), "{p_u2:?}");
        tokio::time::sleep(Duration::from_secs(1)).await;
        let p_u3 = pipeline.create_and_wait("wolf", None, false).await.unwrap();
        assert!(matches!(p_u3.state, CreateJobState::Installed), "{p_u3:?}");
        tokio::time::sleep(Duration::from_secs(1)).await;
        let p_u4 = pipeline.create_and_wait("alien", Some("underwater"), false).await.unwrap();
        assert!(matches!(p_u4.state, CreateJobState::Installed), "{p_u4:?}");

        let installed_ids: Vec<String> = pipeline
            .load_installed_manifests()
            .into_iter()
            .map(|(m, _)| m.id)
            .collect();
        assert!(
            installed_ids.contains(&"owl".to_string()),
            "pinned pack must never be evicted; installed={installed_ids:?}"
        );
        assert!(
            !installed_ids.contains(&"frog".to_string()),
            "oldest unpinned pack should be LRU-evicted; installed={installed_ids:?}"
        );

        // CRITICAL: SQLite FTS5 metadata row for evicted `frog` is STILL preserved with local_path = NULL!
        let frog_row = pack_index.get("frog").unwrap().unwrap();
        assert!(frog_row.local_path.is_none(), "evicted pack must have local_path = NULL");
        assert!(frog_row.archive_uri.is_some(), "archive_uri must stay intact");

        let fts_res = pack_index.search("צפרדע", 5).unwrap(); // Hebrew for frog!
        let frog_hit = fts_res
            .matches
            .iter()
            .find(|m| m.canonical_id == "frog")
            .expect("FTS5 must still find evicted pack via Hebrew alias");
        assert!(!frog_hit.local_cached);
        assert!(frog_hit.archived);

        // Re-hydrate `frog` atomically from archive without regenerating!
        let rehydrated = pipeline.rehydrate_from_archive("frog").await.unwrap();
        assert_eq!(rehydrated.id, "frog");
        let frog_after = pack_index.get("frog").unwrap().unwrap();
        assert!(frog_after.local_path.is_some(), "local_path restored after rehydration");
        assert!(catalog.get_pack("frog").is_some());
    }

    #[tokio::test]
    async fn unified_pack_dir_writes_pack_toml_emits_ready_event_and_appends_new_take() {
        let dir = tempdir().unwrap();
        let catalog = Arc::new(SoundsCatalog::empty());
        let pack_index = Arc::new(PackIndex::open(&dir.path().join("packs.db")).unwrap());
        let sessions = Arc::new(SessionManager::default());
        let pipeline = Arc::new(
            SoundsPipeline::new(
                dir.path().join("packs"),
                None,
                PackBudget::default(),
                Arc::new(FixtureVisualProvider::default()),
                Arc::new(FixtureAudioProvider::default()),
                catalog.clone(),
                pack_index.clone(),
                sessions,
                Arc::new(JobRegistry::new()),
            )
            .unwrap(),
        );

        let mut rx = pipeline.subscribe_ready();
        let mut titles = BTreeMap::new();
        titles.insert("en".into(), "Cat".into());
        titles.insert("he".into(), "חתול".into());
        titles.insert("ru".into(), "Кот".into());
        let rec = pipeline
            .create_and_wait_with_metadata(
                "cat",
                None,
                false,
                CreatePackMetadata {
                    titles,
                    aliases: BTreeMap::new(),
                    lang: Some("he".into()),
                    add_take: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(matches!(rec.state, CreateJobState::Installed), "{rec:?}");

        // Unified install directory is `<packs_dir>/<id>/` with `pack.toml` + real WAV + JPEG.
        let pack_dir = dir.path().join("packs/cat");
        assert!(pack_dir.join("pack.toml").is_file());
        assert!(pack_dir.join("visual.jpg").is_file());
        assert!(pack_dir.join("audio.wav").is_file());

        let evt = rx.try_recv().expect("PackReadyEvent broadcast");
        assert_eq!(evt.pack_id, "cat");
        assert_eq!(evt.title_for_lang("he"), "חתול");
        assert!(evt.announcement("en").contains("cat"));
        assert!(evt.announcement("he").contains("חתול"));
        assert!(pipeline.pop_ready_event().is_some());

        // Appending a new take preserves take 1 and adds take 2 + image 2.
        let rec2 = pipeline
            .create_and_wait_with_metadata(
                "cat",
                None,
                false,
                CreatePackMetadata {
                    lang: Some("en".into()),
                    add_take: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(matches!(rec2.state, CreateJobState::Installed), "{rec2:?}");
        let entry = catalog.get_pack("cat").unwrap();
        assert_eq!(entry.takes.len(), 2);
        assert_eq!(entry.images.len(), 2);
        assert_eq!(entry.title_for_lang("ru"), "Кот");
    }

    fn crc32_ieee(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    pub(crate) fn encode_png_header_only(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(45);
        out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        let mut ihdr = Vec::with_capacity(17);
        ihdr.extend_from_slice(b"IHDR");
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit RGB, no compression/filter/interlace
        out.extend_from_slice(&13u32.to_be_bytes());
        out.extend_from_slice(&ihdr);
        out.extend_from_slice(&crc32_ieee(&ihdr).to_be_bytes());
        let idat = [b'I', b'D', b'A', b'T', 0x78, 0x9C];
        out.extend_from_slice(&2u32.to_be_bytes());
        out.extend_from_slice(&idat);
        out.extend_from_slice(&crc32_ieee(&idat).to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(b"IEND");
        out.extend_from_slice(&crc32_ieee(b"IEND").to_be_bytes());
        out
    }

    #[test]
    fn verify_staged_pack_rejects_traversal_and_absolute_paths() {
        let dir = tempdir().unwrap();
        let stage = dir.path().join("stage");
        std::fs::create_dir_all(&stage).unwrap();
        let visual = encode_solid_jpeg(1280, 800, [10, 20, 30], 82).unwrap();
        let audio = encode_minimal_ogg_opus_fixture(48_000, 1, 64);
        std::fs::write(dir.path().join("escape.png"), &visual).unwrap();
        std::fs::write(stage.join("audio.ogg"), &audio).unwrap();
        std::fs::write(stage.join("visual.jpg"), &visual).unwrap();

        let base_manifest = |visual_file: &str, audio_file: &str| PackManifest {
            schema_version: 1,
            id: "test-pack".into(),
            subject: "test".into(),
            title: "Test".into(),
            qualifier: None,
            generated: true,
            pinned: false,
            visual_file: visual_file.into(),
            thumb_file: None,
            audio_file: audio_file.into(),
            visual_format: "jpeg".into(),
            audio_format: "opus".into(),
            visual_sha256: sha256_hex(&visual),
            thumb_sha256: None,
            thumb_bytes: 0,
            audio_sha256: sha256_hex(&audio),
            width: 1280,
            height: 800,
            sample_rate: 48_000,
            channels: 1,
            duration_ms: 100,
            provenance_visual: "test".into(),
            provenance_audio: "test".into(),
            total_bytes: 0,
            last_used_unix: 0,
        };

        std::fs::write(
            stage.join("manifest.json"),
            serde_json::to_vec(&base_manifest("../escape.png", "audio.ogg")).unwrap(),
        )
        .unwrap();
        let err = verify_staged_pack(&stage).unwrap_err();
        assert!(err.contains("escapes stage directory"), "got: {err}");

        std::fs::write(
            stage.join("manifest.json"),
            serde_json::to_vec(&base_manifest("visual.jpg", "/etc/hosts")).unwrap(),
        )
        .unwrap();
        let err = verify_staged_pack(&stage).unwrap_err();
        assert!(err.contains("escapes stage directory"), "got: {err}");
    }

    #[test]
    fn validate_visual_bytes_rejects_oversized_png_header_before_decode() {
        let bomb = encode_png_header_only(20_000, 20_000);
        let err = validate_visual_bytes(&bomb).unwrap_err();
        assert!(
            err.contains("exceed safe bounds"),
            "expected pre-decode dimension rejection, got: {err}"
        );
    }

    #[tokio::test]
    async fn hebrew_and_english_aliases_coalesce_and_ready_events_dedupe() {
        let dir = tempdir().unwrap();
        let catalog = Arc::new(SoundsCatalog::empty());
        let pack_index = Arc::new(PackIndex::open_in_memory().unwrap());
        let sessions = Arc::new(SessionManager::default());
        let jobs = Arc::new(JobRegistry::new());
        let pipeline = Arc::new(
            SoundsPipeline::new(
                dir.path().join("packs"),
                None,
                PackBudget::default(),
                Arc::new(FixtureVisualProvider::default()),
                Arc::new(FixtureAudioProvider::default()),
                catalog,
                pack_index,
                sessions,
                jobs,
            )
            .unwrap(),
        );

        let (j_he, coalesced1) = pipeline.enqueue_create("תרנגול", None, false).unwrap();
        let (j_en, coalesced2) = pipeline.enqueue_create("rooster", None, false).unwrap();
        assert!(!coalesced1);
        assert!(coalesced2, "Hebrew and English aliases must coalesce into one job");
        assert_eq!(j_he.job_id, j_en.job_id);
        assert_eq!(j_he.subject, "rooster");

        // Duplicate PackReadyEvent for the same canonical pack/subject emits only once.
        let evt = PackReadyEvent {
            pack_id: "rooster".into(),
            subject: "rooster".into(),
            title: "Rooster".into(),
            titles: BTreeMap::from([("en".into(), "Rooster".into())]),
            lang: "en".into(),
            is_new_take: false,
        };
        pipeline.queue_ready_event(evt.clone());
        pipeline.queue_ready_event(evt);
        assert!(pipeline.pop_ready_event().is_some());
        assert!(
            pipeline.pop_ready_event().is_none(),
            "duplicate PackReadyEvent must be deduped"
        );
    }
}

#[cfg(test)]
pub(crate) use tests::encode_png_header_only;
