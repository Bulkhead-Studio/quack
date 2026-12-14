// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Bounded, zero-PII, secret-scrubbed device log store (`device-logs.jsonl` + 7-day daily
//! rotation) and unified log/trace/wake query engine for Owner diagnostics (`GET /api/logs`).
//!
//! INVARIANT: Logging from real-time audio/UI threads MUST never block on disk I/O; persistence
//! runs asynchronously over a bounded `SyncSender` channel with `try_send`.
//! INVARIANT: Secrets (Bearer tokens, API keys, JWTs, credentials) are scrubbed before storage
//! and before serving over HTTP.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration as StdDuration, Instant};

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::trace::{
    DEFAULT_TRACE_RETENTION_DAYS, TraceStore, TurnTrace, VOICE_TRACES_FILE, WAKE_TELEMETRY_FILE,
    WakeFeedbackKind, WakeTelemetryEvent, WakeTelemetryStore, build_git_sha,
};

/// Active bounded JSONL ring filename inside `<state_dir>`.
pub const DEVICE_LOGS_FILE: &str = "device-logs.jsonl";

/// Maximum bounded entries retained in active `device-logs.jsonl` and in memory.
pub const DEFAULT_DEVICE_LOG_CAPACITY: usize = 2_000;

/// Safety cap on a single daily rotated `device-logs-YYYY-MM-DD.jsonl` file.
const MAX_DAILY_LOG_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum characters preserved per log message.
const MAX_LOG_MESSAGE_CHARS: usize = 1_024;

/// Maximum characters preserved per structured field value.
const MAX_LOG_FIELD_CHARS: usize = 512;

/// Bounded async channel depth between caller threads (including SCHED_FIFO audio) and disk writer.
const WRITER_QUEUE_CAPACITY: usize = 512;

/// Minimum interval between full atomic rewrites of active `device-logs.jsonl` during bursts.
const MIN_FLUSH_INTERVAL: StdDuration = StdDuration::from_secs(1);

/// Maximum per-line byte budget when streaming JSONL log files.
const MAX_JSONL_LINE_BYTES: usize = 64 * 1024;

/// Maximum recursion depth when scrubbing nested JSON log fields.
const MAX_SCRUB_DEPTH: usize = 16;

/// Normalized log severity shared across daemon logs, voice traces, and wake telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogSeverity {
    Error,
    Warn,
    Info,
    Debug,
}

impl LogSeverity {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "error" | "err" | "critical" | "fatal" => Some(Self::Error),
            "warn" | "warning" => Some(Self::Warn),
            "info" | "notice" => Some(Self::Info),
            "debug" | "trace" => Some(Self::Debug),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
        }
    }
}

/// Unified diagnostics stream type (`log`, `trace`, `wake`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogEntryType {
    Log,
    Trace,
    Wake,
}

impl LogEntryType {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "log" | "logs" | "daemon" | "system" => Some(Self::Log),
            "trace" | "traces" | "voice" => Some(Self::Trace),
            "wake" | "wakes" | "wake_telemetry" => Some(Self::Wake),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Log => "log",
            Self::Trace => "trace",
            Self::Wake => "wake",
        }
    }
}

/// Timeframe window accepted by `GET /api/logs?timeframe=...`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogTimeframe {
    Min15,
    Hour1,
    Hour6,
    #[default]
    Hour24,
    Days7,
    All,
}

impl LogTimeframe {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "15m" | "15min" | "min15" => Some(Self::Min15),
            "1h" | "60m" | "hour1" => Some(Self::Hour1),
            "6h" | "hour6" => Some(Self::Hour6),
            "24h" | "1d" | "day" | "hour24" => Some(Self::Hour24),
            "7d" | "week" | "days7" => Some(Self::Days7),
            "all" | "any" => Some(Self::All),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Min15 => "15m",
            Self::Hour1 => "1h",
            Self::Hour6 => "6h",
            Self::Hour24 => "24h",
            Self::Days7 => "7d",
            Self::All => "all",
        }
    }

    pub fn cutoff(self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match self {
            Self::Min15 => Some(now - Duration::minutes(15)),
            Self::Hour1 => Some(now - Duration::hours(1)),
            Self::Hour6 => Some(now - Duration::hours(6)),
            Self::Hour24 => Some(now - Duration::hours(24)),
            Self::Days7 => Some(now - Duration::days(7)),
            Self::All => None,
        }
    }
}

/// Persisted zero-PII structured daemon log record (`device-logs.jsonl`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DeviceLogRecord {
    pub recorded_at: DateTime<Utc>,
    pub severity: LogSeverity,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    #[serde(default = "default_category")]
    pub category: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_sha: Option<String>,
}

fn default_category() -> String {
    "system".to_string()
}

/// Unified diagnostics list row + detail payload returned by `GET /api/logs`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UnifiedLogItem {
    pub id: String,
    pub timestamp: DateTime<Utc>,
    pub severity: LogSeverity,
    #[serde(rename = "type")]
    pub entry_type: LogEntryType,
    pub category: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    pub title: String,
    pub summary: String,
    pub target: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub details: BTreeMap<String, Value>,
}

/// Filter parameters for [`query_device_logs`].
#[derive(Debug, Clone, Default)]
pub struct DeviceLogsQuery {
    pub severities: Vec<LogSeverity>,
    pub types: Vec<LogEntryType>,
    pub timeframe: LogTimeframe,
    pub search: Option<String>,
    pub limit: usize,
}

impl DeviceLogsQuery {
    pub fn effective_limit(&self) -> usize {
        if self.limit == 0 {
            200
        } else {
            self.limit.clamp(1, 500)
        }
    }
}

/// Counts within the active timeframe (and search text), computed prior to severity/type narrowing.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceLogsCounts {
    pub by_severity: BTreeMap<String, usize>,
    pub by_type: BTreeMap<String, usize>,
}

/// Response payload returned by `GET /api/logs`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DeviceLogsResponse {
    pub generated_at: DateTime<Utc>,
    pub unit_name: String,
    pub git_sha: String,
    pub timeframe: String,
    pub total_matched: usize,
    pub truncated: bool,
    pub counts: DeviceLogsCounts,
    pub items: Vec<UnifiedLogItem>,
}

/// High-frequency `info`/`debug` events skipped from the persisted diagnostic ring so 2,000 rows
/// preserve days of actionable history. Warnings and errors are NEVER dropped.
const NOISY_INFO_EVENTS: &[&str] = &[
    "spatial_telemetry",
    "screensaver_slide_decoded",
    "screensaver_slide_ready",
    "screensaver_motion_state",
    "screen_stats",
    "auto_brightness",
    "backlight",
    "dial_ssdp_msearch",
    "dial_http_request",
    "stats",
    "whisper_wake_near_miss",
    "wake_rollup",
    "airplay_latency",
];

/// Read-only Companion polling tools skipped at `info` level (mutations and warnings remain kept).
const NOISY_POLL_TOOLS: &[&str] = &[
    "tool.name=device.status",
    "tool.name=settings.get",
    "tool.name=focus.get",
    "tool.name=screensaver.status",
    "tool.name=timer.list",
    "tool.name=music.status",
    "tool.name=wake.list",
];

/// Returns `true` when a runtime `log`/`tracing` record should be captured into `DeviceLogStore`.
/// Warnings and errors are ALWAYS captured regardless of event/target.
pub fn should_capture_runtime_log(
    severity: LogSeverity,
    target: &str,
    event: Option<&str>,
    message: &str,
) -> bool {
    if matches!(severity, LogSeverity::Error | LogSeverity::Warn) {
        return true;
    }
    if let Some(ev) = event
        && NOISY_INFO_EVENTS.contains(&ev)
    {
        return false;
    }
    if target == "adk_tool::function_tool"
        && NOISY_POLL_TOOLS.iter().any(|needle| message.contains(needle))
    {
        return false;
    }
    if target.starts_with("hyper") || target.starts_with("h2") || target.starts_with("rustls") {
        return false;
    }
    true
}

/// Classifies a daemon log record into a short UI subsystem category.
pub fn classify_log_category(target: &str, event: Option<&str>) -> String {
    let ev = event.unwrap_or("").to_ascii_lowercase();
    let tgt = target.to_ascii_lowercase();
    if ev.contains("wake") || tgt.contains("wakeword") || tgt.contains("wake_thread") {
        return "wake".to_string();
    }
    if ev.contains("voice")
        || tgt.contains("voice")
        || tgt.contains("quack_bridge::voice")
        || ev.contains("barge_in")
    {
        return "voice".to_string();
    }
    if ev.contains("ai_")
        || ev.contains("api_usage")
        || tgt.contains("ai_config")
        || tgt.contains("ai_auth")
        || tgt.contains("codex_auth")
        || tgt.contains("xai_auth")
        || tgt.contains("system2")
        || tgt.contains("api_usage")
    {
        return "ai".to_string();
    }
    if ev.contains("audio") || ev.contains("spatial") || ev.contains("volume") || tgt.starts_with("audio") {
        return "audio".to_string();
    }
    if ev.contains("ha_") || tgt.contains("::ha") || tgt.contains("home_ha") {
        return "home".to_string();
    }
    if ev.contains("airplay")
        || ev.contains("youtube")
        || ev.contains("music")
        || ev.contains("lyrics")
        || ev.contains("sound")
        || tgt.contains("media")
        || tgt.contains("airplay")
        || tgt.contains("music")
        || tgt.contains("youtube")
    {
        return "media".to_string();
    }
    if ev.contains("flock") || ev.contains("link_") || tgt.contains("family_link") {
        return "flock".to_string();
    }
    if tgt.contains("companion") {
        return "companion".to_string();
    }
    "system".to_string()
}

fn is_sensitive_field_key(key: &str) -> bool {
    let norm = key.trim().to_ascii_lowercase().replace('-', "_");
    [
        "secret",
        "token",
        "password",
        "passwd",
        "api_key",
        "apikey",
        "credential",
        "authorization",
        "cookie",
        "private_key",
        "recovery_key",
        "jwt",
        "session_id_raw",
        "access_key",
    ]
    .iter()
    .any(|needle| norm.contains(needle))
}

fn is_sensitive_query_key(key: &str) -> bool {
    let norm = key.trim().to_ascii_lowercase().replace('-', "_");
    is_sensitive_field_key(&norm)
        || matches!(
            norm.as_str(),
            "key" | "sig" | "signature" | "auth" | "pass" | "pwd" | "code"
        )
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut iter = s.chars();
    let collected: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

/// Scrubs JSON-style `"sensitive_key": "value"` pairs (including `"authorization":"Bearer ..."`
/// and hyphenated keys such as `"x-api-key"` / `"x-goog-api-key"`).
fn scrub_json_sensitive_kv(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;

    while i < len {
        if bytes[i] != b'"' {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        // Parse quoted string starting at `i`.
        let key_start = i + 1;
        let mut j = key_start;
        let mut escaped = false;
        while j < len {
            if escaped {
                escaped = false;
                j += 1;
            } else if bytes[j] == b'\\' {
                escaped = true;
                j += 1;
            } else if bytes[j] == b'"' {
                break;
            } else {
                j += 1;
            }
        }
        if j >= len {
            out.push_str(&input[i..]);
            break;
        }
        let key_str = &input[key_start..j];
        let after_key_quote = j + 1;

        // Check for optional whitespace + `:` + optional whitespace + `"`.
        let mut k = after_key_quote;
        while k < len && bytes[k].is_ascii_whitespace() {
            k += 1;
        }
        if k < len && bytes[k] == b':' {
            k += 1;
            while k < len && bytes[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < len && bytes[k] == b'"' {
                let val_start = k + 1;
                let mut v_end = val_start;
                let mut v_esc = false;
                while v_end < len {
                    if v_esc {
                        v_esc = false;
                        v_end += 1;
                    } else if bytes[v_end] == b'\\' {
                        v_esc = true;
                        v_end += 1;
                    } else if bytes[v_end] == b'"' {
                        break;
                    } else {
                        v_end += 1;
                    }
                }
                if v_end < len {
                    let val_str = &input[val_start..v_end];
                    if is_sensitive_field_key(key_str) || looks_like_secret_token(val_str) {
                        out.push_str(&input[i..=k]);
                        out.push_str("[REDACTED]\"");
                        i = v_end + 1;
                        continue;
                    }
                }
            }
        }

        out.push_str(&input[i..after_key_quote]);
        i = after_key_quote;
    }

    out
}

/// Scrubs URL userinfo (`scheme://user:pass@host`) and sensitive query parameters
/// (`?alt=json&key=...&token=...&access_token=...`) inside a single whitespace-delimited token.
fn scrub_url_token(tok: &str) -> Option<String> {
    let scheme_sep = tok.find("://")?;
    let mut scheme_start = scheme_sep;
    while scheme_start > 0 {
        let b = tok.as_bytes()[scheme_start - 1];
        if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.') {
            scheme_start -= 1;
        } else {
            break;
        }
    }
    let scheme = &tok[scheme_start..scheme_sep];
    if scheme.is_empty() {
        return None;
    }

    let prefix = &tok[..scheme_start];
    let rest = &tok[scheme_start..];
    let trimmed_url = rest.trim_end_matches(|c: char| {
        matches!(c, '"' | '\'' | ')' | ']' | '}' | ',' | ';' | '>')
    });
    let suffix = &rest[trimmed_url.len()..];

    let after_sep_idx = (scheme_sep - scheme_start) + 3;
    let mut url_out = String::with_capacity(trimmed_url.len());
    url_out.push_str(&trimmed_url[..after_sep_idx]);
    let after_sep = &trimmed_url[after_sep_idx..];

    // 1. Scrub userinfo before the first `/`, `?`, or `#`.
    let auth_end = after_sep
        .find(['/', '?', '#'])
        .unwrap_or(after_sep.len());
    let authority = &after_sep[..auth_end];
    let path_and_query = &after_sep[auth_end..];
    if let Some(at_pos) = authority.rfind('@') {
        url_out.push_str("[REDACTED]@");
        url_out.push_str(&authority[at_pos + 1..]);
    } else {
        url_out.push_str(authority);
    }

    // 2. Scrub sensitive query parameters while preserving non-sensitive params (e.g. `alt=json`).
    if let Some(q_pos) = path_and_query.find('?') {
        url_out.push_str(&path_and_query[..=q_pos]);
        let after_q = &path_and_query[q_pos + 1..];
        let (query_part, frag_part) = match after_q.find('#') {
            Some(f_pos) => (&after_q[..f_pos], &after_q[f_pos..]),
            None => (after_q, ""),
        };
        for (idx, pair) in query_part.split('&').enumerate() {
            if idx > 0 {
                url_out.push('&');
            }
            if let Some((k, v)) = pair.split_once('=')
                && !v.is_empty()
                && (is_sensitive_query_key(k) || looks_like_secret_token(v))
            {
                url_out.push_str(k);
                url_out.push_str("=[REDACTED]");
            } else {
                url_out.push_str(pair);
            }
        }
        url_out.push_str(frag_part);
    } else {
        url_out.push_str(path_and_query);
    }

    Some(format!("{prefix}{url_out}{suffix}"))
}

fn redact_preserving_trailing_delims(tok: &str) -> String {
    let trimmed = tok.trim_end_matches(|c: char| {
        matches!(c, '"' | '\'' | ')' | ']' | '}' | ',' | ';')
    });
    let suffix = &tok[trimmed.len()..];
    format!("[REDACTED]{suffix}")
}

/// Scrubs credentials, bearer tokens, JWTs, API keys, URL userinfo, sensitive query strings,
/// quoted Bearer values, JSON authorization fields, and sensitive `key=value` assignments from
/// free-form log text before persistence or API delivery.
pub fn scrub_log_text(input: &str) -> String {
    let json_scrubbed = scrub_json_sensitive_kv(input);
    let mut out = String::with_capacity(json_scrubbed.len().min(MAX_LOG_MESSAGE_CHARS));
    let mut parts = json_scrubbed.split_whitespace().peekable();
    let mut redact_next = false;

    while let Some(tok) = parts.next() {
        if !out.is_empty() {
            out.push(' ');
        }
        let bare_auth = tok
            .trim_matches(|c: char| {
                matches!(c, '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';')
            })
            .to_ascii_lowercase();
        if bare_auth == "bearer"
            || bare_auth == "basic"
            || (redact_next && matches!(bare_auth.as_str(), "token" | "digest"))
        {
            out.push_str(tok);
            redact_next = true;
            continue;
        }
        if redact_next {
            out.push_str(&redact_preserving_trailing_delims(tok));
            redact_next = false;
            continue;
        }
        if let Some(url_clean) = scrub_url_token(tok) {
            out.push_str(&url_clean);
            continue;
        }
        if let Some((lhs, rhs)) = tok.split_once('=')
            && !rhs.is_empty()
            && (is_sensitive_field_key(lhs) || looks_like_secret_token(rhs))
        {
            out.push_str(lhs);
            out.push('=');
            out.push_str(&redact_preserving_trailing_delims(rhs));
            continue;
        }
        if let Some((lhs, rhs)) = tok.split_once(':')
            && !tok.contains("://")
            && !tok.starts_with('{')
        {
            if rhs.is_empty() && is_sensitive_field_key(lhs) {
                out.push_str(tok);
                redact_next = true;
                continue;
            }
            if !rhs.is_empty() && (is_sensitive_field_key(lhs) || looks_like_secret_token(rhs)) {
                out.push_str(lhs);
                out.push(':');
                out.push_str(&redact_preserving_trailing_delims(rhs));
                continue;
            }
        }
        if looks_like_secret_token(tok) {
            out.push_str(&redact_preserving_trailing_delims(tok));
            continue;
        }
        out.push_str(tok);
    }

    truncate_chars(&out, MAX_LOG_MESSAGE_CHARS)
}

fn looks_like_secret_token(raw: &str) -> bool {
    let trimmed = raw.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | ')' | '(' | '[' | ']' | '{' | '}'));
    if trimmed.len() < 12 {
        return false;
    }
    const SECRET_PREFIXES: &[&str] = &[
        "sk-",
        "sk_",
        "aiza",
        "xai-",
        "orin_",
        "ghp_",
        "gho_",
        "github_pat_",
        "qk_",
        "eyj",
    ];
    let lower = trimmed.to_ascii_lowercase();
    if SECRET_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return true;
    }
    false
}

fn scrub_log_value_depth(val: Value, depth: usize) -> Value {
    if depth >= MAX_SCRUB_DEPTH {
        return Value::String("[REDACTED]".to_string());
    }
    match val {
        Value::String(s) => Value::String(truncate_chars(&scrub_log_text(&s), MAX_LOG_FIELD_CHARS)),
        Value::Array(arr) => Value::Array(
            arr.into_iter()
                .map(|v| scrub_log_value_depth(v, depth + 1))
                .collect(),
        ),
        Value::Object(map) => {
            let mut clean = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                if is_sensitive_field_key(&k) {
                    clean.insert(k, Value::String("[REDACTED]".to_string()));
                } else {
                    clean.insert(k, scrub_log_value_depth(v, depth + 1));
                }
            }
            Value::Object(clean)
        }
        other => other,
    }
}

/// Recursively scrubs a JSON [`Value`] (objects, arrays, and strings) before storage or API output.
pub fn scrub_log_value(val: Value) -> Value {
    scrub_log_value_depth(val, 0)
}

/// Recursively scrubs a structured KV field map before storage or API response.
pub fn scrub_log_fields(raw: BTreeMap<String, Value>) -> BTreeMap<String, Value> {
    let mut clean = BTreeMap::new();
    for (k, v) in raw {
        if is_sensitive_field_key(&k) {
            clean.insert(k, Value::String("[REDACTED]".to_string()));
            continue;
        }
        clean.insert(k, scrub_log_value(v));
    }
    clean
}

enum PersistCmd {
    Write(DeviceLogRecord),
    Flush(SyncSender<()>),
}

/// Bounded in-memory + `0600` daily-rotated JSONL log ring.
pub struct DeviceLogStore {
    jsonl_path: Option<PathBuf>,
    capacity: usize,
    ring: Arc<Mutex<VecDeque<DeviceLogRecord>>>,
    persist_tx: Option<SyncSender<PersistCmd>>,
    total_records: AtomicU64,
    flush_count: Arc<AtomicU64>,
}

impl DeviceLogStore {
    /// Creates an in-memory-only log ring (used in tests or ephemeral contexts).
    pub fn new(capacity: usize) -> Self {
        Self {
            jsonl_path: None,
            capacity: capacity.max(16),
            ring: Arc::new(Mutex::new(VecDeque::with_capacity(capacity.min(256)))),
            persist_tx: None,
            total_records: AtomicU64::new(0),
            flush_count: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Opens a persistent `0600` JSONL log ring at `path` (plus daily rotated archives), loading
    /// existing entries and spawning a single low-overhead background writer thread.
    pub fn open_jsonl(path: PathBuf, capacity: usize) -> Self {
        let cap = capacity.max(16);
        let loaded = Self::load_jsonl(&path, cap).unwrap_or_default();
        let loaded_len = loaded.len() as u64;
        let ring = Arc::new(Mutex::new(VecDeque::from(loaded)));
        let (tx, rx) = mpsc::sync_channel::<PersistCmd>(WRITER_QUEUE_CAPACITY);
        let worker_path = path.clone();
        let worker_ring = Arc::clone(&ring);
        let flush_count = Arc::new(AtomicU64::new(0));
        let worker_flushes = Arc::clone(&flush_count);

        let _ = std::thread::Builder::new()
            .name("quack-device-log".into())
            .spawn(move || {
                let mut pending_daily: Vec<DeviceLogRecord> = Vec::new();
                let mut dirty_active = false;
                let mut last_flush: Option<Instant> = None;

                let do_flush = |pending: &mut Vec<DeviceLogRecord>,
                                dirty: &mut bool,
                                last: &mut Option<Instant>| {
                    flush_device_log_files(&worker_path, &worker_ring, pending);
                    *dirty = false;
                    *last = Some(Instant::now());
                    worker_flushes.fetch_add(1, Ordering::Relaxed);
                };

                loop {
                    let cmd = if dirty_active || !pending_daily.is_empty() {
                        let wait = match last_flush {
                            Some(ts) => MIN_FLUSH_INTERVAL
                                .saturating_sub(ts.elapsed())
                                .max(StdDuration::from_millis(50))
                                .min(MIN_FLUSH_INTERVAL),
                            None => StdDuration::from_millis(500),
                        };
                        match rx.recv_timeout(wait) {
                            Ok(c) => Some(c),
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                do_flush(&mut pending_daily, &mut dirty_active, &mut last_flush);
                                continue;
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    } else {
                        match rx.recv() {
                            Ok(c) => Some(c),
                            Err(_) => break,
                        }
                    };

                    match cmd {
                        Some(PersistCmd::Write(rec)) => {
                            let urgent = matches!(rec.severity, LogSeverity::Error | LogSeverity::Warn);
                            pending_daily.push(rec);
                            dirty_active = true;
                            let interval_elapsed = last_flush
                                .is_none_or(|t| t.elapsed() >= MIN_FLUSH_INTERVAL);
                            if interval_elapsed && (urgent || pending_daily.len() >= 12) {
                                do_flush(&mut pending_daily, &mut dirty_active, &mut last_flush);
                            }
                        }
                        Some(PersistCmd::Flush(ack)) => {
                            if dirty_active || !pending_daily.is_empty() {
                                do_flush(&mut pending_daily, &mut dirty_active, &mut last_flush);
                            }
                            let _ = ack.send(());
                        }
                        None => break,
                    }
                }
                if dirty_active || !pending_daily.is_empty() {
                    do_flush(&mut pending_daily, &mut dirty_active, &mut last_flush);
                }
            });

        Self {
            jsonl_path: Some(path),
            capacity: cap,
            ring,
            persist_tx: Some(tx),
            total_records: AtomicU64::new(loaded_len),
            flush_count,
        }
    }

    /// Records a runtime log entry using Unix epoch milliseconds (no `chrono` dependency required
    /// in callers) if it passes noise filtering. Never blocks on disk I/O.
    pub fn record_runtime_log_unix_ms(
        &self,
        unix_ms: i64,
        severity: LogSeverity,
        target: &str,
        event: Option<&str>,
        message: &str,
        fields: BTreeMap<String, Value>,
    ) {
        let recorded_at =
            DateTime::<Utc>::from_timestamp_millis(unix_ms).unwrap_or_else(Utc::now);
        self.record_runtime_log(recorded_at, severity, target, event, message, fields);
    }

    /// Records a runtime log entry if it passes noise filtering. Never blocks on disk I/O.
    pub fn record_runtime_log(
        &self,
        recorded_at: DateTime<Utc>,
        severity: LogSeverity,
        target: &str,
        event: Option<&str>,
        message: &str,
        fields: BTreeMap<String, Value>,
    ) {
        if !should_capture_runtime_log(severity, target, event, message) {
            return;
        }
        let category = classify_log_category(target, event);
        let rec = DeviceLogRecord {
            recorded_at,
            severity,
            target: truncate_chars(target, 128),
            event: event.map(|s| truncate_chars(s, 96)),
            category,
            message: scrub_log_text(message),
            fields: scrub_log_fields(fields),
            git_sha: Some(build_git_sha().to_string()),
        };
        self.push_record(rec);
    }

    /// Pushes a pre-built record (scrubbed defensively) into the in-memory ring and async disk queue.
    pub fn push_record(&self, mut record: DeviceLogRecord) {
        record.message = scrub_log_text(&record.message);
        record.fields = scrub_log_fields(record.fields);
        if record.git_sha.is_none() {
            record.git_sha = Some(build_git_sha().to_string());
        }
        self.total_records.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut ring) = self.ring.lock() {
            if ring.len() >= self.capacity {
                ring.pop_front();
            }
            ring.push_back(record.clone());
        }
        if let Some(ref tx) = self.persist_tx {
            let _ = tx.try_send(PersistCmd::Write(record));
        }
    }

    /// Waits for all queued log records to be flushed to disk (for tests and graceful shutdown).
    pub fn flush_sync(&self) {
        if let Some(ref tx) = self.persist_tx {
            let (ack_tx, ack_rx) = mpsc::sync_channel(1);
            if tx.send(PersistCmd::Flush(ack_tx)).is_ok() {
                let _ = ack_rx.recv_timeout(StdDuration::from_secs(3));
            }
        }
    }

    /// Returns a snapshot of the in-memory ring in chronological order.
    pub fn snapshot(&self) -> Vec<DeviceLogRecord> {
        self.ring
            .lock()
            .map(|r| r.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn jsonl_path(&self) -> Option<&Path> {
        self.jsonl_path.as_deref()
    }

    pub fn total_records(&self) -> u64 {
        self.total_records.load(Ordering::Relaxed)
    }

    pub fn flush_count(&self) -> u64 {
        self.flush_count.load(Ordering::Relaxed)
    }

    /// Streams the newest `limit` records from a single JSONL file (`limit == 0` reads all),
    /// seeking to the tail `MAX_DAILY_LOG_BYTES` window and decoding raw byte lines so a mid-UTF-8
    /// cut never drops valid records.
    pub fn load_jsonl(path: &Path, limit: usize) -> Result<Vec<DeviceLogRecord>, String> {
        use std::io::{Seek, SeekFrom};

        if !path.exists() {
            return Ok(Vec::new());
        }
        let mut file =
            std::fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
        let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
        let skip_first_partial = if file_len > MAX_DAILY_LOG_BYTES {
            let offset = file_len - MAX_DAILY_LOG_BYTES;
            file.seek(SeekFrom::Start(offset))
                .map_err(|e| format!("seek {}: {e}", path.display()))?;
            true
        } else {
            false
        };
        let mut reader = BufReader::new(file.take(MAX_DAILY_LOG_BYTES));
        let mut entries: VecDeque<DeviceLogRecord> = VecDeque::new();
        let mut raw_line = Vec::new();
        let mut first_line = true;
        loop {
            raw_line.clear();
            let n = reader
                .read_until(b'\n', &mut raw_line)
                .map_err(|e| format!("read {}: {e}", path.display()))?;
            if n == 0 {
                break;
            }
            if first_line {
                first_line = false;
                if skip_first_partial {
                    continue;
                }
            }
            if raw_line.len() > MAX_JSONL_LINE_BYTES {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&raw_line) else {
                continue;
            };
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(rec) = serde_json::from_str::<DeviceLogRecord>(trimmed) {
                if limit > 0 && entries.len() >= limit {
                    entries.pop_front();
                }
                entries.push_back(rec);
            }
        }
        Ok(entries.into_iter().collect())
    }

    /// Reads daemon logs across rotated daily archives + active `device-logs.jsonl` without dupes.
    pub fn load_jsonl_with_rotated(
        path: &Path,
        since: Option<DateTime<Utc>>,
        limit: usize,
    ) -> Result<Vec<DeviceLogRecord>, String> {
        let mut entries = Vec::new();
        let mut seen: HashSet<(i64, String, String, Option<String>, String)> = HashSet::new();
        let min_date = since.map(|c| c.date_naive() - Duration::days(1));

        let mut push_unique = |item: DeviceLogRecord| {
            if since.is_some_and(|c| item.recorded_at < c) {
                return;
            }
            let key = (
                item.recorded_at.timestamp_millis(),
                item.severity.as_str().to_string(),
                item.target.clone(),
                item.event.clone(),
                item.message.clone(),
            );
            if seen.insert(key) {
                entries.push(item);
            }
        };

        for (day, rotated_path) in list_rotated_log_files(path) {
            if min_date.is_some_and(|d| day < d) {
                continue;
            }
            for item in Self::load_jsonl(&rotated_path, 0)? {
                push_unique(item);
            }
        }
        for item in Self::load_jsonl(path, 0)? {
            push_unique(item);
        }

        entries.sort_by_key(|e| e.recorded_at);
        if limit > 0 && entries.len() > limit {
            let drain = entries.len() - limit;
            entries.drain(0..drain);
        }
        Ok(entries)
    }
}

impl Default for DeviceLogStore {
    fn default() -> Self {
        Self::new(DEFAULT_DEVICE_LOG_CAPACITY)
    }
}

/// Unified query across daemon logs (`device-logs*.jsonl` + live ring), voice turn traces
/// (`voice-traces*.jsonl`), and wake telemetry (`wake-telemetry*.jsonl`).
pub fn query_device_logs(
    state_dir: &Path,
    live_logs: Option<&DeviceLogStore>,
    live_traces: Option<&TraceStore>,
    live_wake: Option<&WakeTelemetryStore>,
    unit_name: &str,
    query: &DeviceLogsQuery,
    now: DateTime<Utc>,
) -> DeviceLogsResponse {
    let cutoff = query.timeframe.cutoff(now);
    let search_needle = query
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());

    let mut all_items: Vec<UnifiedLogItem> = Vec::new();

    // 1. Daemon logs (rotated archives + active file + in-memory live ring, deduplicated).
    {
        let log_path = state_dir.join(DEVICE_LOGS_FILE);
        let mut seen: HashSet<(i64, String, String, Option<String>, String)> = HashSet::new();
        let mut records =
            DeviceLogStore::load_jsonl_with_rotated(&log_path, cutoff, 0).unwrap_or_default();
        if let Some(store) = live_logs {
            for rec in store.snapshot() {
                if cutoff.is_some_and(|c| rec.recorded_at < c) {
                    continue;
                }
                records.push(rec);
            }
        }
        for rec in records {
            let key = (
                rec.recorded_at.timestamp_millis(),
                rec.severity.as_str().to_string(),
                rec.target.clone(),
                rec.event.clone(),
                rec.message.clone(),
            );
            if seen.insert(key) {
                all_items.push(device_log_to_unified(rec));
            }
        }
    }

    // 2. Voice turn traces (rotated archives + active file + live ring, deduplicated).
    {
        let trace_path = state_dir.join(VOICE_TRACES_FILE);
        let mut seen: HashSet<(u64, u64, i64, String)> = HashSet::new();
        let mut traces =
            TraceStore::load_jsonl_with_rotated(&trace_path, cutoff, 0).unwrap_or_default();
        if let Some(store) = live_traces {
            for tr in store.recent(DEFAULT_DEVICE_LOG_CAPACITY) {
                if cutoff.is_some_and(|c| tr.started_at < c) {
                    continue;
                }
                traces.push(tr);
            }
        }
        for tr in traces {
            let key = (
                tr.turn_id,
                tr.presentation_id,
                tr.started_at.timestamp_millis(),
                tr.status.clone(),
            );
            if seen.insert(key) {
                all_items.push(turn_trace_to_unified(tr));
            }
        }
    }

    // 3. Wake telemetry (rotated archives + active file + live ring, deduplicated).
    {
        let wake_path = state_dir.join(WAKE_TELEMETRY_FILE);
        let mut seen: HashSet<(i64, String, Option<String>, Option<String>, Option<u32>)> =
            HashSet::new();
        let mut wakes =
            WakeTelemetryStore::load_jsonl_with_rotated(&wake_path, cutoff, 0).unwrap_or_default();
        if let Some(store) = live_wake {
            for wk in store.recent(DEFAULT_DEVICE_LOG_CAPACITY) {
                if cutoff.is_some_and(|c| wk.recorded_at < c) {
                    continue;
                }
                wakes.push(wk);
            }
        }
        for wk in wakes {
            let key = (
                wk.recorded_at.timestamp_millis(),
                wk.kind.clone(),
                wk.wake_engine.clone(),
                wk.wake_phrase_id.clone(),
                wk.score.map(f32::to_bits),
            );
            if seen.insert(key) {
                all_items.push(wake_event_to_unified(wk));
            }
        }
    }

    // Apply search filter before computing facet counts so chip counts reflect search + timeframe.
    if let Some(ref needle) = search_needle {
        all_items.retain(|item| item_matches_search(item, needle));
    }

    let mut counts = DeviceLogsCounts::default();
    for sev in [
        LogSeverity::Error,
        LogSeverity::Warn,
        LogSeverity::Info,
        LogSeverity::Debug,
    ] {
        counts.by_severity.insert(sev.as_str().to_string(), 0);
    }
    for kind in [LogEntryType::Log, LogEntryType::Trace, LogEntryType::Wake] {
        counts.by_type.insert(kind.as_str().to_string(), 0);
    }
    for item in &all_items {
        *counts
            .by_severity
            .entry(item.severity.as_str().to_string())
            .or_insert(0) += 1;
        *counts
            .by_type
            .entry(item.entry_type.as_str().to_string())
            .or_insert(0) += 1;
    }

    // Apply severity and type filters.
    if !query.severities.is_empty() {
        all_items.retain(|item| query.severities.contains(&item.severity));
    }
    if !query.types.is_empty() {
        all_items.retain(|item| query.types.contains(&item.entry_type));
    }

    // Newest first with deterministic tie-breaking.
    all_items.sort_by(|a, b| {
        b.timestamp
            .cmp(&a.timestamp)
            .then_with(|| b.id.cmp(&a.id))
    });

    let total_matched = all_items.len();
    let limit = query.effective_limit();
    let truncated = total_matched > limit;
    if truncated {
        all_items.truncate(limit);
    }

    DeviceLogsResponse {
        generated_at: now,
        unit_name: unit_name.to_string(),
        git_sha: build_git_sha().to_string(),
        timeframe: query.timeframe.as_str().to_string(),
        total_matched,
        truncated,
        counts,
        items: all_items,
    }
}

fn item_matches_search(item: &UnifiedLogItem, needle: &str) -> bool {
    if item.title.to_ascii_lowercase().contains(needle)
        || item.summary.to_ascii_lowercase().contains(needle)
        || item.message.to_ascii_lowercase().contains(needle)
        || item.target.to_ascii_lowercase().contains(needle)
        || item.category.to_ascii_lowercase().contains(needle)
        || item
            .event
            .as_deref()
            .is_some_and(|e| e.to_ascii_lowercase().contains(needle))
    {
        return true;
    }
    item.details.iter().any(|(k, v)| {
        k.to_ascii_lowercase().contains(needle)
            || v.to_string().to_ascii_lowercase().contains(needle)
    })
}

fn humanize_snake_identifier(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .strip_prefix("quack_")
        .unwrap_or(raw.trim());
    let words: Vec<String> = trimmed
        .split(['_', '-', '.'])
        .filter(|w| !w.is_empty())
        .map(|w| match w.to_ascii_lowercase().as_str() {
            "ai" => "AI".to_string(),
            "ha" => "HA".to_string(),
            "ws" => "WS".to_string(),
            "vad" => "VAD".to_string(),
            "aec" => "AEC".to_string(),
            "tts" => "TTS".to_string(),
            "asr" => "ASR".to_string(),
            "api" => "API".to_string(),
            "pcm" => "PCM".to_string(),
            "http" => "HTTP".to_string(),
            "id" => "ID".to_string(),
            other => {
                let mut chars = other.chars();
                match chars.next() {
                    Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                    None => String::new(),
                }
            }
        })
        .collect();
    if words.is_empty() {
        "Device Event".to_string()
    } else {
        words.join(" ")
    }
}

fn stable_hash12(parts: &[&str]) -> String {
    let mut payload = Vec::new();
    for (idx, part) in parts.iter().enumerate() {
        if idx > 0 {
            payload.push(0u8);
        }
        payload.extend_from_slice(part.as_bytes());
    }
    let hex = crate::security::sha256_hex(&payload);
    hex[..12].to_string()
}

fn device_log_to_unified(rec: DeviceLogRecord) -> UnifiedLogItem {
    let title = rec
        .event
        .as_deref()
        .filter(|e| !e.trim().is_empty())
        .map(humanize_snake_identifier)
        .unwrap_or_else(|| {
            let short_target = rec.target.rsplit("::").next().unwrap_or(&rec.target);
            humanize_snake_identifier(short_target)
        });

    let summary = {
        let mut parts: Vec<String> = Vec::new();
        if let Some(p) = rec.fields.get("provider").and_then(Value::as_str)
            && !p.is_empty()
        {
            parts.push(p.to_string());
        }
        if let Some(m) = rec.fields.get("model").and_then(Value::as_str)
            && !m.is_empty()
        {
            parts.push(m.to_string());
        }
        if let Some(r) = rec.fields.get("reason").and_then(Value::as_str)
            && !r.is_empty()
        {
            parts.push(r.to_string());
        }
        if parts.is_empty() {
            truncate_chars(&rec.message, 120)
        } else {
            truncate_chars(&parts.join(" · "), 140)
        }
    };

    let ts_ms = rec.recorded_at.timestamp_millis();
    let ts_str = ts_ms.to_string();
    let id_hash = stable_hash12(&[
        &ts_str,
        rec.severity.as_str(),
        &rec.target,
        rec.event.as_deref().unwrap_or(""),
        &rec.message,
    ]);

    let mut details = rec.fields;
    if let Some(ref sha) = rec.git_sha {
        details.insert("git_sha".to_string(), Value::String(sha.clone()));
    }

    UnifiedLogItem {
        id: format!("log-{ts_ms}-{id_hash}"),
        timestamp: rec.recorded_at,
        severity: rec.severity,
        entry_type: LogEntryType::Log,
        category: rec.category,
        event: rec.event,
        title,
        summary,
        target: rec.target,
        message: rec.message,
        details,
    }
}

fn format_duration_ms(ms: u64) -> String {
    if ms >= 1_000 {
        format!("{:.2}s", ms as f64 / 1_000.0)
    } else {
        format!("{ms}ms")
    }
}

fn turn_trace_to_unified(tr: TurnTrace) -> UnifiedLogItem {
    let status_lower = tr.status.to_ascii_lowercase();
    let severity = if status_lower == "error" || status_lower == "failed" || tr.error_kind.is_some() {
        LogSeverity::Error
    } else if status_lower == "timeout"
        || status_lower == "interrupted"
        || tr.go_away
        || tr.wedged_resume_triggered
        || tr.dropped_pcm_frames > 0
        || tr.voice_sound_overlap_ms > 0
        || tr.mic_open_during_sound_ms > 0
    {
        LogSeverity::Warn
    } else {
        LogSeverity::Info
    };

    let status_label = match status_lower.as_str() {
        "ok" => "OK".to_string(),
        other => humanize_snake_identifier(other),
    };
    let title = format!("Voice Turn #{} · {status_label}", tr.turn_id);

    let mut summary_parts: Vec<String> = Vec::new();
    if let Some(ref model) = tr.voice_model_id
        && !model.is_empty()
    {
        summary_parts.push(model.clone());
    }
    if let Some(ref err_kind) = tr.error_kind
        && !err_kind.is_empty()
    {
        summary_parts.push(err_kind.clone());
    } else if let Some(ref trigger) = tr.trigger
        && !trigger.is_empty()
    {
        summary_parts.push(trigger.clone());
    }
    if let Some(fa) = tr.first_audio_ms.filter(|v| *v > 0) {
        summary_parts.push(format!("TTFA {}", format_duration_ms(fa)));
    }
    if let Some(total) = tr.total_ms.filter(|v| *v > 0) {
        summary_parts.push(format!("total {}", format_duration_ms(total)));
    }
    if !tr.tools.is_empty() {
        let n = tr.tools.len();
        summary_parts.push(format!("{n} {}", if n == 1 { "tool" } else { "tools" }));
    }
    let summary = if summary_parts.is_empty() {
        format!("status={}", tr.status)
    } else {
        summary_parts.join(" · ")
    };

    let message = format!(
        "Voice turn #{} completed with status={} ({})",
        tr.turn_id, tr.status, summary
    );

    let mut details = BTreeMap::new();
    details.insert("turn_id".into(), json!(tr.turn_id));
    details.insert("status".into(), json!(tr.status));
    if let Some(sid) = tr.session_id {
        details.insert("session_id".into(), json!(sid));
    }
    if let Some(ref trigger) = tr.trigger {
        details.insert("trigger".into(), json!(trigger));
    }
    if let Some(ref model) = tr.voice_model_id {
        details.insert("voice_model_id".into(), json!(model));
    }
    if let Some(ref err_kind) = tr.error_kind {
        details.insert("error_kind".into(), json!(err_kind));
    }
    if let Some(v) = tr.wake_ms {
        details.insert("wake_ms".into(), json!(v));
    }
    if let Some(v) = tr.ws_ready_ms {
        details.insert("ws_ready_ms".into(), json!(v));
    }
    if let Some(v) = tr.local_vad_eos_ms {
        details.insert("local_vad_eos_ms".into(), json!(v));
    }
    if let Some(v) = tr.server_vad_eos_ms {
        details.insert("server_vad_eos_ms".into(), json!(v));
    }
    if let Some(v) = tr.end_of_speech_ms {
        details.insert("end_of_speech_ms".into(), json!(v));
    }
    if let Some(v) = tr.eos_drag_ms {
        details.insert("eos_drag_ms".into(), json!(v));
    }
    if let Some(v) = tr.tool_call_ms {
        details.insert("tool_call_ms".into(), json!(v));
    }
    if let Some(v) = tr.tool_done_ms {
        details.insert("tool_done_ms".into(), json!(v));
    }
    if let Some(v) = tr.first_frame_ms {
        details.insert("first_frame_ms".into(), json!(v));
    }
    if let Some(v) = tr.first_audio_ms {
        details.insert("first_audio_ms".into(), json!(v));
    }
    if let Some(v) = tr.barge_in_ms {
        details.insert("barge_in_ms".into(), json!(v));
    }
    if let Some(v) = tr.total_ms {
        details.insert("total_ms".into(), json!(v));
    }
    if !tr.tools.is_empty() {
        let tool_vals: Vec<Value> = tr
            .tools
            .iter()
            .map(|t| {
                json!({
                    "tool": t.tool,
                    "ok": t.ok,
                    "duration_ms": t.duration_ms,
                })
            })
            .collect();
        details.insert("tools".into(), Value::Array(tool_vals));
    }
    if tr.barge_in_count > 0 {
        details.insert("barge_in_count".into(), json!(tr.barge_in_count));
        details.insert("barge_in_source".into(), json!(tr.barge_in_source));
    }
    if let Some(ref vad) = tr.barge_in_vad
        && let Ok(v) = serde_json::to_value(vad)
    {
        details.insert("barge_in_vad".into(), v);
    }
    if tr.dropped_pcm_frames > 0 {
        details.insert("dropped_pcm_frames".into(), json!(tr.dropped_pcm_frames));
    }
    if let Some(code) = tr.ws_close_code {
        details.insert("ws_close_code".into(), json!(code));
    }
    if tr.go_away {
        details.insert("go_away".into(), json!(true));
    }
    if tr.wedged_resume_triggered {
        details.insert("wedged_resume_triggered".into(), json!(true));
    }
    if let Some(erle) = tr.aec_erle_db {
        details.insert("aec_erle_db".into(), json!((erle * 100.0).round() / 100.0));
    }
    if let Some(snr) = tr.mic_snr_db {
        details.insert("mic_snr_db".into(), json!((snr * 100.0).round() / 100.0));
    }
    if let Some(ref ic) = tr.input_transcript_class {
        details.insert("input_transcript_class".into(), json!(ic));
    }
    if let Some(ref oc) = tr.output_transcript_class {
        details.insert("output_transcript_class".into(), json!(oc));
    }
    if let Some(ref we) = tr.wake_engine {
        details.insert("wake_engine".into(), json!(we));
    }
    if let Some(ref wp) = tr.wake_phrase_id {
        details.insert("wake_phrase_id".into(), json!(wp));
    }
    if let Some(ws) = tr.wake_score {
        details.insert("wake_score".into(), json!((ws * 1000.0).round() / 1000.0));
    }
    if let Some(wt) = tr.wake_threshold {
        details.insert("wake_threshold".into(), json!((wt * 1000.0).round() / 1000.0));
    }
    if let Some(ref spatial) = tr.spatial
        && let Ok(v) = serde_json::to_value(spatial)
    {
        details.insert("spatial".into(), v);
    }
    if let Some(ref sha) = tr.git_sha {
        details.insert("git_sha".into(), json!(sha));
    }

    UnifiedLogItem {
        id: format!(
            "trace-{}-{}-{}",
            tr.started_at.timestamp_millis(),
            tr.turn_id,
            tr.presentation_id
        ),
        timestamp: tr.started_at,
        severity,
        entry_type: LogEntryType::Trace,
        category: "voice".to_string(),
        event: Some("turn_trace".to_string()),
        title,
        summary,
        target: "quack_agent::trace".to_string(),
        message,
        details,
    }
}

fn wake_event_to_unified(wk: WakeTelemetryEvent) -> UnifiedLogItem {
    let severity = if wk.kind == "wake_retracted"
        || matches!(
            wk.feedback,
            Some(
                WakeFeedbackKind::RejectedFp
                    | WakeFeedbackKind::DeadAir
                    | WakeFeedbackKind::NotAddressedFollowup
            )
        ) {
        LogSeverity::Warn
    } else {
        LogSeverity::Info
    };

    let phrase = wk.wake_phrase_id.as_deref().unwrap_or("");
    let title = match (wk.kind.as_str(), phrase.is_empty()) {
        ("wake_detected", false) => format!("Wake Detected · {phrase}"),
        ("wake_retracted", false) => format!("Wake Retracted · {phrase}"),
        ("wake_feedback", false) => format!("Wake Feedback · {phrase}"),
        ("wake_rollup", _) => "Wake Rollup".to_string(),
        (other, false) => format!("{} · {phrase}", humanize_snake_identifier(other)),
        (other, true) => humanize_snake_identifier(other),
    };

    let mut summary_parts: Vec<String> = Vec::new();
    if let Some(ref engine) = wk.wake_engine {
        summary_parts.push(engine.clone());
    }
    if let (Some(score), Some(thr)) = (wk.score, wk.threshold) {
        summary_parts.push(format!("score {score:.2} / thr {thr:.2}"));
    } else if let Some(score) = wk.score {
        summary_parts.push(format!("score {score:.2}"));
    }
    if let Some(fb) = wk.feedback {
        summary_parts.push(format!("{fb:?}").to_ascii_lowercase());
    }
    if let Some(epm) = wk.evals_per_min {
        summary_parts.push(format!("{epm:.1} evals/min"));
    }
    if let Some(duty) = wk.eval_duty_pct {
        summary_parts.push(format!("{duty:.1}% duty"));
    }
    let summary = if summary_parts.is_empty() {
        wk.kind.clone()
    } else {
        summary_parts.join(" · ")
    };

    let message = format!("{} ({})", title, summary);

    let mut details = BTreeMap::new();
    details.insert("kind".into(), json!(wk.kind));
    if let Some(ref engine) = wk.wake_engine {
        details.insert("wake_engine".into(), json!(engine));
    }
    if let Some(ref phrase_id) = wk.wake_phrase_id {
        details.insert("wake_phrase_id".into(), json!(phrase_id));
    }
    if let Some(ref mode) = wk.wake_mode {
        details.insert("wake_mode".into(), json!(mode));
    }
    if let Some(score) = wk.score {
        details.insert("score".into(), json!((score * 1000.0).round() / 1000.0));
    }
    if let Some(thr) = wk.threshold {
        details.insert("threshold".into(), json!((thr * 1000.0).round() / 1000.0));
    }
    if let (Some(score), Some(thr)) = (wk.score, wk.threshold) {
        let margin = ((score - thr) * 1000.0).round() / 1000.0;
        details.insert("margin".into(), json!(margin));
    }
    if let Some(fb) = wk.feedback {
        details.insert("feedback".into(), json!(fb));
    }
    if let Some(v) = wk.evals_per_min {
        details.insert("evals_per_min".into(), json!((v * 10.0).round() / 10.0));
    }
    if let Some(v) = wk.eval_duty_pct {
        details.insert("eval_duty_pct".into(), json!((v * 100.0).round() / 100.0));
    }
    if let Some(v) = wk.eval_total_cpu_pct {
        details.insert("eval_total_cpu_pct".into(), json!((v * 100.0).round() / 100.0));
    }
    if let Some(v) = wk.adapt_pos {
        details.insert("adapt_pos".into(), json!(v));
    }
    if let Some(v) = wk.adapt_fp {
        details.insert("adapt_fp".into(), json!(v));
    }
    if let Some(ref sha) = wk.git_sha {
        details.insert("git_sha".into(), json!(sha));
    }

    let ts_ms = wk.recorded_at.timestamp_millis();
    let ts_str = ts_ms.to_string();
    let score_bits = wk
        .score
        .map(|s| s.to_bits().to_string())
        .unwrap_or_default();
    let id_hash = stable_hash12(&[
        &ts_str,
        &wk.kind,
        wk.wake_engine.as_deref().unwrap_or(""),
        wk.wake_phrase_id.as_deref().unwrap_or(""),
        &score_bits,
    ]);

    UnifiedLogItem {
        id: format!("wake-{ts_ms}-{id_hash}"),
        timestamp: wk.recorded_at,
        severity,
        entry_type: LogEntryType::Wake,
        category: "wake".to_string(),
        event: Some(wk.kind),
        title,
        summary,
        target: "quack_agent::wake_telemetry".to_string(),
        message,
        details,
    }
}

fn rotated_log_path(base_path: &Path, date: NaiveDate) -> PathBuf {
    let stem = base_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("device-logs");
    let ext = base_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("jsonl");
    base_path.with_file_name(format!("{stem}-{}.{ext}", date.format("%Y-%m-%d")))
}

fn list_rotated_log_files(base_path: &Path) -> Vec<(NaiveDate, PathBuf)> {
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
    found.sort_by_key(|(d, _)| *d);
    found
}

fn prune_old_rotated_logs(base_path: &Path, reference_date: NaiveDate, retention_days: i64) {
    let cutoff = reference_date - Duration::days(retention_days.max(1));
    for (day, path) in list_rotated_log_files(base_path) {
        if day < cutoff {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn append_jsonl_0600(path: &Path, entries: &[DeviceLogRecord]) -> std::io::Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() >= MAX_DAILY_LOG_BYTES) {
        return Ok(());
    }
    let mut buf = Vec::with_capacity(entries.len() * 256);
    for entry in entries {
        if let Ok(line) = serde_json::to_string(entry) {
            buf.extend_from_slice(line.as_bytes());
            buf.push(b'\n');
        }
    }
    if buf.is_empty() {
        return Ok(());
    }
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?
    };
    #[cfg(not(unix))]
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(&buf)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn flush_device_log_files(
    base_path: &Path,
    ring: &Arc<Mutex<VecDeque<DeviceLogRecord>>>,
    pending_daily: &mut Vec<DeviceLogRecord>,
) {
    // 1. Append pending records into UTC daily rotated archive(s).
    if !pending_daily.is_empty() {
        let mut by_day: BTreeMap<NaiveDate, Vec<DeviceLogRecord>> = BTreeMap::new();
        let mut latest_day = Utc::now().date_naive();
        for rec in pending_daily.drain(..) {
            let d = rec.recorded_at.date_naive();
            if d > latest_day {
                latest_day = d;
            }
            by_day.entry(d).or_default().push(rec);
        }
        for (day, chunk) in by_day {
            let daily_path = rotated_log_path(base_path, day);
            let _ = append_jsonl_0600(&daily_path, &chunk);
        }
        prune_old_rotated_logs(base_path, latest_day, DEFAULT_TRACE_RETENTION_DAYS);
    }

    // 2. Atomically rewrite bounded active ring file (`0600`).
    let snapshot: Vec<DeviceLogRecord> = ring
        .lock()
        .map(|r| r.iter().cloned().collect())
        .unwrap_or_default();
    let mut buf = Vec::with_capacity(snapshot.len() * 256);
    for rec in &snapshot {
        if let Ok(line) = serde_json::to_string(rec) {
            buf.extend_from_slice(line.as_bytes());
            buf.push(b'\n');
        }
    }
    let _ = crate::backup::write_file_atomic_durable(base_path, &buf, 0o600);
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn scrub_log_text_redacts_secrets_and_tokens() {
        let fake_sk = ["sk", "proj", "1234567890abcdef"].join("-");
        let fake_g = ["AIza", "SyDummySecretValue12345678"].join("");
        let fake_orin = ["orin", "0123456789abcdef0123456789abcdef"].join("_");
        let fake_jwt = ["eyJ", "hbGciOiJIUzI1NiJ9.payload.sig"].join("");
        let raw = format!(
            "auth failed Bearer {fake_sk} api_key={fake_g} token={fake_orin} jwt={fake_jwt}"
        );
        let scrubbed = scrub_log_text(&raw);
        assert!(!scrubbed.contains(&fake_sk));
        assert!(!scrubbed.contains(&fake_g));
        assert!(!scrubbed.contains(&fake_orin));
        assert!(!scrubbed.contains(&fake_jwt));
        assert!(scrubbed.contains("[REDACTED]"));
    }

    #[test]
    fn noise_filter_drops_info_heartbeats_but_never_warnings_or_errors() {
        assert!(!should_capture_runtime_log(
            LogSeverity::Info,
            "audio::capture",
            Some("spatial_telemetry"),
            "spatial heartbeat"
        ));
        assert!(should_capture_runtime_log(
            LogSeverity::Warn,
            "audio::capture",
            Some("spatial_telemetry"),
            "spatial warning"
        ));
        assert!(should_capture_runtime_log(
            LogSeverity::Warn,
            "quack::core",
            Some("quack_voice_not_configured"),
            "Project Quack voice not configured (provider=openai_codex): Sign in with ChatGPT is not connected"
        ));
        assert!(!should_capture_runtime_log(
            LogSeverity::Info,
            "adk_tool::function_tool",
            None,
            "execute; tool.name=device.status tool.description=..."
        ));
        assert!(should_capture_runtime_log(
            LogSeverity::Info,
            "adk_tool::function_tool",
            None,
            "execute; tool.name=settings.patch tool.description=..."
        ));
    }

    #[test]
    fn unified_query_merges_filters_counts_and_persists_0600() {
        let dir = tempdir().unwrap();
        let now = Utc::now();
        let log_store = DeviceLogStore::open_jsonl(dir.path().join(DEVICE_LOGS_FILE), 100);
        let trace_store = TraceStore::open_jsonl(dir.path().join(VOICE_TRACES_FILE), 100);
        let wake_store = WakeTelemetryStore::open_jsonl(dir.path().join(WAKE_TELEMETRY_FILE), 100);

        let mut fields = BTreeMap::new();
        fields.insert("provider".into(), json!("openai_codex"));
        fields.insert("reason".into(), json!("Sign in with ChatGPT is not connected"));
        let fake_key = ["sk", "should", "be", "redacted", "123456"].join("-");
        fields.insert("api_key".into(), json!(fake_key));
        log_store.record_runtime_log(
            now - Duration::minutes(5),
            LogSeverity::Warn,
            "quack::core",
            Some("quack_voice_not_configured"),
            "Project Quack voice not configured (provider=openai_codex)",
            fields,
        );
        log_store.record_runtime_log(
            now - Duration::hours(30),
            LogSeverity::Error,
            "quack",
            Some("quack_init_error"),
            "old error outside 24h",
            BTreeMap::new(),
        );
        log_store.flush_sync();

        let mut tr = crate::trace::ActiveTurnTimer::start(7, 7).finish("ok");
        tr.started_at = now - Duration::minutes(3);
        tr.voice_model_id = Some("orin-voice-trilingual".into());
        tr.first_audio_ms = Some(420);
        tr.total_ms = Some(1350);
        trace_store.push(tr);
        trace_store.flush_sync();

        let mut wk = WakeTelemetryEvent::new("wake_detected");
        wk.recorded_at = now - Duration::minutes(4);
        wk.wake_engine = Some("whisper_wake".into());
        wk.wake_phrase_id = Some("hey_quack".into());
        wk.score = Some(1.42);
        wk.threshold = Some(0.54);
        wake_store.push(wk);
        wake_store.flush_sync();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(DEVICE_LOGS_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "device-logs.jsonl must be 0600");
        }

        // Default 24h query includes the 3 recent items, excludes the 30h-old error.
        let res = query_device_logs(
            dir.path(),
            Some(&log_store),
            Some(&trace_store),
            Some(&wake_store),
            "Kitchen",
            &DeviceLogsQuery {
                timeframe: LogTimeframe::Hour24,
                ..Default::default()
            },
            now,
        );
        assert_eq!(res.total_matched, 3);
        assert_eq!(res.counts.by_severity.get("warn"), Some(&1));
        assert_eq!(res.counts.by_severity.get("info"), Some(&2));
        assert_eq!(res.counts.by_type.get("log"), Some(&1));
        assert_eq!(res.counts.by_type.get("trace"), Some(&1));
        assert_eq!(res.counts.by_type.get("wake"), Some(&1));
        // Sorted newest first: trace (-3m), wake (-4m), log (-5m).
        assert_eq!(res.items[0].entry_type, LogEntryType::Trace);
        assert_eq!(res.items[1].entry_type, LogEntryType::Wake);
        assert_eq!(res.items[2].entry_type, LogEntryType::Log);
        assert_eq!(
            res.items[2].details.get("api_key").and_then(Value::as_str),
            Some("[REDACTED]")
        );

        // Severity filter narrows items while preserving timeframe counts.
        let warn_only = query_device_logs(
            dir.path(),
            Some(&log_store),
            Some(&trace_store),
            Some(&wake_store),
            "Kitchen",
            &DeviceLogsQuery {
                severities: vec![LogSeverity::Warn],
                timeframe: LogTimeframe::Hour24,
                ..Default::default()
            },
            now,
        );
        assert_eq!(warn_only.total_matched, 1);
        assert_eq!(warn_only.items[0].event.as_deref(), Some("quack_voice_not_configured"));
        assert_eq!(warn_only.counts.by_type.get("trace"), Some(&1));

        // 7d timeframe includes the 30h-old error.
        let week = query_device_logs(
            dir.path(),
            Some(&log_store),
            Some(&trace_store),
            Some(&wake_store),
            "Kitchen",
            &DeviceLogsQuery {
                timeframe: LogTimeframe::Days7,
                ..Default::default()
            },
            now,
        );
        assert_eq!(week.total_matched, 4);
        assert_eq!(week.counts.by_severity.get("error"), Some(&1));
    }

    #[test]
    fn scrub_redacts_space_separated_header_keys_and_load_jsonl_handles_oversized_utf8_tail() {
        let token = ["opaque", "local", "header", "4299"].join("_");
        let hdr_name = ["x", "api", "key"].join("-");
        let scrubbed = scrub_log_text(&format!("upstream error header {hdr_name}: {token} failed"));
        assert!(
            !scrubbed.contains(&token),
            "space-separated header token leaked: {scrubbed}"
        );
        assert!(scrubbed.contains("[REDACTED]"), "scrubbed={scrubbed}");

        let auth_hdr = "Authorization";
        let bearer_scrubbed = scrub_log_text(&format!("upstream {auth_hdr}: Bearer {token} failed"));
        assert_eq!(
            bearer_scrubbed, "upstream Authorization: Bearer [REDACTED] failed",
            "Authorization: Bearer <opaque> must preserve scheme and redact credential"
        );
        let basic_val = ["dXNlcj", "pwYXNz"].join("");
        let basic_scrubbed = scrub_log_text(&format!("proxy {auth_hdr}: Basic {basic_val} denied"));
        assert_eq!(
            basic_scrubbed, "proxy Authorization: Basic [REDACTED] denied",
            "Authorization: Basic <base64> must preserve scheme and redact credential"
        );
        let token_scheme = scrub_log_text(&format!("upstream {auth_hdr}: Token {token} denied"));
        assert_eq!(
            token_scheme, "upstream Authorization: Token [REDACTED] denied",
            "Authorization: Token <opaque> must preserve scheme and redact credential"
        );

        let dir = tempdir().unwrap();
        let path = dir.path().join("device-logs.jsonl");
        let now = Utc::now();
        // Write > MAX_DAILY_LOG_BYTES with multi-byte UTF-8 emojis so tail seek lands mid-line /
        // mid-UTF-8 codepoint, followed by a clean final marker record.
        let mut f = std::fs::File::create(&path).unwrap();
        let filler_msg = "🦆".repeat(250); // 1000 bytes of 4-byte UTF-8 per record
        let rec_filler = DeviceLogRecord {
            recorded_at: now - Duration::minutes(10),
            severity: LogSeverity::Info,
            category: "system".into(),
            target: "quack::test".into(),
            event: Some("filler".into()),
            message: filler_msg,
            fields: BTreeMap::new(),
            git_sha: None,
        };
        let line_bytes = format!("{}\n", serde_json::to_string(&rec_filler).unwrap());
        let target_bytes = MAX_DAILY_LOG_BYTES as usize + 64 * 1024;
        let mut written = 0usize;
        while written < target_bytes {
            std::io::Write::write_all(&mut f, line_bytes.as_bytes()).unwrap();
            written += line_bytes.len();
        }
        let rec_tail = DeviceLogRecord {
            recorded_at: now,
            severity: LogSeverity::Warn,
            category: "system".into(),
            target: "quack::test".into(),
            event: Some("tail_marker".into()),
            message: "tail survives utf8 seek".into(),
            fields: BTreeMap::new(),
            git_sha: None,
        };
        writeln!(f, "{}", serde_json::to_string(&rec_tail).unwrap()).unwrap();
        drop(f);

        let loaded = DeviceLogStore::load_jsonl(&path, 5).expect("load_jsonl must survive UTF-8 cut");
        assert!(
            loaded
                .iter()
                .any(|r| r.event.as_deref() == Some("tail_marker")),
            "newest tail record missing after oversized UTF-8 seek: {loaded:?}"
        );
    }
}
