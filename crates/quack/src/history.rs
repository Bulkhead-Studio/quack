// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Opt-in local history of finalized voice exchanges. Live partials stay in the conversation UI.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use quack_agent::system2::{System2Request, System2Role, System2Router};
use serde::{Deserialize, Serialize};

pub const KEEP_SECONDS: i64 = 7 * 24 * 3600;
pub const KEEP_EXCHANGES: usize = 500;
/// A pause longer than this starts a new session (a separator line on the page).
pub const SESSION_GAP: i64 = 10 * 60;
/// Timeout budget for async System-2 post-turn transcript cleanup so slow/offline endpoints
/// fall back quickly to deterministic local cleanup without stalling background tasks.
const SYSTEM2_CLEANUP_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_PENDING_CLEANUPS_PER_PATH: usize = 32;

static WAKE_ACTIVATION_EPOCH: AtomicU64 = AtomicU64::new(0);
static NEXT_EXCHANGE_ID: OnceLock<AtomicU64> = OnceLock::new();

fn exchange_id_counter() -> &'static AtomicU64 {
    NEXT_EXCHANGE_ID.get_or_init(|| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        AtomicU64::new(now.as_micros() as u64)
    })
}

/// Allocate a process-unique monotonic identifier for a persisted conversation exchange so
/// async System-2 cleanup targets the exact exchange even when duplicate text is saved.
pub fn next_exchange_id() -> u64 {
    exchange_id_counter().fetch_add(1, Ordering::Relaxed)
}

/// Notify disk-backed [`History`] instances that a distinct wake-word activation has started
/// a new conversation session so exchanges are never coalesced across separate wakes.
pub fn notify_wake_activation() -> u64 {
    WAKE_ACTIVATION_EPOCH
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1)
}

struct HistoryPathGate {
    keep: Option<bool>,
    epoch: u64,
    io_lock: Arc<Mutex<()>>,
}

fn normalize_history_path(path: &Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    for parent in path.ancestors().skip(1) {
        if let Ok(canonical) = std::fs::canonicalize(parent) {
            return canonical.join(path.strip_prefix(parent).expect("ancestor of history path"));
        }
    }
    path
}

fn history_path_gates() -> &'static Mutex<HashMap<PathBuf, HistoryPathGate>> {
    static GATES: OnceLock<Mutex<HashMap<PathBuf, HistoryPathGate>>> = OnceLock::new();
    GATES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn with_history_gate<T>(path: &Path, f: impl FnOnce(&mut HistoryPathGate) -> T) -> T {
    let key = normalize_history_path(path);
    let mut gates = history_path_gates()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    f(gates.entry(key).or_insert_with(|| HistoryPathGate {
        keep: None,
        epoch: 0,
        io_lock: Arc::new(Mutex::new(())),
    }))
}

fn snapshot_history_gate(path: &Path) -> (bool, u64, Arc<Mutex<()>>) {
    let (registered_keep, epoch, io_lock) =
        with_history_gate(path, |gate| (gate.keep, gate.epoch, Arc::clone(&gate.io_lock)));
    let keep = registered_keep.unwrap_or_else(|| {
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        crate::settings::Settings::in_dir(dir).keep_conversations()
    });
    (keep, epoch, io_lock)
}

/// Call while holding the path's I/O lock.
fn update_history_gate(path: &Path, keep: Option<bool>, invalidate: bool) -> u64 {
    let epoch = with_history_gate(path, |gate| {
        if let Some(keep) = keep {
            gate.keep = Some(keep);
        }
        if invalidate {
            gate.epoch = gate.epoch.saturating_add(1);
        }
        gate.epoch
    });
    if invalidate {
        clear_pending_cleanups(path);
    }
    epoch
}

/// Returns whether conversation history persistence (`keep_conversations`) is currently enabled
/// for `path`, consulting the live [`History`] gate first and falling back to persisted settings.
pub fn is_history_keep_enabled(path: &Path) -> bool {
    snapshot_history_gate(path).0
}

/// Cleaned post-turn transcript and concise summary produced by System 2 or the deterministic
/// local cleanup fallback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanedExchange {
    pub said: String,
    pub answer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Debug, Clone)]
struct PendingCleanup {
    exchange_id: Option<u64>,
    raw_said: String,
    raw_answer: String,
    cleaned: CleanedExchange,
}

fn pending_cleanups_map() -> &'static Mutex<HashMap<PathBuf, Vec<PendingCleanup>>> {
    static MAP: OnceLock<Mutex<HashMap<PathBuf, Vec<PendingCleanup>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn enqueue_pending_cleanup(path: &Path, entry: PendingCleanup) {
    let key = normalize_history_path(path);
    let mut map = pending_cleanups_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let list = map.entry(key).or_default();
    if list.len() >= MAX_PENDING_CLEANUPS_PER_PATH {
        list.remove(0);
    }
    list.push(entry);
}

fn clear_pending_cleanups(path: &Path) {
    let key = normalize_history_path(path);
    let mut map = pending_cleanups_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.remove(&key);
}

fn apply_pending_cleanups_to_list(path: &Path, list: &mut [Exchange]) -> usize {
    let key = normalize_history_path(path);
    let map = pending_cleanups_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.get(&key)
        .into_iter()
        .flatten()
        .filter(|item| {
            apply_cleaned_entry(
                list,
                item.exchange_id,
                &item.raw_said,
                &item.raw_answer,
                &item.cleaned,
            )
        })
        .count()
}

fn apply_cleaned_entry(
    list: &mut [Exchange],
    exchange_id: Option<u64>,
    raw_said: &str,
    raw_answer: &str,
    cleaned: &CleanedExchange,
) -> bool {
    let target = if let Some(id) = exchange_id {
        list.iter_mut().rev().find(|e| e.id == Some(id))
    } else {
        let raw_s = raw_said.trim();
        let raw_a = raw_answer.trim();
        let local_raw = clean_transcript_local(raw_s, raw_a);
        list.iter_mut().rev().find(|e| {
            e.id.is_none()
                && ((e.said == raw_s && e.answer == raw_a)
                    || (e.said == local_raw.said && e.answer == local_raw.answer))
        })
    };
    let Some(target) = target else {
        return false;
    };
    if !cleaned.said.trim().is_empty() {
        target.said = cleaned.said.trim().to_string();
    }
    if !cleaned.answer.trim().is_empty() {
        target.answer = cleaned.answer.trim().to_string();
    }
    if let Some(ref summary) = cleaned.summary
        && !summary.trim().is_empty()
    {
        target.summary = Some(summary.trim().to_string());
    }
    true
}

fn strip_stt_noise_tokens(input: &str) -> String {
    const NOISE_MARKERS: &[&str] = &[
        "<noise>",
        "<unk>",
        "<silence>",
        "[noise]",
        "[inaudible]",
        "[music]",
        "[laughter]",
        "[silence]",
        "(noise)",
        "(inaudible)",
        "(silence)",
    ];
    let mut text = input
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>();
    for marker in NOISE_MARKERS {
        let lower = text.to_ascii_lowercase();
        let mut out = String::with_capacity(text.len());
        let mut cursor = 0usize;
        while let Some(pos) = lower[cursor..].find(marker) {
            let abs = cursor + pos;
            out.push_str(&text[cursor..abs]);
            out.push(' ');
            cursor = abs + marker.len();
        }
        out.push_str(&text[cursor..]);
        text = out;
    }
    text
}

fn strip_leading_wake_fragment(text: &str) -> &str {
    let trimmed = text.trim();
    let lower = trimmed.to_ascii_lowercase();
    for prefix in [
        "hey quack,",
        "hey quack ",
        "ok quack,",
        "okay quack,",
        "quack,",
    ] {
        if lower.starts_with(prefix) {
            let rest = trimmed[prefix.len()..].trim_start_matches([' ', ',', '.', '!', '?']);
            if !rest.is_empty() {
                return rest;
            }
        }
    }
    trimmed
}

fn collapse_whitespace_and_stutters(input: &str, dedupe_stutters: bool) -> String {
    let mut words: Vec<&str> = Vec::new();
    for tok in input.split_whitespace() {
        if dedupe_stutters
            && let Some(prev) = words.last()
            && prev.eq_ignore_ascii_case(tok)
            && tok.chars().all(|c| c.is_alphabetic())
        {
            continue;
        }
        words.push(tok);
    }
    let mut joined = words.join(" ");
    for punct in [" ,", " .", " ?", " !", " ;", " :"] {
        while joined.contains(punct) {
            joined = joined.replace(punct, &punct[1..]);
        }
    }
    joined.trim().to_string()
}

fn clean_tts_markdown(input: &str) -> String {
    let stripped = strip_stt_noise_tokens(input)
        .replace("**", "")
        .replace("__", "")
        .replace('`', "");
    collapse_whitespace_and_stutters(&stripped, false)
}

fn truncate_summary(text: &str, max_chars: usize) -> Option<String> {
    let clean = text.trim();
    if clean.is_empty() {
        return None;
    }
    let mut chars = clean.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let trimmed = prefix.trim_end();
        Some(format!("{trimmed}…"))
    } else {
        Some(prefix)
    }
}

/// Deterministic local post-turn transcript cleanup & summary fallback (used offline, when
/// System 2 is unconfigured, or when System 2 times out/errors).
pub fn clean_transcript_local(said: &str, answer: &str) -> CleanedExchange {
    let raw_said = strip_stt_noise_tokens(said);
    let without_wake = strip_leading_wake_fragment(&raw_said);
    let clean_said = collapse_whitespace_and_stutters(without_wake, true);
    let clean_answer = clean_tts_markdown(answer);
    let summary_source = if !clean_said.is_empty() {
        clean_said.as_str()
    } else {
        clean_answer.as_str()
    };
    let summary = truncate_summary(summary_source, 96);
    CleanedExchange {
        said: clean_said,
        answer: clean_answer,
        summary,
    }
}

fn contains_hebrew(text: &str) -> bool {
    text.chars().any(|c| matches!(c, '\u{0590}'..='\u{05FF}'))
}

fn contains_cyrillic(text: &str) -> bool {
    text.chars().any(|c| matches!(c, '\u{0400}'..='\u{04FF}'))
}

/// Ensures System-2's cleaned `summary` preserves the non-Latin script (Hebrew/Cyrillic) present
/// in the exchange so Latin-only English translations never overwrite Hebrew or Russian summaries.
fn summary_preserves_exchange_script(
    local_said: &str,
    local_answer: &str,
    candidate_summary: &str,
) -> bool {
    let has_he = contains_hebrew(local_said) || contains_hebrew(local_answer);
    let has_cy = contains_cyrillic(local_said) || contains_cyrillic(local_answer);
    match (has_he, has_cy) {
        (true, false) => contains_hebrew(candidate_summary),
        (false, true) => contains_cyrillic(candidate_summary),
        (true, true) => contains_hebrew(candidate_summary) || contains_cyrillic(candidate_summary),
        (false, false) => true,
    }
}

fn apply_system2_cleanup_json(local: CleanedExchange, val: &serde_json::Value) -> CleanedExchange {
    let next_said = val
        .get("said")
        .and_then(serde_json::Value::as_str)
        .map(|s| collapse_whitespace_and_stutters(&strip_stt_noise_tokens(s), false))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| local.said.clone());
    let next_answer = val
        .get("answer")
        .and_then(serde_json::Value::as_str)
        .map(clean_tts_markdown)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| local.answer.clone());
    let next_summary = val
        .get("summary")
        .and_then(serde_json::Value::as_str)
        .map(|s| collapse_whitespace_and_stutters(&strip_stt_noise_tokens(s), false))
        .and_then(|s| truncate_summary(&s, 96))
        .filter(|s| summary_preserves_exchange_script(&local.said, &local.answer, s))
        .or(local.summary);

    CleanedExchange {
        said: next_said,
        answer: next_answer,
        summary: next_summary,
    }
}

/// Async, non-blocking System-2 post-turn transcript cleanup and summarizer hook.
/// Corrects minor STT/TTS noise while strictly preserving the original language(s), falling
/// back deterministically to [`clean_transcript_local`] when offline, unconfigured, or timed out.
async fn clean_exchange_with_system2(
    system2: Option<&System2Router>,
    said: &str,
    answer: &str,
    spoken_languages: &[String],
    allowed: &(dyn Fn() -> bool + Sync),
) -> CleanedExchange {
    let local = clean_transcript_local(said, answer);
    let Some(router) = system2 else {
        return local;
    };
    if local.said.is_empty() && local.answer.is_empty() {
        return local;
    }
    let langs = if spoken_languages.is_empty() {
        "en".to_string()
    } else {
        spoken_languages.join(", ")
    };
    // Keep static rules inside `system_prompt` for implicit prefix caching across turns, and
    // explicitly mandate writing `summary` in the exact same language and script as the exchange.
    let system_prompt = format!(
        "You clean minor speech-to-text / text-to-speech artifacts from one household voice exchange for local history.\n\
         Household languages: [{langs}]. Keep edits minimal and faithful; NEVER invent facts.\n\
         Return strict JSON with keys `said`, `answer`, and `summary` (3-8 words).\n\
         CRITICAL: Write `said`, `answer`, AND `summary` in the EXACT same language and script as `User said` / `Assistant answered` (e.g., Hebrew in Hebrew script, Russian in Cyrillic script). NEVER translate `summary` into English."
    );
    let prompt = format!(
        "User said: {}\n\
         Assistant answered: {}",
        local.said, local.answer
    );
    let schema = serde_json::json!({
        "type": "OBJECT",
        "properties": {
            "said": { "type": "STRING" },
            "answer": { "type": "STRING" },
            "summary": { "type": "STRING" }
        },
        "required": ["said", "answer", "summary"]
    });
    let req = System2Request::new(System2Role::FastTemplate, prompt)
        .with_system_prompt(system_prompt)
        .with_json_schema(schema)
        .with_max_output_bytes(4096);

    let Ok(Ok(resp)) = tokio::time::timeout(
        SYSTEM2_CLEANUP_TIMEOUT,
        router.generate_if(&req, allowed),
    )
    .await else {
        return local;
    };
    let parsed = resp
        .json
        .or_else(|| serde_json::from_str::<serde_json::Value>(&resp.text).ok());
    let Some(val) = parsed else {
        return local;
    };
    apply_system2_cleanup_json(local, &val)
}

/// Spawn an async, non-blocking System-2 post-turn cleanup job that updates the saved
/// `conversations.json` history entry cleanly (without ever recreating a revoked/deleted file)
/// and queues the patch for any active [`History`] instance sharing `history_path`.
pub fn spawn_system2_cleanup(
    rt: &tokio::runtime::Handle,
    system2: Option<Arc<System2Router>>,
    history_path: Option<PathBuf>,
    exchange_id: Option<u64>,
    raw_said: String,
    raw_answer: String,
    spoken_languages: Vec<String>,
) -> tokio::task::JoinHandle<CleanedExchange> {
    let gate_snapshot = history_path.and_then(|path| {
        let (keep, epoch, io_lock) = snapshot_history_gate(&path);
        keep.then_some((path, epoch, io_lock))
    });
    rt.spawn(async move {
        let Some((path, start_epoch, io_lock)) = gate_snapshot else {
            return clean_transcript_local(&raw_said, &raw_answer);
        };
        let allowed = || {
            let (keep, epoch, _) = snapshot_history_gate(&path);
            keep && epoch == start_epoch
        };
        if !allowed() {
            return clean_transcript_local(&raw_said, &raw_answer);
        }
        let cleaned = clean_exchange_with_system2(
            system2.as_deref(),
            &raw_said,
            &raw_answer,
            &spoken_languages,
            &allowed,
        )
        .await;
        let patch_cleaned = cleaned.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = patch_history_file_if_present(
                &path,
                &io_lock,
                start_epoch,
                exchange_id,
                &raw_said,
                &raw_answer,
                &patch_cleaned,
            );
        })
        .await;
        cleaned
    })
}

fn patch_history_file_if_present(
    path: &Path,
    io_lock: &Arc<Mutex<()>>,
    start_epoch: u64,
    exchange_id: Option<u64>,
    raw_said: &str,
    raw_answer: &str,
    cleaned: &CleanedExchange,
) -> io::Result<bool> {
    let _io_guard = io_lock.lock().unwrap_or_else(|e| e.into_inner());
    let (keep_now, cur_epoch, _) = snapshot_history_gate(path);
    if !keep_now || cur_epoch != start_epoch {
        return Ok(false);
    }
    enqueue_pending_cleanup(
        path,
        PendingCleanup {
            exchange_id,
            raw_said: raw_said.to_string(),
            raw_answer: raw_answer.to_string(),
            cleaned: cleaned.clone(),
        },
    );
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let mut list: Vec<Exchange> = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => return Ok(false),
    };
    if !apply_cleaned_entry(&mut list, exchange_id, raw_said, raw_answer, cleaned) {
        return Ok(false);
    }
    let bytes = serde_json::to_vec(&list).map_err(io::Error::other)?;
    quack_agent::backup::write_file_atomic_durable(path, &bytes, 0o600)?;
    Ok(true)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Exchange {
    /// Process-unique monotonic exchange ID used to address async cleanup patches unambiguously.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    /// Optional [`quack_agent::trace::TurnTrace::turn_id`] join key linking `conversations.json`
    /// with zero-PII voice telemetry records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<u64>,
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
    /// Optional concise summary produced by System-2 post-turn cleanup or local fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

impl Exchange {
    /// Backward-compatible builder attaching a [`quack_agent::trace::TurnTrace::turn_id`] join key.
    pub fn with_turn_id(mut self, turn_id: Option<u64>) -> Self {
        self.turn_id = turn_id;
        self
    }

    /// Update the [`quack_agent::trace::TurnTrace::turn_id`] join key in place.
    pub fn set_turn_id(&mut self, turn_id: Option<u64>) {
        self.turn_id = turn_id;
    }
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
    path: Option<PathBuf>,
    writer: Option<HistoryWriter>,
    epoch: u64,
    keep: bool,
    /// The next exchange starts a new session ("Da capo").
    fresh: bool,
    /// Monotonic counter for assigning non-shifting session IDs.
    next_session_id: u64,
    /// Last observed process-wide wake-activation epoch (for disk-backed `History::load`).
    last_wake_epoch: u64,
    /// When `true`, distinct wake-word activations observed via [`notify_wake_activation`]
    /// automatically mark the next pushed exchange as `new_session: true`.
    track_global_wake: bool,
}

/// Persist only the latest bounded snapshot. A slow disk never queues additional copies or
/// blocks a caption or touch. One writer orders saves, opt-outs and clears.
#[derive(Debug)]
struct HistoryWriter {
    pending: Arc<Mutex<Option<HistorySnapshot>>>,
    wake: Option<mpsc::SyncSender<()>>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Debug)]
struct HistorySnapshot {
    keep: bool,
    epoch: u64,
    list: Vec<Exchange>,
}

impl HistoryWriter {
    fn new(path: PathBuf, mut saved_keep: bool, io_lock: Arc<Mutex<()>>) -> Self {
        let pending = Arc::new(Mutex::new(None));
        let next = Arc::clone(&pending);
        let (wake, rx) = mpsc::sync_channel(1);
        let thread = std::thread::spawn(move || {
            let dir = path.parent().unwrap_or_else(|| Path::new("."));
            let settings = crate::settings::Settings::in_dir(dir);
            while rx.recv().is_ok() {
                let snapshot = next.lock().unwrap().take();
                let Some(HistorySnapshot { keep, epoch, list }) = snapshot else {
                    continue;
                };
                let _io_guard = io_lock.lock().unwrap_or_else(|e| e.into_inner());
                let (current_keep, current_epoch, _) = snapshot_history_gate(&path);
                if keep != current_keep || epoch != current_epoch {
                    continue;
                }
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
                        let mut list = list;
                        apply_pending_cleanups_to_list(&path, &mut list);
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

    fn submit(&self, keep: bool, epoch: u64, list: &[Exchange]) {
        *self.pending.lock().unwrap() = Some(HistorySnapshot {
            keep,
            epoch,
            list: list.to_vec(),
        });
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

fn reset_history_path(path: &Path, keep: Option<bool>, invalidate: bool) -> u64 {
    let io_lock = with_history_gate(path, |gate| Arc::clone(&gate.io_lock));
    let _io_guard = io_lock.lock().unwrap_or_else(|e| e.into_inner());
    let epoch = update_history_gate(path, keep, invalidate);
    if invalidate && let Err(err) = remove_file(path) {
        log::warn!("Could not delete conversation history ({:?})", err.kind());
    }
    epoch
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
        let io_lock = with_history_gate(path, |gate| Arc::clone(&gate.io_lock));
        let mut h = History {
            list: Vec::new(),
            path: Some(path.to_path_buf()),
            writer: Some(HistoryWriter::new(path.to_path_buf(), keep, Arc::clone(&io_lock))),
            epoch: 0,
            keep,
            fresh: false,
            next_session_id: 0,
            last_wake_epoch: WAKE_ACTIVATION_EPOCH.load(Ordering::Acquire),
            track_global_wake: true,
        };
        let mut needs_save = false;
        {
            let _io_guard = io_lock.lock().unwrap_or_else(|e| e.into_inner());
            h.epoch = update_history_gate(path, Some(keep), !keep);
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
                    if let Some(id) = h.list.iter().filter_map(|entry| entry.id).max() {
                        exchange_id_counter().fetch_max(id.saturating_add(1), Ordering::Relaxed);
                    }
                    h.reconcile_session_ids();
                    apply_pending_cleanups_to_list(path, &mut h.list);
                    // Migrate older file permissions and remove expired exchanges from disk too.
                    h.prune(now);
                    needs_save = true;
                }
            } else {
                if let Err(err) = remove_file(path) {
                    log::warn!("Could not delete disabled history ({:?})", err.kind());
                }
            }
        }
        if needs_save {
            h.save();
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
        if let Some(ref path) = self.path {
            let epoch = reset_history_path(path, Some(keep), !keep);
            if self.epoch != epoch {
                self.list.clear();
                self.epoch = epoch;
            }
        }
        self.save();
    }

    pub fn push(&mut self, at: i64, brain: &str, said: &str, answer: &str) {
        self.append_with_turn_id(at, brain, said, answer, None, None);
    }

    pub fn push_with_id(
        &mut self,
        at: i64,
        brain: &str,
        said: &str,
        answer: &str,
        exchange_id: Option<u64>,
    ) {
        self.append_with_turn_id(at, brain, said, answer, exchange_id, None);
    }

    /// Append a finalized exchange carrying an optional cleanup `exchange_id` and an optional
    /// [`quack_agent::trace::TurnTrace::turn_id`] join key.
    pub fn append_with_turn_id(
        &mut self,
        at: i64,
        brain: &str,
        said: &str,
        answer: &str,
        exchange_id: Option<u64>,
        turn_id: Option<u64>,
    ) {
        if !self.keep || (said.trim().is_empty() && answer.trim().is_empty()) {
            return;
        }
        self.reconcile_pending_cleanups();
        let wake_boundary = if self.track_global_wake {
            let cur = WAKE_ACTIVATION_EPOCH.load(Ordering::Acquire);
            if cur != self.last_wake_epoch {
                self.last_wake_epoch = cur;
                true
            } else {
                false
            }
        } else {
            false
        };
        let new_session =
            std::mem::take(&mut self.fresh) || (wake_boundary && !self.list.is_empty());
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
            id: exchange_id,
            turn_id,
            at,
            brain: brain.to_string(),
            said: said.trim().to_string(),
            answer: answer.trim().to_string(),
            new_session,
            session_id: Some(session_id),
            summary: None,
        });
        self.prune(at);
        self.save();
    }

    /// Attach or update `turn_id` on the exchange matching `exchange_id` (or the latest exchange
    /// when `exchange_id` is `None`) and persist the updated history snapshot.
    pub fn set_exchange_turn_id(&mut self, exchange_id: Option<u64>, turn_id: u64) -> bool {
        if !self.keep {
            return false;
        }
        let target = match exchange_id {
            Some(id) => self.list.iter_mut().rev().find(|e| e.id == Some(id)),
            None => self.list.last_mut(),
        };
        let Some(entry) = target else {
            return false;
        };
        entry.set_turn_id(Some(turn_id));
        self.save();
        true
    }

    /// "Da capo": what comes next is a new session.
    pub fn start_over(&mut self) {
        self.fresh = true;
    }

    /// Explicit wake-word session boundary: guarantees the next recorded exchange starts a
    /// fresh session (`new_session: true`) instead of coalescing with a previous wake within
    /// [`SESSION_GAP`].
    pub fn start_wake_session(&mut self) {
        self.fresh = true;
    }

    /// Apply a System-2 (or local fallback) cleaned transcript/summary to the matching latest
    /// exchange and persist the updated history snapshot.
    pub fn update_exchange_cleaned(
        &mut self,
        raw_said: &str,
        raw_answer: &str,
        cleaned: &CleanedExchange,
    ) -> bool {
        if !self.keep {
            return false;
        }
        let updated = apply_cleaned_entry(&mut self.list, None, raw_said, raw_answer, cleaned);
        if updated {
            self.save();
        }
        updated
    }

    /// Apply any completed async System-2 cleanup updates queued for this history's disk path.
    pub fn reconcile_pending_cleanups(&mut self) -> usize {
        let Some(ref path) = self.path else {
            return 0;
        };
        apply_pending_cleanups_to_list(path, &mut self.list)
    }

    pub fn clear(&mut self) {
        self.list.clear();
        if let Some(ref path) = self.path {
            self.epoch = reset_history_path(path, None, true);
        }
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
            writer.submit(self.keep, self.epoch, &self.list);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_7_days_or_500_exchanges() {
        assert_eq!(KEEP_EXCHANGES, 500);
        let mut h = History::in_memory();
        for i in 0..(KEEP_EXCHANGES as i64 + 10) {
            h.push(1000 + i, "HA", &format!("q{i}"), "a");
        }
        assert_eq!(h.exchanges().len(), KEEP_EXCHANGES);
        assert_eq!(h.exchanges()[0].said, "q10");
        h.push(1000 + KEEP_SECONDS + 1000, "HA", "late", "a");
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
            id: None,
            turn_id: None,
            at: 0,
            brain: "Quack".into(),
            said: "expired".into(),
            answer: "".into(),
            new_session: false,
            session_id: None,
            summary: None,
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

    #[test]
    fn distinct_wake_activations_start_fresh_sessions_even_within_10_minutes() {
        let mut h = History::in_memory();
        h.start_wake_session();
        h.push(1000, "Quack", "What time is it?", "It's 9:00.");
        // Multi-turn follow-up within the same wake stays in session 0.
        h.push(1010, "Quack", "Set a 5 minute timer", "Timer set for 5 minutes.");
        // Distinct wake activation 20 seconds later (well inside SESSION_GAP = 600 s) starts a fresh session.
        h.start_wake_session();
        h.push(1030, "Quack", "Play ducks on YouTube", "YouTube · Playing");
        // Another distinct wake 15 seconds later starts session 2.
        h.start_wake_session();
        h.push(1045, "Quack", "Turn off kitchen light", "Kitchen Light · Off");

        let summaries = h.session_summaries();
        assert_eq!(summaries.len(), 3);
        assert_eq!(summaries[0].exchange_count, 2);
        assert_eq!(summaries[1].exchange_count, 1);
        assert_eq!(summaries[2].exchange_count, 1);
        assert!(h.exchanges()[2].new_session);
        assert!(h.exchanges()[3].new_session);
    }

    #[test]
    fn disk_backed_history_splits_sessions_on_global_wake_notification() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conversations.json");
        let mut h = History::load(&path, true, 100);
        h.push(100, "Quack", "First wake turn 1", "Reply 1");
        h.push(105, "Quack", "First wake follow-up", "Reply 2");
        notify_wake_activation();
        h.push(120, "Quack", "Second wake turn 1", "Reply 3");

        let summaries = h.session_summaries();
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].exchange_count, 2);
        assert_eq!(summaries[1].exchange_count, 1);
        assert!(h.exchanges()[2].new_session);
    }

    #[test]
    fn local_transcript_cleanup_strips_stt_tts_noise_and_preserves_multilingual_text() {
        let cleaned = clean_transcript_local(
            "Hey Quack, <noise> the the weather in Tel Aviv [inaudible] ?",
            "**Sunny** and `24` degrees .",
        );
        assert_eq!(cleaned.said, "the weather in Tel Aviv?");
        assert_eq!(cleaned.answer, "Sunny and 24 degrees.");
        assert_eq!(
            cleaned.summary.as_deref(),
            Some("the weather in Tel Aviv?")
        );

        let he = clean_transcript_local("  מה השעה <silence>  ", "השעה שלוש.");
        assert_eq!(he.said, "מה השעה");
        assert_eq!(he.answer, "השעה שלוש.");
    }

    #[test]
    fn system2_async_cleanup_updates_saved_history_and_falls_back_when_offline() {
        use quack_agent::system2::{System2Error, System2Provider, System2Response};

        struct MockCleanProvider {
            fail: bool,
        }

        #[async_trait::async_trait]
        impl System2Provider for MockCleanProvider {
            fn id(&self) -> &str {
                "mock-clean"
            }

            fn roles(&self) -> &[System2Role] {
                &[System2Role::FastTemplate]
            }

            async fn generate(
                &self,
                _req: &System2Request,
            ) -> Result<System2Response, System2Error> {
                if self.fail {
                    return Err(System2Error::ProviderFailed {
                        provider_id: "mock-clean".into(),
                        message: "offline".into(),
                    });
                }
                Ok(System2Response {
                    provider_id: "mock-clean".into(),
                    model: "mock-clean".into(),
                    text: String::new(),
                    json: Some(serde_json::json!({
                        "said": "Play Portuguese Water Dog sound",
                        "answer": "Playing Portuguese Water Dog.",
                        "summary": "Portuguese Water Dog sound"
                    })),
                    latency_ms: 5,
                })
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();

        // 1. Offline / error fallback returns deterministic local cleanup cleanly.
        let offline_router = Arc::new(System2Router::with_providers(
            vec![Arc::new(MockCleanProvider { fail: true })],
            1,
            5,
        ));
        let fallback = rt.block_on(clean_exchange_with_system2(
            Some(offline_router.as_ref()),
            "Hey Quack, <noise> play play ducks",
            "**YouTube** · Playing",
            &["en".into()],
            &|| true,
        ));
        assert_eq!(fallback.said, "play ducks");
        assert_eq!(fallback.answer, "YouTube · Playing");

        // 2. Live System-2 cleanup updates persisted conversations.json asynchronously.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conversations.json");
        let mut h = History::load(&path, true, 100);
        h.push(
            100,
            "Quack",
            "play portugese water dog <noise>",
            "Playing Portuguese Water Dog.",
        );
        drop(h); // Flush initial write to disk.

        let live_router = Arc::new(System2Router::with_providers(
            vec![Arc::new(MockCleanProvider { fail: false })],
            1,
            5,
        ));
        let cleaned = rt.block_on(async {
            spawn_system2_cleanup(
                &tokio::runtime::Handle::current(),
                Some(live_router),
                Some(path.clone()),
                None,
                "play portugese water dog <noise>".into(),
                "Playing Portuguese Water Dog.".into(),
                vec!["en".into(), "he".into()],
            )
            .await
            .unwrap()
        });
        assert_eq!(cleaned.said, "Play Portuguese Water Dog sound");
        assert_eq!(
            cleaned.summary.as_deref(),
            Some("Portuguese Water Dog sound")
        );

        let reloaded = History::load(&path, true, 120);
        assert_eq!(reloaded.exchanges().len(), 1);
        assert_eq!(reloaded.exchanges()[0].said, "Play Portuguese Water Dog sound");
        assert_eq!(
            reloaded.exchanges()[0].summary.as_deref(),
            Some("Portuguese Water Dog sound")
        );

        // 3. Revoked history (`set_keep(false)`) is never recreated by an async cleanup task.
        let mut revoked = reloaded;
        revoked.set_keep(false);
        drop(revoked);
        assert!(!path.exists());
        let _ = rt.block_on(async {
            spawn_system2_cleanup(
                &tokio::runtime::Handle::current(),
                None,
                Some(path.clone()),
                None,
                "should not recreate".into(),
                "no".into(),
                vec!["en".into()],
            )
            .await
            .unwrap()
        });
        assert!(!path.exists(), "async cleanup must never recreate revoked history");
    }

    #[test]
    fn system2_cleanup_sends_zero_requests_when_keep_conversations_is_off() {
        use quack_agent::system2::{System2Error, System2Provider, System2Response};
        use std::sync::atomic::AtomicUsize;

        struct CountingProvider {
            calls: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl System2Provider for CountingProvider {
            fn id(&self) -> &str {
                "counting-clean"
            }

            fn roles(&self) -> &[System2Role] {
                &[System2Role::FastTemplate]
            }

            async fn generate(
                &self,
                _req: &System2Request,
            ) -> Result<System2Response, System2Error> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(System2Response {
                    provider_id: "counting-clean".into(),
                    model: "counting-clean".into(),
                    text: String::new(),
                    json: Some(serde_json::json!({
                        "said": "cleaned",
                        "answer": "cleaned",
                        "summary": "cleaned"
                    })),
                    latency_ms: 1,
                })
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let router = Arc::new(System2Router::with_providers(
            vec![Arc::new(CountingProvider {
                calls: Arc::clone(&calls),
            })],
            1,
            5,
        ));

        // 1. Default settings (`keep_conversations == false`) with no active History registered.
        let dir_default = tempfile::tempdir().unwrap();
        let path_default = dir_default.path().join("conversations.json");
        assert!(!is_history_keep_enabled(&path_default));
        let id1 = next_exchange_id();
        let _ = rt.block_on(async {
            spawn_system2_cleanup(
                &tokio::runtime::Handle::current(),
                Some(Arc::clone(&router)),
                Some(path_default.clone()),
                Some(id1),
                "private kitchen transcript".into(),
                "private reply".into(),
                vec!["en".into()],
            )
            .await
            .unwrap()
        });
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "System 2 must receive 0 cleanup requests when keep_conversations is off"
        );
        assert!(!path_default.exists());

        // 2. Active History toggled off via `set_keep(false)` also blocks System 2 egress.
        let dir_revoked = tempfile::tempdir().unwrap();
        let path_revoked = dir_revoked.path().join("conversations.json");
        let mut h = History::load(&path_revoked, true, 100);
        assert!(is_history_keep_enabled(&path_revoked));
        h.set_keep(false);
        assert!(!is_history_keep_enabled(&path_revoked));
        let id2 = next_exchange_id();
        let _ = rt.block_on(async {
            spawn_system2_cleanup(
                &tokio::runtime::Handle::current(),
                Some(Arc::clone(&router)),
                Some(path_revoked.clone()),
                Some(id2),
                "after opt-out transcript".into(),
                "after opt-out reply".into(),
                vec!["en".into()],
            )
            .await
            .unwrap()
        });
        drop(h);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "System 2 must receive 0 cleanup requests after set_keep(false)"
        );
        assert!(!path_revoked.exists());
    }

    #[test]
    fn system2_cleanup_serialized_against_revocation_and_concurrent_appends() {
        use quack_agent::system2::{System2Error, System2Provider, System2Response};
        use std::sync::atomic::AtomicUsize;
        use tokio::sync::Notify;

        struct GatedCleanProvider {
            calls: Arc<AtomicUsize>,
            started: Arc<Notify>,
            release: Arc<Notify>,
            cleaned_said: String,
            cleaned_answer: String,
            cleaned_summary: String,
        }

        #[async_trait::async_trait]
        impl System2Provider for GatedCleanProvider {
            fn id(&self) -> &str {
                "gated-clean"
            }

            fn roles(&self) -> &[System2Role] {
                &[System2Role::FastTemplate]
            }

            async fn generate(
                &self,
                _req: &System2Request,
            ) -> Result<System2Response, System2Error> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.started.notify_one();
                self.release.notified().await;
                Ok(System2Response {
                    provider_id: "gated-clean".into(),
                    model: "gated-clean".into(),
                    text: String::new(),
                    json: Some(serde_json::json!({
                        "said": self.cleaned_said,
                        "answer": self.cleaned_answer,
                        "summary": self.cleaned_summary,
                    })),
                    latency_ms: 2,
                })
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();

        // (a) Cleanup racing against `set_keep(false)` revocation (even followed by re-enable)
        // must never resurrect deleted history.
        let dir_revoke = tempfile::tempdir().unwrap();
        let path_revoke = dir_revoke.path().join("conversations.json");
        let mut h_revoke = History::load(&path_revoke, true, 100);
        let id_revoke = next_exchange_id();
        h_revoke.push_with_id(100, "Quack", "raw revoke q", "raw revoke a", Some(id_revoke));

        let started_a = Arc::new(Notify::new());
        let release_a = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let router_a = Arc::new(System2Router::with_providers(
            vec![Arc::new(GatedCleanProvider {
                calls: Arc::clone(&calls),
                started: Arc::clone(&started_a),
                release: Arc::clone(&release_a),
                cleaned_said: "resurrected q".into(),
                cleaned_answer: "resurrected a".into(),
                cleaned_summary: "resurrected".into(),
            })],
            1,
            5,
        ));

        rt.block_on(async {
            let job = spawn_system2_cleanup(
                &tokio::runtime::Handle::current(),
                Some(Arc::clone(&router_a)),
                Some(path_revoke.clone()),
                Some(id_revoke),
                "raw revoke q".into(),
                "raw revoke a".into(),
                vec!["en".into()],
            );
            tokio::time::timeout(Duration::from_secs(2), started_a.notified())
                .await
                .expect("initial cleanup never reached System 2");
            let queued = spawn_system2_cleanup(
                &tokio::runtime::Handle::current(),
                Some(router_a),
                Some(path_revoke.clone()),
                Some(next_exchange_id()),
                "queued question".into(),
                "queued answer".into(),
                vec!["en".into()],
            );
            tokio::task::yield_now().await;
            // Revoke consent while System 2 is mid-flight, then flush HistoryWriter by dropping.
            h_revoke.set_keep(false);
            assert!(!path_revoke.exists());
            h_revoke.set_keep(true);
            drop(h_revoke);
            release_a.notify_one();
            let _ = job.await.unwrap();
            assert_eq!(queued.await.unwrap().said, "queued question");
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            !path_revoke.exists(),
            "in-flight System 2 cleanup must never resurrect history deleted by set_keep(false)"
        );

        // (b) Cleanup for exchange #1 racing against a newer exchange #2 append must update #1
        // and preserve #2 without losing either write.
        let dir_append = tempfile::tempdir().unwrap();
        let path_append = dir_append.path().join("conversations.json");
        let mut h_append = History::load(&path_append, true, 200);
        let id1 = next_exchange_id();
        let id2 = next_exchange_id();
        h_append.push_with_id(200, "Quack", "first raw <noise>", "first answer", Some(id1));

        let started_b = Arc::new(Notify::new());
        let release_b = Arc::new(Notify::new());
        let router_b = Arc::new(System2Router::with_providers(
            vec![Arc::new(GatedCleanProvider {
                calls: Arc::new(AtomicUsize::new(0)),
                started: Arc::clone(&started_b),
                release: Arc::clone(&release_b),
                cleaned_said: "First cleaned".into(),
                cleaned_answer: "First cleaned answer".into(),
                cleaned_summary: "First summary".into(),
            })],
            1,
            5,
        ));

        rt.block_on(async {
            let job = spawn_system2_cleanup(
                &tokio::runtime::Handle::current(),
                Some(router_b),
                Some(path_append.clone()),
                Some(id1),
                "first raw <noise>".into(),
                "first answer".into(),
                vec!["en".into()],
            );
            tokio::time::timeout(Duration::from_secs(2), started_b.notified())
                .await
                .expect("append cleanup never reached System 2");
            // Append a newer exchange while cleanup #1 is in flight.
            h_append.push_with_id(205, "Quack", "second question", "second answer", Some(id2));
            release_b.notify_one();
            let _ = job.await.unwrap();
        });
        drop(h_append); // Flush HistoryWriter.

        let reloaded = History::load(&path_append, true, 210);
        assert_eq!(reloaded.exchanges().len(), 2);
        assert_eq!(reloaded.exchanges()[0].id, Some(id1));
        assert_eq!(reloaded.exchanges()[0].said, "First cleaned");
        assert_eq!(reloaded.exchanges()[0].answer, "First cleaned answer");
        assert_eq!(
            reloaded.exchanges()[0].summary.as_deref(),
            Some("First summary")
        );
        assert_eq!(reloaded.exchanges()[1].id, Some(id2));
        assert_eq!(reloaded.exchanges()[1].said, "second question");
        assert_eq!(reloaded.exchanges()[1].answer, "second answer");
        assert_eq!(reloaded.exchanges()[1].summary, None);
    }

    #[test]
    fn system2_cleanup_targets_unique_exchange_id_for_duplicate_text() {
        use quack_agent::system2::{System2Error, System2Provider, System2Response};

        struct TargetFirstProvider;

        #[async_trait::async_trait]
        impl System2Provider for TargetFirstProvider {
            fn id(&self) -> &str {
                "target-first"
            }

            fn roles(&self) -> &[System2Role] {
                &[System2Role::FastTemplate]
            }

            async fn generate(
                &self,
                _req: &System2Request,
            ) -> Result<System2Response, System2Error> {
                Ok(System2Response {
                    provider_id: "target-first".into(),
                    model: "target-first".into(),
                    text: String::new(),
                    json: Some(serde_json::json!({
                        "said": "What time is it? (first)",
                        "answer": "It is noon. (first)",
                        "summary": "First time check"
                    })),
                    latency_ms: 1,
                })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conversations.json");
        let mut h = History::load(&path, true, 300);
        let id1 = next_exchange_id();
        let id2 = next_exchange_id();
        assert_ne!(id1, id2);
        h.push_with_id(300, "Quack", "What time is it?", "It is noon.", Some(id1));
        h.push_with_id(310, "Quack", "What time is it?", "It is noon.", Some(id2));
        drop(h);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let router = Arc::new(System2Router::with_providers(
            vec![Arc::new(TargetFirstProvider)],
            1,
            5,
        ));
        rt.block_on(async {
            let _ = spawn_system2_cleanup(
                &tokio::runtime::Handle::current(),
                Some(router),
                Some(path.clone()),
                Some(id1),
                "What time is it?".into(),
                "It is noon.".into(),
                vec!["en".into()],
            )
            .await
            .unwrap();
        });

        let reloaded = History::load(&path, true, 320);
        assert_eq!(reloaded.exchanges().len(), 2);
        assert_eq!(reloaded.exchanges()[0].id, Some(id1));
        assert_eq!(reloaded.exchanges()[0].said, "What time is it? (first)");
        assert_eq!(reloaded.exchanges()[0].answer, "It is noon. (first)");
        assert_eq!(
            reloaded.exchanges()[0].summary.as_deref(),
            Some("First time check")
        );
        // Second identical exchange must remain untouched!
        assert_eq!(reloaded.exchanges()[1].id, Some(id2));
        assert_eq!(reloaded.exchanges()[1].said, "What time is it?");
        assert_eq!(reloaded.exchanges()[1].answer, "It is noon.");
        assert_eq!(reloaded.exchanges()[1].summary, None);
    }

    #[test]
    fn turn_id_correlation_persists_reloads_and_deserializes_legacy_entries() {
        // 1. Legacy conversations.json entry lacking `turn_id` deserializes cleanly.
        let legacy = serde_json::json!([{
            "at": 500,
            "brain": "Quack",
            "said": "What time is it?",
            "answer": "It is 5:00."
        }]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conversations.json");
        std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();

        let mut h = History::load(&path, true, 510);
        assert_eq!(h.exchanges().len(), 1);
        assert_eq!(h.exchanges()[0].turn_id, None);
        let serialized_none = serde_json::to_value(&h.exchanges()[0]).unwrap();
        assert!(serialized_none.get("turn_id").is_none());

        // 2. `append_with_turn_id` and `set_exchange_turn_id` persist `turn_id` cleanly.
        let ex_id = next_exchange_id();
        h.append_with_turn_id(
            520,
            "Quack",
            "Play a duck sound",
            "Here is a duck.",
            Some(ex_id),
            Some(42),
        );
        let ex_id2 = next_exchange_id();
        h.push_with_id(530, "Quack", "Stop", "Stopped.", Some(ex_id2));
        assert!(h.set_exchange_turn_id(Some(ex_id2), 43));

        // 3. Builder/setter on Exchange work as expected.
        let built = h.exchanges()[0].clone().with_turn_id(Some(41));
        assert_eq!(built.turn_id, Some(41));

        drop(h);

        let reloaded = History::load(&path, true, 540);
        assert_eq!(reloaded.exchanges().len(), 3);
        assert_eq!(reloaded.exchanges()[0].turn_id, None);
        assert_eq!(reloaded.exchanges()[1].turn_id, Some(42));
        assert_eq!(reloaded.exchanges()[2].turn_id, Some(43));
    }

    #[test]
    fn system2_summary_script_guard_rejects_english_translation_for_hebrew_and_cyrillic() {
        use quack_agent::system2::{System2Error, System2Provider, System2Response};

        struct FixedSummaryProvider {
            summary: String,
        }

        #[async_trait::async_trait]
        impl System2Provider for FixedSummaryProvider {
            fn id(&self) -> &str {
                "fixed-summary"
            }

            fn roles(&self) -> &[System2Role] {
                &[System2Role::FastTemplate]
            }

            async fn generate(
                &self,
                req: &System2Request,
            ) -> Result<System2Response, System2Error> {
                let sys = req.system_prompt.as_deref().unwrap_or("");
                assert!(
                    sys.contains("NEVER translate `summary` into English"),
                    "system prompt must forbid translating summary to English: {sys}"
                );
                Ok(System2Response {
                    provider_id: "fixed-summary".into(),
                    model: "fixed-summary".into(),
                    text: String::new(),
                    json: Some(serde_json::json!({
                        "said": "",
                        "answer": "",
                        "summary": self.summary,
                    })),
                    latency_ms: 1,
                })
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let langs = vec!["en".into(), "he".into(), "ru".into()];

        // 1. Hebrew exchange + Latin-only English summary -> rejected, falls back to Hebrew local.summary.
        let he_bad_router = System2Router::with_providers(
            vec![Arc::new(FixedSummaryProvider {
                summary: "Asked for the current time".into(),
            })],
            1,
            5,
        );
        let he_rejected = rt.block_on(clean_exchange_with_system2(
            Some(&he_bad_router),
            "מה השעה עכשיו?",
            "השעה עשר וחצי.",
            &langs,
            &|| true,
        ));
        assert_eq!(
            he_rejected.summary.as_deref(),
            Some("מה השעה עכשיו?"),
            "Hebrew exchange must fall back to local Hebrew summary when System-2 returns Latin-only summary"
        );

        // 2. Cyrillic exchange + Latin-only English summary -> rejected, falls back to Cyrillic local.summary.
        let ru_bad_router = System2Router::with_providers(
            vec![Arc::new(FixedSummaryProvider {
                summary: "Asked for a duck sound".into(),
            })],
            1,
            5,
        );
        let ru_rejected = rt.block_on(clean_exchange_with_system2(
            Some(&ru_bad_router),
            "Включи звук утки",
            "Вот утка!",
            &langs,
            &|| true,
        ));
        assert_eq!(
            ru_rejected.summary.as_deref(),
            Some("Включи звук утки"),
            "Cyrillic exchange must fall back to local Cyrillic summary when System-2 returns Latin-only summary"
        );

        // 3. Hebrew exchange + valid Hebrew summary -> accepted.
        let he_ok_router = System2Router::with_providers(
            vec![Arc::new(FixedSummaryProvider {
                summary: "שאלה על השעה".into(),
            })],
            1,
            5,
        );
        let he_accepted = rt.block_on(clean_exchange_with_system2(
            Some(&he_ok_router),
            "מה השעה עכשיו?",
            "השעה עשר וחצי.",
            &langs,
            &|| true,
        ));
        assert_eq!(he_accepted.summary.as_deref(), Some("שאלה על השעה"));

        // 4. English exchange + valid English summary -> accepted.
        let en_ok_router = System2Router::with_providers(
            vec![Arc::new(FixedSummaryProvider {
                summary: "Checked the current time".into(),
            })],
            1,
            5,
        );
        let en_accepted = rt.block_on(clean_exchange_with_system2(
            Some(&en_ok_router),
            "What time is it right now?",
            "It is 10:30.",
            &langs,
            &|| true,
        ));
        assert_eq!(
            en_accepted.summary.as_deref(),
            Some("Checked the current time")
        );
    }
}
