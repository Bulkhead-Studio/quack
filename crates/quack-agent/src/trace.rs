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

/// Zero-PII dual-mic spatial front-end snapshot + turn-window rollup recorded across a turn.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SpatialTurnSnapshot {
    pub tdoa_samples: f32,
    pub coherence: f32,
    pub mvdr_suppression_db: f32,
    #[serde(default)]
    pub cdr_avg_gain: f32,
    #[serde(default)]
    pub noise_frozen: bool,
    #[serde(default)]
    pub noise_hops: u32,
    #[serde(default)]
    pub rollbacks: u64,
    pub health: String,
    pub aec_active: bool,
    #[serde(default)]
    pub peak_mvdr_suppression_db: f32,
    #[serde(default)]
    pub peak_coherence: f32,
    #[serde(default)]
    pub tdoa_at_peak_coherence: f32,
    #[serde(default)]
    pub min_cdr_gain: f32,
    #[serde(default)]
    pub aec_active_any: bool,
    #[serde(default)]
    pub failover_any: bool,
    #[serde(default)]
    pub rollbacks_delta: u64,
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
    /// Zero-PII dual-mic spatial DSP state sampled on turn completion (`None` when inactive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spatial: Option<SpatialTurnSnapshot>,
    /// In-memory ownership epoch matching [`TraceStore::begin_spatial_turn`] so old cancelled
    /// workers cannot claim a newer turn's spatial rollup window.
    #[serde(skip)]
    pub spatial_epoch: Option<u64>,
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
            "spatial": self.spatial,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spatial: Option<SpatialTurnSnapshot>,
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
                spatial: None,
                spatial_epoch: None,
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

type SpatialSnapshotProvider =
    std::sync::Arc<dyn Fn() -> Option<SpatialTurnSnapshot> + Send + Sync>;

#[derive(Clone)]
struct SpatialTraceHooks {
    live: SpatialSnapshotProvider,
    take_turn: SpatialSnapshotProvider,
    begin_turn: std::sync::Arc<dyn Fn() + Send + Sync>,
}

/// Bounded ring buffer storing recent per-turn traces (optionally persisted atomically to a `0600` JSONL file) and counters.
pub struct TraceStore {
    capacity: usize,
    persist: std::sync::Arc<TracePersist>,
    spatial_hooks: Mutex<Option<SpatialTraceHooks>>,
    spatial_turn_lock: Mutex<()>,
    active_spatial_epoch: AtomicU64,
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
            spatial_hooks: Mutex::new(None),
            spatial_turn_lock: Mutex::new(()),
            active_spatial_epoch: AtomicU64::new(0),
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
            spatial_hooks: Mutex::new(None),
            spatial_turn_lock: Mutex::new(()),
            active_spatial_epoch: AtomicU64::new(0),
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

    /// Registers a zero-PII callback sampled when a completed [`TurnTrace`] or diagnostics
    /// snapshot is recorded.
    pub fn set_spatial_provider(&self, provider: SpatialSnapshotProvider) {
        self.set_spatial_hooks(
            std::sync::Arc::clone(&provider),
            provider,
            std::sync::Arc::new(|| {}),
        );
    }

    /// Registers separate zero-PII callbacks for live diagnostics, turn-window rollups on
    /// [`TraceStore::push`], and window reset on [`TraceStore::begin_turn`].
    pub fn set_spatial_hooks(
        &self,
        live: SpatialSnapshotProvider,
        take_turn: SpatialSnapshotProvider,
        begin_turn: std::sync::Arc<dyn Fn() + Send + Sync>,
    ) {
        *self.spatial_hooks.lock().unwrap() = Some(SpatialTraceHooks {
            live,
            take_turn,
            begin_turn,
        });
    }

    /// Signals start of a new voice turn, resetting the spatial turn rollup window and returning
    /// the monotonic ownership epoch for that session's [`TurnTrace`].
    pub fn begin_spatial_turn(&self) -> u64 {
        let _turn_guard = self.spatial_turn_lock.lock().unwrap();
        let epoch = self.active_spatial_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let cb = self
            .spatial_hooks
            .lock()
            .unwrap()
            .as_ref()
            .map(|h| std::sync::Arc::clone(&h.begin_turn));
        if let Some(f) = cb {
            f();
        }
        epoch
    }

    /// Resets the active spatial turn rollup window on in-session barge-in strictly when
    /// `expected_epoch` still owns `active_spatial_epoch`, preventing stale/old workers from
    /// clearing a replacement turn's window.
    pub fn reset_spatial_turn_if_epoch(&self, expected_epoch: u64) -> bool {
        let _turn_guard = self.spatial_turn_lock.lock().unwrap();
        if expected_epoch == 0
            || self.active_spatial_epoch.load(Ordering::Acquire) != expected_epoch
        {
            return false;
        }
        let cb = self
            .spatial_hooks
            .lock()
            .unwrap()
            .as_ref()
            .map(|h| std::sync::Arc::clone(&h.begin_turn));
        if let Some(f) = cb {
            f();
        }
        true
    }

    /// Signals start of a new voice turn so the spatial front-end resets its turn rollup window.
    pub fn begin_turn(&self) {
        let _ = self.begin_spatial_turn();
    }

    /// Samples current live spatial telemetry via the registered provider (outside locks).
    pub fn live_spatial(&self) -> Option<SpatialTurnSnapshot> {
        let cb = self
            .spatial_hooks
            .lock()
            .unwrap()
            .as_ref()
            .map(|h| std::sync::Arc::clone(&h.live));
        cb.and_then(|f| f())
    }

    pub fn push(&self, mut trace: TurnTrace) {
        if trace.spatial.is_none()
            && !matches!(trace.status.as_str(), "cancelled" | "interrupted")
        {
            let _turn_guard = self.spatial_turn_lock.lock().unwrap();
            let current_epoch = self.active_spatial_epoch.load(Ordering::Acquire);
            let eligible = match trace.spatial_epoch {
                Some(ep) => ep != 0 && ep == current_epoch,
                None => current_epoch == 0,
            };
            if eligible {
                let cb = self
                    .spatial_hooks
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|h| std::sync::Arc::clone(&h.take_turn));
                if let Some(f) = cb {
                    trace.spatial = f();
                }
            }
        }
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

    fn counters_with_live(&self, live: Option<&SpatialTurnSnapshot>) -> DiagnosticsCounters {
        DiagnosticsCounters {
            reconnect_count: self.reconnect_count.load(Ordering::Relaxed),
            aec_active: live.map_or_else(
                || self.aec_active.load(Ordering::Relaxed),
                |s| s.aec_active,
            ),
            underrun_count: self.underrun_count.load(Ordering::Relaxed),
            dropped_stale_audio_chunks: self.dropped_stale_audio_chunks.load(Ordering::Relaxed),
            total_turns: self.total_turns.load(Ordering::Relaxed),
            total_tool_calls: self.total_tool_calls.load(Ordering::Relaxed),
            policy_denials: self.policy_denials.load(Ordering::Relaxed),
        }
    }

    pub fn counters(&self) -> DiagnosticsCounters {
        let live = self.live_spatial();
        self.counters_with_live(live.as_ref())
    }

    pub fn snapshot(&self, limit: usize) -> DiagnosticsSnapshot {
        let live = self.live_spatial();
        DiagnosticsSnapshot {
            counters: self.counters_with_live(live.as_ref()),
            recent_turns: self.recent(limit),
            spatial: live,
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
        assert!(loaded[0].spatial.is_none());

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

    #[test]
    fn spatial_hooks_track_turn_window_diagnostics_eval_stub_and_legacy_jsonl() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(VOICE_TRACES_FILE);

        // 1. Legacy 5-field `spatial` JSONL record (lacking turn-window fields) must deserialize cleanly.
        let legacy_5field = json!({
            "turn_id": 15,
            "presentation_id": 2,
            "started_at": "2026-12-07T10:00:00Z",
            "language_hint": "en",
            "status": "ok",
            "tools": [],
            "spatial": {
                "tdoa_samples": -2.5,
                "coherence": 0.72,
                "mvdr_suppression_db": 9.1,
                "health": "dual_steered",
                "aec_active": false
            }
        });
        std::fs::write(&path, format!("{legacy_5field}\n")).unwrap();
        let preloaded = TraceStore::load_jsonl(&path, 4).unwrap();
        assert_eq!(preloaded.len(), 1);
        let legacy_sp = preloaded[0].spatial.as_ref().unwrap();
        assert!((legacy_sp.tdoa_samples + 2.5).abs() < 1e-6);
        assert_eq!(legacy_sp.peak_mvdr_suppression_db, 0.0);
        assert!(!legacy_sp.aec_active_any);

        // 2. Full `set_spatial_hooks` drives begin_turn, turn-window push, DiagnosticsSnapshot,
        //    live counters.aec_active, and `to_golden_eval_stub()["spatial"]`.
        let store = TraceStore::open_jsonl(&path, 4);
        let begins = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let begins_c = std::sync::Arc::clone(&begins);
        store.set_spatial_hooks(
            std::sync::Arc::new(|| {
                Some(SpatialTurnSnapshot {
                    tdoa_samples: 0.0,
                    coherence: 0.18,
                    mvdr_suppression_db: 1.2,
                    cdr_avg_gain: 0.75,
                    noise_frozen: false,
                    noise_hops: 80,
                    rollbacks: 3,
                    health: "dual_steered".to_string(),
                    aec_active: false,
                    peak_mvdr_suppression_db: 1.2,
                    peak_coherence: 0.18,
                    tdoa_at_peak_coherence: 0.0,
                    min_cdr_gain: 0.75,
                    aec_active_any: false,
                    failover_any: false,
                    rollbacks_delta: 0,
                })
            }),
            std::sync::Arc::new(|| {
                Some(SpatialTurnSnapshot {
                    tdoa_samples: -3.25,
                    coherence: 0.88,
                    mvdr_suppression_db: 12.4,
                    cdr_avg_gain: 0.61,
                    noise_frozen: true,
                    noise_hops: 80,
                    rollbacks: 5,
                    health: "dual_steered".to_string(),
                    aec_active: false,
                    peak_mvdr_suppression_db: 15.7,
                    peak_coherence: 0.94,
                    tdoa_at_peak_coherence: -4.5,
                    min_cdr_gain: 0.34,
                    aec_active_any: true,
                    failover_any: false,
                    rollbacks_delta: 2,
                })
            }),
            std::sync::Arc::new(move || {
                begins_c.fetch_add(1, Ordering::Relaxed);
            }),
        );

        let diag_live = store.snapshot(4);
        assert!(!diag_live.counters.aec_active);
        assert_eq!(diag_live.spatial.as_ref().unwrap().noise_hops, 80);

        let ep = store.begin_spatial_turn();
        assert_eq!(begins.load(Ordering::Relaxed), 1);

        let mut timer = ActiveTurnTimer::start(99, 7);
        timer.trace.spatial_epoch = Some(ep);
        store.push(timer.finish("ok"));

        let loaded = TraceStore::load_jsonl(&path, 4).unwrap();
        assert_eq!(loaded.len(), 2);
        let sp = loaded[1].spatial.as_ref().expect("expected spatial snapshot");
        assert!((sp.peak_mvdr_suppression_db - 15.7).abs() < 1e-5);
        assert!((sp.tdoa_at_peak_coherence + 4.5).abs() < 1e-5);
        assert!((sp.min_cdr_gain - 0.34).abs() < 1e-5);
        assert!(sp.aec_active_any);
        assert_eq!(sp.rollbacks_delta, 2);

        let stub = loaded[1].to_golden_eval_stub();
        assert_eq!(stub["spatial"]["aec_active_any"], true);
        assert_eq!(stub["spatial"]["rollbacks_delta"], 2);
    }

    #[test]
    fn begin_spatial_turn_prevents_old_worker_barge_in_and_interrupted_from_stealing_window() {
        let store = TraceStore::new(8);
        let takes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let takes_c = std::sync::Arc::clone(&takes);
        let begins = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let begins_c = std::sync::Arc::clone(&begins);
        store.set_spatial_hooks(
            std::sync::Arc::new(|| None),
            std::sync::Arc::new(move || {
                takes_c.fetch_add(1, Ordering::Relaxed);
                Some(SpatialTurnSnapshot {
                    tdoa_samples: -2.0,
                    coherence: 0.85,
                    mvdr_suppression_db: 11.0,
                    cdr_avg_gain: 0.4,
                    noise_frozen: true,
                    noise_hops: 50,
                    rollbacks: 1,
                    health: "dual_steered".to_string(),
                    aec_active: true,
                    peak_mvdr_suppression_db: 11.0,
                    peak_coherence: 0.85,
                    tdoa_at_peak_coherence: -2.0,
                    min_cdr_gain: 0.4,
                    aec_active_any: true,
                    failover_any: false,
                    rollbacks_delta: 0,
                })
            }),
            std::sync::Arc::new(move || {
                begins_c.fetch_add(1, Ordering::Relaxed);
            }),
        );

        let ep1 = store.begin_spatial_turn();
        let ep2 = store.begin_spatial_turn();
        assert_eq!(ep1, 1);
        assert_eq!(ep2, 2);
        assert_eq!(begins.load(Ordering::Relaxed), 2);

        // Old worker (ep1) pushing even with a high bumped turn_id (`999`) under any status
        // must never steal ep2's active spatial window, and cannot reset ep2's window either.
        assert!(!store.reset_spatial_turn_if_epoch(ep1));
        assert_eq!(begins.load(Ordering::Relaxed), 2);
        for status in ["ok", "error", "idle_timeout", "interrupted"] {
            let mut old = ActiveTurnTimer::start(999, 1);
            old.trace.spatial_epoch = Some(ep1);
            store.push(old.finish(status));
        }

        // Unstamped trace (`spatial_epoch: None`) after begin_spatial_turn() is also rejected.
        let unstamped = ActiveTurnTimer::start(1000, 2).finish("ok");
        store.push(unstamped);

        // Current worker (`ep2`) pushing terminal `"interrupted"` resets rollup cleanly for next
        // same-session turn (when ep2 is still active) without claiming interrupted data.
        for status in ["interrupted", "cancelled"] {
            let mut intr = ActiveTurnTimer::start(1001, 3);
            intr.trace.spatial_epoch = Some(ep2);
            store.push(intr.finish(status));
        }
        assert!(store.reset_spatial_turn_if_epoch(ep2));
        assert_eq!(begins.load(Ordering::Relaxed), 3);
        assert_eq!(takes.load(Ordering::Relaxed), 0);

        // Current worker (`ep2`) pushing `"ok"` claims the window cleanly.
        let mut active = ActiveTurnTimer::start(1002, 4);
        active.trace.spatial_epoch = Some(ep2);
        store.push(active.finish("ok"));
        assert_eq!(takes.load(Ordering::Relaxed), 1);

        let recent = store.recent(8);
        assert_eq!(recent.len(), 8);
        assert!(recent[0].spatial.is_some());
        for older in &recent[1..] {
            assert!(older.spatial.is_none());
        }
    }
}
