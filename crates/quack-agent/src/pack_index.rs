// SPDX-License-Identifier: GPL-3.0-or-later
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
CREATE TABLE IF NOT EXISTS packs (
    canonical_id TEXT PRIMARY KEY,
    subject TEXT NOT NULL,
    title TEXT NOT NULL,
    aliases_en TEXT NOT NULL DEFAULT '',
    aliases_he TEXT NOT NULL DEFAULT '',
    aliases_ru TEXT NOT NULL DEFAULT '',
    qualifier TEXT NOT NULL DEFAULT '',
    tags TEXT NOT NULL DEFAULT '',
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
    content='packs',
    content_rowid='rowid',
    tokenize='unicode61 remove_diacritics 2'
);
CREATE TRIGGER IF NOT EXISTS packs_ai AFTER INSERT ON packs BEGIN
    INSERT INTO packs_fts(rowid, canonical_id, subject, aliases_en, aliases_he, aliases_ru, qualifier, tags)
    VALUES (new.rowid, new.canonical_id, new.subject, new.aliases_en, new.aliases_he, new.aliases_ru, new.qualifier, new.tags);
END;
CREATE TRIGGER IF NOT EXISTS packs_ad AFTER DELETE ON packs BEGIN
    INSERT INTO packs_fts(packs_fts, rowid, canonical_id, subject, aliases_en, aliases_he, aliases_ru, qualifier, tags)
    VALUES ('delete', old.rowid, old.canonical_id, old.subject, old.aliases_en, old.aliases_he, old.aliases_ru, old.qualifier, old.tags);
END;
CREATE TRIGGER IF NOT EXISTS packs_au AFTER UPDATE ON packs BEGIN
    INSERT INTO packs_fts(packs_fts, rowid, canonical_id, subject, aliases_en, aliases_he, aliases_ru, qualifier, tags)
    VALUES ('delete', old.rowid, old.canonical_id, old.subject, old.aliases_en, old.aliases_he, old.aliases_ru, old.qualifier, old.tags);
    INSERT INTO packs_fts(rowid, canonical_id, subject, aliases_en, aliases_he, aliases_ru, qualifier, tags)
    VALUES (new.rowid, new.canonical_id, new.subject, new.aliases_en, new.aliases_he, new.aliases_ru, new.qualifier, new.tags);
END;
";

/// Stored row in the SQLite `packs` table.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackRecord {
    pub canonical_id: String,
    pub subject: String,
    pub title: String,
    pub aliases_en: String,
    pub aliases_he: String,
    pub aliases_ru: String,
    pub qualifier: String,
    pub tags: String,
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

/// Ranked result returned by `sounds.search` and `PackIndex::list_library`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackSearchHit {
    pub canonical_id: String,
    pub subject: String,
    pub title: String,
    pub qualifier: Option<String>,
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

const SEARCH_PACKS_FTS_SQL: &str = "SELECT p.canonical_id, p.subject, p.title, p.aliases_en, p.aliases_he, p.aliases_ru,
       p.qualifier, p.tags, p.generated, p.pinned, p.size_bytes, p.last_played_at,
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
        ensure_thumb_path_column(&conn)?;
        // Prepare the multilingual search when opening the index, before the first UI lookup.
        conn.prepare_cached(SEARCH_PACKS_FTS_SQL)
            .map_err(|e| format!("prepare packs_fts search: {e}"))?;
        let idx = Self {
            db: Mutex::new(conn),
        };
        idx.seed_default_packs()?;
        Ok(idx)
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
            },
        ];

        for rec in defaults {
            match self.get(&rec.canonical_id)? {
                None => self.upsert(&rec)?,
                Some(existing) if existing.sha256.starts_with("builtin-") => {
                    // Upgrade legacy built-in alias strings (e.g. removing "big cat" from lion aliases)
                    // while preserving local_path, pinned, and last_played_at.
                    if existing.aliases_en != rec.aliases_en
                        || existing.aliases_he != rec.aliases_he
                        || existing.aliases_ru != rec.aliases_ru
                    {
                        let mut upgraded = existing;
                        upgraded.aliases_en = rec.aliases_en;
                        upgraded.aliases_he = rec.aliases_he;
                        upgraded.aliases_ru = rec.aliases_ru;
                        upgraded.tags = rec.tags;
                        self.upsert(&upgraded)?;
                    }
                }
                Some(_) => {}
            }
        }
        Ok(())
    }

    pub fn upsert(&self, rec: &PackRecord) -> Result<(), String> {
        let db = self.db.lock().unwrap();
        db.execute(
            "INSERT INTO packs (
                canonical_id, subject, title, aliases_en, aliases_he, aliases_ru,
                qualifier, tags, generated, pinned, size_bytes, last_played_at,
                local_path, thumb_path, archive_uri, sha256, visual_format, audio_format
            ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)
            ON CONFLICT(canonical_id) DO UPDATE SET
                subject = excluded.subject,
                title = excluded.title,
                aliases_en = excluded.aliases_en,
                aliases_he = excluded.aliases_he,
                aliases_ru = excluded.aliases_ru,
                qualifier = excluded.qualifier,
                tags = excluded.tags,
                generated = excluded.generated,
                pinned = excluded.pinned,
                size_bytes = excluded.size_bytes,
                last_played_at = excluded.last_played_at,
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
                sanitize_text(&rec.tags, 256),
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

    pub fn get(&self, canonical_id: &str) -> Result<Option<PackRecord>, String> {
        let db = self.db.lock().unwrap();
        db.query_row(
            "SELECT canonical_id, subject, title, aliases_en, aliases_he, aliases_ru,
                    qualifier, tags, generated, pinned, size_bytes, last_played_at,
                    local_path, thumb_path, archive_uri, sha256, visual_format, audio_format
             FROM packs WHERE canonical_id = ?1",
            params![canonical_id],
            row_to_record,
        )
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
            "UPDATE packs SET last_played_at = ?2 WHERE canonical_id = ?1",
            params![canonical_id, played_at as i64],
        )
        .map_err(|e| format!("mark_played '{canonical_id}': {e}"))?;
        Ok(())
    }

    /// List Grid Library Packs ordered pinned favorites first (`pinned DESC`),
    /// then most recently played (`last_played_at DESC`), then `canonical_id ASC`.
    pub fn list_library(&self, limit: usize) -> Result<Vec<PackSearchHit>, String> {
        let limit = limit.clamp(1, 200) as i64;
        let db = self.db.lock().unwrap();
        let mut stmt = db
            .prepare(
                "SELECT canonical_id, subject, title, aliases_en, aliases_he, aliases_ru,
                        qualifier, tags, generated, pinned, size_bytes, last_played_at,
                        local_path, thumb_path, archive_uri, sha256, visual_format, audio_format
                 FROM packs
                 ORDER BY pinned DESC, last_played_at DESC, canonical_id ASC
                 LIMIT ?1",
            )
            .map_err(|e| format!("list_library prepare: {e}"))?;
        let records = stmt
            .query_map(params![limit], row_to_record)
            .map_err(|e| format!("list_library query: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("list_library collect: {e}"))?;
        Ok(records.into_iter().map(record_to_hit).collect())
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
            let mut stmt = db
                .prepare(
                    "SELECT canonical_id, subject, title, aliases_en, aliases_he, aliases_ru,
                            qualifier, tags, generated, pinned, size_bytes, last_played_at,
                            local_path, thumb_path, archive_uri, sha256, visual_format, audio_format
                     FROM packs
                     ORDER BY pinned DESC, last_played_at DESC, canonical_id ASC
                     LIMIT ?1",
                )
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
        let mut stmt = db
            .prepare(
                "SELECT canonical_id, subject, title, aliases_en, aliases_he, aliases_ru,
                        qualifier, tags, generated, pinned, size_bytes, last_played_at,
                        local_path, thumb_path, archive_uri, sha256, visual_format, audio_format
                 FROM packs
                 ORDER BY canonical_id ASC",
            )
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
        let _ = self.reconcile_disk(packs_dir)?;
        let mut dirs_to_scan = Vec::new();
        for base in [packs_dir.to_path_buf(), packs_dir.join("installed")] {
            if let Ok(read) = std::fs::read_dir(&base) {
                for entry in read.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        let name = entry.file_name();
                        let name_s = name.to_string_lossy();
                        if matches!(name_s.as_ref(), "installed" | "staging" | ".staging" | ".cache")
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
                continue;
            };
            let toml_meta = std::fs::read_to_string(dir.join("pack.toml"))
                .ok()
                .and_then(|raw| toml::from_str::<crate::state::SoundPackTomlManifest>(&raw).ok());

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
            let tags = toml_meta
                .as_ref()
                .map(|m| {
                    let mut t = m.tags.clone();
                    if let Some(ref cat) = m.category
                        && !cat.trim().is_empty()
                    {
                        t.push(cat.clone());
                    }
                    t.join(", ")
                })
                .unwrap_or_default();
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
                generated: entry.generated,
                pinned: entry.pinned,
                size_bytes,
                last_played_at: self
                    .get(&entry.id)
                    .ok()
                    .flatten()
                    .map(|existing| existing.last_played_at)
                    .unwrap_or(0),
                local_path: Some(dir.display().to_string()),
                thumb_path,
                archive_uri: None,
                sha256: String::new(),
                visual_format,
                audio_format,
            };
            self.upsert(&rec)?;
            sounds.register_pack(entry);
            loaded += 1;
        }
        Ok(loaded)
    }

    /// Strict exact subject resolution for `sounds.play(subject, qualifier?)`.
    ///
    /// Matches ONLY exact `canonical_id`, normalized exact `subject`, normalized exact `title`,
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

        let mut best: Option<(u8, bool, u64, PackRecord)> = None;
        for rec in records {
            let rec_qual_norm = if rec.qualifier.trim().is_empty() {
                None
            } else {
                Some(normalize_exact_phrase(&rec.qualifier))
            };

            // Qualifier matching rules:
            // - If caller requested a qualifier, require matching qualifier (never silently play plain pack).
            // - If caller did NOT request a qualifier, allow unqualified packs, or a qualified pack
            //   only when `query_norm` itself equals the pack's full canonical_id / subject+qualifier.
            let full_subj_qual = rec_qual_norm
                .as_deref()
                .map(|rq| format!("{} {rq}", normalize_exact_phrase(&rec.subject)));
            let matched_full_with_qual = full_subj_qual
                .as_deref()
                .is_some_and(|f| exact_phrase_eq(&query_norm, f))
                || (!query_slug.is_empty() && rec.canonical_id == query_slug);

            if let Some(ref want_q) = qual {
                let Some(ref rq) = rec_qual_norm else {
                    continue;
                };
                if !qualifier_matches(want_q, rq) {
                    continue;
                }
            } else if rec_qual_norm.is_some() && !matched_full_with_qual {
                continue;
            }

            // Rank: 0 = canonical_id/subject exact, 1 = preferred-lang alias exact, 2 = any-lang alias/title exact
            let mut rank: Option<u8> = None;
            if (!query_slug.is_empty() && rec.canonical_id == query_slug)
                || exact_phrase_eq(&query_norm, &normalize_exact_phrase(&rec.subject))
                || matched_full_with_qual
            {
                rank = Some(0);
            } else {
                // Check preferred language aliases first, then other language aliases, then title.
                // NEVER inspect `rec.tags`!
                let lang_buckets: [(&str, &str); 3] = [
                    ("en", &rec.aliases_en),
                    ("he", &rec.aliases_he),
                    ("ru", &rec.aliases_ru),
                ];
                let multiword_subject = rec.subject.split_whitespace().count() > 1;
                for (bucket_lang, raw_aliases) in lang_buckets {
                    if alias_field_exact_match(raw_aliases, &query_norm, multiword_subject) {
                        let r = if preferred_lang.as_deref() == Some(bucket_lang) {
                            1
                        } else {
                            2
                        };
                        rank = Some(rank.map_or(r, |prev| prev.min(r)));
                    }
                }
                if rank.is_none() && exact_phrase_eq(&query_norm, &normalize_exact_phrase(&rec.title)) {
                    rank = Some(2);
                }
            }

            if let Some(r) = rank {
                let local_cached = rec.local_path.is_some();
                let played = rec.last_played_at;
                let better = match &best {
                    None => true,
                    Some((br, blocal, bplayed, _)) => {
                        (r, !local_cached, std::cmp::Reverse(played))
                            < (*br, !*blocal, std::cmp::Reverse(*bplayed))
                    }
                };
                if better {
                    best = Some((r, local_cached, played, rec));
                }
            }
        }

        Ok(best.map(|(_, _, _, rec)| record_to_hit(rec)))
    }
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

fn ensure_thumb_path_column(conn: &Connection) -> Result<(), String> {
    let has_col: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('packs') WHERE name = 'thumb_path'")
        .map_err(|e| format!("check thumb_path column: {e}"))?
        .exists([])
        .map_err(|e| format!("query thumb_path column: {e}"))?;
    if !has_col {
        conn.execute_batch("ALTER TABLE packs ADD COLUMN thumb_path TEXT")
            .map_err(|e| format!("migrate add thumb_path: {e}"))?;
    }
    Ok(())
}

fn record_to_hit(r: PackRecord) -> PackSearchHit {
    PackSearchHit {
        canonical_id: r.canonical_id,
        subject: r.subject,
        title: r.title,
        qualifier: (!r.qualifier.is_empty()).then_some(r.qualifier),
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
        generated: r.get::<_, i64>(8)? != 0,
        pinned: r.get::<_, i64>(9)? != 0,
        size_bytes: r.get::<_, i64>(10)?.max(0) as u64,
        last_played_at: r.get::<_, i64>(11)?.max(0) as u64,
        local_path: r.get(12)?,
        thumb_path: r.get(13)?,
        archive_uri: r.get(14)?,
        sha256: r.get(15)?,
        visual_format: r.get(16)?,
        audio_format: r.get(17)?,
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
        "owl" => ("owl".into(), "ינשוף".into(), "сова".into()),
        "frog" => ("frog".into(), "צפרדע".into(), "лягушка".into()),
        "whale" => ("whale".into(), "לווייתן".into(), "кит".into()),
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
        assert_eq!(entry.title_for_lang("he"), "משאית זבל");
        assert_eq!(entry.title_for_lang("ru"), "Мусоровоз");
        assert!(entry.images[0].thumb_path.as_deref().unwrap().ends_with("thumb.webp"));
    }
}
