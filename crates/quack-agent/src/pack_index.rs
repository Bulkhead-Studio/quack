// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! SQLite FTS5 Sounds Pack metadata index & multilingual keyword archive (`packs` + `packs_fts`).
//!
//! Keeps Pack discovery (<2 ms) and archive pointers decoupled from the 112 MiB hot eMMC
//! media cache: when LRU eviction deletes local media files for an unpinned Pack, the
//! `packs` + `packs_fts` metadata row is preserved with `local_path = NULL` (and `archive_uri`
//! intact) so `sounds.search` and `sounds.play` can still find it and atomically re-hydrate
//! from archive without regenerating.

use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::policy::sanitize_text;

const PACK_INDEX_SCHEMA: &str = "
PRAGMA journal_mode = WAL;
PRAGMA wal_autocheckpoint = 200;
CREATE TABLE IF NOT EXISTS packs (
    canonical_id TEXT PRIMARY KEY,
    subject TEXT NOT NULL,
    title TEXT NOT NULL,
    aliases_en TEXT NOT NULL DEFAULT '',
    aliases_he TEXT NOT NULL DEFAULT '',
    aliases_ru TEXT NOT NULL DEFAULT '',
    qualifier TEXT NOT NULL DEFAULT '',
    tags TEXT NOT NULL DEFAULT '',
    category TEXT NOT NULL DEFAULT 'everyday',
    duration_ms INTEGER NOT NULL DEFAULT 0,
    play_count INTEGER NOT NULL DEFAULT 0,
    created_at_unix INTEGER NOT NULL DEFAULT 0,
    variant_labels TEXT NOT NULL DEFAULT '',
    generated INTEGER NOT NULL DEFAULT 0,
    pinned INTEGER NOT NULL DEFAULT 0,
    size_bytes INTEGER NOT NULL DEFAULT 0,
    last_played_at INTEGER NOT NULL DEFAULT 0,
    local_path TEXT,
    thumb_path TEXT,
    archive_uri TEXT,
    sha256 TEXT NOT NULL DEFAULT '',
    visual_format TEXT NOT NULL DEFAULT 'jpeg',
    audio_format TEXT NOT NULL DEFAULT 'wav'
);
CREATE VIRTUAL TABLE IF NOT EXISTS packs_fts USING fts5(
    canonical_id,
    subject,
    aliases_en,
    aliases_he,
    aliases_ru,
    qualifier,
    tags,
    variant_labels,
    content='packs',
    content_rowid='rowid',
    tokenize='unicode61 remove_diacritics 2'
);
CREATE TRIGGER IF NOT EXISTS packs_ai AFTER INSERT ON packs BEGIN
    INSERT INTO packs_fts(rowid, canonical_id, subject, aliases_en, aliases_he, aliases_ru, qualifier, tags, variant_labels)
    VALUES (new.rowid, new.canonical_id, new.subject, new.aliases_en, new.aliases_he, new.aliases_ru, new.qualifier, new.tags, new.variant_labels);
END;
CREATE TRIGGER IF NOT EXISTS packs_ad AFTER DELETE ON packs BEGIN
    INSERT INTO packs_fts(packs_fts, rowid, canonical_id, subject, aliases_en, aliases_he, aliases_ru, qualifier, tags, variant_labels)
    VALUES ('delete', old.rowid, old.canonical_id, old.subject, old.aliases_en, old.aliases_he, old.aliases_ru, old.qualifier, old.tags, old.variant_labels);
END;
CREATE TRIGGER IF NOT EXISTS packs_au AFTER UPDATE ON packs BEGIN
    INSERT INTO packs_fts(packs_fts, rowid, canonical_id, subject, aliases_en, aliases_he, aliases_ru, qualifier, tags, variant_labels)
    VALUES ('delete', old.rowid, old.canonical_id, old.subject, old.aliases_en, old.aliases_he, old.aliases_ru, old.qualifier, old.tags, old.variant_labels);
    INSERT INTO packs_fts(rowid, canonical_id, subject, aliases_en, aliases_he, aliases_ru, qualifier, tags, variant_labels)
    VALUES (new.rowid, new.canonical_id, new.subject, new.aliases_en, new.aliases_he, new.aliases_ru, new.qualifier, new.tags, new.variant_labels);
END;
";

/// Shared sort modes for the Touch Sounds Library, Companion PWA, and voice `sounds.search`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackSort {
    #[default]
    LatestHeard,
    Alpha,
    MostPlayed,
    Newest,
    PinnedFirst,
}

impl PackSort {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "alpha" | "az" | "a-z" | "title" | "name" => Self::Alpha,
            "most_played" | "most-played" | "popular" | "plays" => Self::MostPlayed,
            "newest" | "recent_created" | "created" => Self::Newest,
            "pinned" | "pinned_first" | "pinned-first" | "favorites" => Self::PinnedFirst,
            _ => Self::LatestHeard,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::LatestHeard => "latest_heard",
            Self::Alpha => "alpha",
            Self::MostPlayed => "most_played",
            Self::Newest => "newest",
            Self::PinnedFirst => "pinned_first",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::LatestHeard => "Latest",
            Self::Alpha => "A–Z",
            Self::MostPlayed => "Most Played",
            Self::Newest => "Newest",
            Self::PinnedFirst => "Pinned",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::LatestHeard => Self::Alpha,
            Self::Alpha => Self::MostPlayed,
            Self::MostPlayed => Self::Newest,
            Self::Newest => Self::PinnedFirst,
            Self::PinnedFirst => Self::LatestHeard,
        }
    }

    fn order_by_sql(self) -> &'static str {
        match self {
            Self::LatestHeard => "p.last_played_at DESC, p.pinned DESC, p.title COLLATE NOCASE ASC, p.canonical_id ASC",
            Self::Alpha => "p.title COLLATE NOCASE ASC, p.canonical_id ASC",
            Self::MostPlayed => "p.play_count DESC, p.last_played_at DESC, p.title COLLATE NOCASE ASC, p.canonical_id ASC",
            Self::Newest => "p.created_at_unix DESC, p.generated DESC, p.rowid DESC",
            Self::PinnedFirst => "p.pinned DESC, p.last_played_at DESC, p.title COLLATE NOCASE ASC, p.canonical_id ASC",
        }
    }
}

/// Shared origin/filter modes for the Sounds Library.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackSourceFilter {
    #[default]
    All,
    Custom,
    BuiltIn,
    Pinned,
}

impl PackSourceFilter {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "custom" | "generated" | "ai" => Self::Custom,
            "builtin" | "built_in" | "built-in" | "stock" => Self::BuiltIn,
            "pinned" | "favorites" => Self::Pinned,
            _ => Self::All,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Custom => "custom",
            Self::BuiltIn => "built_in",
            Self::Pinned => "pinned",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Custom => "Custom",
            Self::BuiltIn => "Built-in",
            Self::Pinned => "Pinned",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::All => Self::Custom,
            Self::Custom => Self::BuiltIn,
            Self::BuiltIn => Self::Pinned,
            Self::Pinned => Self::All,
        }
    }
}

/// Unified query across Touch UI, Companion PWA, and voice `sounds.search`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PackLibraryQuery {
    #[serde(default)]
    pub sort: PackSort,
    #[serde(default)]
    pub source: PackSourceFilter,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Stored row in the SQLite `packs` table.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PackRecord {
    pub canonical_id: String,
    pub subject: String,
    pub title: String,
    pub aliases_en: String,
    pub aliases_he: String,
    pub aliases_ru: String,
    pub qualifier: String,
    pub tags: String,
    #[serde(default = "default_pack_category")]
    pub category: String,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub play_count: u64,
    #[serde(default)]
    pub created_at_unix: u64,
    #[serde(default)]
    pub variant_labels: String,
    pub generated: bool,
    pub pinned: bool,
    pub size_bytes: u64,
    pub last_played_at: u64,
    pub local_path: Option<String>,
    pub thumb_path: Option<String>,
    pub archive_uri: Option<String>,
    pub sha256: String,
    pub visual_format: String,
    pub audio_format: String,
}

fn default_pack_category() -> String {
    "everyday".to_string()
}

/// Ranked result returned by `sounds.search` and `PackIndex::list_library`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackSearchHit {
    pub canonical_id: String,
    pub subject: String,
    pub title: String,
    pub category: String,
    pub qualifier: Option<String>,
    pub variant_labels: Vec<String>,
    /// Original photo label explicitly requested for playback, never inferred from tags.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_variant: Option<String>,
    pub duration_ms: u64,
    pub play_count: u64,
    pub created_at_unix: u64,
    pub local_cached: bool,
    pub archived: bool,
    pub generated: bool,
    pub pinned: bool,
    pub size_bytes: u64,
    pub last_played_at: u64,
    pub local_path: Option<String>,
    pub thumb_path: Option<String>,
    pub archive_uri: Option<String>,
    pub visual_format: String,
    pub audio_format: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackSearchResponse {
    pub query: String,
    pub query_us: u64,
    pub matches: Vec<PackSearchHit>,
}

/// SQLite + FTS5 Pack metadata index.
pub struct PackIndex {
    db: Mutex<Connection>,
}

const SELECT_PACK_COLUMNS: &str = "p.canonical_id, p.subject, p.title, p.aliases_en, p.aliases_he, p.aliases_ru,
        p.qualifier, p.tags, p.category, p.duration_ms, p.play_count, p.created_at_unix, p.variant_labels,
        p.generated, p.pinned, p.size_bytes, p.last_played_at,
        p.local_path, p.thumb_path, p.archive_uri, p.sha256, p.visual_format, p.audio_format";

const SEARCH_PACKS_FTS_SQL: &str = "SELECT p.canonical_id, p.subject, p.title, p.aliases_en, p.aliases_he, p.aliases_ru,
       p.qualifier, p.tags, p.category, p.duration_ms, p.play_count, p.created_at_unix, p.variant_labels,
       p.generated, p.pinned, p.size_bytes, p.last_played_at,
       p.local_path, p.thumb_path, p.archive_uri, p.sha256, p.visual_format, p.audio_format
FROM packs_fts
JOIN packs p ON p.rowid = packs_fts.rowid
WHERE packs_fts MATCH ?1
ORDER BY bm25(packs_fts) - (CASE WHEN p.local_path IS NOT NULL THEN 0.5 ELSE 0.0 END)
LIMIT ?2";

impl PackIndex {
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(path).map_err(|e| format!("open packs index: {e}"))?;
        Self::from_connection(conn)
    }

    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(|e| format!("open in-mem index: {e}"))?;
        Self::from_connection(conn)
    }

    fn from_connection(conn: Connection) -> Result<Self, String> {
        conn.execute_batch(PACK_INDEX_SCHEMA)
            .map_err(|e| format!("init packs schema: {e}"))?;
        ensure_v3_columns(&conn)?;
        // Prepare the multilingual search when opening the index, before the first UI lookup.
        conn.prepare_cached(SEARCH_PACKS_FTS_SQL)
            .map_err(|e| format!("prepare packs_fts search: {e}"))?;
        let idx = Self {
            db: Mutex::new(conn),
        };
        idx.seed_default_packs()?;
        let _ = idx.checkpoint_wal_truncate();
        Ok(idx)
    }

    /// Checkpoint and truncate `packs.db-wal` so long-running appliances keep WAL size bounded
    /// relative to the compact `packs.db` catalog. Returns `(busy, log_frames, checkpointed)`.
    pub fn checkpoint_wal_truncate(&self) -> Result<(i64, i64, i64), String> {
        let db = self.db.lock().unwrap();
        db.query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map_err(|e| format!("checkpoint packs wal: {e}"))
    }

    fn seed_default_packs(&self) -> Result<(), String> {
        let defaults = [
            PackRecord {
                canonical_id: "duck".into(),
                subject: "duck".into(),
                title: "Duck".into(),
                aliases_en: "duck, mallard, duckling".into(),
                aliases_he: "ברווז, ברווזון".into(),
                aliases_ru: "утка, кряква, утёнок".into(),
                qualifier: String::new(),
                tags: "animal bird water farm quack".into(),
                category: "animals".into(),
                generated: false,
                pinned: true,
                size_bytes: 210_000,
                last_played_at: 1,
                local_path: Some("packs/duck".into()),
                thumb_path: Some("packs/duck/thumb.jpg".into()),
                archive_uri: None,
                sha256: "builtin-duck".into(),
                visual_format: "jpeg".into(),
                audio_format: "wav".into(),
                ..Default::default()
            },
            PackRecord {
                canonical_id: "dump-truck".into(),
                subject: "dump truck".into(),
                title: "Dump truck".into(),
                aliases_en: "dump truck, dumper, tipper truck".into(),
                aliases_he: "משאית, משאית עפר".into(),
                aliases_ru: "самосвал, грузовик".into(),
                qualifier: String::new(),
                tags: "vehicle construction engine lorry".into(),
                category: "vehicles".into(),
                generated: false,
                pinned: true,
                size_bytes: 245_000,
                last_played_at: 1,
                local_path: Some("packs/dump-truck".into()),
                thumb_path: Some("packs/dump-truck/thumb.jpg".into()),
                archive_uri: None,
                sha256: "builtin-dump-truck".into(),
                visual_format: "jpeg".into(),
                audio_format: "wav".into(),
                ..Default::default()
            },
            PackRecord {
                canonical_id: "jet".into(),
                subject: "jet".into(),
                title: "Jet plane".into(),
                aliases_en: "jet, jet plane, airplane, aeroplane".into(),
                aliases_he: "מטוס, מטוס סילון".into(),
                aliases_ru: "самолёт, самолет, реактивный самолёт".into(),
                qualifier: String::new(),
                tags: "vehicle sky aviation aircraft".into(),
                category: "vehicles".into(),
                generated: false,
                pinned: false,
                size_bytes: 195_000,
                last_played_at: 1,
                local_path: Some("packs/jet".into()),
                thumb_path: Some("packs/jet/thumb.jpg".into()),
                archive_uri: None,
                sha256: "builtin-jet".into(),
                visual_format: "jpeg".into(),
                audio_format: "wav".into(),
                ..Default::default()
            },
            PackRecord {
                canonical_id: "hammer".into(),
                subject: "hammer".into(),
                title: "Hammer on a nail".into(),
                aliases_en: "hammer, hammer on a nail".into(),
                aliases_he: "פטיש, פטיש ומסמר".into(),
                aliases_ru: "молоток, молоток и гвоздь".into(),
                qualifier: String::new(),
                tags: "tool workshop nail bang".into(),
                category: "everyday".into(),
                generated: false,
                pinned: false,
                size_bytes: 165_000,
                last_played_at: 1,
                local_path: Some("packs/hammer".into()),
                thumb_path: Some("packs/hammer/thumb.jpg".into()),
                archive_uri: None,
                sha256: "builtin-hammer".into(),
                visual_format: "jpeg".into(),
                audio_format: "wav".into(),
                ..Default::default()
            },
            PackRecord {
                canonical_id: "lion".into(),
                subject: "lion".into(),
                title: "Lion".into(),
                aliases_en: "lion, lioness".into(),
                aliases_he: "אריה, לביאה".into(),
                aliases_ru: "лев, львица".into(),
                qualifier: String::new(),
                tags: "animal wild big cat safari roar".into(),
                category: "animals".into(),
                generated: false,
                pinned: false,
                size_bytes: 185_000,
                last_played_at: 1,
                local_path: Some("packs/lion".into()),
                thumb_path: Some("packs/lion/thumb.jpg".into()),
                archive_uri: None,
                sha256: "builtin-lion".into(),
                visual_format: "jpeg".into(),
                audio_format: "wav".into(),
                ..Default::default()
            },
        ];

        for rec in defaults {
            match self.get(&rec.canonical_id)? {
                None => self.upsert(&rec)?,
                Some(existing) if existing.sha256.starts_with("builtin-") => {
                    // Upgrade legacy built-in alias strings & normalized categories while preserving user stats.
                    if existing.aliases_en != rec.aliases_en
                        || existing.aliases_he != rec.aliases_he
                        || existing.aliases_ru != rec.aliases_ru
                        || existing.category != rec.category
                    {
                        let mut upgraded = existing;
                        upgraded.aliases_en = rec.aliases_en;
                        upgraded.aliases_he = rec.aliases_he;
                        upgraded.aliases_ru = rec.aliases_ru;
                        upgraded.tags = rec.tags;
                        upgraded.category = rec.category;
                        self.upsert(&upgraded)?;
                    }
                }
                Some(_) => {}
            }
        }
        Ok(())
    }

    pub fn upsert(&self, rec: &PackRecord) -> Result<(), String> {
        let norm_cat = if rec.category.trim().is_empty() {
            "everyday"
        } else {
            crate::state::normalize_pack_category(&rec.category)
        };
        let db = self.db.lock().unwrap();
        db.execute(
            "INSERT INTO packs (
                canonical_id, subject, title, aliases_en, aliases_he, aliases_ru,
                qualifier, tags, category, duration_ms, play_count, created_at_unix, variant_labels,
                generated, pinned, size_bytes, last_played_at,
                local_path, thumb_path, archive_uri, sha256, visual_format, audio_format
            ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23)
            ON CONFLICT(canonical_id) DO UPDATE SET
                subject = excluded.subject,
                title = excluded.title,
                aliases_en = excluded.aliases_en,
                aliases_he = excluded.aliases_he,
                aliases_ru = excluded.aliases_ru,
                qualifier = excluded.qualifier,
                tags = excluded.tags,
                category = excluded.category,
                duration_ms = CASE WHEN excluded.duration_ms > 0 THEN excluded.duration_ms ELSE packs.duration_ms END,
                play_count = MAX(packs.play_count, excluded.play_count),
                created_at_unix = CASE WHEN packs.created_at_unix > 0 THEN packs.created_at_unix ELSE excluded.created_at_unix END,
                variant_labels = excluded.variant_labels,
                generated = excluded.generated,
                pinned = excluded.pinned,
                size_bytes = excluded.size_bytes,
                last_played_at = MAX(packs.last_played_at, excluded.last_played_at),
                local_path = excluded.local_path,
                thumb_path = excluded.thumb_path,
                archive_uri = coalesce(excluded.archive_uri, packs.archive_uri),
                sha256 = excluded.sha256,
                visual_format = excluded.visual_format,
                audio_format = excluded.audio_format",
            params![
                sanitize_text(&rec.canonical_id, 128),
                sanitize_text(&rec.subject, 128),
                sanitize_text(&rec.title, 128),
                sanitize_text(&rec.aliases_en, 256),
                sanitize_text(&rec.aliases_he, 256),
                sanitize_text(&rec.aliases_ru, 256),
                sanitize_text(&rec.qualifier, 128),
                sanitize_text(&rec.tags, 384),
                norm_cat,
                rec.duration_ms as i64,
                rec.play_count as i64,
                rec.created_at_unix as i64,
                sanitize_text(&rec.variant_labels, 512),
                i64::from(rec.generated),
                i64::from(rec.pinned),
                rec.size_bytes as i64,
                rec.last_played_at as i64,
                rec.local_path.as_deref(),
                rec.thumb_path.as_deref(),
                rec.archive_uri.as_deref(),
                sanitize_text(&rec.sha256, 128),
                sanitize_text(&rec.visual_format, 32),
                sanitize_text(&rec.audio_format, 32),
            ],
        )
        .map_err(|e| format!("upsert pack '{}': {e}", rec.canonical_id))?;
        Ok(())
    }

    /// Atomically prepend a new remix `variant_label` onto `variant_labels` and `tags` inside the
    /// SQLite mutex without overwriting concurrent `pinned`, `play_count`, or `last_played_at`
    /// mutations. Inserts `fallback` only if the row does not exist yet.
    pub fn add_variant_label(
        &self,
        canonical_id: &str,
        variant_label: &str,
        fallback: &PackRecord,
    ) -> Result<(), String> {
        let label = sanitize_text(variant_label, 64);
        if label.is_empty() {
            return Ok(());
        }
        let db = self.db.lock().unwrap();
        let existing: Option<(String, String)> = db
            .query_row(
                "SELECT variant_labels, tags FROM packs WHERE canonical_id = ?1",
                params![canonical_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|e| format!("read pack '{canonical_id}' for variant label: {e}"))?;
        if let Some((cur_labels, cur_tags)) = existing {
            let prepend_unique = |raw: &str, cap: usize| -> String {
                let mut items = vec![label.as_str()];
                for item in raw.split(',').map(str::trim) {
                    if !item.is_empty() && !item.eq_ignore_ascii_case(&label) {
                        items.push(item);
                    }
                }
                sanitize_text(&items.join(", "), cap)
            };
            let new_labels = prepend_unique(&cur_labels, 512);
            let new_tags = prepend_unique(&cur_tags, 384);
            db.execute(
                "UPDATE packs SET variant_labels = ?2, tags = ?3 WHERE canonical_id = ?1",
                params![canonical_id, new_labels, new_tags],
            )
            .map_err(|e| format!("update pack '{canonical_id}' variant label: {e}"))?;
            return Ok(());
        }
        drop(db);
        let mut rec = fallback.clone();
        rec.variant_labels = label.clone();
        if rec.tags.trim().is_empty() {
            rec.tags = label;
        } else {
            rec.tags = format!("{label}, {}", rec.tags);
        }
        self.upsert(&rec)
    }

    /// Replace `variant_labels` on an existing row from authoritative disk truth without
    /// clobbering concurrent `play_count`, `pinned`, or `last_played_at` fields.
    pub fn set_variant_labels(
        &self,
        canonical_id: &str,
        variant_labels: &str,
    ) -> Result<(), String> {
        let db = self.db.lock().unwrap();
        db.execute(
            "UPDATE packs SET variant_labels = ?2 WHERE canonical_id = ?1",
            params![canonical_id, sanitize_text(variant_labels, 512)],
        )
        .map_err(|e| format!("set variant labels for '{canonical_id}': {e}"))?;
        Ok(())
    }

    pub fn get(&self, canonical_id: &str) -> Result<Option<PackRecord>, String> {
        let db = self.db.lock().unwrap();
        let sql = format!("SELECT {SELECT_PACK_COLUMNS} FROM packs p WHERE p.canonical_id = ?1");
        db.query_row(&sql, params![canonical_id], row_to_record)
            .optional()
            .map_err(|e| format!("get pack '{canonical_id}': {e}"))
    }

    /// Mark a Pack evicted from local eMMC hot cache (`local_path = NULL`, `thumb_path = NULL`),
    /// strictly preserving its SQLite `packs` + `packs_fts` metadata row and `archive_uri`.
    pub fn mark_evicted(&self, canonical_id: &str) -> Result<(), String> {
        let db = self.db.lock().unwrap();
        db.execute(
            "UPDATE packs SET local_path = NULL, thumb_path = NULL WHERE canonical_id = ?1",
            params![canonical_id],
        )
        .map_err(|e| format!("mark_evicted '{canonical_id}': {e}"))?;
        Ok(())
    }

    /// Restore `local_path` and `thumb_path` after atomic archive re-hydration.
    pub fn mark_rehydrated(
        &self,
        canonical_id: &str,
        local_path: &str,
        thumb_path: Option<&str>,
        size_bytes: u64,
        played_at: u64,
    ) -> Result<(), String> {
        let db = self.db.lock().unwrap();
        db.execute(
            "UPDATE packs SET local_path = ?2, thumb_path = ?3, size_bytes = ?4, last_played_at = ?5
             WHERE canonical_id = ?1",
            params![
                canonical_id,
                local_path,
                thumb_path,
                size_bytes as i64,
                played_at as i64
            ],
        )
        .map_err(|e| format!("mark_rehydrated '{canonical_id}': {e}"))?;
        Ok(())
    }

    /// Toggle whether a Pack is pinned into the 32 MiB pinned reserve (protecting it from LRU eviction).
    pub fn set_pinned(&self, canonical_id: &str, pinned: bool) -> Result<PackRecord, String> {
        let changed = {
            let db = self.db.lock().unwrap();
            db.execute(
                "UPDATE packs SET pinned = ?2 WHERE canonical_id = ?1",
                params![canonical_id, i64::from(pinned)],
            )
            .map_err(|e| format!("set_pinned '{canonical_id}': {e}"))?
        };
        if changed == 0 {
            return Err(format!("pack '{canonical_id}' not found in Pack index"));
        }
        self.get(canonical_id)?
            .ok_or_else(|| format!("pack '{canonical_id}' not found after update"))
    }

    pub fn mark_played(&self, canonical_id: &str, played_at: u64) -> Result<(), String> {
        let db = self.db.lock().unwrap();
        db.execute(
            "UPDATE packs SET last_played_at = ?2, play_count = play_count + 1 WHERE canonical_id = ?1",
            params![canonical_id, played_at as i64],
        )
        .map_err(|e| format!("mark_played '{canonical_id}': {e}"))?;
        Ok(())
    }

    /// List Grid Library Packs ordered pinned favorites first (`pinned DESC`),
    /// then most recently played (`last_played_at DESC`), then `canonical_id ASC`.
    pub fn list_library(&self, limit: usize) -> Result<Vec<PackSearchHit>, String> {
        let limit = limit.clamp(1, 500) as i64;
        let db = self.db.lock().unwrap();
        let sql = format!(
            "SELECT {SELECT_PACK_COLUMNS}
             FROM packs p
             ORDER BY p.pinned DESC, p.last_played_at DESC, p.canonical_id ASC
             LIMIT ?1"
        );
        let mut stmt = db
            .prepare(&sql)
            .map_err(|e| format!("list_library prepare: {e}"))?;
        let records = stmt
            .query_map(params![limit], row_to_record)
            .map_err(|e| format!("list_library query: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("list_library collect: {e}"))?;
        Ok(records.into_iter().map(record_to_hit).collect())
    }

    /// Shared <2 ms SQLite query engine for Touch UI, Companion PWA, and voice `sounds.search`.
    pub fn query_library(&self, req: &PackLibraryQuery) -> Result<PackSearchResponse, String> {
        let db = self.db.lock().unwrap();
        Self::query_library_with_conn(&db, req)
    }

    /// Execute `query_library` and run `f` while holding the SQLite connection lock so no
    /// concurrent `set_pinned` / `upsert` / `delete` can commit between verifying visible pack IDs
    /// and synchronously enqueueing a Screen Eyes frame.
    pub fn query_library_locked_and_then<R>(
        &self,
        req: &PackLibraryQuery,
        f: impl FnOnce(PackSearchResponse) -> Result<R, String>,
    ) -> Result<R, String> {
        let db = self.db.lock().unwrap();
        let resp = Self::query_library_with_conn(&db, req)?;
        f(resp)
    }

    fn query_library_with_conn(
        db: &Connection,
        req: &PackLibraryQuery,
    ) -> Result<PackSearchResponse, String> {
        let start = Instant::now();
        let limit = req.limit.unwrap_or(100).clamp(1, 500) as i64;
        let raw_query = req.query.as_deref().unwrap_or("").trim();
        let norm_cat = req
            .category
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty() && !c.eq_ignore_ascii_case("all"))
            .map(crate::state::normalize_pack_category);

        let mut filters: Vec<&'static str> = Vec::new();
        match req.source {
            PackSourceFilter::All => {}
            PackSourceFilter::Custom => filters.push("p.generated = 1"),
            PackSourceFilter::BuiltIn => filters.push("p.generated = 0"),
            PackSourceFilter::Pinned => filters.push("p.pinned = 1"),
        }
        if norm_cat.is_some() {
            filters.push("p.category = ?2");
        }

        let records: Vec<PackRecord> = if !raw_query.is_empty() && raw_query != "*" {
            if let Some(fts) = build_pack_fts_query(raw_query) {
                let mut where_parts = vec!["packs_fts MATCH ?1"];
                where_parts.extend(filters.iter().copied());
                let where_clause = where_parts.join(" AND ");
                let limit_param = if norm_cat.is_some() { "?3" } else { "?2" };
                let sql = format!(
                    "SELECT {SELECT_PACK_COLUMNS}
                     FROM packs_fts
                     JOIN packs p ON p.rowid = packs_fts.rowid
                     WHERE {where_clause}
                     ORDER BY bm25(packs_fts) - (CASE WHEN p.local_path IS NOT NULL THEN 0.5 ELSE 0.0 END), {}
                     LIMIT {limit_param}",
                    req.sort.order_by_sql()
                );
                let mut stmt = db
                    .prepare(&sql)
                    .map_err(|e| format!("query_library fts prepare: {e}"))?;
                let mut run = |q_str: &str| -> Result<Vec<PackRecord>, String> {
                    if let Some(cat) = norm_cat {
                        stmt.query_map(params![q_str, cat, limit], row_to_record)
                            .map_err(|e| format!("query_library fts run: {e}"))?
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(|e| format!("query_library fts read: {e}"))
                    } else {
                        stmt.query_map(params![q_str, limit], row_to_record)
                            .map_err(|e| format!("query_library fts run: {e}"))?
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(|e| format!("query_library fts read: {e}"))
                    }
                };
                let strict = run(&fts.and_query)?;
                if !strict.is_empty() || fts.or_query == fts.and_query {
                    strict
                } else {
                    run(&fts.or_query)?
                }
            } else {
                Vec::new()
            }
        } else {
            let where_clause = if filters.is_empty() {
                String::new()
            } else {
                format!("WHERE {}", filters.join(" AND "))
            };
            let sql = format!(
                "SELECT {SELECT_PACK_COLUMNS}
                 FROM packs p
                 {where_clause}
                 ORDER BY {}
                 LIMIT ?1",
                req.sort.order_by_sql()
            );
            let mut stmt = db
                .prepare(&sql)
                .map_err(|e| format!("query_library list prepare: {e}"))?;
            if let Some(cat) = norm_cat {
                stmt.query_map(params![limit, cat], row_to_record)
                    .map_err(|e| format!("query_library list run: {e}"))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("query_library list read: {e}"))?
            } else {
                stmt.query_map(params![limit], row_to_record)
                    .map_err(|e| format!("query_library list run: {e}"))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("query_library list read: {e}"))?
            }
        };

        let query_us = start.elapsed().as_micros() as u64;
        let matches = records.into_iter().map(record_to_hit).collect();
        Ok(PackSearchResponse {
            query: raw_query.to_string(),
            query_us,
            matches,
        })
    }

    /// Return close title/subject/alias/variant-label candidates for model-first disambiguation
    /// (e.g. `"truck"` -> `dump-truck`, `fire-truck`, `garbage-truck`).
    ///
    /// STRICTLY excludes broad `tags` (so `"cat"` NEVER treats `"lion"` with tag `"big cat"` as
    /// a close candidate).
/// Bounded Levenshtein edit distance `<= 1` over Unicode scalar values (covers single-letter
/// ASR insertions, deletions, or substitutions such as Hebrew `"ספרה"` <-> `"פרה"`).
fn edit_distance_le_one(a: &str, b: &str) -> bool {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let (al, bl) = (ac.len(), bc.len());
    if al.abs_diff(bl) > 1 {
        return false;
    }
    if al == bl {
        let mut diffs = 0usize;
        for (x, y) in ac.iter().zip(bc.iter()) {
            if x != y {
                diffs += 1;
                if diffs > 1 {
                    return false;
                }
            }
        }
        return diffs <= 1;
    }
    let (short, long) = if al < bl { (&ac, &bc) } else { (&bc, &ac) };
    let (mut i, mut j, mut skipped) = (0usize, 0usize, false);
    while i < short.len() && j < long.len() {
        if short[i] == long[j] {
            i += 1;
            j += 1;
        } else if skipped {
            return false;
        } else {
            skipped = true;
            j += 1;
        }
    }
    true
}

    pub fn find_close_candidates(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<PackSearchHit>, String> {
        Ok(self.find_close_candidates_classified(query, limit)?.0)
    }

    /// Returns `(hits, partial_token_only)`. When `partial_token_only` is `true`, every hit came
    /// solely from matching one substantive word of a multi-word query (e.g. `"sea lion"` ->
    /// `lion` or `"tiger gate"` -> `tiger`); callers MUST treat those as clarification-only
    /// `cache_miss` suggestions and NEVER auto-substitute them via `ambiguous_miss`.
    pub fn find_close_candidates_classified(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<(Vec<PackSearchHit>, bool), String> {
        let q_norm = normalize_exact_phrase(query);
        if q_norm.chars().count() < 2 {
            return Ok((Vec::new(), false));
        }
        let q_tokens: Vec<&str> = q_norm.split_whitespace().collect();
        let records = self.list_all_records()?;
        let mut hits: Vec<(bool, u64, PackRecord)> = Vec::new();
        let mut partial_token_only = false;
        for rec in &records {
            if rec.local_path.is_none() {
                continue;
            }
            let haystacks = [
                normalize_exact_phrase(&rec.subject),
                normalize_exact_phrase(&rec.title),
                normalize_exact_phrase(&rec.aliases_en),
                normalize_exact_phrase(&rec.aliases_he),
                normalize_exact_phrase(&rec.aliases_ru),
                normalize_exact_phrase(&rec.variant_labels),
            ];
            let matched = haystacks.iter().any(|h| {
                if h.is_empty() {
                    return false;
                }
                let words: Vec<&str> = h.split_whitespace().collect();
                q_tokens.iter().all(|qt| {
                    words
                        .iter()
                        .any(|w| *w == *qt || (qt.chars().count() >= 4 && w.starts_with(qt)))
                })
            });
            if matched {
                hits.push((rec.pinned, rec.last_played_at, rec.clone()));
            }
        }
        // Multi-word partial-token fallback (e.g. "tiger gate" -> `tiger`, "sea lion" -> `lion`):
        // when all-token matching finds nothing on a >= 2 word query, match any substantive
        // non-stopword token directly against an installed pack's exact subject/title/alias token.
        // Marked `partial_token_only = true` so `sounds.play` surfaces clarification-only
        // `cache_miss` candidates instead of auto-substituting a different animal via `ambiguous_miss`.
        if hits.is_empty() && q_tokens.len() >= 2 {
            let substantive: Vec<&str> = q_tokens
                .iter()
                .copied()
                .filter(|qt| {
                    let min_len = if qt.is_ascii() { 3 } else { 2 };
                    qt.chars().count() >= min_len
                        && !matches!(
                            *qt,
                            "the"
                                | "and"
                                | "for"
                                | "with"
                                | "sound"
                                | "sounds"
                                | "noise"
                                | "noises"
                                | "voice"
                                | "animal"
                                | "like"
                                | "make"
                                | "makes"
                                | "play"
                                | "hear"
                                | "צליל"
                                | "צלילים"
                                | "קול"
                                | "קולות"
                                | "חיה"
                                | "של"
                                | "איך"
                                | "עושה"
                                | "звук"
                                | "звуки"
                                | "голос"
                                | "животное"
                                | "как"
                                | "делает"
                        )
                })
                .collect();
            if !substantive.is_empty() {
                for rec in &records {
                    if rec.local_path.is_none() {
                        continue;
                    }
                    let exact_names = [
                        normalize_exact_phrase(&rec.subject),
                        normalize_exact_phrase(&rec.title),
                        normalize_exact_phrase(&rec.aliases_en),
                        normalize_exact_phrase(&rec.aliases_he),
                        normalize_exact_phrase(&rec.aliases_ru),
                    ];
                    let token_matched = exact_names.iter().any(|h| {
                        h.split_whitespace()
                            .any(|w| substantive.iter().any(|qt| w == *qt))
                    });
                    if token_matched {
                        hits.push((rec.pinned, rec.last_played_at, rec.clone()));
                    }
                }
                if !hits.is_empty() && substantive.len() > 1 {
                    partial_token_only = true;
                }
            }
        }
        // Bounded 1-edit ASR sibilant-bleed / typo fallback strictly for non-ASCII single-word
        // subjects (e.g. Hebrew "ספרה" -> "פרה" cow when "עושה פרה" bleeds /s/).
        // ASCII / English subjects are excluded so distinct catalog animals within edit distance 1
        // (cat/car, monkey/donkey, moose/goose, moose/mouse) never suppress legitimate creation.
        if hits.is_empty()
            && q_tokens.len() == 1
            && !q_tokens[0].is_ascii()
            && (4..=12).contains(&q_tokens[0].chars().count())
        {
            let qt = q_tokens[0];
            let qt_len = qt.chars().count();
            for rec in &records {
                if rec.local_path.is_none() {
                    continue;
                }
                let haystacks = [
                    normalize_exact_phrase(&rec.subject),
                    normalize_exact_phrase(&rec.title),
                    normalize_exact_phrase(&rec.aliases_en),
                    normalize_exact_phrase(&rec.aliases_he),
                    normalize_exact_phrase(&rec.aliases_ru),
                ];
                let fuzzy_matched = haystacks.iter().any(|h| {
                    h.split_whitespace().any(|w| {
                        if w.is_ascii() {
                            return false;
                        }
                        let w_len = w.chars().count();
                        if qt_len >= 4 && w_len >= 4 {
                            Self::edit_distance_le_one(qt, w)
                        } else {
                            // 1-char prefix bleed such as Hebrew "ספרה" (4) -> "פרה" (3).
                            qt_len == w_len + 1 && w_len >= 3 && qt.ends_with(w)
                        }
                    })
                });
                if fuzzy_matched {
                    hits.push((rec.pinned, rec.last_played_at, rec.clone()));
                }
            }
        }
        hits.sort_by(|a, b| {
            (b.0, b.1, a.2.title.to_lowercase()).cmp(&(a.0, a.1, b.2.title.to_lowercase()))
        });
        hits.truncate(limit.clamp(1, 24));
        Ok((
            hits.into_iter().map(|(_, _, r)| record_to_hit(r)).collect(),
            partial_token_only,
        ))
    }

    /// Compact category counts + recent/custom highlights for ~80-token prompt injection.
    pub fn category_digest(
        &self,
        recent_limit: usize,
    ) -> Result<(Vec<(String, usize)>, Vec<String>), String> {
        let db = self.db.lock().unwrap();
        let mut cat_stmt = db
            .prepare(
                "SELECT category, COUNT(*) FROM packs WHERE local_path IS NOT NULL GROUP BY category ORDER BY COUNT(*) DESC, category ASC",
            )
            .map_err(|e| format!("category_digest cats: {e}"))?;
        let cats: Vec<(String, usize)> = cat_stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?.max(0) as usize)))
            .map_err(|e| format!("category_digest query: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("category_digest collect: {e}"))?;

        let mut recent_stmt = db
            .prepare(
                "SELECT canonical_id FROM packs WHERE local_path IS NOT NULL
                 ORDER BY generated DESC, last_played_at DESC, play_count DESC, canonical_id ASC
                 LIMIT ?1",
            )
            .map_err(|e| format!("category_digest recent: {e}"))?;
        let recent: Vec<String> = recent_stmt
            .query_map(params![recent_limit.clamp(1, 24) as i64], |r| r.get(0))
            .map_err(|e| format!("category_digest recent query: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("category_digest recent collect: {e}"))?;
        Ok((cats, recent))
    }

    /// Fast (<2 ms) SQLite FTS5 keyword search across EN/HE/RU aliases, subjects, qualifiers, and tags.
    /// Empty or `"*"` queries return the pinned-first Grid Library ordering (`pinned DESC, last_played_at DESC`).
    pub fn search(&self, query: &str, limit: usize) -> Result<PackSearchResponse, String> {
        let start = Instant::now();
        let trimmed = query.trim();
        if trimmed.is_empty() || trimmed == "*" {
            let matches = self.list_library(limit)?;
            return Ok(PackSearchResponse {
                query: query.to_string(),
                query_us: start.elapsed().as_micros() as u64,
                matches,
            });
        }

        let limit = limit.clamp(1, 50) as i64;
        let db = self.db.lock().unwrap();

        let records: Vec<PackRecord> = if let Some(fts) = build_pack_fts_query(trimmed) {
            let mut stmt = db
                .prepare_cached(SEARCH_PACKS_FTS_SQL)
                .map_err(|e| format!("prepare packs_fts search: {e}"))?;

            let strict_rows = stmt
                .query_map(params![fts.and_query, limit], row_to_record)
                .map_err(|e| format!("run packs_fts AND: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("read packs_fts AND: {e}"))?;

            if !strict_rows.is_empty() || fts.or_query == fts.and_query {
                strict_rows
            } else {
                stmt.query_map(params![fts.or_query, limit], row_to_record)
                    .map_err(|e| format!("run packs_fts OR: {e}"))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("read packs_fts OR: {e}"))?
            }
        } else {
            let sql = format!(
                "SELECT {SELECT_PACK_COLUMNS}
                 FROM packs p
                 ORDER BY p.pinned DESC, p.last_played_at DESC, p.canonical_id ASC
                 LIMIT ?1"
            );
            let mut stmt = db
                .prepare(&sql)
                .map_err(|e| format!("list packs: {e}"))?;
            stmt.query_map(params![limit], row_to_record)
                .map_err(|e| format!("query packs: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("collect packs: {e}"))?
        };

        let query_us = start.elapsed().as_micros() as u64;
        let matches = records.into_iter().map(record_to_hit).collect();

        Ok(PackSearchResponse {
            query: query.to_string(),
            query_us,
            matches,
        })
    }

    /// Delete one Pack row from SQLite (`packs` + `packs_fts` via trigger).
    pub fn delete(&self, canonical_id: &str) -> Result<bool, String> {
        let db = self.db.lock().unwrap();
        let rows = db
            .execute("DELETE FROM packs WHERE canonical_id = ?1", params![canonical_id])
            .map_err(|e| format!("delete pack '{canonical_id}': {e}"))?;
        Ok(rows > 0)
    }

    /// List all Pack records currently in the index.
    pub fn list_all_records(&self) -> Result<Vec<PackRecord>, String> {
        let db = self.db.lock().unwrap();
        let sql = format!("SELECT {SELECT_PACK_COLUMNS} FROM packs p ORDER BY p.canonical_id ASC");
        let mut stmt = db
            .prepare(&sql)
            .map_err(|e| format!("list_all_records prepare: {e}"))?;
        let records = stmt
            .query_map([], row_to_record)
            .map_err(|e| format!("list_all_records query: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("list_all_records collect: {e}"))?;
        Ok(records)
    }

    /// Reconcile the SQLite Pack index against `packs_dir` on disk, purging stale/phantom
    /// rows whose media files do NOT exist on disk (keeping archived rows evicted if their
    /// archive directory actually exists). Returns the list of purged `canonical_id`s.
    pub fn reconcile_disk(&self, packs_dir: &Path) -> Result<Vec<String>, String> {
        let records = self.list_all_records()?;
        let mut purged = Vec::new();
        for rec in records {
            let local_exists = pack_dir_has_real_media(packs_dir, &rec);
            if local_exists {
                continue;
            }
            let archive_exists = rec.archive_uri.as_deref().is_some_and(|uri| {
                let p = uri.strip_prefix("file://").unwrap_or(uri);
                let ap = Path::new(p);
                ap.is_dir() && (ap.join("pack.toml").is_file() || ap.join("manifest.json").is_file())
            });
            if archive_exists {
                if rec.local_path.is_some() {
                    self.mark_evicted(&rec.canonical_id)?;
                }
            } else {
                self.delete(&rec.canonical_id)?;
                purged.push(rec.canonical_id);
            }
        }
        if !purged.is_empty() {
            let _ = self.checkpoint_wal_truncate();
        }
        Ok(purged)
    }

    /// Reconcile stale rows and scan `packs_dir` (and legacy `packs_dir/installed`) for every valid
    /// on-disk Sound Pack (`pack.toml` / `manifest.json`), registering each into `sounds` and
    /// upserting its localized EN/HE/RU metadata & aliases into SQLite FTS5.
    pub fn sync_disk_packs(
        &self,
        packs_dir: &Path,
        sounds: &crate::state::SoundsCatalog,
    ) -> Result<usize, String> {
        for root in [packs_dir.to_path_buf(), packs_dir.join("installed")] {
            if crate::sound_source::repair_installed(&root).is_err() {
                log::warn!(event="sounds_recording_repair_failed"; "Keeping unverified audio out of playback");
            }
        }
        for id in self.reconcile_disk(packs_dir)? {
            sounds.remove_pack(&id);
        }
        let mut dirs_to_scan = Vec::new();
        for base in [packs_dir.to_path_buf(), packs_dir.join("installed")] {
            if let Ok(read) = std::fs::read_dir(&base) {
                for entry in read.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        let name = entry.file_name();
                        let name_s = name.to_string_lossy();
                        if name_s.starts_with('.')
                            || matches!(name_s.as_ref(), "installed" | "staging")
                        {
                            continue;
                        }
                        dirs_to_scan.push(path);
                    }
                }
            }
        }
        dirs_to_scan.sort();

        let mut loaded = 0usize;
        for dir in dirs_to_scan {
            let Ok(entry) = crate::state::SoundPackEntry::from_pack_dir(&dir) else {
                // The file names can still exist after a manifest disqualifies
                // every take. Retire only the row bound to this actual directory.
                if let Some(id) = dir.file_name().and_then(|name| name.to_str())
                    && let Some(row) = self.get(id)?
                    && row.local_path.as_deref().map(Path::new) == Some(dir.as_path())
                {
                    if row.archive_uri.is_some() {
                        self.mark_evicted(id)?;
                    } else {
                        self.delete(id)?;
                    }
                    sounds.remove_pack(id);
                }
                continue;
            };
            let raw_toml = std::fs::read_to_string(dir.join("pack.toml")).ok();
            let toml_meta = raw_toml
                .as_deref()
                .and_then(|raw| toml::from_str::<crate::state::SoundPackTomlManifest>(raw).ok());

            let aliases_for = |lang: &str| -> String {
                let mut terms: Vec<String> = toml_meta
                    .as_ref()
                    .and_then(|m| m.aliases.get(lang))
                    .cloned()
                    .unwrap_or_default();
                if let Some(t) = entry.titles.get(lang)
                    && !terms.iter().any(|x| x.eq_ignore_ascii_case(t))
                {
                    terms.push(t.clone());
                }
                if lang == "he" && entry.titles.get("he").is_some_and(|s| s == "משק כנפיים") {
                    terms.extend(["נפנוף כנפיים".into(), "כנפיים מתנפנפות".into()]);
                }
                if lang == "en" {
                    let spaced = entry.id.replace(['-', '_'], " ");
                    if !terms.iter().any(|x| x.eq_ignore_ascii_case(&spaced)) {
                        terms.push(spaced);
                    }
                }
                terms.join(", ")
            };

            let thumb_path = entry
                .images
                .first()
                .and_then(|img| img.thumb_path.clone())
                .or_else(|| {
                    ["thumb.webp", "thumb.png", "thumb.jpg"]
                        .iter()
                        .map(|f| dir.join(f))
                        .find(|p| p.is_file())
                        .map(|p| p.display().to_string())
                });
            let variant_labels_vec: Vec<String> = entry
                .images
                .iter()
                .flat_map(|img| entry.variant_names(img))
                .map(String::from)
                .collect();
            let variant_labels = variant_labels_vec.join(", ");
            let mut tags_vec = entry.tags.clone();
            for lbl in &variant_labels_vec {
                if !tags_vec.iter().any(|t| t.eq_ignore_ascii_case(lbl)) {
                    tags_vec.push(lbl.clone());
                }
            }
            let tags = tags_vec.join(", ");
            let category = entry
                .category
                .as_deref()
                .map(crate::state::normalize_pack_category)
                .unwrap_or("everyday")
                .to_string();
            let duration_ms = entry
                .takes
                .iter()
                .map(|t| t.duration_ms)
                .find(|&d| d > 0)
                .unwrap_or(0);
            let created_at_unix = std::fs::metadata(&dir)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let existing_row = self.get(&entry.id).ok().flatten();
            let visual_format = Path::new(&entry.visual_path)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("webp")
                .to_ascii_lowercase();
            let audio_format = entry
                .takes
                .first()
                .and_then(|t| Path::new(&t.path).extension().and_then(|e| e.to_str()))
                .unwrap_or("ogg")
                .to_ascii_lowercase();

            let mut size_bytes = 0u64;
            for img in &entry.images {
                if let Ok(m) = std::fs::metadata(&img.path) {
                    size_bytes += m.len();
                }
            }
            for take in &entry.takes {
                if let Ok(m) = std::fs::metadata(&take.path) {
                    size_bytes += m.len();
                }
            }

            let rec = PackRecord {
                canonical_id: entry.id.clone(),
                subject: entry.subject.clone(),
                title: entry.title.clone(),
                aliases_en: aliases_for("en"),
                aliases_he: aliases_for("he"),
                aliases_ru: aliases_for("ru"),
                qualifier: entry.qualifier.clone().unwrap_or_default(),
                tags,
                category,
                duration_ms,
                play_count: existing_row.as_ref().map(|r| r.play_count).unwrap_or(0),
                created_at_unix: existing_row
                    .as_ref()
                    .map(|r| r.created_at_unix)
                    .filter(|&ts| ts > 0)
                    .unwrap_or(created_at_unix),
                variant_labels,
                generated: entry.generated,
                pinned: existing_row.as_ref().map(|r| r.pinned).unwrap_or(entry.pinned),
                size_bytes,
                last_played_at: existing_row.as_ref().map(|r| r.last_played_at).unwrap_or(0),
                local_path: Some(dir.display().to_string()),
                thumb_path,
                // A repaired live copy can differ from the archived bytes.
                // Preserve the archive's original digest through later scans.
                sha256: existing_row
                    .as_ref()
                    .filter(|r| r.archive_uri.is_some())
                    .map(|r| r.sha256.clone())
                    .unwrap_or_default(),
                archive_uri: existing_row.and_then(|r| r.archive_uri),
                visual_format,
                audio_format,
            };
            self.upsert(&rec)?;
            sounds.register_pack(entry);
            loaded += 1;
        }
        let _ = self.checkpoint_wal_truncate();
        Ok(loaded)
    }

    /// Shared by the appliance and silent replay. Try the complete request
    /// first, both compound spellings next, then a canonical subtype such
    /// as rooster. Never broaden a missing subtype to the bare subject.
    pub(crate) fn resolve_sound_request(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        lang: Option<&str>,
    ) -> Result<Option<PackSearchHit>, String> {
        let found = self.resolve_for_play_for_lang(subject, qualifier, lang)?;
        let Some(q) = qualifier.map(str::trim).filter(|q| !q.is_empty()) else {
            return Ok(found);
        };
        if found.as_ref().is_some_and(|hit| hit.matched_variant.is_none()) {
            return Ok(found);
        }
        let subject = subject.trim();
        if !subject.is_empty() {
            for phrase in [format!("{subject} {q}"), format!("{q} {subject}")] {
                if let Some(hit) = self.resolve_for_play_for_lang(&phrase, None, lang)?
                    && hit.matched_variant.is_none()
                {
                    return Ok(Some(hit));
                }
            }
        }
        // A qualifier alone may name a dedicated pack (chicken/rooster, dog/golden-retriever),
        // outranking a photo variant inside another pack, but never a photo on an unrelated pack.
        if let Some(hit) = self
            .resolve_for_play_for_lang(q, None, lang)?
            .filter(|hit| hit.matched_variant.is_none())
        {
            return Ok(Some(hit));
        }
        Ok(found)
    }

    /// Strict exact subject resolution for `sounds.play(subject, qualifier?)`.
    ///
    /// Matches an exact photo label alone or paired with its pack, exact `canonical_id`,
    /// normalized exact `subject`, normalized exact `title`,
    /// or exact whole-token/whole-phrase alias in `aliases_en`/`aliases_he`/`aliases_ru`
    /// (with Hebrew ktiv male/haser & optional `ה-` prefix normalization and Russian `ё↔е`
    /// normalization). NEVER matches broad descriptive `tags` (e.g. `"big cat"` on `"lion"`)
    /// and disables fuzzy edit distance on short words (≤ 4 chars) so `"cat"` NEVER substitutes
    /// `"lion"`.
    pub fn resolve_for_play(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<Option<PackSearchHit>, String> {
        self.resolve_for_play_for_lang(subject, qualifier, None)
    }

    /// Strict exact subject resolution with optional preferred language hint (`"en"`, `"he"`, `"ru"`).
    pub fn resolve_for_play_for_lang(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        lang: Option<&str>,
    ) -> Result<Option<PackSearchHit>, String> {
        let subj_trimmed = subject.trim();
        if subj_trimmed.is_empty() {
            return Ok(None);
        }
        let qual = qualifier
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(normalize_exact_phrase);

        let query_norm = normalize_exact_phrase(subj_trimmed);
        let query_slug = crate::state::normalize_subject(subj_trimmed);
        if query_norm.is_empty() && query_slug.is_empty() {
            return Ok(None);
        }

        let records = self.list_all_records()?;
        let preferred_lang = lang.map(crate::state::normalize_lang_tag);

        let mut best: Option<(u8, PackSearchHit)> = None;
        for rec in records {
            let rec_qual_norm = if rec.qualifier.trim().is_empty() {
                None
            } else {
                Some(normalize_exact_phrase(&rec.qualifier))
            };

            // A qualified pack still needs its own qualifier or full name.
            // An unqualified pack must satisfy a requested qualifier with a photo.
            if qual.is_some() && rec_qual_norm.is_none() && rec.variant_labels.is_empty() {
                continue;
            }
            let mut rank = pack_name_rank(&rec, &query_norm, &query_slug, preferred_lang.as_deref());
            let mut matched_variant = None;
            if let Some(rq) = rec_qual_norm.as_deref() {
                if qual.as_deref().is_some_and(|want| !qualifier_matches(want, rq)) {
                    continue;
                }
                let full = format!("{} {rq}", normalize_exact_phrase(&rec.subject));
                if rec.canonical_id == query_slug || exact_phrase_eq(&query_norm, &full) {
                    rank = Some(0);
                } else if qual.is_none() {
                    continue;
                }
            } else if let Some(want) = qual.as_deref() {
                if rank.is_none() || want.is_empty() {
                    continue;
                }
                matched_variant = variant_labels(&rec.variant_labels)
                    .find(|label| normalize_exact_phrase(label) == want);
                if matched_variant.is_none() {
                    continue;
                }
            } else if rank.is_none()
                && let Some(label) = subject_variant(&rec, &query_norm)
            {
                // Dedicated pack names and aliases outrank a photo in another pack, and a pack
                // matched directly by name/alias/title must never lock onto a self-named photo.
                rank = Some(3);
                matched_variant = Some(label);
            }

            if let Some(r) = rank {
                let score = (r, rec.local_path.is_none(), std::cmp::Reverse(rec.last_played_at));
                if best.as_ref().is_none_or(|(br, hit)| {
                    score < (*br, !hit.local_cached, std::cmp::Reverse(hit.last_played_at))
                }) {
                    let matched_variant = matched_variant.map(str::to_owned);
                    let mut hit = record_to_hit(rec);
                    hit.matched_variant = matched_variant;
                    best = Some((r, hit));
                }
            }
        }

        Ok(best.map(|(_, hit)| hit))
    }
}

/// 0 = canonical ID or subject, 1 = preferred language alias, 2 = other alias or title.
/// Never use descriptive tags as a pack identity.
fn pack_name_rank(rec: &PackRecord, query: &str, slug: &str, lang: Option<&str>) -> Option<u8> {
    if (!slug.is_empty() && rec.canonical_id == slug)
        || exact_phrase_eq(query, &normalize_exact_phrase(&rec.subject))
    {
        return Some(0);
    }
    let multiword = rec.subject.split_whitespace().count() > 1;
    [
        ("en", &rec.aliases_en),
        ("he", &rec.aliases_he),
        ("ru", &rec.aliases_ru),
    ]
    .into_iter()
    .filter(|(_, aliases)| alias_field_exact_match(aliases, query, multiword))
    .map(|(code, _)| if lang == Some(code) { 1 } else { 2 })
    .min()
    .or_else(|| exact_phrase_eq(query, &normalize_exact_phrase(&rec.title)).then_some(2))
}

/// Consume a whole label and, if present, a whole name of this same pack.
fn subject_variant<'a>(rec: &'a PackRecord, query: &str) -> Option<&'a str> {
    variant_labels(&rec.variant_labels).find(|label| {
        let label = normalize_exact_phrase(label);
        if label.is_empty() {
            return false;
        }
        if query == label {
            return true;
        }
        let base = query
            .strip_prefix(&label)
            .and_then(|s| s.strip_prefix(' '))
            .or_else(|| query.strip_suffix(&label).and_then(|s| s.strip_suffix(' ')));
        base.is_some_and(|base| {
            pack_name_rank(rec, base, &crate::state::normalize_subject(base), None).is_some()
        })
    })
}

fn variant_labels(raw: &str) -> impl Iterator<Item = &str> {
    raw.split([',', ';']).map(str::trim).filter(|s| !s.is_empty())
}

fn pack_dir_has_real_media(packs_dir: &Path, rec: &PackRecord) -> bool {
    let mut candidates = vec![
        packs_dir.join(&rec.canonical_id),
        packs_dir.join("installed").join(&rec.canonical_id),
    ];
    if let Some(ref lp) = rec.local_path {
        let lp_path = Path::new(lp);
        if lp_path.is_absolute() {
            candidates.insert(0, lp_path.to_path_buf());
        } else {
            candidates.push(packs_dir.join(lp_path));
            if let Some(parent) = packs_dir.parent() {
                candidates.push(parent.join(lp_path));
            }
        }
    }
    candidates.into_iter().any(|dir| {
        if !dir.is_dir() {
            return false;
        }
        let has_visual = ["visual.webp", "visual.jpg", "visual.jpeg", "visual.png"]
            .iter()
            .any(|f| dir.join(f).is_file())
            || ["images", "photos"].iter().any(|sub| {
                dir.join(sub).is_dir()
                    && std::fs::read_dir(dir.join(sub))
                        .ok()
                        .into_iter()
                        .flatten()
                        .flatten()
                        .any(|e| e.path().is_file())
            });
        if !has_visual {
            return false;
        }
        let has_audio_in = |d: &Path| {
            std::fs::read_dir(d)
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .any(|e| {
                    let p = e.path();
                    p.is_file()
                        && p.extension().and_then(|x| x.to_str()).is_some_and(|ext| {
                            ext.eq_ignore_ascii_case("wav")
                                || ext.eq_ignore_ascii_case("ogg")
                                || ext.eq_ignore_ascii_case("opus")
                        })
                })
        };
        has_audio_in(&dir) || has_audio_in(&dir.join("takes"))
    })
}

/// Normalize a phrase for strict multilingual matching:
/// - Strips Hebrew niqqud/cantillation marks (`\u{0591}..=\u{05C7}`)
/// - Normalizes Russian `ё` -> `е`
/// - Normalizes Hebrew ktiv male/haser doubled matres lectionis (`וו` -> `ו`, `יי` -> `י`)
/// - Strips optional Hebrew definite prefix `ה-` on words with >= 3 remaining chars
/// - Strips leading English articles (`a`, `an`, `the`)
pub fn normalize_exact_phrase(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    for ch in raw.trim().to_lowercase().chars() {
        // Strip Hebrew diacritics / niqqud.
        if ('\u{0591}'..='\u{05C7}').contains(&ch) {
            continue;
        }
        let mapped = match ch {
            'ё' => 'е',
            '-' | '_' => ' ',
            other if other.is_alphanumeric() || other.is_whitespace() => other,
            _ => ' ',
        };
        cleaned.push(mapped);
    }

    let mut words: Vec<String> = cleaned
        .split_whitespace()
        .map(normalize_single_token)
        .filter(|w| !w.is_empty())
        .collect();

    if words.len() > 1 && matches!(words[0].as_str(), "a" | "an" | "the") {
        words.remove(0);
    }
    words.join(" ")
}

fn normalize_single_token(token: &str) -> String {
    let mut t = token.to_string();
    let is_hebrew = t.chars().any(|c| ('\u{05D0}'..='\u{05EA}').contains(&c));
    if is_hebrew {
        // Collapse doubled vav / yod (ktiv male vs haser: ברווז <-> ברוז, חייזר <-> חיזר, לווייתן <-> לוייתן).
        while t.contains("וו") {
            t = t.replace("וו", "ו");
        }
        while t.contains("יי") {
            t = t.replace("יי", "י");
        }
        // Strip optional Hebrew definite article `ה-` when at least 3 Hebrew chars remain.
        if let Some(rest) = t.strip_prefix('ה')
            && rest.chars().count() >= 3
        {
            t = rest.to_string();
        }
    }
    t
}

fn singularize_en_word(w: &str) -> &str {
    if w.is_ascii() && w.len() > 3 && w.ends_with('s') && !w.ends_with("ss") {
        &w[..w.len() - 1]
    } else {
        w
    }
}

fn exact_phrase_eq(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    // Allow exact singular/plural equivalence for English single-word subjects (e.g. "ducks" <-> "duck").
    if !a.contains(' ') && !b.contains(' ') {
        if singularize_en_word(a) == singularize_en_word(b) {
            return true;
        }
        // Allow Hebrew ktiv haser/male single-vowel difference ONLY on longer Hebrew words (>= 5 chars)
        // where consonant skeletons match (never on short words <= 4 chars!).
        let a_chars = a.chars().count();
        let b_chars = b.chars().count();
        if a_chars >= 5
            && b_chars >= 5
            && a.chars().all(|c| ('\u{05D0}'..='\u{05EA}').contains(&c))
            && b.chars().all(|c| ('\u{05D0}'..='\u{05EA}').contains(&c))
            && hebrew_consonant_skeleton(a) == hebrew_consonant_skeleton(b)
        {
            return true;
        }
    }
    false
}

fn hebrew_consonant_skeleton(word: &str) -> String {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::new();
    out.push(first);
    for ch in chars {
        if ch != 'ו' && ch != 'י' {
            out.push(ch);
        }
    }
    out
}

fn qualifier_matches(want: &str, have: &str) -> bool {
    if want == have || have.contains(want) || want.contains(have) {
        return true;
    }
    false
}

/// Match `query_norm` against an alias field (`aliases_en`, `aliases_he`, `aliases_ru`).
///
/// Supports comma/semicolon-separated exact phrases (`"dump truck, dumper, tipper truck"` ->
/// matches `"dump truck"`, `"dumper"`, `"tipper truck"`, NEVER a partial word of a phrase) AND
/// legacy space-separated single-word alias lists (e.g. `"ברווז געגוע"` -> matches `"ברווז"`).
fn alias_field_exact_match(raw_aliases: &str, query_norm: &str, multiword_subject: bool) -> bool {
    let trimmed = raw_aliases.trim();
    if trimmed.is_empty() || query_norm.is_empty() {
        return false;
    }
    if trimmed.contains(',') || trimmed.contains(';') {
        return trimmed
            .split([',', ';'])
            .map(normalize_exact_phrase)
            .filter(|a| !a.is_empty())
            .any(|alias| exact_phrase_eq(query_norm, &alias));
    }
    let full = normalize_exact_phrase(trimmed);
    if exact_phrase_eq(query_norm, &full) {
        return true;
    }
    // Legacy space-separated aliases: match exact whole token only for single-word subjects
    // (or exact whole-token non-ASCII aliases like `"משאית"`).
    if !query_norm.contains(' ') && (!multiword_subject || !query_norm.is_ascii()) {
        return full
            .split_whitespace()
            .any(|tok| exact_phrase_eq(query_norm, tok));
    }
    false
}

fn ensure_v3_columns(conn: &Connection) -> Result<(), String> {
    let migrations: [(&str, &str); 6] = [
        ("thumb_path", "ALTER TABLE packs ADD COLUMN thumb_path TEXT"),
        (
            "category",
            "ALTER TABLE packs ADD COLUMN category TEXT NOT NULL DEFAULT 'everyday'",
        ),
        (
            "duration_ms",
            "ALTER TABLE packs ADD COLUMN duration_ms INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "play_count",
            "ALTER TABLE packs ADD COLUMN play_count INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "created_at_unix",
            "ALTER TABLE packs ADD COLUMN created_at_unix INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "variant_labels",
            "ALTER TABLE packs ADD COLUMN variant_labels TEXT NOT NULL DEFAULT ''",
        ),
    ];
    for (col, ddl) in migrations {
        let has_col: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('packs') WHERE name = ?1")
            .map_err(|e| format!("check {col} column: {e}"))?
            .exists(params![col])
            .map_err(|e| format!("query {col} column: {e}"))?;
        if !has_col {
            conn.execute_batch(ddl)
                .map_err(|e| format!("migrate add {col}: {e}"))?;
        }
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_packs_cat_sort
         ON packs(category, generated, pinned, last_played_at, play_count, created_at_unix);",
    )
    .map_err(|e| format!("create idx_packs_cat_sort: {e}"))?;
    let fts_has_variants: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('packs_fts') WHERE name = 'variant_labels'")
        .map_err(|e| format!("check packs_fts variant_labels: {e}"))?
        .exists([])
        .map_err(|e| format!("query packs_fts variant_labels: {e}"))?;
    if !fts_has_variants {
        conn.execute_batch(
            "BEGIN IMMEDIATE;
             DROP TRIGGER IF EXISTS packs_ai;
             DROP TRIGGER IF EXISTS packs_ad;
             DROP TRIGGER IF EXISTS packs_au;
             DROP TABLE IF EXISTS packs_fts;
             CREATE VIRTUAL TABLE packs_fts USING fts5(
                 canonical_id, subject, aliases_en, aliases_he, aliases_ru, qualifier, tags, variant_labels,
                 content='packs', content_rowid='rowid', tokenize='unicode61 remove_diacritics 2'
             );
             CREATE TRIGGER packs_ai AFTER INSERT ON packs BEGIN
                 INSERT INTO packs_fts(rowid, canonical_id, subject, aliases_en, aliases_he, aliases_ru, qualifier, tags, variant_labels)
                 VALUES (new.rowid, new.canonical_id, new.subject, new.aliases_en, new.aliases_he, new.aliases_ru, new.qualifier, new.tags, new.variant_labels);
             END;
             CREATE TRIGGER packs_ad AFTER DELETE ON packs BEGIN
                 INSERT INTO packs_fts(packs_fts, rowid, canonical_id, subject, aliases_en, aliases_he, aliases_ru, qualifier, tags, variant_labels)
                 VALUES ('delete', old.rowid, old.canonical_id, old.subject, old.aliases_en, old.aliases_he, old.aliases_ru, old.qualifier, old.tags, old.variant_labels);
             END;
             CREATE TRIGGER packs_au AFTER UPDATE ON packs BEGIN
                 INSERT INTO packs_fts(packs_fts, rowid, canonical_id, subject, aliases_en, aliases_he, aliases_ru, qualifier, tags, variant_labels)
                 VALUES ('delete', old.rowid, old.canonical_id, old.subject, old.aliases_en, old.aliases_he, old.aliases_ru, old.qualifier, old.tags, old.variant_labels);
                 INSERT INTO packs_fts(rowid, canonical_id, subject, aliases_en, aliases_he, aliases_ru, qualifier, tags, variant_labels)
                 VALUES (new.rowid, new.canonical_id, new.subject, new.aliases_en, new.aliases_he, new.aliases_ru, new.qualifier, new.tags, new.variant_labels);
             END;
             INSERT INTO packs_fts(packs_fts) VALUES('rebuild');
             COMMIT;",
        )
        .map_err(|e| format!("migrate packs_fts variant_labels: {e}"))?;
    } else {
        // Verify the external-content FTS5 index itself (not `SELECT FROM packs_fts`, which
        // reads `packs` directly!) via `packs_fts_docsize` row count parity + `integrity-check`.
        let packs_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM packs", [], |r| r.get(0))
            .unwrap_or(0);
        let fts_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM packs_fts_docsize", [], |r| r.get(0))
            .unwrap_or(-1);
        let integrity_ok = conn
            .execute_batch("INSERT INTO packs_fts(packs_fts, rank) VALUES('integrity-check', 1);")
            .is_ok();
        if fts_count != packs_count || !integrity_ok {
            conn.execute_batch(
                "BEGIN IMMEDIATE;
                 INSERT INTO packs_fts(packs_fts) VALUES('rebuild');
                 COMMIT;",
            )
            .map_err(|e| format!("rebuild desynced packs_fts: {e}"))?;
        }
    }
    Ok(())
}

fn record_to_hit(r: PackRecord) -> PackSearchHit {
    let variant_labels = variant_labels(&r.variant_labels).map(String::from).collect();
    PackSearchHit {
        canonical_id: r.canonical_id,
        subject: r.subject,
        title: r.title,
        category: if r.category.trim().is_empty() {
            "everyday".into()
        } else {
            r.category
        },
        qualifier: (!r.qualifier.is_empty()).then_some(r.qualifier),
        variant_labels,
        matched_variant: None,
        duration_ms: r.duration_ms,
        play_count: r.play_count,
        created_at_unix: r.created_at_unix,
        local_cached: r.local_path.is_some(),
        archived: r.archive_uri.is_some(),
        generated: r.generated,
        pinned: r.pinned,
        size_bytes: r.size_bytes,
        last_played_at: r.last_played_at,
        local_path: r.local_path,
        thumb_path: r.thumb_path,
        archive_uri: r.archive_uri,
        visual_format: r.visual_format,
        audio_format: r.audio_format,
    }
}

fn row_to_record(r: &rusqlite::Row<'_>) -> rusqlite::Result<PackRecord> {
    Ok(PackRecord {
        canonical_id: r.get(0)?,
        subject: r.get(1)?,
        title: r.get(2)?,
        aliases_en: r.get(3)?,
        aliases_he: r.get(4)?,
        aliases_ru: r.get(5)?,
        qualifier: r.get(6)?,
        tags: r.get(7)?,
        category: r.get(8)?,
        duration_ms: r.get::<_, i64>(9)?.max(0) as u64,
        play_count: r.get::<_, i64>(10)?.max(0) as u64,
        created_at_unix: r.get::<_, i64>(11)?.max(0) as u64,
        variant_labels: r.get(12)?,
        generated: r.get::<_, i64>(13)? != 0,
        pinned: r.get::<_, i64>(14)? != 0,
        size_bytes: r.get::<_, i64>(15)?.max(0) as u64,
        last_played_at: r.get::<_, i64>(16)?.max(0) as u64,
        local_path: r.get(17)?,
        thumb_path: r.get(18)?,
        archive_uri: r.get(19)?,
        sha256: r.get(20)?,
        visual_format: r.get(21)?,
        audio_format: r.get(22)?,
    })
}

struct FtsQueries {
    and_query: String,
    or_query: String,
}

fn build_pack_fts_query(raw: &str) -> Option<FtsQueries> {
    let stop = ["in", "a", "an", "the", "of", "on", "to"];
    let mut terms: Vec<String> = raw
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|w| w.chars().count() >= 2 && !stop.contains(&w.as_str()))
        .map(|w| format!("\"{w}\"*"))
        .collect();
    terms.sort();
    terms.dedup();
    terms.truncate(10);
    if terms.is_empty() {
        return None;
    }
    Some(FtsQueries {
        and_query: terms.join(" AND "),
        or_query: terms.join(" OR "),
    })
}

/// Default multilingual aliases helper for known subjects when creating new Packs.
pub fn multilingual_aliases_for(subject: &str) -> (String, String, String) {
    let lower = subject.trim().to_lowercase();
    match lower.as_str() {
        "duck" => (
            "duck, mallard, duckling".into(),
            "ברווז, ברווזון".into(),
            "утка, кряква, утёнок".into(),
        ),
        "cat" => (
            "cat, kitten, kitty".into(),
            "חתול, חתולה, חתלתול".into(),
            "кот, кошка, котёнок".into(),
        ),
        "dog" => (
            "dog, puppy".into(),
            "כלב, כלבלב".into(),
            "собака, щенок, пёс".into(),
        ),
        "alien" => (
            "alien, extraterrestrial".into(),
            "חייזר".into(),
            "пришелец, инопланетянин".into(),
        ),
        "dragon" => ("dragon".into(), "דרקון".into(), "дракон".into()),
        "unicorn" => ("unicorn".into(), "חד קרן".into(), "единорог".into()),
        "wizard" => ("wizard".into(), "קוסם".into(), "волшебник".into()),
        "fairy" => ("fairy".into(), "פיה".into(), "фея".into()),
        "monster" => ("monster".into(), "מפלצת".into(), "монстр".into()),
        "spaceship" => ("spaceship".into(), "חללית".into(), "космический корабль".into()),
        "dinosaur" => ("dinosaur".into(), "דינוזאור".into(), "динозавр".into()),
        "bird" => ("bird".into(), "ציפור".into(), "птица".into()),
        "toucan" => ("toucan".into(), "טוקן".into(), "тукан".into()),
        "helicopter" => ("helicopter, chopper".into(), "מסוק, הליקופטר".into(), "вертолёт".into()),
        "rhino" | "rhinoceros" => ("rhino, rhinoceros".into(), "קרנף".into(), "носорог".into()),
        "flap of wings" | "flapping wings" | "wings flapping" | "wing flapping"
        | "wing flaps" | "wing flap" | "wingbeat" | "wingbeats" =>
            ("flap of wings, wing flaps, wingbeats".into(), "משק כנפיים, נפנוף כנפיים".into(), "взмах крыльев".into()),
        "owl" => ("owl".into(), "ינשוף".into(), "сова".into()),
        "frog" => ("frog".into(), "צפרדע".into(), "лягушка".into()),
        "whale" => ("whale".into(), "לווייתן".into(), "кит, кита".into()),
        "wolf" => ("wolf".into(), "זאב".into(), "волк".into()),
        _ => (lower, String::new(), String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fts5_searches_en_he_ru_and_qualifiers_under_2ms() {
        let idx = PackIndex::open_in_memory().unwrap();
        idx.upsert(&PackRecord {
            canonical_id: "duck-in-a-cave".into(),
            subject: "duck".into(),
            title: "Duck (in a cave)".into(),
            aliases_en: "duck echo quack".into(),
            aliases_he: "ברווז במערה".into(),
            aliases_ru: "утка в пещере".into(),
            qualifier: "in a cave".into(),
            tags: "echo cave generated".into(),
            generated: true,
            pinned: false,
            size_bytes: 92_000,
            last_played_at: 100,
            local_path: Some("/tmp/packs/duck-in-a-cave".into()),
            thumb_path: Some("/tmp/packs/duck-in-a-cave/thumb.jpg".into()),
            archive_uri: Some("file:///tmp/archive/duck-in-a-cave".into()),
            sha256: "abc123".into(),
            visual_format: "jpeg".into(),
            audio_format: "ogg".into(),
            ..Default::default()
        })
        .unwrap();
        idx.upsert(&PackRecord {
            canonical_id: "alien-underwater".into(),
            subject: "alien".into(),
            title: "Alien (underwater)".into(),
            aliases_en: "alien sneezing bubbles".into(),
            aliases_he: "חייזר מתחת למים".into(),
            aliases_ru: "пришелец под водой".into(),
            qualifier: "underwater".into(),
            tags: "scifi water bubbles".into(),
            category: "fantasy".into(),
            generated: true,
            pinned: false,
            size_bytes: 88_000,
            last_played_at: 101,
            local_path: None, // evicted!
            thumb_path: None,
            archive_uri: Some("file:///tmp/archive/alien-underwater".into()),
            sha256: "def456".into(),
            visual_format: "jpeg".into(),
            audio_format: "opus".into(),
            ..Default::default()
        })
        .unwrap();

        for (q, expected_id) in [
            ("duck", "duck"),
            ("ברווז", "duck"),
            ("утка", "duck"),
            ("in a cave", "duck-in-a-cave"),
            ("underwater", "alien-underwater"),
        ] {
            let res = idx.search(q, 10).unwrap();
            assert!(
                res.matches.iter().any(|m| m.canonical_id == expected_id),
                "query '{q}' missed '{expected_id}'; got: {:?}",
                res.matches
            );
            assert!(
                res.query_us < 2_000,
                "query '{q}' took {} us (expected <2000 us)",
                res.query_us
            );
        }

        // Verify evicted pack is still searchable with local_cached=false, archived=true.
        let hit = idx.search("underwater", 5).unwrap().matches.remove(0);
        assert!(!hit.local_cached);
        assert!(hit.archived);
    }

    #[test]
    fn play_matches_whole_photo_labels_only_on_the_requested_pack() {
        let idx = PackIndex::open_in_memory().unwrap();
        let (aliases_en, aliases_he, aliases_ru) = multilingual_aliases_for("dog");
        idx.upsert(&PackRecord {
            canonical_id: "dog".into(),
            subject: "dog".into(),
            title: "Dog".into(),
            aliases_en,
            aliases_he,
            aliases_ru,
            tags: "poodle".into(),
            variant_labels: "Border Collie, Golden Retriever, Yellow Labrador, Golden Retriever; גולדן רטריבר; Чёрный терьер".into(),
            local_path: Some("packs/dog".into()),
            ..Default::default()
        }).unwrap();
        for (subject, qualifier, label) in [
            ("golden retriever", None, "Golden Retriever"),
            ("dog", Some("GOLDEN-RETRIEVER"), "Golden Retriever"),
            ("golden retriever dog", None, "Golden Retriever"),
            ("dog golden retriever", None, "Golden Retriever"),
            ("הכלב", Some("golden retriever"), "Golden Retriever"),
            ("כלב golden retriever", None, "Golden Retriever"),
            ("golden retriever собака", None, "Golden Retriever"),
            ("собака", Some("черный терьер"), "Чёрный терьер"),
            ("גולדן רטריבר", None, "גולדן רטריבר"),
        ] {
            let hit = idx.resolve_for_play_for_lang(subject, qualifier, Some("he")).unwrap().unwrap();
            assert_eq!(hit.canonical_id, "dog");
            assert_eq!(hit.matched_variant.as_deref(), Some(label));
            assert!(hit.qualifier.is_none());
        }
        assert!(idx.resolve_for_play("dog", None).unwrap().unwrap().matched_variant.is_none());

        for id in ["tiger", "bear"] {
            idx.upsert(&PackRecord {
                canonical_id: id.into(),
                subject: id.into(),
                local_path: Some(format!("packs/{id}")),
                ..Default::default()
            }).unwrap();
        }
        for (subject, qualifier) in [
            ("dog", Some("poodle")),
            ("dog", Some("retriever")),
            ("dog", Some("golden retriever puppy")),
            ("lion", Some("golden retriever")),
            ("poodle", None),
            ("collie golden", None),
            ("golden retriever gate", None),
            ("tiger gate", None),
            ("sea lion", None),
            ("teddy bear", None),
        ] {
            assert!(idx.resolve_sound_request(subject, qualifier, None).unwrap().is_none(),
                "unexpected hit for {subject} {qualifier:?}");
        }

        idx.upsert(&PackRecord {
            canonical_id: "golden-retriever".into(),
            subject: "golden retriever".into(),
            local_path: Some("packs/golden-retriever".into()),
            ..Default::default()
        }).unwrap();
        let exact = idx.resolve_for_play("golden retriever", None).unwrap().unwrap();
        assert_eq!(exact.canonical_id, "golden-retriever");
        assert!(exact.matched_variant.is_none());
        // Dedicated pack also outranks a photo variant inside another pack on (subject, qualifier).
        let qualified_dedicated = idx
            .resolve_sound_request("dog", Some("golden retriever"), None)
            .unwrap()
            .unwrap();
        assert_eq!(qualified_dedicated.canonical_id, "golden-retriever");
        assert!(qualified_dedicated.matched_variant.is_none());

        // Self-named photo labels (e.g. `electric_guitar` photo labeled "Electric Guitar") must
        // NEVER set `matched_variant` when the pack already matched by name/alias/title.
        idx.upsert(&PackRecord {
            canonical_id: "electric_guitar".into(),
            subject: "electric guitar".into(),
            title: "Electric Guitar".into(),
            aliases_en: "electric guitar".into(),
            aliases_he: "גיטרה חשמלית".into(),
            variant_labels: "Electric Guitar, Stratocaster".into(),
            local_path: Some("packs/electric_guitar".into()),
            ..Default::default()
        }).unwrap();
        let eg_direct = idx.resolve_for_play("electric guitar", None).unwrap().unwrap();
        assert_eq!(eg_direct.canonical_id, "electric_guitar");
        assert!(eg_direct.matched_variant.is_none());
        let eg_promoted = idx
            .resolve_sound_request("guitar", Some("electric"), None)
            .unwrap()
            .unwrap();
        assert_eq!(eg_promoted.canonical_id, "electric_guitar");
        assert!(eg_promoted.matched_variant.is_none());

        // Clearing `variant_labels` via `upsert` or `set_variant_labels` removes stale labels.
        idx.upsert(&PackRecord {
            canonical_id: "electric_guitar".into(),
            subject: "electric guitar".into(),
            title: "Electric Guitar".into(),
            aliases_en: "electric guitar".into(),
            aliases_he: "גיטרה חשמלית".into(),
            variant_labels: String::new(),
            local_path: Some("packs/electric_guitar".into()),
            ..Default::default()
        }).unwrap();
        assert!(idx.resolve_for_play("Stratocaster", None).unwrap().is_none());
        idx.set_variant_labels("dog", "").unwrap();
        assert!(idx.resolve_for_play("Border Collie", None).unwrap().is_none());
    }

    #[test]
    fn resolve_for_play_never_substitutes_lion_for_cat_and_normalizes_he_ru() {
        let idx = PackIndex::open_in_memory().unwrap();
        // "lion" has tags "animal wild big cat safari roar" — "cat" MUST return None!
        assert!(
            idx.resolve_for_play("cat", None).unwrap().is_none(),
            "cat must NEVER substitute lion"
        );
        assert!(
            idx.resolve_for_play("bird", None).unwrap().is_none(),
            "broad tag 'bird' must not substitute duck"
        );
        assert!(
            idx.resolve_for_play("bat", None).unwrap().is_none(),
            "short word <=4 chars must never fuzzy-match"
        );
        // Exact matches work across EN / HE (ktiv male/haser + ה-) / RU (ё<->е).
        assert_eq!(
            idx.resolve_for_play("lion", None).unwrap().unwrap().canonical_id,
            "lion"
        );
        assert_eq!(
            idx.resolve_for_play("ברוז", None).unwrap().unwrap().canonical_id,
            "duck"
        );
        assert_eq!(
            idx.resolve_for_play("הברווז", None).unwrap().unwrap().canonical_id,
            "duck"
        );
        assert_eq!(
            idx.resolve_for_play("האריה", None).unwrap().unwrap().canonical_id,
            "lion"
        );
        assert_eq!(
            idx.resolve_for_play("самолет", None).unwrap().unwrap().canonical_id,
            "jet"
        );
        assert_eq!(
            idx.resolve_for_play("самолёт", None).unwrap().unwrap().canonical_id,
            "jet"
        );
        assert_eq!(
            idx.resolve_for_play("утёнок", None).unwrap().unwrap().canonical_id,
            "duck"
        );
        assert_eq!(
            idx.resolve_for_play("утенок", None).unwrap().unwrap().canonical_id,
            "duck"
        );
    }

    #[test]
    fn reconcile_disk_purges_phantom_rows_missing_media_files() {
        let dir = tempfile::tempdir().unwrap();
        let packs_dir = dir.path().join("packs");
        let duck_dir = packs_dir.join("duck");
        std::fs::create_dir_all(&duck_dir).unwrap();
        std::fs::write(duck_dir.join("visual.jpg"), b"fake-jpg").unwrap();
        std::fs::write(duck_dir.join("audio.wav"), b"fake-wav").unwrap();

        let idx = PackIndex::open(&dir.path().join("packs.db")).unwrap();
        // Default seeds 5 packs (duck, dump-truck, jet, hammer, lion), but only duck exists on disk.
        let purged = idx.reconcile_disk(&packs_dir).unwrap();
        assert!(purged.contains(&"lion".to_string()));
        assert!(purged.contains(&"jet".to_string()));
        assert!(purged.contains(&"hammer".to_string()));
        assert!(purged.contains(&"dump-truck".to_string()));
        assert!(!purged.contains(&"duck".to_string()));

        assert!(idx.get("duck").unwrap().is_some());
        assert!(idx.get("lion").unwrap().is_none());
        assert!(idx.resolve_for_play("lion", None).unwrap().is_none());
    }

    #[test]
    fn sync_disk_packs_loads_builder_v2_manifest_and_resolves_en_he_ru() {
        let dir = tempfile::tempdir().unwrap();
        let packs_dir = dir.path().join("packs");
        let gt_dir = packs_dir.join("garbage_truck");
        std::fs::create_dir_all(gt_dir.join("photos")).unwrap();
        std::fs::create_dir_all(gt_dir.join("takes")).unwrap();
        std::fs::write(gt_dir.join("thumb.webp"), b"RIFFfakewebp").unwrap();
        std::fs::write(gt_dir.join("photos/photo_1.webp"), b"RIFFfakewebp1").unwrap();
        std::fs::write(gt_dir.join("takes/take_1.ogg"), b"OggSfakeopus1").unwrap();
        std::fs::write(
            gt_dir.join("pack.toml"),
            r#"
schema_version = 2
canonical_id = "garbage_truck"
category = "vehicles"
pinned = true
focal = [0.7, 0.2]
thumb = "thumb.webp"

[titles]
en = "Garbage Truck"
he = "משאית זבל"
ru = "Мусоровоз"

[aliases]
en = ["garbage truck", "trash truck"]
he = ["משאית זבל", "אוטו זבל"]
ru = ["мусоровоз", "мусорная машина"]

[[photos]]
file = "photos/photo_1.webp"
width = 1280
height = 800

[[takes]]
id = "garbage_truck-take-1"
file = "takes/take_1.ogg"
format = "opus"
duration_ms = 4200
"#,
        )
        .unwrap();

        let idx = PackIndex::open(&dir.path().join("packs.db")).unwrap();
        let sounds = crate::state::SoundsCatalog::empty();
        let loaded = idx.sync_disk_packs(&packs_dir, &sounds).unwrap();
        assert_eq!(loaded, 1);

        // Surviving a second reconcile_disk proves photos/ + takes/ media detection works.
        let purged = idx.reconcile_disk(&packs_dir).unwrap();
        assert!(!purged.contains(&"garbage_truck".to_string()));

        assert_eq!(
            idx.resolve_for_play("garbage truck", None).unwrap().map(|h| h.canonical_id),
            Some("garbage_truck".to_string())
        );
        assert_eq!(
            idx.resolve_for_play("משאית זבל", None).unwrap().map(|h| h.canonical_id),
            Some("garbage_truck".to_string())
        );
        assert_eq!(
            idx.resolve_for_play("мусоровоз", None).unwrap().map(|h| h.canonical_id),
            Some("garbage_truck".to_string())
        );
        let entry = sounds.list_packs().into_iter().find(|p| p.id == "garbage_truck").unwrap();
        assert_eq!(entry.focal, Some([0.7, 0.2]));
        assert_eq!([entry.images[0].focal_x, entry.images[0].focal_y], [0.7, 0.2]);
        assert_eq!(entry.title_for_lang("he"), "משאית זבל");
        assert_eq!(entry.title_for_lang("ru"), "Мусоровоз");
        assert!(entry.images[0].thumb_path.as_deref().unwrap().ends_with("thumb.webp"));
    }

    #[test]
    fn query_library_supports_all_sorts_filters_categories_and_close_candidates() {
        let idx = PackIndex::open_in_memory().unwrap();
        idx.upsert(&PackRecord {
            canonical_id: "fire-truck".into(),
            subject: "fire truck".into(),
            title: "Fire Truck".into(),
            aliases_en: "fire truck, fire engine".into(),
            category: "vehicles".into(),
            generated: true,
            pinned: false,
            created_at_unix: 500,
            last_played_at: 20,
            play_count: 1,
            local_path: Some("packs/fire-truck".into()),
            ..Default::default()
        })
        .unwrap();
        idx.mark_played("lion", 50).unwrap();
        idx.mark_played("lion", 51).unwrap();
        idx.mark_played("lion", 52).unwrap();

        // MostPlayed puts lion (3 plays) first.
        let mp = idx
            .query_library(&PackLibraryQuery {
                sort: PackSort::MostPlayed,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(mp.matches[0].canonical_id, "lion");
        assert_eq!(mp.matches[0].play_count, 3);

        // Alpha orders alphabetically by title.
        let alpha = idx
            .query_library(&PackLibraryQuery {
                sort: PackSort::Alpha,
                ..Default::default()
            })
            .unwrap();
        let titles: Vec<&str> = alpha.matches.iter().map(|m| m.title.as_str()).collect();
        let mut sorted = titles.clone();
        sorted.sort_by_key(|t| t.to_lowercase());
        assert_eq!(titles, sorted);

        // Newest puts fire-truck (created_at_unix=500) first.
        let newest = idx
            .query_library(&PackLibraryQuery {
                sort: PackSort::Newest,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(newest.matches[0].canonical_id, "fire-truck");

        // Source filter Custom returns only generated=true packs.
        let custom = idx
            .query_library(&PackLibraryQuery {
                source: PackSourceFilter::Custom,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(custom.matches.len(), 1);
        assert_eq!(custom.matches[0].canonical_id, "fire-truck");

        // Category filter "vehicles" returns dump-truck, jet, fire-truck (no duck/lion/hammer).
        let vehicles = idx
            .query_library(&PackLibraryQuery {
                category: Some("vehicles".into()),
                ..Default::default()
            })
            .unwrap();
        let vids: Vec<&str> = vehicles.matches.iter().map(|m| m.canonical_id.as_str()).collect();
        assert!(vids.contains(&"dump-truck") && vids.contains(&"fire-truck") && vids.contains(&"jet"));
        assert!(!vids.contains(&"duck") && !vids.contains(&"lion"));

        // Close candidates: "truck" finds BOTH dump-truck and fire-truck, whereas "cat" NEVER matches lion!
        let truck_cands = idx.find_close_candidates("truck", 12).unwrap();
        let tids: Vec<&str> = truck_cands.iter().map(|m| m.canonical_id.as_str()).collect();
        assert!(tids.contains(&"dump-truck") && tids.contains(&"fire-truck"), "{tids:?}");
        let cat_cands = idx.find_close_candidates("cat", 12).unwrap();
        assert!(cat_cands.is_empty(), "cat must NEVER match lion via tags: {cat_cands:?}");

        // Multi-word partial-token fallback: "lion gate" surfaces `lion` classified as
        // `partial_token_only = true` (clarification-only, never auto-substituted), whereas
        // all-token matches like "truck" have `partial_token_only = false`.
        let (truck_hits, truck_partial) = idx.find_close_candidates_classified("truck", 12).unwrap();
        assert!(!truck_hits.is_empty() && !truck_partial);
        let (lion_bleed, lion_partial) =
            idx.find_close_candidates_classified("lion gate", 12).unwrap();
        assert!(
            lion_partial && lion_bleed.iter().any(|m| m.canonical_id == "lion"),
            "multi-word bleed must surface exact subject token as partial_token_only: {lion_bleed:?}"
        );
        let stop_only = idx.find_close_candidates("play sound", 12).unwrap();
        assert!(stop_only.is_empty(), "stop-words alone must not match: {stop_only:?}");

        // Legacy v2 SQLite DB migrates cleanly to v3 columns without data loss.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE packs (
                    canonical_id TEXT PRIMARY KEY, subject TEXT NOT NULL, title TEXT NOT NULL,
                    aliases_en TEXT NOT NULL DEFAULT '', aliases_he TEXT NOT NULL DEFAULT '',
                    aliases_ru TEXT NOT NULL DEFAULT '', qualifier TEXT NOT NULL DEFAULT '',
                    tags TEXT NOT NULL DEFAULT '', generated INTEGER NOT NULL DEFAULT 0,
                    pinned INTEGER NOT NULL DEFAULT 0, size_bytes INTEGER NOT NULL DEFAULT 0,
                    last_played_at INTEGER NOT NULL DEFAULT 0, local_path TEXT,
                    archive_uri TEXT, sha256 TEXT NOT NULL DEFAULT '',
                    visual_format TEXT NOT NULL DEFAULT 'jpeg', audio_format TEXT NOT NULL DEFAULT 'wav'
                );
                INSERT INTO packs (canonical_id, subject, title, local_path) VALUES ('legacy-owl', 'owl', 'Owl', 'packs/owl');",
            )
            .unwrap();
        }
        let migrated = PackIndex::open(&db_path).unwrap();
        let owl = migrated.get("legacy-owl").unwrap().expect("legacy row preserved");
        assert_eq!(owl.category, "everyday");
        assert_eq!(owl.play_count, 0);
    }

    #[test]
    fn wal_autocheckpoint_and_truncate_keep_packs_wal_bounded_after_bulk_writes() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("packs.db");
        let wal_path = dir.path().join("packs.db-wal");

        let idx = PackIndex::open(&db_path).unwrap();
        {
            let db = idx.db.lock().unwrap();
            let autocheckpoint: i64 = db
                .query_row("PRAGMA wal_autocheckpoint;", [], |r| r.get(0))
                .unwrap();
            assert_eq!(autocheckpoint, 200);
        }

        // Perform bulk upserts/updates that previously caused multi-MB unbounded `packs.db-wal`.
        for i in 0..150u64 {
            let rec = PackRecord {
                canonical_id: format!("bulk-pack-{i:03}"),
                subject: format!("bulk subject {i}"),
                title: format!("Bulk Pack {i}"),
                aliases_en: format!("bulk {i}, pack {i}, sound {i}"),
                aliases_he: format!("צליל {i}"),
                aliases_ru: format!("звук {i}"),
                tags: "animal vehicle nature music everyday bulk test".into(),
                category: "everyday".into(),
                local_path: Some(format!("packs/bulk-pack-{i:03}")),
                visual_format: "webp".into(),
                audio_format: "ogg".into(),
                ..Default::default()
            };
            idx.upsert(&rec).unwrap();
            idx.mark_played(&rec.canonical_id, 1_700_000_000 + i).unwrap();
        }

        // Even before explicit TRUNCATE checkpoint, wal_autocheckpoint=200 keeps WAL < 2 MB.
        let wal_before = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        assert!(
            wal_before < 2 * 1024 * 1024,
            "wal_autocheckpoint=200 must keep packs.db-wal < 2 MB, got {wal_before} bytes"
        );

        let (busy, _log, _ckpt) = idx.checkpoint_wal_truncate().unwrap();
        assert_eq!(busy, 0, "expected unblocked WAL truncate checkpoint");
        let wal_after = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        assert_eq!(
            wal_after, 0,
            "packs.db-wal must be truncated to 0 bytes after checkpoint_wal_truncate"
        );

        // Re-opening on startup also truncates any existing WAL cleanly.
        drop(idx);
        let reopened = PackIndex::open(&db_path).unwrap();
        assert!(reopened.get("bulk-pack-149").unwrap().is_some());
        let wal_reopened = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        assert_eq!(wal_reopened, 0);
    }

    #[test]
    fn find_close_candidates_recovers_single_letter_hebrew_asr_slip() {
        let idx = PackIndex::open_in_memory().unwrap();
        idx.upsert(&PackRecord {
            canonical_id: "cow".into(),
            subject: "cow".into(),
            title: "Cow".into(),
            aliases_en: "cow, calf".into(),
            aliases_he: "פרה, עגל".into(),
            aliases_ru: "корова".into(),
            category: "animals".into(),
            local_path: Some("packs/cow".into()),
            pinned: true,
            ..Default::default()
        })
        .unwrap();

        for (id, title) in [("car", "Car"), ("monkey", "Monkey"), ("moose", "Moose")] {
            idx.upsert(&PackRecord {
                canonical_id: id.into(),
                subject: id.into(),
                title: title.into(),
                aliases_en: id.into(),
                category: "animals".into(),
                local_path: Some(format!("packs/{id}")),
                ..Default::default()
            })
            .unwrap();
        }

        let hits = idx.find_close_candidates("ספרה", 5).unwrap();
        assert_eq!(hits.len(), 1, "expected 1-edit match ספרה -> פרה (cow)");
        assert_eq!(hits[0].canonical_id, "cow");
        // Vowel-pointed niqqud Hebrew must resolve identically.
        let niqqud_hits = idx.find_close_candidates("סִפְרָה", 5).unwrap();
        assert_eq!(niqqud_hits.len(), 1);
        assert_eq!(niqqud_hits[0].canonical_id, "cow");
        // Distinct English catalog subjects within edit distance 1 must NOT fuzzy-collide.
        for distinct in ["cat", "donkey", "goose", "mouse"] {
            assert!(
                idx.find_close_candidates(distinct, 5).unwrap().is_empty(),
                "distinct English subject '{distinct}' must not fuzzy-collide with installed packs"
            );
        }
        // Distant unrelated word must NOT match.
        assert!(idx.find_close_candidates("שולחן", 5).unwrap().is_empty());
    }
}
