// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Opt-in local history of finalized voice exchanges. Live partials stay in the conversation UI.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;

use serde::{Deserialize, Serialize};

pub const KEEP_SECONDS: i64 = 7 * 24 * 3600;
pub const KEEP_EXCHANGES: usize = 50;
/// A pause longer than this starts a new session (a separator line on the page).
pub const SESSION_GAP: i64 = 10 * 60;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Exchange {
    /// Seconds since the epoch.
    pub at: i64,
    /// Who answered ("Home Assistant").
    pub brain: String,
    pub said: String,
    pub answer: String,
    /// "Da capo": the next exchange starts a new session whatever the time.
    #[serde(default)]
    pub new_session: bool,
    /// Stable monotonic session ID preserved across pruning and deletions.
    #[serde(default)]
    pub session_id: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    /// Stable monotonic session identifier (`hdr:<id>`, `usr:<id>`, `bot:<id>`).
    pub id: u64,
    /// 0-based chronological session index (0 = oldest, last = newest).
    pub index: usize,
    /// Epoch seconds of the first exchange in this session.
    pub started_at: i64,
    /// Epoch seconds of the last exchange in this session.
    pub ended_at: i64,
    /// Who answered in this session.
    pub brain: String,
    /// First user prompt (or fallback to first answer / brain).
    pub title: String,
    /// Latest answer (or fallback to latest user prompt).
    pub preview: String,
    /// Number of exchanges in this session.
    pub exchange_count: usize,
}

#[derive(Debug, Default)]
pub struct History {
    list: Vec<Exchange>,
    writer: Option<HistoryWriter>,
    keep: bool,
    /// The next exchange starts a new session ("Da capo").
    fresh: bool,
    /// Monotonic counter for assigning non-shifting session IDs.
    next_session_id: u64,
}

/// Persist only the latest bounded snapshot. A slow disk never queues additional copies or
/// blocks a caption or touch. One writer orders saves, opt-outs and clears.
#[derive(Debug)]
struct HistoryWriter {
    pending: Arc<Mutex<Option<(bool, Vec<Exchange>)>>>,
    wake: Option<mpsc::SyncSender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl HistoryWriter {
    fn new(path: PathBuf, mut saved_keep: bool) -> Self {
        let pending = Arc::new(Mutex::new(None));
        let next = Arc::clone(&pending);
        let (wake, rx) = mpsc::sync_channel(1);
        let thread = std::thread::spawn(move || {
            let dir = path.parent().unwrap_or_else(|| Path::new("."));
            let settings = crate::settings::Settings::in_dir(dir);
            while rx.recv().is_ok() {
                let snapshot = next.lock().unwrap().take();
                let Some((keep, list)): Option<(bool, Vec<Exchange>)> = snapshot else {
                    continue;
                };
                // Record opt-in before writing any text. On revocation always erase the
                // existing file, even when saving the preference fails.
                let consent = if keep == saved_keep {
                    Ok(())
                } else {
                    settings
                        .save_keep_conversations(keep)
                        .inspect(|_| saved_keep = keep)
                };
                let result = if !keep || list.is_empty() {
                    remove_file(&path).and(consent)
                } else {
                    consent.and_then(|_| {
                        let bytes = serde_json::to_vec(&list).map_err(io::Error::other)?;
                        quack_agent::backup::write_file_atomic_durable(&path, &bytes, 0o600)
                    })
                };
                if let Err(err) = result {
                    log::warn!("Conversation storage update failed ({:?})", err.kind());
                }
            }
        });
        Self {
            pending,
            wake: Some(wake),
            thread: Some(thread),
        }
    }

    fn submit(&self, keep: bool, list: &[Exchange]) {
        *self.pending.lock().unwrap() = Some((keep, list.to_vec()));
        if let Some(wake) = &self.wake {
            // A full mailbox already guarantees the worker will read our replacement snapshot.
            if matches!(wake.try_send(()), Err(mpsc::TrySendError::Disconnected(_))) {
                log::warn!("Conversation storage worker stopped");
            }
        }
    }
}

impl Drop for HistoryWriter {
    fn drop(&mut self) {
        self.wake.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn remove_file(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Remove interrupted transcript writes left by a process exit or power loss.
fn remove_history_scratch(path: &Path) -> io::Result<()> {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return Ok(());
    };
    let marker = format!("{name}.tmp");
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let entries = match std::fs::read_dir(dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    for entry in entries {
        let entry = entry?;
        let filename = entry.file_name();
        let Some(suffix) = filename
            .to_str()
            .and_then(|name| name.strip_prefix(&marker))
        else {
            continue;
        };
        // Earlier versions used a fixed .tmp path. Durable writes append .<pid>.<sequence>.
        let numbered = suffix
            .strip_prefix('.')
            .and_then(|pair| pair.split_once('.'))
            .is_some_and(|(pid, sequence)| {
                pid.parse::<u32>().is_ok() && sequence.parse::<u64>().is_ok()
            });
        if suffix.is_empty() || numbered {
            remove_file(&entry.path())?;
        }
    }
    Ok(())
}

impl History {
    pub fn in_memory() -> History {
        History {
            keep: true,
            ..Default::default()
        }
    }

    /// Loads `path` (nothing if `keep` is false: then the file is deleted).
    pub fn load(path: &Path, keep: bool, now: i64) -> History {
        let mut h = History {
            list: Vec::new(),
            writer: Some(HistoryWriter::new(path.to_path_buf(), keep)),
            keep,
            fresh: false,
            next_session_id: 0,
        };
        if let Err(err) = remove_history_scratch(path) {
            log::warn!(
                "Could not remove interrupted history writes ({:?})",
                err.kind()
            );
        }
        if keep {
            if let Ok(s) = std::fs::read_to_string(path) {
                h.list = serde_json::from_str(&s).unwrap_or_else(|e| {
                    log::warn!("Invalid conversation history at line {}", e.line());
                    Vec::new()
                });
                h.reconcile_session_ids();
                // Migrate older file permissions and remove expired exchanges from disk too.
                h.prune(now);
                h.save();
            }
        } else {
            if let Err(err) = remove_file(path) {
                log::warn!("Could not delete disabled history ({:?})", err.kind());
            }
        }
        h
    }

    fn reconcile_session_ids(&mut self) {
        let max_existing = self.list.iter().filter_map(|e| e.session_id).max();
        let mut fallback = max_existing.map_or(0, |m| m.saturating_add(1));
        for range in self.session_ranges() {
            let assigned = self.list[range.clone()]
                .iter()
                .find_map(|e| e.session_id)
                .unwrap_or_else(|| {
                    let id = fallback;
                    fallback = fallback.saturating_add(1);
                    id
                });
            for e in &mut self.list[range] {
                e.session_id = Some(assigned);
            }
        }
        self.next_session_id = self.next_session_id.max(fallback);
    }

    pub fn exchanges(&self) -> &[Exchange] {
        &self.list
    }

    pub fn keeps(&self) -> bool {
        self.keep
    }

    /// Keep or not from now on (off: everything goes).
    pub fn set_keep(&mut self, keep: bool) {
        self.keep = keep;
        if !keep {
            self.list.clear();
        }
        self.save();
    }

    pub fn push(&mut self, at: i64, brain: &str, said: &str, answer: &str) {
        if !self.keep || (said.trim().is_empty() && answer.trim().is_empty()) {
            return;
        }
        let new_session = std::mem::take(&mut self.fresh);
        let starts_new = match self.list.last() {
            None => true,
            Some(prev) => new_session || at - prev.at > SESSION_GAP || brain != prev.brain,
        };
        let session_id = if starts_new {
            let id = self.next_session_id;
            self.next_session_id = self.next_session_id.saturating_add(1);
            id
        } else if let Some(prev_id) = self.list.last().and_then(|prev| prev.session_id) {
            self.next_session_id = self.next_session_id.max(prev_id.saturating_add(1));
            prev_id
        } else {
            let id = self.next_session_id;
            self.next_session_id = self.next_session_id.saturating_add(1);
            id
        };
        self.list.push(Exchange {
            at,
            brain: brain.to_string(),
            said: said.trim().to_string(),
            answer: answer.trim().to_string(),
            new_session,
            session_id: Some(session_id),
        });
        self.prune(at);
        self.save();
    }

    /// "Da capo": what comes next is a new session.
    pub fn start_over(&mut self) {
        self.fresh = true;
    }

    pub fn clear(&mut self) {
        self.list.clear();
        self.save();
    }

    /// Chronological index ranges of distinct conversation sessions (split on `new_session`,
    /// distinct assigned `session_id`, a pause longer than [`SESSION_GAP`], or a change in assistant brain).
    pub fn session_ranges(&self) -> Vec<std::ops::Range<usize>> {
        let mut ranges = Vec::new();
        let mut start = 0usize;
        for (i, e) in self.list.iter().enumerate() {
            if i == 0 {
                continue;
            }
            let prev = &self.list[i - 1];
            let id_changed =
                e.session_id.is_some() && prev.session_id.is_some() && e.session_id != prev.session_id;
            if e.new_session || id_changed || e.at - prev.at > SESSION_GAP || e.brain != prev.brain
            {
                ranges.push(start..i);
                start = i;
            }
        }
        if !self.list.is_empty() {
            ranges.push(start..self.list.len());
        }
        ranges
    }

    /// Chronological summaries of each distinct conversation session.
    pub fn session_summaries(&self) -> Vec<SessionSummary> {
        let mut fallback = self
            .list
            .iter()
            .filter_map(|e| e.session_id)
            .max()
            .map_or(0, |m| m.saturating_add(1));
        self.session_ranges()
            .into_iter()
            .enumerate()
            .map(|(index, range)| {
                let slice = &self.list[range];
                let first = &slice[0];
                let last = &slice[slice.len() - 1];
                let id = slice
                    .iter()
                    .find_map(|e| e.session_id)
                    .unwrap_or_else(|| {
                        let next = fallback;
                        fallback = fallback.saturating_add(1);
                        next
                    });
                let title = slice
                    .iter()
                    .find_map(|e| (!e.said.is_empty()).then(|| e.said.clone()))
                    .or_else(|| {
                        slice
                            .iter()
                            .find_map(|e| (!e.answer.is_empty()).then(|| e.answer.clone()))
                    })
                    .unwrap_or_else(|| first.brain.clone());
                let preview = slice
                    .iter()
                    .rev()
                    .find_map(|e| (!e.answer.is_empty()).then(|| e.answer.clone()))
                    .or_else(|| {
                        slice
                            .iter()
                            .rev()
                            .find_map(|e| (!e.said.is_empty()).then(|| e.said.clone()))
                    })
                    .unwrap_or_default();
                SessionSummary {
                    id,
                    index,
                    started_at: first.at,
                    ended_at: last.at,
                    brain: first.brain.clone(),
                    title,
                    preview,
                    exchange_count: slice.len(),
                }
            })
            .collect()
    }

    /// Deletes one conversation session by chronological index; preserves session boundary for
    /// any following session and persists the updated snapshot.
    pub fn delete_session(&mut self, session_index: usize) -> bool {
        let ranges = self.session_ranges();
        let Some(range) = ranges.get(session_index).cloned() else {
            return false;
        };
        let had_next = range.end < self.list.len();
        self.list.drain(range.clone());
        if had_next && range.start < self.list.len() {
            self.list[range.start].new_session = true;
        }
        self.save();
        true
    }

    /// Deletes one conversation session by its stable monotonic [`SessionSummary::id`].
    pub fn delete_session_by_id(&mut self, session_id: u64) -> bool {
        let Some(pos) = self
            .session_summaries()
            .iter()
            .position(|s| s.id == session_id)
        else {
            return false;
        };
        self.delete_session(pos)
    }

    fn prune(&mut self, now: i64) {
        self.list.retain(|e| now - e.at <= KEEP_SECONDS);
        if self.list.len() > KEEP_EXCHANGES {
            let extra = self.list.len() - KEEP_EXCHANGES;
            self.list.drain(..extra);
        }
    }

    /// Grouped UI rows for the Conversations page: newest-first session summary cards
    /// (`card`, `card-meta`, `card-preview`, `card-id`) followed by per-session thread lines
    /// (`hdr:<id>`, `usr:<id>`, `bot:<id>`).
    pub fn grouped_rows(&self, when: impl Fn(i64) -> String) -> Vec<(String, String)> {
        let ranges = self.session_ranges();
        if ranges.is_empty() {
            return Vec::new();
        }
        let summaries = self.session_summaries();
        let mut out = Vec::new();
        for summary in summaries.iter().rev() {
            let turns = if summary.exchange_count == 1 {
                "1 turn".to_string()
            } else {
                format!("{} turns", summary.exchange_count)
            };
            let meta = format!("{} · {}", when(summary.started_at), turns);
            out.push(("card".into(), summary.title.clone()));
            out.push(("card-meta".into(), meta));
            out.push(("card-preview".into(), summary.preview.clone()));
            out.push(("card-id".into(), summary.id.to_string()));
        }
        for (summary, range) in summaries.iter().zip(ranges.into_iter()) {
            let id = summary.id;
            let slice = &self.list[range];
            let first = &slice[0];
            out.push((
                format!("hdr:{id}"),
                format!("{} · {}", when(first.at), first.brain),
            ));
            for e in slice {
                if !e.said.is_empty() {
                    out.push((format!("usr:{id}"), e.said.clone()));
                }
                if !e.answer.is_empty() {
                    out.push((format!("bot:{id}"), e.answer.clone()));
                }
            }
        }
        out
    }

    /// The page's lines, oldest first: ("sep", "Oggi · 14:02 · Home Assistant"), ("user", …),
    /// ("character", …). `when` writes a session's start (seconds since the epoch).
    pub fn lines(&self, when: impl Fn(i64) -> String) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let mut last: Option<&Exchange> = None;
        for e in &self.list {
            let new = match last {
                None => true,
                Some(l) => e.new_session || e.at - l.at > SESSION_GAP || e.brain != l.brain,
            };
            if new {
                out.push(("sep".into(), format!("{} · {}", when(e.at), e.brain)));
            }
            if !e.said.is_empty() {
                out.push(("user".into(), e.said.clone()));
            }
            if !e.answer.is_empty() {
                out.push(("character".into(), e.answer.clone()));
            }
            last = Some(e);
        }
        out
    }

    fn save(&self) {
        if let Some(writer) = &self.writer {
            writer.submit(self.keep, &self.list);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_7_days_or_50_exchanges() {
        let mut h = History::in_memory();
        for i in 0..60 {
            h.push(1000 + i, "HA", &format!("q{i}"), "a");
        }
        assert_eq!(h.exchanges().len(), KEEP_EXCHANGES);
        assert_eq!(h.exchanges()[0].said, "q10");
        h.push(1000 + KEEP_SECONDS + 100, "HA", "late", "a");
        assert_eq!(h.exchanges().len(), 1);
    }

    #[test]
    fn sessions_by_pause_brain_and_start_over() {
        let mut h = History::in_memory();
        h.push(0, "HA", "one", "1");
        h.push(60, "HA", "two", "2");
        h.push(60 + SESSION_GAP + 1, "HA", "three", "");
        h.start_over();
        h.push(60 + SESSION_GAP + 30, "HA", "four", "4");
        let lines = h.lines(|t| t.to_string());
        let kinds: Vec<&str> = lines.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            kinds,
            [
                "sep",
                "user",
                "character",
                "user",
                "character",
                "sep",
                "user",
                "sep",
                "user",
                "character"
            ]
        );
        assert_eq!(lines[0].1, "0 · HA");
    }

    #[test]
    fn revoking_history_discards_pending_writes_and_survives_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conversations.json");
        let settings = crate::settings::Settings::in_dir(dir.path());
        let mut h = History::load(&path, settings.keep_conversations(), 0);
        h.set_keep(true);
        for at in 0..50 {
            h.push(at, "Quack", "sample question", "sample reply");
        }
        h.set_keep(false);
        h.push(60, "Quack", "after opt-out", "reply");
        assert!(h.exchanges().is_empty());
        drop(h);
        assert!(!settings.keep_conversations());
        assert!(!path.exists());
    }

    #[test]
    fn restart_erases_interrupted_history_and_leaves_unrelated_files_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conversations.json");
        for name in [
            "conversations.json.tmp",
            "conversations.json.tmp.42.1",
            "other.tmp.42.1",
        ] {
            std::fs::write(dir.path().join(name), "fixture").unwrap();
        }
        let old = Exchange {
            at: 0,
            brain: "Quack".into(),
            said: "expired".into(),
            answer: "".into(),
            new_session: false,
            session_id: None,
        };
        std::fs::write(&path, serde_json::to_vec(&[old]).unwrap()).unwrap();
        drop(History::load(&path, true, KEEP_SECONDS + 1));
        assert!(!path.exists());
        assert!(!dir.path().join("conversations.json.tmp").exists());
        assert!(!dir.path().join("conversations.json.tmp.42.1").exists());
        assert!(dir.path().join("other.tmp.42.1").exists());
    }

    #[test]
    fn nothing_kept_when_off() {
        let dir =
            std::env::temp_dir().join(format!("home-companion-history-{}", std::process::id()));
        let path = dir.join("conversations.json");
        let mut h = History::load(&path, true, 0);
        h.push(10, "HA", "hello", "hi");
        drop(h); // Flush the ordered writer before simulating a process restart.
        assert!(path.exists());
        assert_eq!(History::load(&path, true, 20).exchanges().len(), 1);
        let h2 = History::load(&path, false, 20);
        assert!(h2.exchanges().is_empty());
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn grouped_sessions_summarize_and_delete_independently() {
        let mut h = History::in_memory();
        h.push(100, "Quack", "What's the weather?", "Sunny and 22 degrees.");
        h.push(160, "Quack", "And tomorrow?", "Partly cloudy, high of 24.");
        // Gap > 10 minutes starts a second session.
        h.push(160 + SESSION_GAP + 5, "Quack", "Set a timer for pasta", "10 minute timer started.");
        // Explicit start_over starts a third session even immediately after.
        h.start_over();
        h.push(160 + SESSION_GAP + 20, "Quack", "Why can we see the moon?", "The moon reflects sunlight.");

        let summaries = h.session_summaries();
        assert_eq!(summaries.len(), 3);
        assert_eq!(summaries[0].title, "What's the weather?");
        assert_eq!(summaries[0].preview, "Partly cloudy, high of 24.");
        assert_eq!(summaries[0].exchange_count, 2);
        assert_eq!(summaries[1].title, "Set a timer for pasta");
        assert_eq!(summaries[1].exchange_count, 1);
        assert_eq!(summaries[2].title, "Why can we see the moon?");
        assert_eq!(summaries[2].preview, "The moon reflects sunlight.");

        // grouped_rows puts newest session card first and scopes thread rows by session id.
        let rows = h.grouped_rows(|t| format!("t{t}"));
        assert_eq!(rows[0], ("card".into(), "Why can we see the moon?".into()));
        assert_eq!(rows[2], ("card-preview".into(), "The moon reflects sunlight.".into()));
        assert_eq!(rows[3], ("card-id".into(), "2".into()));
        assert!(rows.iter().any(|(k, v)| k == "usr:0" && v == "What's the weather?"));
        assert!(rows.iter().any(|(k, v)| k == "bot:2" && v == "The moon reflects sunlight."));

        // Deleting the middle session preserves the boundary between sessions 0 and 2 AND keeps
        // monotonic session IDs stable (session 2 keeps id=2 rather than shifting to 1).
        assert!(h.delete_session(1));
        let after = h.session_summaries();
        assert_eq!(after.len(), 2);
        assert_eq!(after[0].title, "What's the weather?");
        assert_eq!(after[0].id, 0);
        assert_eq!(after[1].title, "Why can we see the moon?");
        assert_eq!(after[1].id, 2);
        assert!(!h.delete_session(9));

        // Deleting by stable id and pruning past KEEP_EXCHANGES never shifts surviving IDs or
        // reuses previously allocated session IDs.
        assert!(h.delete_session_by_id(0));
        let remaining = h.session_summaries();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, 2);
        let rows_after_delete = h.grouped_rows(|t| format!("t{t}"));
        assert!(rows_after_delete.iter().any(|(k, _)| k == "hdr:2"));
        assert!(!rows_after_delete.iter().any(|(k, _)| k == "hdr:0"));

        h.start_over();
        h.push(160 + SESSION_GAP + 40, "Quack", "Next session", "Fresh reply");
        let after_new = h.session_summaries();
        assert_eq!(after_new.len(), 2);
        assert_eq!(after_new[0].id, 2);
        assert_eq!(after_new[1].id, 3);
    }

    #[test]
    fn pruning_oldest_exchanges_keeps_remaining_session_ids_monotonic() {
        let mut h = History::in_memory();
        h.push(100, "Quack", "Old session", "Old reply");
        h.start_over();
        h.push(200, "Quack", "Surviving session", "Surviving reply");
        let mid_id = h.session_summaries()[1].id;
        assert_eq!(mid_id, 1);

        h.start_over();
        for i in 0..KEEP_EXCHANGES as i64 {
            h.push(300 + i, "Quack", &format!("q{i}"), "a");
        }
        let summaries = h.session_summaries();
        assert!(summaries.iter().all(|s| s.id > 1));
    }
}
