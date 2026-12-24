// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Interactive Canvas service, durable SQLite FTS5 `CanvasPackIndex`, deterministic game state,
//! monotonic `round_id` fencing, bounded 1-shot auto-heal, and canonical `canvas.*` tools.

use std::collections::VecDeque;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use adk_core::{AdkError, ErrorCategory, ErrorComponent, Tool, async_trait};
use adk_tool::FunctionTool;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use crate::security::sha256_hex;

use crate::backup::write_file_atomic_durable;
use crate::board::{BoardProgress, RowKind};
use crate::canvas_templates::{
    CanvasCommandSpec, ChoiceOption, ChoiceQuizPack, CreativeCanvasPayload, FastPackPayload,
    MAX_CANVAS_HTML_BYTES, MemoryGridPack, MemoryPair, QuizRound, StoryCameo, TemplateKind,
    build_default_story_pack, build_sounds_memory_pack, deal_sound_quiz, extra_choice_hint,
    is_safe_slug, normalize_canvas_lang, playable_game_pack, render_mint_error_card_html,
    render_template_html, sanitize_and_wrap_creative_html, sound_opening, sounds_quiz,
    validate_audio_cue, validate_fast_pack,
};
use crate::character::CharacterCatalog;
use crate::jobs::{JobRegistry, JobStatus};
use crate::pack_index::{PackIndex, PackLibraryQuery, PackSearchHit};
use crate::policy::{check_family_safe, sanitize_text};
use crate::state::{FocusMode, SettingsStore, TimerStore};

pub(crate) mod picture;
pub use picture::{Picture, PictureMode};
mod spoken;

/// Built-in Tier 0 offline game pack IDs.
pub const BUILTIN_GUESS_SOUND_ID: &str = "builtin-guess-sound";
pub const BUILTIN_SOUND_MEMORY_ID: &str = "builtin-sound-memory";
pub const BUILTIN_DUCK_STORY_ID: &str = "builtin-duck-story";

/// Maximum concurrent background Canvas generation/repair jobs.
pub const MAX_CONCURRENT_CANVAS_JOBS: usize = 2;

/// Default hard timeout for System-2 Canvas generation/repair passes.
pub const DEFAULT_CANVAS_JOB_TIMEOUT: Duration = Duration::from_secs(25);

const CANVAS_INDEX_SCHEMA: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = FULL;
CREATE TABLE IF NOT EXISTS canvas_packs (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    tier TEXT NOT NULL,
    template_kind TEXT NOT NULL DEFAULT '',
    lang TEXT NOT NULL DEFAULT 'en',
    tags TEXT NOT NULL DEFAULT '',
    pinned INTEGER NOT NULL DEFAULT 0,
    size_bytes INTEGER NOT NULL DEFAULT 0,
    sha256 TEXT NOT NULL DEFAULT '',
    local_path TEXT NOT NULL,
    last_played_at INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL DEFAULT 0
);
CREATE VIRTUAL TABLE IF NOT EXISTS canvas_packs_fts USING fts5(
    id,
    title,
    tags,
    lang,
    template_kind,
    content='canvas_packs',
    content_rowid='rowid',
    tokenize='unicode61 remove_diacritics 2'
);
CREATE TRIGGER IF NOT EXISTS canvas_packs_ai AFTER INSERT ON canvas_packs BEGIN
    INSERT INTO canvas_packs_fts(rowid, id, title, tags, lang, template_kind)
    VALUES (new.rowid, new.id, new.title, new.tags, new.lang, new.template_kind);
END;
CREATE TRIGGER IF NOT EXISTS canvas_packs_ad AFTER DELETE ON canvas_packs BEGIN
    INSERT INTO canvas_packs_fts(canvas_packs_fts, rowid, id, title, tags, lang, template_kind)
    VALUES ('delete', old.rowid, old.id, old.title, old.tags, old.lang, old.template_kind);
END;
CREATE TRIGGER IF NOT EXISTS canvas_packs_au AFTER UPDATE ON canvas_packs BEGIN
    INSERT INTO canvas_packs_fts(canvas_packs_fts, rowid, id, title, tags, lang, template_kind)
    VALUES ('delete', old.rowid, old.id, old.title, old.tags, old.lang, old.template_kind);
    INSERT INTO canvas_packs_fts(rowid, id, title, tags, lang, template_kind)
    VALUES (new.rowid, new.id, new.title, new.tags, new.lang, new.template_kind);
END;
";

/// Stored row in `canvas_packs.db`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanvasPackRecord {
    pub id: String,
    pub title: String,
    pub tier: String,
    pub template_kind: String,
    pub lang: String,
    pub tags: String,
    pub pinned: bool,
    pub size_bytes: u64,
    pub sha256: String,
    pub local_path: String,
    pub last_played_at: u64,
    pub created_at: u64,
}

/// FTS5 search response for saved Canvas Packs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanvasPackSearchResponse {
    pub query: String,
    pub query_us: u64,
    pub matches: Vec<CanvasPackRecord>,
}

/// Durable SQLite FTS5 index + path-contained file store for offline Canvas Packs.
pub struct CanvasPackIndex {
    db: Mutex<Connection>,
    packs_dir: PathBuf,
}

impl CanvasPackIndex {
    pub fn open(db_path: &Path, packs_dir: PathBuf) -> Result<Self, String> {
        if let Some(parent) = db_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create canvas db dir: {e}"))?;
        }
        ensure_packs_dir(&packs_dir)?;
        let conn = Connection::open(db_path).map_err(|e| format!("open canvas_packs.db: {e}"))?;
        Self::from_connection(conn, packs_dir)
    }

    pub fn open_in_memory(packs_dir: PathBuf) -> Result<Self, String> {
        ensure_packs_dir(&packs_dir)?;
        let conn = Connection::open_in_memory().map_err(|e| format!("open in-mem canvas db: {e}"))?;
        Self::from_connection(conn, packs_dir)
    }

    fn from_connection(conn: Connection, packs_dir: PathBuf) -> Result<Self, String> {
        conn.execute_batch(CANVAS_INDEX_SCHEMA)
            .map_err(|e| format!("init canvas_packs schema: {e}"))?;
        Ok(Self {
            db: Mutex::new(conn),
            packs_dir,
        })
    }

    pub fn packs_dir(&self) -> &Path {
        &self.packs_dir
    }

    /// Resolve a pack filename cleanly inside `self.packs_dir`, rejecting traversal or symlink escapes.
    pub fn resolve_contained_path(&self, filename: &str) -> Result<PathBuf, String> {
        let rel = Path::new(filename);
        if rel.is_absolute() {
            return Err("pack path must be relative".into());
        }
        let mut comp_count = 0usize;
        for comp in rel.components() {
            match comp {
                Component::Normal(_) => comp_count += 1,
                _ => return Err("pack path contains disallowed traversal component".into()),
            }
        }
        if comp_count != 1 {
            return Err("pack path must be a single filename inside canvas_packs_dir".into());
        }

        let canonical_root = fs::canonicalize(&self.packs_dir)
            .map_err(|e| format!("canonicalize canvas_packs_dir: {e}"))?;
        let candidate = canonical_root.join(rel);

        if let Ok(meta) = fs::symlink_metadata(&candidate) {
            if meta.file_type().is_symlink() {
                return Err("symlinked canvas pack file rejected".into());
            }
            let canonical_target = fs::canonicalize(&candidate)
                .map_err(|e| format!("canonicalize pack file: {e}"))?;
            if !canonical_target.starts_with(&canonical_root) {
                return Err("canvas pack escapes canonical root".into());
            }
        }
        Ok(candidate)
    }

    /// Atomically write HTML (and optional structured JSON sidecar) and upsert its FTS5 row.
    pub fn save_pack(
        &self,
        id: &str,
        title: &str,
        tier: &str,
        template_kind: Option<TemplateKind>,
        lang: &str,
        tags: &str,
        pinned: bool,
        html: &str,
        payload: Option<&FastPackPayload>,
    ) -> Result<CanvasPackRecord, String> {
        if !is_safe_slug(id, 64) {
            return Err(format!("invalid canvas pack id '{id}'"));
        }
        if html.is_empty() || html.len() > MAX_CANVAS_HTML_BYTES {
            return Err("canvas pack html is empty or exceeds 128 KiB cap".into());
        }
        let clean_title = sanitize_text(title, 120);
        if clean_title.trim().is_empty() {
            return Err("canvas pack title must not be empty".into());
        }
        if let Err(cat) = check_family_safe(&clean_title) {
            return Err(format!("quack.policy.family_unsafe: title blocked ({cat})"));
        }
        let clean_tags = sanitize_text(tags, 240);
        if !clean_tags.is_empty() {
            if let Err(cat) = check_family_safe(&clean_tags) {
                return Err(format!("quack.policy.family_unsafe: tags blocked ({cat})"));
            }
        }

        let rel_html = format!("{id}.html");
        let html_path = self.resolve_contained_path(&rel_html)?;
        write_file_atomic_durable(&html_path, html.as_bytes(), 0o600)
            .map_err(|e| format!("write canvas pack html: {e}"))?;

        if let Some(pack_payload) = payload {
            let rel_json = format!("{id}.json");
            let json_path = self.resolve_contained_path(&rel_json)?;
            let json_bytes = serde_json::to_vec_pretty(pack_payload)
                .map_err(|e| format!("serialize canvas pack payload: {e}"))?;
            write_file_atomic_durable(&json_path, &json_bytes, 0o600)
                .map_err(|e| format!("write canvas pack payload: {e}"))?;
        }

        let now = now_unix_secs();
        let sha256 = sha256_hex(html.as_bytes());
        let existing_created = self
            .get(id)?
            .map(|r| r.created_at)
            .filter(|&c| c > 0)
            .unwrap_or(now);

        let record = CanvasPackRecord {
            id: id.to_string(),
            title: clean_title,
            tier: tier.to_string(),
            template_kind: template_kind.map(|k| k.as_str().to_string()).unwrap_or_default(),
            lang: normalize_canvas_lang(lang).to_string(),
            tags: clean_tags,
            pinned,
            size_bytes: html.len() as u64,
            sha256,
            local_path: rel_html,
            last_played_at: now,
            created_at: existing_created,
        };

        let db = self.db.lock().unwrap();
        db.execute(
            "INSERT INTO canvas_packs (
                id, title, tier, template_kind, lang, tags, pinned, size_bytes,
                sha256, local_path, last_played_at, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(id) DO UPDATE SET
                title = excluded.title,
                tier = excluded.tier,
                template_kind = excluded.template_kind,
                lang = excluded.lang,
                tags = excluded.tags,
                pinned = excluded.pinned,
                size_bytes = excluded.size_bytes,
                sha256 = excluded.sha256,
                local_path = excluded.local_path,
                last_played_at = excluded.last_played_at",
            params![
                record.id,
                record.title,
                record.tier,
                record.template_kind,
                record.lang,
                record.tags,
                i64::from(record.pinned),
                record.size_bytes as i64,
                record.sha256,
                record.local_path,
                record.last_played_at as i64,
                record.created_at as i64,
            ],
        )
        .map_err(|e| format!("upsert canvas pack '{id}': {e}"))?;

        Ok(record)
    }

    pub fn get(&self, id: &str) -> Result<Option<CanvasPackRecord>, String> {
        let db = self.db.lock().unwrap();
        db.query_row(
            "SELECT id, title, tier, template_kind, lang, tags, pinned, size_bytes,
                    sha256, local_path, last_played_at, created_at
             FROM canvas_packs WHERE id = ?1",
            params![id],
            row_to_canvas_record,
        )
        .optional()
        .map_err(|e| format!("get canvas pack '{id}': {e}"))
    }

    pub fn load_pack_html(&self, id: &str) -> Result<(CanvasPackRecord, String), String> {
        let rec = self
            .get(id)?
            .ok_or_else(|| format!("canvas pack '{id}' not found"))?;
        let path = self.resolve_contained_path(&rec.local_path)?;
        let bytes = fs::read(&path).map_err(|e| format!("read canvas pack html '{id}': {e}"))?;
        if bytes.len() > MAX_CANVAS_HTML_BYTES {
            return Err("stored canvas pack exceeds 128 KiB cap".into());
        }
        let html = String::from_utf8(bytes).map_err(|_| "stored canvas pack is not UTF-8".to_string())?;
        Ok((rec, html))
    }

    pub fn load_pack_payload(&self, id: &str) -> Result<Option<FastPackPayload>, String> {
        if !is_safe_slug(id, 64) {
            return Err(format!("invalid canvas pack id '{id}'"));
        }
        let path = self.resolve_contained_path(&format!("{id}.json"))?;
        if !path.is_file() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path).map_err(|e| format!("read canvas pack payload: {e}"))?;
        // Only the disk reader accepts pre-board documents. The generator and bridge
        // never accept the retired format or run its cached scripts.
        let mut stored: Value =
            serde_json::from_str(&raw).map_err(|e| format!("parse canvas pack payload: {e}"))?;
        if stored["template_kind"] == "cooking_guide" {
            let rows: Vec<_> = stored["ingredients"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
                .map(|(i, label)| json!({"id":format!("row-{i}"),"label":label}))
                .collect();
            let steps: Vec<_> = stored["steps"]
                .as_array()
                .ok_or("saved guide has no steps")?
                .iter()
                .enumerate()
                .map(|(i, step)| {
                    json!({
                        "id":format!("step-{i}"),"heading":step["heading"],"body":step["body"],
                        "timer_secs":step["timer_secs"],"timer_label":step["timer_label"]
                    })
                })
                .collect();
            let section = match stored["lang"].as_str() {
                Some("he") => "מצרכים",
                Some("ru") => "Ингредиенты",
                _ => "Ingredients",
            };
            stored = json!({"template_kind":"board","title":stored["title"],
                "subtitle":stored["subtitle"].as_str().unwrap_or_default(),
                "lang":stored["lang"].as_str().unwrap_or("en"),"section":section,
                "rows":rows,"steps":steps});
        }
        let payload: FastPackPayload = serde_json::from_value(stored)
            .map_err(|e| format!("parse canvas pack payload: {e}"))?;
        validate_fast_pack(&payload)?;
        Ok(Some(payload))
    }

    pub fn set_pinned(&self, id: &str, pinned: bool) -> Result<CanvasPackRecord, String> {
        let changed = {
            let db = self.db.lock().unwrap();
            db.execute(
                "UPDATE canvas_packs SET pinned = ?2 WHERE id = ?1",
                params![id, i64::from(pinned)],
            )
            .map_err(|e| format!("set_pinned canvas pack '{id}': {e}"))?
        };
        if changed == 0 {
            return Err(format!("canvas pack '{id}' not found"));
        }
        self.get(id)?
            .ok_or_else(|| format!("canvas pack '{id}' missing after pin update"))
    }

    pub fn mark_played(&self, id: &str) -> Result<(), String> {
        let db = self.db.lock().unwrap();
        db.execute(
            "UPDATE canvas_packs SET last_played_at = ?2 WHERE id = ?1",
            params![id, now_unix_secs() as i64],
        )
        .map_err(|e| format!("mark_played canvas pack '{id}': {e}"))?;
        Ok(())
    }

    pub fn list(&self, limit: usize) -> Result<Vec<CanvasPackRecord>, String> {
        let limit = limit.clamp(1, 200) as i64;
        let db = self.db.lock().unwrap();
        let mut stmt = db
            .prepare(
                "SELECT id, title, tier, template_kind, lang, tags, pinned, size_bytes,
                        sha256, local_path, last_played_at, created_at
                 FROM canvas_packs
                 ORDER BY pinned DESC, last_played_at DESC, id ASC
                 LIMIT ?1",
            )
            .map_err(|e| format!("list canvas packs prepare: {e}"))?;
        stmt.query_map(params![limit], row_to_canvas_record)
            .map_err(|e| format!("list canvas packs query: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("list canvas packs collect: {e}"))
    }

    /// Fast (<2 ms) SQLite FTS5 keyword search across EN/HE/RU saved Canvas Packs.
    pub fn search(&self, query: &str, limit: usize) -> Result<CanvasPackSearchResponse, String> {
        let start = Instant::now();
        let trimmed = query.trim();
        if trimmed.is_empty() || trimmed == "*" {
            let matches = self.list(limit)?;
            return Ok(CanvasPackSearchResponse {
                query: query.to_string(),
                query_us: start.elapsed().as_micros() as u64,
                matches,
            });
        }

        let limit = limit.clamp(1, 50) as i64;
        let Some((and_q, or_q)) = build_canvas_fts_query(trimmed) else {
            let matches = self.list(limit as usize)?;
            return Ok(CanvasPackSearchResponse {
                query: query.to_string(),
                query_us: start.elapsed().as_micros() as u64,
                matches,
            });
        };

        let db = self.db.lock().unwrap();
        let sql = "SELECT p.id, p.title, p.tier, p.template_kind, p.lang, p.tags, p.pinned,
                          p.size_bytes, p.sha256, p.local_path, p.last_played_at, p.created_at
                   FROM canvas_packs_fts
                   JOIN canvas_packs p ON p.rowid = canvas_packs_fts.rowid
                   WHERE canvas_packs_fts MATCH ?1
                   ORDER BY bm25(canvas_packs_fts) - (CASE WHEN p.pinned = 1 THEN 0.4 ELSE 0.0 END)
                   LIMIT ?2";
        let mut stmt = db
            .prepare_cached(sql)
            .map_err(|e| format!("prepare canvas_packs_fts: {e}"))?;

        let mut matches = stmt
            .query_map(params![and_q, limit], row_to_canvas_record)
            .map_err(|e| format!("run canvas_packs_fts AND: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("read canvas_packs_fts AND: {e}"))?;

        if matches.is_empty() && or_q != and_q {
            matches = stmt
                .query_map(params![or_q, limit], row_to_canvas_record)
                .map_err(|e| format!("run canvas_packs_fts OR: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("read canvas_packs_fts OR: {e}"))?;
        }

        Ok(CanvasPackSearchResponse {
            query: query.to_string(),
            query_us: start.elapsed().as_micros() as u64,
            matches,
        })
    }

    pub fn delete(&self, id: &str) -> Result<bool, String> {
        let existing = self.get(id)?;
        let rows = {
            let db = self.db.lock().unwrap();
            db.execute("DELETE FROM canvas_packs WHERE id = ?1", params![id])
                .map_err(|e| format!("delete canvas pack '{id}': {e}"))?
        };
        if let Some(rec) = existing {
            if let Ok(p) = self.resolve_contained_path(&rec.local_path) {
                let _ = fs::remove_file(p);
            }
            if let Ok(jp) = self.resolve_contained_path(&format!("{id}.json")) {
                let _ = fs::remove_file(jp);
            }
        }
        Ok(rows > 0)
    }
}

fn ensure_packs_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("create canvas_packs_dir: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn row_to_canvas_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<CanvasPackRecord> {
    Ok(CanvasPackRecord {
        id: row.get(0)?,
        title: row.get(1)?,
        tier: row.get(2)?,
        template_kind: row.get(3)?,
        lang: row.get(4)?,
        tags: row.get(5)?,
        pinned: row.get::<_, i64>(6)? != 0,
        size_bytes: row.get::<_, i64>(7)?.max(0) as u64,
        sha256: row.get(8)?,
        local_path: row.get(9)?,
        last_played_at: row.get::<_, i64>(10)?.max(0) as u64,
        created_at: row.get::<_, i64>(11)?.max(0) as u64,
    })
}

fn build_canvas_fts_query(raw: &str) -> Option<(String, String)> {
    let tokens: Vec<String> = raw
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .take(8)
        .map(|t| format!("\"{}\"*", t.replace('"', "")))
        .collect();
    if tokens.is_empty() {
        return None;
    }
    Some((tokens.join(" AND "), tokens.join(" OR ")))
}

// ---- Narrow Decoupled Traits (Wired by Orchestrator to System2 & VoiceInbox) ----

#[derive(Debug, Clone)]
pub struct FastPackGenerationRequest {
    pub brief: String,
    pub template_kind: Option<TemplateKind>,
    pub lang: String,
    pub age_band: String,
    pub character_id: Option<String>,
    pub available_sounds: Vec<PackSearchHit>,
}

#[derive(Debug, Clone)]
pub struct CreativeCanvasRequest {
    pub brief: String,
    pub lang: String,
    pub character_id: Option<String>,
    pub current_html: Option<String>,
    pub update_current: bool,
}

#[derive(Debug, Clone)]
pub struct CreativeRepairRequest {
    pub brief: String,
    pub title: String,
    pub lang: String,
    pub broken_html: String,
    pub error_message: String,
}

/// Narrow async generator trait decoupling `CanvasService` from System-2 backends.
#[async_trait]
pub trait CanvasGenerator: Send + Sync {
    async fn generate_fast_pack(
        &self,
        req: FastPackGenerationRequest,
    ) -> Result<FastPackPayload, String>;

    async fn generate_creative_canvas(
        &self,
        req: CreativeCanvasRequest,
    ) -> Result<CreativeCanvasPayload, String>;

    async fn repair_creative_canvas(
        &self,
        req: CreativeRepairRequest,
    ) -> Result<CreativeCanvasPayload, String>;
}

/// Deterministic offline fixture generator used in unit tests and zero-cloud demo runs.
pub struct FixtureCanvasGenerator;

#[async_trait]
impl CanvasGenerator for FixtureCanvasGenerator {
    async fn generate_fast_pack(
        &self,
        req: FastPackGenerationRequest,
    ) -> Result<FastPackPayload, String> {
        let lang = normalize_canvas_lang(&req.lang);
        let kind = req.template_kind.unwrap_or_else(|| {
            let lower = req.brief.to_ascii_lowercase();
            if lower.contains("memory") || lower.contains("match") || lower.contains("זיכרון") {
                TemplateKind::MemoryGrid
            } else if lower.contains("story") || lower.contains("סיפור") || lower.contains("сказк") {
                TemplateKind::SpotlightStory
            } else {
                TemplateKind::ChoiceQuiz
            }
        });
        let clean_title = sanitize_text(&req.brief, 72);
        match kind {
            TemplateKind::ChoiceQuiz => Ok(FastPackPayload::ChoiceQuiz(ChoiceQuizPack {
                title: if clean_title.is_empty() {
                    "Fun Explorer Quiz".into()
                } else {
                    clean_title
                },
                subtitle: match lang {
                    "he" => "בחרו את התשובה הנכונה!".into(),
                    "ru" => "Выбери правильный ответ!".into(),
                    _ => "Tap the best answer!".into(),
                },
                lang: lang.to_string(),
                age_band: req.age_band,
                host_mode: "co_host".into(),
                character_id: req.character_id.or_else(|| Some("alfred".into())),
                rounds: vec![
                    QuizRound {
                        id: "r1".into(),
                        prompt: match lang {
                            "he" => "איזה כוכב לכת ידוע ככוכב האדום?".into(),
                            "ru" => "Какую планету называют Красной планетой?".into(),
                            _ => "Which planet is known as the Red Planet?".into(),
                        },
                        hint: match lang {
                            "he" => "השם שלו מתחיל במ׳!".into(),
                            "ru" => "Оно начинается на букву М!".into(),
                            _ => "It starts with the letter M!".into(),
                        },
                        audio_cue: None,
                        image_uri: None,
                        choices: vec![
                            ChoiceOption {
                                id: "mars".into(),
                                label: match lang {
                                    "he" => "מאדים".into(),
                                    "ru" => "Марс".into(),
                                    _ => "Mars".into(),
                                },
                                sublabel: String::new(),
                                emoji: "🔴".into(),
                                image_uri: None,
                                audio_cue: None,
                            },
                            ChoiceOption {
                                id: "saturn".into(),
                                label: match lang {
                                    "he" => "שבתאי".into(),
                                    "ru" => "Сатурн".into(),
                                    _ => "Saturn".into(),
                                },
                                sublabel: String::new(),
                                emoji: "🪐".into(),
                                image_uri: None,
                                audio_cue: None,
                            },
                            ChoiceOption {
                                id: "earth".into(),
                                label: match lang {
                                    "he" => "כדור הארץ".into(),
                                    "ru" => "Земля".into(),
                                    _ => "Earth".into(),
                                },
                                sublabel: String::new(),
                                emoji: "🌍".into(),
                                image_uri: None,
                                audio_cue: None,
                            },
                        ],
                        correct_choice_id: "mars".into(),
                    },
                    QuizRound {
                        id: "r2".into(),
                        prompt: match lang {
                            "he" => "מה מאיר את כדור הארץ ביום?".into(),
                            "ru" => "Что светит на небе днём?".into(),
                            _ => "What bright star lights our daytime sky?".into(),
                        },
                        hint: match lang {
                            "he" => "היא חמה וזהובה!".into(),
                            "ru" => "Оно тёплое и золотое!".into(),
                            _ => "It is warm and golden!".into(),
                        },
                        audio_cue: None,
                        image_uri: None,
                        choices: vec![
                            ChoiceOption {
                                id: "sun".into(),
                                label: match lang {
                                    "he" => "השמש".into(),
                                    "ru" => "Солнце".into(),
                                    _ => "The Sun".into(),
                                },
                                sublabel: String::new(),
                                emoji: "☀️".into(),
                                image_uri: None,
                                audio_cue: None,
                            },
                            ChoiceOption {
                                id: "moon".into(),
                                label: match lang {
                                    "he" => "הירח".into(),
                                    "ru" => "Луна".into(),
                                    _ => "The Moon".into(),
                                },
                                sublabel: String::new(),
                                emoji: "🌙".into(),
                                image_uri: None,
                                audio_cue: None,
                            },
                        ],
                        correct_choice_id: "sun".into(),
                    },
                ],
            })),
            TemplateKind::MemoryGrid => Ok(FastPackPayload::MemoryGrid(MemoryGridPack {
                title: if clean_title.is_empty() {
                    "Space Memory".into()
                } else {
                    clean_title
                },
                subtitle: "Find the matching pairs!".into(),
                lang: lang.to_string(),
                age_band: req.age_band,
                host_mode: "sfx_only".into(),
                character_id: req.character_id.or_else(|| Some("alfred".into())),
                pairs: vec![
                    MemoryPair {
                        id: "rocket".into(),
                        label: "Rocket".into(),
                        emoji: "🚀".into(),
                        image_uri: None,
                        audio_cue: None,
                    },
                    MemoryPair {
                        id: "planet".into(),
                        label: "Planet".into(),
                        emoji: "🪐".into(),
                        image_uri: None,
                        audio_cue: None,
                    },
                    MemoryPair {
                        id: "star".into(),
                        label: "Star".into(),
                        emoji: "⭐".into(),
                        image_uri: None,
                        audio_cue: None,
                    },
                ],
            })),
            TemplateKind::SpotlightStory => {
                let mut story = build_default_story_pack(lang);
                if let FastPackPayload::SpotlightStory(ref mut s) = story {
                    if !clean_title.is_empty() {
                        s.title = clean_title;
                    }
                    s.character_id = req.character_id.or_else(|| Some("alfred".into()));
                }
                Ok(story)
            }
            TemplateKind::Board => {
                serde_json::from_str(include_str!("../tests/fixtures/board.json"))
                    .map_err(|e| e.to_string())
            }
        }
    }

    async fn generate_creative_canvas(
        &self,
        req: CreativeCanvasRequest,
    ) -> Result<CreativeCanvasPayload, String> {
        let lang = normalize_canvas_lang(&req.lang);
        let title = sanitize_text(&req.brief, 80);
        let display_title = if title.is_empty() {
            "Interactive Explorer".to_string()
        } else {
            title
        };
        let html = format!(
            "<div class=\"q-app\">\
             <div class=\"q-topbar\"><div class=\"q-title-group\"><h1 class=\"q-title\">{t}</h1></div></div>\
             <div class=\"q-finish-card\">\
               <div style=\"font-size:72px\">✨</div>\
               <p class=\"q-finish-sub\" id=\"status\">Tap to explore!</p>\
               <button class=\"q-pill-btn primary\" onclick=\"window.quack.sfx('cheer');window.quack.emit('prompt',{{text:'Explored {t}'}})\">Explore</button>\
             </div>\
             <script>window.quack.onCommand(function(m){{var el=document.getElementById('status');if(el)el.textContent='Action: '+m.command;}});</script>\
             </div>",
            t = crate::canvas_templates::escape_html_text(&display_title)
        );
        Ok(CreativeCanvasPayload {
            title: display_title.clone(),
            narration_summary: format!("Opened interactive visual for {display_title}."),
            lang: lang.to_string(),
            commands: vec![
                CanvasCommandSpec {
                    name: "highlight".into(),
                    description: "Highlight the main visual element.".into(),
                    args: Some(json!({ "target": "string" })),
                },
                CanvasCommandSpec {
                    name: "restart".into(),
                    description: "Reset the interactive scene.".into(),
                    args: None,
                },
            ],
            html,
        })
    }

    async fn repair_creative_canvas(
        &self,
        req: CreativeRepairRequest,
    ) -> Result<CreativeCanvasPayload, String> {
        self.generate_creative_canvas(CreativeCanvasRequest {
            brief: if req.title.is_empty() {
                req.brief
            } else {
                req.title
            },
            lang: req.lang,
            character_id: None,
            current_html: None,
            update_current: false,
        })
        .await
    }
}

/// Narrow voice/audio callback sink decoupling `CanvasService` from `VoiceInbox` & `MixBus`.
pub trait CanvasVoiceSink: Send + Sync {
    fn on_canvas_state(&self, session_id: u64, round_id: u64, state: Value);
    fn on_canvas_prompt(&self, session_id: u64, round_id: u64, text: String, payload: Value);
    fn on_canvas_sfx(&self, cue: &str);
}

/// Default no-op sink for headless/offline mode before `VoiceInbox` is wired.
pub struct NoopCanvasVoiceSink;

impl CanvasVoiceSink for NoopCanvasVoiceSink {
    fn on_canvas_state(&self, _session_id: u64, _round_id: u64, _state: Value) {}
    fn on_canvas_prompt(&self, _session_id: u64, _round_id: u64, _text: String, _payload: Value) {}
    fn on_canvas_sfx(&self, _cue: &str) {}
}

/// Recording sink useful for unit tests and simulator verification.
#[derive(Default)]
pub struct RecordingCanvasVoiceSink {
    pub states: Mutex<Vec<(u64, u64, Value)>>,
    pub prompts: Mutex<Vec<(u64, u64, String, Value)>>,
    pub sfx: Mutex<Vec<String>>,
}

impl CanvasVoiceSink for RecordingCanvasVoiceSink {
    fn on_canvas_state(&self, session_id: u64, round_id: u64, state: Value) {
        self.states.lock().unwrap().push((session_id, round_id, state));
    }

    fn on_canvas_prompt(&self, session_id: u64, round_id: u64, text: String, payload: Value) {
        self.prompts
            .lock()
            .unwrap()
            .push((session_id, round_id, text, payload));
    }

    fn on_canvas_sfx(&self, cue: &str) {
        self.sfx.lock().unwrap().push(cue.to_string());
    }
}

// ---- Canvas Library DTO, Session Snapshot & Deterministic Game State ----

/// Library card projected into `QuackPlayLibrary` and returned by `canvas.list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanvasLibraryItem {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub tier: String,
    pub template_kind: String,
    pub lang: String,
    pub badge: String,
    pub pinned: bool,
    pub builtin: bool,
}

/// Live UI/session snapshot projected directly into `QuackCanvasStage` in Slint & WPE.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanvasSessionSnapshot {
    pub active: bool,
    #[serde(default)]
    pub stay_on: bool,
    #[serde(default)]
    pub parked: bool,
    #[serde(default)]
    pub render_state: String,
    #[serde(default)]
    pub progress: BoardProgress,
    #[serde(default)]
    pub step_timer: Option<(bool, u64)>,
    pub session_id: u64,
    pub round_id: u64,
    pub tier: String,
    pub title: String,
    pub subtitle: String,
    pub lang: String,
    pub rtl: bool,
    pub template_kind: Option<TemplateKind>,
    pub pack_id: Option<String>,
    pub pinned: bool,
    pub html: String,
    pub payload: Option<FastPackPayload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cameo: Option<StoryCameo>,
    #[serde(skip)]
    pub picture: Option<Picture>,
    #[serde(skip)]
    pub picture_failure: Option<crate::sounds_pipeline::SoundCreateFailure>,
    pub commands: Vec<CanvasCommandSpec>,
    pub score: u32,
    pub total_rounds: u32,
    pub round_index: u32,
    pub feedback: String,
    pub completed: bool,
    pub repair_attempted: bool,
    pub latest_ui_state: Value,
    pub pending_sfx: Vec<String>,
    pub memory_revealed: Vec<usize>,
    pub memory_matched: Vec<usize>,
    #[serde(default)]
    pub memory_has_audio: bool,
    pub hint_shown: bool,
}

impl Default for CanvasSessionSnapshot {
    fn default() -> Self {
        Self {
            active: false,
            stay_on: false,
            parked: false,
            render_state: "hidden".into(),
            progress: BoardProgress::default(),
            step_timer: None,
            session_id: 0,
            round_id: 0,
            tier: String::new(),
            title: String::new(),
            subtitle: String::new(),
            lang: "en".into(),
            rtl: false,
            template_kind: None,
            pack_id: None,
            pinned: false,
            html: String::new(),
            payload: None,
            cameo: None,
            picture: None,
            picture_failure: None,
            commands: Vec::new(),
            score: 0,
            total_rounds: 0,
            round_index: 0,
            feedback: String::new(),
            completed: false,
            repair_attempted: false,
            latest_ui_state: Value::Null,
            pending_sfx: Vec::new(),
            memory_revealed: Vec::new(),
            memory_matched: Vec::new(),
            memory_has_audio: false,
            hint_shown: false,
        }
    }
}

impl CanvasSessionSnapshot {
    pub(crate) fn finish_choices(&self) -> [&'static str; 2] {
        match self.lang.as_str() {
            "he" => ["עוד משחק", "סיום"],
            "ru" => ["Сыграть ещё", "Готово"],
            _ => ["Play again", "Done"],
        }
    }

    pub(crate) fn continue_label(&self) -> &'static str {
        match self.lang.as_str() {
            "he" => "המשך",
            "ru" => "Дальше",
            _ => "Continue",
        }
    }

    fn rendered_game(&self) -> bool {
        self.active
            && !self.parked
            && self.session_id != 0
            && self.round_id != 0
            && matches!(self.render_state.as_str(), "native" | "wpe_live")
            && self.payload.as_ref().is_some_and(|p| {
                !matches!(p, FastPackPayload::Board(_))
                    && self.template_kind == Some(p.template_kind())
            })
    }

    fn can_flip(&self, index: usize) -> bool {
        !self.memory_matched.contains(&index)
            && (self.memory_revealed.len() == 2 || !self.memory_revealed.contains(&index))
    }

    /// A quiz or story can replay its current cue. Memory can replay the
    /// last revealed card while it is still face up.
    pub fn can_replay(&self) -> bool {
        if self.completed {
            return false;
        }
        let index = self.round_index as usize;
        match &self.payload {
            Some(FastPackPayload::ChoiceQuiz(q)) => {
                q.rounds.get(index).is_some_and(|r| r.audio_cue.is_some())
            }
            Some(FastPackPayload::SpotlightStory(s)) => {
                s.scenes.get(index).is_some_and(|r| r.audio_cue.is_some())
            }
            Some(FastPackPayload::MemoryGrid(_)) => {
                !self.memory_revealed.is_empty() && self.memory_has_audio
            }
            _ => false,
        }
    }

    /// Resolve a complete final transcript on the presented game. The caller
    /// also checks that Canvas is the foreground surface, then submits the
    /// unchanged session and round IDs to `CanvasService::game_event`.
    pub fn resolve_spoken_choice(&self, utterance: &str) -> Option<(&'static str, Value)> {
        use spoken::{Action, Targets};
        if !self.rendered_game() {
            return None;
        }
        let response = crate::voice::spoken::key(utterance);
        let yes = matches!(response.as_str(), "yes" | "yes please" | "כן" | "да");
        if self.completed {
            if matches!(
                self.pack_id.as_deref(),
                Some(BUILTIN_GUESS_SOUND_ID | BUILTIN_SOUND_MEMORY_ID)
            ) {
                if yes {
                    return Some(("restart", json!({})));
                }
                if matches!(response.as_str(), "no" | "no thanks" | "לא" | "нет") {
                    return Some(("close", json!({})));
                }
            }
            let command =
                match spoken::resolve(utterance, Targets::Controls(&self.finish_choices()))? {
                    Action::Pick(0) => "restart",
                    Action::Pick(1) => "close",
                    _ => return None,
                };
            return Some((command, json!({})));
        }
        let current = self.round_index as usize;
        let action = match self.payload.as_ref()? {
            FastPackPayload::ChoiceQuiz(quiz) => {
                let round = quiz.rounds.get(current)?;
                let labels: Vec<_> = round.choices.iter().map(|c| c.label.as_str()).collect();
                match spoken::resolve(utterance, Targets::Labels(&labels))? {
                    Action::Pick(i) => ("select_answer", json!({"index":i})),
                    Action::Hint if !round.hint.trim().is_empty() => ("show_hint", json!({})),
                    Action::Replay if self.can_replay() => ("replay_sound", json!({})),
                    Action::Next => ("next_round", json!({})),
                    _ => return None,
                }
            }
            FastPackPayload::MemoryGrid(mem) => {
                if current >= mem.pairs.len() {
                    return None;
                }
                match spoken::resolve(utterance, Targets::Cards(mem.pairs.len() * 2))? {
                    Action::Pick(i) if self.can_flip(i) => ("flip_card", json!({"index":i})),
                    Action::Hint => ("hint_pair", json!({})),
                    Action::Replay if self.can_replay() => ("replay_sound", json!({})),
                    _ => return None,
                }
            }
            FastPackPayload::SpotlightStory(story) => {
                let scene = story.scenes.get(current)?;
                if yes
                    && self.pack_id.as_deref() == Some(BUILTIN_DUCK_STORY_ID)
                    && scene.choices.len() == 1
                    && matches!(scene.id.as_str(), "pond" | "meadow")
                {
                    return Some(("choose_branch", json!({ "index": 0 })));
                }
                let mut labels: Vec<_> = scene.choices.iter().map(|c| c.label.as_str()).collect();
                if labels.is_empty() {
                    labels.push(self.continue_label());
                }
                let targets = if scene.choices.is_empty() {
                    Targets::Controls(&labels)
                } else {
                    Targets::Labels(&labels)
                };
                match spoken::resolve(utterance, targets)? {
                    Action::Pick(0) | Action::Next if scene.choices.is_empty() => {
                        ("advance", json!({}))
                    }
                    Action::Pick(i) => ("choose_branch", json!({"index":i})),
                    Action::Replay if self.can_replay() => ("replay_sound", json!({})),
                    Action::Next if labels.len() == 1 => ("choose_branch", json!({"index":0})),
                    _ => return None,
                }
            }
            FastPackPayload::Board(_) => return None,
        };
        Some(action)
    }

    fn visible_game_choices(&self) -> Vec<Value> {
        if !self.rendered_game() {
            return vec![];
        }
        let idx = self.round_index as usize;
        let visible = |i: usize, label: &str| json!({"number":i+1, "label":crate::policy::redact_live_context_text(label, 80)});
        if self.completed {
            return self
                .finish_choices()
                .iter()
                .enumerate()
                .map(|(i, label)| visible(i, label))
                .collect();
        }
        match &self.payload {
            Some(FastPackPayload::SpotlightStory(story))
                if story.scenes.get(idx).is_some_and(|s| s.choices.is_empty()) =>
            {
                vec![visible(0, self.continue_label())]
            }
            Some(FastPackPayload::ChoiceQuiz(q)) => q
                .rounds
                .get(idx)
                .into_iter()
                .flat_map(|r| &r.choices)
                .enumerate()
                .map(|(i, c)| visible(i, &c.label))
                .collect(),
            Some(FastPackPayload::SpotlightStory(s)) => s
                .scenes
                .get(idx)
                .into_iter()
                .flat_map(|s| &s.choices)
                .enumerate()
                .map(|(i, c)| visible(i, &c.label))
                .collect(),
            Some(FastPackPayload::MemoryGrid(m)) => (0..m.pairs.len() * 2)
                .filter(|&i| self.can_flip(i))
                .map(|i| json!({"number":i+1}))
                .collect(),
            _ => vec![],
        }
    }

    fn visible_choice_labels(&self) -> Vec<String> {
        if !self.active || self.parked {
            return vec![];
        }
        if self.completed {
            return self
                .finish_choices()
                .iter()
                .map(|label| crate::policy::redact_live_context_text(label, 80))
                .collect();
        }
        let idx = self.round_index as usize;
        match &self.payload {
            Some(FastPackPayload::ChoiceQuiz(q)) => q
                .rounds
                .get(idx)
                .into_iter()
                .flat_map(|r| &r.choices)
                .map(|c| crate::policy::redact_live_context_text(&c.label, 80))
                .collect(),
            Some(FastPackPayload::SpotlightStory(s)) => s
                .scenes
                .get(idx)
                .into_iter()
                .flat_map(|sc| &sc.choices)
                .map(|c| crate::policy::redact_live_context_text(&c.label, 80))
                .collect(),
            _ => vec![],
        }
    }

    pub fn board_summary(&self) -> Option<Value> {
        let FastPackPayload::Board(doc) = self.payload.as_ref()? else {
            return None;
        };
        Some(doc.summary(self.round_index as usize, &self.progress))
    }

    /// Compact JSON summary (omitting raw multi-KB HTML) for voice & tool responses.
    /// Exposes safe co-host context (current round, total rounds, visible choice labels,
    /// and the revealed hint only after `hint_shown == true`) while NEVER leaking any
    /// secret answer ID or `sound:` audio cue.
    pub fn summary_json(&self) -> Value {
        if let Some(board) = self.board_summary() {
            return json!({"active":self.active,"session_id":self.session_id,"round_id":self.round_id,
                "template_kind":"board","title":self.title,"stay_on":self.stay_on,"render":self.render_state,
                "board":board});
        }
        let current_round = if self.total_rounds > 0 {
            (self.round_index + 1).min(self.total_rounds)
        } else {
            0
        };
        let revealed_hint = if self.hint_shown {
            let quiz_hint = match self.payload.as_ref() {
                Some(FastPackPayload::ChoiceQuiz(q)) => q
                    .rounds
                    .get(self.round_index as usize)
                    .map(|r| r.hint.trim())
                    .filter(|s| !s.is_empty()),
                _ => None,
            };
            quiz_hint
                .or_else(|| {
                    let fb = self.feedback.trim();
                    (!fb.is_empty()).then_some(fb)
                })
                .map(|text| crate::policy::redact_live_context_text(text, 240))
        } else {
            None
        };
        json!({
            "active": self.active,
            "session_id": self.session_id,
            "round_id": self.round_id,
            "tier": self.tier,
            "title": self.title,
            "subtitle": self.subtitle,
            "lang": self.lang,
            "rtl": self.rtl,
            "template_kind": self.template_kind,
            "pack_id": self.pack_id,
            "host_mode": self.payload.as_ref().map(|p| p.host_mode()),
            "cameo_character_id": self.cameo.as_ref().map(|cameo| &cameo.id),
            "pinned": self.pinned,
            "html_bytes": self.html.len(),
            "commands": self.commands,
            "choices": self.visible_game_choices(),
            "visible_choice_labels": self.visible_choice_labels(),
            "score": self.score,
            "total_rounds": self.total_rounds,
            "round_index": self.round_index,
            "current_round": current_round,
            "feedback": self.feedback,
            "completed": self.completed,
            "repair_attempted": self.repair_attempted,
            "hint_shown": self.hint_shown,
            "revealed_hint": revealed_hint,
            "memory_matched_count": self.memory_matched.len(),
        })
    }
}

#[derive(Debug, Clone)]
struct MemoryCardSlot {
    pair_id: String,
    label: String,
    audio_cue: Option<String>,
}

#[derive(Clone, Copy)]
enum PresentedSession {
    /// A tool without a game revision may still operate on a board or document.
    NonGame,
    Board(u64),
    Game(u64),
}

#[derive(Debug, Default)]
struct CanvasSessionInner {
    next_session_id: u64,
    last_activity: Option<Instant>,
    generating: Option<String>,
    snapshot: CanvasSessionSnapshot,
    memory_deck: Vec<MemoryCardSlot>,
    last_quiz_opening: Option<(String, usize)>,
    last_brief: String,
    narration_summary: String,
    /// Queued `(session_id, round_id, command, args)` bridge commands to dispatch to WPE WebKit.
    pending_bridge_commands: VecDeque<(u64, u64, String, Value)>,
}

/// A game action produces one frame and at most one sound. Mixing a correct
/// jingle over the next clue changes the question for the listener.
struct GameTurn {
    result: Value,
    cue: Option<String>,
    prompt: Option<String>,
}

impl CanvasSessionInner {
    fn play_game(
        &mut self,
        mut game: FastPackPayload,
        cmd: &str,
        args: &Value,
    ) -> Result<GameTurn, String> {
        let s = &mut self.snapshot;
        let idx = s.round_index as usize;
        let mut cue = None;
        let mut prompt = None;
        let result = match (&mut game, cmd) {
            (_, "restart") => {
                match &mut game {
                    FastPackPayload::ChoiceQuiz(q) => {
                        if s.pack_id.as_deref() == Some(BUILTIN_GUESS_SOUND_ID) {
                            deal_sound_quiz(q, self.last_quiz_opening.as_ref());
                            self.last_quiz_opening = sound_opening(q);
                        }
                        cue = q.rounds.first().and_then(|r| r.audio_cue.clone());
                        if q.host_mode == "co_host" {
                            prompt = Some(localized_quiz_start_prompt(q));
                        }
                    }
                    FastPackPayload::MemoryGrid(m) => {
                        self.memory_deck =
                            build_memory_deck(&m.pairs, s.session_id.wrapping_add(s.round_id));
                    }
                    FastPackPayload::SpotlightStory(story) => {
                        cue = story
                            .scenes
                            .first()
                            .and_then(|scene| scene.audio_cue.clone());
                    }
                    FastPackPayload::Board(_) => unreachable!(),
                }
                if s.pack_id.as_deref() == Some(BUILTIN_GUESS_SOUND_ID) {
                    s.html = render_template_html(&game)?;
                    s.payload = Some(game);
                }
                s.round_index = 0;
                s.score = 0;
                s.completed = false;
                s.feedback.clear();
                s.hint_shown = false;
                s.memory_matched.clear();
                s.memory_revealed.clear();
                s.memory_has_audio = false;
                cue.get_or_insert_with(|| "whoosh".into());
                json!({"status":"restarted"})
            }
            (_, "replay_sound") => {
                cue = match &game {
                    FastPackPayload::ChoiceQuiz(q) => {
                        q.rounds.get(idx).and_then(|r| r.audio_cue.clone())
                    }
                    FastPackPayload::SpotlightStory(story) => story
                        .scenes
                        .get(idx)
                        .and_then(|scene| scene.audio_cue.clone()),
                    FastPackPayload::MemoryGrid(_) => s
                        .memory_revealed
                        .last()
                        .and_then(|&i| self.memory_deck.get(i))
                        .and_then(|card| card.audio_cue.clone()),
                    FastPackPayload::Board(_) => None,
                };
                if cue.is_none() {
                    return Err("no sound to replay".into());
                }
                // The canonical sound ID often *is* the answer. Keep it out of the tool receipt.
                json!({"status":"replayed"})
            }
            (FastPackPayload::ChoiceQuiz(q), "show_hint") => {
                let round = q.rounds.get(idx).ok_or("quiz round missing")?;
                let hint = round.hint.trim();
                if hint.is_empty() {
                    return Err("no hint for this round".into());
                }
                if !s.hint_shown {
                    s.hint_shown = true;
                    s.feedback = hint.to_owned();
                } else {
                    let correct_label = round
                        .choices
                        .iter()
                        .find(|c| c.id == round.correct_choice_id)
                        .map(|c| c.label.as_str())
                        .unwrap_or("");
                    s.feedback = extra_choice_hint(correct_label, &q.lang);
                }
                if q.host_mode != "sfx_only" {
                    prompt = Some(s.feedback.clone());
                }
                json!({"status":"hint_shown"})
            }
            (
                FastPackPayload::ChoiceQuiz(q),
                "select_answer" | "next_round" | "next" | "advance",
            ) => {
                let round = q.rounds.get(idx).ok_or("quiz round missing")?;
                let chosen = if cmd == "select_answer" {
                    let i = choice_index(
                        round
                            .choices
                            .iter()
                            .map(|c| (c.id.as_str(), c.label.as_str())),
                        args,
                    )?;
                    Some(&round.choices[i])
                } else {
                    None
                };
                let correct = chosen.is_some_and(|c| c.id == round.correct_choice_id);
                if let Some(wrong) = chosen.filter(|_| !correct) {
                    s.feedback = localized_retry_feedback(&q.lang);
                    cue = Some("wrong".into());
                    if q.host_mode != "sfx_only" {
                        prompt = Some(localized_quiz_wrong_prompt(&q.lang, &wrong.label));
                    }
                    json!({"status":"try_again","choice_id":wrong.id,"correct":false})
                } else {
                    s.score += u32::from(correct);
                    s.hint_shown = false;
                    if let Some(next) = q.rounds.get(idx + 1) {
                        s.round_index += 1;
                        s.feedback = if correct {
                            localized_correct_feedback(&q.lang)
                        } else {
                            String::new()
                        };
                        cue = next
                            .audio_cue
                            .clone()
                            .or_else(|| correct.then(|| "correct".into()));
                        if correct
                            && q.host_mode != "sfx_only"
                            && let Some(answer) = chosen
                        {
                            prompt =
                                Some(localized_quiz_mid_correct_prompt(&q.lang, &answer.label));
                        }
                    } else {
                        s.completed = true;
                        s.feedback = localized_done_feedback(&q.lang);
                        if correct {
                            cue = Some("win".into());
                        }
                        if q.host_mode != "sfx_only" {
                            prompt = Some(localized_quiz_complete_prompt(
                                &q.lang,
                                chosen.filter(|_| correct).map(|a| a.label.as_str()),
                                &s.feedback,
                                s.score,
                                s.total_rounds,
                            ));
                        }
                    }
                    if let Some(answer) = chosen {
                        json!({"status":"correct","choice_id":answer.id,"correct":true,"score":s.score,"completed":s.completed})
                    } else {
                        json!({"status":"advanced"})
                    }
                }
            }
            (FastPackPayload::MemoryGrid(m), "flip_card") => {
                let index = card_index(args)
                    .filter(|i| *i < self.memory_deck.len())
                    .ok_or("expected a zero-based card index")?;
                if !s.can_flip(index) {
                    return Ok(GameTurn {
                        result: json!({"status":"already_open","index":index}),
                        cue: None,
                        prompt: None,
                    });
                }
                // A failed pair remains visible until the next valid flip. Either
                // card can be picked again, including the first card of that pair.
                if s.memory_revealed.len() == 2 {
                    s.memory_revealed.clear();
                }
                s.hint_shown = false;
                s.feedback.clear();
                s.memory_revealed.push(index);
                cue = self.memory_deck[index].audio_cue.clone();
                s.memory_has_audio = cue.is_some();
                let status = if let [a, b] = s.memory_revealed[..] {
                    if self.memory_deck[a].pair_id == self.memory_deck[b].pair_id {
                        s.memory_matched.extend([a, b]);
                        s.memory_revealed.clear();
                        s.memory_has_audio = false;
                        s.score += 1;
                        s.round_index = s.score;
                        if s.memory_matched.len() == self.memory_deck.len() {
                            s.completed = true;
                            s.feedback = localized_done_feedback(&m.lang);
                            if m.host_mode != "sfx_only" {
                                prompt = Some(s.feedback.clone());
                            }
                            cue.get_or_insert_with(|| "win".into());
                            "completed"
                        } else {
                            s.feedback = localized_correct_feedback(&m.lang);
                            if m.host_mode != "sfx_only" {
                                prompt = Some(s.feedback.clone());
                            }
                            cue.get_or_insert_with(|| "correct".into());
                            "matched"
                        }
                    } else {
                        s.feedback = localized_retry_feedback(&m.lang);
                        cue.get_or_insert_with(|| "wrong".into());
                        "mismatch"
                    }
                } else {
                    cue.get_or_insert_with(|| "flip".into());
                    "flipped"
                };
                json!({"status":status,"index":index,"matched_pairs":s.score})
            }
            (FastPackPayload::MemoryGrid(m), "hint_pair") => {
                // A hint can point to an exposed or untried position, never
                // disclose the location of its hidden twin.
                let n = 1 + s
                    .memory_revealed
                    .first()
                    .copied()
                    .or_else(|| (0..self.memory_deck.len()).find(|i| !s.memory_matched.contains(i)))
                    .ok_or("no pairs left")?;
                s.feedback = match m.lang.as_str() {
                    "he" => format!("זכרו מה יש בקלף {n} וחפשו קלף זהה."),
                    "ru" => format!("Запомни карточку {n} и найди ей пару."),
                    _ => format!("Remember card {n} and look for its twin."),
                };
                s.hint_shown = true;
                json!({"status":"hint_pair"})
            }
            (FastPackPayload::SpotlightStory(story), "choose_branch" | "advance") => {
                let scene = story.scenes.get(idx).ok_or("story scene missing")?;
                let branch = if cmd == "choose_branch" {
                    let i = choice_index(
                        scene
                            .choices
                            .iter()
                            .map(|c| (c.id.as_str(), c.label.as_str())),
                        args,
                    )?;
                    Some(&scene.choices[i])
                } else {
                    match scene.choices.as_slice() {
                        [] => None,
                        [only] => Some(only),
                        _ => return Err("choose a story branch".into()),
                    }
                };
                let next = if let Some(id) = branch.and_then(|c| c.next_scene_id.as_deref()) {
                    Some(
                        story
                            .scenes
                            .iter()
                            .position(|scene| &scene.id == id)
                            .ok_or("unknown story branch")?,
                    )
                } else {
                    (idx + 1 < story.scenes.len()).then_some(idx + 1)
                };
                if branch.is_some() {
                    s.score += 1;
                }
                let scene_id = if let Some(i) = next {
                    let next = &story.scenes[i];
                    s.round_index = i as u32;
                    s.feedback.clear();
                    cue = Some(next.audio_cue.clone().unwrap_or_else(|| "whoosh".into()));
                    if story.host_mode != "sfx_only"
                        && !(s.pack_id.as_deref() == Some(BUILTIN_DUCK_STORY_ID)
                            && s.cameo.is_none())
                    {
                        prompt = Some(format!("{} {}", next.heading, next.body));
                    }
                    &next.id
                } else {
                    s.completed = true;
                    s.feedback = localized_done_feedback(&story.lang);
                    cue = Some("win".into());
                    &scene.id
                };
                if let Some(c) = branch {
                    json!({"status":"branched","choice_id":c.id,"scene_id":scene_id})
                } else {
                    json!({"status":"advanced","scene_id":scene_id})
                }
            }
            _ => {
                return Err(format!(
                    "unsupported {} command '{cmd}'",
                    game.template_kind().as_str()
                ));
            }
        };
        Ok(GameTurn {
            result,
            cue,
            prompt,
        })
    }
}

/// Request options for `CanvasService::show` / `canvas.show`.
#[derive(Debug, Clone, Default)]
pub struct CanvasShowRequest {
    pub pack_id: Option<String>,
    pub brief: Option<String>,
    pub template_kind: Option<TemplateKind>,
    pub lang: Option<String>,
    pub age_band: Option<String>,
    pub character_id: Option<String>,
    pub cameo_character_id: Option<String>,
    pub creative: bool,
    pub update_current: bool,
    pub force_new: bool,
    pub wait: bool,
}

/// Core interactive Canvas + Two-Speed Mini-Games service.
pub struct CanvasService {
    pack_index: Arc<CanvasPackIndex>,
    sounds_index: Arc<PackIndex>,
    jobs: Arc<JobRegistry>,
    focus_mode: Mutex<FocusMode>,
    focus_reader: RwLock<Option<Arc<dyn Fn() -> FocusMode + Send + Sync>>>,
    story_cast: RwLock<Option<(Arc<CharacterCatalog>, Arc<SettingsStore>)>>,
    generator: RwLock<Arc<dyn CanvasGenerator>>,
    picture_source: RwLock<Option<Arc<dyn picture::PictureSource>>>,
    voice_sink: RwLock<Arc<dyn CanvasVoiceSink>>,
    generation_timeout: Duration,
    timers: Arc<TimerStore>,
    inner: Mutex<CanvasSessionInner>,
}

impl CanvasService {
    pub fn new(
        pack_index: Arc<CanvasPackIndex>,
        sounds_index: Arc<PackIndex>,
        jobs: Arc<JobRegistry>,
    ) -> Self {
        Self {
            pack_index,
            sounds_index,
            jobs,
            focus_mode: Mutex::new(FocusMode::Off),
            focus_reader: RwLock::new(None),
            story_cast: RwLock::new(None),
            generator: RwLock::new(Arc::new(FixtureCanvasGenerator)),
            picture_source: RwLock::new(None),
            voice_sink: RwLock::new(Arc::new(NoopCanvasVoiceSink)),
            generation_timeout: DEFAULT_CANVAS_JOB_TIMEOUT,
            timers: Arc::new(TimerStore::default()),
            inner: Mutex::new(CanvasSessionInner::default()),
        }
    }

    pub fn with_timers(mut self, timers: Arc<TimerStore>) -> Self {
        self.timers = timers;
        self
    }

    pub fn is_active(&self) -> bool {
        self.inner.lock().unwrap().snapshot.active
    }

    pub(crate) fn telemetry(&self) -> Option<crate::trace::CanvasTelemetry> {
        let inner = self.inner.lock().unwrap();
        let s = &inner.snapshot;
        (s.active || s.parked).then(|| crate::trace::CanvasTelemetry {
            picture: matches!(s.tier.as_str(), "drawing" | "picture")
                || s.picture_failure.is_some(),
            picture_failure: s.picture_failure,
            game: s.rendered_game(),
            board: s.template_kind == Some(TemplateKind::Board),
            render: s.render_state.clone(),
            stay_on: s.stay_on,
            parked: s.parked,
            checked: s.progress.checked.len(),
            step: (s.total_rounds > 0).then_some(s.round_index + 1),
        })
    }

    pub fn board_revision(&self) -> Option<(u64, u64)> {
        let inner = self.inner.lock().unwrap();
        let s = &inner.snapshot;
        (s.active && s.template_kind == Some(TemplateKind::Board))
            .then_some((s.session_id, s.round_id))
    }

    pub fn game_revision(&self) -> Option<(u64, u64)> {
        let inner = self.inner.lock().unwrap();
        let s = &inner.snapshot;
        s.rendered_game().then_some((s.session_id, s.round_id))
    }

    pub fn presentation_key(&self) -> (u64, u64, bool, String) {
        let state = self.inner.lock().unwrap();
        let snap = &state.snapshot;
        (
            snap.session_id,
            snap.round_id,
            snap.parked,
            snap.render_state.clone(),
        )
    }

    pub fn keeps_display_awake(&self) -> bool {
        let state = self.inner.lock().unwrap();
        state.snapshot.active && state.snapshot.stay_on
    }

    pub fn note_activity(&self) {
        self.note_activity_at(Instant::now());
    }

    pub fn note_activity_at(&self, now: Instant) {
        self.inner.lock().unwrap().last_activity = Some(now);
    }

    pub fn set_render_state(&self, session_id: u64, round_id: u64, render: &'static str) {
        if !matches!(render, "native" | "wpe_live" | "failed" | "loading") {
            return;
        }
        let mut inner = self.inner.lock().unwrap();
        let s = &mut inner.snapshot;
        if s.active
            && (s.session_id, s.round_id) == (session_id, round_id)
            && s.render_state != render
        {
            log::info!(event="canvas_render_state",render, board=s.template_kind==Some(TemplateKind::Board); "Canvas presentation changed");
            s.render_state = render.into();
        }
    }

    /// WPE can request only typed actions on the currently installed, trusted board document.
    pub fn board_event(
        &self,
        session: u64,
        round: u64,
        command: &str,
        args: Value,
    ) -> Result<Value, String> {
        self.ensure_not_sleep()?;
        if !matches!(
            command,
            "close"
                | "check"
                | "scale"
                | "units"
                | "next_step"
                | "prev_step"
                | "stay_on"
                | "start_timer"
                | "pause_timer"
                | "resume_timer"
                | "cancel_timer"
        ) {
            return Err("unsupported board action".into());
        }
        self.interact_for_session(
            command,
            args,
            Some(round),
            Some(PresentedSession::Board(session)),
        )
    }

    /// Commit a tap or recognized answer only to the frame that offered it.
    pub fn game_event(
        &self,
        session: u64,
        round: u64,
        command: &str,
        args: Value,
    ) -> Result<Value, String> {
        self.interact_for_session(
            command,
            args,
            Some(round),
            Some(PresentedSession::Game(session)),
        )
    }

    /// Called on the idle path. Repainting a frame is never evidence of user activity.
    pub fn park_if_idle(&self, session: u64, now: Instant) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if !inner.snapshot.active || !inner.snapshot.stay_on || inner.snapshot.session_id != session
        {
            return false;
        }
        if now.saturating_duration_since(*inner.last_activity.get_or_insert(now))
            < Duration::from_secs(45 * 60)
        {
            return false;
        }
        let s = &mut inner.snapshot;
        if self
            .timers
            .list()
            .iter()
            .any(|t| !t.is_paused() && s.progress.timers.values().any(|id| id == &t.id))
        {
            inner.last_activity = Some(now);
            return false;
        }
        s.active = false;
        s.parked = true;
        s.render_state = "hidden".into();
        s.round_id += 1;
        inner.pending_bridge_commands.clear();
        log::info!(event="canvas_parked";"Parked idle canvas");
        true
    }

    pub fn pack_index(&self) -> &Arc<CanvasPackIndex> {
        &self.pack_index
    }

    pub fn set_generator(&self, generator: Arc<dyn CanvasGenerator>) {
        *self.generator.write().unwrap() = generator;
    }

    pub fn set_voice_sink(&self, sink: Arc<dyn CanvasVoiceSink>) {
        *self.voice_sink.write().unwrap() = sink;
    }

    pub fn set_focus_reader(&self, reader: Arc<dyn Fn() -> FocusMode + Send + Sync>) {
        *self.focus_reader.write().unwrap() = Some(reader);
    }

    pub(crate) fn set_story_cast(
        &self,
        characters: Arc<CharacterCatalog>,
        settings: Arc<SettingsStore>,
    ) {
        *self.story_cast.write().unwrap() = Some((characters, settings));
    }

    fn resolve_story_cameo(&self, reference: &str) -> Result<StoryCameo, String> {
        let unavailable = || {
            "story cameo requires a unique enabled Character Pack ID or display name".to_string()
        };
        let reference = reference.trim();
        if reference.is_empty() || reference.chars().count() > 128 {
            return Err(unavailable());
        }
        let (characters, settings) = self.story_cast.read().unwrap().clone().ok_or_else(unavailable)?;
        let pack = characters
            .resolve_story_guest(reference, &settings.get().disabled_characters)
            .ok_or_else(unavailable)?;
        let id = pack.id.as_str();
        if !is_safe_slug(id, 48) || id != id.trim() {
            return Err(unavailable());
        }
        let root = characters.characters_dir().canonicalize().map_err(|_| unavailable())?;
        let expected_pack_dir = root.join(id);
        let art = ["rig/idle.webp", "poses/idle.png", "poses/idle.webp"]
            .into_iter()
            .find(|relative| {
                pack.dir.join(relative).canonicalize().ok().is_some_and(|path| {
                    path.starts_with(&expected_pack_dir) && path.is_file()
                })
            })
            .ok_or_else(|| "story cameo has no local idle artwork".to_string())?;
        Ok(StoryCameo {
            id: id.to_string(),
            name: sanitize_text(&pack.name, 48),
            image_uri: format!("quack-asset://characters/{id}/{art}"),
        })
    }

    pub fn set_focus_mode(&self, mode: FocusMode) {
        *self.focus_mode.lock().unwrap() = mode;
        if mode == FocusMode::Sleep {
            self.suppress_for_sleep();
        }
    }

    pub fn current_focus_mode(&self) -> FocusMode {
        if let Some(ref reader) = *self.focus_reader.read().unwrap() {
            return reader();
        }
        *self.focus_mode.lock().unwrap()
    }

    /// Close any active session and cancel pending canvas jobs when `FocusMode::Sleep` engages.
    pub fn suppress_for_sleep(&self) -> bool {
        let was_active = self.snapshot().active;
        self.close();
        was_active
    }

    pub fn snapshot(&self) -> CanvasSessionSnapshot {
        self.frame(false)
    }

    /// Take the presentation and its queued cues under the same lock. A new
    /// question must never inherit a sound drained from the preceding one.
    pub fn take_display_frame(&self) -> CanvasSessionSnapshot {
        self.frame(true)
    }

    fn frame(&self, drain: bool) -> CanvasSessionSnapshot {
        let mut snap = {
            let mut inner = self.inner.lock().unwrap();
            let snapshot = inner.snapshot.clone();
            if drain {
                inner.snapshot.pending_sfx.clear();
            }
            snapshot
        };
        if !snap.progress.timers.is_empty() {
            let live = self.timers.list();
            snap.progress
                .timers
                .retain(|_, id| live.iter().any(|t| t.id == *id));
            if let Some(FastPackPayload::Board(doc)) = &snap.payload
                && let Some(step) = doc.steps.get(snap.round_index as usize)
                && let Some(id) = snap.progress.timers.get(&step.id)
                && let Some(t) = live.iter().find(|t| t.id == *id)
            {
                snap.step_timer = Some((t.is_paused(), t.remaining_secs()));
            }
        }
        snap
    }

    /// Drain queued `(session_id, round_id, command, args)` bridge commands so the UI/WPE controller
    /// forwards every `canvas.interact` call over `Message::CanvasCommand` fenced to the active session.
    pub fn take_pending_bridge_commands(&self) -> Vec<(u64, u64, String, Value)> {
        let mut inner = self.inner.lock().unwrap();
        inner.pending_bridge_commands.drain(..).collect()
    }

    /// Project only the faces that the player is allowed to see.
    pub fn memory_deck_cards(
        &self,
        session: u64,
        round: u64,
    ) -> Option<Vec<(usize, String, String)>> {
        let inner = self.inner.lock().unwrap();
        if (session, round) != (inner.snapshot.session_id, inner.snapshot.round_id) {
            return None;
        }
        Some(inner
            .memory_deck
            .iter()
            .enumerate()
            .map(|(i, c)| {
                if inner.snapshot.memory_matched.contains(&i) || inner.snapshot.memory_revealed.contains(&i) {
                    (i, c.pair_id.clone(), c.label.clone())
                } else {
                    (i, String::new(), String::new())
                }
            })
            .collect())
    }

    /// List Tier 0 built-in games plus saved/pinned FTS5 Canvas Packs.
    pub fn list_library(
        &self,
        query: Option<&str>,
        lang: &str,
        limit: usize,
    ) -> Result<Vec<CanvasLibraryItem>, String> {
        let lang = normalize_canvas_lang(lang);
        let q = query.map(str::trim).unwrap_or("");
        let mut items = Vec::new();

        let builtins = builtin_library_items(lang);
        if q.is_empty() || q == "*" {
            items.extend(builtins);
        } else {
            let q_lower = q.to_lowercase();
            for b in builtins {
                if b.id.to_lowercase().contains(&q_lower)
                    || b.title.to_lowercase().contains(&q_lower)
                    || b.subtitle.to_lowercase().contains(&q_lower)
                    || b.template_kind.to_lowercase().contains(&q_lower)
                {
                    items.push(b);
                }
            }
        }

        let saved = if q.is_empty() || q == "*" {
            self.pack_index.list(limit)?
        } else {
            self.pack_index.search(q, limit)?.matches
        };

        for rec in saved {
            let badge = match rec.tier.as_str() {
                "fast_pack" => "Pack",
                "creative_html" => "Canvas",
                _ => "Saved",
            };
            items.push(CanvasLibraryItem {
                id: rec.id,
                title: rec.title,
                subtitle: if rec.tags.is_empty() {
                    rec.template_kind.replace('_', " ")
                } else {
                    rec.tags
                },
                tier: rec.tier,
                template_kind: rec.template_kind,
                lang: rec.lang,
                badge: badge.to_string(),
                pinned: rec.pinned,
                builtin: false,
            });
        }

        Ok(items)
    }

    /// Open a built-in Tier 0 game or saved offline Canvas Pack synchronously in `<50 ms`.
    pub fn open_builtin_or_pack(
        &self,
        pack_id: &str,
        lang: &str,
        character_id: Option<&str>,
    ) -> Result<CanvasSessionSnapshot, String> {
        self.open_activity(pack_id, lang, character_id, false)
    }

    fn duck_story(&self, lang: &str) -> FastPackPayload {
        let mut payload = build_default_story_pack(lang);
        if let FastPackPayload::SpotlightStory(story) = &mut payload
            && let Some(first) = story.scenes.first_mut()
            && let Ok(Some(record)) = self.sounds_index.get("duck")
            && let Some(dir) = record.local_path
            && playable_game_pack("duck", &dir).is_some()
        {
            first.audio_cue = Some("sound:duck".into());
        }
        payload
    }

    fn open_activity(
        &self,
        pack_id: &str,
        lang: &str,
        character_id: Option<&str>,
        animals_only: bool,
    ) -> Result<CanvasSessionSnapshot, String> {
        self.ensure_not_sleep()?;
        let lang = normalize_canvas_lang(lang);
        let char_id = character_id.filter(|c| is_safe_slug(c, 48)).map(str::to_string);

        if matches!(pack_id, BUILTIN_GUESS_SOUND_ID | BUILTIN_SOUND_MEMORY_ID | BUILTIN_DUCK_STORY_ID) {
            let mut payload = if pack_id == BUILTIN_DUCK_STORY_ID {
                self.duck_story(lang)
            } else {
                // Filter in SQLite before limiting, so recently played vehicles
                // and stale seed rows cannot crowd installed animals out.
                let quiz = pack_id == BUILTIN_GUESS_SOUND_ID;
                let mut hits = self
                    .sounds_index
                    .query_library(&PackLibraryQuery {
                        category: quiz.then(|| "animals".into()),
                        limit: Some(500),
                        ..Default::default()
                    })?
                    .matches;
                let (game, previous) = {
                    let inner = self.inner.lock().unwrap();
                    (
                        inner.next_session_id as usize,
                        inner.last_quiz_opening.clone(),
                    )
                };
                if quiz {
                    // Start with familiar, distinct calls before rotating through the wider catalog.
                    hits.sort_by_key(|hit| {
                        !matches!(
                            hit.canonical_id.as_str(),
                            "cat"
                                | "cow"
                                | "dog"
                                | "duck"
                                | "elephant"
                                | "frog"
                                | "horse"
                                | "lion"
                                | "owl"
                                | "pig"
                                | "rooster"
                                | "sheep"
                        )
                    });
                }
                if !hits.is_empty() {
                    let start = game.wrapping_mul(3) % hits.len();
                    hits.rotate_left(start);
                }
                if quiz {
                    sounds_quiz(&hits, lang, animals_only, previous.as_ref())?
                } else {
                    build_sounds_memory_pack(&hits, lang)
                }
            };
            if char_id.is_some() {
                payload.set_character_id(char_id);
            }
            let html = render_template_html(&payload)?;
            return self.activate_fast_pack(
                payload,
                html,
                "builtin_template",
                Some(pack_id.to_string()),
                true,
                pack_id.to_string(),
                None,
                None,
            );
        }

        let (rec, html) = self.pack_index.load_pack_html(pack_id)?;
        let _ = self.pack_index.mark_played(pack_id);
        if let Some(payload) = self.pack_index.load_pack_payload(pack_id)? {
            let html = render_template_html(&payload)?;
            if rec.template_kind == "cooking_guide" {
                self.pack_index.save_pack(
                    pack_id,
                    &rec.title,
                    &rec.tier,
                    Some(payload.template_kind()),
                    &rec.lang,
                    &rec.tags,
                    rec.pinned,
                    &html,
                    Some(&payload),
                )?;
            }
            return self.activate_fast_pack(
                payload,
                html,
                &rec.tier,
                Some(rec.id),
                rec.pinned,
                rec.title,
                None,
                None,
            );
        }

        if !rec.template_kind.is_empty() {
            return Err("saved canvas is missing its structured document".into());
        }
        self.activate_creative_html(
            CreativeCanvasPayload {
                title: rec.title.clone(),
                narration_summary: format!("Opened saved canvas {}.", rec.title),
                lang: rec.lang,
                commands: Vec::new(),
                html: String::new(),
            },
            html,
            Some(rec.id),
            rec.pinned,
            rec.title,
            None,
        )
    }

    /// Show a Tier 0/cached pack synchronously or start an async Tier 1/2 generation job.
    pub async fn show(self: &Arc<Self>, req: CanvasShowRequest) -> Result<Value, String> {
        self.ensure_not_sleep()?;
        let lang = normalize_canvas_lang(req.lang.as_deref().unwrap_or("en")).to_string();

        if let Some(id) = req.cameo_character_id.as_deref() {
            if req.pack_id.as_deref() != Some(BUILTIN_DUCK_STORY_ID)
                || req.creative
                || req.update_current
                || req.force_new
            {
                return Err("cameo_character_id requires the built-in duck story".into());
            }
            let cameo = self.resolve_story_cameo(id)?;
            let mut payload = self.duck_story(&lang);
            if let FastPackPayload::SpotlightStory(story) = &mut payload {
                cameo.illustrate(story);
            }
            let html = render_template_html(&payload)?;
            let snap = self.activate_fast_pack(
                payload,
                html,
                "builtin_template",
                Some(BUILTIN_DUCK_STORY_ID.to_string()),
                true,
                BUILTIN_DUCK_STORY_ID.to_string(),
                Some(cameo),
                None,
            )?;
            return Ok(json!({
                "status": "shown",
                "cached": true,
                "session": snap.summary_json(),
            }));
        }

        if let Some(ref pid) = req.pack_id {
            let want_animals = req.brief.as_deref().is_some_and(asks_for_animals);
            // Always try the exact requested pack ID first so saved custom packs retain
            // strict precedence over builtin alias rewrites (`sound-memory`, `guess-sound`, etc.).
            let snap = match self.open_activity(
                pid.as_str(),
                &lang,
                req.character_id.as_deref(),
                want_animals,
            ) {
                Ok(snap) => snap,
                Err(err) => {
                    let alias_id = match_builtin_shortcut(pid)
                        .filter(|&mapped| mapped != pid.as_str())
                        .or_else(|| {
                            req.brief
                                .as_deref()
                                .and_then(match_builtin_shortcut)
                        });
                    if let Some(fallback_id) = alias_id {
                        self.open_activity(
                            fallback_id,
                            &lang,
                            req.character_id.as_deref(),
                            want_animals,
                        )?
                    } else {
                        return Err(err);
                    }
                }
            };
            return Ok(json!({
                "status": "shown",
                "cached": true,
                "session": snap.summary_json(),
            }));
        }

        let brief = req
            .brief
            .as_deref()
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .ok_or_else(|| "canvas.show requires either pack_id or non-empty brief".to_string())?
            .to_string();

        if let Err(cat) = check_family_safe(&brief) {
            return Err(format!(
                "quack.policy.family_unsafe: brief blocked by family-safe policy ({cat})"
            ));
        }

        if req.update_current && !req.creative {
            let current = self.snapshot();
            if !current.active || current.template_kind != Some(TemplateKind::Board) {
                return Err("no active board to update".into());
            }
            let patch: Value = serde_json::from_str(&brief)
                .map_err(|_| "use board_patch with an id and revised fields")?;
            return self.interact_for_session(
                "board_patch",
                patch,
                Some(current.round_id),
                Some(PresentedSession::Board(current.session_id)),
            );
        }

        // Fast Tier 0 or FTS5 cache hit when not forcing regeneration or editing current canvas.
        if !req.force_new && !req.update_current {
            if req.template_kind != Some(TemplateKind::Board)
                && !req.creative
                && let Some(builtin_id) = match_builtin_shortcut(&brief)
            {
                let snap = self.open_activity(
                    builtin_id,
                    &lang,
                    req.character_id.as_deref(),
                    asks_for_animals(&brief),
                )?;
                return Ok(json!({
                    "status": "shown",
                    "cached": true,
                    "session": snap.summary_json(),
                }));
            }
            if req.template_kind.is_none() && !req.creative {
                if let Ok(found) = self.pack_index.search(&brief, 1) {
                    if let Some(top) = found.matches.first() {
                        if top.title.eq_ignore_ascii_case(&brief)
                            || top.id.eq_ignore_ascii_case(&brief)
                        {
                            let snap = self.open_builtin_or_pack(
                                &top.id,
                                &lang,
                                req.character_id.as_deref(),
                            )?;
                            return Ok(json!({
                                "status": "shown",
                                "cached": true,
                                "session": snap.summary_json(),
                            }));
                        }
                    }
                }
            }
        }

        self.check_job_concurrency_cap()?;

        // Exact library/builtin matches above are instant. For an untyped, noncreative
        // generation the safe default is a reference board, never an unrelated game.
        let template_kind = if req.creative {
            None
        } else {
            Some(req.template_kind.unwrap_or(TemplateKind::Board))
        };
        let job_id = format!("canvas-{}", uuid::Uuid::new_v4().simple());
        let tier = if req.creative {
            "creative_html"
        } else {
            "fast_pack"
        };
        let label = sanitize_text(&brief, 64);
        let cancel_flag = self.jobs.register(
            job_id.clone(),
            if template_kind == Some(TemplateKind::Board) {
                "canvas.board"
            } else {
                "canvas.generate"
            },
            label.clone(),
            "Generating",
            0.15,
            0,
        );

        let svc = Arc::clone(self);
        let job_id_bg = job_id.clone();
        let brief_bg = brief.clone();
        let lang_bg = lang.clone();
        let age_band = req.age_band.unwrap_or_else(|| "early".to_string());
        let char_id = req.character_id.clone();
        let creative = req.creative;
        let update_current = req.update_current;

        {
            let mut state = self.inner.lock().unwrap();
            state.generating = Some(job_id.clone());
            if template_kind == Some(TemplateKind::Board) && !creative {
                state.next_session_id += 1;
                state.snapshot = CanvasSessionSnapshot {
                    active: true,
                    session_id: state.next_session_id,
                    tier: "loading".into(),
                    title: label.clone(),
                    lang: lang.clone(),
                    rtl: lang == "he",
                    render_state: "loading".into(),
                    ..Default::default()
                };
            }
        }

        let handle = tokio::spawn(async move {
            svc.jobs
                .update_stage(&job_id_bg, JobStatus::Running, "Building canvas", 0.45);
            let generator = svc.generator.read().unwrap().clone();
            let timeout = svc.generation_timeout;

            let outcome: Result<CanvasSessionSnapshot, String> = if creative {
                let current_html = if update_current {
                    let s = svc.snapshot();
                    if s.active && !s.html.is_empty() {
                        Some(s.html)
                    } else {
                        None
                    }
                } else {
                    None
                };
                let gen_res = tokio::time::timeout(
                    timeout,
                    generator.generate_creative_canvas(CreativeCanvasRequest {
                        brief: brief_bg.clone(),
                        lang: lang_bg.clone(),
                        character_id: char_id,
                        current_html,
                        update_current,
                    }),
                )
                .await
                .map_err(|_| "canvas generation timed out".to_string())
                .and_then(|r| r);

                gen_res.and_then(|creative_payload| {
                    if cancel_flag.load(std::sync::atomic::Ordering::SeqCst) {
                        return Err("cancelled".into());
                    }
                    if svc.current_focus_mode() == FocusMode::Sleep {
                        return Err("quack.focus.sleep_locked".into());
                    }
                    let wrapped = sanitize_and_wrap_creative_html(&creative_payload)?;
                    let summary = creative_payload.narration_summary.clone();
                    let title = creative_payload.title.clone();
                    let snap = svc.activate_creative_html(
                        creative_payload,
                        wrapped,
                        None,
                        false,
                        brief_bg.clone(),
                        Some(&job_id_bg),
                    )?;
                    let sink = svc.voice_sink.read().unwrap().clone();
                    sink.on_canvas_prompt(
                        snap.session_id,
                        snap.round_id,
                        if summary.is_empty() {
                            format!("Canvas ready: {title}")
                        } else {
                            format!("Canvas ready: {title}. {summary}")
                        },
                        snap.summary_json(),
                    );
                    Ok(snap)
                })
            } else {
                let sounds = svc.sounds_index.list_library(12).unwrap_or_default();
                let gen_res = tokio::time::timeout(
                    timeout,
                    generator.generate_fast_pack(FastPackGenerationRequest {
                        brief: brief_bg.clone(),
                        template_kind,
                        lang: lang_bg.clone(),
                        age_band,
                        character_id: char_id,
                        available_sounds: sounds,
                    }),
                )
                .await
                .map_err(|_| "canvas generation timed out".to_string())
                .and_then(|r| r);

                gen_res.and_then(|pack_payload| {
                    if cancel_flag.load(std::sync::atomic::Ordering::SeqCst) {
                        return Err("cancelled".into());
                    }
                    if svc.current_focus_mode() == FocusMode::Sleep {
                        return Err("quack.focus.sleep_locked".into());
                    }
                    let html = render_template_html(&pack_payload)?;
                    let title = pack_payload.title().to_string();
                    let snap = svc.activate_fast_pack(
                        pack_payload,
                        html,
                        "fast_pack",
                        None,
                        false,
                        brief_bg.clone(),
                        None,
                        Some(&job_id_bg),
                    )?;
                    if snap.template_kind == Some(TemplateKind::Board)
                        || matches!(
                            snap.payload.as_ref(),
                            Some(FastPackPayload::ChoiceQuiz(q)) if q.host_mode == "co_host"
                        )
                    {
                        return Ok(snap);
                    }
                    let sink = svc.voice_sink.read().unwrap().clone();
                    sink.on_canvas_prompt(
                        snap.session_id,
                        snap.round_id,
                        format!("Activity ready: {title}."),
                        snap.summary_json(),
                    );
                    Ok(snap)
                })
            };

            match outcome {
                Ok(snap) => {
                    svc.jobs.mark_ready(&job_id_bg, snap.title.clone());
                    Ok(snap)
                }
                Err(err) => {
                    let mut state = svc.inner.lock().unwrap();
                    if state.generating.as_ref() == Some(&job_id_bg) {
                        state.generating = None;
                        if state.snapshot.tier == "loading" {
                            state.snapshot.tier = "error".into();
                            state.snapshot.render_state = "failed".into();
                            state.snapshot.feedback = match state.snapshot.lang.as_str() {
                                "he" => "לא ניתן להציג כעת",
                                "ru" => "Не удалось открыть",
                                _ => "Couldn’t build this board. Try again.",
                            }
                            .into();
                        }
                    }
                    drop(state);
                    if !cancel_flag.load(std::sync::atomic::Ordering::SeqCst) {
                        svc.jobs.mark_failed(&job_id_bg, err.clone());
                    }
                    Err(err)
                }
            }
        });

        if req.wait {
            let snap = handle
                .await
                .map_err(|e| format!("canvas job join error: {e}"))??;
            return Ok(json!({
                "status": "shown",
                "job_id": job_id,
                "tier": tier,
                "session": snap.summary_json(),
            }));
        }

        Ok(json!({
            "status": "started",
            "job_id": job_id,
            "tier": tier,
            "template_kind":template_kind,
            "hint": "Tell the user you are building it; a system update will arrive when ready."
        }))
    }

    /// Deterministically execute a live interaction command against the active Canvas session
    /// with strict monotonic `round_id` fencing.
    pub fn interact(
        &self,
        command: &str,
        args: Value,
        round_id: Option<u64>,
    ) -> Result<Value, String> {
        self.interact_for_session(command, args, round_id, None)
    }

    /// Execute a canvas command fenced strictly to `expected_session_id` under the canvas lock.
    pub fn interact_for_session_id(
        &self,
        expected_session_id: u64,
        command: &str,
        args: Value,
        round_id: Option<u64>,
    ) -> Result<Value, String> {
        self.interact_for_session_with_id(command, args, round_id, None, Some(expected_session_id))
    }

    fn interact_for_session(
        &self,
        command: &str,
        args: Value,
        round_id: Option<u64>,
        expected_session: Option<PresentedSession>,
    ) -> Result<Value, String> {
        self.interact_for_session_with_id(command, args, round_id, expected_session, None)
    }

    fn interact_for_session_with_id(
        &self,
        command: &str,
        args: Value,
        round_id: Option<u64>,
        expected_session: Option<PresentedSession>,
        expected_session_id: Option<u64>,
    ) -> Result<Value, String> {
        self.ensure_not_sleep()?;
        let cmd = command.trim().to_ascii_lowercase();
        if cmd.is_empty() {
            return Err("canvas.interact requires a non-empty command".into());
        }

        let sink = self.voice_sink.read().unwrap().clone();
        let mut prompt_event: Option<(u64, u64, String, Value)> = None;
        let state_event: (u64, u64, Value);
        let mut game_cue = None;

        let result_json = {
            let mut inner = self.inner.lock().unwrap();
            if let Some(sid) = expected_session_id
                && inner.snapshot.session_id != sid
            {
                return Err("stale canvas session".into());
            }
            if expected_session.is_some_and(|expected| match expected {
                PresentedSession::Board(id) => {
                    id != inner.snapshot.session_id
                        || inner.snapshot.template_kind != Some(TemplateKind::Board)
                }
                PresentedSession::Game(id) => id != inner.snapshot.session_id,
                PresentedSession::NonGame => matches!(
                    inner.snapshot.template_kind,
                    Some(
                        TemplateKind::MemoryGrid
                            | TemplateKind::ChoiceQuiz
                            | TemplateKind::SpotlightStory
                    )
                ),
            }) {
                return Err("stale canvas".into());
            }
            if let Some(rid) = round_id
                && rid != inner.snapshot.round_id
            {
                return Ok(
                    json!({"status":"stale_round","expected_round_id":inner.snapshot.round_id,
                    "received_round_id":rid}),
                );
            }
            let cmd = if cmd == "next"
                && inner.snapshot.template_kind == Some(TemplateKind::ChoiceQuiz)
            {
                "next_round".to_owned()
            } else {
                cmd
            };
            if matches!(expected_session, Some(PresentedSession::Game(_))) {
                let offered = if cmd == "close" {
                    inner.snapshot.completed
                } else {
                    inner.snapshot.commands.iter().any(|c| c.name == cmd)
                };
                if !inner.snapshot.rendered_game() || !offered {
                    return Err("no such action on the displayed game".into());
                }
            }
            if cmd == "close" {
                if matches!(expected_session, Some(PresentedSession::Board(_)))
                    && (!inner.snapshot.active
                        || inner.snapshot.round_index + 1 != inner.snapshot.total_rounds)
                {
                    return Err("board is not on its final step".into());
                }
                return Ok(self.close_locked(&mut inner));
            }
            if !inner.snapshot.progress.timers.is_empty() {
                let live = self.timers.list();
                inner
                    .snapshot
                    .progress
                    .timers
                    .retain(|_, id| live.iter().any(|t| t.id == *id));
            }
            if cmd == "resume" && inner.snapshot.parked {
                inner.snapshot.parked = false;
                inner.snapshot.active = true;
                inner.snapshot.render_state = "loading".into();
                inner.snapshot.round_id += 1;
                inner.last_activity = Some(Instant::now());
                return Ok(json!({"status":"resumed","session":inner.snapshot.summary_json()}));
            }
            if !inner.snapshot.active {
                return Err("no active canvas session".into());
            }
            let session_id = inner.snapshot.session_id;
            inner.last_activity = Some(Instant::now());
            if cmd == "stay_on" {
                let enabled = match &args["value"] {
                    Value::Bool(v) => *v,
                    Value::String(s) => s.parse::<bool>().map_err(|_| "expected true or false")?,
                    _ => return Err("expected stay_on value".into()),
                };
                inner.snapshot.stay_on = enabled;
                inner.snapshot.round_id += 1;
                log::info!(event="canvas_stay_on",enabled; "Canvas display preference changed");
                return Ok(json!({"status":"updated","session":inner.snapshot.summary_json()}));
            }
            let payload_opt = inner.snapshot.payload.clone();

            let out = match payload_opt {
                Some(
                    game @ (FastPackPayload::ChoiceQuiz(_)
                    | FastPackPayload::MemoryGrid(_)
                    | FastPackPayload::SpotlightStory(_)),
                ) => {
                    let kind = game.template_kind().as_str();
                    if inner.snapshot.completed && cmd != "restart" {
                        return Ok(
                            json!({"status":"already_completed","session":inner.snapshot.summary_json()}),
                        );
                    }
                    let GameTurn {
                        mut result,
                        cue,
                        prompt,
                    } = inner.play_game(game, &cmd, &args)?;
                    let s = &mut inner.snapshot;
                    if result["status"] == "already_open" {
                        result["session"] = s.summary_json();
                        return Ok(result);
                    }
                    // INVARIANT: round_index is progress. round_id identifies one
                    // presented frame, including a failed guess or a single flip.
                    s.round_id += 1;
                    s.render_state = "loading".into();
                    s.latest_ui_state = result.clone();
                    s.latest_ui_state["action"] = json!(cmd);
                    game_cue = cue;
                    s.pending_sfx = game_cue.iter().cloned().collect();
                    state_event = (session_id, s.round_id, s.latest_ui_state.clone());
                    let summary = s.summary_json();
                    if let Some(text) = prompt {
                        prompt_event = Some((session_id, s.round_id, text, summary.clone()));
                    }
                    result["session"] = summary;
                    log::info!(event="canvas_game_action", kind,
                        action=cmd.as_str(), completed=s.completed, revision=s.round_id;
                        "Canvas game frame changed");
                    result
                }
                Some(FastPackPayload::Board(doc)) => {
                    let s = &mut inner.snapshot;
                    let idx = s.round_index as usize;
                    let id = args["id"]
                        .as_str()
                        .or_else(|| args["value"].as_str())
                        .unwrap_or("");
                    let mut response = json!({"status":"updated","template_kind":"board"});
                    match cmd.as_str() {
                        "next_step" | "prev_step" | "goto_step" => {
                            let next = match cmd.as_str() {
                                "next_step" => Some(idx + 1),
                                "prev_step" => idx.checked_sub(1),
                                _ => doc
                                    .steps
                                    .iter()
                                    .position(|st| st.id == id)
                                    .or_else(|| args["index"].as_u64().map(|i| i as usize))
                                    .or_else(|| {
                                        args["step"].as_u64()?.checked_sub(1).map(|i| i as usize)
                                    }),
                            }
                            .filter(|n| *n < doc.steps.len())
                            .ok_or("unknown step")?;
                            s.round_index = next as u32;
                            response["status"] = json!("step_changed");
                        }
                        "check" => {
                            if !doc
                                .rows
                                .iter()
                                .any(|r| r.id == id && r.kind == RowKind::Check)
                            {
                                return Err("unknown checklist item".into());
                            }
                            let checked = args["checked"]
                                .as_bool()
                                .unwrap_or_else(|| !s.progress.checked.contains(id));
                            if checked {
                                s.progress.checked.insert(id.to_owned());
                            } else {
                                s.progress.checked.remove(id);
                            }
                        }
                        "scale" if doc.has_scale() => {
                            let n = match &args["value"] {
                                Value::Null => u64::from(s.progress.scale.unwrap_or(1) % 3 + 1),
                                Value::Number(n) => n.as_u64().ok_or("invalid scale")?,
                                Value::String(v) => v.parse().map_err(|_| "invalid scale")?,
                                _ => return Err("invalid scale".into()),
                            };
                            if !(1..=8).contains(&n) {
                                return Err("scale must be 1..=8".into());
                            }
                            s.progress.scale = Some(n as u8);
                            // A free-text subtitle can contain both yield and time. Never scale time.
                            s.subtitle = if n > 1 && !doc.subtitle.is_empty() {
                                format!("1× = {}", doc.subtitle)
                            } else {
                                doc.subtitle.clone()
                            };
                        }
                        "units" if doc.has_units() => {
                            s.progress.alternate = match args.get("value").and_then(Value::as_str) {
                                Some("primary") => false,
                                Some("alternate") => true,
                                None => !s.progress.alternate,
                                _ => return Err("units must be primary or alternate".into()),
                            }
                        }
                        "board_patch" => {
                            let revised = doc.patched(&args, s.progress.scale.unwrap_or(1))?;
                            if !revised.has_units() {
                                s.progress.alternate = false;
                            }
                            if !revised.has_scale() {
                                s.progress.scale = None;
                            }
                            s.payload = Some(FastPackPayload::Board(revised));
                        }
                        "start_timer" | "pause_timer" | "resume_timer" | "cancel_timer" => {
                            let step = doc.steps.get(idx).ok_or("no active step")?;
                            let existing = s.progress.timers.get(&step.id).and_then(|id| {
                                self.timers.list().into_iter().find(|t| t.id == *id)
                            });
                            let timer = match (cmd.as_str(), existing) {
                                ("start_timer", None) => {
                                    let secs = step.timer_secs.ok_or("no timer on this step")?;
                                    let t = self.timers.set(
                                        secs.into(),
                                        Some(
                                            step.timer_label
                                                .clone()
                                                .unwrap_or_else(|| step.heading.clone()),
                                        ),
                                    )?;
                                    s.progress.timers.insert(step.id.clone(), t.id.clone());
                                    response["status"] = json!("timer_started");
                                    t
                                }
                                ("start_timer", Some(t)) => {
                                    response["status"] = json!("already_running");
                                    t
                                }
                                ("pause_timer", Some(t)) => self.timers.pause(&t.id)?,
                                ("resume_timer", Some(t)) => self.timers.resume(&t.id)?,
                                ("cancel_timer", Some(t)) => {
                                    let cancelled = self.timers.cancel(&t.id)?;
                                    s.progress.timers.remove(&step.id);
                                    cancelled
                                }
                                _ => return Err("no running timer for this step".into()),
                            };
                            log::info!(event="board_timer",action=cmd.as_str(); "Board timer action");
                            response["timer_id"] = json!(timer.id);
                            response["timer_secs"] = json!(timer.duration_secs);
                        }
                        _ => return Err("unsupported board command".into()),
                    }
                    s.round_id += 1;
                    s.render_state = "loading".into();
                    response["board"] = json!(s.board_summary());
                    response["step_index"] = json!(s.round_index);
                    response["round_id"] = json!(s.round_id);
                    return Ok(response);
                }
                None => {
                    // Tier 2 creative HTML command passthrough.
                    inner.snapshot.round_id += 1;
                    inner.snapshot.latest_ui_state = json!({
                        "last_command": cmd,
                        "args": args,
                    });
                    state_event = (
                        session_id,
                        inner.snapshot.round_id,
                        inner.snapshot.latest_ui_state.clone(),
                    );
                    json!({
                        "status": "dispatched",
                        "command": cmd,
                        "args": args,
                        "round_id": inner.snapshot.round_id,
                        "session": inner.snapshot.summary_json(),
                    })
                }
            };
            if inner.pending_bridge_commands.len() >= 32 {
                inner.pending_bridge_commands.pop_front();
            }
            let sid = inner.snapshot.session_id;
            let rid = inner.snapshot.round_id;
            inner
                .pending_bridge_commands
                .push_back((sid, rid, cmd.clone(), args.clone()));
            out
        };

        if let Some(cue) = game_cue {
            sink.on_canvas_sfx(&cue);
        }
        let (sid, rid, state) = state_event;
        sink.on_canvas_state(sid, rid, state);
        if let Some((sid, rid, text, payload)) = prompt_event {
            sink.on_canvas_prompt(sid, rid, text, payload);
        }

        Ok(result_json)
    }

    /// Handle an incoming `window.quack.emit(mode, payload)` message from WPE WebKit.
    pub fn handle_bridge_event(
        &self,
        mode: &str,
        round_id: Option<u64>,
        text: Option<&str>,
        payload: Value,
    ) -> Result<Value, String> {
        let sink = self.voice_sink.read().unwrap().clone();
        let (session_id, current_round_id) = {
            let mut inner = self.inner.lock().unwrap();
            if !inner.snapshot.active {
                return Ok(json!({ "status": "ignored_inactive" }));
            }
            if let Some(rid) = round_id {
                if rid != inner.snapshot.round_id {
                    return Ok(json!({
                        "status": "stale_round",
                        "expected_round_id": inner.snapshot.round_id,
                        "received_round_id": rid,
                    }));
                }
            }
            inner.snapshot.latest_ui_state = payload.clone();
            (inner.snapshot.session_id, inner.snapshot.round_id)
        };

        if mode == "prompt" {
            let clean = sanitize_text(text.unwrap_or(""), 320);
            if !clean.is_empty() {
                if let Err(cat) = check_family_safe(&clean) {
                    return Err(format!(
                        "quack.policy.family_unsafe: bridge prompt blocked ({cat})"
                    ));
                }
            }
            sink.on_canvas_prompt(session_id, current_round_id, clean, payload);
            Ok(json!({ "status": "prompt_forwarded", "round_id": current_round_id }))
        } else {
            sink.on_canvas_state(session_id, current_round_id, payload);
            Ok(json!({ "status": "state_recorded", "round_id": current_round_id }))
        }
    }

    /// Handle an incoming `window.quack.sfx(cue)` cue from WPE WebKit.
    pub fn handle_bridge_sfx(&self, cue: &str) -> Result<(), String> {
        validate_audio_cue(cue)?;
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.snapshot.active {
                inner.snapshot.pending_sfx.push(cue.trim().to_string());
            }
        }
        let sink = self.voice_sink.read().unwrap().clone();
        sink.on_canvas_sfx(cue.trim());
        Ok(())
    }

    /// Report WPE WebKit `window.onerror` / `1500 ms` non-empty-paint health telemetry.
    /// Enforces bounded **1-shot auto-heal**: repairs at most once, then renders a calm Mint error card.
    pub async fn report_health(
        self: &Arc<Self>,
        ok: bool,
        error: Option<&str>,
        wait: bool,
    ) -> Result<Value, String> {
        self.report_session_health(self.presentation_key().0, ok, error, wait)
            .await
    }

    pub async fn report_session_health(
        self: &Arc<Self>,
        session: u64,
        ok: bool,
        error: Option<&str>,
        wait: bool,
    ) -> Result<Value, String> {
        if ok {
            return Ok(json!({ "status": "healthy" }));
        }
        let err_msg = sanitize_text(error.unwrap_or("render_error"), 200);

        let repair_ctx = {
            let mut inner = self.inner.lock().unwrap();
            if !inner.snapshot.active || inner.snapshot.session_id != session {
                return Ok(json!({ "status": "ignored_inactive" }));
            }
            if inner.snapshot.template_kind == Some(TemplateKind::Board) {
                inner.snapshot.render_state = "native".into();
                inner.snapshot.repair_attempted = true;
                return Ok(json!({"status":"native_fallback"}));
            }
            let can_repair =
                !inner.snapshot.repair_attempted && inner.snapshot.tier == "creative_html";
            if !can_repair {
                inner.snapshot.repair_attempted = true;
                inner.snapshot.tier = "error".into();
                inner.snapshot.feedback = err_msg.clone();
                inner.snapshot.html = render_mint_error_card_html(
                    &inner.snapshot.title,
                    "This canvas ran into a hiccup. Tap Back to choose another activity.",
                    &inner.snapshot.lang,
                );
                return Ok(json!({
                    "status": "fallback_error_card",
                    "repair_attempted": true,
                    "error": err_msg,
                }));
            }
            inner.snapshot.repair_attempted = true;
            (
                inner.snapshot.session_id,
                inner.last_brief.clone(),
                inner.snapshot.title.clone(),
                inner.snapshot.lang.clone(),
                inner.snapshot.html.clone(),
            )
        };

        let (session_id, brief, title, lang, broken_html) = repair_ctx;
        let job_id = format!("canvas-repair-{}", uuid::Uuid::new_v4().simple());
        let cancel_flag = self.jobs.register(
            job_id.clone(),
            "canvas.repair",
            format!("Repair {title}"),
            "Repairing canvas",
            0.3,
            0,
        );

        let svc = Arc::clone(self);
        let job_id_bg = job_id.clone();
        let err_bg = err_msg.clone();
        let handle = tokio::spawn(async move {
            let generator = svc.generator.read().unwrap().clone();
            let timeout = svc.generation_timeout;
            let res = tokio::time::timeout(
                timeout,
                generator.repair_creative_canvas(CreativeRepairRequest {
                    brief,
                    title: title.clone(),
                    lang: lang.clone(),
                    broken_html,
                    error_message: err_bg,
                }),
            )
            .await
            .map_err(|_| "repair timed out".to_string())
            .and_then(|r| r)
            .and_then(|repaired| {
                if cancel_flag.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err("cancelled".into());
                }
                let wrapped = sanitize_and_wrap_creative_html(&repaired)?;
                Ok((repaired, wrapped))
            });

            match res {
                Ok((repaired, wrapped)) => {
                    let mut inner = svc.inner.lock().unwrap();
                    if inner.snapshot.active && inner.snapshot.session_id == session_id {
                        inner.snapshot.html = wrapped;
                        inner.snapshot.commands = repaired.commands;
                        inner.snapshot.round_id += 1;
                        inner.snapshot.feedback.clear();
                    }
                    svc.jobs.mark_ready(&job_id_bg, title);
                    Ok(json!({ "status": "repaired", "repair_attempted": true }))
                }
                Err(err) => {
                    {
                        let mut inner = svc.inner.lock().unwrap();
                        if inner.snapshot.active && inner.snapshot.session_id == session_id {
                            inner.snapshot.tier = "error".into();
                            inner.snapshot.feedback = err.clone();
                            inner.snapshot.html = render_mint_error_card_html(
                                &inner.snapshot.title,
                                "This canvas could not load cleanly. Tap Back to try another one.",
                                &inner.snapshot.lang,
                            );
                        }
                    }
                    svc.jobs.mark_failed(&job_id_bg, err.clone());
                    Ok(json!({
                        "status": "fallback_error_card",
                        "repair_attempted": true,
                        "error": err,
                    }))
                }
            }
        });

        if wait {
            return handle
                .await
                .map_err(|e| format!("canvas repair join error: {e}"))?;
        }
        Ok(json!({
            "status": "repair_started",
            "job_id": job_id,
            "repair_attempted": true,
        }))
    }

    /// Save (and optionally pin) the active Canvas session into `CanvasPackIndex`.
    pub fn save_active_pack(
        &self,
        title_override: Option<&str>,
        pinned: Option<bool>,
        tags: Option<&str>,
    ) -> Result<CanvasPackRecord, String> {
        let (pack_id, title, tier, template_kind, lang, mut html, mut payload, current_pinned, has_cameo) = {
            let inner = self.inner.lock().unwrap();
            if !inner.snapshot.active || inner.snapshot.html.is_empty() {
                return Err("no active canvas session to save".into());
            }
            if matches!(inner.snapshot.tier.as_str(), "error" | "loading") {
                return Err("cannot save an error canvas card".into());
            }
            let title = title_override
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&inner.snapshot.title)
                .to_string();
            let id = inner
                .snapshot
                .pack_id
                .clone()
                .filter(|p| !p.starts_with("builtin-"))
                .unwrap_or_else(|| slugify_pack_id(&title));
            (
                id,
                title,
                if inner.snapshot.tier == "builtin_template" {
                    "fast_pack".to_string()
                } else {
                    inner.snapshot.tier.clone()
                },
                inner.snapshot.template_kind,
                inner.snapshot.lang.clone(),
                inner.snapshot.html.clone(),
                inner.snapshot.payload.clone(),
                inner.snapshot.pinned,
                inner.snapshot.cameo.is_some(),
            )
        };

        if has_cameo {
            let mut base = build_default_story_pack(&lang);
            base.set_title(title.clone());
            html = render_template_html(&base)?;
            payload = Some(base);
        } else if let Some(ref mut p) = payload {
            p.set_title(title.clone());
            html = render_template_html(p)?;
        }

        let pin = pinned.unwrap_or(current_pinned || true);
        let tag_str = tags.unwrap_or("");
        let record = self.pack_index.save_pack(
            &pack_id,
            &title,
            &tier,
            template_kind,
            &lang,
            tag_str,
            pin,
            &html,
            payload.as_ref(),
        )?;

        {
            let mut inner = self.inner.lock().unwrap();
            if inner.snapshot.active {
                inner.snapshot.pack_id = Some(record.id.clone());
                inner.snapshot.pinned = record.pinned;
                inner.snapshot.title = record.title.clone();
            }
        }
        Ok(record)
    }

    pub fn toggle_pin(&self, pack_id: &str, pinned: bool) -> Result<CanvasPackRecord, String> {
        let rec = self.pack_index.set_pinned(pack_id, pinned)?;
        let mut inner = self.inner.lock().unwrap();
        if inner.snapshot.pack_id.as_deref() == Some(pack_id) {
            inner.snapshot.pinned = rec.pinned;
        }
        Ok(rec)
    }

    /// Close the active Canvas stage, cancel pending Canvas jobs, and free HTML/payload buffers (`0 MiB` idle).
    pub fn close(&self) -> Value {
        self.close_locked(&mut self.inner.lock().unwrap())
    }

    /// Close the active Canvas only if its `session_id` still matches `expected_session_id`.
    pub fn close_if_session(&self, expected_session_id: u64) -> Result<Value, String> {
        let mut inner = self.inner.lock().unwrap();
        if inner.snapshot.session_id != expected_session_id {
            return Err("stale canvas session".into());
        }
        Ok(self.close_locked(&mut inner))
    }

    fn close_locked(&self, inner: &mut CanvasSessionInner) -> Value {
        let active_jobs = self.jobs.list(None, None).jobs;
        for job in active_jobs {
            if job.status.is_active() && job.kind.starts_with("canvas.") {
                let _ = self.jobs.cancel(&job.job_id);
            }
        }

        inner.generating = None;
        let was_active = inner.snapshot.active;
        let prev_title = inner.snapshot.title.clone();
        inner.snapshot = CanvasSessionSnapshot::default();
        inner.memory_deck.clear();
        inner.last_brief.clear();
        inner.narration_summary.clear();
        inner.pending_bridge_commands.clear();

        json!({
            "closed": true,
            "was_active": was_active,
            "previous_title": prev_title,
        })
    }

    fn ensure_not_sleep(&self) -> Result<(), String> {
        if self.current_focus_mode() == FocusMode::Sleep {
            return Err(
                "quack.focus.sleep_locked: Play and Canvas are paused during Sleep focus"
                    .to_string(),
            );
        }
        Ok(())
    }

    fn check_job_concurrency_cap(&self) -> Result<(), String> {
        let active_canvas_jobs = self
            .jobs
            .list(None, None)
            .jobs
            .into_iter()
            .filter(|j| j.status.is_active() && j.kind.starts_with("canvas."))
            .count();
        if active_canvas_jobs >= MAX_CONCURRENT_CANVAS_JOBS {
            return Err(format!(
                "quack.canvas.busy: at most {MAX_CONCURRENT_CANVAS_JOBS} concurrent canvas jobs allowed"
            ));
        }
        Ok(())
    }

    fn activate_fast_pack(
        &self,
        payload: FastPackPayload,
        html: String,
        tier: &str,
        pack_id: Option<String>,
        pinned: bool,
        brief: String,
        cameo: Option<StoryCameo>,
        job: Option<&str>,
    ) -> Result<CanvasSessionSnapshot, String> {
        let sink = self.voice_sink.read().unwrap().clone();
        let snap = {
            let mut inner = self.inner.lock().unwrap();
            if job.is_some() && inner.generating.as_deref() != job {
                return Err("superseded canvas generation".into());
            }
            inner.generating = None;
            inner.last_activity = Some(Instant::now());
            inner.next_session_id += 1;
            let session_id = inner.next_session_id;
            let lang = payload.lang().to_string();
            let rtl = lang == "he";
            let commands = payload.default_commands();
            let total_rounds = payload.total_steps();

            inner.memory_deck.clear();
            inner.pending_bridge_commands.clear();

            let opening = match &payload {
                FastPackPayload::ChoiceQuiz(q) => {
                    if pack_id.as_deref() == Some(BUILTIN_GUESS_SOUND_ID) {
                        inner.last_quiz_opening = sound_opening(q);
                    }
                    q.rounds.first().and_then(|r| r.audio_cue.clone())
                }
                FastPackPayload::MemoryGrid(m) => {
                    inner.memory_deck = build_memory_deck(&m.pairs, session_id);
                    Some("whoosh".into())
                }
                FastPackPayload::SpotlightStory(s) => {
                    s.scenes.first().and_then(|scene| scene.audio_cue.clone())
                }
                FastPackPayload::Board(_) => None,
            };
            let start_prompt = match &payload {
                FastPackPayload::ChoiceQuiz(q) if q.host_mode == "co_host" => {
                    Some(localized_quiz_start_prompt(q))
                }
                _ => None,
            };

            inner.last_brief = brief;
            inner.narration_summary = format!("Started {}.", payload.title());
            inner.snapshot = CanvasSessionSnapshot {
                active: true,
                stay_on: matches!(&payload, FastPackPayload::Board(d) if d.stay_on.unwrap_or(true)),
                render_state: "loading".into(),
                session_id,
                round_id: 1,
                tier: tier.to_string(),
                title: payload.title().to_string(),
                subtitle: payload.subtitle().to_string(),
                lang,
                rtl,
                template_kind: Some(payload.template_kind()),
                pack_id,
                pinned,
                html,
                payload: Some(payload),
                cameo,
                commands,
                score: 0,
                total_rounds,
                round_index: 0,
                feedback: String::new(),
                completed: false,
                repair_attempted: false,
                latest_ui_state: json!({ "action": "opened" }),
                pending_sfx: opening.into_iter().collect(),
                memory_revealed: Vec::new(),
                memory_matched: Vec::new(),
                hint_shown: false,
                ..Default::default()
            };
            (inner.snapshot.clone(), start_prompt)
        };
        let (snap, start_prompt) = snap;

        for cue in &snap.pending_sfx {
            sink.on_canvas_sfx(cue);
        }
        sink.on_canvas_state(snap.session_id, snap.round_id, snap.latest_ui_state.clone());
        if let Some(text) = start_prompt {
            sink.on_canvas_prompt(snap.session_id, snap.round_id, text, snap.summary_json());
        }
        Ok(snap)
    }

    fn activate_creative_html(
        &self,
        creative: CreativeCanvasPayload,
        wrapped_html: String,
        pack_id: Option<String>,
        pinned: bool,
        brief: String,
        job: Option<&str>,
    ) -> Result<CanvasSessionSnapshot, String> {
        let sink = self.voice_sink.read().unwrap().clone();
        let snap = {
            let mut inner = self.inner.lock().unwrap();
            if job.is_some() && inner.generating.as_deref() != job {
                return Err("superseded canvas generation".into());
            }
            inner.generating = None;
            inner.last_activity = Some(Instant::now());
            inner.next_session_id += 1;
            let session_id = inner.next_session_id;
            let lang = normalize_canvas_lang(&creative.lang).to_string();
            let rtl = lang == "he";
            inner.memory_deck.clear();
            inner.pending_bridge_commands.clear();
            inner.last_brief = brief;
            inner.narration_summary = creative.narration_summary.clone();
            inner.snapshot = CanvasSessionSnapshot {
                active: true,
                session_id,
                round_id: 1,
                tier: "creative_html".to_string(),
                render_state: "loading".into(),
                title: creative.title,
                subtitle: creative.narration_summary,
                lang,
                rtl,
                template_kind: None,
                pack_id,
                pinned,
                html: wrapped_html,
                payload: None,
                cameo: None,
                commands: creative.commands,
                score: 0,
                total_rounds: 0,
                round_index: 0,
                feedback: String::new(),
                completed: false,
                repair_attempted: false,
                latest_ui_state: json!({ "action": "opened" }),
                pending_sfx: vec!["whoosh".to_string()],
                memory_revealed: Vec::new(),
                memory_matched: Vec::new(),
                hint_shown: false,
                ..Default::default()
            };
            inner.snapshot.clone()
        };

        sink.on_canvas_sfx("whoosh");
        sink.on_canvas_state(snap.session_id, snap.round_id, snap.latest_ui_state.clone());
        Ok(snap)
    }
}

fn builtin_library_items(lang: &str) -> Vec<CanvasLibraryItem> {
    match lang {
        "he" => vec![
            CanvasLibraryItem {
                id: BUILTIN_GUESS_SOUND_ID.into(),
                title: "נחשו את הקול".into(),
                subtitle: "הקשיבו ואמרו שם או מספר".into(),
                tier: "builtin_template".into(),
                template_kind: "choice_quiz".into(),
                lang: "he".into(),
                badge: "לא מקוון".into(),
                pinned: true,
                builtin: true,
            },
            CanvasLibraryItem {
                id: BUILTIN_SOUND_MEMORY_ID.into(),
                title: "זיכרון קולות".into(),
                subtitle: "אמרו מספר קלף או לחצו כדי למצוא זוגות".into(),
                tier: "builtin_template".into(),
                template_kind: "memory_grid".into(),
                lang: "he".into(),
                badge: "לא מקוון".into(),
                pinned: true,
                builtin: true,
            },
            CanvasLibraryItem {
                id: BUILTIN_DUCK_STORY_ID.into(),
                title: "הרפתקת הברווזון".into(),
                subtitle: "סיפור אינטראקטיבי עם בחירות".into(),
                tier: "builtin_template".into(),
                template_kind: "spotlight_story".into(),
                lang: "he".into(),
                badge: "סיפור".into(),
                pinned: true,
                builtin: true,
            },
        ],
        "ru" => vec![
            CanvasLibraryItem {
                id: BUILTIN_GUESS_SOUND_ID.into(),
                title: "Угадай звук".into(),
                subtitle: "Послушай и назови ответ или номер".into(),
                tier: "builtin_template".into(),
                template_kind: "choice_quiz".into(),
                lang: "ru".into(),
                badge: "Офлайн".into(),
                pinned: true,
                builtin: true,
            },
            CanvasLibraryItem {
                id: BUILTIN_SOUND_MEMORY_ID.into(),
                title: "Звуковая память".into(),
                subtitle: "Назови номер или нажми на карточку".into(),
                tier: "builtin_template".into(),
                template_kind: "memory_grid".into(),
                lang: "ru".into(),
                badge: "Офлайн".into(),
                pinned: true,
                builtin: true,
            },
            CanvasLibraryItem {
                id: BUILTIN_DUCK_STORY_ID.into(),
                title: "Приключение утёнка".into(),
                subtitle: "Интерактивная сказка с выбором".into(),
                tier: "builtin_template".into(),
                template_kind: "spotlight_story".into(),
                lang: "ru".into(),
                badge: "Сказка".into(),
                pinned: true,
                builtin: true,
            },
        ],
        _ => vec![
            CanvasLibraryItem {
                id: BUILTIN_GUESS_SOUND_ID.into(),
                title: "Guess the Sound".into(),
                subtitle: "Listen and say a name or number".into(),
                tier: "builtin_template".into(),
                template_kind: "choice_quiz".into(),
                lang: "en".into(),
                badge: "Offline".into(),
                pinned: true,
                builtin: true,
            },
            CanvasLibraryItem {
                id: BUILTIN_SOUND_MEMORY_ID.into(),
                title: "Sound Memory".into(),
                subtitle: "Say a card number or tap to find pairs".into(),
                tier: "builtin_template".into(),
                template_kind: "memory_grid".into(),
                lang: "en".into(),
                badge: "Offline".into(),
                pinned: true,
                builtin: true,
            },
            CanvasLibraryItem {
                id: BUILTIN_DUCK_STORY_ID.into(),
                title: "Little Duck's Story".into(),
                subtitle: "Interactive choose-your-path tale".into(),
                tier: "builtin_template".into(),
                template_kind: "spotlight_story".into(),
                lang: "en".into(),
                badge: "Story".into(),
                pinned: true,
                builtin: true,
            },
        ],
    }
}

fn asks_for_animals(brief: &str) -> bool {
    crate::pack_index::normalize_exact_phrase(brief)
        .split_whitespace()
        .any(|word| {
            matches!(
                word,
                "animal" | "animals" | "חיה" | "חיות" | "зверей" | "зверя"
            ) || word.starts_with("животн")
        })
}

pub(crate) fn match_builtin_shortcut(brief: &str) -> Option<&'static str> {
    // Match the entire title after an optional launch request. In particular,
    // “play animal sounds” is a media request without a quiz or game noun.
    if brief.len() > 384 {
        return None;
    }
    let lower = brief
        .trim()
        .trim_end_matches(['.', '!', '?'])
        .to_lowercase()
        .replace('’', "'")
        .replace('ё', "е");
    let request = lower.strip_prefix("please ").unwrap_or(&lower);
    let request = request.strip_suffix(" please").unwrap_or(request);
    let title = [
        "let's play ",
        "lets play ",
        "play ",
        "open ",
        "start ",
        "tell me ",
        "בוא נשחק ב",
        "בוא נשחק ",
        "בואו נשחק ב",
        "בואו נשחק ",
        "ספר לי את ",
        "תפתח ",
        "פתח ",
        "давай сыграем в ",
        "давай поиграем в ",
        "поиграем в ",
        "сыграем в ",
        "открой ",
        "запусти ",
        "расскажи ",
    ]
    .iter()
    .find_map(|prefix| request.strip_prefix(prefix))
    .unwrap_or(request);
    let title = ["a ", "an ", "the "]
        .iter()
        .find_map(|p| title.strip_prefix(p))
        .unwrap_or(title)
        .trim_matches([' ', '"', '«', '»', '“', '”']);
    match title {
        "guess-sound"
        | "guess_sound"
        | "guess the sound"
        | "guess the sound game"
        | "sound quiz"
        | "animal quiz"
        | "animal sound quiz"
        | "animal sounds quiz"
        | "animal sound game"
        | "animal sounds game"
        | "guess the animal sound"
        | "guess the animal sounds"
        | "guess the animal by its sound"
        | "נחשו את הקול"
        | "נחש את הקול"
        | "משחק נחשו את הקול"
        | "משחק נחש את הקול"
        | "חידון צלילים"
        | "חידון קולות"
        | "חידון חיות"
        | "חידון קולות חיות"
        | "חידון קולות החיות"
        | "חידון קולות של חיות"
        | "משחק קולות חיות"
        | "משחק קולות החיות"
        | "משחק קולות של חיות"
        | "נחשו את קולות החיות"
        | "נחש את החיה לפי הקול"
        | "угадай звук"
        | "угадай звуки"
        | "угадай животное по звуку"
        | "угадай звуки животных"
        | "игра звуки животных"
        | "игру звуки животных"
        | "викторина звуки животных"
        | "викторина о звуках животных"
        | "звуковая викторина" => Some(BUILTIN_GUESS_SOUND_ID),
        "sound-memory"
        | "sound_memory"
        | "sound memory"
        | "sound memory game"
        | "memory game"
        | "זיכרון קולות"
        | "משחק זיכרון קולות"
        | "זכרון קולות"
        | "משחק זיכרון"
        | "משחק זכרון"
        | "звуковая память"
        | "игра звуковая память"
        | "игра на память" => Some(BUILTIN_SOUND_MEMORY_ID),
        "duck-story"
        | "duck_story"
        | "duck story"
        | "little duck story"
        | "little duck's story"
        | "little duck's adventure"
        | "הרפתקת הברווזון"
        | "הרפתקת הברווזון הקטן"
        | "приключение утенка"
        | "приключение маленького утенка" => Some(BUILTIN_DUCK_STORY_ID),
        _ => None,
    }
}

fn build_memory_deck(pairs: &[MemoryPair], seed: u64) -> Vec<MemoryCardSlot> {
    let mut deck = Vec::with_capacity(pairs.len() * 2);
    for pair in pairs {
        for _ in 0..2 {
            deck.push(MemoryCardSlot {
                pair_id: pair.id.clone(),
                label: pair.label.clone(),
                audio_cue: pair.audio_cue.clone(),
            });
        }
    }
    let mut s = seed.wrapping_mul(6364136223846793005).wrapping_add(17);
    for j in (1..deck.len()).rev() {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let k = ((s >> 33) as usize) % (j + 1);
        deck.swap(j, k);
    }
    deck
}

fn card_index(args: &Value) -> Option<usize> {
    if args.get("label").is_some() || args.get("choice_id").is_some() {
        return None;
    }
    let index = args
        .get("index")
        .map(|v| v.as_u64().and_then(|i| usize::try_from(i).ok()));
    let numeric_id = args
        .get("id")
        .map(|v| v.as_str().and_then(|id| id.parse::<usize>().ok()));
    match (index, numeric_id) {
        (Some(i), Some(j)) if i == j => i,
        (Some(i), None) | (None, Some(i)) => i,
        _ => None,
    }
}

fn choice_index<'a>(
    options: impl Iterator<Item = (&'a str, &'a str)> + Clone + ExactSizeIterator,
    args: &Value,
) -> Result<usize, String> {
    let mut selected = None;
    if let Some(value) = args.get("index") {
        selected = Some(
            value
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|i| *i < options.len())
                .ok_or("choice index out of bounds")?,
        );
    }
    for field in ["id", "choice_id", "label"] {
        let Some(value) = args.get(field) else {
            continue;
        };
        let text = value.as_str().ok_or("invalid choice")?;
        // Numeric tap arguments can contain both the string and integer form.
        if field != "label" && selected.is_some_and(|i| text == i.to_string()) {
            continue;
        }
        let id = (field != "label")
            .then(|| {
                options
                    .clone()
                    .position(|(id, _)| id.eq_ignore_ascii_case(text))
            })
            .flatten();
        let i = if let Some(i) = id {
            i
        } else {
            let mut matches = options
                .clone()
                .enumerate()
                .filter(|(_, (_, label))| label.to_lowercase() == text.to_lowercase());
            let (i, _) = matches.next().ok_or("choice not found in current round")?;
            if matches.next().is_some() {
                return Err("ambiguous choice".into());
            }
            i
        };
        if selected.is_some_and(|n| n != i) {
            return Err("conflicting choice selectors".into());
        }
        selected = Some(i);
    }
    selected.ok_or_else(|| "missing choice".into())
}

fn localized_correct_feedback(lang: &str) -> String {
    match lang {
        "he" => "כל הכבוד!".into(),
        "ru" => "Молодец!".into(),
        _ => "Great job!".into(),
    }
}

fn localized_retry_feedback(lang: &str) -> String {
    match lang {
        "he" => "כמעט! נסו עוד אחד.".into(),
        "ru" => "Почти! Попробуй ещё раз.".into(),
        _ => "Nice try! Pick another one.".into(),
    }
}

fn localized_done_feedback(lang: &str) -> String {
    match lang {
        "he" => "כל הכבוד! סיימתם!".into(),
        "ru" => "Ура! Всё готово!".into(),
        _ => "All done! Awesome job!".into(),
    }
}

fn localized_quiz_start_prompt(quiz: &ChoiceQuizPack) -> String {
    let is_notes = quiz
        .rounds
        .first()
        .and_then(|r| r.audio_cue.as_deref())
        .is_some_and(|cue| cue.starts_with("notes:"));
    if is_notes {
        match quiz.lang.as_str() {
            "he" => "בואו נשחק! הקשיבו טוב לצלילים ובחרו את המנגינה המתאימה.".into(),
            "ru" => "Давай сыграем! Слушай внимательно ноты и выбери подходящую мелодию.".into(),
            _ => "Let's play! Listen closely to the notes and pick the matching tune.".into(),
        }
    } else {
        match quiz.lang.as_str() {
            "he" => "בואו נשחק! הקשיבו טוב לקול ונסו לנחש מי זה.".into(),
            "ru" => "Давай сыграем! Слушай внимательно звук и угадай, кто это.".into(),
            _ => "Let's play! Listen closely to the sound and guess who it is.".into(),
        }
    }
}

fn localized_quiz_wrong_prompt(lang: &str, wrong_label: &str) -> String {
    match lang {
        "he" => format!(
            "ניסיון יפה! זה לא {wrong_label}. נסו עוד תשובה, או בקשו רמז או לשמוע שוב!"
        ),
        "ru" => format!(
            "Хорошая попытка! Это не {wrong_label}. Попробуй другой ответ, попроси подсказку или послушай ещё раз!"
        ),
        _ => format!(
            "Good try! That's not {wrong_label}. Pick another one, or ask me for a hint or to play it again!"
        ),
    }
}

fn localized_quiz_mid_correct_prompt(lang: &str, answer_label: &str) -> String {
    match lang {
        "he" => format!("נכון! זה היה {answer_label}! מוכנים לקול המסתורי הבא? הקשיבו טוב!"),
        "ru" => {
            format!("Верно! Это {answer_label}! Готовы к следующему загадочному звуку? Слушай внимательно!")
        }
        _ => format!(
            "Yes! That was {answer_label}! Ready for the next mystery sound? Listen closely!"
        ),
    }
}

fn localized_quiz_complete_prompt(
    lang: &str,
    final_answer_label: Option<&str>,
    done_feedback: &str,
    score: u32,
    total_rounds: u32,
) -> String {
    match (lang, final_answer_label) {
        ("he", Some(ans)) => format!(
            "נכון, {ans}! {done_feedback} עניתם נכון על {score} מתוך {total_rounds}! רוצים לשחק עוד פעם?"
        ),
        ("he", None) => {
            format!("{done_feedback} עניתם נכון על {score} מתוך {total_rounds}! רוצים לשחק עוד פעם?")
        }
        ("ru", Some(ans)) => format!(
            "Верно, {ans}! {done_feedback} Ты угадал {score} из {total_rounds}! Сыграем ещё раз?"
        ),
        ("ru", None) => {
            format!("{done_feedback} Ты угадал {score} из {total_rounds}! Сыграем ещё раз?")
        }
        (_, Some(ans)) => format!(
            "Yes, {ans}! {done_feedback} You got {score} out of {total_rounds}! Want to play again?"
        ),
        (_, None) => {
            format!("{done_feedback} You got {score} out of {total_rounds}! Want to play again?")
        }
    }
}

fn slugify_pack_id(title: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
        if slug.len() >= 40 {
            break;
        }
    }
    let trimmed = slug.trim_matches('-');
    let base = if trimmed.is_empty() { "pack" } else { trimmed };
    let suffix = &uuid::Uuid::new_v4().simple().to_string()[..6];
    format!("{base}-{suffix}")
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn canvas_tool_err(msg: impl Into<String>) -> AdkError {
    let text = msg.into();
    let (category, code) = if text.contains("quack.focus.sleep_locked") {
        (ErrorCategory::Forbidden, "quack.focus.sleep_locked")
    } else if text.contains("quack.policy.family_unsafe") {
        (ErrorCategory::Forbidden, "quack.policy.family_unsafe")
    } else if let Some(f) = crate::sounds_pipeline::SoundCreateFailure::from_job_error(&text) {
        (ErrorCategory::InvalidInput, f.code())
    } else if text.contains("not found") {
        (ErrorCategory::NotFound, "quack.canvas.not_found")
    } else {
        (ErrorCategory::InvalidInput, "quack.canvas.invalid_input")
    };
    AdkError::new(ErrorComponent::Tool, category, code, text)
}

struct CanvasSchemaTool {
    inner: FunctionTool,
    schema: Value,
}

#[async_trait]
impl Tool for CanvasSchemaTool {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn description(&self) -> &str {
        self.inner.description()
    }
    fn parameters_schema(&self) -> Option<Value> {
        Some(self.schema.clone())
    }
    fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }
    fn is_concurrency_safe(&self) -> bool {
        self.inner.is_concurrency_safe()
    }
    async fn execute(
        &self,
        ctx: Arc<dyn adk_core::ToolContext>,
        args: Value,
    ) -> adk_core::Result<Value> {
        self.inner.execute(ctx, args).await
    }
}

trait CanvasFunctionToolSchemaExt {
    fn with_parameters_schema_value(self, schema: Value) -> CanvasSchemaTool;
}

impl CanvasFunctionToolSchemaExt for FunctionTool {
    fn with_parameters_schema_value(self, schema: Value) -> CanvasSchemaTool {
        CanvasSchemaTool { inner: self, schema }
    }
}

/// Build the 5 canonical `canvas.*` tools (`canvas.list`, `canvas.show`, `canvas.interact`,
/// `canvas.save`, `canvas.close`) ready for `QuackRuntime` registration.
pub fn canvas_tools(service: Arc<CanvasService>) -> Vec<Arc<dyn Tool>> {
    let mut tools: Vec<Arc<dyn Tool>> = Vec::with_capacity(5);

    // 1. canvas.list
    {
        let svc = Arc::clone(&service);
        tools.push(Arc::new(
            FunctionTool::new(
                "canvas.list",
                "List built-in offline mini-games and saved Canvas Packs (supports EN/HE/RU FTS5 search).",
                move |_tctx, args| {
                    let svc = Arc::clone(&svc);
                    async move {
                        let query = args.get("query").and_then(Value::as_str);
                        let lang = args.get("lang").and_then(Value::as_str).unwrap_or("en");
                        let limit = args
                            .get("limit")
                            .and_then(Value::as_u64)
                            .unwrap_or(24)
                            .clamp(1, 100) as usize;
                        let items = svc
                            .list_library(query, lang, limit)
                            .map_err(canvas_tool_err)?;
                        Ok(json!({
                            "items": items,
                            "active": svc.snapshot().active,
                        }))
                    }
                },
            )
            .with_read_only(true)
            .with_concurrency_safe(true)
            .with_parameters_schema_value(json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Optional FTS5 search query across EN/HE/RU packs." },
                    "lang": { "type": "string", "enum": ["en", "he", "ru"], "description": "Preferred UI language." },
                    "limit": { "type": "integer", "description": "Max saved packs to return (1-100)." }
                }
            })),
        ));
    }

    // 2. canvas.show
    {
        let svc = Arc::clone(&service);
        tools.push(Arc::new(
            FunctionTool::new(
                "canvas.show",
                "Open a built-in game or saved activity, compose a reference board, or create a custom visualization.",
                move |_tctx, args| {
                    let svc = Arc::clone(&svc);
                    async move {
                        let has_non_empty = |k: &str| {
                            args.get(k).is_some_and(|v| match v {
                                Value::Null => false,
                                Value::String(s) => !s.trim().is_empty(),
                                _ => true,
                            })
                        };
                        let non_empty_str = |k: &str| {
                            args.get(k)
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                        };
                        let picture_mode = match args.get("tier").and_then(Value::as_str) {
                            Some("photo") => Some(picture::PictureMode::Photo),
                            Some("image") => Some(picture::PictureMode::Drawing),
                            _ => None,
                        };
                        if let Some(mode) = picture_mode {
                            if ["pack_id", "template_kind", "template", "cameo_character_id", "character_id"]
                                .iter()
                                .any(|k| has_non_empty(k))
                                || args["creative"] == true
                                || args["update_current"] == true
                            {
                                return Err(canvas_tool_err("conflicting picture and document request"));
                            }
                            return svc
                                .show_picture_with_mode(
                                    args["brief"].as_str().unwrap_or_default(),
                                    non_empty_str("lang").unwrap_or("en"),
                                    mode,
                                    args["wait"].as_bool().unwrap_or(false),
                                )
                                .await
                                .map_err(canvas_tool_err);
                        }
                        let template_kind = non_empty_str("template_kind")
                            .or_else(|| non_empty_str("template"))
                            .map(|s| {
                                TemplateKind::parse(s).ok_or_else(|| {
                                    canvas_tool_err(format!("unknown template_kind '{s}'"))
                                })
                            })
                            .transpose()?;
                        let req = CanvasShowRequest {
                            pack_id: non_empty_str("pack_id").map(str::to_string),
                            brief: args
                                .get("brief")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                            template_kind,
                            lang: non_empty_str("lang").map(str::to_string),
                            age_band: non_empty_str("age_band").map(str::to_string),
                            character_id: non_empty_str("character_id").map(str::to_string),
                            cameo_character_id: non_empty_str("cameo_character_id").map(str::to_string),
                            creative: args
                                .get("creative")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            update_current: args
                                .get("update_current")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            force_new: args
                                .get("force_new")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            wait: args.get("wait").and_then(Value::as_bool).unwrap_or(false),
                        };
                        svc.show(req).await.map_err(canvas_tool_err)
                    }
                },
            )
            .with_parameters_schema_value(json!({
                "type": "object",
                "properties": {
                    "pack_id": { "type": "string", "description": "Built-in ID (builtin-guess-sound, builtin-sound-memory, builtin-duck-story) or saved pack ID." },
                    "brief": { "type": "string", "description": "Topic or creative brief when generating a new activity or canvas." },
                    "tier": { "type": "string", "enum": ["auto", "template", "creative", "photo", "image"], "description": "Use photo for a real-world photo lookup or image to draw a custom picture." },
                    "template_kind": { "type": "string", "enum": ["choice_quiz", "memory_grid", "spotlight_story","board"], "description": "Fast-Path template kind." },
                    "lang": { "type": "string", "enum": ["en", "he", "ru"], "description": "Activity language." },
                    "age_band": { "type": "string", "enum": ["toddler", "early", "older"], "description": "Kid difficulty level." },
                    "cameo_character_id": { "type": "string", "description": "An enabled Character Pack ID or exact display name explicitly invited into builtin-duck-story. The current assistant narrates." },
                    "creative": { "type": "boolean", "description": "Use Tier 2 Creative HTML generation instead of a Fast-Path template." },
                    "update_current": { "type": "boolean", "description": "Edit creative HTML or supply a single JSON board patch in brief." },
                    "force_new": { "type": "boolean", "description": "Bypass FTS5 cache and generate a fresh pack." },
                    "wait": { "type": "boolean", "description": "Wait synchronously for generation completion (CLI/tests)." }
                }
            })),
        ));
    }

    // 3. canvas.interact
    {
        let svc = Arc::clone(&service);
        tools.push(Arc::new(
            FunctionTool::new(
                "canvas.interact",
                "Send an interactive command to the active Canvas or mini-game with monotonic round_id fencing.",
                move |tctx, args| {
                    let svc = Arc::clone(&svc);
                    async move {
                        let command = args
                            .get("command")
                            .and_then(Value::as_str)
                            .ok_or_else(|| canvas_tool_err("canvas.interact requires command"))?;
                        let round_id = args.get("round_id").and_then(Value::as_u64);
                        let cmd_args = args.get("args").cloned().unwrap_or_else(|| json!({}));
                        if let Some(session) = args.get("session_id").filter(|v| !v.is_null()) {
                            if args.get("board_session").is_some_and(|v| !v.is_null()) {
                                return Err(canvas_tool_err("conflicting canvas sessions"));
                            }
                            return svc.game_event(
                                session.as_u64().ok_or_else(|| canvas_tool_err("invalid game session"))?,
                                round_id.ok_or_else(|| canvas_tool_err("missing game revision"))?,
                                command, cmd_args,
                            ).map_err(canvas_tool_err);
                        }
                        if let Some(session)=args.get("board_session").and_then(Value::as_u64) {
                            if !tctx.user_scopes().iter().any(|scope|scope=="family:touch") {
                                return Err(canvas_tool_err("board events require local touch"));
                            }
                            return svc.board_event(session,round_id.ok_or_else(||canvas_tool_err("missing board revision"))?,command,cmd_args).map_err(canvas_tool_err);
                        }
                        if matches!(command,"check"|"uncheck") && tctx.user_scopes().iter().any(|scope|scope=="family:voice") {
                            let id=cmd_args.get("id").or_else(||cmd_args.get("value"));
                            return svc.interact("check",json!({"id":id,"checked":command=="check"}),round_id).map_err(canvas_tool_err);
                        }
                        // Check under the same lock as the mutation. A touch can
                        // replace a board with a game while a tool call is pending.
                        svc.interact_for_session(command, cmd_args, round_id, Some(PresentedSession::NonGame))
                            .map_err(canvas_tool_err)
                    }
                },
            )
            .with_parameters_schema_value(json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Command name (e.g. select_answer, next_round, show_hint, replay_sound, flip_card, hint_pair, choose_branch, advance, restart)." },
                    "session_id": { "type": "integer", "description": "Displayed game session ID. Send with round_id for a game action." },
                    "round_id": { "type": "integer", "description": "Displayed revision, required with a game session ID." },
                    "args": {
                        "type": "object",
                        "description": "Optional command parameters.",
                        "properties": {
                            "id": { "type": "string", "description": "Quiz or story choice ID." },
                            "choice_id": { "type": "string", "description": "Quiz or story choice ID." },
                            "index": { "type": "integer", "description": "Zero-based option or card index." },
                            "target": { "type": "string", "description": "Optional target element or group." },
                            "value": { "type": "string", "description": "Optional parameter value." },
                            "label": { "type": "string", "description": "Optional label hint." }
                        }
                    }
                },
                "required": ["command"]
            })),
        ));
    }

    // 4. canvas.save
    {
        let svc = Arc::clone(&service);
        tools.push(Arc::new(
            FunctionTool::new(
                "canvas.save",
                "Save or pin the active Canvas as an offline SQLite FTS5 Canvas Pack, or toggle pin on an existing pack.",
                move |_tctx, args| {
                    let svc = Arc::clone(&svc);
                    async move {
                        let pinned = args.get("pinned").and_then(Value::as_bool);
                        if let Some(pid) = args.get("pack_id").and_then(Value::as_str) {
                            let rec = svc
                                .toggle_pin(pid, pinned.unwrap_or(true))
                                .map_err(canvas_tool_err)?;
                            return Ok(json!({ "saved": true, "pack": rec }));
                        }
                        let title = args.get("title").and_then(Value::as_str);
                        let tags = args.get("tags").and_then(Value::as_str);
                        let rec = svc
                            .save_active_pack(title, pinned, tags)
                            .map_err(canvas_tool_err)?;
                        Ok(json!({ "saved": true, "pack": rec }))
                    }
                },
            )
            .with_parameters_schema_value(json!({
                "type": "object",
                "properties": {
                    "pack_id": { "type": "string", "description": "Optional existing saved pack ID to pin or unpin." },
                    "title": { "type": "string", "description": "Optional title override when saving the active canvas." },
                    "tags": { "type": "string", "description": "Optional searchable tags (EN/HE/RU)." },
                    "pinned": { "type": "boolean", "description": "Pin state (defaults to true)." }
                }
            })),
        ));
    }

    // 5. canvas.close
    {
        let svc = Arc::clone(&service);
        tools.push(Arc::new(
            FunctionTool::new(
                "canvas.close",
                "Close the active Canvas stage, cancel pending generation jobs, and free idle memory.",
                move |_tctx, _args| {
                    let svc = Arc::clone(&svc);
                    async move { Ok(svc.close()) }
                },
            )
            .with_parameters_schema_value(json!({
                "type": "object",
                "properties": {}
            })),
        ));
    }

    tools
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::policy::{CallerPrincipal, QuackToolContext};

    pub(super) fn make_service() -> (
        tempfile::TempDir,
        Arc<CanvasService>,
        Arc<RecordingCanvasVoiceSink>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("canvas_packs.db");
        let packs_dir = dir.path().join("canvas_packs");
        let index = Arc::new(CanvasPackIndex::open(&db_path, packs_dir).unwrap());
        let sounds = Arc::new(PackIndex::open_in_memory().unwrap());
        let jobs = Arc::new(JobRegistry::new());
        let svc = Arc::new(CanvasService::new(index, sounds, jobs));
        let sink = Arc::new(RecordingCanvasVoiceSink::default());
        svc.set_voice_sink(sink.clone());
        (dir, svc, sink)
    }

    // Synthetic fixtures only. Exercise the same index, manifest and audio
    // container checks used at launch without touching a player or device.
    pub(crate) fn install_sounds(root: &Path, svc: &CanvasService) {
        let packs = root.join("packs");
        let jpg = crate::sounds_pipeline::encode_solid_jpeg(16, 16, [22, 33, 44], 80).unwrap();
        for (id, en, he, ru) in [
            ("duck", "Duck", "ברווז", "Утка"),
            ("lion", "Lion", "אריה", "Лев"),
            ("cat", "Cat", "חתול", "Кот"),
            ("dog", "Dog", "כלב", "Собака"),
            ("car", "Car", "מכונית", "Машина"),
            ("empty", "Silent", "שקט", "Тишина"),
            ("absent", "Missing", "חסר", "Нет"),
        ] {
            let dir = packs.join(id);
            fs::create_dir_all(&dir).unwrap();
            let category = if id == "car" { "vehicles" } else { "animals" };
            fs::write(dir.join("visual.jpg"), &jpg).unwrap();
            fs::write(dir.join("thumb.jpg"), &jpg).unwrap();
            let wav = crate::sounds_pipeline::encode_pcm16_wav(&[400; 1600], 16_000, 1);
            fs::write(
                dir.join("audio.wav"),
                if id == "empty" { &[][..] } else { &wav[..] },
            )
            .unwrap();
            fs::write(
                dir.join("pack.toml"),
                format!(
                    r#"
canonical_id = "{id}"
category = "{category}"
thumb = "thumb.jpg"
[titles]
en = "{en}"
he = "{he}"
ru = "{ru}"
[[photos]]
file = "visual.jpg"
[[takes]]
file = "audio.wav"
duration_ms = 100
"#
                ),
            )
            .unwrap();
        }
        let sounds = crate::state::SoundsCatalog::empty();
        svc.sounds_index.sync_disk_packs(&packs, &sounds).unwrap();
        fs::remove_file(packs.join("absent/audio.wav")).unwrap();
    }

    fn presented(svc: &CanvasService) -> CanvasSessionSnapshot {
        let (sid, rid, ..) = svc.presentation_key();
        svc.set_render_state(sid, rid, "native");
        assert_eq!(svc.game_revision(), Some((sid, rid)));
        svc.snapshot()
    }

    fn say(svc: &CanvasService, words: &str) -> Value {
        let s = presented(svc);
        let (cmd, args) = s
            .resolve_spoken_choice(words)
            .unwrap_or_else(|| panic!("unresolved {words}"));
        let result = svc.game_event(s.session_id, s.round_id, cmd, args).unwrap();
        if cmd == "close" {
            let state = svc.snapshot();
            assert!(!state.active);
            assert_eq!((state.session_id, state.round_id), (0, 0));
        } else {
            assert_eq!(svc.snapshot().round_id, s.round_id + 1, "{words}");
        }
        assert!(svc.game_revision().is_none());
        result
    }

    #[tokio::test]
    async fn animal_sound_game_requires_real_local_animals_and_uses_their_translated_names() {
        for (lang, brief, unavailable, names) in [
            (
                "en",
                "Let's play the animal sounds game!",
                "two",
                ["Cat", "Dog", "Duck", "Lion"],
            ),
            (
                "he",
                "בוא נשחק במשחק קולות החיות",
                "שני",
                ["חתול", "כלב", "ברווז", "אריה"],
            ),
            (
                "ru",
                "Давай сыграем в угадай животное по звуку",
                "два",
                ["Кот", "Собака", "Утка", "Лев"],
            ),
        ] {
            let (root, svc, _) = make_service();
            let request = || CanvasShowRequest {
                brief: Some(brief.into()),
                lang: Some(lang.into()),
                ..Default::default()
            };
            assert_eq!(match_builtin_shortcut(brief), Some(BUILTIN_GUESS_SOUND_ID));
            assert!(svc.show(request()).await.unwrap_err().contains(unavailable));
            assert!(!svc.snapshot().active);
            install_sounds(root.path(), &svc);
            let mut previous = None;
            for _ in 0..5 {
                assert_eq!(svc.show(request()).await.unwrap()["cached"], true);
                let s = presented(&svc);
                let Some(FastPackPayload::ChoiceQuiz(q)) = s.payload.as_ref() else {
                    panic!("no quiz")
                };
                assert_eq!(q.rounds.len(), 4);
                let opening = sound_opening(q).unwrap();
                if let Some((id, slot)) = previous {
                    assert_ne!(opening.0, id);
                    assert_ne!(opening.1, slot);
                }
                previous = Some(opening);
                let mut positions = std::collections::HashSet::new();
                for round in &q.rounds {
                    assert_eq!(
                        round.audio_cue,
                        Some(format!("sound:{}", round.correct_choice_id))
                    );
                    assert_eq!(round.choices.len(), 4);
                    assert!(
                        round
                            .choices
                            .iter()
                            .all(|c| names.contains(&c.label.as_str()))
                    );
                    assert!(
                        positions.insert(
                            round
                                .choices
                                .iter()
                                .position(|c| c.id == round.correct_choice_id)
                                .unwrap()
                        )
                    );
                }
                let first = &q.rounds[0];
                assert_eq!(
                    svc.take_display_frame().pending_sfx,
                    [first.audio_cue.clone().unwrap()]
                );
                for (i, c) in first.choices.iter().enumerate() {
                    let target = Some(("select_answer", json!({"index":i})));
                    assert_eq!(s.resolve_spoken_choice(&c.label), target);
                    assert_eq!(s.resolve_spoken_choice(&(i + 1).to_string()), target);
                }
                assert_eq!(s.summary_json()["choices"].as_array().unwrap().len(), 4);
                assert!(!s.summary_json().to_string().contains("sound:"));
            }
            // Leave just one valid animal. A real vehicle and invalid animal
            // rows must not accidentally keep an animal-only quiz available.
            for id in ["cat", "dog", "lion"] {
                fs::remove_file(root.path().join("packs").join(id).join("audio.wav")).unwrap();
            }
            let mut named = request();
            named.pack_id = Some(BUILTIN_GUESS_SOUND_ID.into());
            let old = svc.presentation_key();
            assert!(svc.show(named).await.unwrap_err().contains(unavailable));
            assert_eq!(svc.presentation_key(), old);
        }
    }

    #[test]
    fn game_clues_and_actions_follow_the_displayed_round_and_never_return_the_sound_id() {
        let (root, svc, _) = make_service();
        install_sounds(root.path(), &svc);
        let start = svc
            .open_builtin_or_pack(BUILTIN_GUESS_SOUND_ID, "en", None)
            .unwrap();
        assert!(start.resolve_spoken_choice("one").is_none());
        let Some(FastPackPayload::ChoiceQuiz(q)) = &start.payload else {
            panic!()
        };
        let cue = |i: usize| vec![q.rounds[i].audio_cue.clone().unwrap()];
        assert_eq!(svc.take_display_frame().pending_sfx, cue(0));
        let s = presented(&svc);
        assert!(
            svc.game_event(
                s.session_id + 1,
                s.round_id,
                "select_answer",
                json!({"index":0})
            )
            .is_err()
        );
        assert!(
            svc.board_event(s.session_id, s.round_id, "close", json!({}))
                .is_err()
        );
        assert!(
            svc.game_event(s.session_id, s.round_id, "close", json!({}))
                .is_err()
        );
        let replay = say(&svc, "השמע שוב");
        assert!(!replay.to_string().contains("sound:"));
        assert_eq!(svc.take_display_frame().pending_sfx, cue(0));
        assert!(svc.take_display_frame().pending_sfx.is_empty());
        presented(&svc);
        let stale = svc
            .game_event(
                s.session_id,
                s.round_id,
                "select_answer",
                json!({"index":0}),
            )
            .unwrap();
        assert_eq!(stale["status"], "stale_round");
        assert_eq!(say(&svc, "подсказка")["status"], "hint_shown");
        assert_eq!(svc.snapshot().feedback, q.rounds[0].hint);
        let wrong = q.rounds[0]
            .choices
            .iter()
            .position(|c| c.id != q.rounds[0].correct_choice_id)
            .unwrap();
        assert_eq!(say(&svc, &(wrong + 1).to_string())["status"], "try_again");
        assert_eq!(svc.snapshot().round_index, 0);
        assert_eq!(say(&svc, "next question")["status"], "advanced");
        assert_eq!(svc.take_display_frame().pending_sfx, cue(1));
        assert!(!svc.snapshot().hint_shown);
        assert_eq!(svc.snapshot().score, 0);
        let label = q.rounds[1]
            .choices
            .iter()
            .find(|c| c.id == q.rounds[1].correct_choice_id)
            .unwrap()
            .label
            .clone();
        assert_eq!(say(&svc, &label)["status"], "correct");
        assert_eq!(svc.take_display_frame().pending_sfx, cue(2));
        say(&svc, "דלג");
        assert_eq!(svc.take_display_frame().pending_sfx, cue(3));
        say(&svc, "дальше");
        let done = presented(&svc);
        assert!(done.completed);
        assert_eq!(
            done.resolve_spoken_choice("play again").unwrap().0,
            "restart"
        );
        assert_eq!(done.resolve_spoken_choice("1").unwrap().0, "restart");
        for (yes, no) in [("Yes!", "No"), ("כן", "לא"), ("Да", "Нет")] {
            assert_eq!(done.resolve_spoken_choice(yes).unwrap().0, "restart");
            assert_eq!(done.resolve_spoken_choice(no).unwrap().0, "close");
        }
        assert_eq!(done.resolve_spoken_choice("done").unwrap().0, "close");
        assert!(done.resolve_spoken_choice("3").is_none());
        assert!(done.resolve_spoken_choice("replay the sound").is_none());
        assert_eq!(done.summary_json()["choices"][1]["label"], "Done");
        assert_eq!(
            svc.game_event(done.session_id, done.round_id, "next_round", json!({}))
                .unwrap()["status"],
            "already_completed"
        );
        assert!(svc.take_display_frame().pending_sfx.is_empty());
        svc.game_event(done.session_id, done.round_id, "restart", json!({}))
            .unwrap();
        let restarted = presented(&svc);
        let Some(FastPackPayload::ChoiceQuiz(redeal)) = &restarted.payload else {
            panic!()
        };
        assert_ne!(
            sound_opening(q).unwrap().0,
            sound_opening(redeal).unwrap().0
        );
        assert_ne!(
            sound_opening(q).unwrap().1,
            sound_opening(redeal).unwrap().1
        );
        assert_eq!(
            svc.take_display_frame().pending_sfx,
            [redeal.rounds[0].audio_cue.clone().unwrap()]
        );
        assert_eq!((restarted.score, restarted.round_index), (0, 0));
        svc.open_builtin_or_pack(BUILTIN_GUESS_SOUND_ID, "en", None)
            .unwrap();
        let fresh = presented(&svc);
        assert_eq!(fresh.round_id, s.round_id);
        assert!(
            svc.game_event(s.session_id, s.round_id, "next_round", json!({}))
                .is_err()
        );
    }

    #[test]
    fn game_memory_uses_original_numbers_and_hides_the_deck_even_after_a_hint() {
        let (_dir, svc, _) = make_service();
        svc.open_builtin_or_pack(BUILTIN_SOUND_MEMORY_ID, "he", None)
            .unwrap();
        let s = presented(&svc);
        let deck = svc.inner.lock().unwrap().memory_deck.clone();
        let other = deck
            .iter()
            .position(|c| c.pair_id != deck[0].pair_id)
            .unwrap();
        let twin = (1..deck.len())
            .find(|&i| deck[i].pair_id == deck[0].pair_id)
            .unwrap();
        let faces = || {
            let (session, round, ..) = svc.presentation_key();
            svc.memory_deck_cards(session, round).unwrap()
        };
        let initial = svc.presentation_key();
        assert!(
            faces()
                .iter()
                .all(|(_, id, label)| id.is_empty() && label.is_empty())
        );
        assert!(s.resolve_spoken_choice(&deck[0].label).is_none());
        assert!(s.resolve_spoken_choice("replay").is_none());
        assert!(
            svc.interact("flip_card", json!({"id":deck[0].pair_id}), None)
                .is_err()
        );
        let hint = say(&svc, "רמז");
        assert!(hint.get("indices").is_none() && hint.get("label").is_none());
        assert!(!hint.to_string().contains(&deck[0].label));
        assert_eq!(say(&svc, "הקלף הראשון")["index"], 0);
        let open = presented(&svc);
        assert!(open.resolve_spoken_choice("first").is_none());
        assert_eq!(open.summary_json()["choices"][0]["number"], 2);
        assert_eq!(faces()[0].2, deck[0].label);
        assert!(svc.memory_deck_cards(initial.0, initial.1).is_none());
        assert_eq!(say(&svc, "ещё раз")["status"], "replayed");
        assert_eq!(
            svc.take_display_frame().pending_sfx,
            [deck[0].audio_cue.clone().unwrap()]
        );
        let mismatch = say(&svc, &format!("card {}", other + 1));
        assert_eq!(mismatch["status"], "mismatch");
        assert_eq!(svc.snapshot().memory_revealed, vec![0, other]);
        assert!(
            svc.interact("flip_card", json!({"index":999}), None)
                .is_err()
        );
        assert_eq!(svc.snapshot().memory_revealed, vec![0, other]);
        assert_eq!(say(&svc, "номер один")["status"], "flipped");
        assert_eq!(svc.snapshot().memory_revealed, vec![0]);
        assert!(faces()[other].2.is_empty());
        let fresh = presented(&svc);
        let matched = svc
            .game_event(
                fresh.session_id,
                fresh.round_id,
                "flip_card",
                json!({"index":twin}),
            )
            .unwrap();
        assert_eq!(matched["status"], "matched");
        let s = presented(&svc);
        assert_eq!(s.score, 1);
        assert!(s.resolve_spoken_choice("one").is_none());
        assert!(s.resolve_spoken_choice(&(twin + 1).to_string()).is_none());
        assert_eq!(
            s.resolve_spoken_choice(&(other + 1).to_string()),
            Some(("flip_card", json!({"index":other})))
        );
    }

    #[test]
    fn game_story_only_follows_current_visible_paths_and_handles_the_single_exit() {
        for lang in ["en", "he", "ru"] {
            let (_dir, svc, _) = make_service();
            svc.open_builtin_or_pack(BUILTIN_DUCK_STORY_ID, lang, None)
                .unwrap();
            let s = presented(&svc);
            let Some(FastPackPayload::SpotlightStory(story)) = &s.payload else {
                panic!()
            };
            for (i, c) in story.scenes[0].choices.iter().enumerate() {
                assert_eq!(
                    s.resolve_spoken_choice(&c.label),
                    Some(("choose_branch", json!({"index":i})))
                );
            }
            assert!(s.resolve_spoken_choice("next").is_none());
            assert!(s.resolve_spoken_choice("hint").is_none());
            assert!(s.resolve_spoken_choice("home").is_none());
            for state in ["failed", "loading", "hidden"] {
                let mut hidden = s.clone();
                hidden.render_state = state.into();
                assert!(hidden.resolve_spoken_choice("second").is_none());
            }
            let mut parked = s.clone();
            parked.parked = true;
            assert!(parked.resolve_spoken_choice("second").is_none());
            let mut inactive = s.clone();
            inactive.active = false;
            assert!(inactive.resolve_spoken_choice("2").is_none());
            assert_eq!(say(&svc, "ראשונה")["scene_id"], "pond");
            assert!(
                presented(&svc)
                    .resolve_spoken_choice(&story.scenes[0].choices[1].label)
                    .is_none()
            );
            let onward = presented(&svc);
            for yes in ["yes", "כן", "да"] {
                assert!(s.resolve_spoken_choice(yes).is_none());
                assert_eq!(
                    onward.resolve_spoken_choice(yes),
                    Some(("choose_branch", json!({"index":0})))
                );
            }
            assert!(onward.resolve_spoken_choice("no").is_none());
            assert_eq!(say(&svc, "continue")["scene_id"], "ending");
            let ending = presented(&svc);
            assert_eq!(ending.resolve_spoken_choice("one").unwrap().0, "advance");
            assert_eq!(
                ending
                    .resolve_spoken_choice(ending.continue_label())
                    .unwrap()
                    .0,
                "advance"
            );
            assert_eq!(
                ending.summary_json()["choices"][0]["label"],
                ending.continue_label()
            );
            assert_eq!(say(&svc, "дальше")["status"], "advanced");
            let done = presented(&svc);
            assert!(done.resolve_spoken_choice("дальше").is_none());
            assert_eq!(
                done.resolve_spoken_choice(done.finish_choices()[0])
                    .unwrap()
                    .0,
                "restart"
            );
            assert_eq!(
                done.resolve_spoken_choice(done.finish_choices()[1])
                    .unwrap()
                    .0,
                "close"
            );
            assert_eq!(say(&svc, "2")["closed"], true);
            assert!(!svc.snapshot().active);
        }
    }

    #[tokio::test]
    async fn game_tool_commits_one_presented_action_and_keeps_board_and_game_sessions_distinct() {
        let (_dir, svc, _) = make_service();
        svc.open_builtin_or_pack(BUILTIN_DUCK_STORY_ID, "en", None)
            .unwrap();
        let s = presented(&svc);
        let tool = canvas_tools(svc.clone())
            .into_iter()
            .find(|t| t.name() == "canvas.interact")
            .unwrap();
        let (cmd, args) = s.resolve_spoken_choice("second").unwrap();
        let request =
            json!({"session_id":s.session_id,"round_id":s.round_id,"command":cmd,"args":args});
        let invoke = |params: Value| {
            let ctx = Arc::new(QuackToolContext::new(
                CallerPrincipal::FamilyVoice,
                "canvas.interact",
                params.clone(),
            ));
            tool.execute(ctx, params)
        };
        let mut invalid = request.clone();
        invalid["board_session"] = json!(s.session_id);
        assert!(invoke(invalid).await.is_err());
        let mut invalid = request.clone();
        invalid["round_id"] = Value::Null;
        assert!(invoke(invalid).await.is_err());
        let mut invalid = request.clone();
        invalid["args"]["choice_id"] = json!("pond");
        assert!(invoke(invalid).await.is_err());
        assert_eq!(svc.snapshot().score, 0);
        assert_eq!(invoke(request.clone()).await.unwrap()["scene_id"], "meadow");
        assert_eq!(invoke(request).await.unwrap()["status"], "stale_round");
        let next = presented(&svc);
        for command in ["advance", "restart", "next_round", "show_hint", "close"] {
            assert!(invoke(json!({"command":command})).await.is_err());
            assert!(
                invoke(json!({"command":command,"round_id":next.round_id}))
                    .await
                    .is_err()
            );
            assert_eq!(svc.game_revision(), Some((next.session_id, next.round_id)));
        }
        assert_eq!(svc.snapshot().score, 1);
    }

    #[tokio::test]
    async fn spoken_game_requests_open_localized_offline_games_and_rotate_the_first_challenge() {
        for (lang, quiz, memory, story) in [
            ("en", "Let's play Guess the Sound!", "Play sound memory", "Tell me the little duck story"),
            ("he", "בוא נשחק בחידון צלילים", "משחק זיכרון קולות", "ספר לי את הרפתקת הברווזון"),
            ("ru", "Давай сыграем в угадай звук!", "Игра звуковая память", "Расскажи приключение утёнка"),
        ] {
            let (_dir, svc, _) = make_service();
            for (name, id) in [
                (quiz, BUILTIN_GUESS_SOUND_ID),
                (memory, BUILTIN_SOUND_MEMORY_ID),
                (story, BUILTIN_DUCK_STORY_ID),
            ] {
                assert_eq!(match_builtin_shortcut(name), Some(id));
            }
            for item in builtin_library_items(lang) {
                assert_eq!(match_builtin_shortcut(&item.title), Some(item.id.as_str()));
            }
            let mut last = None;
            for _ in 0..4 {
                let result = svc
                    .show(CanvasShowRequest {
                        brief: Some(quiz.into()),
                        lang: Some(lang.into()),
                        ..Default::default()
                    })
                    .await
                    .unwrap();
                assert_eq!(result["cached"], true);
                let snapshot = svc.snapshot();
                let Some(FastPackPayload::ChoiceQuiz(q)) = snapshot.payload else {
                    panic!("missing quiz")
                };
                assert_eq!(q.lang, lang);
                let round = &q.rounds[0];
                assert_ne!(last.as_ref(), Some(&round.correct_choice_id));
                assert_eq!(
                    round
                        .choices
                        .iter()
                        .filter(|c| c.id == round.correct_choice_id)
                        .count(),
                    1
                );
                last = Some(round.correct_choice_id.clone());
            }
            for brief in [
                "Tell me a new story about a duck",
                "I heard a sound quiz on TV",
                "Play the sound of a dog",
                "Play animal sounds",
                "קולות של חיות",
                "Звуки животных",
            ] {
                assert!(match_builtin_shortcut(brief).is_none());
            }
        }
    }

    #[test]
    fn tier0_sounds_quiz_and_memory_and_story_playthrough_with_round_fencing() {
        let (dir, svc, sink) = make_service();
        install_sounds(dir.path(), &svc);
        let lib = svc.list_library(None, "en", 20).unwrap();
        assert!(lib.iter().any(|i| i.id == BUILTIN_GUESS_SOUND_ID));
        assert!(lib.iter().any(|i| i.id == BUILTIN_SOUND_MEMORY_ID));
        assert!(lib.iter().any(|i| i.id == BUILTIN_DUCK_STORY_ID));

        // Play through Guess the Sound deterministically.
        let snap = svc
            .open_builtin_or_pack(BUILTIN_GUESS_SOUND_ID, "en", Some("alfred"))
            .unwrap();
        assert!(snap.active);
        assert_eq!(snap.round_id, 1);
        assert!(snap.html.contains("quack-asset://sounds/"));

        // Stale round_id is fenced and rejected cleanly.
        let stale = svc
            .interact("select_answer", json!({ "index": 0 }), Some(999))
            .unwrap();
        assert_eq!(stale["status"], "stale_round");
        assert_eq!(svc.snapshot().score, 0);

        // Answer every round correctly using payload truth.
        let total = snap.total_rounds;
        for _ in 0..total {
            let cur = svc.snapshot();
            let round = match cur.payload.as_ref().unwrap() {
                FastPackPayload::ChoiceQuiz(q) => q.rounds[cur.round_index as usize].clone(),
                _ => unreachable!(),
            };
            let res = svc
                .interact(
                    "select_answer",
                    json!({ "id": round.correct_choice_id }),
                    Some(cur.round_id),
                )
                .unwrap();
            assert_eq!(res["status"], "correct");
        }
        assert!(svc.snapshot().completed);
        assert_eq!(svc.snapshot().score, total);
        assert!(!sink.prompts.lock().unwrap().is_empty());
        assert_eq!(svc.take_display_frame().pending_sfx, ["win"]);

        // Play through Sound Memory without any duplicate host turns or TTS prompts.
        let prompts_before_memory = sink.prompts.lock().unwrap().len();
        let mem_snap = svc
            .open_builtin_or_pack(BUILTIN_SOUND_MEMORY_ID, "en", None)
            .unwrap();
        assert!(mem_snap.active);
        let deck: Vec<_> = svc
            .inner
            .lock()
            .unwrap()
            .memory_deck
            .iter()
            .enumerate()
            .map(|(i, c)| (i, c.pair_id.clone(), c.label.clone()))
            .collect();
        assert_eq!(deck.len() % 2, 0);
        let mut matched_pairs = std::collections::HashSet::new();
        for (i, pid, _) in &deck {
            if matched_pairs.contains(pid) {
                continue;
            }
            let partner = deck
                .iter()
                .find(|(j, p2, _)| j != i && p2 == pid)
                .unwrap()
                .0;
            let _ = svc.interact("flip_card", json!({ "index": *i }), None).unwrap();
            let res = svc
                .interact("flip_card", json!({ "index": partner }), None)
                .unwrap();
            assert!(matches!(
                res["status"].as_str(),
                Some("matched") | Some("completed")
            ));
            matched_pairs.insert(pid.clone());
        }
        assert!(svc.snapshot().completed);
        assert_eq!(sink.prompts.lock().unwrap().len(), prompts_before_memory);
        assert!(svc.take_display_frame().pending_sfx[0].starts_with("sound:"));

        // Story branching.
        let story = svc
            .open_builtin_or_pack(BUILTIN_DUCK_STORY_ID, "he", None)
            .unwrap();
        assert!(story.rtl);
        let branch = svc
            .interact("choose_branch", json!({ "choice_id": "pond" }), Some(1))
            .unwrap();
        assert_eq!(branch["status"], "branched");
        assert_eq!(branch["scene_id"], "pond");
    }

    #[tokio::test]
    async fn sleep_focus_lockout_and_family_safe_rejection() {
        let (_dir, svc, _sink) = make_service();
        let _ = svc
            .open_builtin_or_pack(BUILTIN_GUESS_SOUND_ID, "en", None)
            .unwrap();
        assert!(svc.snapshot().active);

        // Engaging Sleep closes active session and locks new launches.
        svc.set_focus_mode(FocusMode::Sleep);
        assert!(!svc.snapshot().active);
        assert!(svc.snapshot().html.is_empty());

        let err = svc
            .open_builtin_or_pack(BUILTIN_GUESS_SOUND_ID, "en", None)
            .unwrap_err();
        assert!(err.contains("quack.focus.sleep_locked"));

        let show_err = svc
            .show(CanvasShowRequest {
                brief: Some("space quiz".into()),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(show_err.contains("quack.focus.sleep_locked"));

        // Wake back up and verify unsafe brief is rejected before job creation.
        svc.set_focus_mode(FocusMode::Off);
        let unsafe_err = svc
            .show(CanvasShowRequest {
                brief: Some("a game about graphic violence and murder".into()),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(unsafe_err.contains("quack.policy.family_unsafe"));
    }

    #[tokio::test]
    async fn bounded_one_shot_auto_heal_never_loops() {
        let (_dir, svc, _sink) = make_service();
        let shown = svc
            .show(CanvasShowRequest {
                brief: Some("volcano simulation".into()),
                creative: true,
                wait: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(shown["status"], "shown");
        assert!(!svc.snapshot().repair_attempted);

        // First error triggers 1-shot repair pass and succeeds.
        let r1 = svc
            .report_health(false, Some("ReferenceError: x is not defined"), true)
            .await
            .unwrap();
        assert_eq!(r1["status"], "repaired");
        assert!(svc.snapshot().repair_attempted);
        assert_eq!(svc.snapshot().tier, "creative_html");

        // Second error NEVER loops — drops cleanly into Mint fallback error card.
        let r2 = svc
            .report_health(false, Some("empty_paint"), true)
            .await
            .unwrap();
        assert_eq!(r2["status"], "fallback_error_card");
        assert_eq!(svc.snapshot().tier, "error");
        assert!(svc.snapshot().html.contains("default-src 'none'"));
    }

    #[tokio::test]
    async fn fts5_save_search_pin_reload_and_path_traversal_rejection() {
        let (dir, svc, _sink) = make_service();
        let _ = svc
            .show(CanvasShowRequest {
                brief: Some("Solar System Quiz".into()),
                template_kind: Some(TemplateKind::ChoiceQuiz),
                lang: Some("he".into()),
                wait: true,
                ..Default::default()
            })
            .await
            .unwrap();

        let saved = svc
            .save_active_pack(Some("חידון חלל"), Some(true), Some("space planets כוכבים"))
            .unwrap();
        assert!(saved.pinned);
        assert_eq!(saved.lang, "he");

        // FTS5 multilingual search finds it cleanly.
        let found = svc.pack_index().search("כוכבים", 10).unwrap();
        assert_eq!(found.matches.len(), 1);
        assert_eq!(found.matches[0].id, saved.id);

        // Reload saved pack offline.
        svc.close();
        assert!(!svc.snapshot().active);
        let reloaded = svc.open_builtin_or_pack(&saved.id, "he", None).unwrap();
        assert!(reloaded.active);
        assert_eq!(reloaded.title, "חידון חלל");
        assert!(reloaded.rtl);

        // Path traversal & symlink escapes are strictly rejected.
        assert!(svc.pack_index().resolve_contained_path("../escape.html").is_err());
        assert!(svc.pack_index().resolve_contained_path("/etc/passwd").is_err());
        assert!(svc.pack_index().resolve_contained_path("sub/a.html").is_err());

        #[cfg(unix)]
        {
            let outside = dir.path().join("outside.html");
            fs::write(&outside, "secret").unwrap();
            let link_path = svc.pack_index().packs_dir().join("evil-link.html");
            std::os::unix::fs::symlink(&outside, &link_path).unwrap();
            assert!(svc.pack_index().resolve_contained_path("evil-link.html").is_err());
        }
    }

    #[tokio::test]
    async fn spotlight_story_rejects_an_unavailable_cameo_without_replacing_the_activity() {
        let (_dir, svc, _sink) = make_service();
        let original = svc
            .open_builtin_or_pack(BUILTIN_SOUND_MEMORY_ID, "en", None)
            .unwrap();
        let show = canvas_tools(Arc::clone(&svc))
            .into_iter()
            .find(|tool| tool.name() == "canvas.show")
            .unwrap();
        let args = json!({
            "pack_id": BUILTIN_DUCK_STORY_ID,
            "cameo_character_id": "missing",
        });
        let ctx = Arc::new(QuackToolContext::new(
            CallerPrincipal::TouchUi,
            "canvas.show",
            args.clone(),
        ));
        assert!(show.execute(ctx, args).await.is_err());
        assert_eq!(svc.snapshot().session_id, original.session_id);
    }

    #[tokio::test]
    async fn invited_character_guides_story_branches_without_switching_the_narrator() {
        use crate::state::SettingsPatch;
        use crate::voice_facade::resolve_voice_facade_call;

        let (dir, svc, _sink) = make_service();
        let root = dir.path().join("characters");
        let install_guest = |id: &str| {
            let pack = root.join(id);
            fs::create_dir_all(pack.join("poses")).unwrap();
            fs::write(
                pack.join("character.toml"),
                format!("format = 1\nid = \"{id}\"\nname = \"Story Guest\"\n"),
            )
            .unwrap();
            let dummy_png = crate::sounds_pipeline::encode_solid_png(64, 64, [3, 5, 13]).unwrap();
            fs::write(pack.join("poses/idle.png"), dummy_png).unwrap();
        };
        install_guest("guest");
        let settings = Arc::new(SettingsStore::open(dir.path()).unwrap());
        let cast = Arc::new(CharacterCatalog::scan(&root));
        svc.set_story_cast(Arc::clone(&cast), Arc::clone(&settings));
        let original = settings.get();
        let show = canvas_tools(Arc::clone(&svc))
            .into_iter()
            .find(|tool| tool.name() == "canvas.show")
            .unwrap();
        let (tool, args) = resolve_voice_facade_call(
            "canvas_show",
            json!({
                "brief": "Tell the duck story with Story Guest",
                "pack_id": BUILTIN_DUCK_STORY_ID,
                "cameo_character_id": "story guest",
            }),
        )
        .unwrap();
        let ctx = Arc::new(QuackToolContext::new(
            CallerPrincipal::FamilyVoice,
            &tool,
            args.clone(),
        ));
        let shown = show.execute(ctx.clone(), args.clone()).await.unwrap();
        assert_eq!(shown["session"]["cameo_character_id"], "guest");
        let snap = svc.snapshot();
        assert!(snap.html.contains("quack-asset://characters/guest/poses/idle.png"));
        let Some(FastPackPayload::SpotlightStory(story)) = snap.payload else {
            panic!("expected Spotlight Story");
        };
        assert!(story.scenes[0].body.contains("Story Guest meets the little duck"));
        for branch in ["pond", "meadow"] {
            let round = svc.snapshot().round_id;
            svc.interact("choose_branch", json!({ "id": branch }), Some(round))
                .unwrap();
            let selected = svc.snapshot();
            let scene = &story.scenes[selected.round_index as usize];
            assert_eq!(scene.id, branch);
            assert!(scene.body.contains("Story Guest"));
            assert_eq!(
                scene.image_uri.as_deref(),
                Some("quack-asset://characters/guest/poses/idle.png")
            );
            svc.interact("restart", json!({}), Some(selected.round_id))
                .unwrap();
        }
        let saved = svc.save_active_pack(Some("Duck story"), None, None).unwrap();
        let replay = svc.open_builtin_or_pack(&saved.id, "en", None).unwrap();
        assert!(!replay.html.contains("Story Guest"));
        assert!(replay.cameo.is_none());
        assert_eq!(original.revision, settings.get().revision);
        assert_eq!(original.active_character_id, settings.get().active_character_id);
        assert_eq!(
            original.effective_lead_character_id(),
            settings.get().effective_lead_character_id()
        );
        install_guest("duplicate-guest");
        cast.refresh();
        assert!(show.execute(ctx.clone(), args.clone()).await.is_err());
        assert_eq!(svc.snapshot().session_id, replay.session_id);

        let mut by_id = args;
        by_id["cameo_character_id"] = json!("guest");
        let shown = show.execute(ctx.clone(), by_id.clone()).await.unwrap();
        assert_eq!(shown["session"]["cameo_character_id"], "guest");
        let active_session = svc.snapshot().session_id;
        settings
            .patch(SettingsPatch {
                disabled_characters: Some(["guest".to_string()].into_iter().collect()),
                ..Default::default()
            })
            .unwrap();
        assert!(show.execute(ctx, by_id).await.is_err());
        assert_eq!(svc.snapshot().session_id, active_session);
    }

    #[tokio::test]
    async fn all_five_canonical_canvas_tools_work_end_to_end() {
        let (_dir, svc, _sink) = make_service();
        let tools = canvas_tools(Arc::clone(&svc));
        assert_eq!(tools.len(), 5);
        let find = |name: &str| {
            tools
                .iter()
                .find(|t| t.name() == name)
                .cloned()
                .expect(name)
        };

        let ctx = |name: &str, args: Value| -> Arc<dyn adk_core::ToolContext> {
            Arc::new(QuackToolContext::new(CallerPrincipal::TouchUi, name, args))
        };

        // 1. canvas.list
        let list_res = find("canvas.list")
            .execute(ctx("canvas.list", json!({})), json!({}))
            .await
            .unwrap();
        assert!(list_res["items"].as_array().unwrap().len() >= 3);

        // 2. canvas.show (fast-path async with wait=true)
        let show_args = json!({ "brief": "Planet Quiz", "template_kind": "choice_quiz", "wait": true });
        let show_res = find("canvas.show")
            .execute(ctx("canvas.show", show_args.clone()), show_args)
            .await
            .unwrap();
        assert_eq!(show_res["status"], "shown");

        // 3. canvas.interact
        let game = presented(&svc);
        let interact_args = json!({ "command": "select_answer", "session_id":game.session_id,
            "round_id":game.round_id, "args": { "id": "mars" } });
        let interact_res = find("canvas.interact")
            .execute(ctx("canvas.interact", interact_args.clone()), interact_args)
            .await
            .unwrap();
        assert_eq!(interact_res["status"], "correct");

        // 4. canvas.save
        let save_args = json!({ "title": "My Planet Quiz", "pinned": true, "tags": "space" });
        let save_res = find("canvas.save")
            .execute(ctx("canvas.save", save_args.clone()), save_args)
            .await
            .unwrap();
        assert_eq!(save_res["saved"], true);

        // 5. canvas.close
        let close_res = find("canvas.close")
            .execute(ctx("canvas.close", json!({})), json!({}))
            .await
            .unwrap();
        assert_eq!(close_res["closed"], true);
        assert!(!svc.snapshot().active);
    }

    #[tokio::test]
    async fn board_steps_checklist_and_step_timer_work_end_to_end() {
        let (_dir, svc, _sink) = make_service();
        let tools = canvas_tools(Arc::clone(&svc));
        let find = |name: &str| tools.iter().find(|t| t.name() == name).cloned().expect(name);
        let ctx = |name: &str, args: Value| -> Arc<dyn adk_core::ToolContext> {
            Arc::new(QuackToolContext::new(CallerPrincipal::TouchUi, name, args))
        };

        let show_args = json!({
            "brief": "Sunday pancake recipe",
            "template_kind": "board",
            "wait": true
        });
        let shown = find("canvas.show")
            .execute(ctx("canvas.show", show_args.clone()), show_args)
            .await
            .unwrap();
        assert_eq!(shown["status"], "shown");
        assert_eq!(shown["session"]["template_kind"], "board");

        let check = json!({"command":"check","args":{"id":"flour"}});
        let checked = find("canvas.interact")
            .execute(ctx("canvas.interact", check.clone()), check)
            .await
            .unwrap();
        assert_eq!(checked["board"]["checked"], json!(["flour"]));
        assert_eq!(
            svc.interact("scale", json!({"value":"2"}), None).unwrap()["board"]["scale"],
            2
        );
        assert_eq!(
            svc.interact("units", json!({}), None).unwrap()["board"]["units"],
            "alternate"
        );
        assert_eq!(svc.snapshot().subtitle, "1× = 8 pancakes · 20 min");

        let next = find("canvas.interact")
            .execute(
                ctx("canvas.interact", json!({ "command": "next_step" })),
                json!({ "command": "next_step" }),
            )
            .await
            .unwrap();
        assert_eq!(next["status"], "step_changed");
        assert_eq!(next["step_index"], 1);

        let timer = find("canvas.interact")
            .execute(
                ctx("canvas.interact", json!({ "command": "start_timer" })),
                json!({ "command": "start_timer" }),
            )
            .await
            .unwrap();
        assert_eq!(timer["status"], "timer_started");
        let duplicate = svc.interact("start_timer", json!({}), None).unwrap();
        assert_eq!(duplicate["timer_id"], timer["timer_id"]);
        assert_eq!(svc.timers.list().len(), 1);
        let (sid, rid, ..) = svc.presentation_key();
        assert!(
            svc.board_event(sid + 1, rid, "cancel_timer", json!({}))
                .is_err()
        );
        assert!(
            svc.board_event(sid, rid, "board_patch", json!({"id":"flour","label":"Bad"}))
                .is_err()
        );
        assert_eq!(
            svc.board_event(sid, rid - 1, "cancel_timer", json!({}))
                .unwrap()["status"],
            "stale_round"
        );
        assert!(svc.board_event(sid, rid, "pause_timer", json!({})).is_ok());
        assert!(svc.timers.list()[0].is_paused());
        svc.interact("resume_timer", json!({}), None).unwrap();
        assert!(!svc.timers.list()[0].is_paused());
        let patch = json!({"id":"flour","label":"Oat flour"});
        let edited = svc.interact("board_patch", patch, None).unwrap();
        assert_eq!(edited["board"]["checked"], json!(["flour"]));
        assert_eq!(edited["step_index"], 1);
        assert!(edited["board"].to_string().contains("Oat flour"));
        assert_eq!(
            edited["board"]["rows"][0][2], "240 g",
            "never reuse a different ingredient's conversion"
        );
        assert!(
            svc.interact("board_patch", json!({"id":"flour","label":""}), None)
                .is_err()
        );
        assert_eq!(
            svc.interact("next_step", json!({}), Some(1)).unwrap()["status"],
            "stale_round"
        );
        assert_eq!(timer["timer_secs"], 120);

        let back = find("canvas.interact")
            .execute(
                ctx("canvas.interact", json!({ "command": "prev_step" })),
                json!({ "command": "prev_step" }),
            )
            .await
            .unwrap();
        assert_eq!(back["step_index"], 0);

        let jumped = find("canvas.interact")
            .execute(
                ctx("canvas.interact", json!({ "command": "goto_step", "args": { "step": 3 } })),
                json!({ "command": "goto_step", "args": { "step": 3 } }),
            )
            .await
            .unwrap();
        assert_eq!(jumped["step_index"], 2);
        assert!(_sink.prompts.lock().unwrap().is_empty());
        svc.save_active_pack(None, Some(true), None).unwrap();
        let pack = svc.snapshot().pack_id.unwrap();
        svc.close();
        assert_eq!(
            svc.timers.list().len(),
            1,
            "closing a board must not stop the real timer"
        );
        let restored = svc.open_builtin_or_pack(&pack, "en", None).unwrap();
        assert!(
            restored
                .board_summary()
                .unwrap()
                .to_string()
                .contains("Oat flour")
        );
        assert!(restored.progress.checked.is_empty());
        assert!(svc.board_event(sid, rid, "next_step", json!({})).is_err());
        svc.interact("next_step", json!({}), None).unwrap();
        let linked = svc.interact("start_timer", json!({}), None).unwrap();
        svc.timers
            .cancel(linked["timer_id"].as_str().unwrap())
            .unwrap();
        let receipt = svc.interact("check", json!({"id":"milk"}), None).unwrap();
        assert_eq!(receipt["board"]["timers"], json!({}));
        assert!(svc.park_if_idle(
            restored.session_id,
            Instant::now() + Duration::from_secs(2800)
        ));
        for command in ["resume", "close"] {
            assert_eq!(
                svc.interact(command, json!({}), Some(1)).unwrap()["status"],
                "stale_round"
            );
            assert!(svc.snapshot().parked);
        }
    }

    #[test]
    fn board_import_replaces_saved_guides_without_running_old_html() {
        let (_dir, svc, _) = make_service();
        let index = svc.pack_index();
        index
            .save_pack(
                "saved",
                "Breakfast",
                "fast_pack",
                None,
                "en",
                "weekend",
                true,
                "<div>retired template</div>",
                None,
            )
            .unwrap();
        index
            .db
            .lock()
            .unwrap()
            .execute(
                "UPDATE canvas_packs SET template_kind='cooking_guide' WHERE id='saved'",
                [],
            )
            .unwrap();
        let file = index.packs_dir().join("saved.json");
        std::fs::write(
            &file,
            json!({
                "template_kind":"cooking_guide", "title":"Breakfast", "lang":"en",
                "ingredients":["120 g flour"], "steps":[{"id":"mix","heading":"Mix","body":"Stir.",
                    "emoji":"","timer_secs":90}]
            })
            .to_string(),
        )
        .unwrap();
        for _ in 0..2 {
            let snap = svc.open_builtin_or_pack("saved", "en", None).unwrap();
            assert_eq!(snap.template_kind, Some(TemplateKind::Board));
            assert_eq!(snap.board_summary().unwrap()["rows"][0][1], "120 g flour");
            assert_eq!(snap.board_summary().unwrap()["current"]["timer_secs"], 90);
            assert!(snap.pinned);
            let (record, html) = index.load_pack_html("saved").unwrap();
            assert_eq!(record.template_kind, "board");
            assert_eq!(record.tags, "weekend");
            assert!(!html.contains("retired template"));
            assert!(
                !std::fs::read_to_string(&file)
                    .unwrap()
                    .contains("cooking_guide")
            );
        }
    }

    #[test]
    fn board_validation_rejects_bad_ids_and_timers_and_escapes_text() {
        let mut doc = json!({"template_kind":"board","title":"Checklist","rows":[
            {"id":"a","label":"</script><em>","kind":"check"}],
            "steps":[{"id":"b","heading":"Dry","body":"Wait","timer_secs":2}]});
        let render = |d: &Value| render_template_html(&serde_json::from_value(d.clone()).unwrap());
        let html = render(&doc).unwrap();
        assert!(!html.contains("</script><em>"));
        doc["steps"][0]["timer_secs"] = json!(86401);
        assert!(render(&doc).is_err());
        doc["steps"][0]["timer_secs"] = json!(2);
        doc["steps"][0]["id"] = json!("a");
        assert!(render(&doc).is_err());
    }

    #[tokio::test]
    async fn canvas_show_image_tier_ignores_null_or_empty_optional_fields() {
        let dir = tempfile::tempdir().unwrap();
        let rt = crate::tools::QuackRuntime::new(crate::tools::QuackRuntimeConfig::new(dir.path())).unwrap();
        let res = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "canvas_show",
                json!({
                    "brief": "A friendly red rocket",
                    "tier": "image",
                    "pack_id": null,
                    "template": null,
                    "cameo_character_id": null,
                    "lang": "en"
                }),
            )
            .await;
        assert!(res.ok, "null optional fields must not reject tier=image: {}", res.output);
        assert_eq!(rt.ctx.canvas.snapshot().tier, "drawing");
    }

    #[tokio::test]
    async fn canvas_show_resolves_builtin_alias_pack_id_and_falls_back_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let rt = crate::tools::QuackRuntime::new(crate::tools::QuackRuntimeConfig::new(dir.path())).unwrap();
        let res = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "canvas_show",
                json!({
                    "pack_id": "sound_memory",
                    "brief": "Sound memory game",
                    "lang": "en"
                }),
            )
            .await;
        assert!(res.ok, "unprefixed builtin pack_id alias must resolve cleanly: {}", res.output);
        let snap = rt.ctx.canvas.snapshot();
        assert!(snap.active);
        assert_eq!(snap.pack_id.as_deref(), Some(BUILTIN_SOUND_MEMORY_ID));

        // Saved custom packs bearing a slug that matches a builtin alias retain strict precedence.
        rt.ctx
            .canvas
            .pack_index
            .save_pack(
                "sound-memory",
                "Family Custom Memory",
                "app",
                None,
                "en",
                "custom",
                false,
                "<!doctype html><html><body>custom</body></html>",
                None,
            )
            .unwrap();
        let custom_res = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "canvas_show",
                json!({
                    "pack_id": "sound-memory",
                    "lang": "en"
                }),
            )
            .await;
        assert!(custom_res.ok, "exact saved pack id must open: {}", custom_res.output);
        let custom_snap = rt.ctx.canvas.snapshot();
        assert_eq!(custom_snap.pack_id.as_deref(), Some("sound-memory"));
        assert_eq!(custom_snap.title, "Family Custom Memory");
    }

    #[tokio::test]
    async fn canvas_show_photo_tier_routes_cleanly_ignores_null_args_and_blocks_conflicts() {
        use std::sync::atomic::AtomicBool;
        struct ModeRecordingSource {
            modes: Mutex<Vec<picture::PictureMode>>,
            jpeg: Vec<u8>,
        }
        #[async_trait]
        impl picture::PictureSource for ModeRecordingSource {
            async fn render(
                &self,
                _: &str,
                mode: picture::PictureMode,
                _: &AtomicBool,
            ) -> Result<picture::RenderedPicture, crate::sounds_pipeline::SoundCreateFailure> {
                self.modes.lock().unwrap().push(mode);
                Ok(picture::RenderedPicture {
                    bytes: self.jpeg.clone(),
                    source_tier: match mode {
                        picture::PictureMode::Photo => picture::PictureSourceTier::Tier1Curated,
                        picture::PictureMode::Drawing => picture::PictureSourceTier::AiGenerated,
                    },
                    critic_reviewed: true,
                })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let rt = crate::tools::QuackRuntime::new(crate::tools::QuackRuntimeConfig::new(dir.path()))
            .unwrap();
        let recorder = Arc::new(ModeRecordingSource {
            modes: Mutex::new(Vec::new()),
            jpeg: crate::sounds_pipeline::encode_solid_jpeg(1280, 800, [24, 118, 198], 84)
                .unwrap(),
        });
        rt.ctx.canvas.set_picture_source(recorder.clone());

        // 1. Real-world photo request via VoiceFacade resolves inline (<1.5s) with null optional fields.
        let (canon, canon_args) = crate::voice_facade::resolve_voice_facade_call(
            "canvas_show",
            json!({
                "brief": "Eiffel Tower",
                "tier": "photo",
                "pack_id": null,
                "template": "",
                "cameo_character_id": null,
                "lang": "he"
            }),
        )
        .unwrap();
        let photo_res = rt
            .invoke(CallerPrincipal::FamilyVoice, &canon, canon_args)
            .await;
        assert!(photo_res.ok, "tier=photo must succeed: {}", photo_res.output);
        assert_eq!(photo_res.output["status"], "ready");
        assert_eq!(photo_res.output["source_tier"], "tier1_curated");
        let snap = rt.ctx.canvas.snapshot();
        assert_eq!(snap.tier, "picture");
        assert_eq!(snap.lang, "he");
        assert!(snap.picture.is_some());
        rt.ctx.canvas.close();

        // 2. Imaginative drawing request routes to Drawing mode (AI image generation).
        let draw_res = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "canvas.show",
                json!({
                    "brief": "A purple dragon on a skateboard",
                    "tier": "image",
                    "pack_id": null,
                    "lang": "en",
                    "wait": true
                }),
            )
            .await;
        assert!(draw_res.ok, "tier=image must succeed: {}", draw_res.output);
        assert_eq!(draw_res.output["source_tier"], "ai_generated");
        assert_eq!(
            *recorder.modes.lock().unwrap(),
            vec![picture::PictureMode::Photo, picture::PictureMode::Drawing]
        );
        rt.ctx.canvas.close();

        // 3. Conflicting non-empty pack_id with tier=photo is rejected.
        let conflict = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "canvas.show",
                json!({
                    "brief": "Eiffel Tower",
                    "tier": "photo",
                    "pack_id": BUILTIN_GUESS_SOUND_ID,
                    "lang": "en"
                }),
            )
            .await;
        assert!(!conflict.ok, "conflicting pack_id + tier=photo must fail");

        // 4. Unsafe query is blocked by deterministic family-safe policy gate before hitting source.
        let blocked = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "canvas.show",
                json!({
                    "brief": "explicit porn gore",
                    "tier": "photo",
                    "lang": "en"
                }),
            )
            .await;
        assert!(!blocked.ok, "unsafe tier=photo prompt must be blocked");
        assert_eq!(recorder.modes.lock().unwrap().len(), 2);
    }

    #[test]
    fn guess_the_sound_co_host_emits_non_spoiler_prompts_across_all_transitions() {
        for lang in ["en", "he", "ru"] {
            let (dir, svc, sink) = make_service();
            install_sounds(dir.path(), &svc);

            // 1. Start emits a warm, non-spoiler co-host CanvasPrompt and safe summary_json.
            let snap = svc
                .open_builtin_or_pack(BUILTIN_GUESS_SOUND_ID, lang, Some("alfred"))
                .unwrap();
            let Some(FastPackPayload::ChoiceQuiz(q)) = snap.payload.clone() else {
                panic!("expected ChoiceQuiz payload");
            };
            let round0 = &q.rounds[0];
            let round0_answer = round0
                .choices
                .iter()
                .find(|c| c.id == round0.correct_choice_id)
                .unwrap()
                .label
                .clone();
            let round0_wrong = round0
                .choices
                .iter()
                .find(|c| c.id != round0.correct_choice_id)
                .unwrap()
                .clone();

            {
                let prompts = sink.prompts.lock().unwrap();
                assert_eq!(prompts.len(), 1, "start must emit 1 co-host prompt ({lang})");
                let (_, _, ref start_text, ref start_summary) = prompts[0];
                assert!(!start_text.trim().is_empty());
                assert!(
                    !start_text
                        .to_lowercase()
                        .contains(&round0_answer.to_lowercase()),
                    "start prompt must never spoil the answer ({lang}): {start_text}"
                );
                assert!(!start_text.contains("sound:"));
                assert_eq!(start_summary["current_round"], 1);
                assert_eq!(start_summary["total_rounds"], q.rounds.len());
                assert_eq!(
                    start_summary["visible_choice_labels"]
                        .as_array()
                        .unwrap()
                        .len(),
                    4
                );
                assert_eq!(start_summary["hint_shown"], false);
                assert!(start_summary["revealed_hint"].is_null());
                assert_eq!(start_summary["host_mode"], "co_host");
                let summary_str = start_summary.to_string();
                assert!(!summary_str.contains("sound:"));
                assert!(!summary_str.contains("correct_choice_id"));
            }

            // 2. Wrong guess emits encouraging non-spoiler prompt naming the missed guess.
            let wrong_res = svc
                .interact("select_answer", json!({ "id": round0_wrong.id }), None)
                .unwrap();
            assert_eq!(wrong_res["status"], "try_again");
            {
                let prompts = sink.prompts.lock().unwrap();
                assert_eq!(prompts.len(), 2, "wrong guess must emit co-host prompt ({lang})");
                let wrong_text = &prompts[1].2;
                assert!(wrong_text.contains(&round0_wrong.label));
                assert!(
                    !wrong_text
                        .to_lowercase()
                        .contains(&round0_answer.to_lowercase()),
                    "wrong-guess prompt must never spoil the answer ({lang}): {wrong_text}"
                );
            }

            // 3. First show_hint speaks round.hint and exposes revealed_hint in summary_json.
            let hint_res = svc.interact("show_hint", json!({}), None).unwrap();
            assert_eq!(hint_res["status"], "hint_shown");
            assert_eq!(hint_res["session"]["hint_shown"], true);
            assert_eq!(hint_res["session"]["revealed_hint"], round0.hint);
            {
                let prompts = sink.prompts.lock().unwrap();
                assert_eq!(prompts.len(), 3, "show_hint must emit spoken hint ({lang})");
                assert_eq!(prompts[2].2, round0.hint);
                assert!(
                    !prompts[2]
                        .2
                        .to_lowercase()
                        .contains(&round0_answer.to_lowercase()),
                    "hint prompt must never spoil the answer ({lang}): {}",
                    prompts[2].2
                );
            }

            // 4. Second show_hint on the same round delivers a richer extra clue without spoiling.
            let hint2_res = svc.interact("show_hint", json!({}), None).unwrap();
            assert_eq!(hint2_res["status"], "hint_shown");
            {
                let prompts = sink.prompts.lock().unwrap();
                assert_eq!(prompts.len(), 4, "second show_hint must emit extra clue ({lang})");
                assert_ne!(prompts[3].2, round0.hint);
                assert!(
                    !prompts[3]
                        .2
                        .to_lowercase()
                        .contains(&round0_answer.to_lowercase()),
                    "second-step hint must never spoil the full answer ({lang}): {}",
                    prompts[3].2
                );
            }

            // 5. Mid-game correct answer celebrates the answered animal and teases the next
            //    mystery sound without spoiling round 1's answer.
            let round1_answer = q.rounds[1]
                .choices
                .iter()
                .find(|c| c.id == q.rounds[1].correct_choice_id)
                .unwrap()
                .label
                .clone();
            let mid_res = svc
                .interact("select_answer", json!({ "id": round0.correct_choice_id }), None)
                .unwrap();
            assert_eq!(mid_res["status"], "correct");
            assert_eq!(mid_res["session"]["current_round"], 2);
            assert_eq!(mid_res["session"]["hint_shown"], false);
            assert!(mid_res["session"]["revealed_hint"].is_null());
            {
                let prompts = sink.prompts.lock().unwrap();
                assert_eq!(
                    prompts.len(),
                    5,
                    "mid-game correct answer must emit co-host prompt ({lang})"
                );
                let mid_text = &prompts[4].2;
                assert!(
                    mid_text.contains(&round0_answer),
                    "mid-game prompt should celebrate the answered animal ({lang}): {mid_text}"
                );
                assert!(
                    !mid_text
                        .to_lowercase()
                        .contains(&round1_answer.to_lowercase()),
                    "mid-game prompt must never spoil next round's animal ({lang}): {mid_text}"
                );
            }

            // 6. Finish remaining rounds and verify celebratory completion prompt with score.
            for r in &q.rounds[1..] {
                let res = svc
                    .interact("select_answer", json!({ "id": r.correct_choice_id }), None)
                    .unwrap();
                assert_eq!(res["status"], "correct");
            }
            assert!(svc.snapshot().completed);
            {
                let prompts = sink.prompts.lock().unwrap();
                let finish_text = &prompts.last().unwrap().2;
                assert!(
                    finish_text.contains(&q.rounds.len().to_string()),
                    "completion prompt must include score/total ({lang}): {finish_text}"
                );
            }
        }
    }
}
