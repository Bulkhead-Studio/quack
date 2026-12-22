// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Pure-Rust OpenAI-Standard Realtime WebSocket voice transport (`WS /v1/realtime`).
//!
//! Designed for local LAN / Tailscale AI servers (such as Jetson AGX Orin running Qwen4 +
//! streaming trilingual ASR + expressive TTS) as well as any custom OpenAI-compatible
//! Realtime WebSocket server:
//! - Validates base URLs under [`crate::security::HttpSchemePolicy::HttpsOrLocalLanHttp`]
//!   (allowing cleartext `ws://` strictly for local LAN / loopback / Tailscale while still
//!   requiring `wss://` on public hosts and blocking IMDS/link-local/metadata).
//! - Streams `16 kHz` mono PCM16 uplink (`input_audio_buffer.append`) and `24 kHz` mono PCM16
//!   downlink (`response.output_audio.delta`), with full parallel tool batching, silent-ack
//!   suppression (`"silent_ack": true`), `quack.tone` sideband logging, defense-in-depth
//!   `[tone:...]` transcript stripping, and `response.cancel` barge-in.

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

use crate::security::{
    HttpSchemePolicy, SsrfPolicy, resolve_and_validate_ssrf_url, validate_ws_or_http_ssrf_url,
};
use crate::voice::{
    PcmUplinkBatcher, VoiceEvent, VoiceFrameAuthorizer, VoiceSession, VoiceSessionConfig,
    ensure_rustls_crypto_provider, is_silent_tool_response_payload,
    sanitize_output_transcript_delta,
};
use crate::voice_xai_grok::to_grok_realtime_tools;

/// Default local Realtime model ID matching the verified Orin trilingual voice server.
pub const DEFAULT_LOCAL_REALTIME_MODEL: &str = "orin-voice-trilingual";
/// Default local voice ID.
pub const DEFAULT_LOCAL_VOICE: &str = "serena";
/// Canonical voices advertised by the local trilingual TTS/Realtime stack.
pub const LOCAL_CANONICAL_VOICES: &[&str] = &["serena", "ryan", "aiden", "vivian"];
/// Default LAN server-VAD end-of-turn silence window (ms).
pub const DEFAULT_LOCAL_SILENCE_MS: u32 = 450;
/// Default LAN PCM16 uplink batch duration (ms) — tighter than cloud 100 ms for low TTFA.
pub const DEFAULT_LOCAL_UPLINK_BATCH_MS: u32 = 40;
/// Minimum buffered PCM16 bytes (`100 ms` @ 16 kHz mono = 3,200 B) before explicit commit.
const MIN_COMMIT_PCM16_BYTES: usize = 3_200;
const DEFAULT_SETUP_TIMEOUT: Duration = Duration::from_secs(12);
/// Fast TCP connect timeout so an offline/sleeping LAN Realtime server fails over in <= 2 s
/// instead of blocking the voice turn for the full `session.updated` setup timeout.
pub const DEFAULT_LAN_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

fn effective_tcp_connect_timeout(setup_timeout: Duration) -> Duration {
    setup_timeout.min(DEFAULT_LAN_CONNECT_TIMEOUT)
}

/// Resolve a requested local voice name, normalizing canonical aliases while passing custom
/// server-defined ASCII voice IDs through untouched.
pub fn resolve_local_voice(requested: &str) -> String {
    let trimmed = requested.trim();
    if trimmed.is_empty() {
        return DEFAULT_LOCAL_VOICE.to_string();
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "serena" | "ara" | "alloy" | "quack" => "serena".to_string(),
        "ryan" | "rex" | "sal" | "leo" => "ryan".to_string(),
        "aiden" => "aiden".to_string(),
        "vivian" => "vivian".to_string(),
        _ if trimmed.len() <= 64
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')) =>
        {
            trimmed.to_string()
        }
        _ => DEFAULT_LOCAL_VOICE.to_string(),
    }
}

/// Typed errors returned by [`OpenAiRealtimeVoiceSession`].
#[derive(Debug, Clone, thiserror::Error)]
pub enum LocalRealtimeError {
    #[error("local realtime invalid config: {0}")]
    InvalidConfig(String),
    #[error("local realtime URL blocked: {0}")]
    UrlBlocked(String),
    #[error("local realtime auth refused (HTTP {status}): {detail}")]
    AuthRefused { status: u16, detail: String },
    #[error("local realtime transport error: {0}")]
    Transport(String),
    #[error("local realtime protocol error: {0}")]
    Protocol(String),
}

impl LocalRealtimeError {
    /// True when automatic voice routing should fail over to another configured provider
    /// (for example when a local LAN server is rebooting, unreachable, or temporarily down).
    pub fn is_fallback_eligible(&self) -> bool {
        matches!(
            self,
            Self::AuthRefused { .. } | Self::Transport(_) | Self::Protocol(_)
        )
    }

    /// True when `Auto` mode (with other configured cloud/local providers) may fall back cleanly,
    /// even if the local Realtime config/URL is currently invalid or blocked, while an explicitly
    /// pinned `local_realtime` provider still surfaces the exact `InvalidConfig`/`UrlBlocked` error.
    pub fn is_auto_fallback_eligible(&self) -> bool {
        self.is_fallback_eligible()
            || matches!(self, Self::InvalidConfig(_) | Self::UrlBlocked(_))
    }

    pub fn kind_tag(&self) -> &'static str {
        match self {
            Self::InvalidConfig(_) => "local_invalid_config",
            Self::UrlBlocked(_) => "local_url_blocked",
            Self::AuthRefused { .. } => "local_auth_refused",
            Self::Transport(_) => "local_unreachable",
            Self::Protocol(_) => "local_protocol_error",
        }
    }
}

/// Connection tuning for [`OpenAiRealtimeVoiceSession`].
#[derive(Clone)]
pub struct LocalRealtimeConnectOptions {
    /// Base URL (`http(s)://host:port`, `http(s)://host:port/v1`, or `ws(s)://host:port/v1/realtime`).
    pub base_url: String,
    /// Optional Bearer API key (omitted when `None` or empty for unauthenticated LAN setups).
    pub api_key: Option<String>,
    /// Allow cleartext `ws://` / `http://` to private RFC 1918 LAN / `.local` / single-label hosts.
    pub allow_lan_http: bool,
    /// Allow loopback (`127.0.0.1` / `::1` / `localhost`) targets.
    pub allow_loopback: bool,
    /// Allow Tailscale CGNAT (`100.64.0.0/10` / `*.ts.net`) targets.
    pub allow_tailscale: bool,
    /// Server-VAD silence duration in milliseconds (`200..=1500`, default `450`).
    pub silence_duration_ms: u32,
    /// PCM16 uplink batch duration in milliseconds (default `40` for LAN).
    pub uplink_batch_ms: u32,
    /// Timeout waiting for `session.updated` after `session.update`.
    pub setup_timeout: Duration,
}

impl fmt::Debug for LocalRealtimeConnectOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalRealtimeConnectOptions")
            .field("base_url", &self.base_url)
            .field("has_api_key", &self.api_key.as_deref().is_some_and(|k| !k.is_empty()))
            .field("allow_lan_http", &self.allow_lan_http)
            .field("allow_loopback", &self.allow_loopback)
            .field("allow_tailscale", &self.allow_tailscale)
            .field("silence_duration_ms", &self.silence_duration_ms)
            .field("uplink_batch_ms", &self.uplink_batch_ms)
            .field("setup_timeout", &self.setup_timeout)
            .finish()
    }
}

impl Default for LocalRealtimeConnectOptions {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            api_key: None,
            allow_lan_http: true,
            allow_loopback: false,
            allow_tailscale: true,
            silence_duration_ms: DEFAULT_LOCAL_SILENCE_MS,
            uplink_batch_ms: DEFAULT_LOCAL_UPLINK_BATCH_MS,
            setup_timeout: DEFAULT_SETUP_TIMEOUT,
        }
    }
}

fn local_realtime_ssrf_policy(opts: &LocalRealtimeConnectOptions) -> SsrfPolicy {
    SsrfPolicy {
        scheme: if opts.allow_lan_http {
            HttpSchemePolicy::HttpsOrLocalLanHttp
        } else if opts.allow_loopback {
            HttpSchemePolicy::HttpsOrLoopbackHttp
        } else {
            HttpSchemePolicy::HttpsOnly
        },
        allow_loopback: opts.allow_loopback,
        allow_private_lan: true,
        allow_cgnat: opts.allow_tailscale,
        allow_query_or_fragment: false,
        block_local_tld: false,
        block_internal_tld: true,
        block_env_placeholders: true,
    }
}

/// Validate and normalize a local/custom base URL into a WebSocket `/v1/realtime?model=...` URL.
pub fn build_local_realtime_ws_url(
    opts: &LocalRealtimeConnectOptions,
    model: &str,
) -> Result<String, LocalRealtimeError> {
    let raw = opts.base_url.trim();
    if raw.is_empty() {
        return Err(LocalRealtimeError::InvalidConfig(
            "local realtime base_url is empty".into(),
        ));
    }
    let policy = local_realtime_ssrf_policy(opts);
    let mut url = validate_ws_or_http_ssrf_url(raw, policy).map_err(|err| match err {
        crate::security::SsrfError::InvalidUrl(m) => LocalRealtimeError::InvalidConfig(m),
        crate::security::SsrfError::Blocked(m) => LocalRealtimeError::UrlBlocked(m),
    })?;
    let ws_scheme = match url.scheme() {
        "http" | "ws" => "ws",
        "https" | "wss" => "wss",
        other => {
            return Err(LocalRealtimeError::UrlBlocked(format!(
                "unsupported scheme '{other}'"
            )));
        }
    };
    let _ = url.set_scheme(ws_scheme);
    let path = url.path().trim_end_matches('/').to_string();
    let ws_path = if path.ends_with("/v1/realtime") || path.ends_with("/realtime") {
        path
    } else if let Some(prefix) = path.strip_suffix("/v1") {
        format!("{prefix}/v1/realtime")
    } else {
        format!("{path}/v1/realtime")
    };
    url.set_path(&ws_path);
    let clean_model = if model.trim().is_empty() {
        DEFAULT_LOCAL_REALTIME_MODEL
    } else {
        model.trim()
    };
    url.query_pairs_mut().append_pair("model", clean_model);
    Ok(url.to_string())
}

/// Build the initial OpenAI-standard `session.update` payload sent right after WS connect.
pub fn build_local_realtime_session_update(
    cfg: &VoiceSessionConfig,
    silence_duration_ms: u32,
) -> Value {
    let voice = resolve_local_voice(&cfg.voice);
    let mut session = json!({
        "voice": voice,
        "instructions": cfg.system_instruction.trim(),
        "audio": {
            "input": {
                "format": { "type": "audio/pcm", "rate": 16_000 },
            },
            "output": {
                "format": { "type": "audio/pcm", "rate": 24_000 },
            },
        },
        "tools": to_grok_realtime_tools(&cfg.tools),
    });
    if !cfg.manual_vad {
        session["turn_detection"] = json!({
            "type": "server_vad",
            "silence_duration_ms": silence_duration_ms.clamp(200, 1500),
        });
    }
    json!({
        "type": "session.update",
        "session": session,
    })
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
type WsSink = futures_util::stream::SplitSink<WsStream, Message>;
type WsSource = futures_util::stream::SplitStream<WsStream>;

#[derive(Debug, Default)]
struct RealtimeToolBatchState {
    response_in_progress: bool,
    response_aborted: bool,
    unanswered_call_ids: Vec<String>,
    buffered_tool_calls: Vec<VoiceEvent>,
    continuation_pending: bool,
    all_outputs_silent: bool,
    submitted_count: usize,
}

impl RealtimeToolBatchState {
    fn reset_for_new_response(&mut self) {
        self.response_in_progress = true;
        self.response_aborted = false;
        self.unanswered_call_ids.clear();
        self.buffered_tool_calls.clear();
        self.continuation_pending = false;
        self.all_outputs_silent = true;
        self.submitted_count = 0;
    }

    fn on_barge_in(&mut self) {
        let was_in_progress = self.response_in_progress;
        *self = Self::default();
        if was_in_progress {
            self.response_in_progress = true;
            self.response_aborted = true;
        }
    }

    fn record_or_buffer_tool_call(&mut self, ev: VoiceEvent) -> Option<VoiceEvent> {
        if self.response_aborted
            && matches!(
                ev,
                VoiceEvent::AudioPcm24k(_)
                    | VoiceEvent::OutputTranscript(_)
                    | VoiceEvent::ToolCall { .. }
            )
        {
            return None;
        }
        if let VoiceEvent::ToolCall { ref call_id, .. } = ev {
            if !self.unanswered_call_ids.iter().any(|id| id == call_id) {
                self.unanswered_call_ids.push(call_id.clone());
            }
            if self.submitted_count == 0 && !self.continuation_pending {
                self.all_outputs_silent = true;
            }
            if self.response_in_progress {
                self.buffered_tool_calls.push(ev);
                return None;
            }
        }
        Some(ev)
    }

    fn record_responses(&mut self, entries: &[(String, bool)]) -> Option<bool> {
        for (call_id, silent) in entries {
            self.unanswered_call_ids.retain(|id| id != call_id);
            if self.submitted_count == 0 {
                self.all_outputs_silent = *silent;
            } else {
                self.all_outputs_silent &= *silent;
            }
            self.submitted_count = self.submitted_count.saturating_add(1);
        }
        self.continuation_pending = true;
        self.take_ready_continuation()
    }

    fn settle_cancelled(&mut self, call_ids: &[String]) -> Option<bool> {
        self.unanswered_call_ids
            .retain(|id| !call_ids.contains(id));
        self.take_ready_continuation()
    }

    fn on_response_done(&mut self, aborted: bool) -> (Vec<VoiceEvent>, Option<bool>, bool) {
        if aborted || self.response_aborted {
            *self = Self::default();
            return (Vec::new(), None, true);
        }
        self.response_in_progress = false;
        let flushed = std::mem::take(&mut self.buffered_tool_calls);
        let ready = self.take_ready_continuation();
        (flushed, ready, false)
    }

    fn take_ready_continuation(&mut self) -> Option<bool> {
        if self.continuation_pending
            && !self.response_in_progress
            && self.unanswered_call_ids.is_empty()
        {
            let all_silent = self.all_outputs_silent;
            self.continuation_pending = false;
            self.all_outputs_silent = true;
            self.submitted_count = 0;
            Some(all_silent)
        } else {
            None
        }
    }

    fn has_pending_siblings(&self, call_ids: &[&str]) -> bool {
        let intersects = call_ids
            .iter()
            .any(|id| self.unanswered_call_ids.iter().any(|p| p == id));
        intersects
            && self
                .unanswered_call_ids
                .iter()
                .any(|p| !call_ids.contains(&p.as_str()))
    }
}

fn is_benign_realtime_race_error(code: &str, message: &str) -> bool {
    let c = code.trim().to_ascii_lowercase();
    let m = message.trim().to_ascii_lowercase();
    matches!(
        c.as_str(),
        "input_audio_buffer_commit_empty"
            | "response_cancel_not_active"
            | "conversation_already_has_active_response"
    ) || m.contains("buffer too small")
        || m.contains("input_audio_buffer_commit_empty")
        || m.contains("no active response")
        || m.contains("conversation_already_has_active_response")
        || m.contains("already has an active response")
}

fn response_done_has_function_call(parsed: &Value) -> bool {
    parsed
        .get("response")
        .and_then(|r| r.get("output"))
        .and_then(Value::as_array)
        .is_some_and(|output| {
            output
                .iter()
                .any(|item| item.get("type").and_then(Value::as_str) == Some("function_call"))
        })
}

/// Parse one OpenAI-Standard Realtime WebSocket JSON frame into ordered [`VoiceEvent`]s.
pub fn parse_local_realtime_frame(
    raw: &str,
    seen_tool_calls: &mut HashSet<String>,
    assistant_speaking: Option<&AtomicBool>,
    tool_call_in_response: Option<&AtomicBool>,
) -> Vec<VoiceEvent> {
    let Ok(parsed) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let ev_type = parsed.get("type").and_then(Value::as_str).unwrap_or("");
    let mut out = Vec::new();
    match ev_type {
        "session.updated" => {
            out.push(VoiceEvent::SessionReady);
        }
        "quack.tone" => {
            let tone = parsed
                .get("tone")
                .and_then(Value::as_str)
                .unwrap_or("neutral");
            log::debug!(
                event = "local_realtime_tone",
                tone = tone;
                "received sideband tone metadata from local realtime server"
            );
        }
        "response.created" => {
            if let Some(flag) = tool_call_in_response {
                flag.store(false, Ordering::Release);
            }
            if let Some(flag) = assistant_speaking {
                flag.store(false, Ordering::Release);
            }
        }
        "response.audio.delta" | "response.output_audio.delta" => {
            if let Some(b64) = parsed
                .get("delta")
                .or_else(|| parsed.get("audio"))
                .and_then(Value::as_str)
                && let Ok(pcm) = BASE64_STANDARD.decode(b64)
                && !pcm.is_empty()
            {
                if let Some(flag) = assistant_speaking {
                    flag.store(true, Ordering::Release);
                }
                out.push(VoiceEvent::AudioPcm24k(pcm));
            }
        }
        "response.audio_transcript.delta" | "response.output_audio_transcript.delta" => {
            if let Some(delta) = parsed.get("delta").and_then(Value::as_str) {
                let clean = sanitize_output_transcript_delta(delta);
                if !clean.is_empty() {
                    out.push(VoiceEvent::OutputTranscript(clean));
                }
            }
        }
        "conversation.item.input_audio_transcription.completed" => {
            if let Some(transcript) = parsed
                .get("transcript")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.push(VoiceEvent::InputTranscript(transcript.to_string()));
                out.push(VoiceEvent::InputTranscriptComplete(Some(
                    transcript.to_string(),
                )));
            }
        }
        "conversation.item.input_audio_transcription.failed" => {
            let detail = parsed
                .get("error")
                .and_then(|e| e.get("message").or_else(|| e.get("code")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("input audio transcription failed");
            // Non-fatal auxiliary ASR failure: speech-to-speech continues from raw audio.
            log::warn!(
                event = "local_realtime_input_transcription_failed",
                detail = detail;
                "local realtime input audio transcription failed (non-fatal)"
            );
        }
        "input_audio_buffer.speech_started" => {
            if let Some(flag) = assistant_speaking
                && flag.swap(false, Ordering::AcqRel)
            {
                out.push(VoiceEvent::Interrupted);
            } else {
                out.push(VoiceEvent::InputSpeechStarted);
            }
        }
        "input_audio_buffer.speech_stopped" => {
            out.push(VoiceEvent::InputSpeechEnded);
        }
        "response.function_call_arguments.done" => {
            if let (Some(call_id), Some(name)) = (
                parsed.get("call_id").and_then(Value::as_str),
                parsed.get("name").and_then(Value::as_str),
            ) {
                let cid = call_id.trim();
                let fname = name.trim();
                if !cid.is_empty() && !fname.is_empty() {
                    if let Some(flag) = tool_call_in_response {
                        flag.store(true, Ordering::Release);
                    }
                    if let Some(flag) = assistant_speaking {
                        flag.store(false, Ordering::Release);
                    }
                    if seen_tool_calls.insert(cid.to_string()) {
                        let args = match parsed.get("arguments") {
                            Some(Value::String(s)) => {
                                serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({}))
                            }
                            Some(v) if v.is_object() => v.clone(),
                            _ => json!({}),
                        };
                        out.push(VoiceEvent::ToolCall {
                            call_id: cid.to_string(),
                            name: fname.to_string(),
                            arguments: args,
                        });
                    }
                }
            }
        }
        "response.output_item.done" => {
            if let Some(item) = parsed.get("item")
                && item.get("type").and_then(Value::as_str) == Some("function_call")
                && !matches!(
                    item.get("status").and_then(Value::as_str),
                    Some("incomplete" | "cancelled" | "failed")
                )
                && let (Some(call_id), Some(name)) = (
                    item.get("call_id").and_then(Value::as_str),
                    item.get("name").and_then(Value::as_str),
                )
            {
                let cid = call_id.trim();
                let fname = name.trim();
                if !cid.is_empty() && !fname.is_empty() {
                    if let Some(flag) = tool_call_in_response {
                        flag.store(true, Ordering::Release);
                    }
                    if let Some(flag) = assistant_speaking {
                        flag.store(false, Ordering::Release);
                    }
                    if seen_tool_calls.insert(cid.to_string()) {
                        let args = match item.get("arguments") {
                            Some(Value::String(s)) => {
                                serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({}))
                            }
                            Some(v) if v.is_object() => v.clone(),
                            _ => json!({}),
                        };
                        out.push(VoiceEvent::ToolCall {
                            call_id: cid.to_string(),
                            name: fname.to_string(),
                            arguments: args,
                        });
                    }
                }
            }
        }
        "response.done" => {
            let spoke_after_tool = assistant_speaking
                .map(|flag| flag.swap(false, Ordering::AcqRel))
                .unwrap_or(false);
            let had_tool_call = tool_call_in_response
                .map(|flag| flag.swap(false, Ordering::AcqRel))
                .unwrap_or(false);
            let status = parsed
                .get("response")
                .and_then(|r| r.get("status"))
                .and_then(Value::as_str);
            match status {
                Some("failed") => {
                    let err_msg = parsed
                        .get("response")
                        .and_then(|r| r.get("status_details"))
                        .and_then(|sd| sd.get("error"))
                        .and_then(|e| e.get("message").or_else(|| e.get("code")))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("realtime response failed");
                    out.push(VoiceEvent::Error(err_msg.to_string()));
                }
                Some("incomplete") => {
                    let has_output = spoke_after_tool
                        || parsed
                            .get("response")
                            .and_then(|r| r.get("output"))
                            .and_then(Value::as_array)
                            .is_some_and(|arr| !arr.is_empty());
                    if has_output {
                        out.push(VoiceEvent::TurnComplete);
                    } else {
                        let reason = parsed
                            .get("response")
                            .and_then(|r| r.get("status_details"))
                            .and_then(|sd| sd.get("reason"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("realtime response incomplete with no output");
                        out.push(VoiceEvent::Error(reason.to_string()));
                    }
                }
                Some("cancelled") => {
                    out.push(VoiceEvent::TurnComplete);
                }
                _ => {
                    let is_tool_subturn = response_done_has_function_call(&parsed)
                        || (had_tool_call && !spoke_after_tool);
                    if !is_tool_subturn {
                        out.push(VoiceEvent::TurnComplete);
                    }
                }
            }
        }
        "error" => {
            let code = parsed
                .get("error")
                .and_then(|e| e.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let msg = parsed
                .get("error")
                .and_then(|e| e.get("message").or(Some(e)))
                .or_else(|| parsed.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("local realtime error");
            if is_benign_realtime_race_error(code, msg) {
                log::debug!(
                    event = "local_realtime_benign_error_ignored",
                    code = code;
                    "ignoring benign local realtime race error"
                );
            } else {
                out.push(VoiceEvent::Error(msg.to_string()));
            }
        }
        _ => {}
    }
    out
}

/// Pure-Rust `tokio-tungstenite` OpenAI-Standard Realtime WebSocket session (`WS /v1/realtime`).
pub struct OpenAiRealtimeVoiceSession {
    sink: Mutex<WsSink>,
    source: Mutex<WsSource>,
    batcher: Mutex<PcmUplinkBatcher>,
    pending_events: Mutex<VecDeque<VoiceEvent>>,
    pending_notify: Notify,
    seen_tool_calls: Mutex<HashSet<String>>,
    tool_batch: std::sync::Mutex<RealtimeToolBatchState>,
    assistant_speaking: AtomicBool,
    tool_call_in_response: AtomicBool,
    audio_bytes_since_commit: AtomicUsize,
    closed: AtomicBool,
}

impl OpenAiRealtimeVoiceSession {
    /// Connect to a local or custom OpenAI-Standard Realtime WebSocket server.
    pub async fn connect(
        cfg: VoiceSessionConfig,
        opts: LocalRealtimeConnectOptions,
    ) -> Result<Self, LocalRealtimeError> {
        ensure_rustls_crypto_provider();
        let ws_url = build_local_realtime_ws_url(&opts, &cfg.model)?;
        // Resolve and validate all DNS records under the SSRF policy, then connect directly to the
        // validated SocketAddrs to prevent DNS-rebinding TOCTOU attacks.
        let mut http_check_url = reqwest::Url::parse(&ws_url).map_err(|e| {
            LocalRealtimeError::InvalidConfig(format!("invalid local realtime ws url: {e}"))
        })?;
        http_check_url.set_query(None);
        http_check_url.set_fragment(None);
        let mapped_scheme = match http_check_url.scheme() {
            "ws" => "http",
            "wss" => "https",
            other => {
                return Err(LocalRealtimeError::UrlBlocked(format!(
                    "unsupported scheme '{other}'"
                )));
            }
        };
        let _ = http_check_url.set_scheme(mapped_scheme);
        let (_, pinned_addrs) = tokio::time::timeout(
            opts.setup_timeout,
            resolve_and_validate_ssrf_url(
                http_check_url.as_str(),
                local_realtime_ssrf_policy(&opts),
            ),
        )
        .await
        .map_err(|_| {
            LocalRealtimeError::Transport(format!(
                "timed out after {}s resolving local realtime host",
                opts.setup_timeout.as_secs()
            ))
        })?
        .map_err(|err| match err {
            crate::security::SsrfError::InvalidUrl(m) => LocalRealtimeError::InvalidConfig(m),
            crate::security::SsrfError::Blocked(m) => LocalRealtimeError::UrlBlocked(m),
        })?;

        let mut req = ws_url
            .into_client_request()
            .map_err(|e| LocalRealtimeError::Transport(format!("invalid ws request: {e}")))?;

        if let Some(key) = opts.api_key.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
            let mut auth = HeaderValue::from_str(&format!("Bearer {key}")).map_err(|e| {
                LocalRealtimeError::InvalidConfig(format!("invalid Authorization header: {e}"))
            })?;
            auth.set_sensitive(true);
            req.headers_mut().insert("authorization", auth);
        }

        let tcp_connect_timeout = effective_tcp_connect_timeout(opts.setup_timeout);
        let tcp = crate::voice::connect_addrs_happy_eyeballs(pinned_addrs, tcp_connect_timeout)
            .await
            .map_err(|e| {
                LocalRealtimeError::Transport(format!("local realtime TCP connect failed: {e}"))
            })?;
        let (ws_stream, _) = tokio::time::timeout(
            opts.setup_timeout,
            tokio_tungstenite::client_async_tls_with_config(req, tcp, None, None),
        )
        .await
        .map_err(|_| {
            LocalRealtimeError::Transport(format!(
                "timed out after {}s completing local realtime WS handshake",
                opts.setup_timeout.as_secs()
            ))
        })?
        .map_err(|e| match e {
            tokio_tungstenite::tungstenite::Error::Http(resp) => {
                let status = resp.status().as_u16();
                if matches!(status, 401 | 403) {
                    LocalRealtimeError::AuthRefused {
                        status,
                        detail: format!("HTTP {status} during WS upgrade"),
                    }
                } else {
                    LocalRealtimeError::Transport(format!(
                        "local realtime WS upgrade HTTP {status}"
                    ))
                }
            }
            other => {
                LocalRealtimeError::Transport(format!("local realtime WS connect failed: {other}"))
            }
        })?;

        let (mut sink, mut source) = ws_stream.split();
        let update_frame = build_local_realtime_session_update(&cfg, opts.silence_duration_ms);
        sink.send(Message::Text(update_frame.to_string().into()))
            .await
            .map_err(|e| LocalRealtimeError::Transport(format!("send session.update: {e}")))?;

        let mut queued = VecDeque::new();
        let mut seen_tools = HashSet::new();
        let setup_res = tokio::time::timeout(opts.setup_timeout, async {
            let setup_tool_in_resp = AtomicBool::new(false);
            while let Some(frame) = source.next().await {
                match frame {
                    Ok(Message::Text(text)) => {
                        let parsed_events = parse_local_realtime_frame(
                            &text,
                            &mut seen_tools,
                            None,
                            Some(&setup_tool_in_resp),
                        );
                        let mut ready = false;
                        for ev in parsed_events {
                            match ev {
                                VoiceEvent::SessionReady => ready = true,
                                VoiceEvent::Error(msg) => {
                                    return Err(LocalRealtimeError::Protocol(msg));
                                }
                                other => queued.push_back(other),
                            }
                        }
                        if ready {
                            return Ok(());
                        }
                    }
                    Ok(Message::Close(frame)) => {
                        return Err(LocalRealtimeError::Protocol(format!(
                            "local realtime WS closed before session.updated: {frame:?}"
                        )));
                    }
                    Ok(_) => {}
                    Err(e) => {
                        return Err(LocalRealtimeError::Transport(format!(
                            "local realtime WS read error during setup: {e}"
                        )));
                    }
                }
            }
            Err(LocalRealtimeError::Transport(
                "local realtime WS ended before session.updated".into(),
            ))
        })
        .await;

        match setup_res {
            Ok(Ok(())) => {
                // INVARIANT: Every `VoiceSession` MUST yield `VoiceEvent::SessionReady` on its
                // first `next_event()` call after `connect()` returns so the voice bridge opens
                // microphone PCM uplink immediately.
                queued.push_front(VoiceEvent::SessionReady);
                Ok(Self {
                    sink: Mutex::new(sink),
                    source: Mutex::new(source),
                    batcher: Mutex::new(PcmUplinkBatcher::new(opts.uplink_batch_ms)),
                    pending_events: Mutex::new(queued),
                    pending_notify: Notify::new(),
                    seen_tool_calls: Mutex::new(seen_tools),
                    tool_batch: std::sync::Mutex::new(RealtimeToolBatchState::default()),
                    assistant_speaking: AtomicBool::new(false),
                    tool_call_in_response: AtomicBool::new(false),
                    audio_bytes_since_commit: AtomicUsize::new(0),
                    closed: AtomicBool::new(false),
                })
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Err(LocalRealtimeError::Transport(format!(
                "timed out after {}s waiting for session.updated",
                opts.setup_timeout.as_secs()
            ))),
        }
    }

    async fn send_json(&self, payload: &Value) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Err("local realtime session is closed".into());
        }
        let text = payload.to_string();
        let mut sink = self.sink.lock().await;
        sink.send(Message::Text(text.into()))
            .await
            .map_err(|e| format!("local realtime WS send error: {e}"))
    }

    async fn send_pcm_chunk(&self, pcm_bytes: &[u8]) -> Result<(), String> {
        let b64 = BASE64_STANDARD.encode(pcm_bytes);
        self.send_json(&json!({
            "type": "input_audio_buffer.append",
            "audio": b64,
        }))
        .await?;
        self.audio_bytes_since_commit
            .fetch_add(pcm_bytes.len(), Ordering::AcqRel);
        Ok(())
    }
}

#[async_trait]
impl VoiceSession for OpenAiRealtimeVoiceSession {
    fn backend_name(&self) -> &'static str {
        "local-openai-realtime-ws"
    }

    fn absorbs_tool_call_subturn_complete(&self) -> bool {
        true
    }

    async fn send_pcm16_16k(&self, pcm_bytes: &[u8]) -> Result<(), String> {
        let ready = {
            let mut batcher = self.batcher.lock().await;
            batcher.push(pcm_bytes)
        };
        if let Some(chunk) = ready {
            self.send_pcm_chunk(&chunk).await?;
        }
        Ok(())
    }

    async fn flush_pcm_uplink(&self) -> Result<(), String> {
        let flushed = {
            let mut batcher = self.batcher.lock().await;
            batcher.flush()
        };
        if let Some(chunk) = flushed {
            self.send_pcm_chunk(&chunk).await?;
        }
        Ok(())
    }

    async fn commit_audio(&self) -> Result<(), String> {
        let flushed = {
            let mut batcher = self.batcher.lock().await;
            batcher.flush()
        };
        if let Some(chunk) = flushed {
            self.send_pcm_chunk(&chunk).await?;
        }
        let buffered = self.audio_bytes_since_commit.swap(0, Ordering::AcqRel);
        if buffered < MIN_COMMIT_PCM16_BYTES {
            return Ok(());
        }
        self.send_json(&json!({ "type": "input_audio_buffer.commit" }))
            .await?;
        let should_create_response = {
            let b = self.tool_batch.lock().unwrap();
            !b.response_in_progress || b.response_aborted
        };
        if should_create_response {
            self.send_json(&json!({ "type": "response.create" }))
                .await?;
        }
        Ok(())
    }

    async fn commit_audio_guarded(
        &self,
        authorize_and_enqueue: Arc<VoiceFrameAuthorizer<'static>>,
    ) -> Result<bool, String> {
        if self.closed.load(Ordering::Acquire) {
            return Err("local realtime session is closed".into());
        }
        let mut sink = self.sink.lock().await;
        let mut batcher = self.batcher.lock().await;
        let already_sent = self.audio_bytes_since_commit.load(Ordering::Acquire);
        let total_buffered = already_sent.saturating_add(batcher.buffered_len());
        if total_buffered < MIN_COMMIT_PCM16_BYTES {
            return Ok(false);
        }
        let mut allowed = false;
        let ok = {
            let mut enqueue = || {
                allowed = true;
                Ok(())
            };
            authorize_and_enqueue(&mut enqueue)?
        };
        if !ok || !allowed {
            return Ok(false);
        }
        let flushed = batcher.flush();
        drop(batcher);
        if let Some(chunk) = flushed {
            let b64 = BASE64_STANDARD.encode(&chunk);
            sink.send(Message::Text(
                json!({
                    "type": "input_audio_buffer.append",
                    "audio": b64,
                })
                .to_string()
                .into(),
            ))
            .await
            .map_err(|e| format!("local realtime WS send error: {e}"))?;
        }
        self.audio_bytes_since_commit.store(0, Ordering::Release);
        sink.send(Message::Text(
            json!({ "type": "input_audio_buffer.commit" })
                .to_string()
                .into(),
        ))
        .await
        .map_err(|e| format!("local realtime WS commit error: {e}"))?;
        let should_create_response = {
            let b = self.tool_batch.lock().unwrap();
            !b.response_in_progress || b.response_aborted
        };
        if should_create_response {
            sink.send(Message::Text(
                json!({ "type": "response.create" }).to_string().into(),
            ))
            .await
            .map_err(|e| format!("local realtime WS response.create error: {e}"))?;
        }
        Ok(true)
    }

    async fn send_text(&self, text: &str) -> Result<(), String> {
        self.send_json(&json!({
            "type": "conversation.item.create",
            "item": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": text }],
            },
        }))
        .await?;
        self.send_json(&json!({ "type": "response.create" })).await
    }

    async fn send_silent_context(&self, text: &str) -> Result<(), String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        self.send_json(&json!({
            "type": "conversation.item.create",
            "item": {
                "type": "message",
                "role": "system",
                "content": [{ "type": "input_text", "text": trimmed }],
            },
        }))
        .await
    }

    async fn send_tool_response(
        &self,
        call_id: &str,
        name: &str,
        response: Value,
    ) -> Result<(), String> {
        self.send_tool_response_batch(vec![(call_id.to_string(), name.to_string(), response)])
            .await
    }

    async fn send_tool_response_batch(
        &self,
        responses: Vec<(String, String, Value)>,
    ) -> Result<(), String> {
        if responses.is_empty() {
            return Ok(());
        }
        let mut recorded = Vec::with_capacity(responses.len());
        for (call_id, _name, mut resp_val) in responses {
            // Only explicit silent acknowledgements skip `response.create`; Sound Packs speak their
            // short localized lead-in first so the sound plays strictly after TTS drains.
            let silent = is_silent_tool_response_payload(&resp_val);
            if silent && let Some(obj) = resp_val.as_object_mut() {
                obj.entry("silent_ack".to_string())
                    .or_insert(Value::Bool(true));
            }
            let output = match resp_val {
                Value::String(s) => s,
                other => other.to_string(),
            };
            self.send_json(&json!({
                "type": "conversation.item.create",
                "item": {
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output,
                },
            }))
            .await?;
            recorded.push((call_id, silent));
        }
        let ready = self.tool_batch.lock().unwrap().record_responses(&recorded);
        match ready {
            Some(true) => {
                self.pending_events
                    .lock()
                    .await
                    .push_back(VoiceEvent::TurnComplete);
                self.pending_notify.notify_one();
                Ok(())
            }
            Some(false) => self.send_json(&json!({ "type": "response.create" })).await,
            None => Ok(()),
        }
    }

    async fn settle_tool_call_batch(&self, call_ids: &[String]) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) || call_ids.is_empty() {
            return Ok(());
        }
        let ready = self.tool_batch.lock().unwrap().settle_cancelled(call_ids);
        match ready {
            Some(true) => {
                self.pending_events
                    .lock()
                    .await
                    .push_back(VoiceEvent::TurnComplete);
                self.pending_notify.notify_one();
                Ok(())
            }
            Some(false) => self.send_json(&json!({ "type": "response.create" })).await,
            None => Ok(()),
        }
    }

    fn has_pending_batch_siblings(&self, call_ids: &[&str]) -> bool {
        self.tool_batch
            .lock()
            .unwrap()
            .has_pending_siblings(call_ids)
    }

    fn requires_explicit_local_barge_in_interrupt(&self) -> bool {
        true
    }

    fn drops_aborted_output_internally(&self) -> bool {
        true
    }

    async fn announce(&self, phrase: &str) -> Result<bool, String> {
        let Some(instructions) = crate::voice::say_exactly(phrase) else {
            return Ok(false);
        };
        let response = json!({"instructions": instructions, "tool_choice": "none"});
        self.send_json(&json!({"type": "response.create", "response": response})).await?;
        Ok(true)
    }

    async fn interrupt(&self) -> Result<(), String> {
        self.assistant_speaking.store(false, Ordering::Release);
        self.tool_call_in_response.store(false, Ordering::Release);
        self.audio_bytes_since_commit.store(0, Ordering::Release);
        self.tool_batch.lock().unwrap().on_barge_in();
        {
            let mut batcher = self.batcher.lock().await;
            batcher.clear();
        }
        {
            let mut q = self.pending_events.lock().await;
            q.clear();
        }
        let _ = self.send_json(&json!({ "type": "response.cancel" })).await;
        Ok(())
    }

    async fn next_event(&self, timeout: Duration) -> Result<Option<VoiceEvent>, String> {
        let deadline = Instant::now() + timeout;
        loop {
            let notified = self.pending_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(ev) = self.pending_events.lock().await.pop_front() {
                return Ok(Some(ev));
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err("local-realtime next_event timed out".to_string());
            }
            let next_msg = {
                let mut src = self.source.lock().await;
                tokio::select! {
                    biased;
                    _ = &mut notified => continue,
                    res = tokio::time::timeout(rem, src.next()) => match res {
                        Ok(msg) => msg,
                        Err(_) => return Err("local-realtime next_event timed out".to_string()),
                    },
                }
            };
            match next_msg {
                Some(Ok(Message::Text(text))) => {
                    let parsed = serde_json::from_str::<Value>(&text).ok();
                    let parsed_ev_type = parsed
                        .as_ref()
                        .and_then(|v| v.get("type").and_then(Value::as_str));
                    if matches!(
                        parsed_ev_type,
                        Some("input_audio_buffer.committed" | "input_audio_buffer.speech_stopped")
                    ) {
                        self.audio_bytes_since_commit.store(0, Ordering::Release);
                    }
                    let mut barge_in_from_thinking_or_tool = false;
                    if parsed_ev_type == Some("input_audio_buffer.speech_started") {
                        self.tool_call_in_response.store(false, Ordering::Release);
                        let mut batch = self.tool_batch.lock().unwrap();
                        barge_in_from_thinking_or_tool =
                            batch.response_in_progress || !batch.unanswered_call_ids.is_empty();
                        batch.on_barge_in();
                    }
                    if parsed_ev_type == Some("response.created") {
                        self.tool_batch.lock().unwrap().reset_for_new_response();
                    }
                    let mut seen = self.seen_tool_calls.lock().await;
                    let raw_events = parse_local_realtime_frame(
                        &text,
                        &mut seen,
                        Some(&self.assistant_speaking),
                        Some(&self.tool_call_in_response),
                    );
                    drop(seen);
                    let mut events = Vec::with_capacity(raw_events.len() + 1);
                    {
                        let mut batch = self.tool_batch.lock().unwrap();
                        for ev in raw_events {
                            let is_audio = matches!(ev, VoiceEvent::AudioPcm24k(_));
                            if let Some(pass_through) = batch.record_or_buffer_tool_call(ev) {
                                events.push(pass_through);
                            } else if is_audio && batch.response_aborted {
                                self.assistant_speaking.store(false, Ordering::Release);
                            }
                        }
                    }
                    if barge_in_from_thinking_or_tool {
                        events.retain(|e| !matches!(e, VoiceEvent::InputSpeechStarted));
                        if !events.iter().any(|e| matches!(e, VoiceEvent::Interrupted)) {
                            events.push(VoiceEvent::Interrupted);
                        }
                    }
                    if parsed_ev_type == Some("response.done") {
                        let status = parsed
                            .as_ref()
                            .and_then(|v| v.get("response"))
                            .and_then(|r| r.get("status"))
                            .and_then(Value::as_str);
                        let aborted = matches!(status, Some("cancelled" | "failed" | "incomplete"));
                        let (flushed_calls, ready, was_aborted, was_locally_aborted) = {
                            let mut batch = self.tool_batch.lock().unwrap();
                            let locally_aborted = batch.response_aborted;
                            let (flushed, ready, was_aborted) = batch.on_response_done(aborted);
                            (flushed, ready, was_aborted, locally_aborted)
                        };
                        if was_locally_aborted
                            || (was_aborted && !matches!(status, Some("incomplete" | "cancelled")))
                        {
                            events.retain(|e| !matches!(e, VoiceEvent::TurnComplete));
                        }
                        if !flushed_calls.is_empty() {
                            let mut combined = flushed_calls;
                            combined.extend(events);
                            events = combined;
                        }
                        match ready {
                            Some(true) => {
                                if !events.iter().any(|e| matches!(e, VoiceEvent::TurnComplete)) {
                                    events.push(VoiceEvent::TurnComplete);
                                }
                            }
                            Some(false) => {
                                self.send_json(&json!({ "type": "response.create" })).await?;
                            }
                            None => {}
                        }
                    }
                    if !events.is_empty() {
                        let mut iter = events.into_iter();
                        let first = iter.next().unwrap();
                        let mut q = self.pending_events.lock().await;
                        for rest in iter {
                            q.push_back(rest);
                        }
                        return Ok(Some(first));
                    }
                }
                Some(Ok(Message::Close(_))) | None => {
                    self.closed.store(true, Ordering::Release);
                    return Ok(None);
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => {
                    self.closed.store(true, Ordering::Release);
                    return Err(format!("local realtime WS read error: {e}"));
                }
            }
        }
    }

    async fn close(&self) -> Result<(), String> {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let mut sink = self.sink.lock().await;
            let _ = sink.send(Message::Close(None)).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice_facade::ToolDefinition;
    use tokio::net::TcpListener;

    #[test]
    fn build_local_realtime_ws_url_normalizes_paths_and_enforces_ssrf() {
        let mut opts = LocalRealtimeConnectOptions {
            base_url: "http://127.0.0.1:8080".into(),
            allow_lan_http: true,
            allow_loopback: true,
            allow_tailscale: true,
            ..Default::default()
        };
        assert_eq!(
            build_local_realtime_ws_url(&opts, "orin-voice-trilingual").unwrap(),
            "ws://127.0.0.1:8080/v1/realtime?model=orin-voice-trilingual"
        );
        opts.base_url = "http://127.0.0.1:8080/v1".into();
        assert_eq!(
            build_local_realtime_ws_url(&opts, "orin-voice-trilingual").unwrap(),
            "ws://127.0.0.1:8080/v1/realtime?model=orin-voice-trilingual"
        );
        opts.base_url = "https://ai.example.com/v1".into();
        assert_eq!(
            build_local_realtime_ws_url(&opts, "orin-voice-trilingual").unwrap(),
            "wss://ai.example.com/v1/realtime?model=orin-voice-trilingual"
        );
        // Public cleartext HTTP must remain blocked even with allow_lan_http=true.
        opts.base_url = "http://api.example.com:8080".into();
        assert!(matches!(
            build_local_realtime_ws_url(&opts, "orin-voice-trilingual"),
            Err(LocalRealtimeError::UrlBlocked(_))
        ));
    }

    #[test]
    fn voice_aliases_and_tone_tag_stripping() {
        assert_eq!(resolve_local_voice("ara"), "serena");
        assert_eq!(resolve_local_voice("alloy"), "serena");
        assert_eq!(resolve_local_voice("rex"), "ryan");
        assert_eq!(resolve_local_voice("vivian"), "vivian");
        assert_eq!(resolve_local_voice("custom-he-01"), "custom-he-01");

        let mut seen = HashSet::new();
        let events = parse_local_realtime_frame(
            &json!({
                "type": "response.output_audio_transcript.delta",
                "delta": "[tone:warm] Good morning!"
            })
            .to_string(),
            &mut seen,
            None,
            None,
        );
        assert_eq!(events.len(), 1);
        match &events[0] {
            VoiceEvent::OutputTranscript(t) => assert_eq!(t.trim(), "Good morning!"),
            other => panic!("expected OutputTranscript, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn loopback_local_realtime_ws_roundtrip_tools_tone_and_barge_in() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_hdr_async(
                tcp,
                |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                 resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    assert_eq!(
                        req.headers().get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer local-test-key")
                    );
                    Ok(resp)
                },
            )
            .await
            .unwrap();

            // 1. session.created + wait for session.update -> reply session.updated
            ws.send(Message::Text(json!({"type": "session.created"}).to_string().into()))
                .await
                .unwrap();
            let first = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let update: Value = serde_json::from_str(&first).unwrap();
            assert_eq!(update["type"], "session.update");
            assert_eq!(update["session"]["voice"], "serena");
            ws.send(Message::Text(json!({"type": "session.updated"}).to_string().into()))
                .await
                .unwrap();

            // 2. Receive PCM append + explicit commit + response.create -> emit transcription + tool call
            let mut saw_append = false;
            let mut saw_commit = false;
            while let Some(Ok(Message::Text(txt))) = ws.next().await {
                let v: Value = serde_json::from_str(&txt).unwrap();
                if v["type"] == "input_audio_buffer.append" {
                    saw_append = true;
                } else if v["type"] == "input_audio_buffer.commit" {
                    assert!(saw_append);
                    saw_commit = true;
                } else if v["type"] == "response.create" && saw_commit {
                    break;
                }
            }
            for ev in [
                json!({"type": "input_audio_buffer.committed"}),
                json!({"type": "input_audio_buffer.speech_stopped"}),
                json!({
                    "type": "conversation.item.input_audio_transcription.completed",
                    "transcript": "מה השעה?",
                    "language": "he",
                    "asr_ms": 58
                }),
                json!({"type": "response.created"}),
                json!({
                    "type": "response.function_call_arguments.done",
                    "call_id": "call_1",
                    "name": "clock_now",
                    "arguments": "{}"
                }),
                json!({
                    "type": "response.done",
                    "response": {
                        "status": "completed",
                        "output": [{"type": "function_call", "call_id": "call_1", "name": "clock_now"}]
                    }
                }),
            ] {
                ws.send(Message::Text(ev.to_string().into())).await.unwrap();
            }

            // 3. Receive function_call_output + response.create -> emit quack.tone + PCM + transcript + response.done
            let mut saw_output = false;
            while let Some(Ok(Message::Text(txt))) = ws.next().await {
                let v: Value = serde_json::from_str(&txt).unwrap();
                if v["type"] == "conversation.item.create"
                    && v["item"]["type"] == "function_call_output"
                {
                    assert_eq!(v["item"]["call_id"], "call_1");
                    saw_output = true;
                } else if v["type"] == "response.create" {
                    assert!(saw_output);
                    break;
                }
            }
            let pcm_b64 = BASE64_STANDARD.encode([1u8, 2, 3, 4]);
            for ev in [
                json!({"type": "quack.tone", "tone": "warm", "instructions": "speak warmly"}),
                json!({"type": "response.created"}),
                json!({"type": "response.output_audio.delta", "delta": pcm_b64}),
                json!({
                    "type": "response.output_audio_transcript.delta",
                    "delta": "[tone:warm] השעה עשר."
                }),
                json!({"type": "response.done", "response": {"status": "completed", "output": []}}),
            ] {
                ws.send(Message::Text(ev.to_string().into())).await.unwrap();
            }

            // 4. Expect response.cancel on barge-in interrupt()
            let cancel_txt = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let cancel: Value = serde_json::from_str(&cancel_txt).unwrap();
            assert_eq!(cancel["type"], "response.cancel");
        });

        let cfg = VoiceSessionConfig {
            model: DEFAULT_LOCAL_REALTIME_MODEL.into(),
            system_instruction: "Be calm and concise.".into(),
            voice: "ara".into(),
            tools: vec![ToolDefinition::new("clock_now").with_description("Get current time")],
            manual_vad: false,
        };
        let opts = LocalRealtimeConnectOptions {
            base_url: format!("http://{addr}"),
            api_key: Some("local-test-key".into()),
            allow_lan_http: true,
            allow_loopback: true,
            allow_tailscale: true,
            uplink_batch_ms: 0,
            ..Default::default()
        };

        let sess = OpenAiRealtimeVoiceSession::connect(cfg, opts).await.unwrap();
        assert!(matches!(
            sess.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::SessionReady)
        ));

        // Send 100 ms of PCM16 (3200 bytes) + commit
        sess.send_pcm16_16k(&vec![0x11u8; 3200]).await.unwrap();
        sess.commit_audio().await.unwrap();

        let mut got_tool = false;
        let mut got_input = false;
        for _ in 0..8 {
            match sess.next_event(Duration::from_secs(2)).await.unwrap() {
                Some(VoiceEvent::InputTranscriptComplete(Some(t))) => {
                    assert_eq!(t, "מה השעה?");
                    got_input = true;
                }
                Some(VoiceEvent::ToolCall { call_id, name, .. }) => {
                    assert_eq!(call_id, "call_1");
                    assert_eq!(name, "clock_now");
                    got_tool = true;
                    break;
                }
                Some(_) => {}
                None => break,
            }
        }
        assert!(got_input && got_tool);

        sess.send_tool_response("call_1", "clock_now", json!({"time": "10:00"}))
            .await
            .unwrap();

        let mut got_audio = false;
        let mut caption = String::new();
        let mut got_done = false;
        for _ in 0..8 {
            match sess.next_event(Duration::from_secs(2)).await.unwrap() {
                Some(VoiceEvent::AudioPcm24k(b)) => {
                    assert_eq!(b, vec![1, 2, 3, 4]);
                    got_audio = true;
                }
                Some(VoiceEvent::OutputTranscript(s)) => caption.push_str(&s),
                Some(VoiceEvent::TurnComplete) => {
                    got_done = true;
                    break;
                }
                Some(_) => {}
                None => break,
            }
        }
        assert!(got_audio && got_done);
        assert_eq!(caption.trim(), "השעה עשר.");
        assert!(!caption.contains("tone:"));

        sess.interrupt().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn speech_started_emits_interrupted_during_thinking_and_pending_tool_call() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(Message::Text(json!({"type": "session.created"}).to_string().into()))
                .await
                .unwrap();
            let _ = ws.next().await.unwrap().unwrap(); // session.update
            ws.send(Message::Text(json!({"type": "session.updated"}).to_string().into()))
                .await
                .unwrap();

            // 1. Speech started while idle (Listening) must NOT emit Interrupted.
            ws.send(Message::Text(
                json!({"type": "input_audio_buffer.speech_started"}).to_string().into(),
            ))
            .await
            .unwrap();
            // 2. Response starts (Thinking) then user barges in BEFORE audio starts -> MUST emit Interrupted!
            ws.send(Message::Text(
                json!({"type": "response.created"}).to_string().into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({"type": "input_audio_buffer.speech_started"}).to_string().into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({"type": "response.done", "response": {"status": "cancelled"}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            // 3. Tool call emitted and pending locally -> user barges in -> MUST emit Interrupted!
            ws.send(Message::Text(
                json!({"type": "response.created"}).to_string().into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({
                    "type": "response.function_call_arguments.done",
                    "call_id": "call_sound",
                    "name": "sounds.play",
                    "arguments": "{\"subject\":\"cat\"}"
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({
                    "type": "response.done",
                    "response": {"status": "completed", "output": [{"type": "function_call", "call_id": "call_sound"}]}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({"type": "input_audio_buffer.speech_started"}).to_string().into(),
            ))
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        });

        let cfg = VoiceSessionConfig {
            model: DEFAULT_LOCAL_REALTIME_MODEL.into(),
            system_instruction: "Be concise.".into(),
            voice: "serena".into(),
            tools: vec![],
            manual_vad: false,
        };
        let opts = LocalRealtimeConnectOptions {
            base_url: format!("http://{addr}"),
            api_key: None,
            allow_lan_http: true,
            allow_loopback: true,
            allow_tailscale: true,
            uplink_batch_ms: 0,
            ..Default::default()
        };
        let sess = OpenAiRealtimeVoiceSession::connect(cfg, opts).await.unwrap();
        assert!(matches!(
            sess.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::SessionReady)
        ));
        // Idle speech_started emits InputSpeechStarted (NOT Interrupted);
        // Thinking speech_started emits Interrupted.
        assert!(matches!(
            sess.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechStarted)
        ));
        assert!(matches!(
            sess.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::Interrupted)
        ));
        // ToolCall arrives, then speech_started during pending tool emits Interrupted
        assert!(matches!(
            sess.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::ToolCall { ref name, .. }) if name == "sounds.play"
        ));
        assert!(matches!(
            sess.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::Interrupted)
        ));
        server.await.unwrap();
    }

    #[test]
    fn realtime_response_done_statuses_transcription_failed_and_aborted_batch_drop() {
        assert!(is_benign_realtime_race_error(
            "conversation_already_has_active_response",
            "Conversation already has an active response"
        ));
        let mut seen = HashSet::new();
        let failed = parse_local_realtime_frame(
            &json!({"type": "response.done", "response": {"status": "failed"}}).to_string(),
            &mut seen,
            None,
            None,
        );
        assert!(matches!(
            failed.as_slice(),
            [VoiceEvent::Error(msg)] if msg == "realtime response failed"
        ));

        let incomplete_with_output = parse_local_realtime_frame(
            &json!({
                "type": "response.done",
                "response": {"status": "incomplete", "output": [{"type": "message"}]}
            })
            .to_string(),
            &mut seen,
            None,
            None,
        );
        assert!(matches!(
            incomplete_with_output.as_slice(),
            [VoiceEvent::TurnComplete]
        ));

        let incomplete_empty = parse_local_realtime_frame(
            &json!({
                "type": "response.done",
                "response": {"status": "incomplete", "output": []}
            })
            .to_string(),
            &mut seen,
            None,
            None,
        );
        assert!(matches!(incomplete_empty.as_slice(), [VoiceEvent::Error(_)]));

        let cancelled = parse_local_realtime_frame(
            &json!({"type": "response.done", "response": {"status": "cancelled"}}).to_string(),
            &mut seen,
            None,
            None,
        );
        assert!(matches!(cancelled.as_slice(), [VoiceEvent::TurnComplete]));

        let asr_failed = parse_local_realtime_frame(
            &json!({
                "type": "conversation.item.input_audio_transcription.failed",
                "error": {"message": "decoder crashed"}
            })
            .to_string(),
            &mut seen,
            None,
            None,
        );
        assert!(
            asr_failed.is_empty(),
            "non-fatal auxiliary ASR failure must log only and not kill live session: {asr_failed:?}"
        );

        let mut batch = RealtimeToolBatchState::default();
        batch.reset_for_new_response();
        batch.on_barge_in();
        assert!(batch.response_aborted);
        assert!(batch
            .record_or_buffer_tool_call(VoiceEvent::AudioPcm24k(vec![1, 2, 3, 4]))
            .is_none());
        assert!(batch
            .record_or_buffer_tool_call(VoiceEvent::OutputTranscript("trailing".into()))
            .is_none());
        assert!(batch
            .record_or_buffer_tool_call(VoiceEvent::ToolCall {
                call_id: "c1".into(),
                name: "timer".into(),
                arguments: json!({})
            })
            .is_none());
        batch.on_response_done(true);
        assert!(!batch.response_aborted);
    }

    #[tokio::test]
    async fn realtime_commit_audio_guarded_denial_sends_zero_frames_and_allowed_sends_response_create() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let received_types: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let recv_srv = Arc::clone(&received_types);

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let _update = ws.next().await;
            ws.send(Message::Text(
                json!({"type": "session.updated"}).to_string().into(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(txt))) = ws.next().await {
                if let Ok(v) = serde_json::from_str::<Value>(&txt)
                    && let Some(ty) = v.get("type").and_then(Value::as_str)
                {
                    recv_srv.lock().unwrap().push(ty.to_string());
                }
            }
        });

        let cfg = VoiceSessionConfig {
            model: DEFAULT_LOCAL_REALTIME_MODEL.into(),
            system_instruction: "test".into(),
            voice: "serena".into(),
            tools: vec![],
            manual_vad: true,
        };
        let opts = LocalRealtimeConnectOptions {
            base_url: format!("http://{addr}"),
            allow_lan_http: true,
            allow_loopback: true,
            allow_tailscale: true,
            uplink_batch_ms: 200,
            ..Default::default()
        };
        let sess = OpenAiRealtimeVoiceSession::connect(cfg, opts).await.unwrap();
        assert!(sess.drops_aborted_output_internally());

        // Buffer 120 ms (3840 bytes < 200 ms batch target = 6400 bytes, >= MIN_COMMIT_PCM16_BYTES)
        sess.send_pcm16_16k(&vec![7u8; 3_840]).await.unwrap();
        // Denied authorizer must send ZERO frames (not even input_audio_buffer.append).
        let denied = sess
            .commit_audio_guarded(Arc::new(|_enqueue| Ok(false)))
            .await
            .unwrap();
        assert!(!denied);
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            received_types.lock().unwrap().is_empty(),
            "denied commit_audio_guarded sent unexpected frames: {:?}",
            received_types.lock().unwrap()
        );

        // Allowed authorizer flushes append, commits, and sends response.create.
        let allowed = sess
            .commit_audio_guarded(Arc::new(|enqueue| {
                enqueue()?;
                Ok(true)
            }))
            .await
            .unwrap();
        assert!(allowed);
        tokio::time::sleep(Duration::from_millis(50)).await;
        sess.close().await.unwrap();
        server.await.unwrap();
        assert_eq!(
            *received_types.lock().unwrap(),
            vec![
                "input_audio_buffer.append",
                "input_audio_buffer.commit",
                "response.create"
            ]
        );
    }

    #[tokio::test]
    async fn quick_barge_in_commit_sends_response_create_while_prior_response_is_aborted() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let received_types = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recv_srv = Arc::clone(&received_types);

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let _update = ws.next().await;
            ws.send(Message::Text(
                json!({"type": "session.updated"}).to_string().into(),
            ))
            .await
            .unwrap();
            // Simulate an active assistant response followed by user barge-in BEFORE response.done.
            ws.send(Message::Text(
                json!({"type": "response.created"}).to_string().into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({"type": "input_audio_buffer.speech_started"})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(txt))) = ws.next().await {
                if let Ok(v) = serde_json::from_str::<Value>(&txt)
                    && let Some(ty) = v.get("type").and_then(Value::as_str)
                {
                    recv_srv.lock().unwrap().push(ty.to_string());
                }
            }
        });

        let cfg = VoiceSessionConfig {
            model: DEFAULT_LOCAL_REALTIME_MODEL.into(),
            system_instruction: "test".into(),
            voice: "serena".into(),
            tools: vec![],
            manual_vad: true,
        };
        let opts = LocalRealtimeConnectOptions {
            base_url: format!("http://{addr}"),
            allow_lan_http: true,
            allow_loopback: true,
            allow_tailscale: true,
            ..Default::default()
        };
        let sess = OpenAiRealtimeVoiceSession::connect(cfg, opts).await.unwrap();
        assert!(matches!(
            sess.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::SessionReady)
        ));
        let ev = sess
            .next_event(Duration::from_secs(2))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(ev, VoiceEvent::Interrupted));

        // Immediately commit user's follow-up audio BEFORE any response.done(cancelled) arrives.
        sess.send_pcm16_16k(&vec![9u8; 3_840]).await.unwrap();
        sess.commit_audio().await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        sess.close().await.unwrap();
        server.await.unwrap();

        let sent = received_types.lock().unwrap().clone();
        assert!(
            sent.iter().any(|t| t == "response.create"),
            "quick post-barge-in commit must send response.create even while aborted response is still winding down: {sent:?}"
        );
    }

    #[test]
    fn local_realtime_error_fallback_helpers_preserve_config_errors_and_allow_auto_fallback() {
        let transport = LocalRealtimeError::Transport("no route to host".into());
        let auth = LocalRealtimeError::AuthRefused {
            status: 401,
            detail: "bad token".into(),
        };
        let proto = LocalRealtimeError::Protocol("bad frame".into());
        let invalid = LocalRealtimeError::InvalidConfig("empty base_url".into());
        let blocked = LocalRealtimeError::UrlBlocked("public http".into());

        for err in [&transport, &auth, &proto] {
            assert!(err.is_fallback_eligible());
            assert!(err.is_auto_fallback_eligible());
        }
        for err in [&invalid, &blocked] {
            assert!(!err.is_fallback_eligible());
            assert!(err.is_auto_fallback_eligible());
        }
        assert_eq!(
            effective_tcp_connect_timeout(Duration::from_secs(12)),
            DEFAULT_LAN_CONNECT_TIMEOUT
        );
        assert_eq!(
            effective_tcp_connect_timeout(Duration::from_millis(250)),
            Duration::from_millis(250)
        );
    }

    #[tokio::test]
    async fn local_realtime_offline_target_fails_fast_with_fallback_eligible_transport_error() {
        // Bind and immediately drop a loopback listener to obtain a closed local port.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = listener.local_addr().unwrap();
        drop(listener);

        let cfg = VoiceSessionConfig {
            model: DEFAULT_LOCAL_REALTIME_MODEL.into(),
            system_instruction: "test".into(),
            voice: "serena".into(),
            tools: vec![],
            manual_vad: false,
        };
        let opts = LocalRealtimeConnectOptions {
            base_url: format!("http://{closed_addr}"),
            allow_lan_http: true,
            allow_loopback: true,
            allow_tailscale: true,
            setup_timeout: Duration::from_secs(12),
            ..Default::default()
        };
        let started = Instant::now();
        let err = match OpenAiRealtimeVoiceSession::connect(cfg, opts).await {
            Ok(_) => panic!("closed loopback port must fail to connect"),
            Err(err) => err,
        };
        assert!(
            started.elapsed() < DEFAULT_LAN_CONNECT_TIMEOUT + Duration::from_millis(500),
            "offline local target took {:?} instead of failing within LAN connect timeout",
            started.elapsed()
        );
        assert!(matches!(err, LocalRealtimeError::Transport(_)), "{err:?}");
        assert!(err.is_fallback_eligible());
        assert!(err.is_auto_fallback_eligible());
    }
}
