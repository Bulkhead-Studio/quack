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
use tokio::sync::Mutex;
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
- When `sounds` returns `status: \"playing\"` or `\"replaying\"`, say ONLY a 2-3 word lead-in naming the subject in the user's language (e.g. \"Here's a cat.\" or \"הנה חתול.\") and stop immediately. Never imitate the animal/object sound yourself (no \"Meow\", \"Woof\", or \"מיאו\") and NEVER add cheerleader sign-offs or extra filler such as \"Enjoy!\", \"Listen!\", \"Here you go!\", \"תהנו!\", or \"שימו לב!\".";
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

/// Pure-Rust `tokio-tungstenite` Grok Voice Realtime session implementing [`VoiceSession`].
pub struct GrokRealtimeVoiceSession {
    sink: Mutex<WsSink>,
    source: Mutex<WsSource>,
    batcher: Mutex<PcmUplinkBatcher>,
    pending_events: Mutex<VecDeque<VoiceEvent>>,
    seen_tool_calls: Mutex<HashSet<String>>,
    assistant_speaking: AtomicBool,
    tool_call_in_response: AtomicBool,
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

        let (ws_stream, _) = tokio_tungstenite::connect_async(req)
            .await
            .map_err(|e| XaiLiveError::Transport(format!("Grok WebSocket connect failed: {e}")))?;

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
                    seen_tool_calls: Mutex::new(seen_tools),
                    assistant_speaking: AtomicBool::new(false),
                    tool_call_in_response: AtomicBool::new(false),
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
        "input_audio_buffer_commit_empty" | "response_cancel_not_active"
    ) || m.contains("buffer too small")
        || m.contains("input_audio_buffer_commit_empty")
        || m.contains("no active response")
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

fn is_silent_tool_output(val: &Value) -> bool {
    if val.get("deduplicated").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if val.get("status").and_then(Value::as_str) == Some("already_applied") {
        return true;
    }
    val.get("instruction")
        .and_then(Value::as_str)
        .is_some_and(|s| s.to_ascii_lowercase().contains("stay silent"))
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
        "input_audio_buffer.speech_started" => {
            if let Some(flag) = assistant_speaking
                && flag.swap(false, Ordering::AcqRel)
            {
                out.push(VoiceEvent::Interrupted);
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
            let is_tool_subturn =
                response_done_has_function_call(&parsed) || (had_tool_call && !spoke_after_tool);
            if !is_tool_subturn {
                out.push(VoiceEvent::TurnComplete);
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
        // Only send explicit commit when >= 100 ms of PCM16 is actually buffered since the last
        // commit/server_vad endpoint; otherwise server_vad already committed and an empty commit
        // would trigger `input_audio_buffer_commit_empty`.
        let buffered = self.audio_bytes_since_commit.swap(0, Ordering::AcqRel);
        if buffered < MIN_COMMIT_PCM16_BYTES {
            return Ok(());
        }
        self.send_json(&json!({ "type": "input_audio_buffer.commit" }))
            .await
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
        let all_silent = responses.iter().all(|(_, name, resp_val)| {
            is_silent_tool_output(resp_val)
                || crate::voice_openai_codex::is_self_sufficient_sound_or_silent_response(
                    name, resp_val,
                )
        });
        for (call_id, _name, resp_val) in responses {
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
        }
        if all_silent {
            self.pending_events
                .lock()
                .await
                .push_back(VoiceEvent::TurnComplete);
            return Ok(());
        }
        self.send_json(&json!({ "type": "response.create" })).await
    }

    fn requires_explicit_local_barge_in_interrupt(&self) -> bool {
        true
    }

    async fn interrupt(&self) -> Result<(), String> {
        self.assistant_speaking.store(false, Ordering::Release);
        self.tool_call_in_response.store(false, Ordering::Release);
        self.audio_bytes_since_commit.store(0, Ordering::Release);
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
        if let Some(ev) = self.pending_events.lock().await.pop_front() {
            return Ok(Some(ev));
        }
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err("xai-grok next_event timed out".to_string());
            }
            let next_msg = {
                let mut src = self.source.lock().await;
                match tokio::time::timeout(rem, src.next()).await {
                    Ok(msg) => msg,
                    Err(_) => return Err("xai-grok next_event timed out".to_string()),
                }
            };
            match next_msg {
                Some(Ok(Message::Text(text))) => {
                    if let Ok(parsed) = serde_json::from_str::<Value>(&text)
                        && matches!(
                            parsed.get("type").and_then(Value::as_str),
                            Some("input_audio_buffer.committed" | "input_audio_buffer.speech_stopped")
                        )
                    {
                        self.audio_bytes_since_commit.store(0, Ordering::Release);
                    }
                    let mut seen = self.seen_tool_calls.lock().await;
                    let events = parse_grok_frame_with_state(
                        &text,
                        &mut seen,
                        Some(&self.assistant_speaking),
                        Some(&self.tool_call_in_response),
                    );
                    drop(seen);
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
#[derive(Debug, Clone, serde::Serialize)]
pub struct XaiVoiceSpikeReport {
    pub model: String,
    pub voice: String,
    pub connected: bool,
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
    std::fs::create_dir_all(out_dir)
        .map_err(|e| XaiLiveError::Transport(format!("create out_dir: {e}")))?;

    let resolved_voice = resolve_xai_live_voice(voice).to_string();
    let resolved_model = model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_XAI_LIVE_MODEL)
        .to_string();

    let tools = if with_sounds_tool {
        vec![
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
        ]
    } else {
        Vec::new()
    };

    let system_instruction = if with_sounds_tool {
        format!(
            "You are Quack, a calm smart-display voice assistant.\n\n\
# Language & Locale\n\
- spoken_languages: English, Hebrew, Russian (en, he, ru)\n\
- follow_spoken_language: true\n\n\
# Voice Rules\n{}",
            crate::prompt::DEFAULT_VOICE_RULES_MD
        )
    } else {
        "You are Quack, a calm smart-display voice assistant. Respond briefly.".to_string()
    };

    let cfg = VoiceSessionConfig {
        model: resolved_model.clone(),
        system_instruction,
        voice: resolved_voice.clone(),
        tools,
        manual_vad: false,
    };

    let session = GrokRealtimeVoiceSession::connect_from_state_dir(
        state_dir,
        cfg,
        XaiVoiceConnectOptions::default(),
    )
    .await?;

    let text_prompt = prompt.unwrap_or(if with_sounds_tool {
        "What sound does a cat make?"
    } else {
        "Say exactly: Quack Grok voice check complete."
    });
    let _ = session.send_text(text_prompt).await;

    let mut pcm24k = Vec::new();
    let mut output_transcript = String::new();
    let mut tool_calls = Vec::new();
    let mut awaiting_tool_reply = false;
    let mut premature_turn_completes = 0u32;
    let mut errors = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(15);

    while Instant::now() < deadline {
        match session.next_event(Duration::from_millis(250)).await {
            Ok(Some(VoiceEvent::AudioPcm24k(chunk))) => pcm24k.extend_from_slice(&chunk),
            Ok(Some(VoiceEvent::OutputTranscript(t))) => output_transcript.push_str(&t),
            Ok(Some(VoiceEvent::ToolCall {
                call_id,
                name,
                arguments,
            })) => {
                awaiting_tool_reply = true;
                tool_calls.push(json!({
                    "call_id": call_id,
                    "name": name,
                    "arguments": arguments,
                }));
                let mock_resp = if name == "sounds" {
                    let subj = arguments
                        .get("subject")
                        .and_then(Value::as_str)
                        .unwrap_or("cat");
                    json!({
                        "status": "playing",
                        "presentation": { "pack_id": subj, "subject": subj, "title": subj, "playing": true }
                    })
                } else if name == "weather" {
                    json!({
                        "location": "Tel Aviv",
                        "temp_c": 24,
                        "condition": "sunny",
                        "high_c": 27,
                        "low_c": 19
                    })
                } else {
                    json!({ "local_time": "12:00 PM" })
                };
                let _ = session
                    .send_tool_response(&call_id, &name, mock_resp)
                    .await;
            }
            Ok(Some(VoiceEvent::TurnComplete)) => {
                if awaiting_tool_reply && pcm24k.is_empty() && output_transcript.is_empty() {
                    if tool_calls.iter().any(|tc| tc["name"] == "sounds") {
                        break;
                    }
                    premature_turn_completes += 1;
                    continue;
                }
                if !pcm24k.is_empty() || !output_transcript.is_empty() || !tool_calls.is_empty() {
                    break;
                }
            }
            Ok(Some(VoiceEvent::Error(e))) => {
                errors.push(e);
                break;
            }
            Ok(None) => break,
            Ok(Some(_)) => {}
            Err(e) if e.contains("next_event timed out") => continue,
            Err(e) => {
                errors.push(e);
                break;
            }
        }
    }

    let _ = session.close().await;
    let wav_path = out_dir.join("xai-voice-spike.wav");
    let stats = write_and_analyze_pcm16_wav(&wav_path, &pcm24k, 24_000)
        .map_err(XaiLiveError::Transport)?;

    Ok(XaiVoiceSpikeReport {
        model: resolved_model,
        voice: resolved_voice,
        connected: true,
        output_transcript: output_transcript.trim().to_string(),
        tool_calls,
        premature_turn_completes,
        audio_wav_path: wav_path.display().to_string(),
        audio_stats: stats,
        errors,
    })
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

        // Silent tool outputs and self-sufficient `sounds(playing)` responses must skip
        // `response.create` so Grok can never emit "Bark." / "Enjoy!" / "תהנו!" over a Sound Pack,
        // while `cache_miss` / `weather` / `clock_now` still trigger spoken synthesis.
        assert!(is_silent_tool_output(&json!({
            "ok": true,
            "deduplicated": true,
            "status": "already_applied",
            "instruction": "Already applied in this turn; stay silent."
        })));
        assert!(
            crate::voice_openai_codex::is_self_sufficient_sound_or_silent_response(
                "sounds",
                &json!({
                    "status": "playing",
                    "presentation": { "pack_id": "dog", "title": "Dog", "playing": true }
                })
            )
        );
        assert!(
            !crate::voice_openai_codex::is_self_sufficient_sound_or_silent_response(
                "sounds",
                &json!({
                    "status": "cache_miss",
                    "presentation": { "playing": false }
                })
            )
        );
        assert!(!is_silent_tool_output(&json!({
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
}
