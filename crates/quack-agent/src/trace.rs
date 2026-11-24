// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Monotonic in-memory ring-buffer per-turn tracing and appliance diagnostics.
//!
//! Records timing milestones (`wake_ms`, `ws_ready_ms`, `end_of_speech_ms`,
//! `tool_call_ms`, `tool_done_ms`, `first_frame_ms`, `first_audio_ms`, `barge_in_ms`),
//! structured tool I/O summaries, and audio/transport counters without persisting
//! raw family audio long-term.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Summary of one tool call inside a turn trace.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolTraceEntry {
    pub tool: String,
    pub principal: String,
    pub started_ms: u64,
    pub duration_ms: u64,
    pub ok: bool,
    pub input_summary: Value,
    pub output_summary: Value,
}

/// Structured monotonic per-turn trace record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnTrace {
    pub turn_id: u64,
    pub presentation_id: u64,
    pub started_at: DateTime<Utc>,
    pub language_hint: Option<String>,
    pub utterance_summary: Option<String>,
    pub reply_summary: Option<String>,
    pub wake_ms: Option<u64>,
    pub ws_ready_ms: Option<u64>,
    pub end_of_speech_ms: Option<u64>,
    pub tool_call_ms: Option<u64>,
    pub tool_done_ms: Option<u64>,
    pub first_frame_ms: Option<u64>,
    pub first_audio_ms: Option<u64>,
    pub barge_in_ms: Option<u64>,
    pub total_ms: Option<u64>,
    pub status: String,
    pub tools: Vec<ToolTraceEntry>,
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
                language_hint: None,
                utterance_summary: None,
                reply_summary: None,
                wake_ms: Some(0),
                ws_ready_ms: None,
                end_of_speech_ms: None,
                tool_call_ms: None,
                tool_done_ms: None,
                first_frame_ms: None,
                first_audio_ms: None,
                barge_in_ms: None,
                total_ms: None,
                status: "running".to_string(),
                tools: Vec::new(),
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

/// Bounded in-memory ring buffer storing recent per-turn traces and counters.
pub struct TraceStore {
    capacity: usize,
    ring: Mutex<VecDeque<TurnTrace>>,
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
            ring: Mutex::new(VecDeque::with_capacity(capacity.max(1))),
            reconnect_count: AtomicU64::new(0),
            aec_active: AtomicBool::new(true),
            underrun_count: AtomicU64::new(0),
            dropped_stale_audio_chunks: AtomicU64::new(0),
            total_turns: AtomicU64::new(0),
            total_tool_calls: AtomicU64::new(0),
            policy_denials: AtomicU64::new(0),
        }
    }

    pub fn push(&self, trace: TurnTrace) {
        self.total_turns.fetch_add(1, Ordering::Relaxed);
        let mut ring = self.ring.lock().unwrap();
        if ring.len() >= self.capacity {
            ring.pop_front();
        }
        ring.push_back(trace);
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
        let ring = self.ring.lock().unwrap();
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

impl Default for TraceStore {
    fn default() -> Self {
        Self::new(64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
