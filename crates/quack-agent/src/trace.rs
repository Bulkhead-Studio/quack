// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Monotonic per-turn tracing, `0600` bounded local JSONL ring persistence with 7-day daily
//! rotation, wake telemetry persistence, and appliance diagnostics.
//!
//! Records timing milestones (`wake_ms`, `ws_ready_ms`, `end_of_speech_ms`,
//! `tool_call_ms`, `tool_done_ms`, `first_frame_ms`, `first_audio_ms`, `barge_in_ms`),
//! registered tool names, sanitized structural outcomes, provenance SHAs, and zero-PII
//! acoustic/quality telemetry. Per `DECISIONS.md`, raw household speech transcripts and
//! private tool payloads stay outside diagnostics by default.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

/// Default persisted local JSONL voice trace ring filename inside `<state_dir>`.
pub const VOICE_TRACES_FILE: &str = "voice-traces.jsonl";

/// Standalone local JSONL wake telemetry ring filename inside `<state_dir>`.
pub const WAKE_TELEMETRY_FILE: &str = "wake-telemetry.jsonl";

/// Maximum bounded entries persisted in active `voice-traces.jsonl` / `wake-telemetry.jsonl`.
pub const DEFAULT_PERSISTED_TRACE_CAPACITY: usize = 2_000;

/// Retention window (in UTC days) for daily rotated `*-YYYY-MM-DD.jsonl` archive files.
pub const DEFAULT_TRACE_RETENTION_DAYS: i64 = 7;

/// Safety cap on a single daily rotated JSONL file so runaway loops cannot exhaust appliance eMMC.
const MAX_DAILY_JSONL_BYTES: u64 = 32 * 1024 * 1024;

/// Opt-in debug environment variable for including scrubbed non-private turn summaries.
pub const TRACE_TRANSCRIPTS_ENV: &str = "QUACK_TRACE_TRANSCRIPTS";

/// Returns `true` only when the explicit opt-in debug transcript trace env flag is set.
pub fn trace_transcripts_opt_in() -> bool {
    std::env::var(TRACE_TRANSCRIPTS_ENV)
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// Compile-time short Git SHA (`QUACK_GIT_SHA`) emitted by `crates/quack-agent/build.rs`.
pub fn build_git_sha() -> &'static str {
    match option_env!("QUACK_GIT_SHA") {
        Some(sha) if !sha.is_empty() => sha,
        _ => "unknown",
    }
}

/// Zero-PII script/locale classification for input and output transcripts (never stores text).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptClass {
    Empty,
    En,
    He,
    Ru,
    Mixed,
    OutOfHousehold,
}

/// Zero-PII source of a turn interruption / barge-in event.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BargeInSource {
    #[default]
    None,
    LocalVad,
    ServerVad,
    StopPhrase,
}

/// Zero-PII post-AEC local barge-in VAD window summary recorded while `Speaking`/`Thinking`
/// render audio is active, enabling diagnosis of suppressed or delayed interruptions without
/// storing audio or transcript content.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct BargeInVadTelemetry {
    #[serde(default)]
    pub armed_ms: u32,
    /// None for older clients. A partial count signals mid-window failover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub silero_ms: Option<u32>,
    #[serde(default)]
    pub grace_blocked_ms: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_rms_dbfs: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_threshold_dbfs: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_threshold_dbfs: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_prob: Option<f32>,
    #[serde(default)]
    pub max_streak_ms: u32,
    #[serde(default)]
    pub triggered: bool,
}

impl BargeInVadTelemetry {
    /// Records one capture frame blocked by the `Speaking`/`Thinking` barge-in onset grace window.
    pub fn record_grace_blocked(&mut self, frame_ms: u32) {
        self.grace_blocked_ms = self.grace_blocked_ms.saturating_add(frame_ms);
    }

    /// Records one armed post-AEC local barge-in VAD frame.
    pub fn record_armed_frame(
        &mut self,
        frame_ms: u32,
        peak_rms_dbfs: Option<f32>,
        threshold_dbfs: Option<f32>,
        peak_prob: f32,
        streak_ms: u32,
        triggered: bool,
    ) {
        self.armed_ms = self.armed_ms.saturating_add(frame_ms);
        if let Some(rms) = peak_rms_dbfs.filter(|v| v.is_finite()) {
            self.peak_rms_dbfs = Some(self.peak_rms_dbfs.map_or(rms, |cur| cur.max(rms)));
        }
        if let Some(thr) = threshold_dbfs.filter(|v| v.is_finite()) {
            self.min_threshold_dbfs = Some(self.min_threshold_dbfs.map_or(thr, |cur| cur.min(thr)));
            self.max_threshold_dbfs = Some(self.max_threshold_dbfs.map_or(thr, |cur| cur.max(thr)));
        }
        if peak_prob.is_finite() {
            self.peak_prob = Some(self.peak_prob.map_or(peak_prob, |cur| cur.max(peak_prob)));
        }
        self.max_streak_ms = self.max_streak_ms.max(streak_ms);
        self.triggered |= triggered;
    }

    /// True if at least one grace-blocked or armed barge-in frame was observed during the turn.
    pub fn has_window_activity(&self) -> bool {
        self.armed_ms > 0 || self.grace_blocked_ms > 0
    }

    /// Merges playback-tail barge-in VAD telemetry from the same speaking turn into `self`.
    pub fn merge_from(&mut self, other: &Self) {
        self.armed_ms = self.armed_ms.saturating_add(other.armed_ms);
        if let Some(ms) = other.silero_ms {
            self.silero_ms = Some(self.silero_ms.unwrap_or_default().saturating_add(ms));
        }
        self.grace_blocked_ms = self.grace_blocked_ms.saturating_add(other.grace_blocked_ms);
        if let Some(rms) = other.peak_rms_dbfs.filter(|v| v.is_finite()) {
            self.peak_rms_dbfs = Some(self.peak_rms_dbfs.map_or(rms, |cur| cur.max(rms)));
        }
        if let Some(min_thr) = other.min_threshold_dbfs.filter(|v| v.is_finite()) {
            self.min_threshold_dbfs =
                Some(self.min_threshold_dbfs.map_or(min_thr, |cur| cur.min(min_thr)));
        }
        if let Some(max_thr) = other.max_threshold_dbfs.filter(|v| v.is_finite()) {
            self.max_threshold_dbfs =
                Some(self.max_threshold_dbfs.map_or(max_thr, |cur| cur.max(max_thr)));
        }
        if let Some(prob) = other.peak_prob.filter(|v| v.is_finite()) {
            self.peak_prob = Some(self.peak_prob.map_or(prob, |cur| cur.max(prob)));
        }
        self.max_streak_ms = self.max_streak_ms.max(other.max_streak_ms);
        self.triggered |= other.triggered;
    }

    fn total_observed_ms(&self) -> u32 {
        self.armed_ms.saturating_add(self.grace_blocked_ms)
    }
}

/// Zero-PII post-wake outcome feedback shared across turn traces and wake telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeFeedbackKind {
    Confirmed,
    RejectedFp,
    DeadAir,
    Stopped,
    NotAddressedFollowup,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acoustics: Option<AcousticLevels>,
}

/// Zero-PII peaks and counts. Capture and processed samples may have different rates.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct AcousticLevels {
    pub capture_clip_samples: [u64; 2],
    pub processed_clip_samples: u64,
    pub capture_peak: [f32; 2],
    pub processed_peak: f32,
    pub peak_imbalance_db: f32,
    pub peak_capture_rms_dbfs: [f32; 2],
    pub peak_processed_rms_dbfs: f32,
}

/// Structural state only. Document text, labels and generated identifiers never enter traces.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanvasTelemetry {
    #[serde(default)]
    pub game: bool,
    #[serde(default)]
    pub picture: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture_failure: Option<crate::sounds_pipeline::SoundCreateFailure>,
    pub board: bool,
    pub render: String,
    pub stay_on: bool,
    pub parked: bool,
    pub checked: usize,
    pub step: Option<u32>,
}

/// Separate provider reasoning calls made by the client during a voice turn.
/// Active time overlaps other work. It must not be added to response latency.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReasoningActivity {
    pub requests: u64,
    pub active_ms: u64,
}

/// Only comparisons between two applied sets in the same voice request survive the turn.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct TimerSetPair {
    pub same_duration: bool,
    pub same_literal_label: bool,
    pub same_normalized_label: bool,
    pub distinct_receipt_targets: bool,
}

impl TimerSetPair {
    pub(crate) fn duplicate(self) -> bool {
        self.same_duration && self.same_normalized_label && self.distinct_receipt_targets
    }
}

/// Structured monotonic per-turn trace record shared identically by production units and evals.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnTrace {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canvas: Option<CanvasTelemetry>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_vad_eos_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_vad_eos_ms: Option<u64>,
    pub end_of_speech_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eos_drag_ms: Option<u64>,
    pub tool_call_ms: Option<u64>,
    /// Elapsed ms between provider tool-call arguments completion on the wire and `response.done`
    /// batch flush (separates upstream generation latency from local batch buffering).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_buffer_wait_ms: Option<u64>,
    pub tool_done_ms: Option<u64>,
    pub first_frame_ms: Option<u64>,
    pub first_audio_ms: Option<u64>,
    pub barge_in_ms: Option<u64>,
    pub total_ms: Option<u64>,
    #[serde(default)]
    pub audio_chunks_pre_tool: u32,
    #[serde(default)]
    pub audio_chunks_post_tool: u32,
    /// An approved local clip supplied the spoken receipt in this turn.
    #[serde(default)]
    pub device_prompt: bool,
    /// Guarded reading admitted before a native handoff, relative to turn start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_lookup_ms: Option<u64>,
    /// Missing on transports that do not meter delegated work. Zero means local or direct.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningActivity>,
    /// Provider PCM chunks dropped by duplicate lead-in / silent-ack / stray-turn fences.
    /// INVARIANT: never counted in `audio_chunks_pre_tool` or `audio_chunks_post_tool`.
    #[serde(default)]
    pub suppressed_audio_chunks: u32,
    /// Time spent holding an early provider response for this turn's input transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recognition_wait_ms: Option<u64>,
    /// No usable input arrived before the response admission limit.
    #[serde(default)]
    pub unrecognized_reply_blocked: bool,
    /// Detected function-call syntax in the spoken channel. No tools or text retained.
    #[serde(default)]
    pub tool_speech_blocked: bool,
    /// Live Sound Pack introduction rejected by deterministic caption/bounds guard.
    #[serde(default)]
    pub sound_intro_rejected: bool,
    /// Closed zero-PII reason tag when `sound_intro_rejected` is true (never stores text).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound_intro_reject_reason: Option<String>,
    /// Pre-play speech emitted after `sounds` lookup before `sounds.play` was suppressed.
    #[serde(default)]
    pub pre_play_speech_suppressed: bool,
    /// Count of stale/duplicate input transcriptions dropped during this turn.
    #[serde(default)]
    pub stale_input_transcript_dropped: u16,
    /// A repeated home command was stopped before a second dispatch. No entity ID is stored.
    #[serde(default)]
    pub home_retry_blocked: bool,
    /// Final words corrected the proposed repeat or alternate take on an active sound.
    #[serde(default)]
    pub sound_followup_corrected: bool,
    /// Admission result at a held response's deadline. Never includes speech.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_response_filter: Option<crate::voice::room::Admission>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timer_set_pair: Option<TimerSetPair>,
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

    // --- Provenance & join keys ---
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_pack_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<u64>,

    // --- Wake fields on turn ---
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_engine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_phrase_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_score: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_threshold: Option<f32>,
    /// `"wake"` or `"stream"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_feedback: Option<WakeFeedbackKind>,

    // --- Zero-PII quality & acoustic fields (NO raw speech text ever stored) ---
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_echo_ratio: Option<f32>,
    #[serde(default)]
    pub duplicate_tts_phrase: bool,
    /// Same spoken answer in consecutive turns with no fresh request.
    /// The comparison happens in memory. No text or fingerprint is retained.
    #[serde(default)]
    pub repeated_unprompted_reply: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_transcript_class: Option<TranscriptClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_transcript_class: Option<TranscriptClass>,
    #[serde(default)]
    pub saw_input_transcript: bool,
    #[serde(default)]
    pub turn_complete_seen: bool,
    #[serde(default)]
    pub wedged_resume_triggered: bool,
    #[serde(default)]
    pub barge_in_source: BargeInSource,
    /// True when local neural VAD interrupted an active Sound Pack (`sound_stopped by=local_vad_barge_in`).
    /// Tracked independently of `first_audio_ms` so active-pack stops stay visible in scorecards.
    #[serde(default)]
    pub sound_pack_barge_in: bool,
    #[serde(default)]
    pub local_barge_in_retracted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub barge_in_vad: Option<BargeInVadTelemetry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aec_erle_db: Option<f32>,
    /// Playback-owned AEC activity, including unconverged frames. Absent in legacy traces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aec_active: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic_snr_db: Option<f32>,

    // --- Zero-PII per-turn API token & estimated cost telemetry ---
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
}

/// Stable identifier for a single recorded [`TurnTrace`] within a [`TraceStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TraceTurnKey {
    pub turn_id: u64,
    pub started_at: DateTime<Utc>,
}

impl TurnTrace {
    pub fn had_active_aec(&self) -> bool {
        self.aec_active.unwrap_or_else(|| {
            self.spatial
                .as_ref()
                .is_some_and(|s| s.aec_active || s.aec_active_any)
        })
    }

    /// The spatial window rotates on provider completion. Its last frames can
    /// belong to the preceding speaker. Align only the echo fields with playout.
    fn align_playback_echo(&mut self) {
        if let (Some(active), Some(spatial)) = (self.aec_active, &mut self.spatial) {
            spatial.aec_active &= active;
            spatial.aec_active_any = active;
        }
    }

    /// Returns the stable key matching this trace inside [`TraceStore`].
    pub fn key(&self) -> TraceTurnKey {
        TraceTurnKey {
            turn_id: self.turn_id,
            started_at: self.started_at,
        }
    }
}

/// Standalone zero-PII wake-word event / periodic rollup persisted to `wake-telemetry.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WakeTelemetryEvent {
    pub recorded_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_sha: Option<String>,
    /// `"wake_detected"` | `"wake_retracted"` | `"wake_feedback"` | `"wake_rollup"`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_engine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_phrase_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback: Option<WakeFeedbackKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evals_per_min: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval_duty_pct: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval_total_cpu_pct: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapt_pos: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapt_fp: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapt_max_neg_margin: Option<f32>,
}

impl WakeTelemetryEvent {
    /// Construct a new wake telemetry event stamped with current UTC time and compile-time `git_sha`.
    pub fn new(kind: impl Into<String>) -> Self {
        Self {
            recorded_at: Utc::now(),
            git_sha: Some(build_git_sha().to_string()),
            kind: kind.into(),
            wake_engine: None,
            wake_phrase_id: None,
            wake_mode: None,
            score: None,
            threshold: None,
            feedback: None,
            evals_per_min: None,
            eval_duty_pct: None,
            eval_total_cpu_pct: None,
            adapt_pos: None,
            adapt_fp: None,
            adapt_max_neg_margin: None,
        }
    }
}

/// Snapshot of runtime counters exposed via `device.diagnostics`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canvas: Option<CanvasTelemetry>,
    pub counters: DiagnosticsCounters,
    pub recent_turns: Vec<TurnTrace>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spatial: Option<SpatialTurnSnapshot>,
}

/// Active builder for recording milestones relative to a monotonic turn origin.
pub struct ActiveTurnTimer {
    origin: Instant,
    // Private, transient state. Never add receipt IDs, labels or their hashes to TurnTrace.
    timer_sets: Vec<(u64, String, String, Option<String>)>,
    pub trace: TurnTrace,
}

impl ActiveTurnTimer {
    pub fn start(turn_id: u64, presentation_id: u64) -> Self {
        Self {
            origin: Instant::now(),
            timer_sets: Vec::new(),
            trace: TurnTrace {
                canvas: None,
                turn_id,
                presentation_id,
                started_at: Utc::now(),
                trigger: None,
                language_hint: None,
                resumed: false,
                resume_fallback_reason: None,
                wake_ms: Some(0),
                ws_ready_ms: None,
                local_vad_eos_ms: None,
                server_vad_eos_ms: None,
                end_of_speech_ms: None,
                eos_drag_ms: None,
                tool_call_ms: None,
                tool_buffer_wait_ms: None,
                tool_done_ms: None,
                first_frame_ms: None,
                first_audio_ms: None,
                barge_in_ms: None,
                total_ms: None,
                audio_chunks_pre_tool: 0,
                audio_chunks_post_tool: 0,
                device_prompt: false,
                local_lookup_ms: None,
                reasoning: None,
                suppressed_audio_chunks: 0,
                recognition_wait_ms: None,
                unrecognized_reply_blocked: false,
                tool_speech_blocked: false,
                sound_intro_rejected: false,
                sound_intro_reject_reason: None,
                pre_play_speech_suppressed: false,
                stale_input_transcript_dropped: 0,
                home_retry_blocked: false,
                sound_followup_corrected: false,
                room_response_filter: None,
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
                timer_set_pair: None,
                spatial: None,
                spatial_epoch: None,
                scrubbed_summary: None,
                git_sha: Some(build_git_sha().to_string()),
                wake_pack_sha256: None,
                voice_model_id: None,
                prompt_sha256: None,
                session_id: None,
                wake_engine: None,
                wake_phrase_id: None,
                wake_score: None,
                wake_threshold: None,
                wake_mode: None,
                wake_feedback: None,
                self_echo_ratio: None,
                duplicate_tts_phrase: false,
                repeated_unprompted_reply: false,
                input_transcript_class: None,
                output_transcript_class: None,
                saw_input_transcript: false,
                turn_complete_seen: false,
                wedged_resume_triggered: false,
                barge_in_source: BargeInSource::None,
                sound_pack_barge_in: false,
                local_barge_in_retracted: false,
                barge_in_vad: None,
                aec_erle_db: None,
                aec_active: None,
                mic_snr_db: None,
                input_tokens: None,
                output_tokens: None,
                cached_tokens: None,
                audio_input_tokens: None,
                audio_output_tokens: None,
                estimated_cost_usd: None,
            },
        }
    }

    /// Stamp zero-PII token counts and local estimated USD spend onto this turn trace.
    pub fn record_token_usage(
        &mut self,
        usage: &crate::api_usage::TurnTokenUsage,
        estimated_cost_usd: f64,
    ) {
        if usage.is_empty() && estimated_cost_usd <= 0.0 {
            return;
        }
        let add_opt = |slot: &mut Option<u64>, delta: u64| {
            if delta > 0 {
                *slot = Some(slot.unwrap_or(0).saturating_add(delta));
            }
        };
        add_opt(&mut self.trace.input_tokens, usage.input_tokens);
        add_opt(&mut self.trace.output_tokens, usage.output_tokens);
        add_opt(&mut self.trace.cached_tokens, usage.cached_tokens);
        add_opt(&mut self.trace.audio_input_tokens, usage.audio_input_tokens);
        add_opt(&mut self.trace.audio_output_tokens, usage.audio_output_tokens);
        if estimated_cost_usd.is_finite() && estimated_cost_usd > 0.0 {
            let next = self.trace.estimated_cost_usd.unwrap_or(0.0) + estimated_cost_usd;
            self.trace.estimated_cost_usd = Some((next * 1_000_000.0).round() / 1_000_000.0);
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

    pub fn mark_local_vad_eos(&mut self) {
        self.mark_local_vad_eos_ms(self.elapsed_ms());
    }

    pub fn mark_local_vad_eos_ms(&mut self, local_eos_ms: u64) {
        self.trace.local_vad_eos_ms = Some(local_eos_ms);
        self.refresh_eos_drag();
    }

    pub fn mark_server_vad_eos(&mut self) {
        let eos = self.elapsed_ms();
        self.trace.server_vad_eos_ms.get_or_insert(eos);
        self.trace.end_of_speech_ms.get_or_insert(eos);
        self.refresh_eos_drag();
    }

    pub fn retract_provisional_eos(&mut self) {
        self.trace.server_vad_eos_ms = None;
        self.trace.end_of_speech_ms = None;
        self.refresh_eos_drag();
    }

    pub fn mark_end_of_speech(&mut self) {
        self.trace.end_of_speech_ms = Some(self.elapsed_ms());
        self.refresh_eos_drag();
    }

    fn refresh_eos_drag(&mut self) {
        let endpoint = self.trace.server_vad_eos_ms.or(self.trace.end_of_speech_ms);
        self.trace.eos_drag_ms = endpoint
            .zip(self.trace.local_vad_eos_ms)
            .map(|(server, local)| server.saturating_sub(local));
    }

    pub fn mark_tool_call(&mut self) {
        if self.trace.tool_call_ms.is_none() {
            self.trace.tool_call_ms = Some(self.elapsed_ms());
        }
    }

    pub fn mark_tool_done(&mut self) {
        self.trace.tool_done_ms = Some(self.elapsed_ms());
    }

    /// Observe confirmed creations independently of the guard that is supposed to prevent them.
    /// Use the requested label because the store assigns a new name to every unnamed timer.
    pub fn observe_timer_set(&mut self, label: &str, receipt: &serde_json::Value) {
        let timer = &receipt["timer"];
        let (Some(seconds), Some(id)) = (timer["duration_secs"].as_u64(), timer["id"].as_str()) else {
            return;
        };
        if receipt["ok"] == false
            || id.is_empty()
            || self.trace.timer_set_pair.is_some_and(TimerSetPair::duplicate)
        {
            return;
        }
        // This witness must survive a regression in TimerEffects::check_and_record.
        fn name(raw: &str) -> String {
            let normalized = raw.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
            match normalized.as_str() {
                "timer" | "טיימר" | "таймер" => String::new(),
                _ => normalized,
            }
        }
        let normalized = name(label);
        for (duration, original, target, alias) in &self.timer_sets {
            let pair = TimerSetPair {
                same_duration: seconds == *duration,
                same_literal_label: label == original,
                same_normalized_label: normalized == name(original) || alias.as_ref() == Some(&normalized),
                distinct_receipt_targets: id != target,
            };
            self.trace.timer_set_pair = Some(pair);
            if pair.duplicate() {
                log::warn!(event = "duplicate_timer_set", same_literal_label = pair.same_literal_label;
                    "Equivalent timer requests created distinct countdowns in one turn");
                return;
            }
        }
        let alias = timer["label"].as_str().filter(|_| normalized.is_empty()).map(name);
        self.timer_sets.push((seconds, label.to_owned(), id.to_owned(), alias));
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
    pending_daily: Mutex<Vec<TurnTrace>>,
    persist_lock: Mutex<()>,
    jsonl_path: Option<PathBuf>,
    retention_days: i64,
}

impl TracePersist {
    fn flush_latest(&self) {
        let Some(path) = self.jsonl_path.as_deref() else {
            return;
        };
        let _io_guard = self.persist_lock.lock().unwrap();
        let daily_batch: Vec<TurnTrace> = {
            let mut pending = self.pending_daily.lock().unwrap();
            std::mem::take(&mut *pending)
        };
        if !daily_batch.is_empty() {
            let mut by_day: BTreeMap<NaiveDate, Vec<&TurnTrace>> = BTreeMap::new();
            for entry in &daily_batch {
                by_day
                    .entry(entry.started_at.date_naive())
                    .or_default()
                    .push(entry);
            }
            for (day, items) in by_day {
                let daily_path = rotated_jsonl_path(path, day);
                if let Err(err) = append_jsonl_0600(&daily_path, &items) {
                    tracing::warn!(
                        path = %daily_path.display(),
                        error = %err,
                        "failed to append rotated daily voice traces JSONL"
                    );
                }
            }
        }
        let entries: Vec<TurnTrace> = {
            let ring = self.ring.lock().unwrap();
            ring.iter().cloned().collect()
        };
        if let Err(err) = write_jsonl_atomic_0600(path, &entries, VOICE_TRACES_FILE) {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to persist bounded voice traces JSONL"
            );
        }
        let ref_date = daily_batch
            .iter()
            .map(|e| e.started_at.date_naive())
            .max()
            .map_or_else(|| Utc::now().date_naive(), |d| d.max(Utc::now().date_naive()));
        prune_old_rotated_jsonl(path, ref_date, self.retention_days);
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

/// Bounded ring buffer storing recent per-turn traces (optionally persisted atomically to a
/// `0600` active JSONL ring plus 7-day daily rotated `voice-traces-YYYY-MM-DD.jsonl` files) and
/// runtime counters.
pub struct TraceStore {
    capacity: usize,
    persist: std::sync::Arc<TracePersist>,
    spatial_hooks: Mutex<Option<SpatialTraceHooks>>,
    canvas: std::sync::OnceLock<std::sync::Weak<crate::canvas::CanvasService>>,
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
                pending_daily: Mutex::new(Vec::new()),
                persist_lock: Mutex::new(()),
                jsonl_path: None,
                retention_days: DEFAULT_TRACE_RETENTION_DAYS,
            }),
            spatial_hooks: Mutex::new(None),
            canvas: Default::default(),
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

    /// Open a persistent bounded JSONL trace ring (default `2_000` entries, `0600` permissions,
    /// with 7-day daily rotation `voice-traces-YYYY-MM-DD.jsonl`).
    /// Existing valid lines on disk are loaded into the in-memory ring; corrupt lines are skipped.
    pub fn open_jsonl(path: impl Into<PathBuf>, capacity: usize) -> Self {
        let path = path.into();
        let cap = capacity.max(1);
        prune_old_rotated_jsonl(&path, Utc::now().date_naive(), DEFAULT_TRACE_RETENTION_DAYS);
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
                pending_daily: Mutex::new(Vec::new()),
                persist_lock: Mutex::new(()),
                jsonl_path: Some(path),
                retention_days: DEFAULT_TRACE_RETENTION_DAYS,
            }),
            spatial_hooks: Mutex::new(None),
            canvas: Default::default(),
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

    /// Read the most recent `limit` traces from a single `voice-traces.jsonl` file in chronological
    /// order (oldest -> newest). Pass `limit == 0` to return all traces in the file.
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

    fn is_richer_barge_in_vad(candidate: &Option<BargeInVadTelemetry>, current: &Option<BargeInVadTelemetry>) -> bool {
        let cand_ms = candidate
            .as_ref()
            .map_or(0, BargeInVadTelemetry::total_observed_ms);
        let cur_ms = current
            .as_ref()
            .map_or(0, BargeInVadTelemetry::total_observed_ms);
        let cand_trig = candidate.as_ref().is_some_and(|v| v.triggered);
        let cur_trig = current.as_ref().is_some_and(|v| v.triggered);
        cand_ms > cur_ms || (cand_trig && !cur_trig)
    }

    /// Read traces across rotated `voice-traces-YYYY-MM-DD.jsonl` daily archives AND active
    /// `voice-traces.jsonl` without duplicating entries present in both files, optionally filtered
    /// by `since` and capped to the newest `limit` records (`limit == 0` returns all matching).
    pub fn load_jsonl_with_rotated(
        path: &Path,
        since: Option<DateTime<Utc>>,
        limit: usize,
    ) -> Result<Vec<TurnTrace>, String> {
        let mut entries: Vec<TurnTrace> = Vec::new();
        let mut seen: HashMap<(u64, u64, DateTime<Utc>, String), usize> = HashMap::new();
        let min_date = since.map(|c| c.date_naive() - Duration::days(1));

        let mut upsert = |item: TurnTrace| {
            let key = (
                item.turn_id,
                item.presentation_id,
                item.started_at,
                item.status.clone(),
            );
            if let Some(&idx) = seen.get(&key) {
                // A cold echo estimate can arrive after playback starts, independently
                // of the VAD window. Keep both observations on the same trace key.
                let current = &mut entries[idx];
                if Self::is_richer_barge_in_vad(&item.barge_in_vad, &current.barge_in_vad) {
                    current.barge_in_vad = item.barge_in_vad;
                }
                current.aec_erle_db = current.aec_erle_db.or(item.aec_erle_db);
                current.sound_pack_barge_in |= item.sound_pack_barge_in;
                current.timer_set_pair = current.timer_set_pair.or(item.timer_set_pair);
                if item.aec_active == Some(true) {
                    current.aec_active = Some(true);
                    current.align_playback_echo();
                }
            } else {
                let idx = entries.len();
                seen.insert(key, idx);
                entries.push(item);
            }
        };

        for (day, rotated_path) in list_rotated_jsonl_files(path) {
            if min_date.is_some_and(|d| day < d) {
                continue;
            }
            for item in Self::load_jsonl(&rotated_path, 0)? {
                if since.is_some_and(|c| item.started_at < c) {
                    continue;
                }
                upsert(item);
            }
        }

        for item in Self::load_jsonl(path, 0)? {
            if since.is_some_and(|c| item.started_at < c) {
                continue;
            }
            upsert(item);
        }

        entries.sort_by_key(|e| e.started_at);
        if limit > 0 && entries.len() > limit {
            let drain_count = entries.len() - limit;
            entries.drain(0..drain_count);
        }
        Ok(entries)
    }

    pub fn jsonl_path(&self) -> Option<&Path> {
        self.persist.jsonl_path.as_deref()
    }

    /// Synchronously flush the latest bounded trace ring and pending daily archive entries to disk.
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

    pub(crate) fn attach_canvas(&self, canvas: &std::sync::Arc<crate::canvas::CanvasService>) {
        let _ = self.canvas.set(std::sync::Arc::downgrade(canvas));
    }

    fn canvas_telemetry(&self) -> Option<CanvasTelemetry> {
        self.canvas.get()?.upgrade()?.telemetry()
    }

    pub fn push(&self, mut trace: TurnTrace) {
        if trace.canvas.is_none() {
            trace.canvas = self.canvas_telemetry();
        }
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
        trace.align_playback_echo();
        self.total_turns.fetch_add(1, Ordering::Relaxed);
        let persist_daily = self.persist.jsonl_path.is_some();
        {
            let mut ring = self.persist.ring.lock().unwrap();
            if ring.len() >= self.capacity {
                ring.pop_front();
            }
            if persist_daily {
                self.persist.pending_daily.lock().unwrap().push(trace.clone());
            }
            ring.push_back(trace);
        }
        if persist_daily {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let persist = std::sync::Arc::clone(&self.persist);
                handle.spawn_blocking(move || persist.flush_latest());
            } else {
                self.persist.flush_latest();
            }
        }
    }

    /// The provider can finish a reply before the mixer drains. Attach late acoustic evidence
    /// to that exact turn in both the ring and the daily archive, even in the absence of VAD.
    pub fn merge_playback_tail(
        &self,
        key: TraceTurnKey,
        vad: Option<BargeInVadTelemetry>,
        aec_active: bool,
        erle_db: Option<f32>,
    ) -> bool {
        let vad = vad.filter(BargeInVadTelemetry::has_window_activity);
        let erle = erle_db.filter(|db| db.is_finite());
        let active = aec_active || erle.is_some();
        if vad.is_none() && !active {
            return false;
        }
        let persist_daily = self.persist.jsonl_path.is_some();
        let updated = {
            let mut ring = self.persist.ring.lock().unwrap();
            let mut updated_trace = None;
            if let Some(trace) = ring.iter_mut().rev().find(|t| t.key() == key) {
                if let Some(delta) = vad {
                    match trace.barge_in_vad.as_mut() {
                        Some(existing) => existing.merge_from(&delta),
                        None => trace.barge_in_vad = Some(delta),
                    }
                } else if trace.had_active_aec() && (trace.aec_erle_db.is_some() || erle.is_none())
                {
                    return false;
                }
                if active {
                    trace.aec_active = Some(true);
                    trace.align_playback_echo();
                }
                // Keep a measurement made during the original reply when available.
                trace.aec_erle_db = trace.aec_erle_db.or(erle);
                updated_trace = Some(trace.clone());
            }
            if let Some(merged_snapshot) = updated_trace {
                if persist_daily {
                    let mut pending = self.persist.pending_daily.lock().unwrap();
                    if let Some(trace) = pending.iter_mut().rev().find(|t| t.key() == key) {
                        *trace = merged_snapshot;
                    } else {
                        // Already flushed to the daily rotated archive before playback-tail drain
                        // completed; append the merged snapshot so ring eviction never loses it.
                        pending.push(merged_snapshot);
                    }
                }
                true
            } else {
                false
            }
        };
        if updated && persist_daily {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let persist = std::sync::Arc::clone(&self.persist);
                handle.spawn_blocking(move || persist.flush_latest());
            } else {
                self.persist.flush_latest();
            }
        }
        updated
    }

    /// Tag the most recent applied Sound Pack playback turn (within 120 s) when local neural VAD
    /// stops active Sound Pack audio (`sound_stopped by=local_vad_barge_in`), keeping pack stops
    /// visible in `TurnTrace` and health scorecards independently of `first_audio_ms`.
    pub fn record_sound_pack_local_vad_barge_in(&self) -> bool {
        let now = Utc::now();
        let persist_daily = self.persist.jsonl_path.is_some();
        let updated = {
            let mut ring = self.persist.ring.lock().unwrap();
            let mut updated_trace = None;
            // Inspect only the newest applied Sound Pack playback turn (never cache misses or
            // walking backwards onto an unrelated older turn once the newest one is tagged).
            if let Some(trace) = ring.iter_mut().rev().find(|t| {
                now.signed_duration_since(t.started_at)
                    .num_seconds()
                    .abs()
                    <= 120
                    && t.tools.iter().any(|tool| {
                        tool.ok
                            && matches!(
                                tool.tool.as_str(),
                                "sounds.play" | "sounds.replay" | "sounds.different"
                            )
                            && matches!(
                                tool.status.as_deref(),
                                Some("playing" | "replaying" | "playing-alternate")
                            )
                    })
            }) && !trace.sound_pack_barge_in
            {
                trace.sound_pack_barge_in = true;
                updated_trace = Some(trace.clone());
            }
            if let Some(snapshot) = updated_trace {
                if persist_daily {
                    let key = snapshot.key();
                    let mut pending = self.persist.pending_daily.lock().unwrap();
                    if let Some(trace) = pending.iter_mut().rev().find(|t| t.key() == key) {
                        *trace = snapshot;
                    } else {
                        pending.push(snapshot);
                    }
                }
                true
            } else {
                false
            }
        };
        if updated && persist_daily {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let persist = std::sync::Arc::clone(&self.persist);
                handle.spawn_blocking(move || persist.flush_latest());
            } else {
                self.persist.flush_latest();
            }
        }
        updated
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
            canvas: self.canvas_telemetry(),
            counters: self.counters_with_live(live.as_ref()),
            recent_turns: self.recent(limit),
            spatial: live,
        }
    }
}

impl Default for TraceStore {
    fn default() -> Self {
        Self::new(DEFAULT_PERSISTED_TRACE_CAPACITY)
    }
}

struct WakeTelemetryPersist {
    ring: Mutex<VecDeque<WakeTelemetryEvent>>,
    pending_daily: Mutex<Vec<WakeTelemetryEvent>>,
    persist_lock: Mutex<()>,
    jsonl_path: Option<PathBuf>,
    retention_days: i64,
}

impl WakeTelemetryPersist {
    fn flush_latest(&self) {
        let Some(path) = self.jsonl_path.as_deref() else {
            return;
        };
        let _io_guard = self.persist_lock.lock().unwrap();
        let daily_batch: Vec<WakeTelemetryEvent> = {
            let mut pending = self.pending_daily.lock().unwrap();
            std::mem::take(&mut *pending)
        };
        if !daily_batch.is_empty() {
            let mut by_day: BTreeMap<NaiveDate, Vec<&WakeTelemetryEvent>> = BTreeMap::new();
            for entry in &daily_batch {
                by_day
                    .entry(entry.recorded_at.date_naive())
                    .or_default()
                    .push(entry);
            }
            for (day, items) in by_day {
                let daily_path = rotated_jsonl_path(path, day);
                if let Err(err) = append_jsonl_0600(&daily_path, &items) {
                    tracing::warn!(
                        path = %daily_path.display(),
                        error = %err,
                        "failed to append rotated daily wake telemetry JSONL"
                    );
                }
            }
        }
        let entries: Vec<WakeTelemetryEvent> = {
            let ring = self.ring.lock().unwrap();
            ring.iter().cloned().collect()
        };
        if let Err(err) = write_jsonl_atomic_0600(path, &entries, WAKE_TELEMETRY_FILE) {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to persist bounded wake telemetry JSONL"
            );
        }
        let ref_date = daily_batch
            .iter()
            .map(|e| e.recorded_at.date_naive())
            .max()
            .map_or_else(|| Utc::now().date_naive(), |d| d.max(Utc::now().date_naive()));
        prune_old_rotated_jsonl(path, ref_date, self.retention_days);
    }
}

/// Bounded ring buffer storing standalone zero-PII wake telemetry events (`0600` active
/// `wake-telemetry.jsonl` ring capped at `2_000` + 7-day daily rotated
/// `wake-telemetry-YYYY-MM-DD.jsonl` files).
pub struct WakeTelemetryStore {
    capacity: usize,
    persist: std::sync::Arc<WakeTelemetryPersist>,
    total_events: AtomicU64,
}

impl WakeTelemetryStore {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            persist: std::sync::Arc::new(WakeTelemetryPersist {
                ring: Mutex::new(VecDeque::with_capacity(cap)),
                pending_daily: Mutex::new(Vec::new()),
                persist_lock: Mutex::new(()),
                jsonl_path: None,
                retention_days: DEFAULT_TRACE_RETENTION_DAYS,
            }),
            total_events: AtomicU64::new(0),
        }
    }

    /// Open a persistent `0600` wake telemetry ring (default `2_000` entries + 7-day daily
    /// rotation). Existing valid lines on disk are loaded into the in-memory ring.
    pub fn open_jsonl(path: impl Into<PathBuf>, capacity: usize) -> Self {
        let path = path.into();
        let cap = capacity.max(1);
        prune_old_rotated_jsonl(&path, Utc::now().date_naive(), DEFAULT_TRACE_RETENTION_DAYS);
        let mut ring = VecDeque::with_capacity(cap);
        if let Ok(loaded) = Self::load_jsonl(&path, cap) {
            for item in loaded {
                if ring.len() >= cap {
                    ring.pop_front();
                }
                ring.push_back(item);
            }
        }
        let loaded_events = ring.len() as u64;
        Self {
            capacity: cap,
            persist: std::sync::Arc::new(WakeTelemetryPersist {
                ring: Mutex::new(ring),
                pending_daily: Mutex::new(Vec::new()),
                persist_lock: Mutex::new(()),
                jsonl_path: Some(path),
                retention_days: DEFAULT_TRACE_RETENTION_DAYS,
            }),
            total_events: AtomicU64::new(loaded_events),
        }
    }

    /// Read the most recent `limit` wake events from a single `wake-telemetry.jsonl` file in
    /// chronological order (`limit == 0` returns all events in the file).
    pub fn load_jsonl(path: &Path, limit: usize) -> Result<Vec<WakeTelemetryEvent>, String> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        let mut entries: Vec<WakeTelemetryEvent> = raw
            .lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| serde_json::from_str::<WakeTelemetryEvent>(line).ok())
            .collect();
        if limit > 0 && entries.len() > limit {
            let drain_count = entries.len() - limit;
            entries.drain(0..drain_count);
        }
        Ok(entries)
    }

    /// Read wake events across rotated `wake-telemetry-YYYY-MM-DD.jsonl` archives AND active
    /// `wake-telemetry.jsonl` without duplicating entries present in both files.
    pub fn load_jsonl_with_rotated(
        path: &Path,
        since: Option<DateTime<Utc>>,
        limit: usize,
    ) -> Result<Vec<WakeTelemetryEvent>, String> {
        let mut entries = Vec::new();
        let mut seen: HashMap<
            (DateTime<Utc>, String, Option<String>, Option<String>, Option<u32>),
            usize,
        > = HashMap::new();
        let min_date = since.map(|c| c.date_naive() - Duration::days(1));

        for (day, rotated_path) in list_rotated_jsonl_files(path) {
            if min_date.is_some_and(|d| day < d) {
                continue;
            }
            for item in Self::load_jsonl(&rotated_path, 0)? {
                if since.is_some_and(|c| item.recorded_at < c) {
                    continue;
                }
                let key = (
                    item.recorded_at,
                    item.kind.clone(),
                    item.wake_engine.clone(),
                    item.wake_phrase_id.clone(),
                    item.score.map(f32::to_bits),
                );
                *seen.entry(key).or_insert(0) += 1;
                entries.push(item);
            }
        }

        for item in Self::load_jsonl(path, 0)? {
            if since.is_some_and(|c| item.recorded_at < c) {
                continue;
            }
            let key = (
                item.recorded_at,
                item.kind.clone(),
                item.wake_engine.clone(),
                item.wake_phrase_id.clone(),
                item.score.map(f32::to_bits),
            );
            if let Some(count) = seen.get_mut(&key)
                && *count > 0
            {
                *count -= 1;
                continue;
            }
            entries.push(item);
        }

        entries.sort_by_key(|e| e.recorded_at);
        if limit > 0 && entries.len() > limit {
            let drain_count = entries.len() - limit;
            entries.drain(0..drain_count);
        }
        Ok(entries)
    }

    pub fn jsonl_path(&self) -> Option<&Path> {
        self.persist.jsonl_path.as_deref()
    }

    /// Record a wake telemetry event, auto-stamping `git_sha` when absent, and persist to disk.
    pub fn push(&self, mut event: WakeTelemetryEvent) {
        if event.git_sha.is_none() {
            event.git_sha = Some(build_git_sha().to_string());
        }
        self.total_events.fetch_add(1, Ordering::Relaxed);
        let persist_daily = self.persist.jsonl_path.is_some();
        {
            let mut ring = self.persist.ring.lock().unwrap();
            if ring.len() >= self.capacity {
                ring.pop_front();
            }
            if persist_daily {
                self.persist.pending_daily.lock().unwrap().push(event.clone());
            }
            ring.push_back(event);
        }
        if persist_daily {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let persist = std::sync::Arc::clone(&self.persist);
                handle.spawn_blocking(move || persist.flush_latest());
            } else {
                self.persist.flush_latest();
            }
        }
    }

    /// Synchronously flush the active wake telemetry ring and pending daily archive entries.
    pub fn flush_sync(&self) {
        self.persist.flush_latest();
    }

    /// Return up to `limit` most recent wake events (newest first).
    pub fn recent(&self, limit: usize) -> Vec<WakeTelemetryEvent> {
        let ring = self.persist.ring.lock().unwrap();
        let take = limit.min(ring.len());
        ring.iter().rev().take(take).cloned().collect()
    }

    pub fn total_events(&self) -> u64 {
        self.total_events.load(Ordering::Relaxed)
    }
}

impl Default for WakeTelemetryStore {
    fn default() -> Self {
        Self::new(DEFAULT_PERSISTED_TRACE_CAPACITY)
    }
}

fn rotated_jsonl_path(base_path: &Path, date: NaiveDate) -> PathBuf {
    let stem = base_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("voice-traces");
    let ext = base_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("jsonl");
    base_path.with_file_name(format!("{stem}-{}.{ext}", date.format("%Y-%m-%d")))
}

fn list_rotated_jsonl_files(base_path: &Path) -> Vec<(NaiveDate, PathBuf)> {
    let Some(parent) = base_path.parent() else {
        return Vec::new();
    };
    let Some(stem) = base_path.file_stem().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    let ext = base_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("jsonl");
    let prefix = format!("{stem}-");
    let suffix = format!(".{ext}");
    let Ok(read_dir) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in read_dir.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(rest) = name.strip_prefix(&prefix).and_then(|s| s.strip_suffix(&suffix)) else {
            continue;
        };
        if rest.len() != 10 {
            continue;
        }
        if let Ok(day) = NaiveDate::parse_from_str(rest, "%Y-%m-%d") {
            found.push((day, path));
        }
    }
    found.sort_by_key(|(day, _)| *day);
    found
}

fn prune_old_rotated_jsonl(base_path: &Path, reference_date: NaiveDate, retention_days: i64) {
    let cutoff = reference_date - Duration::days(retention_days.max(1));
    for (day, path) in list_rotated_jsonl_files(base_path) {
        if day < cutoff {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn append_jsonl_0600<T: Serialize>(path: &Path, entries: &[T]) -> std::io::Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = std::fs::metadata(path)
        && meta.len() >= MAX_DAILY_JSONL_BYTES
    {
        return Ok(());
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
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
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn write_jsonl_atomic_0600<T: Serialize>(
    path: &Path,
    entries: &[T],
    fallback_name: &str,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_name = format!(
        ".{}.tmp-{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(fallback_name),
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    #[test]
    fn timer_receipts_compare_effects_without_persisting_labels_or_ids() {
        let mut turn = ActiveTurnTimer::start(1, 1);
        let first = json!({"timer":{"id":"private-id","duration_secs":240}});
        let second = json!({"timer":{"id":"private-id-2","duration_secs":240}});
        turn.observe_timer_set("Private Name", &first);
        turn.observe_timer_set("private name", &json!({"ok":false}));
        assert!(turn.trace.timer_set_pair.is_none());
        turn.observe_timer_set("private name", &first);
        assert!(!turn.trace.timer_set_pair.unwrap().duplicate());
        turn.observe_timer_set("different", &second);
        assert!(!turn.trace.timer_set_pair.unwrap().duplicate());
        turn.observe_timer_set("private\u{2002} NAME", &second);
        turn.observe_timer_set("another", &json!({"timer":{"id":"third","duration_secs":50}}));
        let store = TraceStore::new(4);
        store.push(turn.finish("ok"));
        let diag = serde_json::to_value(store.snapshot(1)).unwrap();
        assert_eq!(diag["recent_turns"][0]["timer_set_pair"], json!({
            "same_duration":true, "same_literal_label":false,
            "same_normalized_label":true, "distinct_receipt_targets":true
        }));
        assert!(!diag.to_string().to_lowercase().contains("private"));
        let mut fresh = ActiveTurnTimer::start(2, 1);
        fresh.observe_timer_set("private name", &second);
        let legacy = serde_json::to_value(fresh.finish("ok")).unwrap();
        assert!(legacy.get("timer_set_pair").is_none());
        assert!(serde_json::from_value::<TurnTrace>(legacy).is_ok());
        for alias in ["טיימר", "Таймер", "timer 1"] {
            let mut turn = ActiveTurnTimer::start(3, 1);
            turn.observe_timer_set("", &json!({"timer":{"id":"first","label":"Timer 1","duration_secs":240}}));
            turn.observe_timer_set(alias, &second);
            assert!(turn.trace.timer_set_pair.unwrap().duplicate());
        }
    }

    #[test]
    fn default_capacity_is_2000_and_build_git_sha_is_stamped() {
        assert_eq!(DEFAULT_PERSISTED_TRACE_CAPACITY, 2_000);
        let sha = build_git_sha();
        assert!(!sha.is_empty());
        let timer = ActiveTurnTimer::start(1, 1);
        assert_eq!(timer.trace.git_sha.as_deref(), Some(sha));
        assert_eq!(timer.trace.barge_in_source, BargeInSource::None);
        assert!(!timer.trace.duplicate_tts_phrase);
        assert!(!timer.trace.saw_input_transcript);
        assert!(!timer.trace.turn_complete_seen);
        assert!(!timer.trace.wedged_resume_triggered);
        assert!(!timer.trace.local_barge_in_retracted);
    }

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
    fn jsonl_trace_store_persists_with_0600_rotates_daily_and_prunes_older_than_7_days() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(VOICE_TRACES_FILE);

        // Seed an expired daily archive (> 7 days old) and a recent archive (3 days old).
        let today = Utc::now().date_naive();
        let now = today.and_hms_opt(12, 0, 0).unwrap().and_utc();
        let expired_day = today - Duration::days(9);
        let kept_day = today - Duration::days(3);
        let expired_path = rotated_jsonl_path(&path, expired_day);
        let kept_path = rotated_jsonl_path(&path, kept_day);

        let mut old_trace = ActiveTurnTimer::start(100, 1).finish("ok");
        old_trace.started_at = now - Duration::days(9);
        append_jsonl_0600(&expired_path, &[&old_trace]).unwrap();

        let mut kept_trace = ActiveTurnTimer::start(101, 1).finish("ok");
        kept_trace.started_at = now - Duration::days(3);
        append_jsonl_0600(&kept_path, &[&kept_trace]).unwrap();

        let store = TraceStore::open_jsonl(&path, 5);
        assert!(!expired_path.exists(), "files > 7 days old must be pruned");
        assert!(kept_path.exists(), "files within 7 days must be retained");

        for id in 1..=8 {
            let mut t = ActiveTurnTimer::start(id, id);
            t.trace.started_at = now + Duration::milliseconds(id as i64);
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
                error_code: None,
                started_ms: 42,
                duration_ms: 12,
                ok: true,
            });
            store.push(t.finish("ok"));
        }

        let today_archive = rotated_jsonl_path(&path, today);
        assert!(today_archive.exists(), "daily rotated archive must be written");

        // Verify 0600 permissions on Unix for both active and rotated daily file.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "voice-traces.jsonl must be 0600");
            let rot_mode = std::fs::metadata(&today_archive).unwrap().permissions().mode() & 0o777;
            assert_eq!(rot_mode, 0o600, "voice-traces-YYYY-MM-DD.jsonl must be 0600");
        }

        // Reload into a fresh TraceStore and verify active ring kept turns 4..=8.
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

        // Verify load_jsonl_with_rotated merges kept_day + all 8 today turns with zero duplicates.
        let all = TraceStore::load_jsonl_with_rotated(&path, None, 0).unwrap();
        assert_eq!(all.len(), 9, "1 kept-day trace + 8 today traces, zero duplicates");
        assert_eq!(all[0].turn_id, 101);
        assert_eq!(all[1].turn_id, 1);
        assert_eq!(all[8].turn_id, 8);
    }

    #[test]
    fn telemetry_schema_roundtrip_and_legacy_jsonl_deserialization() {
        // 1. Legacy voice-traces.jsonl record lacking structural counters and all new telemetry
        //    fields must deserialize cleanly with defaults.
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
        let t = &loaded[0];
        assert_eq!(t.turn_id, 11);
        assert_eq!(t.voice_sound_overlap_ms, 0);
        assert_eq!(t.mic_open_during_sound_ms, 0);
        assert_eq!(t.premature_turn_complete_count, 0);
        assert_eq!(t.barge_in_count, 0);
        assert!(t.spatial.is_none());
        assert!(t.git_sha.is_none());
        assert!(t.wake_pack_sha256.is_none());
        assert!(t.voice_model_id.is_none());
        assert!(t.prompt_sha256.is_none());
        assert!(t.session_id.is_none());
        assert!(t.wake_engine.is_none());
        assert!(t.wake_phrase_id.is_none());
        assert!(t.wake_score.is_none());
        assert!(t.wake_threshold.is_none());
        assert!(t.wake_mode.is_none());
        assert!(t.wake_feedback.is_none());
        assert!(t.self_echo_ratio.is_none());
        assert!(!t.duplicate_tts_phrase);
        assert!(t.input_transcript_class.is_none());
        assert!(t.output_transcript_class.is_none());
        assert!(!t.saw_input_transcript);
        assert!(!t.turn_complete_seen);
        assert!(!t.wedged_resume_triggered);
        assert_eq!(t.barge_in_source, BargeInSource::None);
        assert!(!t.local_barge_in_retracted);
        assert!(t.aec_erle_db.is_none());
        assert!(t.mic_snr_db.is_none());

        // 2. Populated provenance, wake, and zero-PII quality/acoustic fields round-trip cleanly.
        let mut timer = ActiveTurnTimer::start(12, 4);
        timer.trace.voice_sound_overlap_ms = 40;
        timer.trace.mic_open_during_sound_ms = 20;
        timer.trace.premature_turn_complete_count = 2;
        timer.trace.barge_in_count = 1;
        timer.trace.git_sha = Some("abc123456789".into());
        timer.trace.wake_pack_sha256 = Some("deadbeef".into());
        timer.trace.voice_model_id = Some("gemini-2.5-flash-native-audio".into());
        timer.trace.prompt_sha256 = Some("cafebabe".into());
        timer.trace.session_id = Some(9);
        timer.trace.wake_engine = Some("whisper_wake".into());
        timer.trace.wake_phrase_id = Some("hey_quack".into());
        timer.trace.wake_score = Some(2.35);
        timer.trace.wake_threshold = Some(1.50);
        timer.trace.wake_mode = Some("wake".into());
        timer.trace.wake_feedback = Some(WakeFeedbackKind::Confirmed);
        timer.trace.self_echo_ratio = Some(0.12);
        timer.trace.duplicate_tts_phrase = true;
        timer.trace.input_transcript_class = Some(TranscriptClass::He);
        timer.trace.output_transcript_class = Some(TranscriptClass::Mixed);
        timer.trace.saw_input_transcript = true;
        timer.trace.turn_complete_seen = true;
        timer.trace.wedged_resume_triggered = true;
        timer.trace.barge_in_source = BargeInSource::LocalVad;
        timer.trace.local_barge_in_retracted = true;
        timer.trace.aec_erle_db = Some(18.5);
        timer.trace.mic_snr_db = Some(14.2);

        let finished = timer.finish("interrupted");
        let serialized = serde_json::to_value(&finished).unwrap();
        assert_eq!(serialized["git_sha"], "abc123456789");
        assert_eq!(serialized["wake_feedback"], "confirmed");
        assert_eq!(serialized["input_transcript_class"], "he");
        assert_eq!(serialized["output_transcript_class"], "mixed");
        assert_eq!(serialized["barge_in_source"], "local_vad");
        assert_eq!(serialized["duplicate_tts_phrase"], true);
        assert_eq!(serialized["saw_input_transcript"], true);
        assert_eq!(serialized["turn_complete_seen"], true);
        assert_eq!(serialized["wedged_resume_triggered"], true);
        assert_eq!(serialized["local_barge_in_retracted"], true);

        let roundtripped: TurnTrace = serde_json::from_value(serialized).unwrap();
        assert_eq!(roundtripped.git_sha.as_deref(), Some("abc123456789"));
        assert_eq!(roundtripped.wake_pack_sha256.as_deref(), Some("deadbeef"));
        assert_eq!(roundtripped.session_id, Some(9));
        assert_eq!(roundtripped.wake_feedback, Some(WakeFeedbackKind::Confirmed));
        assert_eq!(roundtripped.input_transcript_class, Some(TranscriptClass::He));
        assert_eq!(roundtripped.output_transcript_class, Some(TranscriptClass::Mixed));
        assert_eq!(roundtripped.barge_in_source, BargeInSource::LocalVad);
        assert!(roundtripped.duplicate_tts_phrase);
        assert!(roundtripped.saw_input_transcript);
        assert!(roundtripped.turn_complete_seen);
        assert!(roundtripped.wedged_resume_triggered);
        assert!(roundtripped.local_barge_in_retracted);
        assert!((roundtripped.aec_erle_db.unwrap() - 18.5).abs() < 1e-5);
        assert!((roundtripped.mic_snr_db.unwrap() - 14.2).abs() < 1e-5);
    }

    #[test]
    fn wake_telemetry_store_persists_0600_rotates_daily_and_merges_without_duplicates() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(WAKE_TELEMETRY_FILE);
        let today = Utc::now().date_naive();
        let now = today.and_hms_opt(12, 0, 0).unwrap().and_utc();
        let old_path = rotated_jsonl_path(&path, today - Duration::days(10));
        let mut stale_ev = WakeTelemetryEvent::new("wake_rollup");
        stale_ev.recorded_at = now - Duration::days(10);
        append_jsonl_0600(&old_path, &[&stale_ev]).unwrap();

        let store = WakeTelemetryStore::open_jsonl(&path, 3);
        assert!(!old_path.exists(), "wake telemetry files > 7 days old must be pruned");

        for idx in 0..5u32 {
            let mut ev = WakeTelemetryEvent::new("wake_detected");
            ev.recorded_at = now + Duration::milliseconds(idx as i64);
            ev.wake_engine = Some("whisper_wake".into());
            ev.wake_phrase_id = Some("hey_quack".into());
            ev.wake_mode = Some("wake".into());
            ev.score = Some(1.6 + idx as f32 * 0.1);
            ev.threshold = Some(1.5);
            ev.feedback = Some(WakeFeedbackKind::Confirmed);
            store.push(ev);
        }

        let mut rollup = WakeTelemetryEvent::new("wake_rollup");
        rollup.recorded_at = now + Duration::milliseconds(10);
        rollup.evals_per_min = Some(120.0);
        rollup.eval_duty_pct = Some(14.5);
        rollup.adapt_pos = Some(12);
        rollup.adapt_fp = Some(1);
        rollup.adapt_max_neg_margin = Some(0.32);
        store.push(rollup);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "wake-telemetry.jsonl must be 0600");
            let rot_path = rotated_jsonl_path(&path, today);
            let rot_mode = std::fs::metadata(&rot_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(rot_mode, 0o600, "wake-telemetry-YYYY-MM-DD.jsonl must be 0600");
        }

        // Active ring keeps only latest 3 events, while rotated merge recovers all 6 cleanly.
        assert_eq!(WakeTelemetryStore::load_jsonl(&path, 0).unwrap().len(), 3);
        let merged = WakeTelemetryStore::load_jsonl_with_rotated(&path, None, 0).unwrap();
        assert_eq!(merged.len(), 6);
        assert_eq!(merged.last().unwrap().kind, "wake_rollup");
        assert_eq!(merged.last().unwrap().eval_duty_pct, Some(14.5));
        assert_eq!(merged.last().unwrap().adapt_max_neg_margin, Some(0.32));
    }

    #[test]
    fn spatial_hooks_track_turn_window_diagnostics_and_legacy_jsonl() {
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
        //    and live counters.aec_active.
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
                    acoustics: None,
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
                    acoustics: Some(AcousticLevels {
                        capture_clip_samples: [6,0], processed_clip_samples: 4,
                        peak_imbalance_db: 15.0, ..Default::default()
                    }),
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
        let serialized = serde_json::to_value(sp).unwrap();
        assert_eq!(serialized["acoustics"]["capture_clip_samples"], serde_json::json!([6,0]));
        assert_eq!(serialized["acoustics"]["processed_clip_samples"], 4);
        assert_eq!(serialized["acoustics"]["peak_imbalance_db"], 15.0);
        assert!(serde_json::to_value(legacy_sp).unwrap().get("acoustics").is_none());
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
                    acoustics: None,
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

    #[test]
    fn resumed_speech_discards_provisional_endpoint_and_drag() {
        let mut timer = ActiveTurnTimer::start(1, 1);
        timer.mark_local_vad_eos_ms(0);
        timer.mark_server_vad_eos();
        assert_eq!(timer.trace.end_of_speech_ms, timer.trace.server_vad_eos_ms);
        assert!(timer.trace.eos_drag_ms.is_some());
        timer.retract_provisional_eos();
        assert_eq!(timer.trace.end_of_speech_ms, None);
        assert_eq!(timer.trace.server_vad_eos_ms, None);
        assert_eq!(timer.trace.eos_drag_ms, None);
        timer.mark_server_vad_eos();
        assert!(timer.trace.end_of_speech_ms.is_some());
    }

    #[test]
    fn local_vad_eos_computes_eos_drag_and_deserializes_legacy_traces_and_wake_events() {
        let mut timer = ActiveTurnTimer::start(77, 1);
        timer.mark_local_vad_eos_ms(1_200);
        assert_eq!(timer.trace.local_vad_eos_ms, Some(1_200));
        assert_eq!(timer.trace.eos_drag_ms, None);

        // Simulate server EOS arriving after local VAD EOS.
        timer.trace.end_of_speech_ms = Some(1_950);
        timer.mark_local_vad_eos_ms(1_200);
        assert_eq!(timer.trace.eos_drag_ms, Some(750));

        // Prefer the wire endpoint even when a later response also marks EOS.
        timer.trace.server_vad_eos_ms = Some(1_400);
        timer.mark_local_vad_eos_ms(1_200);
        assert_eq!(timer.trace.eos_drag_ms, Some(200));

        // Saturation when the local marker is later than the endpoint never underflows.
        timer.mark_local_vad_eos_ms(2_100);
        assert_eq!(timer.trace.eos_drag_ms, Some(0));

        let trace = timer.finish("ok");
        let mut val = serde_json::to_value(&trace).unwrap();
        assert_eq!(val["local_vad_eos_ms"], 2_100);
        assert_eq!(val["eos_drag_ms"], 0);
        assert_eq!(val["server_vad_eos_ms"], 1_400);
        val.as_object_mut().unwrap().remove("server_vad_eos_ms");
        val.as_object_mut().unwrap().remove("local_vad_eos_ms");
        val.as_object_mut().unwrap().remove("eos_drag_ms");
        let legacy: TurnTrace = serde_json::from_value(val).unwrap();
        assert_eq!(legacy.local_vad_eos_ms, None);
        assert_eq!(legacy.server_vad_eos_ms, None);
        assert_eq!(legacy.eos_drag_ms, None);

        // WakeTelemetryEvent eval_total_cpu_pct round-trips and remains optional for legacy logs.
        let mut wake = WakeTelemetryEvent::new("wake_rollup");
        wake.eval_total_cpu_pct = Some(18.4);
        let mut wake_val = serde_json::to_value(&wake).unwrap();
        assert_eq!(wake_val["eval_total_cpu_pct"].as_f64().unwrap() as f32, 18.4);
        wake_val.as_object_mut().unwrap().remove("eval_total_cpu_pct");
        let legacy_wake: WakeTelemetryEvent = serde_json::from_value(wake_val).unwrap();
        assert_eq!(legacy_wake.eval_total_cpu_pct, None);
    }

    #[test]
    fn barge_in_vad_telemetry_omits_when_none_and_roundtrips_with_legacy_jsonl() {
        // 1. Quiet/non-playback turn omits `barge_in_vad` completely (0 extra bytes).
        let quiet = ActiveTurnTimer::start(41, 1).finish("ok");
        assert!(quiet.barge_in_vad.is_none());
        let quiet_json = serde_json::to_value(&quiet).unwrap();
        assert!(
            quiet_json.get("barge_in_vad").is_none(),
            "barge_in_vad must be omitted from JSON when None"
        );

        // 2. Legacy JSONL line lacking `barge_in_vad` deserializes cleanly to None.
        let dir = tempdir().unwrap();
        let path = dir.path().join(VOICE_TRACES_FILE);
        std::fs::write(&path, format!("{}\n", serde_json::to_string(&quiet_json).unwrap()))
            .unwrap();
        let loaded = TraceStore::load_jsonl(&path, 8).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].barge_in_vad, None);

        // 3. Populated BargeInVadTelemetry accumulates finite values, ignores NaN/Inf,
        //    and round-trips losslessly through JSONL.
        let mut vad = BargeInVadTelemetry::default();
        assert!(!vad.has_window_activity());
        vad.record_grace_blocked(20);
        vad.record_grace_blocked(20);
        vad.record_armed_frame(20, Some(-31.5), Some(-30.0), 0.72, 0, false);
        vad.record_armed_frame(20, Some(f32::NAN), Some(f32::INFINITY), f32::NAN, 0, false);
        vad.record_armed_frame(20, Some(-22.0), Some(-26.0), 0.94, 240, true);
        assert!(vad.has_window_activity());
        assert_eq!(vad.grace_blocked_ms, 40);
        assert_eq!(vad.armed_ms, 60);
        assert!((vad.peak_rms_dbfs.unwrap() - (-22.0)).abs() < 1e-5);
        assert!((vad.min_threshold_dbfs.unwrap() - (-30.0)).abs() < 1e-5);
        assert!((vad.max_threshold_dbfs.unwrap() - (-26.0)).abs() < 1e-5);
        assert!((vad.peak_prob.unwrap() - 0.94).abs() < 1e-5);
        assert_eq!(vad.max_streak_ms, 240);
        assert!(vad.triggered);

        let mut timer = ActiveTurnTimer::start(42, 2);
        timer.trace.barge_in_vad = Some(vad.clone());
        let finished = timer.finish("interrupted");
        let serialized = serde_json::to_string(&finished).unwrap();
        let roundtripped: TurnTrace = serde_json::from_str(&serialized).unwrap();
        assert_eq!(roundtripped.barge_in_vad, Some(vad));

        // 4. Playback-tail merge updates the active ring AND survives ring eviction in the
        //    rotated daily archive without producing duplicate rows.
        let hist_dir = tempdir().unwrap();
        let hist_path = hist_dir.path().join(VOICE_TRACES_FILE);
        let store = TraceStore::open_jsonl(&hist_path, 1);
        let initial = ActiveTurnTimer::start(99, 3).finish("ok");
        let key = initial.key();
        store.push(initial);
        store.flush_sync();

        let mut tail = BargeInVadTelemetry::default();
        tail.record_grace_blocked(100);
        tail.record_armed_frame(20, Some(-24.0), Some(-30.0), 0.91, 240, true);
        assert!(!store.merge_playback_tail(key, None, false, Some(f32::NAN)));
        assert!(store.merge_playback_tail(key, None, false, Some(11.97)));
        assert_eq!(store.recent(1)[0].barge_in_vad, None);
        assert!(!store.merge_playback_tail(key, None, false, Some(7.0)));
        store.flush_sync();
        let saved = TraceStore::load_jsonl_with_rotated(&hist_path, None, 8).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(
            saved[0].aec_erle_db,
            Some(11.97),
            "an ERLE-only update must survive rotation"
        );
        assert!(store.merge_playback_tail(key, Some(tail.clone()), true, Some(9.0)));
        store.flush_sync();

        let recent = store.recent(4);
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].barge_in_vad, Some(tail.clone()));

        // Push a second turn to evict turn 99 from the capacity-1 ring.
        store.push(ActiveTurnTimer::start(100, 4).finish("ok"));
        store.flush_sync();
        assert_eq!(store.recent(4).len(), 1);
        assert_eq!(store.recent(4)[0].turn_id, 100);

        let history = TraceStore::load_jsonl_with_rotated(&hist_path, None, 8).unwrap();
        assert_eq!(history.len(), 2, "deduplicated history must keep both turns without duplicates");
        let evicted = history.iter().find(|t| t.turn_id == 99).expect("turn 99 in archive");
        assert_eq!(evicted.aec_erle_db, Some(11.97));
        assert!(!store.merge_playback_tail(key, None, false, Some(6.0)));
        assert_eq!(store.recent(1)[0].aec_erle_db, None);
        assert_eq!(
            evicted.barge_in_vad,
            Some(tail),
            "archived playback-tail telemetry must survive ring eviction"
        );
    }

    #[test]
    fn sound_pack_local_vad_barge_in_tags_only_recent_sound_play_turn() {
        let store = TraceStore::new(8);
        let mut non_sound = ActiveTurnTimer::start(1, 1);
        non_sound.trace.tools.push(ToolTraceEntry {
            tool: "clock.now".into(),
            principal: "family_voice".into(),
            action_summary: None,
            status: Some("ok".into()),
            error_code: None,
            started_ms: 100,
            duration_ms: 5,
            ok: true,
        });
        store.push(non_sound.finish("ok"));
        assert!(
            !store.record_sound_pack_local_vad_barge_in(),
            "negative control: non-sound turns must not be tagged"
        );

        let mut sound_turn = ActiveTurnTimer::start(2, 2);
        sound_turn.trace.tools.push(ToolTraceEntry {
            tool: "sounds.play".into(),
            principal: "family_voice".into(),
            action_summary: Some("play".into()),
            status: Some("playing".into()),
            error_code: None,
            started_ms: 500,
            duration_ms: 40,
            ok: true,
        });
        store.push(sound_turn.finish("ok"));
        assert!(store.record_sound_pack_local_vad_barge_in());
        let recent = store.recent(2);
        assert!(recent.iter().find(|t| t.turn_id == 2).unwrap().sound_pack_barge_in);
        assert!(!recent.iter().find(|t| t.turn_id == 1).unwrap().sound_pack_barge_in);
        // Second call does not double-tag an already-tagged turn or walk onto an older turn.
        assert!(!store.record_sound_pack_local_vad_barge_in());

        // Normalized production miss/creation/superseded statuses must NEVER be tagged.
        for (idx, miss_status) in [
            "cache-miss",
            "ambiguous-miss",
            "creating-different",
            "needs-create",
            "superseded",
            "ok",
        ]
        .into_iter()
        .enumerate()
        {
            let tid = 3 + idx as u64;
            let mut miss_turn = ActiveTurnTimer::start(tid, tid);
            miss_turn.trace.tools.push(ToolTraceEntry {
                tool: "sounds.play".into(),
                principal: "family_voice".into(),
                action_summary: Some("play".into()),
                status: Some(miss_status.into()),
                error_code: None,
                started_ms: 500,
                duration_ms: 40,
                ok: true,
            });
            store.push(miss_turn.finish("ok"));
            assert!(
                !store.record_sound_pack_local_vad_barge_in(),
                "non-playback status {miss_status} must not be tagged as a Sound Pack barge-in"
            );
        }

        // Replay and alternate-take playback statuses ARE allowlisted.
        for (idx, (tool_name, ok_status)) in [
            ("sounds.replay", "replaying"),
            ("sounds.different", "playing-alternate"),
        ]
        .into_iter()
        .enumerate()
        {
            let tid = 20 + idx as u64;
            let mut alt_turn = ActiveTurnTimer::start(tid, tid);
            alt_turn.trace.tools.push(ToolTraceEntry {
                tool: tool_name.into(),
                principal: "family_voice".into(),
                action_summary: Some("play".into()),
                status: Some(ok_status.into()),
                error_code: None,
                started_ms: 500,
                duration_ms: 40,
                ok: true,
            });
            store.push(alt_turn.finish("ok"));
            assert!(
                store.record_sound_pack_local_vad_barge_in(),
                "allowlisted playback status {ok_status} must be tagged"
            );
        }
    }

    #[test]
    fn sound_pack_barge_in_survives_flush_rotation_dedup_and_ring_eviction() {
        let dir = tempdir().unwrap();
        let hist_path = dir.path().join("voice-traces.jsonl");
        let store = TraceStore::open_jsonl(&hist_path, 1);

        let mut sound_turn = ActiveTurnTimer::start(77, 1);
        sound_turn.trace.tools.push(ToolTraceEntry {
            tool: "sounds.play".into(),
            principal: "family_voice".into(),
            action_summary: Some("play".into()),
            status: Some("playing".into()),
            error_code: None,
            started_ms: 300,
            duration_ms: 50,
            ok: true,
        });
        store.push(sound_turn.finish("ok"));
        // Initial flush writes `sound_pack_barge_in = false` to both active & rotated JSONL.
        store.flush_sync();

        // Interruption arrives after turn completion and appends the updated snapshot.
        assert!(store.record_sound_pack_local_vad_barge_in());
        store.flush_sync();

        // Evict turn 77 from the capacity-1 ring and verify rotated reload keeps `true`.
        store.push(ActiveTurnTimer::start(78, 2).finish("ok"));
        store.flush_sync();

        let reloaded = TraceStore::load_jsonl_with_rotated(&hist_path, None, 8).unwrap();
        assert_eq!(reloaded.len(), 2);
        let turn77 = reloaded.iter().find(|t| t.turn_id == 77).expect("turn 77");
        assert!(
            turn77.sound_pack_barge_in,
            "deduplicated rotated reload must preserve sound_pack_barge_in=true"
        );
        let turn78 = reloaded.iter().find(|t| t.turn_id == 78).expect("turn 78");
        assert!(!turn78.sound_pack_barge_in);
    }
}
