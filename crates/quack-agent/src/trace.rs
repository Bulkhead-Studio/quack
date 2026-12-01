// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Monotonic per-turn tracing, `0600` bounded local JSONL ring persistence, and appliance diagnostics.
//!
//! Records timing milestones (`wake_ms`, `ws_ready_ms`, `end_of_speech_ms`,
//! `tool_call_ms`, `tool_done_ms`, `first_frame_ms`, `first_audio_ms`, `barge_in_ms`),
//! registered tool names, sanitized structural outcomes, and audio/transport counters.
//! Per `DECISIONS.md`, raw household speech transcripts and private tool payloads stay
//! outside diagnostics by default.

use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Default persisted local JSONL voice trace ring filename inside `<state_dir>`.
pub const VOICE_TRACES_FILE: &str = "voice-traces.jsonl";

/// Maximum bounded entries persisted in `voice-traces.jsonl`.
pub const DEFAULT_PERSISTED_TRACE_CAPACITY: usize = 200;

/// Opt-in debug environment variable for including scrubbed non-private turn summaries.
pub const TRACE_TRANSCRIPTS_ENV: &str = "QUACK_TRACE_TRANSCRIPTS";

/// Returns `true` only when the explicit opt-in debug transcript trace env flag is set.
pub fn trace_transcripts_opt_in() -> bool {
    std::env::var(TRACE_TRANSCRIPTS_ENV)
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// Summary of one tool call inside a turn trace (sanitized registered name + non-PII summary).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolTraceEntry {
    pub tool: String,
    pub principal: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    pub started_ms: u64,
    pub duration_ms: u64,
    pub ok: bool,
}

/// Structured monotonic per-turn trace record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnTrace {
    pub turn_id: u64,
    pub presentation_id: u64,
    pub started_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
    pub language_hint: Option<String>,
    #[serde(default)]
    pub resumed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_fallback_reason: Option<String>,
    pub wake_ms: Option<u64>,
    pub ws_ready_ms: Option<u64>,
    pub end_of_speech_ms: Option<u64>,
    pub tool_call_ms: Option<u64>,
    pub tool_done_ms: Option<u64>,
    pub first_frame_ms: Option<u64>,
    pub first_audio_ms: Option<u64>,
    pub barge_in_ms: Option<u64>,
    pub total_ms: Option<u64>,
    #[serde(default)]
    pub audio_chunks_pre_tool: u32,
    #[serde(default)]
    pub audio_chunks_post_tool: u32,
    #[serde(default)]
    pub duplicate_leadin_suppressed: bool,
    #[serde(default)]
    pub dropped_pcm_frames: u64,
    #[serde(default)]
    pub voice_sound_overlap_ms: u32,
    #[serde(default)]
    pub mic_open_during_sound_ms: u32,
    #[serde(default)]
    pub premature_turn_complete_count: u16,
    #[serde(default)]
    pub barge_in_count: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ws_close_code: Option<u16>,
    #[serde(default)]
    pub go_away: bool,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    pub tools: Vec<ToolTraceEntry>,
    /// Populated ONLY when `QUACK_TRACE_TRANSCRIPTS=1` (explicit debug opt-in) on non-private turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scrubbed_summary: Option<String>,
}

impl TurnTrace {
    /// Export a structural `GoldenCase` regression stub for agentic / CLI evaluation harnesses.
    pub fn to_golden_eval_stub(&self) -> Value {
        let expected_tools: Vec<&str> = self
            .tools
            .iter()
            .filter(|t| t.tool != "unknown")
            .map(|t| t.tool.as_str())
            .collect();
        json!({
            "id": format!("trace-turn-{}-{}", self.turn_id, self.started_at.timestamp()),
            "source_turn_id": self.turn_id,
            "started_at": self.started_at,
            "language": self.language_hint.as_deref().unwrap_or("en"),
            "status": self.status,
            "resumed": self.resumed,
            "duplicate_leadin_suppressed": self.duplicate_leadin_suppressed,
            "audio_chunks_pre_tool": self.audio_chunks_pre_tool,
            "audio_chunks_post_tool": self.audio_chunks_post_tool,
            "voice_sound_overlap_ms": self.voice_sound_overlap_ms,
            "mic_open_during_sound_ms": self.mic_open_during_sound_ms,
            "premature_turn_complete_count": self.premature_turn_complete_count,
            "barge_in_count": self.barge_in_count,
            "expected_tools": expected_tools,
            "observed_tools": self.tools,
            "error_kind": self.error_kind,
            "notes": "Generated by `quackctl traces --export-eval`; fill utterance prompt to convert into a deterministic GoldenCase."
        })
    }
}

/// Snapshot of runtime counters exposed via `device.diagnostics`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticsCounters {
    pub reconnect_count: u64,
    pub aec_active: bool,
    pub underrun_count: u64,
    pub dropped_stale_audio_chunks: u64,
    pub total_turns: u64,
    pub total_tool_calls: u64,
    pub policy_denials: u64,
}

/// Complete payload returned by `device.diagnostics` and `quackctl trace`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticsSnapshot {
    pub counters: DiagnosticsCounters,
    pub recent_turns: Vec<TurnTrace>,
}

/// Active builder for recording milestones relative to a monotonic turn origin.
pub struct ActiveTurnTimer {
    origin: Instant,
    pub trace: TurnTrace,
}

impl ActiveTurnTimer {
    pub fn start(turn_id: u64, presentation_id: u64) -> Self {
        Self {
            origin: Instant::now(),
            trace: TurnTrace {
                turn_id,
                presentation_id,
                started_at: Utc::now(),
                trigger: None,
                language_hint: None,
                resumed: false,
                resume_fallback_reason: None,
                wake_ms: Some(0),
                ws_ready_ms: None,
                end_of_speech_ms: None,
                tool_call_ms: None,
                tool_done_ms: None,
                first_frame_ms: None,
                first_audio_ms: None,
                barge_in_ms: None,
                total_ms: None,
                audio_chunks_pre_tool: 0,
                audio_chunks_post_tool: 0,
                duplicate_leadin_suppressed: false,
                dropped_pcm_frames: 0,
                voice_sound_overlap_ms: 0,
                mic_open_during_sound_ms: 0,
                premature_turn_complete_count: 0,
                barge_in_count: 0,
                ws_close_code: None,
                go_away: false,
                status: "running".to_string(),
                error_kind: None,
                tools: Vec::new(),
                scrubbed_summary: None,
            },
        }
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.origin.elapsed().as_millis() as u64
    }

    pub fn mark_ws_ready(&mut self) {
        if self.trace.ws_ready_ms.is_none() {
            self.trace.ws_ready_ms = Some(self.elapsed_ms());
        }
    }

    pub fn mark_end_of_speech(&mut self) {
        self.trace.end_of_speech_ms = Some(self.elapsed_ms());
    }

    pub fn mark_tool_call(&mut self) {
        if self.trace.tool_call_ms.is_none() {
            self.trace.tool_call_ms = Some(self.elapsed_ms());
        }
    }

    pub fn mark_tool_done(&mut self) {
        self.trace.tool_done_ms = Some(self.elapsed_ms());
    }

    pub fn mark_first_frame(&mut self) {
        if self.trace.first_frame_ms.is_none() {
            self.trace.first_frame_ms = Some(self.elapsed_ms());
        }
    }

    pub fn mark_first_audio(&mut self) {
        if self.trace.first_audio_ms.is_none() {
            self.trace.first_audio_ms = Some(self.elapsed_ms());
        }
    }

    pub fn mark_barge_in(&mut self) {
        self.trace.barge_in_ms = Some(self.elapsed_ms());
        self.trace.status = "interrupted".to_string();
    }

    pub fn finish(mut self, status: impl Into<String>) -> TurnTrace {
        self.trace.total_ms = Some(self.elapsed_ms());
        if self.trace.status == "running" {
            self.trace.status = status.into();
        }
        self.trace
    }
}

struct TracePersist {
    ring: Mutex<VecDeque<TurnTrace>>,
    persist_lock: Mutex<()>,
    jsonl_path: Option<PathBuf>,
}

impl TracePersist {
    fn flush_latest(&self) {
        let Some(path) = self.jsonl_path.as_deref() else {
            return;
        };
        let _io_guard = self.persist_lock.lock().unwrap();
        let entries: Vec<TurnTrace> = {
            let ring = self.ring.lock().unwrap();
            ring.iter().cloned().collect()
        };
        if let Err(err) = write_jsonl_atomic_0600(path, &entries) {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to persist bounded voice traces JSONL"
            );
        }
    }
}

/// Bounded ring buffer storing recent per-turn traces (optionally persisted atomically to a `0600` JSONL file) and counters.
pub struct TraceStore {
    capacity: usize,
    persist: std::sync::Arc<TracePersist>,
    reconnect_count: AtomicU64,
    aec_active: AtomicBool,
    underrun_count: AtomicU64,
    dropped_stale_audio_chunks: AtomicU64,
    total_turns: AtomicU64,
    total_tool_calls: AtomicU64,
    policy_denials: AtomicU64,
}

impl TraceStore {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            persist: std::sync::Arc::new(TracePersist {
                ring: Mutex::new(VecDeque::with_capacity(capacity.max(1))),
                persist_lock: Mutex::new(()),
                jsonl_path: None,
            }),
            reconnect_count: AtomicU64::new(0),
            aec_active: AtomicBool::new(true),
            underrun_count: AtomicU64::new(0),
            dropped_stale_audio_chunks: AtomicU64::new(0),
            total_turns: AtomicU64::new(0),
            total_tool_calls: AtomicU64::new(0),
            policy_denials: AtomicU64::new(0),
        }
    }

    /// Open a persistent bounded JSONL trace ring (default `200` entries, `0600` permissions).
    /// Existing valid lines on disk are loaded into the in-memory ring; corrupt lines are skipped.
    pub fn open_jsonl(path: impl Into<PathBuf>, capacity: usize) -> Self {
        let path = path.into();
        let cap = capacity.max(1);
        let mut ring = VecDeque::with_capacity(cap);
        if let Ok(loaded) = Self::load_jsonl(&path, cap) {
            for item in loaded {
                if ring.len() >= cap {
                    ring.pop_front();
                }
                ring.push_back(item);
            }
        }
        let loaded_turns = ring.len() as u64;
        Self {
            capacity: cap,
            persist: std::sync::Arc::new(TracePersist {
                ring: Mutex::new(ring),
                persist_lock: Mutex::new(()),
                jsonl_path: Some(path),
            }),
            reconnect_count: AtomicU64::new(0),
            aec_active: AtomicBool::new(true),
            underrun_count: AtomicU64::new(0),
            dropped_stale_audio_chunks: AtomicU64::new(0),
            total_turns: AtomicU64::new(loaded_turns),
            total_tool_calls: AtomicU64::new(0),
            policy_denials: AtomicU64::new(0),
        }
    }

    /// Read the most recent `limit` traces from a `voice-traces.jsonl` file in chronological order (oldest -> newest).
    pub fn load_jsonl(path: &Path, limit: usize) -> Result<Vec<TurnTrace>, String> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        let mut entries: Vec<TurnTrace> = raw
            .lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| serde_json::from_str::<TurnTrace>(line).ok())
            .collect();
        if limit > 0 && entries.len() > limit {
            let drain_count = entries.len() - limit;
            entries.drain(0..drain_count);
        }
        Ok(entries)
    }

    pub fn jsonl_path(&self) -> Option<&Path> {
        self.persist.jsonl_path.as_deref()
    }

    /// Synchronously flush the latest bounded trace ring to disk (if configured).
    pub fn flush_sync(&self) {
        self.persist.flush_latest();
    }

    pub fn push(&self, trace: TurnTrace) {
        self.total_turns.fetch_add(1, Ordering::Relaxed);
        {
            let mut ring = self.persist.ring.lock().unwrap();
            if ring.len() >= self.capacity {
                ring.pop_front();
            }
            ring.push_back(trace);
        }
        if self.persist.jsonl_path.is_some() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let persist = std::sync::Arc::clone(&self.persist);
                handle.spawn_blocking(move || persist.flush_latest());
            } else {
                self.persist.flush_latest();
            }
        }
    }

    pub fn record_tool_call(&self) {
        self.total_tool_calls.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_policy_denial(&self) {
        self.policy_denials.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_reconnect(&self) {
        self.reconnect_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_underrun(&self) {
        self.underrun_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_dropped_stale_audio(&self, chunks: u64) {
        self.dropped_stale_audio_chunks
            .fetch_add(chunks, Ordering::Relaxed);
    }

    pub fn set_aec_active(&self, active: bool) {
        self.aec_active.store(active, Ordering::Relaxed);
    }

    pub fn recent(&self, limit: usize) -> Vec<TurnTrace> {
        let ring = self.persist.ring.lock().unwrap();
        let take = limit.min(ring.len());
        ring.iter().rev().take(take).cloned().collect()
    }

    pub fn counters(&self) -> DiagnosticsCounters {
        DiagnosticsCounters {
            reconnect_count: self.reconnect_count.load(Ordering::Relaxed),
            aec_active: self.aec_active.load(Ordering::Relaxed),
            underrun_count: self.underrun_count.load(Ordering::Relaxed),
            dropped_stale_audio_chunks: self.dropped_stale_audio_chunks.load(Ordering::Relaxed),
            total_turns: self.total_turns.load(Ordering::Relaxed),
            total_tool_calls: self.total_tool_calls.load(Ordering::Relaxed),
            policy_denials: self.policy_denials.load(Ordering::Relaxed),
        }
    }

    pub fn snapshot(&self, limit: usize) -> DiagnosticsSnapshot {
        DiagnosticsSnapshot {
            counters: self.counters(),
            recent_turns: self.recent(limit),
        }
    }
}

fn write_jsonl_atomic_0600(path: &Path, entries: &[TurnTrace]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_name = format!(
        ".{}.tmp-{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(VOICE_TRACES_FILE),
        uuid::Uuid::new_v4()
    );
    let tmp_path = path.with_file_name(tmp_name);
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp_path)?;
    for entry in entries {
        if let Ok(line) = serde_json::to_string(entry) {
            file.write_all(line.as_bytes())?;
            file.write_all(b"\n")?;
        }
    }
    file.sync_all()?;
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp_path, path)?;
    Ok(())
}

impl Default for TraceStore {
    fn default() -> Self {
        Self::new(DEFAULT_PERSISTED_TRACE_CAPACITY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn ring_buffer_evicts_oldest_and_keeps_counters() {
        let store = TraceStore::new(2);
        for id in 1..=3 {
            let mut t = ActiveTurnTimer::start(id, id);
            t.mark_ws_ready();
            t.mark_tool_call();
            t.mark_tool_done();
            t.mark_first_frame();
            t.mark_first_audio();
            store.push(t.finish("ok"));
        }
        store.record_reconnect();
        store.record_dropped_stale_audio(4);
        let snap = store.snapshot(10);
        assert_eq!(snap.recent_turns.len(), 2);
        assert_eq!(snap.recent_turns[0].turn_id, 3);
        assert_eq!(snap.recent_turns[1].turn_id, 2);
        assert_eq!(snap.counters.total_turns, 3);
        assert_eq!(snap.counters.reconnect_count, 1);
        assert_eq!(snap.counters.dropped_stale_audio_chunks, 4);
    }

    #[test]
    fn jsonl_trace_store_persists_with_0600_and_rotates_bounded_ring() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(VOICE_TRACES_FILE);
        let store = TraceStore::open_jsonl(&path, 5);
        for id in 1..=8 {
            let mut t = ActiveTurnTimer::start(id, id);
            t.trace.trigger = Some("wake".into());
            t.trace.language_hint = Some("en".into());
            t.trace.resumed = id > 1;
            t.trace.audio_chunks_pre_tool = 2;
            t.trace.audio_chunks_post_tool = 1;
            t.trace.duplicate_leadin_suppressed = id == 8;
            t.trace.tools.push(ToolTraceEntry {
                tool: "sounds.play".into(),
                principal: "family_voice".into(),
                action_summary: Some("play:rooster".into()),
                status: Some("playing".into()),
                started_ms: 42,
                duration_ms: 12,
                ok: true,
            });
            store.push(t.finish("ok"));
        }

        // Verify 0600 permissions on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "voice-traces.jsonl must be 0600");
        }

        // Reload into a fresh TraceStore and verify bounded ring kept turns 4..=8.
        let reloaded = TraceStore::open_jsonl(&path, 5);
        let recent = reloaded.recent(10);
        assert_eq!(recent.len(), 5);
        assert_eq!(recent[0].turn_id, 8);
        assert!(recent[0].duplicate_leadin_suppressed);
        assert!(recent[0].scrubbed_summary.is_none());
        assert_eq!(recent[4].turn_id, 4);

        // Verify load_jsonl returns chronological order and respects limit.
        let last_two = TraceStore::load_jsonl(&path, 2).unwrap();
        assert_eq!(last_two.len(), 2);
        assert_eq!(last_two[0].turn_id, 7);
        assert_eq!(last_two[1].turn_id, 8);

        // Verify GoldenCase eval stub export.
        let stub = last_two[1].to_golden_eval_stub();
        assert_eq!(stub["source_turn_id"], 8);
        assert_eq!(stub["expected_tools"], json!(["sounds.play"]));
        assert_eq!(stub["duplicate_leadin_suppressed"], true);
    }

    #[test]
    fn structural_voice_counters_roundtrip_and_deserialize_legacy_jsonl() {
        // 1. Legacy voice-traces.jsonl record lacking the 4 structural audio/turn counters
        // must deserialize cleanly with all 4 counters defaulting to 0.
        let legacy_json = json!({
            "turn_id": 11,
            "presentation_id": 3,
            "started_at": "2026-11-30T12:00:00Z",
            "trigger": "wake",
            "language_hint": "en",
            "resumed": false,
            "wake_ms": 0,
            "ws_ready_ms": 120,
            "end_of_speech_ms": 480,
            "tool_call_ms": 510,
            "tool_done_ms": 540,
            "first_frame_ms": 550,
            "first_audio_ms": 790,
            "barge_in_ms": null,
            "total_ms": 1820,
            "audio_chunks_pre_tool": 0,
            "audio_chunks_post_tool": 4,
            "duplicate_leadin_suppressed": false,
            "dropped_pcm_frames": 0,
            "go_away": false,
            "status": "ok",
            "tools": []
        })
        .to_string();

        let dir = tempdir().unwrap();
        let path = dir.path().join(VOICE_TRACES_FILE);
        std::fs::write(&path, format!("{legacy_json}\n")).unwrap();

        let loaded = TraceStore::load_jsonl(&path, 10).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].turn_id, 11);
        assert_eq!(loaded[0].voice_sound_overlap_ms, 0);
        assert_eq!(loaded[0].mic_open_during_sound_ms, 0);
        assert_eq!(loaded[0].premature_turn_complete_count, 0);
        assert_eq!(loaded[0].barge_in_count, 0);

        // 2. Populated structural counters serialize explicitly and round-trip identically.
        let mut timer = ActiveTurnTimer::start(12, 4);
        assert_eq!(timer.trace.voice_sound_overlap_ms, 0);
        assert_eq!(timer.trace.mic_open_during_sound_ms, 0);
        assert_eq!(timer.trace.premature_turn_complete_count, 0);
        assert_eq!(timer.trace.barge_in_count, 0);

        timer.trace.voice_sound_overlap_ms = 40;
        timer.trace.mic_open_during_sound_ms = 20;
        timer.trace.premature_turn_complete_count = 2;
        timer.trace.barge_in_count = 1;
        let finished = timer.finish("interrupted");

        let serialized = serde_json::to_value(&finished).unwrap();
        assert_eq!(serialized["voice_sound_overlap_ms"], 40);
        assert_eq!(serialized["mic_open_during_sound_ms"], 20);
        assert_eq!(serialized["premature_turn_complete_count"], 2);
        assert_eq!(serialized["barge_in_count"], 1);

        let roundtripped: TurnTrace = serde_json::from_value(serialized).unwrap();
        assert_eq!(roundtripped.voice_sound_overlap_ms, 40);
        assert_eq!(roundtripped.mic_open_during_sound_ms, 20);
        assert_eq!(roundtripped.premature_turn_complete_count, 2);
        assert_eq!(roundtripped.barge_in_count, 1);

        let stub = roundtripped.to_golden_eval_stub();
        assert_eq!(stub["voice_sound_overlap_ms"], 40);
        assert_eq!(stub["mic_open_during_sound_ms"], 20);
        assert_eq!(stub["premature_turn_complete_count"], 2);
        assert_eq!(stub["barge_in_count"], 1);
    }
}
