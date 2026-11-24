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

impl PackIndex {
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(path).map_err(|e| format!("open packs index: {e}"))?;
        conn.execute_batch(PACK_INDEX_SCHEMA)
            .map_err(|e| format!("init packs schema: {e}"))?;
        ensure_thumb_path_column(&conn)?;
        let idx = Self {
            db: Mutex::new(conn),
        };
        idx.seed_default_packs()?;
        Ok(idx)
    }

    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(|e| format!("open in-mem index: {e}"))?;
        conn.execute_batch(PACK_INDEX_SCHEMA)
            .map_err(|e| format!("init packs schema: {e}"))?;
        ensure_thumb_path_column(&conn)?;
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
                aliases_en: "duck mallard quack bird".into(),
                aliases_he: "ברווז געגוע".into(),
                aliases_ru: "утка кряква кря".into(),
                qualifier: String::new(),
                tags: "animal bird water farm".into(),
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
                aliases_en: "dump truck lorry construction vehicle".into(),
                aliases_he: "משאית משאית עפר".into(),
                aliases_ru: "самосвал грузовик".into(),
                qualifier: String::new(),
                tags: "vehicle construction engine".into(),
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
                aliases_en: "jet plane airplane aircraft".into(),
                aliases_he: "מטוס סילון".into(),
                aliases_ru: "самолёт самолет реактивный".into(),
                qualifier: String::new(),
                tags: "vehicle sky aviation".into(),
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
                aliases_en: "hammer nail tool bang".into(),
                aliases_he: "פטיש מסמר".into(),
                aliases_ru: "молоток гвоздь".into(),
                qualifier: String::new(),
                tags: "tool workshop".into(),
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
                aliases_en: "lion roar big cat safari".into(),
                aliases_he: "אריה שאגה".into(),
                aliases_ru: "лев рык".into(),
                qualifier: String::new(),
                tags: "animal wild cat".into(),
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
            if self.get(&rec.canonical_id)?.is_none() {
                self.upsert(&rec)?;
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
                .prepare(
                    "SELECT p.canonical_id, p.subject, p.title, p.aliases_en, p.aliases_he, p.aliases_ru,
                            p.qualifier, p.tags, p.generated, p.pinned, p.size_bytes, p.last_played_at,
                            p.local_path, p.thumb_path, p.archive_uri, p.sha256, p.visual_format, p.audio_format
                     FROM packs_fts
                     JOIN packs p ON p.rowid = packs_fts.rowid
                     WHERE packs_fts MATCH ?1
                     ORDER BY bm25(packs_fts) - (CASE WHEN p.local_path IS NOT NULL THEN 0.5 ELSE 0.0 END)
                     LIMIT ?2",
                )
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

    /// Resolve a `sounds.play(subject, qualifier?)` lookup through the FTS5 index.
    pub fn resolve_for_play(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<Option<PackSearchHit>, String> {
        let qual = qualifier.map(str::trim).filter(|q| !q.is_empty());
        let combined = match qual {
            Some(q) => format!("{} {}", subject.trim(), q),
            None => subject.trim().to_string(),
        };
        let resp = self.search(&combined, 10)?;
        if let Some(q) = qual {
            let q_lower = q.to_lowercase();
            // When caller explicitly requested a qualifier, require a matching qualifier hit so
            // `"duck" + "in a cave"` doesn't silently play plain `"duck"`.
            let found = resp.matches.into_iter().find(|m| {
                m.qualifier
                    .as_deref()
                    .is_some_and(|mq| mq.to_lowercase().contains(&q_lower) || q_lower.contains(&mq.to_lowercase()))
            });
            return Ok(found);
        }
        // Prefer unqualified match when no qualifier requested, else top FTS5 match.
        if let Some(exact) = resp.matches.iter().find(|m| m.qualifier.is_none()).cloned() {
            return Ok(Some(exact));
        }
        Ok(resp.matches.into_iter().next())
    }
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
            "duck mallard quack".into(),
            "ברווז געגוע".into(),
            "утка кряква".into(),
        ),
        "alien" => (
            "alien extraterrestrial ufo".into(),
            "חייזר".into(),
            "пришелец инопланетянин".into(),
        ),
        "owl" => ("owl hoot bird".into(), "ינשוף".into(), "сова".into()),
        "frog" => ("frog ribbit".into(), "צפרדע".into(), "лягушка".into()),
        "whale" => ("whale ocean".into(), "לווייתן".into(), "кит".into()),
        "wolf" => ("wolf howl".into(), "זאב".into(), "волк".into()),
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
}
