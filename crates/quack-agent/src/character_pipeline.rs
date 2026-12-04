// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Pure-Rust bounded async `character.create` Pack pipeline + zero-restart hot-add.
//!
//! Mirrors `src/sounds_pipeline.rs`:
//! - Pluggable `CharacterKitProvider` trait (`FixtureCharacterKitProvider` for deterministic tests,
//!   `SkillCommandCharacterKitProvider` configured with `QUACK_CHARACTER_KIT_SKILL_DIR`).
//! - Request deduplication / coalescing for identical pending character IDs returning the same `job_id`.
//! - Strict validation in staging before atomic rename into `characters_dir/<id>/`:
//!   - `character.toml`: `format = 1`, matching `id`, non-empty `name`, valid `#rrggbb` `colors.background`,
//!     valid `crop` and `mouth` inside pose dimensions (`mouth` inside `crop`).
//!   - Required poses (`idle`, `listening`, `thinking`, `speaking`, `error`) all decodable PNGs with
//!     identical `(width, height)`, plus optional props (`dnd`, `music`, etc.) validated if present.
//!   - Generates compact `240x240` JPEG preview thumbnail (`thumb.jpg`, q80).
//! - Atomic staging -> `characters_dir/<id>/` swap preserving existing character Packs on any failure/cancel,
//!   plus startup crash-recovery staging cleanup.
//! - Immediate `CharacterCatalog::refresh()` (zero restart) + `turn_id`/`presentation_id`-fenced Ready prompt.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use serde::{Deserialize, Serialize};

use crate::character::{CharacterCatalog, RgbHex, parse_character_pack};
use crate::jobs::{JobRegistry, JobStatus};
use crate::session::SessionManager;
use crate::sounds_pipeline::{
    CreateJobState, ReadyPromptDecision, check_image_header_bounds, encode_solid_png,
};

pub const REQUIRED_CHARACTER_POSES: &[&str] = &[
    "idle",
    "listening",
    "thinking",
    "speaking",
    "error",
];

pub const CHARACTER_THUMB_SIZE: u32 = 240;

/// Request passed to a `CharacterKitProvider`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CharacterKitRequest {
    pub id: String,
    pub name: String,
    pub prompt: Option<String>,
    pub background: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence: Option<crate::character::CharacterPresence>,
}

/// Generated Character Pack payload returned by a `CharacterKitProvider`.
#[derive(Debug, Clone)]
pub struct GeneratedCharacterKit {
    pub character_toml: String,
    /// Map of pose stem (e.g. `"idle"`, `"listening"`, `"dnd"`, `"music"`) -> PNG bytes.
    pub poses: BTreeMap<String, Vec<u8>>,
}

/// Pluggable async Character Pack generator/fetcher.
#[async_trait]
pub trait CharacterKitProvider: Send + Sync {
    async fn generate_kit(
        &self,
        req: &CharacterKitRequest,
    ) -> Result<GeneratedCharacterKit, String>;
}

/// Deterministic local fixture provider for offline unit/integration tests.
pub struct FixtureCharacterKitProvider {
    pub pose_size: u32,
    pub include_props: bool,
    pub delay: Duration,
}

impl Default for FixtureCharacterKitProvider {
    fn default() -> Self {
        Self {
            pose_size: 256,
            include_props: true,
            delay: Duration::ZERO,
        }
    }
}

#[async_trait]
impl CharacterKitProvider for FixtureCharacterKitProvider {
    async fn generate_kit(
        &self,
        req: &CharacterKitRequest,
    ) -> Result<GeneratedCharacterKit, String> {
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        let s = self.pose_size.max(64);
        let bg_rgb = RgbHex::parse(&req.background).unwrap_or(RgbHex { r: 3, g: 5, b: 13 });
        let crop = [s / 8, 0, s - s / 8, s];
        let mouth = [s / 2 - s / 8, s / 4, s / 2 + s / 8, s / 4 + s / 8];
        let toml_text = format!(
            concat!(
                "# SPDX-License-Identifier: CC0-1.0\n",
                "format = 1\n",
                "id = \"{id}\"\n",
                "name = \"{name}\"\n",
                "license = \"CC0-1.0\"\n",
                "authors = [\"Project Quack\"]\n",
                "languages = [\"en\"]\n",
                "wake_word = \"Okay {name}\"\n",
                "crop = [{cx0}, {cy0}, {cx1}, {cy1}]\n",
                "mouth = [{mx0}, {my0}, {mx1}, {my1}]\n",
                "\n[colors]\n",
                "background = \"{bg}\"\n",
                "idle = \"#5a6e8c\"\n",
                "listening = \"#28c8e6\"\n",
                "thinking = \"#966ef0\"\n",
                "speaking = \"#f5aa3c\"\n",
                "error = \"#eb4646\"\n",
                "\n[phrases.en]\n",
                "idle = \"Say \\\"Okay {name}\\\"\"\n",
                "listening = \"I'm listening…\"\n",
                "thinking = \"Let me think…\"\n",
                "error = \"I didn't understand\"\n",
                "offline = \"I'm offline\"\n",
            ),
            id = req.id,
            name = req.name,
            bg = bg_rgb.to_hex(),
            cx0 = crop[0],
            cy0 = crop[1],
            cx1 = crop[2],
            cy1 = crop[3],
            mx0 = mouth[0],
            my0 = mouth[1],
            mx1 = mouth[2],
            my1 = mouth[3],
        );

        let png = encode_solid_png(s, s, [bg_rgb.r, bg_rgb.g, bg_rgb.b])?;
        let mut poses = BTreeMap::new();
        for stem in REQUIRED_CHARACTER_POSES {
            poses.insert((*stem).to_string(), png.clone());
        }
        if self.include_props {
            poses.insert("dnd".to_string(), png.clone());
            poses.insert("music".to_string(), png);
        }
        Ok(GeneratedCharacterKit {
            character_toml: toml_text,
            poses,
        })
    }
}

/// Skill-backed provider configured with `QUACK_CHARACTER_KIT_SKILL_DIR`.
/// for future real on-demand family character kit generation (bounded with timeout).
pub struct SkillCommandCharacterKitProvider {
    pub skill_dir: PathBuf,
    pub timeout: Duration,
}

impl Default for SkillCommandCharacterKitProvider {
    fn default() -> Self {
        Self {
            skill_dir: std::env::var_os("QUACK_CHARACTER_KIT_SKILL_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("skills/quack-character-kit")),
            timeout: Duration::from_secs(300),
        }
    }
}

#[async_trait]
impl CharacterKitProvider for SkillCommandCharacterKitProvider {
    async fn generate_kit(
        &self,
        req: &CharacterKitRequest,
    ) -> Result<GeneratedCharacterKit, String> {
        if req.id.is_empty()
            || !req
                .id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(format!("invalid character id '{}'", req.id));
        }
        let script = self.skill_dir.join("scripts").join("generate_kit.py");
        if !script.is_file() {
            return Err(format!(
                "quack-character-kit generator not available at {}",
                script.display()
            ));
        }
        let work_out = std::env::temp_dir().join(format!(
            "quack-char-skill-{}-{}",
            req.id,
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&work_out).map_err(|e| format!("create skill out dir: {e}"))?;
        let mut cmd = tokio::process::Command::new("python3");
        crate::security::apply_safe_tokio_subprocess_env(&mut cmd, &[]);
        cmd.arg(&script)
            .arg("--id")
            .arg(&req.id)
            .arg("--name")
            .arg(&req.name)
            .arg("--background")
            .arg(&req.background)
            .arg("--out")
            .arg(&work_out);
        if let Some(ref p) = req.prompt {
            cmd.arg("--prompt").arg(p);
        }
        let output = tokio::time::timeout(self.timeout, cmd.output())
            .await
            .map_err(|_| "quack-character-kit timed out".to_string())?
            .map_err(|e| format!("spawn quack-character-kit: {e}"))?;
        if !output.status.success() {
            let _ = std::fs::remove_dir_all(&work_out);
            return Err(format!(
                "quack-character-kit exited {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        let character_toml = std::fs::read_to_string(work_out.join("character.toml"))
            .map_err(|e| format!("read generated character.toml: {e}"))?;
        let mut poses = BTreeMap::new();
        if let Ok(entries) = std::fs::read_dir(work_out.join("poses")) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) == Some("png")
                    && let Some(stem) = p.file_stem().and_then(|s| s.to_str())
                    && let Ok(bytes) = std::fs::read(&p)
                {
                    poses.insert(stem.to_string(), bytes);
                }
            }
        }
        let _ = std::fs::remove_dir_all(&work_out);
        Ok(GeneratedCharacterKit {
            character_toml,
            poses,
        })
    }
}

/// Record tracking one async `character.create` job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CharacterCreateJobRecord {
    pub job_id: String,
    pub dedupe_key: String,
    pub character_id: String,
    pub name: String,
    pub background: String,
    pub origin_turn_id: u64,
    pub origin_presentation_id: u64,
    pub state: CreateJobState,
    pub ready_decision: Option<ReadyPromptDecision>,
    pub thumb_path: Option<String>,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
struct ValidatedCharacterToml {
    format: u32,
    id: String,
    name: String,
    crop: [u32; 4],
    mouth: [u32; 4],
    colors: BTreeMap<String, String>,
}

/// Async bounded `character.create` manager with staging validation and hot-add refresh.
pub struct CharacterPipeline {
    staging_root: PathBuf,
    provider: Arc<dyn CharacterKitProvider>,
    catalog: Arc<CharacterCatalog>,
    sessions: Arc<SessionManager>,
    job_registry: Arc<JobRegistry>,
    jobs: Arc<Mutex<HashMap<String, CharacterCreateJobRecord>>>,
    pending_by_key: Arc<Mutex<HashMap<String, String>>>,
    cancelled_jobs: Arc<Mutex<HashMap<String, bool>>>,
}

impl CharacterPipeline {
    pub fn new(
        staging_root: impl Into<PathBuf>,
        provider: Arc<dyn CharacterKitProvider>,
        catalog: Arc<CharacterCatalog>,
        sessions: Arc<SessionManager>,
        job_registry: Arc<JobRegistry>,
    ) -> Result<Self, String> {
        let staging_root = staging_root.into();
        std::fs::create_dir_all(&staging_root)
            .map_err(|e| format!("create character staging dir: {e}"))?;
        let pipeline = Self {
            staging_root,
            provider,
            catalog,
            sessions,
            job_registry,
            jobs: Arc::new(Mutex::new(HashMap::new())),
            pending_by_key: Arc::new(Mutex::new(HashMap::new())),
            cancelled_jobs: Arc::new(Mutex::new(HashMap::new())),
        };
        let _ = pipeline.recover_staging();
        Ok(pipeline)
    }

    pub fn recover_staging(&self) -> Result<usize, String> {
        let mut removed = 0usize;
        if let Ok(entries) = std::fs::read_dir(&self.staging_root) {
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
        Ok(removed)
    }

    /// Enqueue an async `character.create` job, coalescing identical pending `id` jobs.
    pub fn enqueue_create(
        self: &Arc<Self>,
        name: &str,
        id: Option<&str>,
        prompt: Option<&str>,
        background: Option<&str>,
        presence: Option<crate::character::CharacterPresence>,
    ) -> Result<(CharacterCreateJobRecord, bool), String> {
        let trimmed_name = name.trim();
        if trimmed_name.is_empty() {
            return Err("character name must not be empty".into());
        }
        let char_id = normalize_character_id(id.unwrap_or(trimmed_name));
        if char_id.is_empty() {
            return Err("character id must contain at least one ASCII letter or digit".into());
        }
        let bg = background
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("#03050d");
        let bg_hex = RgbHex::parse(bg)
            .ok_or_else(|| format!("invalid background color '{bg}' (expected #rrggbb)"))?
            .to_hex();

        let dedupe_key = char_id.clone();
        {
            let pending = self.pending_by_key.lock().unwrap();
            if let Some(existing_id) = pending.get(&dedupe_key)
                && let Some(rec) = self.jobs.lock().unwrap().get(existing_id).cloned()
            {
                return Ok((rec, true));
            }
        }

        let job_id = format!("char-job-{}", uuid::Uuid::new_v4());
        let origin_turn_id = self.sessions.current_turn_id();
        let origin_presentation_id = self.sessions.current_presentation_id();
        let record = CharacterCreateJobRecord {
            job_id: job_id.clone(),
            dedupe_key: dedupe_key.clone(),
            character_id: char_id.clone(),
            name: trimmed_name.to_string(),
            background: bg_hex.clone(),
            origin_turn_id,
            origin_presentation_id,
            state: CreateJobState::Pending,
            ready_decision: None,
            thumb_path: None,
            error: None,
            created_at: Utc::now(),
        };

        let _ = self.job_registry.register(
            &job_id,
            "character.create",
            format!("Creating \"{}\"", trimmed_name),
            "Queued…",
            0.05,
            origin_turn_id,
        );

        self.jobs
            .lock()
            .unwrap()
            .insert(job_id.clone(), record.clone());
        self.pending_by_key
            .lock()
            .unwrap()
            .insert(dedupe_key, job_id.clone());

        let this = Arc::clone(self);
        let req = CharacterKitRequest {
            id: char_id,
            name: trimmed_name.to_string(),
            prompt: prompt.map(str::trim).filter(|s| !s.is_empty()).map(String::from),
            background: bg_hex,
            presence,
        };
        let jid = job_id.clone();
        tokio::spawn(async move {
            this.run_job(&jid, req).await;
        });

        Ok((record, false))
    }

    pub async fn create_and_wait(
        self: &Arc<Self>,
        name: &str,
        id: Option<&str>,
        prompt: Option<&str>,
        background: Option<&str>,
        presence: Option<crate::character::CharacterPresence>,
    ) -> Result<CharacterCreateJobRecord, String> {
        let (rec, _) = self.enqueue_create(name, id, prompt, background, presence)?;
        for _ in 0..500 {
            if let Some(cur) = self.job_status(&rec.job_id)
                && !matches!(cur.state, CreateJobState::Pending)
            {
                return Ok(cur);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Err("character.create timed out".into())
    }

    pub fn job_status(&self, job_id: &str) -> Option<CharacterCreateJobRecord> {
        self.jobs.lock().unwrap().get(job_id).cloned()
    }

    pub fn cancel_job(&self, job_id: &str) {
        self.cancelled_jobs
            .lock()
            .unwrap()
            .insert(job_id.to_string(), true);
        let _ = self.job_registry.cancel(job_id);
    }

    fn is_cancelled(&self, job_id: &str) -> bool {
        self.cancelled_jobs
            .lock()
            .unwrap()
            .get(job_id)
            .copied()
            .unwrap_or(false)
            || self.job_registry.is_cancelled(job_id)
    }

    async fn run_job(&self, job_id: &str, req: CharacterKitRequest) {
        let stage_dir = self.staging_root.join(job_id);
        let result = self.execute_pipeline(job_id, &stage_dir, &req).await;
        if stage_dir.exists() {
            let _ = tokio::fs::remove_dir_all(&stage_dir).await;
        }
        let mut jobs = self.jobs.lock().unwrap();
        if let Some(rec) = jobs.get_mut(job_id) {
            self.pending_by_key.lock().unwrap().remove(&rec.dedupe_key);
            match result {
                Ok((thumb_path, decision)) => {
                    self.job_registry.mark_ready(job_id, &req.id);
                    rec.state = CreateJobState::Installed;
                    rec.thumb_path = Some(thumb_path);
                    rec.ready_decision = Some(decision);
                    rec.error = None;
                }
                Err(e) if e == "cancelled" => {
                    let _ = self.job_registry.cancel(job_id);
                    rec.state = CreateJobState::Cancelled;
                    rec.error = Some(e);
                }
                Err(e) => {
                    self.job_registry.mark_failed(job_id, &e);
                    rec.state = CreateJobState::Failed;
                    rec.error = Some(e);
                }
            }
        }
    }

    async fn execute_pipeline(
        &self,
        job_id: &str,
        stage_dir: &Path,
        req: &CharacterKitRequest,
    ) -> Result<(String, ReadyPromptDecision), String> {
        if self.is_cancelled(job_id) {
            return Err("cancelled".into());
        }
        self.job_registry
            .update_stage(job_id, JobStatus::Running, "Pose 4/8", 0.50);
        let kit = self.provider.generate_kit(req).await?;
        if self.is_cancelled(job_id) {
            return Err("cancelled".into());
        }

        // Write into a staging directory named `<id>` inside `stage_dir` so directory-name
        // validation (`id == dir_name`) runs identically to installed `characters_dir/<id>`.
        self.job_registry
            .update_stage(job_id, JobStatus::Running, "Validating…", 0.85);
        let staged_pack_dir = stage_dir.join(&req.id);
        let poses_dir = staged_pack_dir.join("poses");
        tokio::fs::create_dir_all(&poses_dir)
            .await
            .map_err(|e| format!("create staged poses dir: {e}"))?;
        let mut manifest: toml::Table = toml::from_str(&kit.character_toml)
            .map_err(|err| format!("invalid generated character.toml: {err}"))?;
        let presence = manifest.entry("presence".to_owned())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()))
            .as_table_mut().ok_or("generated presence metadata must be a table")?;
        let measured = match &req.presence {
            Some(measured) => measured.clone(),
            None => {
                let role = presence.get("role").and_then(toml::Value::as_str).unwrap_or("adult");
                let height_cm = presence.get("height_cm").map(|value| {
                    value.as_integer().and_then(|cm| u16::try_from(cm).ok())
                        .ok_or("generated height_cm must be integer centimeters")
                }).transpose()?;
                crate::character::CharacterPresence::new(role, height_cm)?
            }
        };
        presence.insert("role".into(), toml::Value::String(measured.role));
        presence.insert("height_cm".into(), toml::Value::Integer(i64::from(measured.height_cm)));
        tokio::fs::write(staged_pack_dir.join("character.toml"), manifest.to_string())
            .await
            .map_err(|e| format!("write staged character.toml: {e}"))?;
        for (stem, bytes) in &kit.poses {
            if stem.contains('/') || stem.contains('\\') || stem.contains("..") {
                return Err(format!("invalid pose name '{stem}'"));
            }
            tokio::fs::write(poses_dir.join(format!("{stem}.png")), bytes)
                .await
                .map_err(|e| format!("write staged pose {stem}: {e}"))?;
        }

        // Strict staging validation before touching `characters_dir`!
        let (pose_w, pose_h) = validate_staged_character_pack(&staged_pack_dir, &req.id)?;
        let _ = (pose_w, pose_h);

        // Generate compact 240x240 JPEG preview thumbnail from `poses/idle.png`.
        let idle_bytes = tokio::fs::read(poses_dir.join("idle.png"))
            .await
            .map_err(|e| format!("read staged idle.png: {e}"))?;
        check_image_header_bounds(&idle_bytes, "staged idle.png")?;
        let idle_img = image::load_from_memory(&idle_bytes)
            .map_err(|e| format!("decode staged idle.png: {e}"))?;
        let thumb_rgb = idle_img
            .resize_to_fill(
                CHARACTER_THUMB_SIZE,
                CHARACTER_THUMB_SIZE,
                FilterType::Triangle,
            )
            .to_rgb8();
        let mut thumb_bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut thumb_bytes, 80)
            .encode(
                thumb_rgb.as_raw(),
                thumb_rgb.width(),
                thumb_rgb.height(),
                image::ExtendedColorType::Rgb8,
            )
            .map_err(|e| format!("encode character thumb.jpg: {e}"))?;
        tokio::fs::write(staged_pack_dir.join("thumb.jpg"), &thumb_bytes)
            .await
            .map_err(|e| format!("write staged thumb.jpg: {e}"))?;

        if self.is_cancelled(job_id) {
            return Err("cancelled".into());
        }

        // Atomic swap into `characters_dir/<id>/`, preserving any existing kit on error.
        let chars_root = self.catalog.characters_dir();
        tokio::fs::create_dir_all(chars_root)
            .await
            .map_err(|e| format!("create characters_dir: {e}"))?;
        let dest = chars_root.join(&req.id);
        let backup = chars_root.join(format!(".{}.prev", req.id));
        if backup.exists() {
            let _ = tokio::fs::remove_dir_all(&backup).await;
        }
        let had_existing = dest.exists();
        if had_existing {
            tokio::fs::rename(&dest, &backup)
                .await
                .map_err(|e| format!("backup existing character kit: {e}"))?;
        }
        if let Err(e) = move_dir_atomic(&staged_pack_dir, &dest).await {
            if had_existing {
                let _ = tokio::fs::rename(&backup, &dest).await;
            }
            return Err(format!("atomic character install failed: {e}"));
        }
        if had_existing {
            let _ = tokio::fs::remove_dir_all(&backup).await;
        }

        // Hot-refresh CharacterCatalog immediately (zero restart!).
        self.catalog.refresh();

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

        Ok((dest.join("thumb.jpg").display().to_string(), decision))
    }
}

/// Move directory atomically via rename, falling back to recursive copy+rename across mounts.
async fn move_dir_atomic(src: &Path, dst: &Path) -> Result<(), String> {
    if tokio::fs::rename(src, dst).await.is_ok() {
        return Ok(());
    }
    let tmp_in_dest = dst.with_extension(format!("staging-{}", uuid::Uuid::new_v4()));
    copy_dir_recursive(src, &tmp_in_dest)?;
    tokio::fs::rename(&tmp_in_dest, dst)
        .await
        .map_err(|e| {
            let _ = std::fs::remove_dir_all(&tmp_in_dest);
            format!("rename into characters_dir: {e}")
        })?;
    let _ = tokio::fs::remove_dir_all(src);
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("create dir {}: {e}", dst.display()))?;
    for entry in std::fs::read_dir(src)
        .map_err(|e| format!("read dir {}: {e}", src.display()))?
        .flatten()
    {
        let p = entry.path();
        let target = dst.join(entry.file_name());
        if p.is_dir() {
            copy_dir_recursive(&p, &target)?;
        } else {
            std::fs::copy(&p, &target).map_err(|e| format!("copy {}: {e}", p.display()))?;
        }
    }
    Ok(())
}

/// Strictly validate a staged Character Pack directory against Home Companion's `format = 1` spec.
pub fn validate_staged_character_pack(dir: &Path, expected_id: &str) -> Result<(u32, u32), String> {
    // 1. Parse basic catalog metadata first.
    let parsed = parse_character_pack(dir)?;
    if parsed.id != expected_id {
        return Err(format!(
            "character id '{}' does not match expected '{expected_id}'",
            parsed.id
        ));
    }

    // 2. Parse crop, mouth, and required colors.
    let raw_str = std::fs::read_to_string(dir.join("character.toml"))
        .map_err(|e| format!("read staged character.toml: {e}"))?;
    let raw: ValidatedCharacterToml =
        toml::from_str(&raw_str).map_err(|e| format!("parse staged character.toml: {e}"))?;
    if raw.format != 1 {
        return Err(format!("unsupported format {}", raw.format));
    }
    if raw.id != expected_id || raw.name.trim().is_empty() {
        return Err("invalid character id or empty name".into());
    }
    let bg = raw
        .colors
        .get("background")
        .ok_or_else(|| "colors.background is required".to_string())?;
    if RgbHex::parse(bg).is_none() {
        return Err(format!("colors.background '{bg}' is not #rrggbb"));
    }

    // 3. Validate all required poses exist, decode cleanly as PNGs, and share identical dimensions.
    let poses_dir = dir.join("poses");
    let mut shared_size: Option<(u32, u32)> = None;
    for stem in REQUIRED_CHARACTER_POSES {
        let p = poses_dir.join(format!("{stem}.png"));
        if !p.is_file() {
            return Err(format!("missing required pose poses/{stem}.png"));
        }
        let bytes = std::fs::read(&p).map_err(|e| format!("read poses/{stem}.png: {e}"))?;
        check_image_header_bounds(&bytes, &format!("poses/{stem}.png"))?;
        let img = image::load_from_memory(&bytes)
            .map_err(|e| format!("invalid PNG poses/{stem}.png: {e}"))?;
        let wh = (img.width(), img.height());
        if wh.0 == 0 || wh.1 == 0 {
            return Err(format!("empty pose dimensions in poses/{stem}.png"));
        }
        match shared_size {
            Some(prev) if prev != wh => {
                return Err(format!(
                    "pose dimension mismatch: poses/{stem}.png is {}x{}, expected {}x{}",
                    wh.0, wh.1, prev.0, prev.1
                ));
            }
            None => shared_size = Some(wh),
            _ => {}
        }
    }

    // Validate optional poses (including `dnd.png`, `music.png`) decode cleanly if present.
    if let Ok(entries) = std::fs::read_dir(&poses_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("png") {
                let bytes = std::fs::read(&p).map_err(|e| format!("read {}: {e}", p.display()))?;
                check_image_header_bounds(&bytes, &p.display().to_string())?;
                let img = image::load_from_memory(&bytes)
                    .map_err(|e| format!("invalid PNG {}: {e}", p.display()))?;
                if img.width() == 0 || img.height() == 0 {
                    return Err(format!("empty PNG {}", p.display()));
                }
            }
        }
    }

    let (pw, ph) = shared_size.ok_or_else(|| "no poses found".to_string())?;
    let [cx0, cy0, cx1, cy1] = raw.crop;
    let [mx0, my0, mx1, my1] = raw.mouth;
    if cx0 >= cx1 || cy0 >= cy1 || cx1 > pw || cy1 > ph {
        return Err(format!("crop {:?} outside {}x{} pose bounds", raw.crop, pw, ph));
    }
    if mx0 >= mx1 || my0 >= my1 || mx0 < cx0 || mx1 > cx1 || my0 < cy0 || my1 > cy1 {
        return Err(format!("mouth {:?} outside crop {:?}", raw.mouth, raw.crop));
    }

    Ok((pw, ph))
}

/// Normalize a requested character ID to `[a-z0-9-]`.
pub fn normalize_character_id(s: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in s.trim().to_ascii_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            out.push(ch);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use tempfile::tempdir;

    struct MalformedProvider;
    #[async_trait]
    impl CharacterKitProvider for MalformedProvider {
        async fn generate_kit(
            &self,
            req: &CharacterKitRequest,
        ) -> Result<GeneratedCharacterKit, String> {
            let mut poses = BTreeMap::new();
            // Missing required poses (`listening`, `thinking`, `speaking`, `error`)!
            poses.insert("idle".into(), encode_solid_png(128, 128, [3, 5, 13])?);
            Ok(GeneratedCharacterKit {
                character_toml: format!(
                    "format = 1\nid = \"{}\"\nname = \"{}\"\ncrop = [0,0,128,128]\nmouth = [10,10,20,20]\n[colors]\nbackground = \"#03050d\"\n",
                    req.id, req.name
                ),
                poses,
            })
        }
    }

    #[tokio::test]
    async fn character_create_validates_coalesces_hot_adds_and_fences_ready_prompt() {
        let dir = tempdir().unwrap();
        let chars_dir = dir.path().join("characters");
        let staging_dir = dir.path().join("staging");
        // Seed an orphan staging dir to verify crash recovery.
        std::fs::create_dir_all(staging_dir.join("orphan-char-job")).unwrap();

        let catalog = Arc::new(CharacterCatalog::scan(&chars_dir));
        let sessions = Arc::new(SessionManager::default());
        let _t1 = sessions.begin_turn();
        let _p1 = sessions.begin_presentation();

        // 1. Malformed kit rejected in staging without creating anything in `characters_dir`.
        let bad_pipe = Arc::new(
            CharacterPipeline::new(
                &staging_dir,
                Arc::new(MalformedProvider),
                catalog.clone(),
                sessions.clone(),
                Arc::new(JobRegistry::new()),
            )
            .unwrap(),
        );
        assert!(!staging_dir.join("orphan-char-job").exists());
        let bad = bad_pipe
            .create_and_wait("Broken", Some("broken"), None, None, None)
            .await
            .unwrap();
        assert!(matches!(bad.state, CreateJobState::Failed));
        assert!(bad.error.as_deref().unwrap().contains("missing required pose"));
        assert!(!chars_dir.join("broken").exists());

        // 2. Valid fixture kit: coalesces duplicate pending requests, fences Ready on turn bump,
        //    installs atomically with `thumb.jpg` + `dnd.png`/`music.png`, and hot-adds into catalog!
        let good_pipe = Arc::new(
            CharacterPipeline::new(
                &staging_dir,
                Arc::new(FixtureCharacterKitProvider {
                    pose_size: 128,
                    include_props: true,
                    delay: Duration::from_millis(80),
                }),
                catalog.clone(),
                sessions.clone(),
                Arc::new(JobRegistry::new()),
            )
            .unwrap(),
        );
        let (j1, c1) = good_pipe
            .enqueue_create(
                "Noa", None, Some("friendly cartoon fox"), Some("#03050d"),
                Some(crate::character::CharacterPresence::new("pet", Some(110)).unwrap()),
            )
            .unwrap();
        let (j2, c2) = good_pipe
            .enqueue_create("Noa", Some("noa"), None, None, None)
            .unwrap();
        assert!(!c1);
        assert!(c2);
        assert_eq!(j1.job_id, j2.job_id);

        // Advance turn while job is pending -> Ready prompt MUST be fenced!
        let _t2 = sessions.begin_turn();
        let mut done = good_pipe.job_status(&j1.job_id).unwrap();
        for _ in 0..300 {
            done = good_pipe.job_status(&j1.job_id).unwrap();
            if !matches!(done.state, CreateJobState::Pending) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(matches!(done.state, CreateJobState::Installed), "{done:?}");
        assert_eq!(
            done.ready_decision,
            Some(ReadyPromptDecision::BackgroundInstalledFenced)
        );

        // Hot-added immediately into CharacterCatalog without restart!
        let items = catalog.list("alfred", false, &BTreeSet::new());
        let noa = items.iter().find(|i| i.id == "noa").expect("noa hot-added");
        assert!(noa.thumb_path.is_some());
        let pack = catalog.get("noa").unwrap();
        let manifest: toml::Table = std::fs::read_to_string(pack.dir.join("character.toml"))
            .unwrap().parse().unwrap();
        assert_eq!(manifest["presence"]["role"].as_str(), Some("pet"));
        assert_eq!(manifest["presence"]["height_cm"].as_integer(), Some(110));
    }

    #[tokio::test]
    async fn staged_character_pack_rejects_oversized_png_and_traversal_id() {
        let dir = tempdir().unwrap();
        let char_dir = dir.path().join("bombchar");
        let poses_dir = char_dir.join("poses");
        std::fs::create_dir_all(&poses_dir).unwrap();
        std::fs::write(
            char_dir.join("character.toml"),
            "format = 1\nid = \"bombchar\"\nname = \"Bomb\"\ncrop = [0,0,128,128]\nmouth = [10,10,20,20]\n[colors]\nbackground = \"#03050d\"\n",
        )
        .unwrap();
        let bomb_png = crate::sounds_pipeline::encode_png_header_only(20_000, 20_000);
        for stem in REQUIRED_CHARACTER_POSES {
            std::fs::write(poses_dir.join(format!("{stem}.png")), &bomb_png).unwrap();
        }
        let err = validate_staged_character_pack(&char_dir, "bombchar").unwrap_err();
        assert!(
            err.contains("exceed safe bounds"),
            "expected pre-decode dimension rejection, got: {err}"
        );

        let provider = SkillCommandCharacterKitProvider {
            skill_dir: dir.path().to_path_buf(),
            timeout: Duration::from_secs(5),
        };
        let bad_req = CharacterKitRequest {
            id: "../escape".into(),
            name: "Escape".into(),
            prompt: None,
            background: "#03050d".into(),
            presence: None,
        };
        let err = provider.generate_kit(&bad_req).await.unwrap_err();
        assert!(err.contains("invalid character id"), "got: {err}");
    }
}
