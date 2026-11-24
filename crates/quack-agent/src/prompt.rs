// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Structured prompt & dynamic context assembly + SQLite FTS5 household memory.
//!
//! Loads editable persona and voice-rule markdown files from disk (falling back to
//! clean defaults if not yet created), injects a live device snapshot, compact
//! allowlisted Home summary (omitted when HA is unconfigured), compact Sounds Pack
//! summary, and recalled SQLite FTS5 household facts. Inspectable offline or on-device
//! via `quackctl prompt preview`.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::policy::sanitize_text;

pub const DEFAULT_PERSONA_MD: &str = "\
You are Quack, a calm, helpful household voice companion on a kitchen smart display.\n\
Keep spoken answers concise, warm, and natural. Never invent device states—use your tools.\n";

pub const DEFAULT_VOICE_RULES_MD: &str = "\
- Speak naturally in English, Hebrew (עברית), or Russian (Русский), matching the user's language.\n\
- When asked what sound an animal, vehicle, or object makes, call `sounds.play` immediately.\n\
- When asked for a timer, call `timer.set`.\n\
- When asked to control an allowlisted home light or scene (if Home tools are available), call `home.set` or `home.scene`.\n\
- Never claim to unlock doors or disarm alarms; those actions are blocked by hardware policy.\n\
- Keep replies brief (1-2 sentences) so audio feels snappy.\n";

/// A stored household memory fact.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemoryFact {
    pub id: i64,
    pub text: String,
    pub kind: String,
    pub importance: i64,
}

/// SQLite + FTS5 household memory store.
pub struct HouseholdMemory {
    db: Mutex<Connection>,
}

const MEMORY_SCHEMA: &str = "
PRAGMA journal_mode = WAL;
CREATE TABLE IF NOT EXISTS facts (
    id INTEGER PRIMARY KEY,
    text TEXT NOT NULL,
    kind TEXT NOT NULL DEFAULT 'household',
    importance INTEGER NOT NULL DEFAULT 5,
    created_at INTEGER NOT NULL
);
CREATE VIRTUAL TABLE IF NOT EXISTS facts_fts USING fts5(
    text, content='facts', content_rowid='id', tokenize='unicode61 remove_diacritics 2'
);
CREATE TRIGGER IF NOT EXISTS facts_ai AFTER INSERT ON facts BEGIN
    INSERT INTO facts_fts(rowid, text) VALUES (new.id, new.text);
END;
CREATE TRIGGER IF NOT EXISTS facts_ad AFTER DELETE ON facts BEGIN
    INSERT INTO facts_fts(facts_fts, rowid, text) VALUES ('delete', old.id, old.text);
END;
CREATE TRIGGER IF NOT EXISTS facts_au AFTER UPDATE OF text ON facts BEGIN
    INSERT INTO facts_fts(facts_fts, rowid, text) VALUES ('delete', old.id, old.text);
    INSERT INTO facts_fts(rowid, text) VALUES (new.id, new.text);
END;
";

impl HouseholdMemory {
    pub fn open(path: &Path) -> Result<Self, rusqlite::Error> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(MEMORY_SCHEMA)?;
        Ok(Self {
            db: Mutex::new(conn),
        })
    }

    pub fn open_in_memory() -> Result<Self, rusqlite::Error> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(MEMORY_SCHEMA)?;
        Ok(Self {
            db: Mutex::new(conn),
        })
    }

    pub fn remember(&self, text: &str, kind: &str, importance: i64) -> Result<i64, rusqlite::Error> {
        let clean = sanitize_text(text.trim(), 512);
        let now = chrono::Utc::now().timestamp();
        let db = self.db.lock().unwrap();
        db.execute(
            "INSERT INTO facts(text, kind, importance, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![clean, kind, importance.clamp(1, 10), now],
        )?;
        Ok(db.last_insert_rowid())
    }

    pub fn recall(&self, query: &str, limit: usize) -> Result<Vec<MemoryFact>, rusqlite::Error> {
        let Some(fts) = build_fts_query(query) else {
            return self.top_facts(limit);
        };
        let db = self.db.lock().unwrap();
        let mut stmt = db.prepare(
            "SELECT f.id, f.text, f.kind, f.importance
             FROM facts_fts
             JOIN facts f ON f.id = facts_fts.rowid
             WHERE facts_fts MATCH ?1
             ORDER BY bm25(facts_fts) - f.importance * 0.1
             LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![fts, limit as i64], |r| {
                Ok(MemoryFact {
                    id: r.get(0)?,
                    text: r.get(1)?,
                    kind: r.get(2)?,
                    importance: r.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn top_facts(&self, limit: usize) -> Result<Vec<MemoryFact>, rusqlite::Error> {
        let db = self.db.lock().unwrap();
        let mut stmt = db.prepare(
            "SELECT id, text, kind, importance
             FROM facts
             ORDER BY importance DESC, id DESC
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit as i64], |r| {
                Ok(MemoryFact {
                    id: r.get(0)?,
                    text: r.get(1)?,
                    kind: r.get(2)?,
                    importance: r.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

fn build_fts_query(text: &str) -> Option<String> {
    let mut terms: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|w| w.chars().count() >= 2)
        .map(|w| format!("\"{w}\"*"))
        .collect();
    terms.sort();
    terms.dedup();
    terms.truncate(10);
    (!terms.is_empty()).then(|| terms.join(" OR "))
}

/// Live dynamic snapshot injected into the system prompt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromptContextSnapshot {
    pub local_time: String,
    pub active_app: String,
    pub clock_face: String,
    pub active_character: String,
    pub character_visible: bool,
    pub night_mode: bool,
    pub muted: bool,
    pub active_sound: Option<String>,
    pub active_timers: Vec<String>,
    pub background_jobs: Vec<String>,
    pub calendar_next: Option<String>,
    pub sounds_packs: Vec<String>,
    pub home_entities: Vec<String>,
}

/// Loads editable prompt files from disk and assembles the runtime system prompt.
pub struct PromptAssembler {
    prompts_dir: PathBuf,
}

impl PromptAssembler {
    pub fn new(prompts_dir: impl Into<PathBuf>) -> Self {
        Self {
            prompts_dir: prompts_dir.into(),
        }
    }

    /// Ensure default editable prompt files exist on disk without overwriting user edits.
    pub fn ensure_default_files(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.prompts_dir)?;
        let persona_path = self.prompts_dir.join("persona.md");
        if !persona_path.exists() {
            std::fs::write(&persona_path, DEFAULT_PERSONA_MD)?;
        }
        let rules_path = self.prompts_dir.join("voice_rules.md");
        if !rules_path.exists() {
            std::fs::write(&rules_path, DEFAULT_VOICE_RULES_MD)?;
        }
        Ok(())
    }

    pub fn assemble(
        &self,
        snapshot: &PromptContextSnapshot,
        memory: &HouseholdMemory,
        query_hint: Option<&str>,
    ) -> String {
        let persona = std::fs::read_to_string(self.prompts_dir.join("persona.md"))
            .unwrap_or_else(|_| DEFAULT_PERSONA_MD.to_string());
        let rules = std::fs::read_to_string(self.prompts_dir.join("voice_rules.md"))
            .unwrap_or_else(|_| DEFAULT_VOICE_RULES_MD.to_string());

        let facts = match query_hint {
            Some(q) if !q.trim().is_empty() => memory.recall(q, 6).unwrap_or_default(),
            _ => memory.top_facts(6).unwrap_or_default(),
        };

        let mut out = String::new();
        out.push_str("# Persona\n");
        out.push_str(persona.trim());
        out.push_str("\n\n# Voice Rules\n");
        out.push_str(rules.trim());
        out.push_str("\n\n# Live Device State\n");
        out.push_str(&format!(
            "- time: {}\n- active_app: {}\n- clock_face: {}\n- active_character: {} (visible={})\n- night_mode: {}\n- muted: {}\n",
            sanitize_text(&snapshot.local_time, 64),
            sanitize_text(&snapshot.active_app, 64),
            sanitize_text(&snapshot.clock_face, 64),
            sanitize_text(&snapshot.active_character, 64),
            snapshot.character_visible,
            snapshot.night_mode,
            snapshot.muted,
        ));
        if let Some(ref sound) = snapshot.active_sound {
            out.push_str(&format!("- active_sound: {}\n", sanitize_text(sound, 128)));
        }
        if !snapshot.active_timers.is_empty() {
            let joined = snapshot
                .active_timers
                .iter()
                .map(|t| sanitize_text(t, 64))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!("- active_timers: {joined}\n"));
        }
        if !snapshot.background_jobs.is_empty() {
            let joined = snapshot
                .background_jobs
                .iter()
                .map(|j| sanitize_text(j, 128))
                .collect::<Vec<_>>()
                .join("; ");
            out.push_str(&format!("- background_jobs: {joined}\n"));
        }
        if let Some(ref cal) = snapshot.calendar_next {
            out.push_str(&format!("- calendar_next: {}\n", sanitize_text(cal, 160)));
        }

        out.push_str("\n# Local Sounds Packs\n");
        if snapshot.sounds_packs.is_empty() {
            out.push_str("- (none installed; call sounds.create to add)\n");
        } else {
            let joined = snapshot
                .sounds_packs
                .iter()
                .map(|p| sanitize_text(p, 64))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!("- available: {joined}\n"));
        }

        if !snapshot.home_entities.is_empty() {
            out.push_str("\n# Allowlisted Home Integration\n");
            for entity in &snapshot.home_entities {
                out.push_str(&format!("- {}\n", sanitize_text(entity, 128)));
            }
        }

        if !facts.is_empty() {
            out.push_str("\n# Household Memory\n");
            for f in &facts {
                out.push_str(&format!("- [{}] {}\n", f.kind, sanitize_text(&f.text, 256)));
            }
        }

        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn fts5_memory_and_editable_prompt_assembly() {
        let dir = tempdir().unwrap();
        let mem = HouseholdMemory::open(&dir.path().join("memory.db")).unwrap();
        mem.remember("The kids love duck and dump truck sounds", "household", 8)
            .unwrap();
        mem.remember("מטבח is the kitchen light", "home", 7)
            .unwrap();

        let recalled = mem.recall("duck sounds", 5).unwrap();
        assert_eq!(recalled.len(), 1);
        assert!(recalled[0].text.contains("duck"));

        let prompts_dir = dir.path().join("prompts");
        let assembler = PromptAssembler::new(&prompts_dir);
        assembler.ensure_default_files().unwrap();
        // Verify editing the prompt file on disk changes the assembled prompt.
        std::fs::write(prompts_dir.join("persona.md"), "Custom Quack Persona.").unwrap();

        let snap = PromptContextSnapshot {
            local_time: "2026-11-24T21:00:00Z".into(),
            active_app: "clock".into(),
            clock_face: "flip".into(),
            active_character: "alfred".into(),
            character_visible: false,
            night_mode: false,
            muted: false,
            active_sound: None,
            active_timers: vec!["pasta (180s)".into()],
            background_jobs: vec![],
            calendar_next: None,
            sounds_packs: vec!["duck".into(), "dump-truck".into()],
            home_entities: vec!["light.kitchen (Kitchen Light: off)".into()],
        };
        let prompt = assembler.assemble(&snap, &mem, Some("duck"));
        assert!(prompt.contains("Custom Quack Persona."));
        assert!(prompt.contains("light.kitchen"));
        assert!(prompt.contains("duck, dump-truck"));
        assert!(prompt.contains("The kids love duck"));
    }
}
