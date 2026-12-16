// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Pure-Rust `tokio-tungstenite` Grok Voice Realtime WebSocket session (`wss://api.x.ai/v1/realtime`)
//! authenticated via Sign in with xAI (`xai_oauth` SuperGrok / X Subscription) or optional `XAI_API_KEY`.
//!
//! Uses native 16 kHz mono PCM16 uplink, native 24 kHz mono PCM16 downlink, and native OpenAI-Realtime
//! function calling directly inside the voice model (zero WebRTC overhead and zero extra brain roundtrip).
//!
//! **100% SILENT BY DESIGN:** Never opens physical audio hardware.

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use futures_util::{SinkExt, StreamExt};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use reqwest::redirect::Policy;
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use crate::voice::{
    DEFAULT_UPLINK_BATCH_MS, PcmUplinkBatcher, ToolDefinition, VoiceEvent, VoiceSession,
    VoiceSessionConfig, WavStats, ensure_rustls_crypto_provider, write_and_analyze_pcm16_wav,
};
use crate::xai_auth::{
    XAI_API_BASE_URL, XaiAuthError, XaiFlockRefreshHook,
    resolve_xai_access_token_after_unauthorized, resolve_xai_access_token_with_flock,
};

/// Default Grok Voice Realtime model ID.
pub const DEFAULT_XAI_LIVE_MODEL: &str = "grok-voice-latest";

/// Default prebuilt Grok Voice name.
pub const DEFAULT_XAI_LIVE_VOICE: &str = "ara";

/// Supported flagship prebuilt voices for Grok Voice Realtime (all multilingual EN/HE/RU).
pub const GROK_LIVE_VOICES: &[&str] = &["ara", "eve", "rex", "sal", "leo"];

const CLIENT_SECRET_TTL_SECS: u64 = 300;
const END_OF_TURN_SILENCE_MS: u32 = 500;
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const SETUP_ACK_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_HTTP_BODY_BYTES: usize = 64 * 1024;
/// Minimum 16 kHz mono PCM16 bytes (100 ms) required by Realtime `input_audio_buffer.commit`.
const MIN_COMMIT_PCM16_BYTES: usize = 3_200;

/// Normalize a requested voice name into the Grok Voice catalog (defaulting to `"ara"`).
pub fn resolve_xai_live_voice(requested: &str) -> &'static str {
    let trimmed = requested.trim();
    for &v in GROK_LIVE_VOICES {
        if v.eq_ignore_ascii_case(trimmed) {
            return v;
        }
    }
    DEFAULT_XAI_LIVE_VOICE
}

/// Structured error from opening or running a Grok Voice session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XaiLiveError {
    QuotaExhausted { status: u16, detail: String },
    AuthRefused { status: u16, detail: String },
    MissingCredentials(String),
    Transport(String),
    Protocol(String),
}

impl XaiLiveError {
    /// Whether `auto` voice routing should transparently fail over to the next provider.
    pub fn is_fallback_eligible(&self) -> bool {
        matches!(
            self,
            Self::QuotaExhausted { .. }
                | Self::AuthRefused { .. }
                | Self::MissingCredentials(_)
                | Self::Transport(_)
        )
    }

    /// Short machine-readable tag for `TurnTrace` / `log::kv`.
    pub fn kind_tag(&self) -> &'static str {
        match self {
            Self::QuotaExhausted { .. } => "xai_quota_exhausted",
            Self::AuthRefused { .. } => "xai_auth_refused",
            Self::MissingCredentials(_) => "xai_missing_credentials",
            Self::Transport(_) => "xai_transport_error",
            Self::Protocol(_) => "xai_protocol_error",
        }
    }
}

impl fmt::Display for XaiLiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QuotaExhausted { status, detail } => {
                write!(f, "Grok Voice quota exhausted (HTTP {status}): {detail}")
            }
            Self::AuthRefused { status, detail } => {
                write!(f, "Grok Voice refused sign-in (HTTP {status}): {detail}")
            }
            Self::MissingCredentials(msg) => write!(f, "Grok Voice credentials unavailable: {msg}"),
            Self::Transport(msg) => write!(f, "Grok Voice transport error: {msg}"),
            Self::Protocol(msg) => write!(f, "Grok Voice protocol error: {msg}"),
        }
    }
}

impl std::error::Error for XaiLiveError {}

impl From<XaiAuthError> for XaiLiveError {
    fn from(err: XaiAuthError) -> Self {
        match err {
            XaiAuthError::Missing
            | XaiAuthError::ReloginRequired(_)
            | XaiAuthError::OwnerUnavailable(_) => Self::MissingCredentials(err.to_string()),
            XaiAuthError::TierDenied(detail) => Self::AuthRefused {
                status: 403,
                detail,
            },
            XaiAuthError::RateLimited { detail, .. } => Self::QuotaExhausted {
                status: 429,
                detail,
            },
            XaiAuthError::Http { status, detail } if matches!(status, 400 | 401 | 403) => {
                Self::AuthRefused { status, detail }
            }
            other => Self::Transport(other.to_string()),
        }
    }
}

/// Connection tuning for [`GrokRealtimeVoiceSession`].
#[derive(Clone)]
pub struct XaiVoiceConnectOptions {
    pub api_base_url: String,
    pub issuer_override: Option<String>,
    pub uplink_batch_ms: u32,
    pub silence_duration_ms: u32,
    pub setup_timeout: Duration,
    pub broker_from_owner: Option<XaiFlockRefreshHook>,
    pub on_rotated_broadcast: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl fmt::Debug for XaiVoiceConnectOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XaiVoiceConnectOptions")
            .field("api_base_url", &self.api_base_url)
            .field("issuer_override", &self.issuer_override)
            .field("uplink_batch_ms", &self.uplink_batch_ms)
            .field("silence_duration_ms", &self.silence_duration_ms)
            .field("setup_timeout", &self.setup_timeout)
            .finish()
    }
}

impl Default for XaiVoiceConnectOptions {
    fn default() -> Self {
        Self {
            api_base_url: XAI_API_BASE_URL.to_string(),
            issuer_override: None,
            uplink_batch_ms: DEFAULT_UPLINK_BATCH_MS,
            silence_duration_ms: END_OF_TURN_SILENCE_MS,
            setup_timeout: SETUP_ACK_TIMEOUT,
            broker_from_owner: None,
            on_rotated_broadcast: None,
        }
    }
}

/// Convert Quack `ToolDefinition`s into OpenAI-Realtime function tool declarations for `session.update`.
pub fn to_grok_realtime_tools(tools: &[ToolDefinition]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            json!({
                "type": "function",
                "name": t.name,
                "description": crate::voice_openai_codex::enrich_realtime_tool_description(
                    &t.name,
                    t.description.as_deref(),
                ),
                "parameters": t.parameters.clone().unwrap_or_else(|| json!({"type": "object", "properties": {}})),
            })
        })
        .collect()
}

/// Construct the exact system instruction string sent to Grok Voice (`grok-voice-latest`),
/// also used by `voice.rs` to stamp an accurate `TurnTrace.prompt_sha256`.
pub fn build_grok_voice_instructions(base_instruction: &str) -> String {
    let grok_discipline = "\
GROK VOICE STYLE & TOOL DISCIPLINE:
- Speak like a calm, concise adult in the room: 1-2 short spoken sentences max unless asked for detail.
- Call tools SILENTLY first with ZERO pre-tool filler (never say \"Checking\", \"Let me check\", \"One moment\", or \"בודק את זה\" before invoking a tool).
- For weather, give only current temperature and sky plus today's high/low in Celsius/metric unless the user explicitly asked for Fahrenheit or a multi-day forecast; never recite a multi-day essay.
- When `sounds` returns `status: \"playing\"`, `\"replaying\"`, or `\"playing_alternate\"`, ALWAYS speak ONLY the exact 2-3 word `lead_in` (or a 2-3 word lead-in naming the subject in the user's language, e.g. \"Here's a cat.\" or \"הנה חתול.\") and stop immediately so the real audio clip plays right after your voice. Never imitate the animal/object sound yourself (no \"Meow\", \"Woof\", or \"מיאו\") and NEVER add cheerleader sign-offs or extra filler such as \"Enjoy!\", \"Listen!\", \"Here you go!\", \"תהנו!\", or \"שימו לב!\".";
    let trimmed = base_instruction.trim();
    if trimmed.is_empty() {
        grok_discipline.to_string()
    } else {
        format!("{grok_discipline}\n\n{trimmed}")
    }
}

/// Build the initial `session.update` frame sent right after opening the Grok Voice WebSocket.
pub fn build_grok_session_update(cfg: &VoiceSessionConfig, silence_duration_ms: u32) -> Value {
    let voice = resolve_xai_live_voice(&cfg.voice);
    let instructions = if cfg.tools.is_empty() {
        cfg.system_instruction.trim().to_string()
    } else {
        build_grok_voice_instructions(&cfg.system_instruction)
    };
    let mut session = json!({
        "voice": voice,
        "instructions": instructions,
        "audio": {
            "input": {
                "format": { "type": "audio/pcm", "rate": 16_000 },
                "transcription": { "model": "grok-transcribe" },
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
            "silence_duration_ms": silence_duration_ms,
        });
    }
    json!({
        "type": "session.update",
        "session": session,
    })
}

/// Mint a short-lived realtime client secret via `POST {api_base_url}/realtime/client_secrets`.
pub async fn mint_xai_client_secret(
    api_base_url: &str,
    bearer: &str,
) -> Result<String, XaiLiveError> {
    ensure_rustls_crypto_provider();
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|e| XaiLiveError::Transport(e.to_string()))?;

    let url = format!("{}/realtime/client_secrets", api_base_url.trim_end_matches('/'));
    let auth_val = HeaderValue::from_str(&format!("Bearer {}", bearer.trim()))
        .map_err(|e| XaiLiveError::AuthRefused {
            status: 400,
            detail: format!("invalid bearer header: {e}"),
        })?;
    let resp = client
        .post(&url)
        .header(AUTHORIZATION, auth_val)
        .header(CONTENT_TYPE, "application/json")
        .json(&json!({ "expires_after": { "seconds": CLIENT_SECRET_TTL_SECS } }))
        .send()
        .await
        .map_err(|e| XaiLiveError::Transport(e.without_url().to_string()))?;

    let status = resp.status().as_u16();
    let mut body = Vec::new();
    let mut resp = resp;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| XaiLiveError::Transport(e.without_url().to_string()))?
    {
        let rem = MAX_HTTP_BODY_BYTES.saturating_sub(body.len());
        if rem == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..chunk.len().min(rem)]);
    }
    let detail = String::from_utf8_lossy(&body).trim().chars().take(400).collect::<String>();

    if status == 429 {
        return Err(XaiLiveError::QuotaExhausted { status, detail });
    }
    if matches!(status, 400 | 401 | 403) {
        return Err(XaiLiveError::AuthRefused { status, detail });
    }
    if !(200..300).contains(&status) {
        return Err(XaiLiveError::Transport(format!("HTTP {status}: {detail}")));
    }

    let parsed: Value = serde_json::from_slice(&body)
        .map_err(|e| XaiLiveError::Protocol(format!("invalid client_secret json: {e}")))?;
    let token = parsed
        .get("value")
        .and_then(Value::as_str)
        .or_else(|| {
            parsed
                .get("client_secret")
                .and_then(|s| s.get("value"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| XaiLiveError::Protocol("xAI returned no realtime client secret".into()))?;
    Ok(token.to_string())
}

fn realtime_ws_url(api_base_url: &str, model: &str) -> String {
    let trimmed = api_base_url.trim().trim_end_matches('/');
    let ws_root = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        trimmed.to_string()
    };
    let effective_model = if model.trim().is_empty() || model.starts_with("models/gemini") {
        DEFAULT_XAI_LIVE_MODEL
    } else {
        model.trim()
    };
    format!("{ws_root}/realtime?model={effective_model}")
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
type WsSink = futures_util::stream::SplitSink<WsStream, Message>;
type WsSource = futures_util::stream::SplitStream<WsStream>;

/// Tracks in-flight parallel tool calls within one Grok model response so:
/// 1. While `response_in_progress` is true, `ToolCall` events are buffered and flushed atomically on
///    `response.done`, guaranteeing every sibling ID is already registered before the voice bridge
///    calls `has_pending_batch_siblings(...)` (no solo `conversation_end(not_addressed)` deadlock
///    and no premature `QuackVoicePauseMic`).
/// 2. Continuation (`response.create` or silent `TurnComplete`) waits until BOTH `response.done`
///    has arrived AND every parallel `function_call` in that response is answered or settled.
/// 3. Server barge-in (`input_audio_buffer.speech_started`) or aborted `response.done`
///    (`cancelled`/`failed`/`incomplete`) resets the batch cleanly so stale calls never fire.
#[derive(Debug, Default)]
struct GrokToolBatchState {
    response_in_progress: bool,
    response_aborted: bool,
    unanswered_call_ids: Vec<String>,
    buffered_tool_calls: Vec<VoiceEvent>,
    continuation_pending: bool,
    all_outputs_silent: bool,
    submitted_count: usize,
}

impl GrokToolBatchState {
    fn reset_for_new_response(&mut self) {
        self.response_in_progress = true;
        self.response_aborted = false;
        self.unanswered_call_ids.clear();
        self.buffered_tool_calls.clear();
        self.continuation_pending = false;
        self.all_outputs_silent = true;
        self.submitted_count = 0;
    }

    /// Invoked on server barge-in (`input_audio_buffer.speech_started`) and local `interrupt()`.
    /// Drops any buffered/pending tool calls immediately while keeping `response_in_progress` true
    /// (with `response_aborted = true`) until the cancelled `response.done` arrives so trailing
    /// `response.output_item.done` / `response.function_call_arguments.done` frames from the
    /// cancelled response cannot leak out as executable `VoiceEvent::ToolCall`s.
    fn on_barge_in(&mut self) {
        let was_in_progress = self.response_in_progress;
        *self = Self::default();
        if was_in_progress {
            self.response_in_progress = true;
            self.response_aborted = true;
        }
    }

    /// Register one incoming `VoiceEvent::ToolCall`. Drops calls belonging to a barged-in/aborted
    /// response; while `response_in_progress` is true, buffers the event until `response.done` so
    /// parallel batches are delivered with complete sibling sets.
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

    /// Record one submitted tool response batch; returns `Some(all_silent)` when BOTH
    /// `response.done` has arrived AND every sibling call in the batch is answered.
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

    /// Mark cancelled tool IDs settled; returns `Some(all_silent)` if that completes a held batch.
    fn settle_cancelled(&mut self, call_ids: &[String]) -> Option<bool> {
        self.unanswered_call_ids
            .retain(|id| !call_ids.contains(id));
        self.take_ready_continuation()
    }

    /// Mark `response.done` received; returns `(flushed_tool_calls, ready_continuation, was_aborted)`.
    /// On an aborted (`cancelled` / `failed` / `incomplete` or barged-in) response, drops all
    /// buffered calls and resets the batch so no stale tool call, `TurnComplete`, or `response.create` fires.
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

/// Pure-Rust `tokio-tungstenite` Grok Voice Realtime session implementing [`VoiceSession`].
pub struct GrokRealtimeVoiceSession {
    sink: Mutex<WsSink>,
    source: Mutex<WsSource>,
    batcher: Mutex<PcmUplinkBatcher>,
    pending_events: Mutex<VecDeque<VoiceEvent>>,
    pending_notify: Notify,
    seen_tool_calls: Mutex<HashSet<String>>,
    tool_batch: std::sync::Mutex<GrokToolBatchState>,
    assistant_speaking: AtomicBool,
    tool_call_in_response: AtomicBool,
    manual_vad: bool,
    audio_bytes_since_commit: AtomicUsize,
    closed: AtomicBool,
}

impl GrokRealtimeVoiceSession {
    /// Connect using stored Sign in with xAI credentials from `<state_dir>/ai-auth.json`,
    /// proactively refreshing (and retrying once on 401/403 with forced refresh).
    pub async fn connect_from_state_dir(
        state_dir: &Path,
        cfg: VoiceSessionConfig,
        opts: XaiVoiceConnectOptions,
    ) -> Result<Self, XaiLiveError> {
        let initial = resolve_xai_access_token_with_flock(
            state_dir,
            opts.issuer_override.as_deref(),
            false,
            opts.broker_from_owner.clone(),
            opts.on_rotated_broadcast.clone(),
        )
        .await?;

        let secret = match mint_xai_client_secret(&opts.api_base_url, &initial.access_token).await {
            Ok(tok) => tok,
            Err(XaiLiveError::AuthRefused {
                status: 401 | 403, ..
            }) => {
                // Force one coalesced token refresh and retry minting (handles early server-side revocation).
                let refreshed = resolve_xai_access_token_after_unauthorized(
                    state_dir,
                    opts.issuer_override.as_deref(),
                    &initial.access_token,
                    opts.broker_from_owner.clone(),
                    opts.on_rotated_broadcast.clone(),
                )
                .await?;
                if refreshed.access_token == initial.access_token {
                    return Err(XaiLiveError::AuthRefused {
                        status: 401,
                        detail: "xAI OAuth token refused even after refresh".into(),
                    });
                }
                mint_xai_client_secret(&opts.api_base_url, &refreshed.access_token).await?
            }
            Err(err) => return Err(err),
        };

        let ws_url = realtime_ws_url(&opts.api_base_url, &cfg.model);
        Self::connect_with_client_secret(&ws_url, &secret, cfg, opts).await
    }

    /// Connect directly to a Grok Voice Realtime WebSocket using an already-minted client secret
    /// (used both in production after minting and in deterministic offline loopback tests).
    pub async fn connect_with_client_secret(
        ws_url: &str,
        client_secret: &str,
        cfg: VoiceSessionConfig,
        opts: XaiVoiceConnectOptions,
    ) -> Result<Self, XaiLiveError> {
        ensure_rustls_crypto_provider();
        let mut req = ws_url
            .into_client_request()
            .map_err(|e| XaiLiveError::Transport(format!("invalid ws url: {e}")))?;
        let proto = HeaderValue::from_str(&format!("xai-client-secret.{}", client_secret.trim()))
            .map_err(|e| XaiLiveError::AuthRefused {
                status: 400,
                detail: format!("invalid client secret subprotocol: {e}"),
            })?;
        req.headers_mut().insert("sec-websocket-protocol", proto);

        let (ws_stream, _) =
            tokio::time::timeout(opts.setup_timeout, tokio_tungstenite::connect_async(req))
                .await
                .map_err(|_| {
                    XaiLiveError::Transport(format!(
                        "timed out after {}s connecting to Grok Voice WS",
                        opts.setup_timeout.as_secs()
                    ))
                })?
                .map_err(|e| {
                    XaiLiveError::Transport(format!("Grok WebSocket connect failed: {e}"))
                })?;

        let (mut sink, mut source) = ws_stream.split();
        let update_frame = build_grok_session_update(&cfg, opts.silence_duration_ms);
        sink.send(Message::Text(update_frame.to_string().into()))
            .await
            .map_err(|e| XaiLiveError::Transport(format!("send session.update: {e}")))?;

        // Gate connect() on `session.updated` (mirrors Gemini Live `setupComplete`).
        let mut queued = VecDeque::new();
        let mut seen_tools = HashSet::new();
        let setup_res = tokio::time::timeout(opts.setup_timeout, async {
            let setup_tool_in_resp = AtomicBool::new(false);
            while let Some(frame) = source.next().await {
                match frame {
                    Ok(Message::Text(text)) => {
                        let parsed_events = parse_grok_frame_with_state(
                            &text,
                            &mut seen_tools,
                            None,
                            Some(&setup_tool_in_resp),
                        );
                        let mut ready = false;
                        for ev in parsed_events {
                            match ev {
                                VoiceEvent::SessionReady => ready = true,
                                VoiceEvent::Error(msg) => return Err(XaiLiveError::Protocol(msg)),
                                other => queued.push_back(other),
                            }
                        }
                        if ready {
                            return Ok(());
                        }
                    }
                    Ok(Message::Close(frame)) => {
                        return Err(XaiLiveError::Protocol(format!(
                            "Grok WebSocket closed before session.updated: {frame:?}"
                        )));
                    }
                    Ok(_) => {}
                    Err(e) => {
                        return Err(XaiLiveError::Transport(format!(
                            "Grok WebSocket read error during setup: {e}"
                        )));
                    }
                }
            }
            Err(XaiLiveError::Transport(
                "Grok WebSocket ended before session.updated".into(),
            ))
        })
        .await;

        match setup_res {
            Ok(Ok(())) => {
                // INVARIANT: Every `VoiceSession` MUST yield `VoiceEvent::SessionReady` on its
                // first `next_event()` call after `connect()` returns so the voice bridge opens
                // microphone PCM uplink immediately (otherwise all mic frames drop on full channel).
                queued.push_front(VoiceEvent::SessionReady);
                Ok(Self {
                    sink: Mutex::new(sink),
                    source: Mutex::new(source),
                    batcher: Mutex::new(PcmUplinkBatcher::new(opts.uplink_batch_ms)),
                    pending_events: Mutex::new(queued),
                    pending_notify: Notify::new(),
                    seen_tool_calls: Mutex::new(seen_tools),
                    tool_batch: std::sync::Mutex::new(GrokToolBatchState::default()),
                    assistant_speaking: AtomicBool::new(false),
                    tool_call_in_response: AtomicBool::new(false),
                    manual_vad: cfg.manual_vad,
                    audio_bytes_since_commit: AtomicUsize::new(0),
                    closed: AtomicBool::new(false),
                })
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Err(XaiLiveError::Transport(format!(
                "timed out after {}s waiting for Grok Voice session.updated",
                opts.setup_timeout.as_secs()
            ))),
        }
    }

    async fn send_json(&self, payload: &Value) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Err("Grok Voice session is closed".into());
        }
        let text = payload.to_string();
        let mut sink = self.sink.lock().await;
        sink.send(Message::Text(text.into()))
            .await
            .map_err(|e| format!("Grok WebSocket send error: {e}"))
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

fn is_benign_grok_race_error(code: &str, message: &str) -> bool {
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

/// Returns true when a Grok `response.done` payload emitted any function call, meaning it is an
/// intermediate tool sub-turn rather than final turn end (even if the model also spoke pre-tool
/// filler such as "Checking..." in the same response).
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

/// Parse one Grok Voice Realtime JSON frame into ordered Quack [`VoiceEvent`]s.
pub fn parse_grok_frame(
    raw: &str,
    seen_tool_calls: &mut HashSet<String>,
    assistant_speaking: Option<&AtomicBool>,
) -> Vec<VoiceEvent> {
    parse_grok_frame_with_state(raw, seen_tool_calls, assistant_speaking, None)
}

fn parse_grok_frame_with_state(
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
            if let Some(delta) = parsed.get("delta").and_then(Value::as_str)
                && !delta.is_empty()
            {
                out.push(VoiceEvent::OutputTranscript(delta.to_string()));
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
            log::warn!(
                event = "xai_grok_input_transcription_failed";
                "Grok input transcription failed"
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
                .unwrap_or("Grok Voice realtime error");
            if is_benign_grok_race_error(code, msg) {
                log::debug!(
                    event = "xai_grok_benign_error_ignored",
                    code = code;
                    "ignoring benign Grok Realtime race error"
                );
            } else {
                out.push(VoiceEvent::Error(msg.to_string()));
            }
        }
        _ => {}
    }
    out
}

#[async_trait]
impl VoiceSession for GrokRealtimeVoiceSession {
    fn backend_name(&self) -> &'static str {
        "xai-grok-realtime-ws"
    }

    fn requires_transcribed_input(&self) -> bool {
        !self.manual_vad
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

    async fn commit_audio(&self) -> Result<(), String> {
        let flushed = {
            let mut batcher = self.batcher.lock().await;
            batcher.flush()
        };
        if let Some(chunk) = flushed {
            self.send_pcm_chunk(&chunk).await?;
        }
        // Server VAD owns both commit and response creation. An explicit response after
        // an endpoint rejected as noise would answer the previous turn again.
        if !self.manual_vad {
            return Ok(());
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
        authorize_and_enqueue: Arc<crate::voice::VoiceFrameAuthorizer<'static>>,
    ) -> Result<bool, String> {
        if self.closed.load(Ordering::Acquire) {
            return Err("Grok Voice session is closed".into());
        }
        let mut sink = self.sink.lock().await;
        let mut batcher = self.batcher.lock().await;
        let already_sent = self.audio_bytes_since_commit.load(Ordering::Acquire);
        let total_buffered = already_sent.saturating_add(batcher.buffered_len());
        if (self.manual_vad && total_buffered < MIN_COMMIT_PCM16_BYTES)
            || (!self.manual_vad && batcher.buffered_len() == 0)
        {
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
            .map_err(|e| format!("Grok WebSocket send error: {e}"))?;
        }
        if !self.manual_vad {
            return Ok(false);
        }
        self.audio_bytes_since_commit.store(0, Ordering::Release);
        sink.send(Message::Text(
            json!({ "type": "input_audio_buffer.commit" })
                .to_string()
                .into(),
        ))
        .await
        .map_err(|e| format!("Grok WebSocket commit error: {e}"))?;
        let should_create_response = {
            let b = self.tool_batch.lock().unwrap();
            !b.response_in_progress || b.response_aborted
        };
        if should_create_response {
            sink.send(Message::Text(
                json!({ "type": "response.create" }).to_string().into(),
            ))
            .await
            .map_err(|e| format!("Grok WebSocket response.create error: {e}"))?;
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
        for (call_id, _name, resp_val) in responses {
            // Only explicit silent acknowledgements skip `response.create`. Sound Packs
            // (`playing`/`replaying`/`playing_alternate`) MUST generate their brief spoken lead-in
            // ("Here's a cat.") so the device drains TTS and plays the sound strictly afterwards.
            let silent = crate::voice::is_silent_tool_response_payload(&resp_val);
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
                return Err("xai-grok next_event timed out".to_string());
            }
            let next_msg = {
                let mut src = self.source.lock().await;
                tokio::select! {
                    biased;
                    _ = &mut notified => continue,
                    res = tokio::time::timeout(rem, src.next()) => match res {
                        Ok(msg) => msg,
                        Err(_) => return Err("xai-grok next_event timed out".to_string()),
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
                    let raw_events = parse_grok_frame_with_state(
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
                    return Err(format!("Grok WebSocket read error: {e}"));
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

/// Summary of the `0 dB` silent Grok Voice verification spike.
/// All event times and `connect_ms` use the same monotonic origin just before connecting.
/// Missing events are null. `input_audio_ms` is the fixture duration without padding.
#[derive(Debug, Clone, serde::Serialize)]
pub struct XaiVoiceSpikeReport {
    pub model: String,
    pub voice: String,
    pub connected: bool,
    pub connect_ms: u64,
    pub input_audio_ms: Option<u64>,
    pub saw_input_speech: bool,
    pub input_speech_started_ms: Option<u64>,
    pub end_of_speech_ms: Option<u64>,
    pub saw_input_transcript: bool,
    pub input_transcript_class: crate::TranscriptClass,
    pub output_transcript_class: crate::TranscriptClass,
    pub first_audio_ms: Option<u64>,
    pub first_tool_ms: Option<u64>,
    pub turn_complete: bool,
    /// Only true after a clean, bounded WAV observation with no speech or response activity.
    pub silent_observation: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query_match: Option<bool>,
    pub output_transcript: String,
    pub tool_calls: Vec<Value>,
    pub premature_turn_completes: u32,
    pub audio_wav_path: String,
    pub audio_stats: WavStats,
    pub errors: Vec<String>,
}

/// Run a `0 dB` silent verification spike against Grok Voice (`wss://api.x.ai/v1/realtime`):
/// mints a client secret from `xai_oauth`, sends one short text prompt, saves decoded 24 kHz
/// PCM16 audio to WAV on disk, and closes cleanly with zero speaker output.
pub async fn run_xai_voice_spike(
    state_dir: &Path,
    out_dir: &Path,
    voice: &str,
    model: Option<&str>,
) -> Result<XaiVoiceSpikeReport, XaiLiveError> {
    run_xai_voice_spike_with_prompt(state_dir, out_dir, voice, model, None, false).await
}

/// Options for [`run_xai_voice_spike_with_options`].
#[derive(Debug, Clone, Default)]
pub struct XaiVoiceSpikeOptions<'a> {
    pub model: Option<&'a str>,
    pub prompt: Option<&'a str>,
    /// Synthetic audio only. The fixture is streamed to xAI instead of sending text.
    pub input_wav: Option<&'a Path>,
    /// Match locally against one query or subject. Never sent to the model.
    pub expected_query: Option<&'a str>,
    pub with_sounds_tool: bool,
    pub prod_facade: bool,
}

const SPIKE_FRAME_MS: u32 = 20;
const SPIKE_FRAME_BYTES: usize = SPIKE_FRAME_MS as usize * crate::voice::PCM16_16K_BYTES_PER_MS;
const MAX_SPIKE_PCM: usize = 30_000 * crate::voice::PCM16_16K_BYTES_PER_MS;
const MAX_SPIKE_WAV: usize = MAX_SPIKE_PCM + 64 * 1024;

impl XaiVoiceSpikeOptions<'_> {
    fn load_fixture(&self) -> Result<Option<Vec<u8>>, XaiLiveError> {
        use std::io::Read;

        if self.expected_query.is_some_and(|q| {
            self.input_wav.is_none() || q.len() > 512 || !q.chars().any(char::is_alphanumeric)
        }) {
            return Err(XaiLiveError::Protocol(
                "--expected-query requires --input-wav and words up to 512 bytes".into(),
            ));
        }
        let Some(path) = self.input_wav else {
            return Ok(None);
        };
        if self.prompt.is_some() {
            return Err(XaiLiveError::Protocol("--prompt and --input-wav are mutually exclusive".into()));
        }
        let read_error = |_| XaiLiveError::Transport("cannot read --input-wav".into());
        let meta = std::fs::metadata(path).map_err(read_error)?;
        if !meta.is_file() || meta.len() > MAX_SPIKE_WAV as u64 {
            return Err(XaiLiveError::Protocol("expected a regular WAV file up to 30 s".into()));
        }
        let mut wav = Vec::with_capacity(meta.len() as usize);
        std::fs::File::open(path)
            .map_err(read_error)?
            .take(MAX_SPIKE_WAV as u64 + 1)
            .read_to_end(&mut wav)
            .map_err(read_error)?;
        let pcm = decode_spike_wav(&wav).ok_or_else(|| {
            XaiLiveError::Protocol("expected a nonempty 16 kHz mono PCM16 WAV up to 30 s".into())
        })?;
        Ok(Some(pcm.to_vec()))
    }
}

// Sound Pack validation caps effects at 4.8 s. Match the shared encoder's PCM format
// exactly, but allow longer speech and padded metadata chunks on either side of data.
fn decode_spike_wav(wav: &[u8]) -> Option<&[u8]> {
    let (header, mut rest) = wav.split_at_checked(12)?;
    if wav.len() > MAX_SPIKE_WAV
        || &header[..4] != b"RIFF"
        || &header[8..] != b"WAVE"
        || u32::from_le_bytes(header[4..8].try_into().ok()?) as usize != wav.len() - 8
    {
        return None;
    }
    let canonical = crate::sounds_pipeline::encode_pcm16_wav(&[], 16_000, 1);
    let mut fmt = false;
    let mut pcm = None;
    while !rest.is_empty() {
        let (head, payload) = rest.split_at_checked(8)?;
        let len = u32::from_le_bytes(head[4..].try_into().ok()?) as usize;
        let (chunk, tail) = payload.split_at_checked(len)?;
        rest = tail.get(len % 2..)?;
        match &head[..4] {
            b"fmt " if !fmt && chunk.get(..16)? == &canonical[20..36] => fmt = true,
            b"data" if fmt && pcm.is_none() && (2..=MAX_SPIKE_PCM).contains(&len) && len % 2 == 0 => {
                pcm = Some(chunk);
            }
            b"fmt " | b"data" => return None,
            _ => {}
        }
    }
    pcm
}

fn spike_frames(pcm: &[u8]) -> impl Iterator<Item = [u8; SPIKE_FRAME_BYTES]> + '_ {
    let silence = [0; SPIKE_FRAME_BYTES];
    let frames = pcm.chunks(SPIKE_FRAME_BYTES).map(move |chunk| {
        let mut frame = silence;
        frame[..chunk.len()].copy_from_slice(chunk);
        frame
    });
    // Match the Codex pre-roll and let server VAD own commit and response creation.
    let tail = (END_OF_TURN_SILENCE_MS + 500).div_ceil(SPIKE_FRAME_MS);
    std::iter::repeat_n(silence, (200 / SPIKE_FRAME_MS) as usize)
        .chain(frames)
        .chain(std::iter::repeat_n(silence, tail as usize))
}

fn spike_query_matches(expected: &str, actual: &str) -> bool {
    let words = |s: &str| {
        s.split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
            .collect::<HashSet<_>>()
    };
    let expected = words(expected);
    !expected.is_empty() && expected.is_subset(&words(actual))
}

fn fixture_tool_call(
    tools: &[ToolDefinition],
    name: &str,
    arguments: &Value,
    expected: Option<&str>,
) -> Result<Value, &'static str> {
    let tool = tools.iter().find(|t| t.name == name).ok_or("undeclared_tool")?;
    // Tool strings, IDs and even captions can echo the utterance. Only retain schema enums.
    let mut args = json!({});
    if let Some(schema) = &tool.parameters {
        for field in ["action", "lang"] {
            if let Some(allowed) = schema["properties"][field]["enum"].as_array()
                && allowed.contains(&arguments[field])
            {
                args[field] = arguments[field].clone();
            }
        }
    }
    let mut record = json!({"name": tool.name, "arguments": args});
    if let Some(expected) = expected {
        let matched = ["query", "subject"]
            .iter()
            .any(|&key| arguments[key].as_str().is_some_and(|s| spike_query_matches(expected, s)));
        record["query_match"] = json!(matched);
    }
    Ok(record)
}

#[derive(Clone, Copy)]
enum SpikeInput<'a> {
    Text(&'a str),
    Wav { pcm: &'a [u8], tools: &'a [ToolDefinition], expected_query: Option<&'a str> },
}

impl SpikeInput<'_> {
    async fn send(self, session: &dyn VoiceSession) -> Result<(), String> {
        match self {
            Self::Text(prompt) => session.send_text(prompt).await,
            Self::Wav { pcm, .. } => {
                let mut ticks = tokio::time::interval(Duration::from_millis(SPIKE_FRAME_MS.into()));
                ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                for frame in spike_frames(pcm) {
                    ticks.tick().await;
                    session.send_pcm16_16k(&frame).await.map_err(|_| "pcm_send_failed")?;
                }
                Ok(())
            }
        }
    }
}

fn spike_connect_options(wav: bool) -> XaiVoiceConnectOptions {
    let mut options = XaiVoiceConnectOptions::default();
    if wav {
        // One append per tick, including a zero-padded partial frame. No pending half-batch.
        options.uplink_batch_ms = SPIKE_FRAME_MS;
    }
    options
}

fn fixture_connection_error(mut error: XaiLiveError) -> XaiLiveError {
    match &mut error {
        XaiLiveError::QuotaExhausted { detail, .. }
        | XaiLiveError::AuthRefused { detail, .. }
        | XaiLiveError::MissingCredentials(detail)
        | XaiLiveError::Transport(detail)
        | XaiLiveError::Protocol(detail) => *detail = "fixture connection failed".into(),
    }
    error
}

#[derive(Default)]
struct SpikeCapture {
    input_speech_started_ms: Option<u64>,
    end_of_speech_ms: Option<u64>,
    first_audio_ms: Option<u64>,
    first_tool_ms: Option<u64>,
    turn_complete_at: Option<Instant>,
    silent_observation: bool,
    premature_turn_completes: u32,
    input_transcript: String,
    output_transcript: String,
    tool_calls: Vec<Value>,
    pcm24k: Vec<u8>,
}

impl SpikeCapture {
    fn saw_input_speech(&self) -> bool {
        self.input_speech_started_ms.is_some() || self.end_of_speech_ms.is_some()
    }

    fn finished(&mut self, wav: bool, since_sent: Duration) -> Result<bool, &'static str> {
        if let Some(done) = self.turn_complete_at {
            // The final input transcript can arrive after response.done.
            return Ok(!wav
                || (!self.input_transcript.is_empty() && self.end_of_speech_ms.is_some())
                || done.elapsed() >= Duration::from_millis(750));
        }
        if wav
            && since_sent >= Duration::from_secs(3)
            && !self.saw_input_speech()
            && self.input_transcript.is_empty()
            && self.output_transcript.is_empty()
            && self.first_audio_ms.is_none()
            && self.first_tool_ms.is_none()
        {
            self.silent_observation = true;
            return Ok(true);
        }
        if since_sent >= Duration::from_secs(15) {
            return Err("response_timeout");
        }
        Ok(false)
    }

    async fn run(
        &mut self,
        session: &dyn VoiceSession,
        input: SpikeInput<'_>,
        started: Instant,
    ) -> Result<(), String> {
        let wav = matches!(input, SpikeInput::Wav { .. });
        let sent = std::sync::OnceLock::new();
        // Poll upload and receive independently. Cancelling next_event on every PCM
        // tick could lose a partially processed tool batch, and serial replay biases latency.
        let upload = async {
            input.send(session).await?;
            let _ = sent.set(Instant::now());
            Ok::<(), String>(())
        };
        let drain = async {
            let mut last_played_subject = String::from("cat");
            loop {
                if let Some(at) = sent.get()
                    && self.finished(wav, at.elapsed())?
                {
                    return Ok::<(), String>(());
                }
                let event = match session.next_event(Duration::from_millis(100)).await {
                    Ok(Some(event)) => event,
                    Ok(None) => return Err("connection_closed".into()),
                    Err(e) if e.ends_with(" next_event timed out") => continue,
                    Err(e) => return Err(if wav { "receive_failed".into() } else { e }),
                };
                let ms = started.elapsed().as_millis() as u64;
                match event {
                    VoiceEvent::InputSpeechStarted | VoiceEvent::Interrupted => {
                        self.input_speech_started_ms.get_or_insert(ms);
                        self.turn_complete_at = None;
                    }
                    VoiceEvent::InputSpeechEnded => {
                        self.end_of_speech_ms.get_or_insert(ms);
                    }
                    VoiceEvent::InputTranscript(t) => self.input_transcript.push_str(&t),
                    VoiceEvent::InputTranscriptComplete(Some(t)) if self.input_transcript.is_empty() => {
                        self.input_transcript = t;
                    }
                    VoiceEvent::AudioPcm24k(chunk) if !chunk.is_empty() => {
                        self.first_audio_ms.get_or_insert(ms);
                        self.turn_complete_at = None;
                        if chunk.len() % 2 != 0 || self.pcm24k.len() + chunk.len() > 30 * 48_000 {
                            return Err("invalid_output_audio".into());
                        }
                        self.pcm24k.extend_from_slice(&chunk);
                    }
                    VoiceEvent::OutputTranscript(t) => self.output_transcript.push_str(&t),
                    VoiceEvent::ToolCall { call_id, name, arguments } => {
                        self.first_tool_ms.get_or_insert(ms);
                        self.turn_complete_at = None;
                        if self.tool_calls.len() >= 16
                            || call_id.len() > 512
                            || name.len() > 128
                            || arguments.to_string().len() > 16 * 1024
                        {
                            return Err("tool_limit".into());
                        }
                        let record = match input {
                            SpikeInput::Text(_) => json!({
                                "call_id": call_id, "name": name, "arguments": arguments,
                            }),
                            SpikeInput::Wav { tools, expected_query, .. } => {
                                fixture_tool_call(tools, &name, &arguments, expected_query)?
                            }
                        };
                        self.tool_calls.push(record);
                        let mock = crate::voice_openai_codex::mock_prod_facade_tool_response(
                            &name,
                            &arguments,
                            &mut last_played_subject,
                        );
                        session
                            .send_tool_response(&call_id, &name, mock)
                            .await
                            .map_err(|_| "tool_reply_failed")?;
                    }
                    VoiceEvent::TurnComplete => {
                        if self.pcm24k.is_empty()
                            && self.output_transcript.is_empty()
                            && !crate::voice_openai_codex::is_silent_only_spike_tool_calls(&self.tool_calls)
                        {
                            if !self.tool_calls.is_empty() {
                                self.premature_turn_completes += 1;
                            } else if wav {
                                return Err("empty_response".into());
                            }
                            continue;
                        }
                        self.turn_complete_at = Some(Instant::now());
                    }
                    VoiceEvent::Error(e) => return Err(if wav { "provider_error".into() } else { e }),
                    VoiceEvent::GoAway { .. } => return Err("provider_go_away".into()),
                    _ => {}
                }
                if self.input_transcript.len() + self.output_transcript.len() > 64 * 1024 {
                    return Err("transcript_limit".into());
                }
            }
        };
        tokio::try_join!(upload, drain)?;
        Ok(())
    }
}

/// Extended `0 dB` silent Grok Voice verification spike supporting custom prompt & mock `sounds`
/// tool verification (checks zero premature `TurnComplete` and clean post-sound lead-in).
pub async fn run_xai_voice_spike_with_prompt(
    state_dir: &Path,
    out_dir: &Path,
    voice: &str,
    model: Option<&str>,
    prompt: Option<&str>,
    with_sounds_tool: bool,
) -> Result<XaiVoiceSpikeReport, XaiLiveError> {
    run_xai_voice_spike_with_options(
        state_dir,
        out_dir,
        voice,
        XaiVoiceSpikeOptions { model, prompt, with_sounds_tool, ..Default::default() },
    )
    .await
}

/// Extended `0 dB` silent Grok Voice verification spike supporting full ~21-tool production facade
/// (`prod_facade = true`) with real assembled system prompt and safe dry-run tool responders.
pub async fn run_xai_voice_spike_with_options(
    state_dir: &Path,
    out_dir: &Path,
    voice: &str,
    spike_opts: XaiVoiceSpikeOptions<'_>,
) -> Result<XaiVoiceSpikeReport, XaiLiveError> {
    // Reject bad fixtures before initializing the facade, reading credentials or connecting.
    let pcm = spike_opts.load_fixture()?;
    std::fs::create_dir_all(out_dir).map_err(|e| XaiLiveError::Transport(format!("create out_dir: {e}")))?;

    let resolved_voice = resolve_xai_live_voice(voice).to_string();
    let resolved_model = spike_opts
        .model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_XAI_LIVE_MODEL)
        .to_string();

    let (system_instruction, tools) = if spike_opts.prod_facade {
        crate::voice_openai_codex::build_prod_facade_spike_config(out_dir)
            .map_err(XaiLiveError::Transport)?
    } else if spike_opts.with_sounds_tool {
        let tools = vec![
            ToolDefinition {
                name: "sounds".to_string(),
                description: Some("Sounds.".to_string()),
                parameters: Some(json!({
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["play", "search", "ambient", "remix", "replay", "different", "close", "create"] },
                        "subject": { "type": "string" },
                        "lang": { "type": "string", "enum": ["en", "he", "ru"] }
                    },
                    "required": ["action"]
                })),
            },
            ToolDefinition {
                name: "weather".to_string(),
                description: Some("Weather.".to_string()),
                parameters: Some(json!({
                    "type": "object",
                    "properties": {
                        "location": { "type": "string" }
                    }
                })),
            },
            ToolDefinition {
                name: "clock_now".to_string(),
                description: Some("Current time.".to_string()),
                parameters: Some(json!({ "type": "object", "properties": {} })),
            },
        ];
        let prompt = format!(
            "You are Quack, a calm smart-display voice assistant.\n\n\
# Language & Locale\n\
- spoken_languages: English, Hebrew, Russian (en, he, ru)\n\
- follow_spoken_language: true\n\n\
# Voice Rules\n{}",
            crate::prompt::DEFAULT_VOICE_RULES_MD
        );
        (prompt, tools)
    } else {
        (
            "You are Quack, a calm smart-display voice assistant. Respond briefly.".to_string(),
            Vec::new(),
        )
    };

    let input = match pcm.as_deref() {
        Some(pcm) => SpikeInput::Wav { pcm, tools: &tools, expected_query: spike_opts.expected_query },
        None => SpikeInput::Text(spike_opts.prompt.unwrap_or(
            if spike_opts.with_sounds_tool || spike_opts.prod_facade {
                "What sound does a cat make?"
            } else {
                "Say exactly: Quack Grok voice check complete."
            },
        )),
    };
    let cfg = VoiceSessionConfig {
        model: resolved_model.clone(),
        system_instruction,
        voice: resolved_voice.clone(),
        tools: tools.clone(),
        manual_vad: false,
    };
    let started = Instant::now();
    let connect = GrokRealtimeVoiceSession::connect_from_state_dir(
        state_dir,
        cfg,
        spike_connect_options(pcm.is_some()),
    );
    let session = if pcm.is_some() {
        tokio::time::timeout(HTTP_TIMEOUT + SETUP_ACK_TIMEOUT, connect)
            .await
            .map_err(|_| XaiLiveError::Transport("fixture connection timed out".into()))?
            .map_err(fixture_connection_error)?
    } else {
        connect.await?
    };
    collect_spike(&session, input, started, resolved_model, resolved_voice, out_dir).await
}

async fn collect_spike(
    session: &dyn VoiceSession,
    input: SpikeInput<'_>,
    started: Instant,
    model: String,
    voice: String,
    out_dir: &Path,
) -> Result<XaiVoiceSpikeReport, XaiLiveError> {
    let connect_ms = started.elapsed().as_millis() as u64;
    let (input_audio_ms, expected) = match input {
        SpikeInput::Wav { pcm, expected_query, .. } => {
            (Some(pcm.len().div_ceil(crate::voice::PCM16_16K_BYTES_PER_MS) as u64), expected_query)
        }
        SpikeInput::Text(_) => (None, None),
    };
    let mut capture = SpikeCapture::default();
    let mut errors = Vec::new();
    // Also bound blocked socket writes and the close handshake, independently of event polling.
    let deadline = Duration::from_secs(20) + Duration::from_millis(input_audio_ms.unwrap_or(0));
    match tokio::time::timeout(deadline, capture.run(session, input, started)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => errors.push(e),
        Err(_) => errors.push("spike_timeout".into()),
    }
    if !matches!(tokio::time::timeout(Duration::from_secs(3), session.close()).await, Ok(Ok(()))) {
        errors.push("close_failed".into());
    }
    let wav_path = out_dir.join("xai-voice-spike.wav");
    let stats =
        write_and_analyze_pcm16_wav(&wav_path, &capture.pcm24k, 24_000).map_err(XaiLiveError::Transport)?;
    let query_match = expected.map(|_| capture.tool_calls.iter().any(|call| call["query_match"] == true));

    Ok(XaiVoiceSpikeReport {
        model,
        voice,
        connected: true,
        connect_ms,
        input_audio_ms,
        saw_input_speech: capture.saw_input_speech(),
        input_speech_started_ms: capture.input_speech_started_ms,
        end_of_speech_ms: capture.end_of_speech_ms,
        saw_input_transcript: !capture.input_transcript.trim().is_empty(),
        input_transcript_class: crate::classify_transcript_script(&capture.input_transcript),
        output_transcript_class: crate::classify_transcript_script(&capture.output_transcript),
        first_audio_ms: capture.first_audio_ms,
        first_tool_ms: capture.first_tool_ms,
        turn_complete: capture.turn_complete_at.is_some(),
        silent_observation: capture.silent_observation && errors.is_empty(),
        query_match,
        output_transcript: if input_audio_ms.is_some() {
            String::new()
        } else {
            capture.output_transcript.trim().to_string()
        },
        tool_calls: capture.tool_calls,
        premature_turn_completes: capture.premature_turn_completes,
        audio_wav_path: wav_path.display().to_string(),
        audio_stats: stats,
        errors,
    })
}

#[cfg(test)]
mod spike_tests {
    use super::*;
    use crate::sounds_pipeline::encode_pcm16_wav;

    #[test]
    fn spike_wav_extracts_only_pcm_and_preserves_partial_frames() {
        // Longer than a Sound Pack effect, and not a whole number of 20 ms frames.
        let mut wav = encode_pcm16_wav(&[123; 80_001], 16_000, 1);
        let pcm = wav[44..].to_owned();
        wav.splice(36..36, *b"JUNK\x03\0\0\0abc\0");
        wav.extend_from_slice(b"LIST\x02\0\0\0xy");
        let size = (wav.len() - 8) as u32;
        wav[4..8].copy_from_slice(&size.to_le_bytes());
        assert_eq!(decode_spike_wav(&wav), Some(pcm.as_slice()));
        let frames: Vec<u8> = spike_frames(&pcm).flatten().collect();
        assert_eq!(frames.len(), (10 + 251 + 50) * 640);
        assert!(frames[..6_400].iter().all(|&b| b == 0));
        assert_eq!(&frames[6_400..6_400 + pcm.len()], pcm);
        assert!(frames[6_400 + pcm.len()..].iter().all(|&b| b == 0));
    }

    #[test]
    fn spike_wav_rejects_invalid_ambiguous_and_oversize_inputs() {
        let good = encode_pcm16_wav(&[1; 320], 16_000, 1);
        for len in 0..good.len() {
            assert!(decode_spike_wav(&good[..len]).is_none());
        }
        for offset in [0, 4, 8, 12, 16, 20, 22, 24, 28, 32, 34, 36, 40] {
            let mut broken = good.clone();
            broken[offset] ^= 1;
            assert!(decode_spike_wav(&broken).is_none(), "offset {offset}");
        }
        for bad in [
            encode_pcm16_wav(&[], 16_000, 1),
            encode_pcm16_wav(&[1; 320], 24_000, 1),
            encode_pcm16_wav(&[1; 320], 16_000, 2),
            encode_pcm16_wav(&vec![1; 30 * 16_000 + 1], 16_000, 1),
        ] {
            assert!(decode_spike_wav(&bad).is_none());
        }
        for extra in [&good[12..36], &good[36..], b"JUNK\xff\xff\xff\xff", b"JUNK\x01\0\0\0x"] {
            let mut broken = good.clone();
            broken.extend_from_slice(extra);
            let size = (broken.len() - 8) as u32;
            broken[4..8].copy_from_slice(&size.to_le_bytes());
            assert!(decode_spike_wav(&broken).is_none());
        }
    }

    #[test]
    fn spike_invalid_options_and_file_errors_are_local_and_redacted() {
        let path = Path::new("PRIVATE-missing-synthetic-fixture.wav");
        for (input_wav, prompt, expected_query) in [
            (Some(path), Some("PRIVATE"), None),
            (None, None, Some("PRIVATE")),
            (Some(path), None, Some("...")),
            (Some(path), None, Some("PRIVATE")),
        ] {
            let options = XaiVoiceSpikeOptions { input_wav, prompt, expected_query, ..Default::default() };
            let err = options.load_fixture().unwrap_err();
            assert!(!err.to_string().contains("PRIVATE"));
            if prompt.is_some() || input_wav.is_none() || expected_query == Some("...") {
                assert!(matches!(err, XaiLiveError::Protocol(_)));
            }
        }
        assert!(XaiVoiceSpikeOptions::default().load_fixture().unwrap().is_none());
    }

    #[test]
    fn spike_connection_failures_keep_the_category_without_provider_detail() {
        for err in [
            XaiLiveError::QuotaExhausted { status: 429, detail: "PRIVATE".into() },
            XaiLiveError::AuthRefused { status: 403, detail: "PRIVATE".into() },
            XaiLiveError::MissingCredentials("PRIVATE".into()),
            XaiLiveError::Transport("PRIVATE".into()),
            XaiLiveError::Protocol("PRIVATE".into()),
        ] {
            let kind = err.kind_tag();
            let safe = fixture_connection_error(err);
            assert_eq!(safe.kind_tag(), kind);
            assert!(!safe.to_string().contains("PRIVATE"));
        }
    }

    #[test]
    fn spike_expected_words_match_one_field_only_in_en_he_ru() {
        assert!(spike_query_matches("Star 2", "the STAR-2 theme"));
        assert!(spike_query_matches("חתול קטן", "קטן, חתול!"));
        assert!(spike_query_matches("Чёрный КОТ", "песня: кот чёрный"));
        assert!(!spike_query_matches("Star", "Starlight"));
        assert!(!spike_query_matches("кот", "коты"));
        assert!(!spike_query_matches("חתול", "החתול"));
        assert!(!spike_query_matches("star 2", "star 20"));
        assert!(!spike_query_matches(" ... ", "cat"));
    }

    #[test]
    fn spike_only_quiet_wav_observations_succeed_without_a_completed_response() {
        let mut quiet = SpikeCapture::default();
        assert_eq!(quiet.finished(true, Duration::from_millis(2_999)), Ok(false));
        assert_eq!(quiet.finished(true, Duration::from_secs(3)), Ok(true));
        assert!(quiet.silent_observation);
        assert!(quiet.turn_complete_at.is_none());
        for mut active in [
            SpikeCapture { input_speech_started_ms: Some(0), ..Default::default() },
            SpikeCapture { end_of_speech_ms: Some(100), ..Default::default() },
            SpikeCapture { input_transcript: "test".into(), ..Default::default() },
            SpikeCapture { output_transcript: "test".into(), ..Default::default() },
            SpikeCapture { first_tool_ms: Some(200), ..Default::default() },
            SpikeCapture { first_audio_ms: Some(300), ..Default::default() },
        ] {
            assert_eq!(active.finished(true, Duration::from_secs(3)), Ok(false));
            assert_eq!(active.finished(true, Duration::from_secs(15)), Err("response_timeout"));
            assert!(!active.silent_observation);
        }
        let mut text = SpikeCapture::default();
        assert_eq!(text.finished(false, Duration::from_secs(15)), Err("response_timeout"));
        assert!(!text.silent_observation);
    }

    #[test]
    fn spike_tool_report_allows_only_declared_names_enums_and_word_matches() {
        let tools = [ToolDefinition::new("sounds").with_parameters(json!({
            "properties": {"action": {"enum": ["play"]}, "lang": {"enum": ["he"]}}
        }))];
        let args = json!({"action":"play","lang":"PRIVATE","query":"blue","subject":"PRIVATE bird"});
        let call = fixture_tool_call(&tools, "sounds", &args, Some("blue bird")).unwrap();
        assert_eq!(call, json!({"name":"sounds","arguments":{"action":"play"},"query_match":false}));
        assert!(fixture_tool_call(&tools, "PRIVATE", &args, None).is_err());
        let matched = fixture_tool_call(&tools, "sounds", &args, Some("bird")).unwrap();
        assert_eq!(matched["query_match"], true);
        let absent = fixture_tool_call(&tools, "sounds", &args, None).unwrap();
        assert!(absent.get("query_match").is_none());
    }

    async fn loopback(
        cfg: VoiceSessionConfig,
        wav: bool,
    ) -> (GrokRealtimeVoiceSession, tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>) {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let accept = async {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_hdr_async(tcp, |req: &Request, mut r: Response| {
                r.headers_mut()
                    .insert("sec-websocket-protocol", req.headers()["sec-websocket-protocol"].clone());
                Ok(r)
            })
            .await
            .unwrap();
            let msg = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let setup: Value = serde_json::from_str(&msg).unwrap();
            assert_eq!(setup["session"]["turn_detection"]["type"], "server_vad");
            assert_eq!(setup["session"]["audio"]["input"]["format"]["rate"], 16_000);
            ws.send(send(json!({"type":"session.updated"}))).await.unwrap();
            ws
        };
        let connect = GrokRealtimeVoiceSession::connect_with_client_secret(
            &url,
            "fixture",
            cfg,
            spike_connect_options(wav),
        );
        let (session, ws) = tokio::join!(connect, accept);
        (session.unwrap(), ws)
    }

    fn send(event: Value) -> Message {
        Message::Text(event.to_string().into())
    }

    #[tokio::test]
    async fn spike_wire_errors_are_never_silence_or_raw_provider_text() {
        let out = tempfile::tempdir().unwrap();
        let input = SpikeInput::Wav { pcm: &[0; 640], tools: &[], expected_query: None };
        for event in [
            send(json!({"type":"error", "error":{"message":"PRIVATE"}})),
            Message::Close(None),
            send(json!({"type":"response.audio.delta","delta":"AQ=="})),
        ] {
            let (session, mut ws) = loopback(test_session_config(), true).await;
            ws.send(event).await.unwrap();
            let report =
                collect_spike(&session, input, Instant::now(), "test".into(), "ara".into(), out.path())
                    .await
                    .unwrap();
            assert!(!report.silent_observation && !report.turn_complete);
            assert!(!report.errors.is_empty());
            assert!(!serde_json::to_string(&report).unwrap().contains("PRIVATE"));
        }
    }

    fn test_session_config() -> VoiceSessionConfig {
        VoiceSessionConfig {
            model: DEFAULT_XAI_LIVE_MODEL.into(),
            voice: "ara".into(),
            system_instruction: "Test".into(),
            tools: vec![],
            manual_vad: false,
        }
    }

    #[tokio::test]
    async fn spike_wire_quiet_window_emits_no_fake_response_or_speech() {
        let out = tempfile::tempdir().unwrap();
        let (session, mut ws) = loopback(test_session_config(), true).await;
        let path = out.path().join("PRIVATE-fixture.wav");
        std::fs::write(&path, encode_pcm16_wav(&[0; 320], 16_000, 1)).unwrap();
        let options = XaiVoiceSpikeOptions { input_wav: Some(&path), ..Default::default() };
        let pcm = options.load_fixture().unwrap().unwrap();
        let input = SpikeInput::Wav { pcm: &pcm, tools: &[], expected_query: Some("PRIVATE") };
        let started = Instant::now();
        let run = collect_spike(&session, input, started, "test".into(), "ara".into(), out.path());
        let peer = async {
            let mut count = 0;
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let v: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(v["type"], "input_audio_buffer.append");
                count += 1;
            }
            assert_eq!(count, 61);
        };
        let (result, ()) = tokio::join!(run, peer);
        let report = result.unwrap();
        assert!(started.elapsed() >= Duration::from_secs(4));
        assert!(report.errors.is_empty() && report.silent_observation && !report.turn_complete);
        assert!(!report.saw_input_speech && !report.saw_input_transcript);
        assert!(report.end_of_speech_ms.is_none() && report.first_audio_ms.is_none());
        assert!(report.first_tool_ms.is_none() && report.tool_calls.is_empty());
        assert_eq!(report.audio_stats.sample_count, 0);
        assert_eq!(report.input_transcript_class, crate::TranscriptClass::Empty);
        assert_eq!(report.query_match, Some(false));
        assert!(!serde_json::to_string(&report).unwrap().contains("PRIVATE"));
    }

    #[tokio::test]
    async fn spike_wire_text_keeps_existing_prompt_and_caption_behavior() {
        let out = tempfile::tempdir().unwrap();
        let (session, mut ws) = loopback(test_session_config(), false).await;
        let peer = async {
            let msg = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let item: Value = serde_json::from_str(&msg).unwrap();
            assert_eq!(item["item"]["content"][0]["text"], "say hello");
            let msg = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let create: Value = serde_json::from_str(&msg).unwrap();
            assert_eq!(create["type"], "response.create");
            for event in [
                json!({"type":"response.audio.delta","delta":"AQACAA=="}),
                json!({"type":"response.audio_transcript.delta","delta":"hello"}),
                json!({"type":"response.done","response":{"status":"completed"}}),
            ] {
                ws.send(send(event)).await.unwrap();
            }
        };
        let run = collect_spike(
            &session,
            SpikeInput::Text("say hello"),
            Instant::now(),
            "test".into(),
            "ara".into(),
            out.path(),
        );
        let (result, ()) = tokio::join!(run, peer);
        let report = result.unwrap();
        assert!(report.errors.is_empty() && report.turn_complete && !report.silent_observation);
        assert_eq!(report.output_transcript, "hello");
        assert_eq!(report.audio_stats.sample_count, 2);
        assert!(report.input_audio_ms.is_none() && report.query_match.is_none());
    }

    #[tokio::test]
    async fn spike_wire_paces_pcm_drains_during_tail_and_times_server_vad() {
        let out = tempfile::tempdir().unwrap();
        let (system_instruction, tools) =
            crate::voice_openai_codex::build_prod_facade_spike_config(out.path()).unwrap();
        let cfg = VoiceSessionConfig { system_instruction, tools: tools.clone(), ..test_session_config() };
        let started = Instant::now() - Duration::from_millis(50);
        let (session, mut ws) = loopback(cfg, true).await;
        let server = tokio::spawn(async move {
            let start = Instant::now();
            let mut frames = 0;
            let mut answered = false;
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let v: Value = serde_json::from_str(&text).unwrap();
                match v["type"].as_str().unwrap() {
                    "input_audio_buffer.append" => {
                        frames += 1;
                        let bytes = BASE64_STANDARD.decode(v["audio"].as_str().unwrap()).unwrap();
                        assert_eq!(bytes, vec![if frames == 11 { 7 } else { 0 }; 640]);
                        if frames == 11 {
                            assert!(start.elapsed() >= Duration::from_millis(160));
                            ws.send(send(json!({"type":"input_audio_buffer.speech_started"}))).await.unwrap();
                        } else if frames == 37 {
                            for event in [
                                json!({"type":"input_audio_buffer.speech_stopped"}),
                                json!({"type":"response.created"}),
                                json!({"type":"response.function_call_arguments.done", "call_id":"PRIVATE", "name":"sounds",
                                    "arguments":{"subject":"PRIVATE black cat","action":"play","lang":"en"}}),
                                json!({"type":"response.done","response":{"status":"completed"}}),
                            ] {
                                ws.send(send(event)).await.unwrap();
                            }
                        }
                    }
                    "conversation.item.create" => {
                        assert_eq!(v["item"]["type"], "function_call_output");
                        assert_eq!(v["item"]["call_id"], "PRIVATE");
                        assert!(frames < 61, "tool response blocked until end of upload");
                        answered = true;
                    }
                    "response.create" if answered => {
                        for event in [
                            json!({"type":"response.created"}),
                            json!({"type":"response.audio.delta","delta":"AQACAA=="}),
                            json!({"type":"response.audio_transcript.delta","delta":"PRIVATE cat"}),
                            json!({"type":"response.done","response":{"status":"completed"}}),
                            json!({"type":"conversation.item.input_audio_transcription.completed","transcript":"חתול שחור"}),
                        ] {
                            ws.send(send(event)).await.unwrap();
                        }
                    }
                    _ => panic!("unexpected text, commit or response frame"),
                }
            }
            assert!(answered);
            assert_eq!(frames, 61);
            assert!(start.elapsed() >= Duration::from_millis(1_100));
        });
        let input = SpikeInput::Wav { pcm: &[7; 640], tools: &tools, expected_query: Some("CAT black") };
        let report =
            collect_spike(&session, input, started, DEFAULT_XAI_LIVE_MODEL.into(), "ara".into(), out.path())
                .await
                .unwrap();
        server.await.unwrap();
        assert!(report.errors.is_empty());
        assert!(report.turn_complete && !report.silent_observation);
        assert!(report.saw_input_speech && report.saw_input_transcript);
        assert_eq!(report.input_audio_ms, Some(20));
        assert_eq!(report.input_transcript_class, crate::TranscriptClass::He);
        assert_eq!(report.output_transcript_class, crate::TranscriptClass::En);
        assert_eq!(report.audio_stats.sample_count, 2);
        assert_eq!(report.query_match, Some(true));
        assert_eq!(report.tool_calls[0]["arguments"]["lang"], "en");
        let json = serde_json::to_string(&report).unwrap();
        assert!(!json.contains("PRIVATE") && !json.contains("חתול") && !json.contains("black"));
        assert!(report.connect_ms >= 50);
        let speech = report.input_speech_started_ms.unwrap();
        let eos = report.end_of_speech_ms.unwrap();
        assert!(speech >= report.connect_ms + 150);
        assert!(eos >= speech + 400);
        assert!(eos <= report.first_tool_ms.unwrap());
        assert!(report.first_tool_ms.unwrap() <= report.first_audio_ms.unwrap());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_hdr_async;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    #[test]
    fn normalizes_voice_and_builds_session_update() {
        assert_eq!(resolve_xai_live_voice("Kore"), "ara");
        assert_eq!(resolve_xai_live_voice("EVE"), "eve");
        assert_eq!(resolve_xai_live_voice("leo"), "leo");

        let cfg = VoiceSessionConfig {
            model: "models/gemini-4-live".into(),
            system_instruction: "Be brief.".into(),
            voice: "rex".into(),
            tools: vec![ToolDefinition {
                name: "home.light".into(),
                description: Some("Toggle light".into()),
                parameters: Some(json!({"type": "object"})),
            }],
            manual_vad: false,
        };
        let frame = build_grok_session_update(&cfg, 700);
        assert_eq!(frame["type"], "session.update");
        assert_eq!(frame["session"]["voice"], "rex");
        assert_eq!(frame["session"]["audio"]["input"]["format"]["rate"], 16_000);
        assert_eq!(frame["session"]["audio"]["output"]["format"]["rate"], 24_000);
        assert_eq!(frame["session"]["tools"][0]["name"], "home.light");
        assert_eq!(
            realtime_ws_url("https://api.x.ai/v1", "models/gemini-4-live"),
            "wss://api.x.ai/v1/realtime?model=grok-voice-latest"
        );
    }

    #[tokio::test]
    async fn full_loopback_grok_websocket_audio_and_native_tool_call_roundtrip() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_hdr_async(stream, |req: &Request, mut resp: Response| {
                let proto = req
                    .headers()
                    .get("sec-websocket-protocol")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                assert_eq!(proto, "xai-client-secret.ephemeral-secret-123");
                resp.headers_mut().insert(
                    "sec-websocket-protocol",
                    HeaderValue::from_static("xai-client-secret.ephemeral-secret-123"),
                );
                Ok(resp)
            })
            .await
            .unwrap();

            // 1. Expect session.update
            let first = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let first_json: Value = serde_json::from_str(&first).unwrap();
            assert_eq!(first_json["type"], "session.update");
            assert_eq!(first_json["session"]["tools"][0]["name"], "home.light");

            // Reply session.updated
            ws.send(Message::Text(
                json!({"type": "session.updated"}).to_string().into(),
            ))
            .await
            .unwrap();

            // 2. Expect audio append from client
            let second = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let second_json: Value = serde_json::from_str(&second).unwrap();
            assert_eq!(second_json["type"], "input_audio_buffer.append");

            // Emit user transcript + native function call (deduped across both events!)
            ws.send(Message::Text(
                json!({
                    "type": "conversation.item.input_audio_transcription.completed",
                    "transcript": "Turn on kitchen lights"
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({
                    "type": "response.function_call_arguments.done",
                    "call_id": "fc_grok_1",
                    "name": "home.light",
                    "arguments": "{\"on\":true}"
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            // Duplicate output_item.done for same call_id must NOT double-emit ToolCall!
            ws.send(Message::Text(
                json!({
                    "type": "response.output_item.done",
                    "item": {
                        "type": "function_call",
                        "call_id": "fc_grok_1",
                        "name": "home.light",
                        "arguments": "{\"on\":true}"
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // 3. Expect function_call_output + response.create
            let tool_out = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let tool_out_json: Value = serde_json::from_str(&tool_out).unwrap();
            assert_eq!(tool_out_json["type"], "conversation.item.create");
            assert_eq!(tool_out_json["item"]["type"], "function_call_output");
            assert_eq!(tool_out_json["item"]["call_id"], "fc_grok_1");

            let resp_create = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let resp_create_json: Value = serde_json::from_str(&resp_create).unwrap();
            assert_eq!(resp_create_json["type"], "response.create");

            // 4. Emit audio delta + output transcript + response.done
            let audio_b64 = BASE64_STANDARD.encode(vec![1u8, 2, 3, 4, 5, 6]);
            ws.send(Message::Text(
                json!({"type": "response.output_audio.delta", "delta": audio_b64})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({"type": "response.output_audio_transcript.delta", "delta": "Kitchen lights are on."})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({"type": "response.done"}).to_string().into(),
            ))
            .await
            .unwrap();

            // 5. Stay open for the client's idle timeout check, then verify interrupt() sends
            //    `response.cancel` and wait for clean Close.
            let cancel_msg = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let cancel_json: Value = serde_json::from_str(&cancel_msg).unwrap();
            assert_eq!(cancel_json["type"], "response.cancel");
            let _ = ws.next().await;
        });

        let cfg = VoiceSessionConfig {
            model: DEFAULT_XAI_LIVE_MODEL.into(),
            system_instruction: "Test".into(),
            voice: "ara".into(),
            tools: vec![ToolDefinition {
                name: "home.light".into(),
                description: Some("Toggle light".into()),
                parameters: Some(json!({"type": "object"})),
            }],
            manual_vad: false,
        };
        let opts = XaiVoiceConnectOptions {
            uplink_batch_ms: 0,
            ..Default::default()
        };
        let session = GrokRealtimeVoiceSession::connect_with_client_secret(
            &format!("ws://{addr}/v1/realtime?model=grok-voice-latest"),
            "ephemeral-secret-123",
            cfg,
            opts,
        )
        .await
        .unwrap();

        // First event MUST be SessionReady so the voice bridge opens mic PCM uplink!
        assert!(
            matches!(
                session.next_event(Duration::from_secs(1)).await.unwrap(),
                Some(VoiceEvent::SessionReady)
            ),
            "GrokRealtimeVoiceSession must yield SessionReady on first next_event() after connect()"
        );

        // Benign server_vad race errors must NOT kill the session; real errors MUST surface.
        let mut dummy_tools = HashSet::new();
        assert!(
            parse_grok_frame(
                r#"{"type":"error","error":{"code":"input_audio_buffer_commit_empty","message":"Error committing input audio buffer: buffer too small."}}"#,
                &mut dummy_tools,
                None,
            )
            .is_empty()
        );
        assert!(
            parse_grok_frame(
                r#"{"type":"error","error":{"code":"response_cancel_not_active","message":"Cancellation failed: no active response found"}}"#,
                &mut dummy_tools,
                None,
            )
            .is_empty()
        );
        assert!(matches!(
            parse_grok_frame(
                r#"{"type":"error","error":{"code":"server_error","message":"upstream failed"}}"#,
                &mut dummy_tools,
                None,
            )
            .as_slice(),
            [VoiceEvent::Error(m)] if m == "upstream failed"
        ));

        // Empty commit_audio() before enough PCM is buffered must be a safe no-op.
        session.commit_audio().await.unwrap();

        session.send_pcm16_16k(&[0u8; 640]).await.unwrap();

        let mut saw_tool_calls = 0usize;
        let mut call_id = String::new();
        while let Some(ev) = session.next_event(Duration::from_secs(2)).await.unwrap() {
            if let VoiceEvent::ToolCall {
                call_id: cid,
                name,
                arguments,
            } = ev
            {
                saw_tool_calls += 1;
                call_id = cid;
                assert_eq!(name, "home.light");
                assert_eq!(arguments["on"], true);
                break;
            }
        }
        assert_eq!(saw_tool_calls, 1);

        session
            .send_tool_response_batch(vec![(
                call_id,
                "home.light".into(),
                json!({"status": "ok"}),
            )])
            .await
            .unwrap();

        let mut saw_audio = false;
        let mut saw_text = String::new();
        let mut saw_done = false;
        while let Some(ev) = session.next_event(Duration::from_secs(2)).await.unwrap() {
            match ev {
                VoiceEvent::AudioPcm24k(b) if b == vec![1, 2, 3, 4, 5, 6] => saw_audio = true,
                VoiceEvent::OutputTranscript(t) => saw_text.push_str(&t),
                VoiceEvent::ToolCall { .. } => panic!("duplicate tool call emitted!"),
                VoiceEvent::TurnComplete => {
                    saw_done = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(saw_audio);
        assert_eq!(saw_text, "Kitchen lights are on.");
        assert!(saw_done);

        // Verify next_event timeout returns a distinguishable timeout error (NOT Ok(None))
        // and interrupt() clears any buffered events cleanly.
        let timeout_err = session
            .next_event(Duration::from_millis(80))
            .await
            .expect_err("Grok next_event timeout must return Err, not Ok(None)");
        assert!(
            timeout_err.contains("next_event timed out"),
            "unexpected timeout error: {timeout_err}"
        );
        {
            let mut q = session.pending_events.lock().await;
            q.push_back(VoiceEvent::OutputTranscript("stale pre-barge-in".into()));
        }
        session.interrupt().await.unwrap();
        assert!(
            session.pending_events.lock().await.is_empty(),
            "interrupt() must discard queued pre-barge-in events"
        );

        session.close().await.unwrap();
        server.await.unwrap();
    }

    #[test]
    fn suppresses_premature_turn_complete_on_tool_call_response_done() {
        let mut seen = HashSet::new();
        let speaking = AtomicBool::new(false);
        let tool_in_resp = AtomicBool::new(false);

        let evs1 = parse_grok_frame_with_state(
            &json!({
                "type": "response.function_call_arguments.done",
                "call_id": "fc_cat_1",
                "name": "sounds",
                "arguments": "{\"action\":\"play\",\"subject\":\"cat\"}"
            })
            .to_string(),
            &mut seen,
            Some(&speaking),
            Some(&tool_in_resp),
        );
        assert_eq!(evs1.len(), 1);
        assert!(matches!(evs1[0], VoiceEvent::ToolCall { .. }));

        // Grok immediately follows function_call with response.done -> must NOT emit TurnComplete!
        let evs2 = parse_grok_frame_with_state(
            &json!({
                "type": "response.done",
                "response": {
                    "output": [{
                        "type": "function_call",
                        "call_id": "fc_cat_1",
                        "name": "sounds"
                    }]
                }
            })
            .to_string(),
            &mut seen,
            Some(&speaking),
            Some(&tool_in_resp),
        );
        assert!(
            evs2.is_empty(),
            "tool-call-only response.done must not emit premature TurnComplete: {evs2:?}"
        );

        // After audio reply arrives, final response.done MUST emit TurnComplete.
        let audio_b64 = BASE64_STANDARD.encode(vec![9u8; 8]);
        let _ = parse_grok_frame_with_state(
            &json!({"type": "response.output_audio.delta", "delta": audio_b64}).to_string(),
            &mut seen,
            Some(&speaking),
            Some(&tool_in_resp),
        );
        let evs3 = parse_grok_frame_with_state(
            &json!({
                "type": "response.done",
                "response": { "output": [{ "type": "message" }] }
            })
            .to_string(),
            &mut seen,
            Some(&speaking),
            Some(&tool_in_resp),
        );
        assert_eq!(evs3.len(), 1);
        assert!(matches!(evs3[0], VoiceEvent::TurnComplete));

        // Even when Grok speaks pre-tool filler ("בודק את זה.") in the SAME response as a
        // function_call, that intermediate response.done must STILL suppress TurnComplete!
        let filler_audio = BASE64_STANDARD.encode(vec![5u8; 8]);
        let _ = parse_grok_frame_with_state(
            &json!({"type": "response.output_audio.delta", "delta": filler_audio}).to_string(),
            &mut seen,
            Some(&speaking),
            Some(&tool_in_resp),
        );
        let _ = parse_grok_frame_with_state(
            &json!({
                "type": "response.function_call_arguments.done",
                "call_id": "fc_cat_he",
                "name": "sounds",
                "arguments": "{\"action\":\"play\",\"subject\":\"cat\",\"lang\":\"he\"}"
            })
            .to_string(),
            &mut seen,
            Some(&speaking),
            Some(&tool_in_resp),
        );
        let evs_filler_done = parse_grok_frame_with_state(
            &json!({
                "type": "response.done",
                "response": {
                    "output": [
                        { "type": "message" },
                        { "type": "function_call", "call_id": "fc_cat_he", "name": "sounds" }
                    ]
                }
            })
            .to_string(),
            &mut seen,
            Some(&speaking),
            Some(&tool_in_resp),
        );
        assert!(
            evs_filler_done.is_empty(),
            "tool sub-turn with pre-tool filler must not emit premature TurnComplete: {evs_filler_done:?}"
        );

        // Only truly silent tool outputs skip `response.create`; `sounds(playing)` MUST
        // produce a short spoken lead-in ("Here is a dog.") before the Sound Pack plays,
        // while `cache_miss` / `weather` / `clock_now` also trigger spoken synthesis.
        assert_eq!(
            crate::voice::classify_tool_response_batch(&[(
                "call_1".to_string(),
                "display_set_brightness".to_string(),
                json!({
                    "ok": true,
                    "deduplicated": true,
                    "status": "already_applied",
                    "instruction": "Already applied in this turn; stay silent."
                })
            )]),
            crate::voice::ToolReplyPlan::Silent
        );
        assert_eq!(
            crate::voice::classify_tool_response_batch(&[(
                "call_2".to_string(),
                "sounds".to_string(),
                json!({
                    "status": "playing",
                    "presentation": {
                        "presentation_id": 7,
                        "pack_id": "dog",
                        "title": "Dog",
                        "playing": true
                    }
                })
            )]),
            crate::voice::ToolReplyPlan::SoundLeadIn {
                text: "Here's a dog.".to_string()
            }
        );
        assert_eq!(
            crate::voice::classify_tool_response_batch(&[(
                "call_3".to_string(),
                "sounds".to_string(),
                json!({
                    "status": "cache_miss",
                    "presentation": { "playing": false }
                })
            )]),
            crate::voice::ToolReplyPlan::Continue
        );
        assert!(!crate::voice::is_silent_tool_response_payload(&json!({
            "location": "Tel Aviv",
            "temp_c": 24,
            "condition": "sunny"
        })));

        // Grok instructions must forbid cheerleader filler ("Enjoy!", "תהנו!", "שימו לב!")
        // and pre-tool filler ("בודק את זה").
        let instr = build_grok_voice_instructions("Base prompt.");
        assert!(instr.contains("ZERO pre-tool filler"));
        assert!(instr.contains("בודק את זה"));
        assert!(instr.contains("Enjoy!"));
        assert!(instr.contains("תהנו!"));
        assert!(instr.contains("שימו לב!"));
        assert!(instr.contains("Base prompt."));
    }

    #[tokio::test]
    async fn grok_parallel_compound_turn_holds_continuation_until_response_done_and_all_outputs() {
        // Reproduces Codex P1 #4: in a compound turn `[sounds(playing), home_control(off)]`,
        // `sounds` completes locally BEFORE the second sibling `function_call` and `response.done`
        // have even been read off the WebSocket. Grok MUST hold continuation (NOT emit silent
        // `TurnComplete` and NOT send an early `response.create`) until BOTH `response.done`
        // arrives AND `home_control` is answered, then send EXACTLY ONE `response.create`!
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let response_creates = Arc::new(AtomicUsize::new(0));
        let outputs_seen = Arc::new(AtomicUsize::new(0));
        let creates_srv = Arc::clone(&response_creates);
        let outputs_srv = Arc::clone(&outputs_seen);

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = accept_hdr_async(tcp, |_req: &Request, mut resp: Response| {
                resp.headers_mut().insert(
                    "sec-websocket-protocol",
                    HeaderValue::from_static("xai-client-secret.test-secret"),
                );
                Ok(resp)
            })
            .await
            .unwrap();
            // 1. Read session.update -> send session.updated
            let _ = ws.next().await;
            ws.send(Message::Text(json!({"type": "session.updated"}).to_string().into()))
                .await
                .unwrap();
            // 2. Read user turn -> stream response.created + BOTH parallel calls + response.done
            // (matching real xAI Realtime wire framing where all tool calls arrive before response.done).
            let _ = ws.next().await; // conversation.item.create
            let _ = ws.next().await; // response.create
            ws.send(Message::Text(json!({"type": "response.created"}).to_string().into()))
                .await
                .unwrap();
            ws.send(Message::Text(
                json!({
                    "type": "response.function_call_arguments.done",
                    "call_id": "fc_comp_sound",
                    "name": "sounds",
                    "arguments": "{\"action\":\"play\",\"subject\":\"cat\"}"
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({
                    "type": "response.function_call_arguments.done",
                    "call_id": "fc_comp_home",
                    "name": "home_control",
                    "arguments": "{\"action\":\"set\",\"entity_id\":\"light.kitchen\",\"command\":\"off\"}"
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({
                    "type": "response.done",
                    "response": {
                        "status": "completed",
                        "output": [
                            {"type": "function_call", "call_id": "fc_comp_sound", "name": "sounds"},
                            {"type": "function_call", "call_id": "fc_comp_home", "name": "home_control"}
                        ]
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // Client answers `sounds` first (silent fast-path), then `home_control`, and MUST send
            // EXACTLY ONE `response.create` after BOTH outputs have arrived.
            while let Some(Ok(Message::Text(txt))) = ws.next().await {
                let v: Value = serde_json::from_str(&txt).unwrap();
                match v["type"].as_str() {
                    Some("conversation.item.create") if v["item"]["type"] == "function_call_output" => {
                        outputs_srv.fetch_add(1, Ordering::AcqRel);
                    }
                    Some("response.create") => {
                        assert_eq!(
                            outputs_srv.load(Ordering::Acquire),
                            2,
                            "response.create must ONLY be sent after ALL parallel outputs!"
                        );
                        creates_srv.fetch_add(1, Ordering::AcqRel);
                        ws.send(Message::Text(
                            json!({"type": "response.created"}).to_string().into(),
                        ))
                        .await
                        .unwrap();
                        ws.send(Message::Text(
                            json!({"type": "response.output_audio_transcript.delta", "delta": "Kitchen light is off."})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                        ws.send(Message::Text(
                            json!({"type": "response.done", "response": {"status": "completed", "output": [{"type": "message"}]}})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                        break;
                    }
                    _ => {}
                }
            }
        });

        let cfg = VoiceSessionConfig {
            model: DEFAULT_XAI_LIVE_MODEL.into(),
            system_instruction: "Be brief.".into(),
            voice: "ara".into(),
            tools: vec![ToolDefinition::new("sounds"), ToolDefinition::new("home_control")],
            manual_vad: false,
        };
        let session = GrokRealtimeVoiceSession::connect_with_client_secret(
            &format!("ws://{addr}/realtime"),
            "test-secret",
            cfg,
            XaiVoiceConnectOptions::default(),
        )
        .await
        .unwrap();

        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::SessionReady)
        ));
        session
            .send_text("Play a cat sound and turn off the kitchen light")
            .await
            .unwrap();

        // 1. Both parallel tool calls were buffered until response.done so `has_pending_batch_siblings`
        // sees `fc_comp_home` right when `fc_comp_sound` arrives!
        let ev1 = session.next_event(Duration::from_secs(2)).await.unwrap();
        assert!(matches!(ev1, Some(VoiceEvent::ToolCall { ref name, .. }) if name == "sounds"));
        assert!(session.has_pending_batch_siblings(&["fc_comp_sound"]));
        assert!(
            !session.has_pending_batch_siblings(&["fc_unrelated"]),
            "unrelated IDs must not intersect active batch"
        );
        session
            .send_tool_response(
                "fc_comp_sound",
                "sounds",
                json!({"status": "playing", "presentation": {"pack_id": "cat", "playing": true}}),
            )
            .await
            .unwrap();

        // 2. Next event MUST be sibling `home_control`, NOT premature `TurnComplete`!
        let ev2 = session.next_event(Duration::from_secs(2)).await.unwrap();
        assert!(
            matches!(ev2, Some(VoiceEvent::ToolCall { ref name, .. }) if name == "home_control"),
            "fast sounds(playing) must NOT emit TurnComplete before sibling home_control arrives, got {ev2:?}"
        );
        assert!(!session.has_pending_batch_siblings(&["fc_comp_home"]));
        session
            .send_tool_response("fc_comp_home", "home_control", json!({"ok": true, "state": "off"}))
            .await
            .unwrap();

        // 3. After both outputs, Grok sends ONE `response.create` and speaks confirmation!
        let mut saw_confirm = false;
        let mut saw_done = false;
        while let Some(ev) = session.next_event(Duration::from_secs(2)).await.unwrap() {
            match ev {
                VoiceEvent::OutputTranscript(t) if t.contains("Kitchen light is off") => {
                    saw_confirm = true;
                }
                VoiceEvent::TurnComplete => {
                    saw_done = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(saw_confirm && saw_done);
        assert_eq!(outputs_seen.load(Ordering::Acquire), 2);
        assert_eq!(response_creates.load(Ordering::Acquire), 1);

        session.close().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn grok_solo_not_addressed_has_no_siblings_and_barge_in_discards_aborted_batch_and_notify_wakes_reader() {
        // Proves P0 #1 (solo conversation_end(not_addressed) does NOT deadlock), P1 #5 (server
        // barge-in + cancelled response.done discards buffered calls without stale TurnComplete or
        // response.create), and P2 #9 (concurrent pending_events push wakes blocked next_event).
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let unexpected_creates = Arc::new(AtomicUsize::new(0));
        let creates_srv = Arc::clone(&unexpected_creates);
        let (step_tx, mut step_rx) = tokio::sync::mpsc::channel::<u8>(8);

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = accept_hdr_async(tcp, |_req: &Request, mut resp: Response| {
                resp.headers_mut().insert(
                    "sec-websocket-protocol",
                    HeaderValue::from_static("xai-client-secret.test-secret"),
                );
                Ok(resp)
            })
            .await
            .unwrap();
            let _ = ws.next().await; // session.update
            ws.send(Message::Text(json!({"type": "session.updated"}).to_string().into()))
                .await
                .unwrap();

            // Step 1: Solo conversation_end(not_addressed) wrapped in response.created .. response.done
            ws.send(Message::Text(json!({"type": "response.created"}).to_string().into()))
                .await
                .unwrap();
            ws.send(Message::Text(
                json!({
                    "type": "response.function_call_arguments.done",
                    "call_id": "fc_solo_end",
                    "name": "conversation_end",
                    "arguments": "{\"reason\":\"not_addressed\"}"
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({
                    "type": "response.done",
                    "response": {
                        "status": "completed",
                        "output": [{"type": "function_call", "call_id": "fc_solo_end", "name": "conversation_end"}]
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            loop {
                tokio::select! {
                    step = step_rx.recv() => {
                        match step {
                            Some(2) => {
                                // Step 2: Mid-response server barge-in cancels buffered tool call!
                                ws.send(Message::Text(json!({"type": "response.created"}).to_string().into()))
                                    .await
                                    .unwrap();
                                ws.send(Message::Text(
                                    json!({
                                        "type": "response.function_call_arguments.done",
                                        "call_id": "fc_cancelled_tool",
                                        "name": "timer",
                                        "arguments": "{\"seconds\":60}"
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
                                // P1-A: trailing cancelled/incomplete output_item.done AND
                                // function_call_arguments.done arriving AFTER speech_started but
                                // BEFORE response.done(cancelled) must be dropped, never leaked!
                                ws.send(Message::Text(
                                    json!({
                                        "type": "response.output_item.done",
                                        "item": {
                                            "type": "function_call",
                                            "status": "incomplete",
                                            "call_id": "fc_truncated_after_barge",
                                            "name": "home_control",
                                            "arguments": "{\"action\":\"set\""
                                        }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                                ws.send(Message::Text(
                                    json!({
                                        "type": "response.function_call_arguments.done",
                                        "call_id": "fc_trailing_after_barge",
                                        "name": "timer",
                                        "arguments": "{\"seconds\":120}"
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                                ws.send(Message::Text(
                                    json!({
                                        "type": "response.done",
                                        "response": {
                                            "status": "cancelled",
                                            "output": [{"type": "function_call", "call_id": "fc_cancelled_tool", "name": "timer"}]
                                        }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                                // Follow with a clean user speech end to prove the channel is alive
                                // and emitted neither the cancelled tool call nor a stale TurnComplete.
                                ws.send(Message::Text(
                                    json!({"type": "input_audio_buffer.speech_stopped"}).to_string().into(),
                                ))
                                .await
                                .unwrap();
                            }
                            _ => break,
                        }
                    }
                    msg = ws.next() => {
                        match msg {
                            Some(Ok(Message::Text(txt))) => {
                                let v: Value = serde_json::from_str(&txt).unwrap();
                                if v["type"] == "response.create" {
                                    creates_srv.fetch_add(1, Ordering::AcqRel);
                                }
                            }
                            Some(Ok(Message::Close(_))) | None => break,
                            _ => {}
                        }
                    }
                }
            }
        });

        let cfg = VoiceSessionConfig {
            model: DEFAULT_XAI_LIVE_MODEL.into(),
            system_instruction: "Be brief.".into(),
            voice: "ara".into(),
            tools: vec![
                ToolDefinition::new("conversation_end"),
                ToolDefinition::new("timer"),
            ],
            manual_vad: false,
        };
        let session = Arc::new(
            GrokRealtimeVoiceSession::connect_with_client_secret(
                &format!("ws://{addr}/realtime"),
                "test-secret",
                cfg,
                XaiVoiceConnectOptions::default(),
            )
            .await
            .unwrap(),
        );
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::SessionReady)
        ));

        // 1. Solo conversation_end(not_addressed): arrives AFTER response.done -> ZERO siblings!
        let ev = session.next_event(Duration::from_secs(2)).await.unwrap();
        assert!(matches!(
            ev,
            Some(VoiceEvent::ToolCall { ref call_id, ref name, .. })
                if call_id == "fc_solo_end" && name == "conversation_end"
        ));
        assert!(
            !session.has_pending_batch_siblings(&["fc_solo_end"]),
            "solo conversation_end(not_addressed) must NEVER report pending siblings!"
        );

        // 2. Prove P2 #9 Notify wakeup: start `next_event(5s)` FIRST, then concurrently submit the
        // silent tool response from another task; reader must wake in < 500ms with TurnComplete!
        let reader_session = Arc::clone(&session);
        let read_handle = tokio::spawn(async move {
            let started = Instant::now();
            let ev = reader_session
                .next_event(Duration::from_secs(5))
                .await
                .unwrap();
            (ev, started.elapsed())
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        session
            .send_tool_response(
                "fc_solo_end",
                "conversation_end",
                json!({"ok": true, "instruction": "Stay silent."}),
            )
            .await
            .unwrap();
        let (woke_ev, elapsed) = read_handle.await.unwrap();
        assert!(
            matches!(woke_ev, Some(VoiceEvent::TurnComplete)),
            "expected TurnComplete wakeup, got {woke_ev:?}"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "Notify wakeup took {elapsed:?} (should be immediate, not 5s timeout)"
        );

        // 3. Prove P1 #5: server barge-in during Thinking/pending-tool emits Interrupted
        //    and cancelled response.done discards buffered timer call without stale TurnComplete.
        step_tx.send(2).await.unwrap();
        let ev1 = session.next_event(Duration::from_secs(2)).await.unwrap();
        assert!(
            matches!(ev1, Some(VoiceEvent::Interrupted)),
            "Thinking-phase speech_started must emit Interrupted, got {ev1:?}"
        );
        let next = session.next_event(Duration::from_secs(2)).await.unwrap();
        assert!(
            matches!(next, Some(VoiceEvent::InputSpeechEnded)),
            "cancelled buffered tool call must be discarded cleanly, got {next:?}"
        );
        assert_eq!(unexpected_creates.load(Ordering::Acquire), 0);

        let _ = step_tx.send(99).await;
        session.close().await.unwrap();
        server.await.unwrap();
    }

    #[test]
    fn xai_fallback_eligibility_race_errors_response_statuses_and_aborted_drop() {
        assert!(XaiLiveError::Transport("timeout".into()).is_fallback_eligible());
        assert!(!XaiLiveError::Protocol("bad frame".into()).is_fallback_eligible());
        assert!(is_benign_grok_race_error(
            "conversation_already_has_active_response",
            "Conversation already has an active response"
        ));

        let mut seen = HashSet::new();
        let failed = parse_grok_frame(
            &json!({"type": "response.done", "response": {"status": "failed"}}).to_string(),
            &mut seen,
            None,
        );
        assert!(matches!(
            failed.as_slice(),
            [VoiceEvent::Error(msg)] if msg == "realtime response failed"
        ));

        let incomplete_with_output = parse_grok_frame(
            &json!({
                "type": "response.done",
                "response": {"status": "incomplete", "output": [{"type": "message"}]}
            })
            .to_string(),
            &mut seen,
            None,
        );
        assert!(matches!(
            incomplete_with_output.as_slice(),
            [VoiceEvent::TurnComplete]
        ));

        let incomplete_empty = parse_grok_frame(
            &json!({
                "type": "response.done",
                "response": {"status": "incomplete", "output": []}
            })
            .to_string(),
            &mut seen,
            None,
        );
        assert!(matches!(incomplete_empty.as_slice(), [VoiceEvent::Error(_)]));

        let cancelled = parse_grok_frame(
            &json!({"type": "response.done", "response": {"status": "cancelled"}}).to_string(),
            &mut seen,
            None,
        );
        assert!(matches!(cancelled.as_slice(), [VoiceEvent::TurnComplete]));

        let asr_failed = parse_grok_frame(
            &json!({
                "type": "conversation.item.input_audio_transcription.failed",
                "error": {"message": "asr error"}
            })
            .to_string(),
            &mut seen,
            None,
        );
        assert!(
            asr_failed.is_empty(),
            "non-fatal auxiliary ASR failure must log only and not kill Grok live session: {asr_failed:?}"
        );

        let mut batch = GrokToolBatchState::default();
        batch.reset_for_new_response();
        batch.on_barge_in();
        assert!(batch
            .record_or_buffer_tool_call(VoiceEvent::AudioPcm24k(vec![1, 2]))
            .is_none());
        assert!(batch
            .record_or_buffer_tool_call(VoiceEvent::OutputTranscript("trailing".into()))
            .is_none());
        assert!(batch
            .record_or_buffer_tool_call(VoiceEvent::ToolCall {
                call_id: "g1".into(),
                name: "timer".into(),
                arguments: json!({})
            })
            .is_none());
    }

    #[tokio::test]
    async fn grok_commit_audio_guarded_denial_sends_zero_frames_and_allowed_sends_response_create() {
        assert_eq!(
            observe_local_endpoint(true).await,
            ["input_audio_buffer.append", "input_audio_buffer.commit", "response.create"]
        );
    }

    #[tokio::test]
    async fn grok_server_vad_never_prompts_on_a_local_noise_endpoint() {
        // The device already sent the last audio. No speech_started/stopped or words came back.
        // The quiet tail must not request another answer to the previous question.
        assert_eq!(observe_local_endpoint(false).await, ["input_audio_buffer.append"]);
    }

    async fn observe_local_endpoint(manual_vad: bool) -> Vec<String> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let received_types: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let recv_srv = Arc::clone(&received_types);

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_hdr_async(
                tcp,
                |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                 mut resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    if let Some(proto) = req.headers().get("sec-websocket-protocol") {
                        resp.headers_mut()
                            .insert("sec-websocket-protocol", proto.clone());
                    }
                    Ok(resp)
                },
            )
            .await
            .unwrap();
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
            model: DEFAULT_XAI_LIVE_MODEL.into(),
            system_instruction: "test".into(),
            voice: DEFAULT_XAI_LIVE_VOICE.into(),
            tools: vec![],
            manual_vad,
        };
        let opts = XaiVoiceConnectOptions {
            uplink_batch_ms: 200,
            ..Default::default()
        };
        let sess = GrokRealtimeVoiceSession::connect_with_client_secret(
            &format!("ws://{addr}"),
            "test-secret",
            cfg,
            opts,
        )
        .await
        .unwrap();
        assert!(sess.drops_aborted_output_internally());

        sess.send_pcm16_16k(&vec![9u8; 3_840]).await.unwrap();
        let denied = sess
            .commit_audio_guarded(Arc::new(|_enqueue| Ok(false)))
            .await
            .unwrap();
        assert!(!denied);
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(received_types.lock().unwrap().is_empty());

        let allowed = sess
            .commit_audio_guarded(Arc::new(|enqueue| {
                enqueue()?;
                Ok(true)
            }))
            .await
            .unwrap();
        assert_eq!(allowed, manual_vad, "only manual mode can claim a local commit");
        tokio::time::sleep(Duration::from_millis(50)).await;
        sess.close().await.unwrap();
        server.await.unwrap();
        received_types.lock().unwrap().clone()
    }
}
