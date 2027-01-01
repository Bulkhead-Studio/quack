// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Pure-Rust WebRTC (`str0m`) + Opus (`opus-pure`) full-duplex voice session for OpenAI's
//! Sign in with ChatGPT GA Live Sessions (`gpt-live-1.2-codex`) endpoint, paired with a delegated
//! Codex `/responses` tool-calling brain loop that bridges seamlessly onto Quack's [`VoiceSession`]
//! trait.
//!
//! **100% SILENT BY DESIGN:** Never opens physical audio hardware; streams 16 kHz PCM16 uplink
//! encoded as RFC 6716 Opus over SRTP and decodes remote Opus audio straight to 24 kHz PCM16
//! [`VoiceEvent::AudioPcm24k`] frames.

mod lead_in;
mod local_reply;
mod playout;
mod reasoning;

use crate::voice::lookup::Question;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket as StdUdpSocket};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use opus_pure::{Application as OpusApplication, MAX_PACKET_BYTES, OpusDecoder, OpusEncoder};
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderName, HeaderValue};
use reqwest::redirect::Policy;
use serde_json::{Value, json};
use str0m::channel::ChannelId;
use str0m::change::SdpAnswer;
use str0m::format::Codec;
use str0m::media::{Direction, Frequency, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event as RtcEvent, IceConnectionState, Input, Output, Rtc, RtcConfig};
use tokio::net::UdpSocket;
use tokio::sync::{Mutex, Notify, mpsc};
use tokio::task::JoinHandle;

use crate::codex_auth::{
    CODEX_BACKEND_BASE_URL, CodexAuthError, CodexFlockRefreshHook, codex_request_headers,
    resolve_codex_access_token_after_unauthorized, resolve_codex_access_token_with_flock,
};
use crate::voice::{
    ToolDefinition, ToolReplyPlan, VoiceEvent, VoiceFrameAuthorizer, VoiceSession,
    VoiceSessionConfig, WavStats, classify_tool_response_batch,
};

/// Default ChatGPT subscription live voice model (GA `/backend-api/codex/live/sessions`).
pub const DEFAULT_CODEX_LIVE_MODEL: &str = "gpt-live-1.2-codex";

/// Default GA `speech_eagerness` sent at `/backend-api/codex/live/sessions` creation.
const DEFAULT_CODEX_SPEECH_EAGERNESS: &str = "medium";

/// Retired alpha ChatGPT live model ID automatically upgraded to [`DEFAULT_CODEX_LIVE_MODEL`].
const RETIRED_CODEX_LIVE_MODEL_1_1: &str = "gpt-live-1.1-codex";

/// Default ChatGPT Codex brain model used to execute delegated Quack tool calls via `/responses`.
/// Matches `openai/codex` public ChatGPT catalog; if ever retired on a user's plan,
/// [`CodexResponsesClient`] automatically discovers an accepted model via `GET /models` and retries.
pub const DEFAULT_CODEX_BRAIN_MODEL: &str = "gpt-6.2-sol";

// Catalog compatibility version. A stale version may return HTTP 200 with
// only a hidden entry. This endpoint lists delegated models, not voices.
const CODEX_MODELS_CLIENT_VERSION: &str = "0.177.4";
/// Peak sample threshold (~ -62.7 dBFS) separating real speech from WebRTC idle digital zeros / DTX.
const WEBRTC_DOWNLINK_SILENCE_PEAK: i16 = 24;
/// 400 ms hang time (20 × 20 ms Opus frames) preserving natural intra-sentence pauses while
/// dropping continuous WebRTC idle silence before the 1.5 s PCM24k zero-dropout watchdog can trip.
const WEBRTC_DOWNLINK_HANG_FRAMES: u32 = 20;
/// Short hold before emitting `VoiceEvent::TurnComplete` on explicit assistant `turn.done`.
/// Live traces show `delegation.created` frequently arrives ~40–150 ms AFTER
/// `turn.done { role: "assistant" }` (e.g. after a 1-word spoken acknowledgement); deferring
/// `TurnComplete` avoids rotating the voice bridge into silent follow-up and dropping the reply.
const ASSISTANT_TURN_DONE_DEFER: Duration = Duration::from_millis(250);
/// Quiet tail after voiced downlink Opus audio stops before closing a stream-native
/// `gpt-live-1.2-codex` assistant turn (GA `/live/sessions` omits `turn.done`).
/// Long enough to bridge 300–500 ms intra-sentence pauses and clear `WebRtcDownlinkSilenceGate`'s
/// 400 ms hang window while closing turns crisply once speech ends.
const ASSISTANT_STREAM_QUIET_CLOSE: Duration = Duration::from_millis(750);
/// Quiet tail when only output captions (zero voiced Opus frames yet) arrived on an assistant turn.
const ASSISTANT_CAPTION_ONLY_QUIET_CLOSE: Duration = Duration::from_millis(1_200);
/// Extended caption-only quiet tail while waiting for the first Opus audio packet after sending
/// `[COMPLETE]` commentary, so slower WebRTC TTS startup is never truncated early.
const ASSISTANT_COMMENTARY_CAPTION_QUIET_CLOSE: Duration = Duration::from_millis(2_500);
/// Bounded hold after unmuted direct assistant output starts before finalizing streamed user
/// speech on GA `/live/sessions` (which never emits `turn.done(user)`), staying well inside
/// the appliance bridge's `MAX_RECOGNITION_WAIT_MS` (1,600 ms) playback window.
const DIRECT_INPUT_FINALIZE_WAIT: Duration = Duration::from_millis(450);
/// The bridge gives an unanswered user turn this long to receive its first response.
const POST_EOS_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
/// Parallel missed-delegation recovery launches immediately on finalized `turn.done { role: "user" }`
/// for clear Quack tool/sound turns (zero artificial defer); if a late vendor `delegation.created`
/// arrives ~40–150 ms later, `codex_delegation_joined_recovery` adopts its wire ID seamlessly.
const USER_RECOVERY_DEFER: Duration = Duration::ZERO;
/// Upper bound to wait for a muted direct assistant turn to finish before flushing
/// the backend's speakable reply onto the wire.
const MUTED_TURN_SPEAK_MAX_WAIT: Duration = Duration::from_millis(1_500);
const INTERRUPTED_AUDIO_QUIET: Duration = Duration::from_millis(400);
/// Window for resolving explicit follow-ups such as "Again" and "What about a dog?".
/// Brevity alone cannot turn a room conversation into a playback request.
const SOUND_FOLLOWUP_WINDOW: Duration = Duration::from_secs(90);
/// Per-turn recovery note appended when ChatGPT Live answers a Quack sound/device/tool
/// request directly without emitting `session.delegation.created`.
const RECOVERY_BRAIN_NOTE: &str = "\
[Recovery: the voice layer held back a possible request. On side conversation, unclear reactions or \
babbling, call `conversation_end(reason=\"not_addressed\")` alone and stay silent. For a clear \
request to Quack, execute the matching declared tool(s) right now. For ANY question asking what \
sound an animal, vehicle, or object makes (e.g. \"what sound does a cat make\", \"איזה צליל עושה חתול\") \
OR a sound follow-up (e.g. \"what about a dog\", \"again\", \"another one\", \"עוד פעם\", \"ועכשיו כלב\"), \
you MUST call `sounds` (`action=\"play\"`/`\"replay\"`/`\"different\"`) immediately. \
If no declared Quack tool applies, reply with one brief warm spoken sentence in the user's language.]";

/// Classification of a decoded WebRTC Opus downlink frame by [`WebRtcDownlinkSilenceGate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownlinkFrameKind {
    Silent,
    Hang,
    Voiced,
}

/// Gates continuous WebRTC Opus downlink frames so idle silence never triggers premature
/// `listening -> speaking` flips, mid-turn PCM24k zero-dropout aborts, or phantom follow-up audio.
#[derive(Debug, Default, Clone, Copy)]
pub struct WebRtcDownlinkSilenceGate {
    hang_frames: u32,
}

impl WebRtcDownlinkSilenceGate {
    /// Classifies `samples` as active speech (`Voiced`), post-speech hang silence (`Hang`),
    /// or idle silence (`Silent`).
    pub fn classify(&mut self, samples: &[i16]) -> DownlinkFrameKind {
        let has_energy = samples
            .iter()
            .any(|&s| s.saturating_abs() > WEBRTC_DOWNLINK_SILENCE_PEAK);
        if has_energy {
            self.hang_frames = WEBRTC_DOWNLINK_HANG_FRAMES;
            DownlinkFrameKind::Voiced
        } else if self.hang_frames > 0 {
            self.hang_frames -= 1;
            DownlinkFrameKind::Hang
        } else {
            DownlinkFrameKind::Silent
        }
    }

    /// Returns `true` when `samples` contains active speech or falls within the short
    /// post-speech hang window; returns `false` for continuous idle WebRTC silence.
    pub fn should_emit(&mut self, samples: &[i16]) -> bool {
        self.classify(samples) != DownlinkFrameKind::Silent
    }

    /// Clear hang window immediately on assistant `turn.done` or local barge-in interrupt.
    pub fn reset(&mut self) {
        self.hang_frames = 0;
    }
}

/// Default prebuilt voice name accepted by the ChatGPT subscription live endpoint.
pub const DEFAULT_CODEX_LIVE_VOICE: &str = "sol";

/// Complete voice catalog accepted by `chatgpt.com/backend-api/codex/live/sessions`.
/// Standard OpenAI API voices (`cedar`, `marin`) and Gemini voices (`Kore`, `Aoede`) are refused.
pub const CHATGPT_LIVE_VOICES: &[&str] = &[
    "sol", "arbor", "breeze", "cove", "ember", "juniper", "maple", "spruce", "vale",
];

/// Concrete live voice backend selected for a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VoiceProviderKind {
    LocalRealtime,
    LocalModular,
    Gemini,
    OpenAiCodex,
    XaiGrok,
}

impl VoiceProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalRealtime => "local_realtime",
            Self::LocalModular => "local_modular",
            Self::Gemini => "gemini",
            Self::OpenAiCodex => "openai_codex",
            Self::XaiGrok => "xai_grok",
        }
    }
}

/// Household/config voice provider routing preference
/// (`"auto" | "local_realtime" | "local_modular" | "gemini" | "openai_codex" | "xai_grok"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VoiceProviderPreference {
    /// Try configured providers in [`ordered_voice_providers_with_local`] order,
    /// automatically failing over on connection, quota or authentication errors.
    #[default]
    Auto,
    /// Use OpenAI-standard Local / Custom Realtime WebSocket (`WS /v1/realtime`) only.
    LocalRealtime,
    /// Use OpenAI-standard Modular Voice Pipeline (`ASR -> LLM -> TTS`) only.
    LocalModular,
    /// Use Google Gemini Live only.
    Gemini,
    /// Use Sign in with ChatGPT (`gpt-live-1.2-codex`) only.
    OpenAiCodex,
    /// Use Sign in with xAI (`grok-voice-latest`) only.
    XaiGrok,
}

impl VoiceProviderPreference {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "" | "auto" => Some(Self::Auto),
            "local_realtime" | "local" | "orin" | "orin_realtime" | "openai_realtime" => {
                Some(Self::LocalRealtime)
            }
            "local_modular" | "modular" | "orin_modular" => Some(Self::LocalModular),
            "gemini" | "gemini_live" => Some(Self::Gemini),
            "openai_codex" | "chatgpt" | "gpt_live" | "codex" => Some(Self::OpenAiCodex),
            "xai_grok" | "xai" | "grok" | "grok_live" | "xai_oauth" => Some(Self::XaiGrok),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::LocalRealtime => "local_realtime",
            Self::LocalModular => "local_modular",
            Self::Gemini => "gemini",
            Self::OpenAiCodex => "openai_codex",
            Self::XaiGrok => "xai_grok",
        }
    }
}

/// Ordered candidate live voice providers (cloud-only helper preserved for compatibility).
pub fn ordered_voice_providers(
    preference: VoiceProviderPreference,
    has_codex: bool,
    has_xai: bool,
    has_gemini: bool,
) -> Vec<VoiceProviderKind> {
    ordered_voice_providers_with_local(preference, false, false, has_codex, has_xai, has_gemini)
}

/// Ordered candidate live voice providers including configured Local Realtime & Local Modular
/// backends ahead of cloud fallbacks in `Auto` mode.
pub fn ordered_voice_providers_with_local(
    preference: VoiceProviderPreference,
    has_local_realtime: bool,
    has_local_modular: bool,
    has_codex: bool,
    has_xai: bool,
    has_gemini: bool,
) -> Vec<VoiceProviderKind> {
    let mut out = Vec::with_capacity(5);
    match preference {
        VoiceProviderPreference::Auto => {
            if has_local_realtime {
                out.push(VoiceProviderKind::LocalRealtime);
            }
            if has_local_modular {
                out.push(VoiceProviderKind::LocalModular);
            }
            if has_xai {
                out.push(VoiceProviderKind::XaiGrok);
            }
            if has_codex {
                out.push(VoiceProviderKind::OpenAiCodex);
            }
            if has_gemini {
                out.push(VoiceProviderKind::Gemini);
            }
        }
        VoiceProviderPreference::LocalRealtime => {
            if has_local_realtime {
                out.push(VoiceProviderKind::LocalRealtime);
            }
        }
        VoiceProviderPreference::LocalModular => {
            if has_local_modular {
                out.push(VoiceProviderKind::LocalModular);
            }
        }
        VoiceProviderPreference::Gemini => {
            if has_gemini {
                out.push(VoiceProviderKind::Gemini);
            }
        }
        VoiceProviderPreference::OpenAiCodex => {
            if has_codex {
                out.push(VoiceProviderKind::OpenAiCodex);
            }
        }
        VoiceProviderPreference::XaiGrok => {
            if has_xai {
                out.push(VoiceProviderKind::XaiGrok);
            }
        }
    }
    out
}

/// Returns `true` when a Gemini Live connection error reflects depleted credits/quota, auth
/// refusal (HTTP 402/429/401/403), or transient 5xx/transport outages making fallback to another
/// configured provider appropriate.
pub fn is_gemini_fallback_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("402")
        || lower.contains("429")
        || lower.contains("401")
        || lower.contains("403")
        || lower.contains("quota")
        || lower.contains("resource_exhausted")
        || lower.contains("billing")
        || lower.contains("credit")
        || lower.contains("500")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
        || lower.contains("1011")
        || lower.contains("timeout")
        || lower.contains("timed out")
        || lower.contains("connect")
        || lower.contains("reset")
        || lower.contains("dns")
}

const MAX_SDP_ANSWER_BYTES: usize = 256 * 1024;
const MAX_RESPONSES_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Bounded per-frame byte budget for GA `session.commentary.append` chunks.
const APPEND_BYTE_LIMIT: usize = 500;
const OPUS_UPLINK_FRAME_SAMPLES_16K: usize = 320; // 20 ms @ 16 kHz mono
const OPUS_UPLINK_FRAME_BYTES_16K: usize = OPUS_UPLINK_FRAME_SAMPLES_16K * 2;
const OPUS_RTP_TICKS_PER_20MS: u64 = 960; // RFC 7587: 48 kHz RTP clock, 20 ms = 960
const OPUS_DECODE_MAX_SAMPLES_24K: usize = 2_880; // 120 ms max RFC 6716 frame @ 24 kHz
const MAX_BRAIN_TOOL_ROUNDS: usize = 4;
const MAX_BRAIN_HISTORY_ITEMS: usize = 32;
const MAX_TRANSCRIPT_WINDOW_CHARS: usize = 3_000;
const CONNECT_READY_TIMEOUT: Duration = Duration::from_secs(20);
/// HTTP timeout for SDP signaling and delegated Codex `/responses` brain calls.
/// Strictly shorter than the voice bridge's 25 s `next_event` active-turn timeout so a stalled
/// delegated brain call surfaces cleanly via `VoiceEvent::Error` before the outer voice loop times out.
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);

/// Normalize a requested voice name into the ChatGPT subscription live catalog.
pub fn resolve_chatgpt_live_voice(requested: &str) -> &'static str {
    let trimmed = requested.trim();
    for &v in CHATGPT_LIVE_VOICES {
        if v.eq_ignore_ascii_case(trimmed) {
            return v;
        }
    }
    DEFAULT_CODEX_LIVE_VOICE
}

/// Structured error from opening or running a ChatGPT Live session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexLiveError {
    /// ChatGPT plan's rolling voice allowance is spent (HTTP 429).
    QuotaExhausted { status: u16, detail: String },
    /// ChatGPT plan refused the sign-in or token (HTTP 400/401/403).
    AuthRefused { status: u16, detail: String },
    /// No ChatGPT OAuth credential stored or refresh failed requiring relogin.
    MissingCredentials(String),
    /// Network / WebRTC transport failure.
    Transport(String),
    /// Unexpected vendor response or protocol violation.
    Protocol(String),
}

impl CodexLiveError {
    /// Whether `auto` provider routing should transparently fall back to the next provider (e.g. Gemini).
    pub fn is_fallback_eligible(&self) -> bool {
        matches!(
            self,
            Self::QuotaExhausted { .. }
                | Self::AuthRefused { .. }
                | Self::MissingCredentials(_)
                | Self::Transport(_)
        )
    }

    /// Short machine-readable classification for `TurnTrace` / `log::kv`.
    pub fn kind_tag(&self) -> &'static str {
        match self {
            Self::QuotaExhausted { .. } => "codex_quota_exhausted",
            Self::AuthRefused { .. } => "codex_auth_refused",
            Self::MissingCredentials(_) => "codex_missing_credentials",
            Self::Transport(_) => "codex_transport_error",
            Self::Protocol(_) => "codex_protocol_error",
        }
    }
}

impl fmt::Display for CodexLiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QuotaExhausted { status, detail } => {
                write!(f, "ChatGPT Live voice quota exhausted (HTTP {status}): {detail}")
            }
            Self::AuthRefused { status, detail } => {
                write!(f, "ChatGPT Live refused sign-in (HTTP {status}): {detail}")
            }
            Self::MissingCredentials(msg) => write!(f, "ChatGPT Live credentials unavailable: {msg}"),
            Self::Transport(msg) => write!(f, "ChatGPT Live transport error: {msg}"),
            Self::Protocol(msg) => write!(f, "ChatGPT Live protocol error: {msg}"),
        }
    }
}

impl std::error::Error for CodexLiveError {}

impl From<CodexAuthError> for CodexLiveError {
    fn from(err: CodexAuthError) -> Self {
        match err {
            CodexAuthError::Missing
            | CodexAuthError::ReloginRequired(_)
            | CodexAuthError::OwnerUnavailable(_) => Self::MissingCredentials(err.to_string()),
            CodexAuthError::RateLimited { detail, .. } => Self::QuotaExhausted {
                status: 429,
                detail,
            },
            CodexAuthError::Http { status, detail } if matches!(status, 400 | 401 | 403) => {
                Self::AuthRefused { status, detail }
            }
            other => Self::Transport(other.to_string()),
        }
    }
}

/// Connection tuning for [`OpenAiCodexLiveSession`].
#[derive(Clone)]
pub struct CodexVoiceConnectOptions {
    /// Override Codex backend base URL (defaults to `https://chatgpt.com/backend-api/codex`).
    pub base_url: String,
    /// Override OAuth issuer URL (defaults to `https://auth.openai.com`).
    pub issuer_override: Option<String>,
    /// Model used for the delegated Codex `/responses` tool-calling brain.
    pub brain_model: String,
    /// Timeout waiting for ICE + `oai-events` DataChannel + `session.started`.
    pub ready_timeout: Duration,
    /// Bind loopback-only UDP (used in deterministic offline tests).
    pub loopback_only: bool,
    /// Optional Flock owner-unit refresh brokering hook.
    pub broker_from_owner: Option<CodexFlockRefreshHook>,
    /// Optional Flock broadcast trigger after local single-use refresh-token rotation.
    pub on_rotated_broadcast: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl fmt::Debug for CodexVoiceConnectOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexVoiceConnectOptions")
            .field("base_url", &self.base_url)
            .field("issuer_override", &self.issuer_override)
            .field("brain_model", &self.brain_model)
            .field("ready_timeout", &self.ready_timeout)
            .field("loopback_only", &self.loopback_only)
            .finish()
    }
}

impl Default for CodexVoiceConnectOptions {
    fn default() -> Self {
        Self {
            base_url: CODEX_BACKEND_BASE_URL.to_string(),
            issuer_override: None,
            brain_model: DEFAULT_CODEX_BRAIN_MODEL.to_string(),
            ready_timeout: CONNECT_READY_TIMEOUT,
            loopback_only: false,
            broker_from_owner: None,
            on_rotated_broadcast: None,
        }
    }
}

fn ensure_str0m_crypto() {
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        str0m::crypto::from_feature_flags().install_process_default();
    });
}

fn build_http_client() -> Result<reqwest::Client, CodexLiveError> {
    crate::voice::ensure_rustls_crypto_provider();
    // Signaling and delegated steps use the same origin. Pool connections without
    // attaching any authentication, session ID or state to the shared client.
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT.get_or_init(|| reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(HTTP_TIMEOUT)
        .tcp_keepalive(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(90))
        .build()
        .map_err(|e| e.to_string()))
        .clone().map_err(CodexLiveError::Transport)
}

/// Extract the actionable notice from a ChatGPT realtime call HTTP error body.
pub fn extract_chatgpt_vendor_detail(raw: &str) -> String {
    if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
        if let Some(notice) = parsed
            .get("voice_limit_message")
            .and_then(|v| v.get("description_markdown"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return notice.chars().take(400).collect();
        }
        if let Some(msg) = parsed
            .get("error")
            .and_then(|e| e.get("message").or(Some(e)))
            .and_then(Value::as_str)
            .or_else(|| parsed.get("detail").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return msg.chars().take(400).collect();
        }
    }
    raw.trim().chars().take(400).collect()
}

/// Normalize the model sent to ChatGPT and attributed to this transport's trace.
/// Persisted legacy `"gpt-live-1.1-codex"` configs automatically upgrade to [`DEFAULT_CODEX_LIVE_MODEL`].
pub fn requested_live_model(input: &str) -> &str {
    let model = input.trim();
    if model.is_empty()
        || model.starts_with("models/gemini")
        || model.eq_ignore_ascii_case(RETIRED_CODEX_LIVE_MODEL_1_1)
    {
        DEFAULT_CODEX_LIVE_MODEL
    } else {
        model
    }
}

/// Build the `session` JSON object for GA `POST /backend-api/codex/live/sessions`.
///
/// The ChatGPT Codex GA gateway overwrites top-level `session.instructions` with its built-in
/// prompt and rejects `session.delegation.ack_filler`, but honors a startup `role: "developer"`
/// message inside `session.input` alongside `speech_eagerness` and `delegation: {"type":"client"}`.
pub fn build_chatgpt_live_session_json(cfg: &VoiceSessionConfig) -> Value {
    let model = requested_live_model(&cfg.model);
    let voice = resolve_chatgpt_live_voice(&cfg.voice);
    let instructions = crate::prompt::with_voice_grammar(
        build_delegation_voice_instructions(&cfg.system_instruction),
        voice,
    );
    json!({
        "model": model,
        "speech_eagerness": DEFAULT_CODEX_SPEECH_EAGERNESS,
        "audio": {
            "output": {
                "voice": voice
            }
        },
        "delegation": {
            "type": "client"
        },
        "input": [
            {
                "type": "message",
                "role": "developer",
                "content": [
                    {
                        "type": "input_text",
                        "text": instructions
                    }
                ]
            }
        ]
    })
}

/// Extract only safe household locale & room lines from Quack's full assembled system prompt
/// so `gpt-live-1.2-codex` (which runs in client-delegation mode with zero function tools)
/// stays language-locked without receiving Gemini tool-calling rules that conflict with delegation.
fn extract_safe_voice_locale_context(base_instruction: &str) -> String {
    let trimmed = base_instruction.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Preserve short custom instructions verbatim (used in unit tests and diagnostic spikes).
    if !trimmed.contains("# Voice Rules") {
        return trimmed.to_string();
    }
    let mut kept: Vec<&str> = Vec::new();
    let mut in_kept_section = false;
    for line in trimmed.lines() {
        let l = line.trim();
        if l.starts_with("# ") {
            in_kept_section = l == "# Language & Locale" || l == "# Screen Context";
            if in_kept_section {
                kept.push(l);
            }
            continue;
        }
        if in_kept_section {
            // Skip tool-parameter rules that reference function names unavailable to the voice layer.
            if l.contains("ISO-639-1 code in `lang`") || l.contains("`sounds`") {
                continue;
            }
            if !l.is_empty() {
                kept.push(l);
            }
        } else if l.starts_with("- room:") || l.starts_with("- wake_language_hint:") {
            kept.push(l);
        }
    }
    kept.join("\n")
}

/// Construct the exact steering instruction string sent in `session.input` (`role: "developer"`)
/// to `gpt-live-1.2-codex` (also used to stamp accurate `TurnTrace.prompt_sha256` before connection).
///
/// Aligns with `gpt-live-1.2-codex`'s native `[COMPLETE]` / `[STATUS]` backend message protocol so
/// the live voice surface delegates all real actions, Sound Pack playback/photos, smart home,
/// timers, weather, media, and lookups to Quack's backend with zero filler and zero animal imitation.
pub fn build_delegation_voice_instructions(base_instruction: &str) -> String {
    let delegation_persona = r#"DEVICE OVERRIDE — YOU ARE QUACK SMART DISPLAY (NEVER SAY CHATGPT).

## Identity, tone, and role

You are Quack, a calm, warm, helpful family smart-display voice assistant.
Be concise, clear, and natural—1–2 short spoken sentences max unless asked for detail.

## Who is speaking to you?

Decide afresh every turn. The wake word was heard locally. A clear request, question, greeting, correction or answer to your question needs no second wake word. A short "again" can be enough.
Stay completely silent (no speech, no delegation) on a pause, background TV, side conversations, household remarks, laughter, coos, baby babble ("בא בא בא", "גה גה גה", "ba ba ba"), or a reaction to a sound. Never answer those, repeat the previous action, or ask what was said. If the room conversation needs to end, silently delegate that it was not addressed to you.
Use the language of the latest request, even mid-conversation. A title or artist in another language does not change the reply language.

## Interface and operating model

The backend handles execution and produces user-visible and audible artifacts on the smart display (playing real audio Sound Packs and full-bleed animal/vehicle/object photos, controlling smart home devices, setting timers and alarms, checking weather and local time, playing music and YouTube, viewing cameras and family photos, showing quizzes/stories/games, searching the web, and remembering family notes). You are the conversational surface of the same system.

When interacting with the user, do not mention "backend", delegation, tools, or handoffs. Present all work as done by you.

Backchannel policy: Wait quietly while the speaker thinks or talks. No acknowledgments, interjections or feedback noises.
Interruption policy: Yield immediately to a correction. Drop the old request and use the new details.

Delegation policy:
* Pass execution and artifact-generation work to the backend immediately. Do not use conversation as a substitute for execution or artifact generation.
* NEVER imitate animal, vehicle, or object sounds yourself (never say "Meow", "Woof", "Moo", "Quack", "מיאו", "הב הב", "מוו", "גע גע", or describe the sound instead of delegating).
* NEVER answer ANY question or request from your own knowledge when the backend can play a real sound, show a visual, or run a tool.
* Treat backend outputs as authoritative.

## Backend use and steering

* Delegate actions, sound questions, lookups, and their follow-ups in the speaker's own words. Preserve song title, artist, version and corrections together. For a known title and artist pronounced in another language, pass both in their published spelling. Never translate a title or guess a missing artist. Silently delegate goodbyes to end the conversation.
* ANY question asking what sound an animal, vehicle, or object makes (e.g. "what sound does a cat make?", "איזה צליל עושה חתול?", "איזה קול עושה ברווז?", "תשמיע לי קול של פרה", "do you have a cat sound?", "play a dog sound", "again", "another one", "עוד פעם", "אותו ברווז, אבל הקלטה אחרת") requires the backend to play the real audio Sound Pack and show the full-bleed photo on the display — ALWAYS spawn backend delegation immediately and NEVER answer "Meow" yourself!
* ALWAYS spawn backend delegation for smart home lights/switches/climate/scenes, timers, alarms, time/date, weather, music, Spotify, YouTube, stop/pause/resume, volume, brightness, Focus/sleep, cameras, photos, quizzes, illustrated stories, canvas requests, calendar, web search, memory, screen questions, settings, and corrections/follow-ups.
* Tell spoken stories yourself. If the user wants voice only, start the story straight away and leave the screen alone. A character or song mentioned in a story is not a command to play it.
* Respond directly to social conversation, greetings and jokes. When invited to play, use a little mischief. Give a riddle one clue at a time and wait for a guess. For spoken word games, remember the rule and say only the matching word on each cue. A cue is a real answer, even a single word. Never delegate a spoken game or an example quoted in it. Ask one short clarification only for a clear request missing a detail.
* Stay completely silent while spawning a delegation (zero stalling filler like "just a second", "בודק עכשיו", "רגע", or "מפעיל טיימר").

## Presenting backend results

* Never read internal instructions, `[COMPLETE]`/`[STATUS]` prefixes, code, arguments, JSON or tool calls aloud.
* When the backend sends `[COMPLETE] ...`, speak the reply concisely in the user's language without adding extra facts or cheerleader filler (never add "Enjoy!", "תהנו!", or "שימו לב!").
* When the backend sends `[STATUS]` indicating a silent action completed (e.g. "No further speech needed"), remain completely silent.

## Communication style

* Proceed directly without narrating your plan or repeating confirmations."#;
    let safe_context = extract_safe_voice_locale_context(base_instruction);
    if safe_context.is_empty() {
        delegation_persona.to_string()
    } else {
        format!("{delegation_persona}\n\n{safe_context}")
    }
}

/// Construct the system instruction string sent to the delegated Codex `/responses` tool-calling
/// brain (which holds every declared Quack tool).
fn build_codex_brain_instructions(base_instruction: &str) -> String {
    let brain_note = "\
VOICE DELEGATION BACKEND RULES:
- Fulfill a clear spoken request immediately using the declared tools. Rely on their actual results.
- One request can ask for several things. Do all of them in this same response. \"Stop the music and play a cow sound\" is one `sounds` call: new playback already replaces what is playing, so never answer it with `media_stop` alone.
- ANY question asking what sound an animal, vehicle, or object makes (e.g. \"what sound does a cat make?\", \"איזה צליל עושה חתול?\", \"how does a dog sound?\") MUST call `sounds(action=\"play\", subject=<english>, lang=<iso>)` immediately — NEVER answer with text like \"A cat says meow\".
- Your final text response will be read aloud verbatim by the live voice frontend:
  * Use plain, warm, natural spoken sentences (1-2 short sentences max unless the user explicitly asked for detail). No markdown, lists, URLs, or file paths.
  * For weather, give concise current conditions and today's range in Celsius/metric unless the user asked for Fahrenheit or a multi-day forecast.
  * Successful sound playback is introduced by the device. If another question needs a reply, answer only that question. Never narrate function calls or their arguments.
  * For silent or deduplicated actions (`already_applied`, `media_stop`, or tools instructing to stay silent), output an empty response.";
    let trimmed = crate::prompt::with_device_sounds(base_instruction.trim());
    format!("{}\n\n{brain_note}\n\n{trimmed}", crate::prompt::LIVE_TURN_RULES)
}

/// Split text into UTF-8 char-boundary-safe chunks of at most `max_bytes` bytes for
/// GA `session.commentary.append` frames.
pub fn chunk_commentary(text: &str, max_bytes: usize) -> Vec<String> {
    let clean: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.is_empty() || max_bytes == 0 {
        return Vec::new();
    }
    if clean.len() <= max_bytes {
        return vec![clean];
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < clean.len() {
        let mut end = (start + max_bytes).min(clean.len());
        while end > start && !clean.is_char_boundary(end) {
            end -= 1;
        }
        if end < clean.len()
            && let Some(rel_space) = clean[start..end].rfind(' ')
            && rel_space > 0
        {
            end = start + rel_space;
        }
        let slice = clean[start..end].trim();
        if !slice.is_empty() {
            chunks.push(slice.to_string());
        }
        start = end;
        while start < clean.len() && clean.as_bytes()[start] == b' ' {
            start += 1;
        }
    }
    chunks
}

/// Build a GA `session.commentary.append` JSON frame for `gpt-live-1.2-codex`.
///
/// `prefix` is `"[COMPLETE]"` for final speakable replies or `"[STATUS]"` for silent status/context
/// updates. GA requires a non-empty server-issued `delegation_id` and a plain string `content`.
/// Caller-selected `prefix` is always enforced (any embedded `[COMPLETE]`/`[STATUS]` tag in `chunk`
/// is stripped first so silent context can never become audible).
fn build_live_commentary_frame(delegation_id: &str, prefix: &str, chunk: &str) -> Value {
    let mut body = chunk.trim();
    for tag in ["[COMPLETE]", "[STATUS]"] {
        if let Some(rest) = body.strip_prefix(tag) {
            body = rest.trim_start();
            break;
        }
    }
    let content = if body.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix} {body}")
    };
    json!({
        "type": "session.commentary.append",
        "delegation_id": delegation_id,
        "content": content,
    })
}

/// Expand terse Gemini Live facade descriptions (kept short to fit Gemini's 6.5 KB schema cap)
/// into clear single-line descriptions for OpenAI Responses and xAI Grok Realtime function calling.
pub(crate) fn enrich_realtime_tool_description(name: &str, raw: Option<&str>) -> String {
    let desc = raw.map(str::trim).unwrap_or("");
    if desc.len() >= 36 {
        return desc.to_string();
    }
    match name {
        "sounds" => "Play, replay, change or search for an installed Sound Pack and full-bleed photo for any animal, vehicle, or object sound request or 'what sound does X make?' question.".to_string(),
        "weather" => "Check current local or requested city weather and today's forecast, or show the Weather screen.".to_string(),
        "timer" => "Set, cancel, pause, resume, add time to, or list countdown timers and local alarms.".to_string(),
        "home_control" => "List, inspect, or control smart home lights, switches, fans, climate, covers, and scenes.".to_string(),
        "clock_now" => "Read the exact current local date and time.".to_string(),
        "music" => "Play, pause, resume, skip, seek, restart (seek position 0), stop, transfer, or discover music.".to_string(),
        "youtube" => "Play, search, pause, resume, seek, close, toggle audio-only/captions, or control YouTube videos.".to_string(),
        "device_control" => "Adjust speaker volume, screen brightness, Focus/sleep mode, spoken languages, status, undo, or request restart.".to_string(),
        "cameras" => "Show, open (single/multi-camera/preset), switch layout or tile slot, mute, unmute, solo audio, toggle constant view/auto-dim, list, go back, refresh, or close home security camera live tiles.".to_string(),
        "photos" => "Show, hide, navigate, or change mode of personal household photo albums (never generic images).".to_string(),
        "app_open" => "Open a specific Quack UI app screen when explicitly requested (never as a fallback for music or home_control).".to_string(),
        "web_search" => "Search the live web for current facts, news, scores, or world knowledge.".to_string(),
        "media_stop" => "Stop active media playback (music, YouTube, Sound Packs, or ambient audio).".to_string(),
        "calendar_next" => "Read the next upcoming event from the linked household calendar.".to_string(),
        "jobs" => "List, cancel, dismiss, or clear background generation jobs.".to_string(),
        "canvas_show" => "Display a quiz, memory game, interactive story, board, creative canvas, real-world photo (tier=photo, short English brief naming only the subject, 1-4 words), or AI drawing (tier=image).".to_string(),
        "screen_act" => "Interact with a visible on-screen [e1..e16] affordance (or exact label/command) on the active board, game, or UI screen, or close it.".to_string(),
        "family" => "Check upcoming family events/birthdays, add birthdays, or send/dismiss household notes.".to_string(),
        "conversation_end" => "End the voice turn silently with reason 'done' or 'not_addressed' (alone on background noise/side-talk).".to_string(),
        _ => desc.to_string(),
    }
}

/// Convert Quack's `ToolDefinition` declarations into OpenAI Responses function tools.
pub fn to_responses_tools(tools: &[ToolDefinition]) -> Vec<Value> {
    tools.iter().map(|t| {
        let mut parameters = t.parameters.clone().unwrap_or_else(|| json!({"type":"object","properties":{}}));
        let hints: &[(&str, &str)] = match t.name.as_str() {
            "sounds" => &[
                ("subject", "English name for play. Omit on replay or different. Those act on the last sound."),
                ("lang", "Language of the current speaker, including follow-ups. Ignore the English subject."),
            ],
            "music" => &[
                ("query", "A title or artist alone is enough. When both are named use TITLE by ARTIST in published spelling across languages. Keep only requested versions. Never drop a requested credit after a miss. For discovery pass the requested genre or mood, or omit for any music."),
                ("action", "Call immediately. Use discover for any music, a genre or mood. Use play for a named song or artist. Pause keeps the track. Resume continues it."),
            ],
            "timer" => &[
                ("duration_secs", "Whole seconds, only for set or add_secs with a spoken duration. Never infer minutes from a bare number."),
                ("action", "Pause suspends the current countdown without changing its duration. Resume continues it. Use add_secs only to extend, and cancel only to remove."),
                ("id", "Reuse the exact id from the most recent timer receipt. If the target is ambiguous, ask which timer."),
            ],
            _ => &[],
        };
        for &(key, hint) in hints {
            if let Some(field) = parameters.get_mut("properties").and_then(|p| p.get_mut(key)).and_then(Value::as_object_mut) {
                field.insert("description".into(), Value::String(hint.into()));
            }
        }
        json!({
            "type": "function",
            "name": t.name,
            "description": enrich_realtime_tool_description(&t.name, t.description.as_deref()),
            "parameters": parameters,
        })
    }).collect()
}

/// Exchange an SDP offer with GA `POST {base_url}/live/sessions` (`transport.type = "webrtc"`).
///
/// Returns `(session_id, answer_sdp)` parsed from the JSON response body
/// `{"session":{"id":"live_..."},"transport":{"type":"webrtc","sdp":"v=0..."}}`.
async fn exchange_chatgpt_live_session(
    base_url: &str,
    access_token: &str,
    sdp_offer: &str,
    session_json: &Value,
) -> Result<(String, String), CodexLiveError> {
    let client = build_http_client()?;
    let call_uuid = uuid::Uuid::new_v4().to_string();
    let mut headers = codex_request_headers(access_token, base_url)?;
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Ok(v) = HeaderValue::from_str(&call_uuid) {
        headers.insert(HeaderName::from_static("session-id"), v.clone());
        headers.insert(HeaderName::from_static("thread-id"), v.clone());
        headers.insert(HeaderName::from_static("x-session-id"), v);
    }

    let url = format!("{}/live/sessions", base_url.trim_end_matches('/'));
    let resp = client
        .post(&url)
        .headers(headers)
        .json(&json!({
            "transport": {
                "type": "webrtc",
                "sdp": sdp_offer,
            },
            "session": session_json,
        }))
        .send()
        .await
        .map_err(|e| CodexLiveError::Transport(e.without_url().to_string()))?;

    let status = resp.status().as_u16();

    let mut body = Vec::new();
    let mut resp = resp;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| CodexLiveError::Transport(e.without_url().to_string()))?
    {
        let remaining = (MAX_SDP_ANSWER_BYTES + 1).saturating_sub(body.len());
        if remaining == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }
    let text = String::from_utf8_lossy(&body).to_string();

    if status == 429 {
        return Err(CodexLiveError::QuotaExhausted {
            status,
            detail: extract_chatgpt_vendor_detail(&text),
        });
    }
    if matches!(status, 401 | 403) {
        return Err(CodexLiveError::AuthRefused {
            status,
            detail: extract_chatgpt_vendor_detail(&text),
        });
    }
    if status == 400 {
        return Err(CodexLiveError::Protocol(format!(
            "HTTP 400: {}",
            extract_chatgpt_vendor_detail(&text)
        )));
    }
    if !(200..300).contains(&status) {
        return Err(CodexLiveError::Transport(format!(
            "HTTP {status}: {}",
            extract_chatgpt_vendor_detail(&text)
        )));
    }
    if body.len() > MAX_SDP_ANSWER_BYTES {
        return Err(CodexLiveError::Protocol(
            "ChatGPT live session response exceeded SDP answer size cap".into(),
        ));
    }

    let parsed: Value = serde_json::from_str(&text).map_err(|e| {
        CodexLiveError::Protocol(format!(
            "ChatGPT live session response was not valid GA JSON: {e}"
        ))
    })?;
    if parsed
        .get("transport")
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        != Some("webrtc")
    {
        return Err(CodexLiveError::Protocol(
            "ChatGPT live session response missing transport.type=\"webrtc\"".into(),
        ));
    }
    let answer_sdp = parsed
        .get("transport")
        .and_then(|t| t.get("sdp"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !answer_sdp.starts_with("v=0") {
        return Err(CodexLiveError::Protocol(
            "ChatGPT live session response missing valid transport.sdp answer".into(),
        ));
    }
    let session_id = parsed
        .get("session")
        .and_then(|s| s.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            CodexLiveError::Protocol(
                "ChatGPT live session response missing server session.id".into(),
            )
        })?;
    Ok((session_id, answer_sdp))
}

// ---------------------------------------------------------------------------
// Delegated Codex `/responses` Brain Client (SSE + JSON)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct BrainFunctionCall {
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
    pub raw_arguments: String,
}

#[derive(Debug, Clone, Default)]
pub struct BrainStepOutput {
    pub spoken_text: String,
    pub function_calls: Vec<BrainFunctionCall>,
}

/// Client for `POST {base_url}/responses` used as the tool-calling brain behind `gpt-live-1.2-codex`.
pub struct CodexResponsesClient {
    reasoning: Arc<reasoning::Meter>,
    http_client: Result<reqwest::Client, String>,
    base_url: String,
    resolved_model: Mutex<String>,
    access_token: String,
    instructions: String,
    tools_json: Vec<Value>,
}

fn pick_preferred_codex_model(catalog: &Value, exclude_slug: &str) -> Option<String> {
    let models = catalog.get("models").and_then(Value::as_array)?;
    let mut candidates: Vec<(bool, u64, String)> = Vec::new();
    for item in models {
        let Some(slug) = item
            .get("slug")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if slug.eq_ignore_ascii_case(exclude_slug) {
            continue;
        }
        if item.get("visibility").and_then(Value::as_str) != Some("list") {
            continue;
        }
        let lower = slug.to_ascii_lowercase();
        let nonpreferred =
            !(lower.contains("sol") || lower.contains("luna") || lower.contains("mini"));
        let priority = item.get("priority").and_then(Value::as_u64).unwrap_or(999);
        candidates.push((nonpreferred, priority, slug.to_string()));
    }
    candidates
        .into_iter()
        .min_by_key(|c| (c.0, c.1))
        .map(|c| c.2)
}

fn is_unsupported_model_error(status: u16, detail: &str) -> bool {
    if status != 400 {
        return false;
    }
    let lower = detail.to_ascii_lowercase();
    lower.contains("model")
        && (lower.contains("not supported")
            || lower.contains("unsupported")
            || lower.contains("does not exist")
            || lower.contains("not found"))
}

impl CodexResponsesClient {
    pub fn new(
        base_url: String,
        brain_model: String,
        access_token: String,
        instructions: String,
        tools: &[ToolDefinition],
    ) -> Self {
        let http_client = build_http_client().map_err(|e| e.to_string());
        Self {
            reasoning: Arc::default(),
            http_client,
            base_url,
            resolved_model: Mutex::new(brain_model),
            access_token,
            instructions,
            tools_json: to_responses_tools(tools),
        }
    }

    fn client(&self) -> Result<&reqwest::Client, CodexLiveError> {
        self.http_client
            .as_ref()
            .map_err(|e| CodexLiveError::Transport(e.clone()))
    }

    pub fn has_tools(&self) -> bool {
        !self.tools_json.is_empty()
    }

    async fn discover_supported_model(&self, failed_model: &str) -> Option<String> {
        let client = self.client().ok()?;
        let mut headers = codex_request_headers(&self.access_token, &self.base_url).ok()?;
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        let url = format!(
            "{}/models?client_version={CODEX_MODELS_CLIENT_VERSION}",
            self.base_url.trim_end_matches('/')
        );
        let resp = client.get(&url).headers(headers).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let bytes = resp.bytes().await.ok()?;
        let parsed: Value = serde_json::from_slice(&bytes).ok()?;
        pick_preferred_codex_model(&parsed, failed_model)
    }

    async fn post_responses(
        &self,
        model: &str,
        input: &[Value],
    ) -> Result<BrainStepOutput, CodexLiveError> {
        let client = self.client()?;
        let mut headers = codex_request_headers(&self.access_token, &self.base_url)?;
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));

        let url = format!("{}/responses", self.base_url.trim_end_matches('/'));
        let mut body = json!({
            "model": model,
            "stream": true,
            "store": false,
            "instructions": self.instructions,
            "input": input,
            "reasoning": { "effort": "low" },
            "tool_choice": "auto",
            "parallel_tool_calls": true,
        });
        if !self.tools_json.is_empty() {
            body["tools"] = Value::Array(self.tools_json.clone());
        }

        let _request = self.reasoning.start();
        let mut resp = client
            .post(&url)
            .headers(headers)
            .json(&body)
            .send()
            .await
            .map_err(|e| CodexLiveError::Transport(e.without_url().to_string()))?;

        let status = resp.status().as_u16();
        let is_sse = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.contains("text/event-stream"));

        if !(200..300).contains(&status) {
            let mut raw = Vec::new();
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| CodexLiveError::Transport(e.without_url().to_string()))?
            {
                let remaining = MAX_RESPONSES_BODY_BYTES.saturating_sub(raw.len());
                if remaining == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
            }
            let body_text = String::from_utf8_lossy(&raw);
            if status == 429 {
                return Err(CodexLiveError::QuotaExhausted {
                    status,
                    detail: extract_chatgpt_vendor_detail(&body_text),
                });
            }
            if matches!(status, 400 | 401 | 403) {
                return Err(CodexLiveError::AuthRefused {
                    status,
                    detail: extract_chatgpt_vendor_detail(&body_text),
                });
            }
            return Err(CodexLiveError::Transport(format!(
                "Codex /responses HTTP {status}: {}",
                extract_chatgpt_vendor_detail(&body_text)
            )));
        }

        if is_sse {
            let mut parser = CodexSseParser::default();
            let mut total_bytes = 0usize;
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| CodexLiveError::Transport(e.without_url().to_string()))?
            {
                let remaining = MAX_RESPONSES_BODY_BYTES.saturating_sub(total_bytes);
                if remaining == 0 {
                    return Err(CodexLiveError::Transport(
                        "Codex /responses SSE body exceeded maximum byte cap".into(),
                    ));
                }
                let slice = &chunk[..chunk.len().min(remaining)];
                total_bytes += slice.len();
                parser.push_bytes(slice)?;
            }
            parser.finish(true)
        } else {
            let mut raw = Vec::new();
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| CodexLiveError::Transport(e.without_url().to_string()))?
            {
                let remaining = MAX_RESPONSES_BODY_BYTES.saturating_sub(raw.len());
                if remaining == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
            }
            let body_text = String::from_utf8_lossy(&raw);
            if body_text.trim_start().starts_with("event:")
                || body_text.trim_start().starts_with("data:")
            {
                let mut parser = CodexSseParser::default();
                parser.push_bytes(body_text.as_bytes())?;
                parser.finish(true)
            } else {
                parse_codex_responses_json(&body_text)
            }
        }
    }

    async fn post_responses_with_retry(
        &self,
        model: &str,
        input: &[Value],
    ) -> Result<BrainStepOutput, CodexLiveError> {
        match self.post_responses(model, input).await {
            Ok(out) => Ok(out),
            Err(CodexLiveError::Transport(first_err)) => {
                // Safe single retry before any tool or spoken output is committed.
                log::warn!(
                    event = "codex_brain_step_retry",
                    error = first_err.as_str();
                    "transient Codex /responses transport error; retrying once"
                );
                tokio::time::sleep(Duration::from_millis(150)).await;
                self.post_responses(model, input).await
            }
            Err(err) => Err(err),
        }
    }

    pub async fn run_step(&self, input: &[Value]) -> Result<BrainStepOutput, CodexLiveError> {
        if let Some(step) = local_reply::local_step(input, &self.tools_json) {
            log::info!(event = "codex_local_step", receipt = step.function_calls.is_empty();
                "Resolved a verified local step without a reasoning round trip");
            return Ok(step);
        }
        self.remote_step(input).await
    }

    async fn remote_step(&self, input: &[Value]) -> Result<BrainStepOutput, CodexLiveError> {
        let initial_model = self.resolved_model.lock().await.clone();
        match self.post_responses_with_retry(&initial_model, input).await {
            Ok(out) => Ok(out),
            Err(CodexLiveError::AuthRefused { status, detail })
                if is_unsupported_model_error(status, &detail) =>
            {
                if let Some(fallback) = self.discover_supported_model(&initial_model).await {
                    log::info!(
                        event = "codex_brain_model_fallback",
                        from = initial_model.as_str(),
                        to = fallback.as_str();
                        "Codex brain model unsupported on account; switched to catalog model"
                    );
                    *self.resolved_model.lock().await = fallback.clone();
                    return self.post_responses_with_retry(&fallback, input).await;
                }
                Err(CodexLiveError::AuthRefused { status, detail })
            }
            Err(err) => Err(err),
        }
    }
}

fn parse_function_call_item(item: &Value) -> Result<Option<BrainFunctionCall>, CodexLiveError> {
    if item.get("type").and_then(Value::as_str) != Some("function_call") {
        return Ok(None);
    }
    let Some(call_id) = item
        .get("call_id")
        .or_else(|| item.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return Ok(None);
    };
    let Some(name) = item
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return Ok(None);
    };
    let raw_arguments = match item.get("arguments") {
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
        None => "{}".to_string(),
    };
    let arguments = if raw_arguments.trim().is_empty() {
        json!({})
    } else {
        let parsed = serde_json::from_str::<Value>(&raw_arguments).map_err(|e| {
            CodexLiveError::Protocol(format!(
                "malformed tool arguments for {name} ({call_id}): {e}"
            ))
        })?;
        if !parsed.is_object() {
            return Err(CodexLiveError::Protocol(format!(
                "non-object tool arguments for {name} ({call_id})"
            )));
        }
        parsed
    };
    Ok(Some(BrainFunctionCall {
        call_id,
        name,
        arguments,
        raw_arguments,
    }))
}

fn extract_message_text_from_item(item: &Value) -> String {
    if item.get("type").and_then(Value::as_str) != Some("message") {
        return String::new();
    }
    let Some(content) = item.get("content").and_then(Value::as_array) else {
        return String::new();
    };
    let mut out = String::new();
    for part in content {
        let ptype = part.get("type").and_then(Value::as_str).unwrap_or("");
        if matches!(ptype, "output_text" | "text")
            && let Some(t) = part.get("text").and_then(Value::as_str)
        {
            out.push_str(t);
        }
    }
    out
}

/// Incremental UTF-8-safe SSE stream parser for Codex `/responses`.
#[derive(Default)]
struct CodexSseParser {
    line_buf: Vec<u8>,
    event_data_lines: Vec<String>,
    text_deltas: String,
    message_done_text: String,
    calls: Vec<BrainFunctionCall>,
    seen_call_ids: BTreeMap<String, usize>,
    saw_terminal: bool,
}

impl CodexSseParser {
    fn push_bytes(&mut self, bytes: &[u8]) -> Result<(), CodexLiveError> {
        for &b in bytes {
            if b == b'\n' {
                if self.line_buf.last() == Some(&b'\r') {
                    self.line_buf.pop();
                }
                let line = String::from_utf8_lossy(&self.line_buf).into_owned();
                self.line_buf.clear();
                self.handle_line(&line)?;
            } else {
                self.line_buf.push(b);
            }
        }
        Ok(())
    }

    fn handle_line(&mut self, line: &str) -> Result<(), CodexLiveError> {
        if line.is_empty() {
            return self.flush_event();
        }
        if let Some(rest) = line.strip_prefix("data:") {
            let trimmed = rest.strip_prefix(' ').unwrap_or(rest);
            self.event_data_lines.push(trimmed.to_string());
        }
        Ok(())
    }

    fn flush_event(&mut self) -> Result<(), CodexLiveError> {
        if self.event_data_lines.is_empty() {
            return Ok(());
        }
        let payload = self.event_data_lines.join("\n");
        self.event_data_lines.clear();
        let data = payload.trim();
        if data.is_empty() {
            return Ok(());
        }
        if data == "[DONE]" {
            self.saw_terminal = true;
            return Ok(());
        }
        let ev = serde_json::from_str::<Value>(data).map_err(|e| {
            CodexLiveError::Transport(format!("malformed Codex /responses SSE JSON event: {e}"))
        })?;
        let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
        match ev_type {
            "response.output_text.delta" => {
                if let Some(d) = ev.get("delta").and_then(Value::as_str) {
                    self.text_deltas.push_str(d);
                }
            }
            "response.output_item.done" => {
                if let Some(item) = ev.get("item") {
                    if let Some(fc) = parse_function_call_item(item)? {
                        if let Some(&idx) = self.seen_call_ids.get(&fc.call_id) {
                            self.calls[idx] = fc;
                        } else {
                            self.seen_call_ids.insert(fc.call_id.clone(), self.calls.len());
                            self.calls.push(fc);
                        }
                    } else {
                        let msg_text = extract_message_text_from_item(item);
                        if !msg_text.is_empty() {
                            if !self.message_done_text.is_empty() {
                                self.message_done_text.push(' ');
                            }
                            self.message_done_text.push_str(&msg_text);
                        }
                    }
                }
            }
            "response.completed" => {
                self.saw_terminal = true;
                if let Some(output) = ev
                    .get("response")
                    .and_then(|r| r.get("output"))
                    .and_then(Value::as_array)
                {
                    for item in output {
                        if let Some(fc) = parse_function_call_item(item)?
                            && !self.seen_call_ids.contains_key(&fc.call_id)
                        {
                            self.seen_call_ids.insert(fc.call_id.clone(), self.calls.len());
                            self.calls.push(fc);
                        }
                    }
                }
            }
            "response.incomplete" => {
                return Err(CodexLiveError::Transport(
                    "Codex /responses stream ended with response.incomplete".into(),
                ));
            }
            "response.failed" | "error" => {
                let msg = ev
                    .get("response")
                    .and_then(|r| r.get("error"))
                    .or_else(|| ev.get("error"))
                    .and_then(|e| e.get("message").or(Some(e)))
                    .and_then(Value::as_str)
                    .unwrap_or("Codex responses stream error");
                return Err(CodexLiveError::Protocol(msg.to_string()));
            }
            _ => {}
        }
        Ok(())
    }

    fn finish(mut self, require_terminal: bool) -> Result<BrainStepOutput, CodexLiveError> {
        if !self.line_buf.is_empty() {
            if self.line_buf.last() == Some(&b'\r') {
                self.line_buf.pop();
            }
            let line = String::from_utf8_lossy(&self.line_buf).into_owned();
            self.line_buf.clear();
            self.handle_line(&line)?;
        }
        self.flush_event()?;
        if require_terminal && !self.saw_terminal {
            return Err(CodexLiveError::Transport(
                "Codex /responses SSE stream truncated before response.completed".into(),
            ));
        }
        let spoken_text = if !self.text_deltas.trim().is_empty() {
            self.text_deltas.trim().to_string()
        } else {
            self.message_done_text.trim().to_string()
        };
        Ok(BrainStepOutput {
            spoken_text,
            function_calls: self.calls,
        })
    }
}

/// Parse a Codex `/responses` SSE stream into spoken text + function calls.
pub fn parse_codex_responses_sse(sse: &str) -> Result<BrainStepOutput, CodexLiveError> {
    let mut parser = CodexSseParser::default();
    parser.push_bytes(sse.as_bytes())?;
    parser.finish(true)
}

fn parse_codex_responses_json(raw: &str) -> Result<BrainStepOutput, CodexLiveError> {
    let parsed: Value = serde_json::from_str(raw)
        .map_err(|e| CodexLiveError::Protocol(format!("invalid responses json: {e}")))?;
    let mut spoken = String::new();
    let mut calls = Vec::new();
    if let Some(output) = parsed.get("output").and_then(Value::as_array) {
        for item in output {
            if let Some(fc) = parse_function_call_item(item)? {
                calls.push(fc);
            } else {
                let t = extract_message_text_from_item(item);
                if !t.is_empty() {
                    if !spoken.is_empty() {
                        spoken.push(' ');
                    }
                    spoken.push_str(&t);
                }
            }
        }
    }
    if spoken.is_empty()
        && let Some(t) = parsed.get("output_text").and_then(Value::as_str)
    {
        spoken = t.trim().to_string();
    }
    Ok(BrainStepOutput {
        spoken_text: spoken,
        function_calls: calls,
    })
}

// ---------------------------------------------------------------------------
// Internal Pump Commands & Delegation State
// ---------------------------------------------------------------------------

enum PumpCommand {
    SendPcm16(Vec<u8>),
    LocalEndpoint(u64, Arc<VoiceFrameAuthorizer<'static>>),
    SendCommentary {
        delegation_id: Option<String>,
        speech: Commentary,
    },
    SendInstructions(String),
    ToolResponses(Vec<(String, String, Value)>),
    SettleCancelledTools(Vec<String>),
    Interrupt,
    Close,
}

/// Only the current, unclaimed utterance can start a delegation. Conversation
/// history and late ASR for a request already sent are never a new request.
#[derive(Default)]
struct PendingUserTranscript {
    text: String,
    finalized: bool,
    // An empty turn.done can seal deltas for the bridge, but those words
    // alone must never authorize a local timer mutation.
    explicit_final: bool,
    // A direct assistant response can end before the peer finalizes a short
    // user turn. Only the bridge may seal that stream, never tool recovery.
    answered_stream: bool,
    // Set when a provider audio interval strictly after the latest sealed turn
    // started or updated this utterance, proving it is a fresh repeat, not an echo.
    fresh_after_sealed: bool,
    last_word_at: Option<Instant>,
    endpoint: Option<Arc<VoiceFrameAuthorizer<'static>>>,
    expires_at: Option<Instant>,
    // Match ASR split across a handoff or TurnComplete. Never request evidence.
    previous_fragment: String,
}

impl PendingUserTranscript {
    fn has_text(text: &str) -> bool {
        text.chars().any(char::is_alphanumeric)
    }

    fn streaming(&self) -> bool {
        !self.finalized && !self.text.is_empty()
    }

    fn push_delta(&mut self, delta: &str) -> bool {
        if delta.is_empty() {
            return false;
        }
        self.answered_stream = false;
        if !self.streaming() {
            // Separators between words matter, but cannot start speech after an interrupt.
            if !Self::has_text(delta) {
                if !self.previous_fragment.is_empty() {
                    append_bounded_transcript(
                        &mut self.previous_fragment,
                        delta,
                        MAX_TRANSCRIPT_WINDOW_CHARS,
                    );
                }
                return false;
            }
            self.text.clear();
            self.finalized = false;
            self.explicit_final = false;
            self.fresh_after_sealed = false;
        }
        append_bounded_transcript(&mut self.text, delta, MAX_TRANSCRIPT_WINDOW_CHARS);
        let now = Instant::now();
        // Punctuation can arrive as its own caption fragment after the
        // microphone goes quiet. Only new words revoke the pending read.
        if Self::has_text(delta) {
            self.last_word_at = Some(now);
            self.endpoint = None;
        }
        self.expires_at = Some(now + POST_EOS_RESPONSE_TIMEOUT);
        true
    }

    fn retire(&mut self) {
        let previous = std::mem::take(self);
        if previous.streaming() {
            self.previous_fragment = previous.text;
            self.expires_at = previous.expires_at;
        }
    }

    fn matches_stream(&self, matches: impl Fn(&str) -> bool) -> bool {
        if self.streaming() && matches(&normalize_utterance_key(&self.text)) {
            return true;
        }
        if self.previous_fragment.is_empty() {
            return false;
        }
        let joined = format!("{}{}", self.previous_fragment, self.text);
        matches(&normalize_utterance_key(&joined))
    }

    // Hold only ambiguous prefixes. "No" can still finish as a correction,
    // and even a full match may grow into a longer, distinct follow-up.
    fn could_echo(&self, request: &str, asr: &str) -> bool {
        self.matches_stream(|norm| !norm.is_empty() && (request.starts_with(norm) || asr.starts_with(norm)))
    }

    // Late deltas can echo an already delegated request. Match only the whole
    // request or its raw ASR so shorter corrections and longer follow-ups survive.
    fn is_echo(&self, request: &str, asr: &str) -> bool {
        !request.is_empty() && self.matches_stream(|norm| matches_delegated_norm(norm, request, asr))
    }

    fn discard_echo(&mut self, request: &str, asr: &str) {
        if self.is_echo(request, asr) {
            *self = Self::default();
        }
    }

    fn finish(&mut self, transcript: Option<&str>) -> Option<&str> {
        self.endpoint = None;
        self.answered_stream = false;
        self.previous_fragment.clear();
        self.explicit_final = transcript.is_some_and(Self::has_text);
        if let Some(text) = transcript.map(str::trim).filter(|s| Self::has_text(s)) {
            self.text = text.to_owned();
        } else if self.finalized {
            // A missing final can only fall back to deltas from this utterance.
            self.text.clear();
        }
        self.finalized = Self::has_text(&self.text);
        self.expires_at = self.finalized.then(|| Instant::now() + POST_EOS_RESPONSE_TIMEOUT);
        self.finalized.then_some(self.text.trim())
    }

    fn take_final(&mut self) -> String {
        let pending = std::mem::take(self);
        if pending.finalized {
            pending.text
        } else {
            String::new()
        }
    }
}

/// Carry the tool result through muted-turn deferral and late delegation ID adoption.
/// An ordinary reply can have exactly the same words as a Sound Pack introduction.
enum Commentary {
    Reply(String),
    SoundLeadIn(String),
}

#[derive(Default)]
struct AssistantStream {
    caption_at: Option<Instant>,
    audio_at: Option<Instant>,
    awaiting_audio_since: Option<Instant>,
    lead_in: Option<lead_in::LeadIn>,
    silence_gate: WebRtcDownlinkSilenceGate,
}

impl AssistantStream {
    fn start_commentary(&mut self, speech: &Commentary, now: Instant) {
        // A muted predecessor's Opus hang frames cannot count as first audio.
        *self = Self {
            awaiting_audio_since: Some(now),
            lead_in: match speech {
                Commentary::SoundLeadIn(phrase) => Some(lead_in::LeadIn::new(phrase)),
                Commentary::Reply(_) => None,
            },
            ..Self::default()
        };
    }

    fn clear_commentary(&mut self) {
        self.awaiting_audio_since = None;
        self.lead_in = None;
    }

    fn caption(&mut self, delta: &str, now: Instant) {
        self.caption_at = Some(now);
        if let Some(lead_in) = &mut self.lead_in {
            lead_in.caption(delta, now);
        }
    }

    fn quiet_deadline(&self) -> Option<Instant> {
        if let Some(lead_in) = &self.lead_in {
            return lead_in.over_at();
        }
        let last = self.audio_at.max(self.caption_at)?;
        let tail = if self.audio_at.is_some() {
            ASSISTANT_STREAM_QUIET_CLOSE
        } else if self.awaiting_audio_since.is_some() {
            ASSISTANT_COMMENTARY_CAPTION_QUIET_CLOSE
        } else {
            ASSISTANT_CAPTION_ONLY_QUIET_CLOSE
        };
        Some(last + tail)
    }
}

/// A silent tool can acknowledge late, in the middle of a new utterance.
/// Keep just one possible reply until the user final agrees or a completed
/// response survives the recognition window without a continuation.
#[derive(Default)]
struct SilentFollowup {
    events: Vec<VoiceEvent>,
    bytes: usize,
    first_event_at: Option<Instant>,
    last_event_at: Option<Instant>,
    has_audio: bool,
    closed_at: Option<Instant>,
}

impl SilentFollowup {
    fn in_flight(&self) -> bool {
        self.closed_at.is_none() && !self.events.is_empty()
    }

    fn hold(&mut self, event: VoiceEvent) {
        let (len, is_audio) = match &event {
            VoiceEvent::OutputTranscript(text) if self.closed_at.is_none() => (text.len(), false),
            // Waiting for ASR must not extend the peer's RTP drain window.
            VoiceEvent::AudioPcm24k(pcm)
                if self.closed_at.is_none_or(|at| at.elapsed() < ASSISTANT_TURN_DONE_DEFER) =>
            {
                (pcm.len(), true)
            }
            _ => return,
        };
        // Same burst bounds as the bridge's pending recognition buffer.
        if self.events.len() < 128 && self.bytes.saturating_add(len) <= 192 * 1024 {
            let now = Instant::now();
            self.first_event_at.get_or_insert(now);
            self.last_event_at = Some(now);
            if is_audio {
                self.has_audio = true;
            }
            self.bytes += len;
            self.events.push(event);
        }
    }

    fn close(&mut self, transcript: Option<String>) {
        if !self.events.iter().any(|e| matches!(e, VoiceEvent::OutputTranscript(_)))
            && let Some(text) = transcript.filter(|s| !s.trim().is_empty())
        {
            self.hold(VoiceEvent::OutputTranscript(text));
        }
        if !self.events.is_empty() {
            self.closed_at.get_or_insert_with(Instant::now);
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.closed_at.map(|at| {
            at + Duration::from_millis(crate::voice::room::MAX_RECOGNITION_WAIT_MS)
        })
    }

    fn ga_quiet_window(&self) -> Duration {
        if self.has_audio {
            ASSISTANT_STREAM_QUIET_CLOSE
        } else {
            ASSISTANT_CAPTION_ONLY_QUIET_CLOSE
        }
    }

    fn is_ga_quiet_closed(&self, now: Instant) -> bool {
        self.closed_at.is_none()
            && self
                .last_event_at
                .is_some_and(|at| now >= at + self.ga_quiet_window())
    }

    /// Unified release deadline covering both explicit `turn.done` closes and
    /// stream-native GA `/live/sessions` replies (which omit `turn.done`).
    fn release_deadline(&self) -> Option<Instant> {
        if let Some(due) = self.deadline() {
            return Some(due);
        }
        if self.events.is_empty() {
            return None;
        }
        let quiet = self.last_event_at.map(|at| at + self.ga_quiet_window());
        let cap = self
            .first_event_at
            .map(|at| at + Duration::from_millis(crate::voice::room::MAX_RECOGNITION_WAIT_MS));
        match (quiet, cap) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

struct ActiveDelegation {
    delegation_id: String,
    local: local_reply::LocalHandoff,
    initial_timer_focus: local_reply::timer::Focus,
    raw_request: String,
    request_norm: String,
    asr_norm: String,
    is_recovery: bool,
    ga_delegated: bool,
    // A local read is revocable until the answer arrives, even if the
    // provider joins the same lookup in the meantime.
    endpoint: Option<Arc<VoiceFrameAuthorizer<'static>>>,
    round: usize,
    pending_calls: HashMap<String, (String, Option<Value>)>,
    brain_input: Vec<Value>,
}

impl ActiveDelegation {
    // A handoff may paraphrase the question. Only skip remote speech when
    // the independent transcript, the single call and its receipt agree.
    fn reading(
        &self,
        answered: &[(String, String, Value)],
    ) -> Option<crate::voice::lookup::Reading> {
        let [(id, name, data)] = answered else {
            return None;
        };
        let question = self.local.question?;
        let call = self.brain_input.last()?;
        if self.round != 1
            || Question::parse(&self.asr_norm)? != question
            || Question::parse(&self.request_norm)? != question
            || call["call_id"] != *id
            || call["name"] != *name
            || !question.matches(
                name,
                &serde_json::from_str(call["arguments"].as_str()?).ok()?,
            )
        {
            return None;
        }
        question.read(data)
    }
}

/// Synchronized downlink gate protecting WebRTC full-duplex audio against stale post-barge-in
/// Opus RTP frames, output captions, and assistant turn completions.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DownlinkGateState {
    Open = 0,
    /// Barge-in or a correction superseded an assistant response still streaming RTP.
    /// Decode Opus to keep decoder state healthy, but discard all downlink PCM/captions/completions
    /// until the interrupted assistant `turn.done` closes (or fresh user input arrives after RTP goes idle).
    DiscardingInterruptedResponse = 1,
    /// Interrupted assistant turn closed (or none was open): keep discarding any stray downlink
    /// audio/captions until fresh user speech or an explicit outbound `speakable` turn reopens it.
    AwaitingFreshResponse = 2,
}

impl DownlinkGateState {
    fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::DiscardingInterruptedResponse,
            2 => Self::AwaitingFreshResponse,
            _ => Self::Open,
        }
    }
}

fn summarize_fast_path_tools(answered: &[(String, String, Value)]) -> String {
    let mut parts = Vec::new();
    for (_, name, val) in answered {
        if matches!(
            name.as_str(),
            "sounds" | "sounds.play" | "sounds.replay" | "sounds.different"
        ) {
            let verb = if val.get("status").and_then(Value::as_str) == Some("replaying") {
                "Replayed"
            } else {
                "Played"
            };
            let subject = val
                .get("presentation")
                .and_then(|p| {
                    p.get("subject")
                        .or_else(|| p.get("pack_id"))
                        .or_else(|| p.get("title"))
                })
                .or_else(|| val.get("subject"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(subj) = subject {
                parts.push(format!("[{verb} sound: {subj}]"));
            } else {
                parts.push(format!("[{verb} sound]"));
            }
        }
    }
    if parts.is_empty() {
        "[Completed silent tool action]".to_string()
    } else {
        parts.join(" ")
    }
}

enum BrainAsyncMsg {
    StepResult {
        delegation_id: String,
        generation: u64,
        interrupt_epoch: u64,
        result: Result<BrainStepOutput, CodexLiveError>,
    },
}

fn select_local_host_ip(loopback_only: bool) -> IpAddr {
    if loopback_only {
        return IpAddr::V4(Ipv4Addr::LOCALHOST);
    }
    if let Ok(sock) = StdUdpSocket::bind("0.0.0.0:0")
        && sock.connect("1.1.1.1:80").is_ok()
        && let Ok(local) = sock.local_addr()
        && !local.ip().is_unspecified()
    {
        return local.ip();
    }
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

/// Pure-Rust WebRTC + Opus + Codex `/responses` live voice session implementing [`VoiceSession`].
pub struct OpenAiCodexLiveSession {
    reasoning: Arc<reasoning::Meter>,
    uplink_rtp_write_errors: Arc<AtomicU64>,
    empty_delegation_requests: Arc<AtomicU64>,
    cmd_tx: mpsc::Sender<PumpCommand>,
    event_rx: Mutex<mpsc::Receiver<(u64, VoiceEvent)>>,
    pending_session_ready: AtomicBool,
    closed: Arc<AtomicBool>,
    interrupt_epoch: Arc<AtomicU64>,
    downlink_gate: Arc<AtomicU8>,
    wake_notify: Arc<Notify>,
    pending_batch_ids: Arc<std::sync::Mutex<Vec<String>>>,
    attested_model: Arc<std::sync::Mutex<Option<String>>>,
    has_vendor_delegation_id: Arc<AtomicBool>,
    usage_seconds_reported: Arc<AtomicU64>,
    usage_seconds_drained: AtomicU64,
    prefetcher: Arc<std::sync::RwLock<Option<Arc<crate::voice::prefetch::PausePartialPrefetcher>>>>,
    call_id: String,
    pump_handle: Mutex<Option<JoinHandle<()>>>,
}

impl OpenAiCodexLiveSession {
    /// Attach a strictly read-only pause-partial candidate prefetcher (`pack_index` + `music` cache).
    pub fn attach_prefetcher(
        &self,
        prefetcher: Arc<crate::voice::prefetch::PausePartialPrefetcher>,
    ) {
        if let Ok(mut slot) = self.prefetcher.write() {
            *slot = Some(prefetcher);
        }
    }

    /// Returns the vendor session ID returned by `POST /live/sessions`.
    pub fn call_id(&self) -> &str {
        &self.call_id
    }

    /// Returns the server-attested model reported in `session.started.session.model`, if any.
    pub fn attested_model(&self) -> Option<String> {
        self.attested_model.lock().unwrap().clone()
    }

    /// Number of uplink Opus RTP write errors observed during this session.
    pub fn uplink_rtp_write_error_count(&self) -> u64 {
        self.uplink_rtp_write_errors.load(Ordering::Acquire)
    }

    /// Number of `delegation.created` frames received with empty request text during this session.
    pub fn empty_delegation_request_count(&self) -> u64 {
        self.empty_delegation_requests.load(Ordering::Acquire)
    }

    /// Connect using stored Codex OAuth credentials from `<state_dir>/ai-auth.json`
    /// (refreshing proactively if expiring, and retrying once on early HTTP 401 with coalesced
    /// forced token rotation).
    pub async fn connect_from_state_dir(
        state_dir: &Path,
        cfg: VoiceSessionConfig,
        opts: CodexVoiceConnectOptions,
    ) -> Result<Self, CodexLiveError> {
        let initial = resolve_codex_access_token_with_flock(
            state_dir,
            opts.issuer_override.as_deref(),
            opts.broker_from_owner.clone(),
            opts.on_rotated_broadcast.clone(),
        )
        .await?;
        match Self::connect_with_access_token(&initial.access_token, cfg.clone(), opts.clone())
            .await
        {
            Ok(sess) => Ok(sess),
            Err(CodexLiveError::AuthRefused { status: 401, .. }) => {
                let refreshed = resolve_codex_access_token_after_unauthorized(
                    state_dir,
                    opts.issuer_override.as_deref(),
                    &initial.access_token,
                    opts.broker_from_owner.clone(),
                    opts.on_rotated_broadcast.clone(),
                )
                .await?;
                if refreshed.access_token == initial.access_token {
                    return Err(CodexLiveError::AuthRefused {
                        status: 401,
                        detail: "ChatGPT OAuth access token refused even after refresh".into(),
                    });
                }
                Self::connect_with_access_token(&refreshed.access_token, cfg, opts).await
            }
            Err(err) => Err(err),
        }
    }

    /// Connect using an explicit ChatGPT OAuth access token.
    pub async fn connect_with_access_token(
        access_token: &str,
        cfg: VoiceSessionConfig,
        opts: CodexVoiceConnectOptions,
    ) -> Result<Self, CodexLiveError> {
        let base_url = opts.base_url.clone();
        let token = access_token.trim().to_string();
        let signal_token = token.clone();
        let session_json = build_chatgpt_live_session_json(&cfg);
        Self::connect_with_signaler(
            &token,
            cfg,
            opts,
            move |offer_sdp: String| {
                let base_url = base_url.clone();
                let token = signal_token.clone();
                let session_json = session_json.clone();
                async move {
                    exchange_chatgpt_live_session(&base_url, &token, &offer_sdp, &session_json)
                        .await
                }
            },
        )
        .await
    }

    /// Core WebRTC setup using an injectable SDP signaler (used by both production HTTP
    /// signaling and deterministic offline loopback WebRTC tests).
    pub async fn connect_with_signaler<F, Fut>(
        access_token: &str,
        cfg: VoiceSessionConfig,
        opts: CodexVoiceConnectOptions,
        signaler: F,
    ) -> Result<Self, CodexLiveError>
    where
        F: FnOnce(String) -> Fut,
        Fut: std::future::Future<Output = Result<(String, String), CodexLiveError>>,
    {
        ensure_str0m_crypto();

        let host_ip = select_local_host_ip(opts.loopback_only);
        let udp = UdpSocket::bind(SocketAddr::new(host_ip, 0))
            .await
            .map_err(|e| CodexLiveError::Transport(format!("bind UDP: {e}")))?;
        let local_addr = udp
            .local_addr()
            .map_err(|e| CodexLiveError::Transport(format!("local_addr: {e}")))?;

        let mut rtc = RtcConfig::new().build(Instant::now());
        let candidate = Candidate::host(local_addr, "udp")
            .map_err(|e| CodexLiveError::Transport(format!("host candidate: {e}")))?;
        rtc.add_local_candidate(candidate);

        let mut changes = rtc.sdp_api();
        let audio_mid = changes.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
        let _dc_id = changes.add_channel("oai-events".to_string());
        let (offer, pending) = changes
            .apply()
            .ok_or_else(|| CodexLiveError::Protocol("failed to create local SDP offer".into()))?;
        let offer_sdp = offer.to_sdp_string();

        let (call_id, answer_sdp) = signaler(offer_sdp).await?;
        let answer = SdpAnswer::from_sdp_string(&answer_sdp)
            .map_err(|e| CodexLiveError::Protocol(format!("invalid remote SDP answer: {e}")))?;
        rtc.sdp_api()
            .accept_answer(pending, answer)
            .map_err(|e| CodexLiveError::Protocol(format!("accept SDP answer: {e}")))?;

        let brain_client = Arc::new(CodexResponsesClient::new(
            opts.base_url.clone(),
            opts.brain_model.clone(),
            access_token.trim().to_string(),
            crate::prompt::with_voice_grammar(
                build_codex_brain_instructions(&cfg.system_instruction),
                resolve_chatgpt_live_voice(&cfg.voice),
            ),
            &cfg.tools,
        ));

        let (cmd_tx, cmd_rx) = mpsc::channel::<PumpCommand>(256);
        let (event_tx, mut event_rx) = mpsc::channel::<(u64, VoiceEvent)>(512);
        let closed = Arc::new(AtomicBool::new(false));
        let interrupt_epoch = Arc::new(AtomicU64::new(0));
        let downlink_gate = Arc::new(AtomicU8::new(DownlinkGateState::Open as u8));
        let wake_notify = Arc::new(Notify::new());
        let pending_batch_ids = Arc::new(std::sync::Mutex::new(Vec::new()));
        let attested_model = Arc::new(std::sync::Mutex::new(None));
        let has_vendor_delegation_id = Arc::new(AtomicBool::new(false));
        let usage_seconds_reported = Arc::new(AtomicU64::new(0));
        let prefetcher: Arc<
            std::sync::RwLock<Option<Arc<crate::voice::prefetch::PausePartialPrefetcher>>>,
        > = Arc::new(std::sync::RwLock::new(None));

        let reasoning = Arc::clone(&brain_client.reasoning);
        let uplink_rtp_write_errors = Arc::new(AtomicU64::new(0));
        let empty_delegation_requests = Arc::new(AtomicU64::new(0));
        let pump_closed = Arc::clone(&closed);
        let pump_interrupt_epoch = Arc::clone(&interrupt_epoch);
        let pump_downlink_gate = Arc::clone(&downlink_gate);
        let pump_wake_notify = Arc::clone(&wake_notify);
        let pump_pending_ids = Arc::clone(&pending_batch_ids);
        let pump_attested_model = Arc::clone(&attested_model);
        let pump_has_vendor_del_id = Arc::clone(&has_vendor_delegation_id);
        let pump_usage_seconds = Arc::clone(&usage_seconds_reported);
        let pump_uplink_errors = Arc::clone(&uplink_rtp_write_errors);
        let pump_empty_delegations = Arc::clone(&empty_delegation_requests);
        let pump_prefetcher = Arc::clone(&prefetcher);
        let pump_handle = tokio::spawn(run_webrtc_pump(
            rtc,
            udp,
            local_addr,
            audio_mid,
            brain_client,
            cmd_rx,
            event_tx,
            pump_closed,
            pump_interrupt_epoch,
            pump_downlink_gate,
            pump_wake_notify,
            pump_pending_ids,
            pump_attested_model,
            pump_has_vendor_del_id,
            pump_usage_seconds,
            pump_uplink_errors,
            pump_empty_delegations,
            pump_prefetcher,
        ));

        // Gate connect() on SessionReady (mirrors TungsteniteGeminiLiveSession::setupComplete).
        let ready = tokio::time::timeout(opts.ready_timeout, async {
            while let Some((_epoch, ev)) = event_rx.recv().await {
                match ev {
                    VoiceEvent::SessionReady => return Ok(()),
                    VoiceEvent::Error(msg) => return Err(CodexLiveError::Protocol(msg)),
                    _ => {}
                }
            }
            Err(CodexLiveError::Transport(
                "WebRTC session closed before session.started".into(),
            ))
        })
        .await;

        match ready {
            Ok(Ok(())) => Ok(Self {
                reasoning,
                uplink_rtp_write_errors,
                empty_delegation_requests,
                cmd_tx,
                event_rx: Mutex::new(event_rx),
                // INVARIANT: Re-emit `VoiceEvent::SessionReady` on first `next_event()` so the
                // voice bridge unblocks microphone PCM uplink immediately without waiting for speech.
                pending_session_ready: AtomicBool::new(true),
                closed,
                interrupt_epoch,
                downlink_gate,
                wake_notify,
                pending_batch_ids,
                attested_model,
                has_vendor_delegation_id,
                usage_seconds_reported,
                usage_seconds_drained: AtomicU64::new(0),
                prefetcher,
                call_id,
                pump_handle: Mutex::new(Some(pump_handle)),
            }),
            Ok(Err(e)) => {
                closed.store(true, Ordering::Release);
                pump_handle.abort();
                Err(e)
            }
            Err(_) => {
                closed.store(true, Ordering::Release);
                pump_handle.abort();
                Err(CodexLiveError::Transport(format!(
                    "timed out after {}s waiting for ChatGPT Live WebRTC session.started",
                    opts.ready_timeout.as_secs()
                )))
            }
        }
    }
}

enum ControlSendOutcome {
    Sent,
    DroppedStale,
    Closed,
}

async fn send_control_event(
    event_tx: &mpsc::Sender<(u64, VoiceEvent)>,
    epoch: u64,
    ev: VoiceEvent,
    interrupt_epoch: &AtomicU64,
    closed: &AtomicBool,
    wake_notify: &Notify,
) -> ControlSendOutcome {
    if closed.load(Ordering::Acquire) {
        return ControlSendOutcome::Closed;
    }
    if interrupt_epoch.load(Ordering::Acquire) != epoch {
        return ControlSendOutcome::DroppedStale;
    }
    let mut pending = (epoch, ev);
    loop {
        match event_tx.try_send(pending) {
            Ok(()) => return ControlSendOutcome::Sent,
            Err(mpsc::error::TrySendError::Closed(_)) => return ControlSendOutcome::Closed,
            Err(mpsc::error::TrySendError::Full(item)) => {
                pending = item;
                let notified = wake_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if closed.load(Ordering::Acquire) {
                    return ControlSendOutcome::Closed;
                }
                if interrupt_epoch.load(Ordering::Acquire) != pending.0 {
                    return ControlSendOutcome::DroppedStale;
                }
                tokio::select! {
                    biased;
                    _ = &mut notified => continue,
                    permit = event_tx.reserve() => match permit {
                        Ok(p) => {
                            p.send(pending);
                            return ControlSendOutcome::Sent;
                        }
                        Err(_) => return ControlSendOutcome::Closed,
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_webrtc_pump(
    mut rtc: Rtc,
    udp: UdpSocket,
    local_addr: SocketAddr,
    audio_mid: Mid,
    brain_client: Arc<CodexResponsesClient>,
    mut cmd_rx: mpsc::Receiver<PumpCommand>,
    event_tx: mpsc::Sender<(u64, VoiceEvent)>,
    closed: Arc<AtomicBool>,
    interrupt_epoch: Arc<AtomicU64>,
    downlink_gate: Arc<AtomicU8>,
    wake_notify: Arc<Notify>,
    pending_batch_ids: Arc<std::sync::Mutex<Vec<String>>>,
    attested_model: Arc<std::sync::Mutex<Option<String>>>,
    has_vendor_delegation_id: Arc<AtomicBool>,
    usage_seconds_reported: Arc<AtomicU64>,
    uplink_rtp_write_errors: Arc<AtomicU64>,
    empty_delegation_requests: Arc<AtomicU64>,
    prefetcher: Arc<std::sync::RwLock<Option<Arc<crate::voice::prefetch::PausePartialPrefetcher>>>>,
) {
    let mut encoder = match OpusEncoder::new(16_000, 1, OpusApplication::Voip) {
        Ok(e) => e,
        Err(e) => {
            let _ = event_tx
                .send((
                    interrupt_epoch.load(Ordering::Acquire),
                    VoiceEvent::Error(format!("opus encoder init: {e:?}")),
                ))
                .await;
            closed.store(true, Ordering::Release);
            return;
        }
    };
    let mut decoder = match OpusDecoder::new(24_000, 1) {
        Ok(d) => d,
        Err(e) => {
            let _ = event_tx
                .send((
                    interrupt_epoch.load(Ordering::Acquire),
                    VoiceEvent::Error(format!("opus decoder init: {e:?}")),
                ))
                .await;
            closed.store(true, Ordering::Release);
            return;
        }
    };

    let mut uplink_pcm_buf: Vec<u8> = Vec::with_capacity(OPUS_UPLINK_FRAME_BYTES_16K * 4);
    let mut enc_packet = vec![0u8; MAX_PACKET_BYTES];
    let mut dec_samples = vec![0i16; OPUS_DECODE_MAX_SAMPLES_24K];
    let mut udp_buf = vec![0u8; 4096];
    let mut uplink_clock = playout::UplinkClock::default();

    let mut events_channel_id: Option<ChannelId> = None;
    let mut session_started_emitted = false;
    let mut last_seen_interrupt_epoch: u64 = interrupt_epoch.load(Ordering::Acquire);
    let mut saw_fresh_user_since_interrupt = true;
    let mut fresh_user_after_interrupt_at: Option<Instant> = None;
    let mut direct_reply_deadline: Option<Instant> = None;
    let mut direct_output_started_at: Option<Instant> = None;
    let mut direct_input_finalize_at: Option<Instant> = None;
    let mut last_downlink_audio_at: Option<Instant> = None;
    let mut assistant_stream = AssistantStream::default();
    let mut last_vendor_delegation_id: Option<String> = None;
    let mut pending_silent_context: VecDeque<String> = VecDeque::new();
    let mut emitted_input_speech_ended_for_turn = false;
    let mut emitted_input_complete_for_turn = false;
    let mut pending_user = PendingUserTranscript::default();
    // Keep filler muted across the final only when we can actually ask the
    // device for the reading. A partial transcript alone never starts a call.
    let local_lookup = |words: &str| {
        Question::parse(&normalize_utterance_key(words)).is_some_and(|q| {
            brain_client
                .tools_json
                .iter()
                .any(|t| t["name"] == q.name())
        })
    };
    // Silent completions bypass the assistant hold that normally retires ASR.
    let complete_delegated_turn = |epoch, pending: &mut PendingUserTranscript| {
        pending.retire();
        send_control_event(
            &event_tx,
            epoch,
            VoiceEvent::TurnComplete,
            &interrupt_epoch,
            &closed,
            &wake_notify,
        )
    };
    let mut recent_assistant_transcript = String::new();
    let mut last_assistant_transcript = String::new();
    let mut assistant_turn_open = false;
    let mut assistant_turn_closed_since_user = false;
    let mut suppress_undelegated_downlink = false;
    let mut suppressed_direct_audio_in_turn = false;
    let reply_plan = classify_tool_response_batch;
    let mut pending_speak_after_muted_turn: Option<(Option<String>, Commentary, Instant)> = None;
    let discard_superseded_reply = |open: &mut bool, deadline: &mut Option<Instant>| {
        *open = false;
        downlink_gate.store(DownlinkGateState::DiscardingInterruptedResponse as u8, Ordering::Release);
        *deadline = Some(Instant::now() + MUTED_TURN_SPEAK_MAX_WAIT);
    };
    // Send every explicit reply through the same bounded wait. The old assistant
    // turn may close early, never close, or keep delivering RTP after interrupt.
    // On GA `/live/sessions`, `session.commentary.append` requires a server-issued
    // `delegation_id`; if none has arrived yet in the session, hold briefly (350 ms)
    // so a trailing `session.delegation.created` can claim the queued speech.
    let schedule_speech = |id: Option<String>,
                           text: Commentary,
                           muted_turn_open: bool,
                           has_fallback_del_id: bool| {
        let interrupted = DownlinkGateState::from_u8(downlink_gate.load(Ordering::Acquire))
            == DownlinkGateState::DiscardingInterruptedResponse;
        let now = Instant::now();
        let has_id = id.as_deref().is_some_and(|s| !s.trim().is_empty()) || has_fallback_del_id;
        let due = if interrupted || muted_turn_open || !has_id {
            now + MUTED_TURN_SPEAK_MAX_WAIT
        } else {
            now
        };
        Some((id, text, due))
    };
    let mut delegated_last_user_turn = false;
    let mut last_delegated_user_norm = String::new();
    let mut last_delegated_asr_norm = String::new();
    let mut last_delegated_at: Option<Instant> = None;
    let mut last_delegated_was_recovery = false;
    // A recovered action can settle before its native channel arrives.
    // This is only the exact, already spoken result, never request evidence.
    let mut pending_receipt: Option<String> = None;
    const MAX_RECENT_DEVICE_DELEGATION_IDS: usize = 16;
    let mut recent_device_delegation_ids: VecDeque<String> = VecDeque::new();
    let remember_device_delegation_id = |ring: &mut VecDeque<String>, id: String| {
        if ring.iter().any(|old| old == &id) {
            return;
        }
        if ring.len() >= MAX_RECENT_DEVICE_DELEGATION_IDS {
            ring.pop_front();
        }
        ring.push_back(id);
    };
    let mut settled_input = local_reply::SettledInput::default();
    let mut delegated_turn_saw_user_done = false;
    let mut last_sounds_tool_at: Option<Instant> = None;
    let mut sound_focus = local_reply::SoundFocus::default();
    let mut playout: Option<playout::Playout> = None;
    let mut input_time = playout::InputTimeline::default();
    let mut pending_user_recovery_at: Option<Instant> = None;
    let mut barge_in_muted_recovery_armed = false;
    let mut discarded_output_for_fresh_user = false;
    let mut revoked_local_endpoint_in_turn = false;
    let mut pending_turn_complete_at: Option<Instant> = None;
    let mut turn_complete_emitted_since_last_user = false;
    let mut after_silent_action: Option<SilentFollowup> = None;
    let mut brain_history: VecDeque<Value> = VecDeque::new();
    let mut word_game = crate::voice::spoken::WordGame::default();
    let mut timer_focus = local_reply::timer::Focus::default();
    let mut active_delegation: Option<ActiveDelegation> = None;
    let mut delegation_generation: u64 = 0;
    let mut active_brain_task: Option<JoinHandle<()>> = None;
    let (brain_tx, mut brain_rx) = mpsc::channel::<BrainAsyncMsg>(16);

    let send_dc_json = |rtc: &mut Rtc, cid: Option<ChannelId>, payload: Value| -> bool {
        let frame_type = payload
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let Some(id) = cid else {
            log::warn!(
                event = "codex_dc_write_failed",
                reason = "no_channel_id",
                frame_type = frame_type;
                "ChatGPT Live DataChannel write skipped: channel not open"
            );
            return false;
        };
        let Some(mut ch) = rtc.channel(id) else {
            log::warn!(
                event = "codex_dc_write_failed",
                reason = "channel_gone",
                frame_type = frame_type;
                "ChatGPT Live DataChannel write skipped: channel missing"
            );
            return false;
        };
        let Ok(text) = serde_json::to_string(&payload) else {
            log::warn!(
                event = "codex_dc_write_failed",
                reason = "serialize_error",
                frame_type = frame_type;
                "ChatGPT Live DataChannel write failed to serialize payload"
            );
            return false;
        };
        match ch.write(false, text.as_bytes()) {
            Ok(true) => true,
            Ok(false) => {
                log::warn!(
                    event = "codex_dc_write_backpressure",
                    frame_type = frame_type,
                    bytes = text.len() as u64;
                    "ChatGPT Live DataChannel write rejected due to SCTP backpressure"
                );
                false
            }
            Err(err) => {
                log::warn!(
                    event = "codex_dc_write_failed",
                    reason = "write_error",
                    frame_type = frame_type,
                    error = err.to_string().as_str();
                    "ChatGPT Live DataChannel write failed"
                );
                false
            }
        }
    };

    let send_status_note = |rtc: &mut Rtc, cid, del_id: &str, note: &str| {
        let id = del_id.trim();
        if id.is_empty() {
            return false;
        }
        chunk_commentary(note, APPEND_BYTE_LIMIT - 10)
            .iter()
            .all(|chunk| {
                send_dc_json(
                    rtc,
                    cid,
                    build_live_commentary_frame(id, "[STATUS]", chunk),
                )
            })
    };

    let append_speech = |rtc: &mut Rtc,
                         cid,
                         id: Option<&str>,
                         fallback_id: Option<&str>,
                         speech: &Commentary,
                         stream: &mut AssistantStream| {
        let spoken = match speech {
            Commentary::Reply(text) | Commentary::SoundLeadIn(text) => text.as_str(),
        };
        let effective_id = id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| fallback_id.map(str::trim).filter(|s| !s.is_empty()));
        let Some(del_id) = effective_id else {
            log::warn!(
                event = "codex_commentary_skipped_no_delegation_id",
                spoken_chars = spoken.chars().count() as u64;
                "ChatGPT Live commentary skipped: no server delegation_id available yet"
            );
            return None;
        };
        let sent = chunk_commentary(spoken, APPEND_BYTE_LIMIT - 12)
            .iter()
            .all(|chunk| {
                send_dc_json(
                    rtc,
                    cid,
                    build_live_commentary_frame(del_id, "[COMPLETE]", chunk),
                )
            });
        sent.then(|| {
            let now = Instant::now();
            stream.start_commentary(speech, now);
            playout::Playout::new(now, spoken)
        })
    };

    'pump: loop {
        if let Some(pre) = prefetcher.read().ok().and_then(|g| g.clone()) {
            pre.poll_stable(Instant::now());
        }
        // 1. Drain all str0m outputs until next Timeout.
        let next_timeout = loop {
            // Synchronize any atomic local barge-in interrupt BEFORE processing queued str0m
            // events so stale RTP frames or captions can never slip through under the new epoch.
            let latest_epoch = interrupt_epoch.load(Ordering::Acquire);
            if latest_epoch != last_seen_interrupt_epoch {
                last_seen_interrupt_epoch = latest_epoch;
                if let Some(pre) = prefetcher.read().ok().and_then(|g| g.clone()) {
                    pre.reset();
                }
                timer_focus = Default::default();
                sound_focus = Default::default();
                settled_input = Default::default();
                pending_receipt = None;
                // An early close can precede the entire speakable. A normal
                // close still outranks trailing RTP while the speaker drains.
                let early_close = playout.take().is_some_and(|reply| reply.early_close());
                let was_assistant_active = early_close
                    || assistant_turn_open
                    || assistant_stream.awaiting_audio_since.is_some()
                    || after_silent_action.as_ref().is_some_and(SilentFollowup::in_flight)
                    || (!assistant_turn_closed_since_user
                        && (!saw_fresh_user_since_interrupt
                            || last_downlink_audio_at
                                .is_some_and(|at| at.elapsed() < Duration::from_millis(600))));
                let next_gate = if was_assistant_active {
                    DownlinkGateState::DiscardingInterruptedResponse
                } else {
                    DownlinkGateState::AwaitingFreshResponse
                };
                downlink_gate.store(next_gate as u8, Ordering::Release);
                // A repeated interrupt must preserve the discard even before
                // the first packet. Only a close or fresh input can retire it.
                assistant_turn_closed_since_user = !was_assistant_active;
                saw_fresh_user_since_interrupt = false;
                fresh_user_after_interrupt_at = None;
                log::debug!(event = "codex_downlink_interrupted", early_close, discarding = was_assistant_active;
                    "Reset assistant playout on local interruption");
                direct_reply_deadline = None;
                direct_output_started_at = None;
                direct_input_finalize_at = None;
                assistant_stream = AssistantStream::default();
                pending_silent_context.clear();
                input_time.clear_observed();
                emitted_input_speech_ended_for_turn = false;
                emitted_input_complete_for_turn = false;
                delegation_generation = delegation_generation.wrapping_add(1);
                if let Some(task) = active_brain_task.take() {
                    task.abort();
                }
                active_delegation = None;
                pending_user_recovery_at = None;
                barge_in_muted_recovery_armed = false;
                discarded_output_for_fresh_user = false;
                revoked_local_endpoint_in_turn = false;
                pending_turn_complete_at = None;
                assistant_turn_open = false;
                suppress_undelegated_downlink = false;
                suppressed_direct_audio_in_turn = false;
                pending_speak_after_muted_turn = None;
                last_delegated_user_norm.clear();
                last_delegated_asr_norm.clear();
                last_delegated_at = None;
                last_delegated_was_recovery = false;
                delegated_turn_saw_user_done = false;
                delegated_last_user_turn = false;
                after_silent_action = None;
                turn_complete_emitted_since_last_user = false;
                pending_user = PendingUserTranscript::default();
                recent_assistant_transcript.clear();
                last_assistant_transcript.clear();
                pending_batch_ids.lock().unwrap().clear();
                uplink_pcm_buf.clear();
            }
            // No assistant turn means no deferred completion to retire this ASR.
            // Check before accepting late wire events, including an ID-only handoff.
            if !assistant_turn_open
                && pending_turn_complete_at.is_none()
                && pending_user.expires_at.is_some_and(|at| Instant::now() >= at)
                && after_silent_action.as_ref().is_none_or(|held| held.closed_at.is_none())
            {
                pending_user = PendingUserTranscript::default();
                if let Some(held) = &mut after_silent_action {
                    *held = SilentFollowup::default();
                }
                emitted_input_speech_ended_for_turn = false;
                log::debug!(event = "codex_unanswered_input_expired";
                    "Retired unclaimed speech after the response deadline");
            }
            let can_hold_followup = after_silent_action.is_some()
                && !turn_complete_emitted_since_last_user
                && !assistant_turn_open
                && !suppress_undelegated_downlink
                && !pending_user.text.is_empty();
            match rtc.poll_output() {
                Ok(Output::Timeout(at)) => break at,
                Ok(Output::Transmit(tx)) => {
                    let _ = udp.send_to(&tx.contents, tx.destination).await;
                }
                Ok(Output::Event(ev)) => match ev {
                    RtcEvent::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                        break 'pump;
                    }
                    RtcEvent::ChannelOpen(cid, label) => {
                        if label == "oai-events" || events_channel_id.is_none() {
                            events_channel_id = Some(cid);
                        }
                    }
                    RtcEvent::ChannelClose(cid) => {
                        if events_channel_id == Some(cid) {
                            break 'pump;
                        }
                    }
                    RtcEvent::ChannelData(cd) => {
                        if let Ok(text) = std::str::from_utf8(&cd.data)
                            && let Ok(parsed) = serde_json::from_str::<Value>(text)
                        {
                            let ev_type =
                                parsed.get("type").and_then(Value::as_str).unwrap_or("");
                            log::debug!(
                                event = "codex_dc_event",
                                wire_type = ev_type;
                                "received oai-events frame"
                            );
                            // Even a finalized handoff may stream its ASR again while
                            // the real answer is waiting for the muted peer to close.
                            let queued_delegation = delegated_last_user_turn
                                && pending_speak_after_muted_turn.is_some();
                            let awaiting_late_asr = queued_delegation
                                || (!delegated_turn_saw_user_done
                                    && last_delegated_at.is_some_and(|at| {
                                        at.elapsed() < Duration::from_secs(12)
                                    }));
                            match ev_type {
                                // A late provider acknowledgment belongs to the completed
                                // turn. Do not let it start a new reply or enter history.
                                "session.output_transcript.delta" | "output_transcript.added"
                                    if turn_complete_emitted_since_last_user && after_silent_action.is_none() => continue,
                                "session.started" => {
                                    if let Some(m) = parsed
                                        .get("session")
                                        .and_then(|s| s.get("model"))
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                    {
                                        *attested_model.lock().unwrap() = Some(m.to_string());
                                        log::info!(
                                            event = "codex_session_started",
                                            model = m;
                                            "ChatGPT Live session started"
                                        );
                                    }
                                    if !session_started_emitted {
                                        session_started_emitted = true;
                                        if matches!(
                                            send_control_event(
                                                &event_tx,
                                                interrupt_epoch.load(Ordering::Acquire),
                                                VoiceEvent::SessionReady,
                                                &interrupt_epoch,
                                                &closed,
                                                &wake_notify,
                                            )
                                            .await,
                                            ControlSendOutcome::Closed
                                        ) {
                                            break 'pump;
                                        }
                                    }
                                }
                                "session.input_transcript.delta" | "input_transcript.added" => {
                                    let delta = if ev_type == "session.input_transcript.delta" {
                                        parsed.get("delta")
                                    } else {
                                        parsed.get("item").and_then(|item| item.get("text"))
                                    };
                                    if let Some(delta_str) = delta.and_then(Value::as_str)
                                        && !delegated_turn_saw_user_done
                                        && delta_str.contains('?')
                                        && !PendingUserTranscript::has_text(delta_str)
                                        && active_delegation.as_ref().is_some_and(|a| {
                                            a.endpoint.is_none() && a.local.has_pending_revision()
                                        })
                                    {
                                        // Trailing question mark within REVISION_WAIT_MS turns a
                                        // provisional command ("Pause the music" -> "?") into a
                                        // question — even if timestamped inside the sealed command
                                        // interval; cancel local dispatch and escalate to brain.
                                        delegation_generation =
                                            delegation_generation.wrapping_add(1);
                                        if let Some(task) = active_brain_task.take() {
                                            task.abort();
                                        }
                                        pending_batch_ids.lock().unwrap().clear();
                                        if let Some(ref mut active) = active_delegation {
                                            timer_focus = active.initial_timer_focus.clone();
                                            active.raw_request.push_str(delta_str.trim());
                                            let updated = active.raw_request.clone();
                                            active.request_norm =
                                                normalize_utterance_key(&updated);
                                            last_delegated_user_norm =
                                                active.request_norm.clone();
                                            if let Some(last) = brain_history.back_mut()
                                                && last["role"] == "user"
                                            {
                                                *last = json!({
                                                    "type": "message",
                                                    "role": "user",
                                                    "content": [{"type": "input_text", "text": updated}],
                                                });
                                            }
                                            active.brain_input =
                                                brain_history.iter().cloned().collect();
                                            active.local = local_reply::LocalHandoff::begin(
                                                &mut timer_focus,
                                                &[],
                                                None,
                                            )
                                            .0;
                                            let del_id = active.delegation_id.clone();
                                            let input_items = active.brain_input.clone();
                                            let gen_id = delegation_generation;
                                            let started_epoch =
                                                interrupt_epoch.load(Ordering::Acquire);
                                            let client = Arc::clone(&brain_client);
                                            let tx = brain_tx.clone();
                                            active_brain_task = Some(tokio::spawn(async move {
                                                let result =
                                                    client.remote_step(&input_items).await;
                                                let _ = tx
                                                    .send(BrainAsyncMsg::StepResult {
                                                        delegation_id: del_id,
                                                        generation: gen_id,
                                                        interrupt_epoch: started_epoch,
                                                        result,
                                                    })
                                                    .await;
                                            }));
                                            if matches!(
                                                send_control_event(
                                                    &event_tx,
                                                    interrupt_epoch.load(Ordering::Acquire),
                                                    VoiceEvent::InputTranscript(
                                                        delta_str.to_string(),
                                                    ),
                                                    &interrupt_epoch,
                                                    &closed,
                                                    &wake_notify,
                                                )
                                                .await,
                                                ControlSendOutcome::Closed
                                            ) {
                                                break 'pump;
                                            }
                                        }
                                        continue;
                                    }
                                    if input_time.covered(&parsed) {
                                        log::debug!(event = "codex_sealed_input_delta";
                                            "Discarded a late fragment of a finalized user turn");
                                        continue;
                                    }
                                    let fresh_after_sealed =
                                        input_time.is_fresh_after_sealed(&parsed);
                                    input_time.observe(&parsed);
                                    let was_streaming = !turn_complete_emitted_since_last_user
                                        && pending_user.streaming();
                                    let had_guarded_endpoint = pending_user.endpoint.is_some();
                                    if let Some(delta) = delta.and_then(Value::as_str)
                                        && pending_user.push_delta(delta)
                                    {
                                        if let Some(pre) =
                                            prefetcher.read().ok().and_then(|g| g.clone())
                                        {
                                            pre.on_partial(&pending_user.text, Instant::now());
                                        }
                                        if had_guarded_endpoint && pending_user.endpoint.is_none() {
                                            revoked_local_endpoint_in_turn = true;
                                        }
                                        if PendingUserTranscript::has_text(delta) {
                                            discarded_output_for_fresh_user = false;
                                        }
                                        if fresh_after_sealed {
                                            pending_user.fresh_after_sealed = true;
                                        }
                                        // ASR can straddle both the handoff and its reply. Keep
                                        // forwarding this turn's words without cancelling its
                                        // muted answer or its pending completion. A fresh
                                        // disjoint provider timestamp always proves a new turn.
                                        let late_asr = !pending_user.fresh_after_sealed
                                            && awaiting_late_asr
                                            && pending_user.could_echo(
                                                &last_delegated_user_norm,
                                                &last_delegated_asr_norm,
                                            );
                                        // A qualifier can land while a read is in flight. Retire
                                        // its result before the speaker's final words arrive.
                                        let revised_read = !late_asr
                                            && !delegated_turn_saw_user_done
                                            && active_delegation.as_ref().is_some_and(|a| {
                                                a.endpoint.is_some()
                                                    && a.local.revised(
                                                        &a.request_norm,
                                                        &pending_user.text,
                                                    )
                                            });
                                        if revised_read {
                                            delegation_generation =
                                                delegation_generation.wrapping_add(1);
                                            if let Some(task) = active_brain_task.take() {
                                                task.abort();
                                            }
                                            active_delegation = None;
                                            pending_batch_ids.lock().unwrap().clear();
                                        } else if !late_asr
                                            && !delegated_turn_saw_user_done
                                            && PendingUserTranscript::has_text(delta)
                                            && active_delegation.as_ref().is_some_and(|a| {
                                                a.endpoint.is_none()
                                                    && a.local.has_pending_revision()
                                            })
                                        {
                                            // GA provisional timer/sound holding inside REVISION_WAIT_MS:
                                            // a spoken correction or withdrawal must cancel or re-plan
                                            // the pending local proposal immediately so the superseded
                                            // duration or replay can never execute.
                                            let combined = {
                                                let a = active_delegation.as_ref().unwrap();
                                                format!(
                                                    "{} {}",
                                                    a.raw_request.trim(),
                                                    pending_user.text.trim()
                                                )
                                            };
                                            let withdrawn =
                                                crate::voice::spoken::veto_countdown(&combined);
                                            let revised = withdrawn
                                                || active_delegation.as_ref().is_some_and(|a| {
                                                    a.local.revised(&a.request_norm, &combined)
                                                });
                                            if revised {
                                                delegation_generation =
                                                    delegation_generation.wrapping_add(1);
                                                if let Some(task) = active_brain_task.take() {
                                                    task.abort();
                                                }
                                                pending_batch_ids.lock().unwrap().clear();
                                                if withdrawn {
                                                    if let Some(old) = active_delegation.take() {
                                                        timer_focus = old.initial_timer_focus;
                                                        if !old.delegation_id.is_empty() {
                                                            remember_device_delegation_id(
                                                                &mut recent_device_delegation_ids,
                                                                old.delegation_id.clone(),
                                                            );
                                                            send_status_note(
                                                                &mut rtc,
                                                                events_channel_id,
                                                                &old.delegation_id,
                                                                "Request withdrawn by speaker. Stay silent and wait for a new request.",
                                                            );
                                                        }
                                                    }
                                                    pending_user.retire();
                                                    assistant_turn_open = false;
                                                    assistant_stream = AssistantStream::default();
                                                    pending_turn_complete_at = Some(Instant::now());
                                                    suppress_undelegated_downlink = false;
                                                    suppressed_direct_audio_in_turn = false;
                                                    log::info!(
                                                        event = "codex_ga_provisional_withdrawn";
                                                        "Withdrew provisional GA local handoff after spoken veto"
                                                    );
                                                    if matches!(
                                                        send_control_event(
                                                            &event_tx,
                                                            interrupt_epoch.load(Ordering::Acquire),
                                                            VoiceEvent::InputTranscript(delta.to_string()),
                                                            &interrupt_epoch,
                                                            &closed,
                                                            &wake_notify,
                                                        )
                                                        .await,
                                                        ControlSendOutcome::Closed
                                                    ) {
                                                        break 'pump;
                                                    }
                                                    continue;
                                                } else if let Some(ref mut active) =
                                                    active_delegation
                                                {
                                                    // Always restore the pre-turn focus snapshot so
                                                    // intermediate fragments (e.g. `"no,"`) never
                                                    // wipe `Focus::Multiple` before `"make it four"`.
                                                    timer_focus = active.initial_timer_focus.clone();
                                                    let new_norm =
                                                        normalize_utterance_key(&combined);
                                                    active.raw_request = combined.clone();
                                                    active.request_norm = new_norm.clone();
                                                    last_delegated_user_norm = new_norm;
                                                    if let Some(last) = brain_history.back_mut()
                                                        && last["role"] == "user"
                                                    {
                                                        *last = json!({
                                                            "type": "message",
                                                            "role": "user",
                                                            "content": [{"type": "input_text", "text": combined}],
                                                        });
                                                    }
                                                    active.brain_input =
                                                        brain_history.iter().cloned().collect();
                                                    let revision_input =
                                                        std::mem::take(&mut pending_user);
                                                    let (mut new_local, mut new_first) =
                                                        local_reply::LocalHandoff::native(
                                                            &mut timer_focus,
                                                            &mut sound_focus,
                                                            &brain_client.tools_json,
                                                            &active.raw_request,
                                                            false,
                                                            true,
                                                            &revision_input,
                                                            revision_input.last_word_at,
                                                        );
                                                    // Keep holding through REVISION_WAIT_MS even on
                                                    // fragmented corrections (e.g. `"no,"` before
                                                    // `"make it four minutes"`).
                                                    new_local.arm_revision_hold(
                                                        &mut new_first,
                                                        Duration::from_millis(
                                                            crate::voice::spoken::REVISION_WAIT_MS,
                                                        ),
                                                    );
                                                    active.local = new_local;
                                                    let del_id = active.delegation_id.clone();
                                                    let input_items = active.brain_input.clone();
                                                    let gen_id = delegation_generation;
                                                    let started_epoch =
                                                        interrupt_epoch.load(Ordering::Acquire);
                                                    let client = Arc::clone(&brain_client);
                                                    let tx = brain_tx.clone();
                                                    active_brain_task = Some(tokio::spawn(async move {
                                                        let result =
                                                            new_first.run(&client, &input_items).await;
                                                        let _ = tx
                                                            .send(BrainAsyncMsg::StepResult {
                                                                delegation_id: del_id,
                                                                generation: gen_id,
                                                                interrupt_epoch: started_epoch,
                                                                result,
                                                            })
                                                            .await;
                                                    }));
                                                    log::info!(
                                                        event = "codex_ga_provisional_revised";
                                                        "Re-planned provisional GA local handoff after spoken correction"
                                                    );
                                                    if matches!(
                                                        send_control_event(
                                                            &event_tx,
                                                            interrupt_epoch.load(Ordering::Acquire),
                                                            VoiceEvent::InputTranscript(delta.to_string()),
                                                            &interrupt_epoch,
                                                            &closed,
                                                            &wake_notify,
                                                        )
                                                        .await,
                                                        ControlSendOutcome::Closed
                                                    ) {
                                                        break 'pump;
                                                    }
                                                    continue;
                                                }
                                            }
                                        }
                                        let delta = if turn_complete_emitted_since_last_user {
                                            if late_asr {
                                                continue;
                                            }
                                            pending_user.text.as_str()
                                        } else {
                                            delta
                                        };
                                        saw_fresh_user_since_interrupt = true;
                                        let cur_gate = DownlinkGateState::from_u8(
                                            downlink_gate.load(Ordering::Acquire),
                                        );
                                        if cur_gate == DownlinkGateState::AwaitingFreshResponse {
                                            downlink_gate.store(
                                                DownlinkGateState::Open as u8,
                                                Ordering::Release,
                                            );
                                        } else if cur_gate
                                            == DownlinkGateState::DiscardingInterruptedResponse
                                            && !late_asr
                                        {
                                            // GA `/live/sessions` never emits `turn.done(user)`, so
                                            // arm bounded post-interrupt gate recovery on fresh speech.
                                            let now = Instant::now();
                                            fresh_user_after_interrupt_at.get_or_insert(now);
                                            direct_reply_deadline
                                                .get_or_insert(now + MUTED_TURN_SPEAK_MAX_WAIT);
                                        }
                                        if revised_read
                                            || turn_complete_emitted_since_last_user
                                            || (queued_delegation && !late_asr)
                                        {
                                            last_delegated_was_recovery = false;
                                            last_delegated_user_norm.clear();
                                            last_delegated_asr_norm.clear();
                                            last_delegated_at = None;
                                            delegated_turn_saw_user_done = false;
                                            delegated_last_user_turn = false;
                                            emitted_input_speech_ended_for_turn = false;
                                            emitted_input_complete_for_turn = false;
                                        }
                                        if !late_asr {
                                            playout = None;
                                            assistant_stream.clear_commentary();
                                            if queued_delegation && assistant_turn_open {
                                                discard_superseded_reply(
                                                    &mut assistant_turn_open,
                                                    &mut direct_reply_deadline,
                                                );
                                            }
                                            if let Some(held) = &mut after_silent_action
                                                && PendingUserTranscript::has_text(delta)
                                            {
                                                // Any stale pre-speech or partial held captions
                                                // are superseded by fresh alphanumeric speech.
                                                // Reset `assistant_turn_open` and the hold so the
                                                // actual reply can satisfy `can_hold_followup`.
                                                *held = SilentFollowup::default();
                                                assistant_turn_open = false;
                                                assistant_stream = AssistantStream::default();
                                            }
                                            pending_user.previous_fragment.clear();
                                            if !was_streaming && active_delegation.is_none() {
                                                suppress_undelegated_downlink = false;
                                                suppressed_direct_audio_in_turn = false;
                                                emitted_input_speech_ended_for_turn = false;
                                                emitted_input_complete_for_turn = false;
                                                revoked_local_endpoint_in_turn = false;
                                            }
                                            if pending_user.endpoint.is_none() {
                                                if barge_in_muted_recovery_armed
                                                    && suppress_undelegated_downlink
                                                    && pending_user_recovery_at.is_some()
                                                {
                                                    // Keep only the post-barge-in muted recovery
                                                    // fallback armed across trailing deltas; a
                                                    // revoked guarded LocalEndpoint always clears.
                                                    pending_user_recovery_at = Some(
                                                        Instant::now()
                                                            + Duration::from_millis(600),
                                                    );
                                                } else {
                                                    pending_user_recovery_at = None;
                                                    barge_in_muted_recovery_armed = false;
                                                }
                                            }
                                            pending_turn_complete_at = None;
                                            if let Some(started) = direct_output_started_at {
                                                // Never slide direct finalization past the
                                                // bridge's 1,600 ms recognition window.
                                                let cap =
                                                    started + Duration::from_millis(1_100);
                                                direct_input_finalize_at = Some(
                                                    (Instant::now() + DIRECT_INPUT_FINALIZE_WAIT)
                                                        .min(cap),
                                                );
                                            } else {
                                                direct_input_finalize_at = None;
                                            }
                                            pending_speak_after_muted_turn = None;
                                            assistant_turn_closed_since_user = false;
                                            turn_complete_emitted_since_last_user = false;
                                            if brain_client.has_tools() && active_delegation.is_none() {
                                                let recent_sound_active = last_sounds_tool_at
                                                    .is_some_and(|at| at.elapsed() < SOUND_FOLLOWUP_WINDOW);
                                                let words = &pending_user.text;
                                                suppress_undelegated_downlink = !word_game.holds_prefix(words)
                                                    && (local_lookup(words)
                                                        || should_mute_streaming_user_delta(words, recent_sound_active));
                                            }
                                        }
                                        if matches!(
                                            send_control_event(
                                                &event_tx,
                                                interrupt_epoch.load(Ordering::Acquire),
                                                VoiceEvent::InputTranscript(delta.to_string()),
                                                &interrupt_epoch,
                                                &closed,
                                                &wake_notify,
                                            )
                                            .await,
                                            ControlSendOutcome::Closed
                                        ) {
                                            break 'pump;
                                        }
                                    }
                                }
                                "session.output_transcript.delta" | "output_transcript.added" => {
                                    // Acquire-load epoch BEFORE checking downlink_gate: pairs with
                                    // interrupt()'s store(gate, Release) -> fetch_add(epoch, AcqRel)
                                    // so stale captions can never acquire the post-interrupt epoch.
                                    let ev_epoch = interrupt_epoch.load(Ordering::Acquire);
                                    let delta = if ev_type == "session.output_transcript.delta" {
                                        parsed.get("delta")
                                    } else {
                                        parsed.get("item").and_then(|item| item.get("text"))
                                    };
                                    let gate = DownlinkGateState::from_u8(
                                        downlink_gate.load(Ordering::Acquire),
                                    );
                                    if gate != DownlinkGateState::Open {
                                        if ev_type == "session.output_transcript.delta"
                                            && gate == DownlinkGateState::DiscardingInterruptedResponse
                                            && saw_fresh_user_since_interrupt
                                            && suppress_undelegated_downlink
                                            && pending_user.streaming()
                                            && delta
                                                .and_then(Value::as_str)
                                                .is_some_and(|s| !s.trim().is_empty())
                                        {
                                            discarded_output_for_fresh_user = true;
                                        }
                                        continue;
                                    }
                                    if let Some(delta) = delta.and_then(Value::as_str)
                                        && !delta.is_empty()
                                    {
                                        if let Some(held) = &mut after_silent_action {
                                            if can_hold_followup {
                                                held.hold(VoiceEvent::OutputTranscript(delta.to_owned()));
                                            } else {
                                                // This response began before fresh speech; stamp
                                                // activity so GA quiet-close can retire it.
                                                assistant_turn_open = true;
                                                assistant_stream.caption_at = Some(Instant::now());
                                            }
                                            continue;
                                        }
                                        if !playout.as_ref().is_some_and(playout::Playout::early_close) {
                                            let now = Instant::now();
                                            assistant_turn_open = true;
                                            assistant_turn_closed_since_user = false;
                                            pending_turn_complete_at = None;
                                            assistant_stream.caption(delta, now);
                                            if !suppress_undelegated_downlink
                                                && active_delegation.is_none()
                                                && !delegated_last_user_turn
                                            {
                                                // Anchor hard cap on the very first direct output
                                                // (even if output arrives before the first ASR
                                                // delta) so finalization always beats 1,600 ms.
                                                let started =
                                                    *direct_output_started_at.get_or_insert(now);
                                                if pending_user.streaming() {
                                                    let cap =
                                                        started + Duration::from_millis(1_100);
                                                    direct_input_finalize_at.get_or_insert_with(
                                                        || (now + DIRECT_INPUT_FINALIZE_WAIT).min(cap),
                                                    );
                                                }
                                            }
                                        }
                                        append_bounded_transcript(
                                            &mut recent_assistant_transcript,
                                            delta,
                                            MAX_TRANSCRIPT_WINDOW_CHARS,
                                        );
                                        if suppress_undelegated_downlink {
                                            suppressed_direct_audio_in_turn = true;
                                        } else {
                                            if matches!(
                                                send_control_event(
                                                    &event_tx,
                                                    ev_epoch,
                                                    VoiceEvent::OutputTranscript(delta.to_string()),
                                                    &interrupt_epoch,
                                                    &closed,
                                                    &wake_notify,
                                                )
                                                .await,
                                                ControlSendOutcome::Closed
                                            ) {
                                                break 'pump;
                                            }
                                        }
                                    }
                                }
                                "turn.done" => {
                                    let role = parsed
                                        .get("turn")
                                        .and_then(|t| t.get("role"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("");
                                    let mut transcript = parsed
                                        .get("turn")
                                        .and_then(|t| t.get("transcript"))
                                        .and_then(Value::as_str)
                                        .map(str::to_string);
                                    if role == "user" {
                                        direct_output_started_at = None;
                                        direct_input_finalize_at = None;
                                        input_time.seal(&parsed["turn"]);
                                        // A blank close cannot confirm a provisional question.
                                        // Keep the actual words and the microphone fence intact.
                                        if active_delegation
                                            .as_ref()
                                            .is_some_and(|a| a.endpoint.is_some())
                                            && !transcript
                                                .as_deref()
                                                .is_some_and(PendingUserTranscript::has_text)
                                        {
                                            continue;
                                        }
                                        let previous = std::mem::take(&mut settled_input);
                                        if let Some(fresh) = transcript
                                            .as_deref()
                                            .and_then(|full| previous.current(full, &pending_user.text))
                                        {
                                            log::info!(event="codex_settled_input_retired";
                                                "Kept only the independently streamed follow-up");
                                            transcript = Some(fresh);
                                        }
                                        let confirms_followup = after_silent_action
                                            .as_ref()
                                            .is_some_and(|held| !held.events.is_empty())
                                            && pending_user.streaming()
                                            && transcript.as_deref().is_none_or(|text| {
                                                !PendingUserTranscript::has_text(text)
                                                    || normalize_utterance_key(text)
                                                        == normalize_utterance_key(&pending_user.text)
                                            });
                                        let blank_final = !transcript.as_deref()
                                            .is_some_and(PendingUserTranscript::has_text);
                                        let held_prefix = turn_complete_emitted_since_last_user && blank_final;
                                        let held_echo = blank_final
                                            && pending_user
                                                .is_echo(&last_delegated_user_norm, &last_delegated_asr_norm);
                                        if !turn_complete_emitted_since_last_user {
                                            pending_user.discard_echo(
                                                &last_delegated_user_norm,
                                                &last_delegated_asr_norm,
                                            );
                                        }
                                        let effective_user = pending_user.finish(transcript.as_deref());
                                        if let Some(pre) =
                                            prefetcher.read().ok().and_then(|g| g.clone())
                                        {
                                            pre.reconcile_final(effective_user.unwrap_or(""));
                                        }
                                        let incoming_norm =
                                            effective_user.map(normalize_utterance_key).unwrap_or_default();
                                        // A matching raw prefix cannot override a changed final
                                        // action, a new label, a correction or a withdrawal.
                                        let revised_local = !delegated_turn_saw_user_done
                                            && !blank_final
                                            && active_delegation.as_ref().is_some_and(|a| {
                                                effective_user.is_some_and(|text| {
                                                    a.local.revised(&a.request_norm, text)
                                                })
                                            });
                                        // A blank final can close a held echo, but cannot
                                        // consume the one match without matching deltas.
                                        let matches_recent = awaiting_late_asr
                                            && (held_echo
                                                || (!delegated_turn_saw_user_done
                                                    && effective_user.is_some_and(|text|
                                                        local_reply::timer::same_command(&last_delegated_user_norm, text)))
                                                || matches_delegated_norm(
                                                    &incoming_norm,
                                                    &last_delegated_user_norm,
                                                    &last_delegated_asr_norm,
                                                ));
                                        if turn_complete_emitted_since_last_user && matches_recent {
                                            // The bridge has rotated. Leave history and the
                                            // downlink gate untouched, and allow a real repeat.
                                            delegated_turn_saw_user_done = true;
                                            pending_user = PendingUserTranscript::default();
                                            log::debug!(event = "codex_late_asr_deduped";
                                                "Dropped late ASR for a completed delegation");
                                            continue;
                                        }
                                        if !incoming_norm.is_empty() {
                                            saw_fresh_user_since_interrupt = true;
                                            let gate = DownlinkGateState::from_u8(
                                                downlink_gate.load(Ordering::Acquire),
                                            );
                                            if gate == DownlinkGateState::DiscardingInterruptedResponse
                                                && (direct_reply_deadline.is_some()
                                                    || last_downlink_audio_at.is_some_and(|at| {
                                                        at.elapsed() < INTERRUPTED_AUDIO_QUIET
                                                    }))
                                            {
                                                direct_reply_deadline.get_or_insert_with(|| {
                                                    Instant::now() + MUTED_TURN_SPEAK_MAX_WAIT
                                                });
                                            } else if gate != DownlinkGateState::Open {
                                                downlink_gate.store(
                                                    DownlinkGateState::Open as u8,
                                                    Ordering::Release,
                                                );
                                            }
                                        }
                                        let matches_active = !delegated_turn_saw_user_done
                                            && active_delegation.as_ref().is_some_and(|a| {
                                                !a.is_recovery
                                                    && matches_delegated_norm(
                                                        &incoming_norm,
                                                        &a.request_norm,
                                                        &a.asr_norm,
                                                    )
                                            });
                                        if let Some(trimmed) = effective_user {
                                            // A native handoff can finish before ASR. Retire
                                            // an unrelated rule on either completion path.
                                            word_game.observe(trimmed);
                                        }
                                        if !revised_local && (matches_recent || matches_active) {
                                            // Late `turn.done { role: "user" }` for the already
                                            // delegated native turn: preserve `pending_turn_complete_at`,
                                            // `assistant_turn_open`, and downlink mute intact so
                                            // `TurnComplete` is never swallowed!
                                            delegated_last_user_turn = true;
                                            delegated_turn_saw_user_done = true;
                                            if let Some(trimmed) = effective_user {
                                                if !blank_final && !word_game.protects(trimmed)
                                                    && let Some(active) = &mut active_delegation
                                                {
                                                    // A matching final can complete a partial
                                                    // question before its result arrives.
                                                    if active.local.question.is_some() {
                                                        active.asr_norm.clone_from(&incoming_norm);
                                                    }
                                                    active.local.accept_final(
                                                        &mut timer_focus,
                                                        &brain_client.tools_json,
                                                        trimmed,
                                                    );
                                                }
                                                push_unique_history_message(
                                                    &mut brain_history,
                                                    "user",
                                                    trimmed,
                                                );
                                            }
                                            pending_user = PendingUserTranscript::default();
                                        } else if let Some(trimmed) = effective_user {
                                            playout = None;
                                            assistant_stream.clear_commentary();
                                            sound_focus.observe(trimmed);
                                            let withdrawn = crate::voice::spoken::veto_countdown(trimmed);
                                            if withdrawn {
                                                timer_focus = Default::default();
                                            }
                                            if !confirms_followup {
                                                let stale_followup = after_silent_action.take()
                                                    .is_some_and(|held| assistant_turn_open || held.in_flight());
                                                if stale_followup || (queued_delegation && assistant_turn_open) {
                                                    discard_superseded_reply(
                                                        &mut assistant_turn_open,
                                                        &mut direct_reply_deadline,
                                                    );
                                                }
                                            }
                                            if held_prefix {
                                                // A shorter correction can end with a blank final.
                                                // The bridge never received its held prefix.
                                                transcript = Some(trimmed.to_string());
                                            }
                                            pending_user_recovery_at = None;
                                            pending_turn_complete_at = None;
                                            assistant_turn_closed_since_user = false;
                                            turn_complete_emitted_since_last_user = false;
                                            delegated_last_user_turn = false;
                                            last_delegated_user_norm.clear();
                                            last_delegated_asr_norm.clear();
                                            last_delegated_at = None;
                                            last_delegated_was_recovery = false;
                                            delegated_turn_saw_user_done = false;
                                            // Preserve `assistant_turn_open` and
                                            // `suppressed_direct_audio_in_turn`: if GPT-Live already
                                            // began streaming a muted direct reply before
                                            // `turn.done(user)`, those latches must stay active
                                            // until `turn.done(assistant)` closes that direct turn.
                                            pending_speak_after_muted_turn = None;
                                            // A direct answer can be wholly captioned before the
                                            // peer seals the user's words. Its own close, not the
                                            // user final, owns the streamed-caption evidence.
                                            if !assistant_turn_open {
                                                recent_assistant_transcript.clear();
                                            }
                                            last_assistant_transcript.clear();
                                            let recent_sound_active = last_sounds_tool_at
                                                .is_some_and(|at| {
                                                    at.elapsed() < SOUND_FOLLOWUP_WINDOW
                                                });
                                            push_unique_history_message(
                                                &mut brain_history,
                                                "user",
                                                trimmed,
                                            );
                                            let recover = brain_client.has_tools()
                                                && !word_game.protects(trimmed)
                                                && ((!blank_final && local_lookup(trimmed))
                                                    || should_recover_missed_delegation_with_context(
                                                        trimmed, "", recent_sound_active,
                                                    ));
                                            // A fresh withdrawal can retire a pending timer even
                                            // when the new turn needs no tool recovery of its own.
                                            if active_delegation.as_ref().is_some_and(|a| {
                                                recover || a.local.active() || word_game.protects(trimmed)
                                            }) {
                                                delegation_generation = delegation_generation.wrapping_add(1);
                                                if let Some(prev) = active_brain_task.take() {
                                                    prev.abort();
                                                }
                                                active_delegation = None;
                                                pending_batch_ids.lock().unwrap().clear();
                                            }
                                            if recover {
                                                suppress_undelegated_downlink = true;
                                                after_silent_action = None;
                                                pending_user_recovery_at =
                                                    Some(Instant::now() + USER_RECOVERY_DEFER);
                                            } else {
                                                suppress_undelegated_downlink = false;
                                                if revised_local && withdrawn {
                                                    pending_turn_complete_at = Some(Instant::now());
                                                }
                                            }
                                            emitted_input_speech_ended_for_turn = true;
                                            if matches!(
                                                send_control_event(
                                                    &event_tx,
                                                    interrupt_epoch.load(Ordering::Acquire),
                                                    VoiceEvent::InputSpeechEnded,
                                                    &interrupt_epoch,
                                                    &closed,
                                                    &wake_notify,
                                                )
                                                .await,
                                                ControlSendOutcome::Closed
                                            ) {
                                                break 'pump;
                                            }
                                        } else {
                                            log::debug!(
                                                event = "codex_empty_user_turn";
                                                "ChatGPT Live closed a user turn without current speech"
                                            );
                                        }
                                        if transcript.is_some() {
                                            emitted_input_complete_for_turn = true;
                                        }
                                        if matches!(
                                            send_control_event(
                                                &event_tx,
                                                interrupt_epoch.load(Ordering::Acquire),
                                                VoiceEvent::InputTranscriptComplete(transcript),
                                                &interrupt_epoch,
                                                &closed,
                                                &wake_notify,
                                            )
                                            .await,
                                            ControlSendOutcome::Closed
                                        ) {
                                            break 'pump;
                                        }
                                    } else if role == "assistant" {
                                        let had_output = assistant_turn_open;
                                        assistant_turn_open = false;
                                        direct_output_started_at = None;
                                        direct_input_finalize_at = None;
                                        assistant_stream = AssistantStream::default();
                                        emitted_input_speech_ended_for_turn = false;
                                        let response_epoch = interrupt_epoch.load(Ordering::Acquire);
                                        if response_epoch != last_seen_interrupt_epoch {
                                            continue;
                                        }
                                        let gate = DownlinkGateState::from_u8(
                                            downlink_gate.load(Ordering::Acquire),
                                        );
                                        if gate != DownlinkGateState::Open {
                                            recent_assistant_transcript.clear();
                                            if gate
                                                == DownlinkGateState::DiscardingInterruptedResponse
                                            {
                                                // A device prompt may have already answered the
                                                // intervening user. Wait for fresh speech in that case.
                                                let resume = saw_fresh_user_since_interrupt
                                                    && !turn_complete_emitted_since_last_user;
                                                assistant_turn_closed_since_user = !resume;
                                                log::debug!(event = "codex_interrupted_response_closed", resume;
                                                    "Retired interrupted assistant response");
                                                if resume {
                                                    downlink_gate.store(
                                                        DownlinkGateState::Open as u8,
                                                        Ordering::Release,
                                                    );
                                                    if let Some((wire_del_id, spoken, _)) =
                                                        pending_speak_after_muted_turn.take()
                                                    {
                                                        suppress_undelegated_downlink = false;
                                                        suppressed_direct_audio_in_turn = false;
                                                        recent_assistant_transcript.clear();
                                                        pending_turn_complete_at = None;
                                                        playout = append_speech(
                                                            &mut rtc,
                                                            events_channel_id,
                                                            wire_del_id.as_deref(),
                                                            last_vendor_delegation_id.as_deref(),
                                                            &spoken,
                                                            &mut assistant_stream,
                                                        );
                                                        if playout.is_none() && !turn_complete_emitted_since_last_user
                                                            && active_delegation.is_none()
                                                        {
                                                            pending_turn_complete_at =
                                                                Some(Instant::now());
                                                        }
                                                    }
                                                } else {
                                                    downlink_gate.store(
                                                        DownlinkGateState::AwaitingFreshResponse
                                                            as u8,
                                                        Ordering::Release,
                                                    );
                                                }
                                            }
                                            continue;
                                        }
                                        assistant_turn_closed_since_user = true;
                                        if (turn_complete_emitted_since_last_user || after_silent_action.is_some())
                                            && pending_speak_after_muted_turn.is_none()
                                        {
                                            if can_hold_followup && let Some(held) = &mut after_silent_action {
                                                held.close(transcript);
                                            }
                                            recent_assistant_transcript.clear();
                                            continue;
                                        }
                                        let streamed_caption = PendingUserTranscript::has_text(&recent_assistant_transcript);
                                        let assistant_text = transcript
                                            .as_deref()
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                            .map(str::to_string)
                                            .unwrap_or_else(|| {
                                                recent_assistant_transcript.trim().to_string()
                                            });
                                        recent_assistant_transcript.clear();
                                        if !assistant_text.is_empty() {
                                            last_assistant_transcript = assistant_text.clone();
                                        }
                                        if let Some((wire_del_id, spoken, _deadline)) =
                                            pending_speak_after_muted_turn.take()
                                        {
                                            // The muted un-delegated direct turn just closed: unmute
                                            // now and hand the real backend answer to Sol cleanly.
                                            assistant_turn_closed_since_user = false;
                                            suppress_undelegated_downlink = false;
                                            suppressed_direct_audio_in_turn = false;
                                            recent_assistant_transcript.clear();
                                            pending_turn_complete_at = None;
                                            playout = append_speech(
                                                &mut rtc,
                                                events_channel_id,
                                                wire_del_id.as_deref(),
                                                last_vendor_delegation_id.as_deref(),
                                                &spoken,
                                                &mut assistant_stream,
                                            );
                                            if playout.is_none() && !turn_complete_emitted_since_last_user
                                                && active_delegation.is_none()
                                            {
                                                pending_turn_complete_at = Some(Instant::now());
                                            }
                                        } else if active_delegation.is_none() {
                                            let was_muted_direct = suppress_undelegated_downlink;
                                            if !was_muted_direct && !delegated_last_user_turn
                                                && pending_user.streaming()
                                                && (had_output || !assistant_text.is_empty())
                                            {
                                                pending_user.answered_stream = true;
                                            }
                                            if pending_user_recovery_at.is_none() {
                                                suppress_undelegated_downlink = false;
                                                suppressed_direct_audio_in_turn = false;
                                            }
                                            if !was_muted_direct && !assistant_text.is_empty() {
                                                // On brief answers the only caption can arrive in
                                                // turn.done. Never repeat an already streamed caption.
                                                let missing_caption = match &mut playout {
                                                    Some(reply) => reply.accept_final(&assistant_text, streamed_caption),
                                                    None => !streamed_caption && (pending_user.answered_stream || pending_user.finalized),
                                                };
                                                if missing_caption && matches!(
                                                    send_control_event(
                                                        &event_tx,
                                                        response_epoch,
                                                        VoiceEvent::OutputTranscript(assistant_text.clone()),
                                                        &interrupt_epoch,
                                                        &closed,
                                                        &wake_notify,
                                                    ).await,
                                                    ControlSendOutcome::Closed
                                                ) {
                                                    break 'pump;
                                                }
                                                push_unique_history_message(
                                                    &mut brain_history,
                                                    "assistant",
                                                    &assistant_text,
                                                );
                                            }
                                            // Always hold TurnComplete for ASSISTANT_TURN_DONE_DEFER
                                            // so trailing `delegation.created` (~40 ms) cancels it
                                            // AND the final ~250 ms of UDP RTP Opus audio drains
                                            // inside this turn instead of spilling into follow-up.
                                            if !turn_complete_emitted_since_last_user
                                                && pending_user_recovery_at.is_none()
                                            {
                                                let now = Instant::now();
                                                pending_turn_complete_at = Some(match &mut playout {
                                                    Some(reply) => reply.close(now),
                                                    None => now + ASSISTANT_TURN_DONE_DEFER,
                                                });
                                            }
                                        }
                                    }
                                }
                                "session.delegation.created" | "delegation.created" => {
                                    if DownlinkGateState::from_u8(
                                        downlink_gate.load(Ordering::Acquire),
                                    ) != DownlinkGateState::Open
                                        && !saw_fresh_user_since_interrupt
                                    {
                                        continue;
                                    }
                                    if let Some((del_id, mut explicit_text)) =
                                        parse_delegation_event(&parsed)
                                    {
                                        // Replaying a completed handoff must not apply its action
                                        // twice, even if another turn settled in between, nor
                                        // overwrite the fallback delegation ID or flush notes.
                                        if recent_device_delegation_ids
                                            .iter()
                                            .any(|old| old == &del_id)
                                        {
                                            log::info!(event = "codex_late_delegation_deduped",
                                                wire_type = ev_type;
                                                "Ignored a repeated handoff for a completed device answer");
                                            continue;
                                        }
                                        last_vendor_delegation_id = Some(del_id.clone());
                                        has_vendor_delegation_id.store(true, Ordering::Release);
                                        while let Some(note) = pending_silent_context.front() {
                                            if send_status_note(
                                                &mut rtc,
                                                events_channel_id,
                                                &del_id,
                                                note,
                                            ) {
                                                pending_silent_context.pop_front();
                                            } else {
                                                break;
                                            }
                                        }
                                        let has_explicit =
                                            PendingUserTranscript::has_text(&explicit_text);
                                        if word_game.protects(&pending_user.text)
                                            || word_game.protects(&explicit_text)
                                            || (pending_user.streaming()
                                                && crate::voice::spoken::WordGame::setup_prefix(
                                                    &pending_user.text,
                                                ))
                                        {
                                            // A game cue or delegated setup may literally contain
                                            // a delegated command. Observe the setup so its cue is
                                            // armed even without a direct reply, and retire its
                                            // transcript so the next command cannot append to it.
                                            let was_awaiting = word_game.awaiting_cue();
                                            word_game.observe(&pending_user.text);
                                            if has_explicit {
                                                word_game.observe(&explicit_text);
                                            }
                                            if !was_awaiting
                                                && word_game.awaiting_cue()
                                                && pending_user.streaming()
                                                && !assistant_turn_open
                                            {
                                                input_time.seal_delegated();
                                                pending_user.retire();
                                            }
                                            pending_user_recovery_at = None;
                                            barge_in_muted_recovery_armed = false;
                                            suppress_undelegated_downlink = false;
                                            continue;
                                        }
                                        if pending_user.explicit_final
                                            && has_explicit
                                            && local_reply::exact_media(&pending_user.text)
                                        {
                                            explicit_text.clone_from(&pending_user.text);
                                        }
                                        if pending_user.streaming()
                                            && has_explicit
                                            && local_reply::timer::is_command(&explicit_text)
                                            && crate::voice::spoken::veto_countdown(&pending_user.text)
                                        {
                                            continue;
                                        }
                                        if pending_user.finalized && has_explicit
                                            && crate::voice::countdown::mentions_timer(&explicit_text.to_lowercase())
                                        {
                                            if crate::voice::spoken::veto_countdown(&pending_user.text) {
                                                pending_user.retire();
                                                pending_user_recovery_at = None;
                                                pending_turn_complete_at = Some(Instant::now());
                                                suppress_undelegated_downlink = false;
                                                log::info!(event = "codex_timer_withdrawn";
                                                    "Ignored a timer handoff withdrawn by the speaker");
                                                continue;
                                            }
                                            if pending_user.explicit_final {
                                                if local_reply::timer::is_command(&pending_user.text) {
                                                    explicit_text.clone_from(&pending_user.text);
                                                } else if local_reply::timer::is_command(&explicit_text) {
                                                    // Preserve qualifiers and labels in the original
                                                    // recovery. A stale timer cannot claim this turn.
                                                    continue;
                                                }
                                            }
                                        }
                                        if !pending_user.fresh_after_sealed
                                            && pending_user.is_echo(
                                                &last_delegated_user_norm,
                                                &last_delegated_asr_norm,
                                            )
                                        {
                                            if last_delegated_was_recovery && !delegated_turn_saw_user_done {
                                                settled_input.handoff(&pending_user);
                                            }
                                            // A bare ID cannot claim the echo. Keep the held
                                            // words available to identify a blank late final.
                                            if turn_complete_emitted_since_last_user && !has_explicit {
                                                continue;
                                            }
                                            pending_user = PendingUserTranscript::default();
                                        }
                                        let asr_norm =
                                            normalize_utterance_key(&pending_user.text);
                                        let effective_incoming_norm = if has_explicit {
                                            normalize_utterance_key(&explicit_text)
                                        } else {
                                            asr_norm.clone()
                                        };
                                        let same_recovery = last_delegated_was_recovery
                                            && pending_user.text.is_empty()
                                            && (local_reply::timer::same_handoff(
                                                &last_delegated_user_norm,
                                                &explicit_text,
                                            ) || Question::same_handoff(
                                                &last_delegated_user_norm,
                                                &effective_incoming_norm,
                                            ));
                                        if let Some(active) = &active_delegation
                                            && active.local.active()
                                            && !active.is_recovery
                                            && pending_user.text.is_empty()
                                            && active.delegation_id == del_id
                                        {
                                            continue;
                                        }
                                        if let Some(ref mut active) = active_delegation
                                            && active.is_recovery
                                            && (effective_incoming_norm.is_empty()
                                                || same_recovery
                                                || effective_incoming_norm == active.request_norm
                                                || (!active.asr_norm.is_empty()
                                                    && effective_incoming_norm == active.asr_norm))
                                        {
                                            // A late vendor delegation arrived for the SAME
                                            // utterance our client recovery is already running:
                                            // adopt its wire id without duplicating work.
                                            pending_user_recovery_at = None;
                                            pending_turn_complete_at = None;
                                            active.delegation_id = del_id;
                                            active.is_recovery = false;
                                            last_delegated_was_recovery = false;
                                            delegated_last_user_turn = true;
                                            if !emitted_input_complete_for_turn {
                                                if !emitted_input_speech_ended_for_turn {
                                                    emitted_input_speech_ended_for_turn = true;
                                                    if matches!(
                                                        send_control_event(
                                                            &event_tx,
                                                            interrupt_epoch.load(Ordering::Acquire),
                                                            VoiceEvent::InputSpeechEnded,
                                                            &interrupt_epoch,
                                                            &closed,
                                                            &wake_notify,
                                                        )
                                                        .await,
                                                        ControlSendOutcome::Closed
                                                    ) {
                                                        break 'pump;
                                                    }
                                                }
                                                if matches!(
                                                    send_control_event(
                                                        &event_tx,
                                                        interrupt_epoch.load(Ordering::Acquire),
                                                        VoiceEvent::InputDelegated,
                                                        &interrupt_epoch,
                                                        &closed,
                                                        &wake_notify,
                                                    )
                                                    .await,
                                                    ControlSendOutcome::Closed
                                                ) {
                                                    break 'pump;
                                                }
                                            }
                                            log::info!(
                                                event = "codex_delegation_joined_recovery",
                                                wire_type = ev_type;
                                                "joined late ChatGPT Live delegation with active recovery"
                                            );
                                            continue;
                                        }
                                        if active_delegation.is_none()
                                            && last_delegated_was_recovery
                                            && last_delegated_at.is_some_and(|at| {
                                                at.elapsed() < Duration::from_secs(12)
                                            })
                                            && !last_delegated_user_norm.is_empty()
                                            && (same_recovery
                                                || effective_incoming_norm
                                                    == last_delegated_user_norm
                                                || (!last_delegated_asr_norm.is_empty()
                                                    && effective_incoming_norm
                                                        == last_delegated_asr_norm))
                                        {
                                            // Execution is over, but speech may still be queued behind
                                            // the muted answer. Claim the vendor channel without
                                            // resubmitting the tool or an already sent reply.
                                            if let Some((id, _, _)) = &mut pending_speak_after_muted_turn {
                                                *id = Some(del_id.clone());
                                                if !assistant_turn_open
                                                    && DownlinkGateState::from_u8(
                                                        downlink_gate.load(Ordering::Acquire),
                                                    ) == DownlinkGateState::Open
                                                    && let Some((wire_del_id, spoken, _)) =
                                                        pending_speak_after_muted_turn.take()
                                                {
                                                    assistant_turn_closed_since_user = false;
                                                    suppress_undelegated_downlink = false;
                                                    suppressed_direct_audio_in_turn = false;
                                                    recent_assistant_transcript.clear();
                                                    assistant_stream = AssistantStream::default();
                                                    pending_turn_complete_at = None;
                                                    playout = append_speech(
                                                        &mut rtc,
                                                        events_channel_id,
                                                        wire_del_id.as_deref(),
                                                        last_vendor_delegation_id.as_deref(),
                                                        &spoken,
                                                        &mut assistant_stream,
                                                    );
                                                }
                                            } else if let Some(receipt) = pending_receipt.take() {
                                                send_status_note(
                                                    &mut rtc,
                                                    events_channel_id,
                                                    &del_id,
                                                    &receipt,
                                                );
                                            }
                                            // The device answered before the handoff had an ID;
                                            // remember it so any provider retry stays silent.
                                            remember_device_delegation_id(
                                                &mut recent_device_delegation_ids,
                                                del_id,
                                            );
                                            last_delegated_was_recovery = false;
                                            log::info!(
                                                event = "codex_late_delegation_deduped",
                                                wire_type = ev_type;
                                                "ignored late ChatGPT Live delegation already completed by client recovery"
                                            );
                                            continue;
                                        }
                                        if !effective_incoming_norm.is_empty() {
                                            let ga_offset_ms =
                                                parsed.get("offset_ms").and_then(Value::as_u64);
                                            input_time.seal_delegated();
                                            settled_input.handoff(&pending_user);
                                            playout = None;
                                            assistant_stream.clear_commentary();
                                            pending_user_recovery_at = None;
                                            barge_in_muted_recovery_armed = false;
                                            discarded_output_for_fresh_user = false;
                                            revoked_local_endpoint_in_turn = false;
                                            pending_turn_complete_at = None;
                                            direct_output_started_at = None;
                                            direct_input_finalize_at = None;
                                            pending_speak_after_muted_turn = None;
                                            assistant_turn_closed_since_user = false;
                                            after_silent_action = None;
                                            let current = std::mem::take(&mut pending_user);
                                            // A short handoff can omit the city or change languages.
                                            // Give conflicting speech intact to the reasoning model.
                                            let disputed = has_explicit
                                                && !asr_norm.is_empty()
                                                && Question::parse(&effective_incoming_norm)
                                                    .is_some_and(|q| {
                                                        Some(q) != Question::parse(&asr_norm)
                                                    })
                                                && (current.finalized
                                                    || !effective_incoming_norm
                                                        .starts_with(&asr_norm));
                                            let user_request = if has_explicit && !disputed {
                                                explicit_text
                                            } else {
                                                current.text.trim().to_string()
                                            };
                                            log::info!(
                                                event = "codex_delegation_created",
                                                wire_type = ev_type,
                                                has_explicit_text = has_explicit,
                                                request_chars = user_request.chars().count() as u64;
                                                "ChatGPT Live delegated turn to Quack backend"
                                            );
                                            // A short correction can be delegated before its
                                            // final. Release its held transcript before the ID.
                                            if turn_complete_emitted_since_last_user && current.streaming()
                                                && matches!(
                                                    send_control_event(
                                                        &event_tx,
                                                        interrupt_epoch.load(Ordering::Acquire),
                                                        VoiceEvent::InputTranscript(current.text.clone()),
                                                        &interrupt_epoch,
                                                        &closed,
                                                        &wake_notify,
                                                    ).await,
                                                    ControlSendOutcome::Closed
                                                )
                                            {
                                                break 'pump;
                                            }
                                            // The assistant can close before the native request.
                                            // A finalized input already emitted its speech end.
                                            if turn_complete_emitted_since_last_user
                                                || (!current.finalized
                                                    && !emitted_input_speech_ended_for_turn)
                                            {
                                                emitted_input_speech_ended_for_turn = true;
                                                // Enter Thinking uniformly and unlock follow-up
                                                // evidence so a delegated reply is never dropped.
                                                if matches!(
                                                    send_control_event(
                                                        &event_tx,
                                                        interrupt_epoch.load(Ordering::Acquire),
                                                        VoiceEvent::InputSpeechEnded,
                                                        &interrupt_epoch,
                                                        &closed,
                                                        &wake_notify,
                                                    )
                                                    .await,
                                                    ControlSendOutcome::Closed
                                                ) {
                                                    break 'pump;
                                                }
                                                turn_complete_emitted_since_last_user = false;
                                            }
                                            if !current.finalized && matches!(
                                                send_control_event(
                                                    &event_tx,
                                                    interrupt_epoch.load(Ordering::Acquire),
                                                    VoiceEvent::InputDelegated,
                                                    &interrupt_epoch,
                                                    &closed,
                                                    &wake_notify,
                                                ).await,
                                                ControlSendOutcome::Closed
                                            ) {
                                                break 'pump;
                                            }
                                            let req_norm = effective_incoming_norm;
                                            delegated_last_user_turn = true;
                                            last_delegated_user_norm = req_norm.clone();
                                            last_delegated_asr_norm = asr_norm.clone();
                                            last_delegated_at = Some(Instant::now());
                                            last_delegated_was_recovery = false;
                                            delegated_turn_saw_user_done = current.finalized;
                                            word_game.observe(&user_request);
                                            sound_focus.observe(&user_request);
                                            let initial_timer_focus = timer_focus.clone();
                                            let (local, first) = local_reply::LocalHandoff::native(
                                                &mut timer_focus,
                                                &mut sound_focus,
                                                &brain_client.tools_json,
                                                &user_request,
                                                has_explicit,
                                                ga_offset_ms.is_some(),
                                                &current,
                                                current.last_word_at,
                                            );
                                            // GA `/live/sessions` omits `turn.done(user)`. When a
                                            // non-provisional, non-revisable GA delegation seals
                                            // the turn, emit `InputTranscriptComplete` immediately
                                            // so displayed games and `--choices` get final words.
                                            // Provisional/revisable turns emit their final right
                                            // before `ToolCall` after the revision window settles.
                                            if ga_offset_ms.is_some()
                                                && !current.finalized
                                                && !emitted_input_complete_for_turn
                                                && !local.has_pending_revision()
                                                && !crate::voice::spoken::may_be_revised(&user_request)
                                                && !user_request.is_empty()
                                            {
                                                emitted_input_complete_for_turn = true;
                                                if matches!(
                                                    send_control_event(
                                                        &event_tx,
                                                        interrupt_epoch.load(Ordering::Acquire),
                                                        VoiceEvent::InputTranscriptComplete(Some(
                                                            user_request.clone(),
                                                        )),
                                                        &interrupt_epoch,
                                                        &closed,
                                                        &wake_notify,
                                                    )
                                                    .await,
                                                    ControlSendOutcome::Closed
                                                ) {
                                                    break 'pump;
                                                }
                                            }
                                            // Match a suffix arriving after a mid-word handoff.
                                            // This fragment can never supply a new request.
                                            if current.streaming() && req_norm != asr_norm
                                                && req_norm.starts_with(&asr_norm)
                                            {
                                                pending_user.previous_fragment = current.text;
                                                pending_user.expires_at = current.expires_at;
                                            }
                                            if let Some(prev) = active_brain_task.take() {
                                                prev.abort();
                                            }
                                            delegation_generation =
                                                delegation_generation.wrapping_add(1);
                                            let gen_id = delegation_generation;
                                            let started_epoch =
                                                interrupt_epoch.load(Ordering::Acquire);

                                            push_unique_history_message(
                                                &mut brain_history,
                                                "user",
                                                &user_request,
                                            );
                                            let input_items: Vec<Value> =
                                                brain_history.iter().cloned().collect();
                                            active_delegation = Some(ActiveDelegation {
                                                delegation_id: del_id.clone(),
                                                local,
                                                initial_timer_focus,
                                                raw_request: user_request,
                                                request_norm: req_norm,
                                                asr_norm,
                                                is_recovery: false,
                                                ga_delegated: ga_offset_ms.is_some(),
                                                endpoint: None,
                                                round: 0,
                                                pending_calls: HashMap::new(),
                                                brain_input: input_items.clone(),
                                            });
                                            pending_batch_ids.lock().unwrap().clear();

                                            let client = Arc::clone(&brain_client);
                                            let tx = brain_tx.clone();
                                            active_brain_task = Some(tokio::spawn(async move {
                                                let result = if disputed {
                                                    client.remote_step(&input_items).await
                                                } else {
                                                    first.run(&client, &input_items).await
                                                };
                                                let _ = tx
                                                    .send(BrainAsyncMsg::StepResult {
                                                        delegation_id: del_id,
                                                        generation: gen_id,
                                                        interrupt_epoch: started_epoch,
                                                        result,
                                                    })
                                                    .await;
                                            }));
                                        } else {
                                            let count = empty_delegation_requests
                                                .fetch_add(1, Ordering::Relaxed)
                                                + 1;
                                            log::warn!(
                                                event = "codex_delegation_empty_request",
                                                wire_type = ev_type,
                                                empty_count = count;
                                                "ChatGPT Live delegation arrived with empty request text"
                                            );
                                        }
                                    } else {
                                        log::warn!(
                                            event = "codex_delegation_unparsed",
                                            wire_type = ev_type;
                                            "ChatGPT Live delegation frame did not match client delegation schema"
                                        );
                                    }
                                }
                                "session.commentary.appended"
                                | "session.instructions.appended"
                                | "delegation.context.appended"
                                | "session.context.appended" => {
                                    log::debug!(
                                        event = "codex_context_appended",
                                        wire_type = ev_type;
                                        "ChatGPT Live acknowledged appended backend context"
                                    );
                                }
                                "session.usage.updated" => {
                                    let seconds_f = parsed
                                        .get("usage")
                                        .and_then(|u| u.get("seconds"))
                                        .and_then(Value::as_f64)
                                        .filter(|v| v.is_finite() && *v > 0.0)
                                        .unwrap_or(0.0);
                                    let millis = (seconds_f * 1000.0).round() as u64;
                                    if millis > 0 {
                                        usage_seconds_reported.fetch_max(millis, Ordering::AcqRel);
                                    }
                                    log::debug!(
                                        event = "codex_usage_updated",
                                        seconds = seconds_f;
                                        "ChatGPT Live session usage updated"
                                    );
                                }
                                "error" => {
                                    let code = parsed
                                        .get("error")
                                        .and_then(|e| e.get("code"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("");
                                    if code != "context_injection_incomplete" {
                                        let msg = parsed
                                            .get("error")
                                            .and_then(|e| e.get("message"))
                                            .and_then(Value::as_str)
                                            .unwrap_or("ChatGPT Live session error");
                                        if matches!(
                                            send_control_event(
                                                &event_tx,
                                                interrupt_epoch.load(Ordering::Acquire),
                                                VoiceEvent::Error(msg.to_string()),
                                                &interrupt_epoch,
                                                &closed,
                                                &wake_notify,
                                            )
                                            .await,
                                            ControlSendOutcome::Closed
                                        ) {
                                            break 'pump;
                                        }
                                    }
                                }
                                "session.closed" => {
                                    break 'pump;
                                }
                                other => {
                                    if other.contains("delegat")
                                        || other.contains("handoff")
                                        || other.contains("tool")
                                        || other.contains("function")
                                    {
                                        log::info!(
                                            event = "codex_dc_unhandled",
                                            wire_type = other;
                                            "unhandled ChatGPT Live delegation/tool wire event"
                                        );
                                    }
                                }
                            }
                        }
                    }
                    RtcEvent::MediaData(md) => {
                        if md.params.spec().codec == Codec::Opus
                            && let Ok(n_samples) =
                                decoder.decode_s16(&md.data, OPUS_DECODE_MAX_SAMPLES_24K, &mut dec_samples)
                            && n_samples > 0
                        {
                            let frame_kind =
                                assistant_stream.silence_gate.classify(&dec_samples[..n_samples]);
                            if frame_kind == DownlinkFrameKind::Silent {
                                continue;
                            }
                            last_downlink_audio_at = Some(Instant::now());
                            // Capture epoch BEFORE checking downlink_gate (paired with interrupt()'s
                            // store(gate, Release) -> fetch_add(epoch, AcqRel)) so stale RTP can
                            // never be stamped with a post-interrupt epoch.
                            let ev_epoch = interrupt_epoch.load(Ordering::Acquire);
                            if turn_complete_emitted_since_last_user
                                || (after_silent_action.is_some() && !can_hold_followup)
                            {
                                // Decode to keep Opus synchronized but never carry the tail
                                // into the next request's recognition buffer.
                                assistant_stream.silence_gate.reset();
                                continue;
                            }
                            if DownlinkGateState::from_u8(downlink_gate.load(Ordering::Acquire))
                                != DownlinkGateState::Open
                            {
                                // Opus decoder state stayed synchronized above; discard stale
                                // post-interrupt downlink PCM so we never re-enter Speaking.
                                continue;
                            }
                            let packet = &dec_samples[..n_samples];
                            let introduction = match &mut assistant_stream.lead_in {
                                Some(lead_in) if !suppress_undelegated_downlink => {
                                    let heard = lead_in.hear(packet, Instant::now());
                                    if heard.is_none() {
                                        continue; // Only noise so far. The words are on their way.
                                    }
                                    heard
                                }
                                _ => None,
                            };
                            let packet = introduction.as_deref().unwrap_or(packet);
                            if !assistant_turn_closed_since_user && !can_hold_followup {
                                let now = Instant::now();
                                assistant_turn_open = true;
                                assistant_stream.audio_at = Some(now);
                                if !suppress_undelegated_downlink
                                    && active_delegation.is_none()
                                    && !delegated_last_user_turn
                                {
                                    let started = *direct_output_started_at.get_or_insert(now);
                                    if pending_user.streaming() {
                                        let cap = started + Duration::from_millis(1_100);
                                        direct_input_finalize_at.get_or_insert_with(|| {
                                            (now + DIRECT_INPUT_FINALIZE_WAIT).min(cap)
                                        });
                                    }
                                }
                            }
                            if suppress_undelegated_downlink {
                                suppressed_direct_audio_in_turn = true;
                            } else {
                                assistant_stream.awaiting_audio_since = None;
                                let mut pcm_bytes = Vec::with_capacity(packet.len() * 2);
                                for &s in packet {
                                    pcm_bytes.extend_from_slice(&s.to_le_bytes());
                                }
                                if let Some(held) = &mut after_silent_action {
                                    held.hold(VoiceEvent::AudioPcm24k(pcm_bytes));
                                    continue;
                                }
                                // Non-blocking audio send prevents WebRTC pump/cmd_rx backpressure deadlock.
                                match event_tx.try_send((
                                    ev_epoch,
                                    VoiceEvent::AudioPcm24k(pcm_bytes),
                                )) {
                                    Ok(()) => {
                                        if let Some(due) = playout.as_mut().and_then(|p| p.packet(Instant::now())) {
                                            pending_turn_complete_at = Some(due);
                                        }
                                    }
                                    Err(mpsc::error::TrySendError::Full(_)) => {}
                                    Err(mpsc::error::TrySendError::Closed(_)) => break 'pump,
                                }
                            }
                        }
                    }
                    _ => {}
                },
                Err(e) => {
                    let _ = event_tx.try_send((
                        interrupt_epoch.load(Ordering::Acquire),
                        VoiceEvent::Error(format!("WebRTC poll error: {e}")),
                    ));
                    break 'pump;
                }
            }
        };

        let now = Instant::now();
        // Finalize streamed direct user speech well inside the bridge's recognition window
        // when GA `/live/sessions` starts a direct spoken reply without emitting `turn.done(user)`.
        let mut direct_input_finalize_wake = None;
        if let Some(due) = direct_input_finalize_at {
            if !pending_user.streaming()
                || delegated_last_user_turn
                || active_delegation.is_some()
                || suppress_undelegated_downlink
                || turn_complete_emitted_since_last_user
            {
                direct_input_finalize_at = None;
            } else if now >= due
                && last_seen_interrupt_epoch == interrupt_epoch.load(Ordering::Acquire)
            {
                direct_input_finalize_at = None;
                direct_output_started_at = None;
                input_time.seal_delegated();
                if let Some(text) = pending_user.finish(None).map(str::to_owned) {
                    word_game.observe(&text);
                    sound_focus.observe(&text);
                    emitted_input_complete_for_turn = true;
                    last_delegated_user_norm = normalize_utterance_key(&text);
                    last_delegated_asr_norm.clear();
                    last_delegated_at = Some(now);
                    last_delegated_was_recovery = false;
                    delegated_turn_saw_user_done = false;
                    log::debug!(event = "codex_direct_stream_finalized";
                        "Finalized streamed direct recognition before bridge deadline");
                    if matches!(
                        send_control_event(
                            &event_tx,
                            last_seen_interrupt_epoch,
                            VoiceEvent::InputTranscriptComplete(Some(text)),
                            &interrupt_epoch,
                            &closed,
                            &wake_notify,
                        )
                        .await,
                        ControlSendOutcome::Closed
                    ) {
                        break 'pump;
                    }
                }
            } else {
                direct_input_finalize_wake = Some(due);
            }
        }
        // Drain ordered ASR and delegation frames before deciding a timed release.
        if let Some(held) = after_silent_action.take_if(|held| {
            (pending_user.finalized || held.release_deadline().is_some_and(|at| now >= at))
                && last_seen_interrupt_epoch == interrupt_epoch.load(Ordering::Acquire)
        }) {
            let ga_quiet_closed = held.is_ga_quiet_closed(now);
            recent_assistant_transcript.clear();
            for event in held.events {
                if let VoiceEvent::OutputTranscript(delta) = &event {
                    append_bounded_transcript(
                        &mut recent_assistant_transcript, delta, MAX_TRANSCRIPT_WINDOW_CHARS,
                    );
                    match send_control_event(
                        &event_tx, last_seen_interrupt_epoch, event,
                        &interrupt_epoch, &closed, &wake_notify,
                    ).await {
                        ControlSendOutcome::Sent => {}
                        ControlSendOutcome::Closed => break 'pump,
                        ControlSendOutcome::DroppedStale => continue 'pump,
                    }
                } else if let Err(mpsc::error::TrySendError::Closed(_)) =
                    event_tx.try_send((last_seen_interrupt_epoch, event))
                {
                    break 'pump;
                }
            }
            if let Some(at) = held.closed_at {
                assistant_turn_open = false;
                assistant_turn_closed_since_user = true;
                pending_user.answered_stream = pending_user.streaming();
                last_assistant_transcript = std::mem::take(&mut recent_assistant_transcript);
                push_unique_history_message(&mut brain_history, "assistant", &last_assistant_transcript);
                pending_turn_complete_at = Some(at + ASSISTANT_TURN_DONE_DEFER);
            } else if ga_quiet_closed {
                assistant_turn_open = false;
                assistant_turn_closed_since_user = true;
                pending_user.answered_stream = pending_user.streaming();
                last_assistant_transcript = std::mem::take(&mut recent_assistant_transcript);
                push_unique_history_message(&mut brain_history, "assistant", &last_assistant_transcript);
                pending_turn_complete_at = Some(now);
            } else {
                assistant_turn_open = true;
                assistant_stream.caption_at = held.last_event_at;
                assistant_stream.audio_at = held.has_audio.then_some(held.last_event_at).flatten();
                if pending_user.streaming() {
                    direct_input_finalize_at = Some(now);
                }
            }
            log::debug!(event = "codex_silent_followup_released", finalized = pending_user.finalized, ga_quiet_closed;
                "Released a direct reply following a silent action");
        }
        // A direct answer has no outgoing commentary to reopen the gate. Recheck
        // after trailing RTP quiets, even if the old turn never sends its close.
        let mut direct_reply_wake = None;
        if let Some(deadline) = direct_reply_deadline {
            let quiet_anchor = match (last_downlink_audio_at, fresh_user_after_interrupt_at) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            let quiet_at = quiet_anchor.map_or(deadline, |at| at + INTERRUPTED_AUDIO_QUIET);
            let due = quiet_at.min(deadline);
            if downlink_gate.load(Ordering::Acquire) != DownlinkGateState::DiscardingInterruptedResponse as u8
                || pending_speak_after_muted_turn.is_some()
            {
                direct_reply_deadline = None;
                fresh_user_after_interrupt_at = None;
                discarded_output_for_fresh_user = false;
            } else if now >= due && last_seen_interrupt_epoch == interrupt_epoch.load(Ordering::Acquire) {
                downlink_gate.store(DownlinkGateState::Open as u8, Ordering::Release);
                direct_reply_deadline = None;
                fresh_user_after_interrupt_at = None;
                let had_discarded = std::mem::take(&mut discarded_output_for_fresh_user);
                if had_discarded
                    && !revoked_local_endpoint_in_turn
                    && suppress_undelegated_downlink
                    && !assistant_turn_open
                    && active_delegation.is_none()
                    && !delegated_last_user_turn
                    && pending_user.streaming()
                    && pending_user.endpoint.is_none()
                {
                    // Muted captions arrived and were discarded while the gate was closing the
                    // interrupted response; arm a bounded recovery fallback if nothing follows.
                    if pending_user_recovery_at.is_none() {
                        pending_user_recovery_at = Some(now + Duration::from_millis(600));
                        barge_in_muted_recovery_armed = true;
                    }
                }
            } else {
                direct_reply_wake = Some(due);
            }
        }
        // GA `/live/sessions` (`gpt-live-1.2-codex`) is stream-native and omits `turn.done`.
        // Keep conversational pause tolerance unless this is a voiced Sound Pack lead-in.
        let mut assistant_stream_quiet_wake = None;
        if assistant_turn_open && pending_turn_complete_at.is_none() {
            if let Some(due) = assistant_stream.quiet_deadline() {
                if now >= due
                    && last_seen_interrupt_epoch == interrupt_epoch.load(Ordering::Acquire)
                {
                    if let Some(lead_in) = assistant_stream.lead_in.as_ref() {
                        if let Some(at) = assistant_stream.audio_at {
                            log::info!(
                                event = "codex_sound_lead_in_quiet_close",
                                since_audio_ms = now.saturating_duration_since(at).as_millis() as u64;
                                "Closed Sound Pack lead-in after downlink quiet"
                            );
                        } else if let Some((dropped_packets, peak_dbfs)) = lead_in.silent_drop_stats() {
                            log::warn!(
                                event = "codex_sound_lead_in_silent",
                                dropped_packets = dropped_packets,
                                peak_dbfs = peak_dbfs as f64;
                                "Sound Pack lead-in closed without audible speech"
                            );
                        }
                    }
                    assistant_turn_open = false;
                    assistant_stream = AssistantStream::default();
                    direct_output_started_at = None;
                    direct_input_finalize_at = None;
                    emitted_input_speech_ended_for_turn = false;
                    let gate = DownlinkGateState::from_u8(downlink_gate.load(Ordering::Acquire));
                    if gate != DownlinkGateState::Open {
                        recent_assistant_transcript.clear();
                        if gate == DownlinkGateState::DiscardingInterruptedResponse {
                            let resume = saw_fresh_user_since_interrupt
                                && !turn_complete_emitted_since_last_user;
                            assistant_turn_closed_since_user = !resume;
                            if resume {
                                downlink_gate.store(DownlinkGateState::Open as u8, Ordering::Release);
                                if let Some((wire_del_id, spoken, _)) =
                                    pending_speak_after_muted_turn.take()
                                {
                                    suppress_undelegated_downlink = false;
                                    suppressed_direct_audio_in_turn = false;
                                    pending_turn_complete_at = None;
                                    playout = append_speech(
                                        &mut rtc,
                                        events_channel_id,
                                        wire_del_id.as_deref(),
                                        last_vendor_delegation_id.as_deref(),
                                        &spoken,
                                        &mut assistant_stream,
                                    );
                                    if playout.is_none() && !turn_complete_emitted_since_last_user
                                        && active_delegation.is_none()
                                    {
                                        if wire_del_id.is_none()
                                            && last_vendor_delegation_id.is_none()
                                            && matches!(
                                                send_control_event(
                                                    &event_tx,
                                                    last_seen_interrupt_epoch,
                                                    VoiceEvent::Error(
                                                        "ChatGPT Live GA session had no delegation channel to speak reply"
                                                            .into(),
                                                    ),
                                                    &interrupt_epoch,
                                                    &closed,
                                                    &wake_notify,
                                                )
                                                .await,
                                                ControlSendOutcome::Closed
                                            )
                                        {
                                            break 'pump;
                                        }
                                        pending_turn_complete_at = Some(now);
                                    }
                                    continue 'pump;
                                }
                            } else {
                                downlink_gate.store(
                                    DownlinkGateState::AwaitingFreshResponse as u8,
                                    Ordering::Release,
                                );
                            }
                        }
                    } else {
                        assistant_turn_closed_since_user = true;
                        let assistant_text = recent_assistant_transcript.trim().to_string();
                        recent_assistant_transcript.clear();
                        if !assistant_text.is_empty() {
                            last_assistant_transcript = assistant_text.clone();
                        }
                        if let Some((wire_del_id, spoken, _)) =
                            pending_speak_after_muted_turn.take()
                        {
                            assistant_turn_closed_since_user = false;
                            suppress_undelegated_downlink = false;
                            suppressed_direct_audio_in_turn = false;
                            pending_turn_complete_at = None;
                            playout = append_speech(
                                &mut rtc,
                                events_channel_id,
                                wire_del_id.as_deref(),
                                last_vendor_delegation_id.as_deref(),
                                &spoken,
                                &mut assistant_stream,
                            );
                            if playout.is_none() && !turn_complete_emitted_since_last_user
                                && active_delegation.is_none()
                            {
                                if wire_del_id.is_none()
                                    && last_vendor_delegation_id.is_none()
                                    && matches!(
                                        send_control_event(
                                            &event_tx,
                                            last_seen_interrupt_epoch,
                                            VoiceEvent::Error(
                                                "ChatGPT Live GA session had no delegation channel to speak reply"
                                                    .into(),
                                            ),
                                            &interrupt_epoch,
                                            &closed,
                                            &wake_notify,
                                        )
                                        .await,
                                        ControlSendOutcome::Closed
                                    )
                                {
                                    break 'pump;
                                }
                                pending_turn_complete_at = Some(now);
                            }
                            continue 'pump;
                        } else if active_delegation.is_none() {
                            let was_muted_direct = suppress_undelegated_downlink;
                            if was_muted_direct
                                && !delegated_last_user_turn
                                && pending_user.streaming()
                            {
                                // GA never sends `turn.done(user)`, so finalize the muted
                                // request here so `should_recover` runs instead of dropping it.
                                let _ = pending_user.finish(None);
                            } else if !was_muted_direct
                                && !delegated_last_user_turn
                                && pending_user.streaming()
                            {
                                pending_user.answered_stream = true;
                            }
                            if pending_user_recovery_at.is_none() {
                                suppress_undelegated_downlink = false;
                                suppressed_direct_audio_in_turn = false;
                            }
                            if !was_muted_direct && !assistant_text.is_empty() {
                                push_unique_history_message(
                                    &mut brain_history,
                                    "assistant",
                                    &assistant_text,
                                );
                            }
                            if !turn_complete_emitted_since_last_user
                                && pending_user_recovery_at.is_none()
                            {
                                // Already waited the full quiet tail; emit TurnComplete now.
                                pending_turn_complete_at = Some(now);
                            }
                        }
                    }
                } else if now < due {
                    assistant_stream_quiet_wake = Some(due);
                }
            }
        }
        let mut awaiting_commentary_wake = None;
        if let Some(sent_at) = assistant_stream.awaiting_audio_since {
            let due = sent_at + POST_EOS_RESPONSE_TIMEOUT;
            if now >= due && last_seen_interrupt_epoch == interrupt_epoch.load(Ordering::Acquire) {
                assistant_turn_open = false;
                assistant_stream = AssistantStream::default();
                if active_delegation.is_none()
                    && !turn_complete_emitted_since_last_user
                    && pending_turn_complete_at.is_none()
                {
                    pending_turn_complete_at = Some(now);
                }
            } else if now < due {
                awaiting_commentary_wake = Some(due);
            }
        }
        if let Some((_, _, deadline)) = pending_speak_after_muted_turn
            && now >= deadline
            && last_seen_interrupt_epoch == interrupt_epoch.load(Ordering::Acquire)
            && let Some((wire_del_id, spoken, _)) = pending_speak_after_muted_turn.take()
        {
            let forced_over_open_muted_turn = assistant_turn_open
                || suppressed_direct_audio_in_turn
                || downlink_gate.load(Ordering::Acquire)
                    == DownlinkGateState::DiscardingInterruptedResponse as u8;
            downlink_gate.store(DownlinkGateState::Open as u8, Ordering::Release);
            assistant_turn_open = false;
            assistant_turn_closed_since_user = false;
            suppress_undelegated_downlink = false;
            suppressed_direct_audio_in_turn = false;
            recent_assistant_transcript.clear();
            assistant_stream = AssistantStream::default();
            pending_turn_complete_at = None;
            playout = append_speech(
                &mut rtc,
                events_channel_id,
                wire_del_id.as_deref(),
                last_vendor_delegation_id.as_deref(),
                &spoken,
                &mut assistant_stream,
            );
            // If an old muted direct reply was still transmitting past the 1.5 s fallback wait,
            // fall back to the conversational quiet close so stale voiced Opus packets cannot
            // trip the 300 ms Sound Pack lead-in close before the new lead-in TTS begins.
            if forced_over_open_muted_turn {
                assistant_stream.lead_in = None;
            }
            if playout.is_none() && !turn_complete_emitted_since_last_user && active_delegation.is_none() {
                if wire_del_id.is_none() && last_vendor_delegation_id.is_none() {
                    if matches!(
                        send_control_event(
                            &event_tx,
                            last_seen_interrupt_epoch,
                            VoiceEvent::Error(
                                "ChatGPT Live GA session had no delegation channel to speak reply"
                                    .into(),
                            ),
                            &interrupt_epoch,
                            &closed,
                            &wake_notify,
                        )
                        .await,
                        ControlSendOutcome::Closed
                    ) {
                        break 'pump;
                    }
                }
                pending_turn_complete_at = Some(now);
            }
            // Writing to str0m queues SCTP data. Drain it before waiting on the
            // timeout computed before the write, even with a paused microphone.
            continue 'pump;
        }
        let launch_recovery_now = pending_user_recovery_at.is_some_and(|due| now >= due)
            && active_delegation.is_none()
            && !delegated_last_user_turn;
        if launch_recovery_now {
            pending_user_recovery_at = None;
            let was_barge_in_muted_fallback = barge_in_muted_recovery_armed;
            barge_in_muted_recovery_armed = false;
            // A microphone endpoint is revocable. Check it after the correction
            // window, while the capture fence can still reject resumed speech.
            let endpoint = pending_user.endpoint.take();
            let local_read = endpoint.is_some();
            if let Some(authorize) = &endpoint {
                if !pending_user.streaming()
                    || !local_lookup(&pending_user.text)
                    || word_game.protects(&pending_user.text)
                    || (assistant_turn_open && !suppress_undelegated_downlink)
                    || pending_turn_complete_at.is_some()
                    || turn_complete_emitted_since_last_user
                    || last_seen_interrupt_epoch != interrupt_epoch.load(Ordering::Acquire)
                {
                    revoked_local_endpoint_in_turn = true;
                    continue 'pump;
                }
                let mut sent = false;
                let allowed = authorize(&mut || {
                    sent = event_tx
                        .try_send((last_seen_interrupt_epoch, VoiceEvent::InputLocalLookup))
                        .is_ok();
                    Ok(())
                });
                if !sent || !matches!(allowed, Ok(true)) {
                    revoked_local_endpoint_in_turn = true;
                    continue 'pump;
                }
            }
            pending_turn_complete_at = None;
            let ga_barge_in_fallback = was_barge_in_muted_fallback
                && !local_read
                && !pending_user.finalized
                && pending_user.streaming()
                && suppress_undelegated_downlink;
            if ga_barge_in_fallback {
                let _ = pending_user.finish(None);
            }
            let verified = pending_user.explicit_final || local_read;
            let user_req = if local_read {
                // Until the result settles, a new delta can still extend these words.
                pending_user.text.clone()
            } else {
                pending_user.take_final()
            };
            let recent_sound_active =
                last_sounds_tool_at.is_some_and(|at| at.elapsed() < SOUND_FOLLOWUP_WINDOW);
            if brain_client.has_tools()
                && !user_req.is_empty()
                && !word_game.protects(&user_req)
                && ((verified && local_lookup(&user_req))
                    || should_recover_missed_delegation_with_context(
                        &user_req,
                        &last_assistant_transcript,
                        recent_sound_active,
                    ))
            {
                if ga_barge_in_fallback && !emitted_input_complete_for_turn {
                    if !emitted_input_speech_ended_for_turn {
                        emitted_input_speech_ended_for_turn = true;
                        if matches!(
                            send_control_event(
                                &event_tx,
                                last_seen_interrupt_epoch,
                                VoiceEvent::InputSpeechEnded,
                                &interrupt_epoch,
                                &closed,
                                &wake_notify,
                            )
                            .await,
                            ControlSendOutcome::Closed
                        ) {
                            break 'pump;
                        }
                    }
                    emitted_input_complete_for_turn = true;
                    if matches!(
                        send_control_event(
                            &event_tx,
                            last_seen_interrupt_epoch,
                            VoiceEvent::InputTranscriptComplete(Some(user_req.clone())),
                            &interrupt_epoch,
                            &closed,
                            &wake_notify,
                        )
                        .await,
                        ControlSendOutcome::Closed
                    ) {
                        break 'pump;
                    }
                }
                let req_norm = normalize_utterance_key(&user_req);
                delegated_last_user_turn = true;
                last_delegated_user_norm = req_norm.clone();
                last_delegated_asr_norm = req_norm.clone();
                last_delegated_at = Some(Instant::now());
                pending_receipt = None;
                last_delegated_was_recovery = true;
                delegated_turn_saw_user_done = !local_read;
                log::info!(
                    event = "codex_delegation_recovered",
                    trigger = if local_read { "local_endpoint" } else { "user_turn_parallel" },
                    user_chars = user_req.chars().count() as u64;
                    "Starting an eligible request before a native handoff"
                );
                if let Some(prev) = active_brain_task.take() {
                    prev.abort();
                }
                delegation_generation = delegation_generation.wrapping_add(1);
                let gen_id = delegation_generation;
                let started_epoch = interrupt_epoch.load(Ordering::Acquire);
                push_unique_history_message(&mut brain_history, "user", &user_req);
                let mut input_items: Vec<Value> = brain_history.iter().cloned().collect();
                input_items.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": RECOVERY_BRAIN_NOTE}],
                }));
                let initial_timer_focus = timer_focus.clone();
                let (local, first) = local_reply::LocalHandoff::begin(
                    &mut timer_focus,
                    &brain_client.tools_json,
                    verified.then_some(user_req.as_str()),
                );
                let first = first.with_sound(
                    &mut sound_focus,
                    verified.then_some(user_req.as_str()),
                    &brain_client.tools_json,
                );
                active_delegation = Some(ActiveDelegation {
                    delegation_id: String::new(),
                    local,
                    initial_timer_focus,
                    raw_request: user_req.clone(),
                    request_norm: req_norm.clone(),
                    asr_norm: req_norm,
                    is_recovery: true,
                    ga_delegated: false,
                    endpoint,
                    round: 0,
                    pending_calls: HashMap::new(),
                    brain_input: input_items.clone(),
                });
                pending_batch_ids.lock().unwrap().clear();
                let client = Arc::clone(&brain_client);
                let tx = brain_tx.clone();
                active_brain_task = Some(tokio::spawn(async move {
                    let result = first.run(&client, &input_items).await;
                    let _ = tx
                        .send(BrainAsyncMsg::StepResult {
                            delegation_id: String::new(),
                            generation: gen_id,
                            interrupt_epoch: started_epoch,
                            result,
                        })
                        .await;
                }));
            } else {
                // Recovery window expired mid-defer (e.g. 90 s post-sound window ticked past):
                // release downlink mute immediately and ONLY arm TurnComplete if the direct
                // assistant reply already closed (never prematurely before TTFA or mid-speech).
                suppress_undelegated_downlink = false;
                suppressed_direct_audio_in_turn = false;
                if assistant_turn_closed_since_user
                    && !assistant_turn_open
                    && !turn_complete_emitted_since_last_user
                {
                    pending_turn_complete_at = Some(Instant::now() + ASSISTANT_TURN_DONE_DEFER);
                }
            }
        }

        if let Some(due_at) = pending_turn_complete_at
            && now >= due_at
            && !assistant_turn_open
        {
            pending_turn_complete_at = None;
            pending_user_recovery_at = None;
            if active_delegation.is_none() {
                // Keep ASR through the late-delegation hold, then retire it even on a direct reply.
                let answered = (pending_user.streaming() && pending_user.answered_stream)
                    .then(|| std::mem::take(&mut pending_user.text));
                let explicit_final = pending_user.explicit_final;
                let user_req = pending_user.take_final();
                let recent_sound_active =
                    last_sounds_tool_at.is_some_and(|at| at.elapsed() < SOUND_FOLLOWUP_WINDOW);
                let should_recover = brain_client.has_tools()
                    && !delegated_last_user_turn
                    && !user_req.is_empty()
                    && !word_game.protects(&user_req)
                    && should_recover_missed_delegation_with_context(
                        &user_req,
                        &last_assistant_transcript,
                        recent_sound_active,
                    );
                if should_recover {
                    let req_norm = normalize_utterance_key(&user_req);
                    delegated_last_user_turn = true;
                    last_delegated_user_norm = req_norm.clone();
                    last_delegated_asr_norm = req_norm.clone();
                    last_delegated_at = Some(Instant::now());
                    pending_receipt = None;
                    last_delegated_was_recovery = true;
                    delegated_turn_saw_user_done = true;
                    log::info!(
                        event = "codex_delegation_recovered",
                        trigger = "assistant_turn_done",
                        user_chars = user_req.chars().count() as u64,
                        assistant_chars = last_assistant_transcript.chars().count() as u64;
                        "ChatGPT Live skipped delegation on a Quack tool/sound request; running client recovery"
                    );
                    if let Some(prev) = active_brain_task.take() {
                        prev.abort();
                    }
                    delegation_generation = delegation_generation.wrapping_add(1);
                    let gen_id = delegation_generation;
                    let started_epoch = interrupt_epoch.load(Ordering::Acquire);
                    push_unique_history_message(&mut brain_history, "user", &user_req);
                    let mut input_items: Vec<Value> = brain_history.iter().cloned().collect();
                    input_items.push(json!({
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": RECOVERY_BRAIN_NOTE}],
                    }));
                    let initial_timer_focus = timer_focus.clone();
                    let (local, first) = local_reply::LocalHandoff::begin(
                        &mut timer_focus, &brain_client.tools_json, explicit_final.then_some(user_req.as_str()),
                    );
                    let first = first.with_sound(&mut sound_focus, explicit_final.then_some(user_req.as_str()), &brain_client.tools_json);
                    if !emitted_input_complete_for_turn {
                        if !emitted_input_speech_ended_for_turn {
                            emitted_input_speech_ended_for_turn = true;
                            if matches!(
                                send_control_event(
                                    &event_tx,
                                    last_seen_interrupt_epoch,
                                    VoiceEvent::InputSpeechEnded,
                                    &interrupt_epoch,
                                    &closed,
                                    &wake_notify,
                                )
                                .await,
                                ControlSendOutcome::Closed
                            ) {
                                break 'pump;
                            }
                        }
                        emitted_input_complete_for_turn = true;
                        if matches!(
                            send_control_event(
                                &event_tx,
                                last_seen_interrupt_epoch,
                                VoiceEvent::InputTranscriptComplete(Some(user_req.clone())),
                                &interrupt_epoch,
                                &closed,
                                &wake_notify,
                            )
                            .await,
                            ControlSendOutcome::Closed
                        ) {
                            break 'pump;
                        }
                    }
                    active_delegation = Some(ActiveDelegation {
                        delegation_id: String::new(),
                        local,
                        initial_timer_focus,
                        raw_request: user_req,
                        request_norm: req_norm.clone(),
                        asr_norm: req_norm,
                        is_recovery: true,
                        ga_delegated: false,
                        endpoint: None,
                        round: 0,
                        pending_calls: HashMap::new(),
                        brain_input: input_items.clone(),
                    });
                    pending_batch_ids.lock().unwrap().clear();
                    let client = Arc::clone(&brain_client);
                    let tx = brain_tx.clone();
                    active_brain_task = Some(tokio::spawn(async move {
                        let result = first.run(&client, &input_items).await;
                        let _ = tx
                            .send(BrainAsyncMsg::StepResult {
                                delegation_id: String::new(),
                                generation: gen_id,
                                interrupt_epoch: started_epoch,
                                result,
                            })
                            .await;
                    }));
                } else {
                    if let Some(text) = answered {
                        // A complete direct response closes this ASR only after
                        // the late-handoff hold. The bridge still filters room
                        // noise and self-echo. No speech-end timestamp is invented.
                        word_game.observe(&text);
                        sound_focus.observe(&text);
                        emitted_input_complete_for_turn = true;
                        last_delegated_user_norm = normalize_utterance_key(&text);
                        last_delegated_asr_norm.clear();
                        last_delegated_at = Some(Instant::now());
                        last_delegated_was_recovery = false;
                        delegated_turn_saw_user_done = false;
                        log::debug!(event = "codex_direct_stream_closed";
                            "Direct response closed streamed recognition");
                        if matches!(
                            send_control_event(
                                &event_tx,
                                last_seen_interrupt_epoch,
                                VoiceEvent::InputTranscriptComplete(Some(text)),
                                &interrupt_epoch,
                                &closed,
                                &wake_notify,
                            ).await,
                            ControlSendOutcome::Closed
                        ) {
                            break 'pump;
                        }
                    }
                    playout = None;
                    assistant_stream.clear_commentary();
                    turn_complete_emitted_since_last_user = true;
                    if matches!(
                        send_control_event(
                            &event_tx,
                            interrupt_epoch.load(Ordering::Acquire),
                            VoiceEvent::TurnComplete,
                            &interrupt_epoch,
                            &closed,
                            &wake_notify,
                        )
                        .await,
                        ControlSendOutcome::Closed
                    ) {
                        break 'pump;
                    }
                }
            }
        }

        let mut wake_at = direct_reply_wake.map_or(next_timeout, |due| due.min(next_timeout));
        if let Some(due) = direct_input_finalize_wake {
            wake_at = wake_at.min(due);
        }
        if let Some(due) = assistant_stream_quiet_wake {
            wake_at = wake_at.min(due);
        }
        if let Some(due) = awaiting_commentary_wake {
            wake_at = wake_at.min(due);
        }
        if let Some(held) = &after_silent_action
            && let Some(due) = held.release_deadline().or_else(|| {
                pending_user.expires_at.filter(|_| !assistant_turn_open && pending_turn_complete_at.is_none())
            })
        {
            wake_at = wake_at.min(due);
        }
        if let Some(due) = pending_turn_complete_at
            && !assistant_turn_open
        {
            wake_at = wake_at.min(due);
        }
        if let Some(due) = pending_user_recovery_at
            && active_delegation.is_none()
            && !delegated_last_user_turn
        {
            wake_at = wake_at.min(due);
        }
        if let Some((_, _, due)) = pending_speak_after_muted_turn {
            wake_at = wake_at.min(due);
        }
        let wake_fut = wake_notify.notified();
        tokio::pin!(wake_fut);
        wake_fut.as_mut().enable();
        if closed.load(Ordering::Acquire) {
            send_dc_json(&mut rtc, events_channel_id, json!({ "type": "session.close" }));
            for _ in 0..8 {
                match rtc.poll_output() {
                    Ok(Output::Transmit(tx)) => {
                        let _ = udp.send_to(&tx.contents, tx.destination).await;
                    }
                    _ => break,
                }
            }
            break 'pump;
        }
        let wait = wake_at.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            if Instant::now() >= next_timeout
                && rtc.handle_input(Input::Timeout(Instant::now())).is_err()
            {
                break 'pump;
            }
            continue;
        }

        let mut settled_reply: Option<(Option<String>, Commentary)> = None;
        let mut media_complete = None;
        tokio::select! {
            biased;
            _ = &mut wake_fut => {
                // Re-check `closed` at top of `'pump` loop without missing notifications.
                continue;
            }
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else {
                    break 'pump;
                };
                match cmd {
                    PumpCommand::LocalEndpoint(epoch, authorize) => {
                        // On GA `/live/sessions`, Turn 1 has no server `delegation_id` yet so
                        // `session.commentary.append` cannot speak a pre-delegation local lookup
                        // until `session.delegation.created` arrives (even if `session.started`
                        // omitted `session.model`). Letting Turn 1 wait for native delegation
                        // avoids burning the bridge's recognition budget while Turn 2+ reuses
                        // `last_vendor_delegation_id`.
                        let ga_awaiting_first_delegation = last_vendor_delegation_id.is_none();
                        if epoch == last_seen_interrupt_epoch
                            && !ga_awaiting_first_delegation
                            && pending_user.streaming() && local_lookup(&pending_user.text)
                            && active_delegation.is_none() && !delegated_last_user_turn
                            && !turn_complete_emitted_since_last_user
                            && pending_user_recovery_at.is_none()
                            && let Some(at) = pending_user.last_word_at
                        {
                            pending_user.endpoint = Some(authorize);
                            pending_user_recovery_at = Some(at + Duration::from_millis(
                                crate::voice::spoken::REVISION_WAIT_MS,
                            ));
                        }
                    }
                    PumpCommand::SendPcm16(bytes) => {
                        uplink_pcm_buf.extend_from_slice(&bytes);
                        while uplink_pcm_buf.len() >= OPUS_UPLINK_FRAME_BYTES_16K {
                            let frame_bytes: Vec<u8> =
                                uplink_pcm_buf.drain(..OPUS_UPLINK_FRAME_BYTES_16K).collect();
                            let mut samples = [0i16; OPUS_UPLINK_FRAME_SAMPLES_16K];
                            for (i, ch) in frame_bytes.chunks_exact(2).enumerate() {
                                samples[i] = i16::from_le_bytes([ch[0], ch[1]]);
                            }
                            if let Ok(encoded_len) = encoder.encode_s16(
                                &samples,
                                OPUS_UPLINK_FRAME_SAMPLES_16K,
                                &mut enc_packet,
                            ) && let Some(writer) = rtc.writer(audio_mid)
                            {
                                let opus_pt = writer
                                    .payload_params()
                                    .find(|p| p.spec().codec == Codec::Opus)
                                    .map(|p| p.pt());
                                if let Some(pt) = opus_pt {
                                    let at = Instant::now();
                                    let media_time = MediaTime::new(uplink_clock.next(at), Frequency::FORTY_EIGHT_KHZ);
                                    if let Err(err) = writer.write(
                                        pt,
                                        at,
                                        media_time,
                                        enc_packet[..encoded_len].to_vec(),
                                    ) {
                                        let count = uplink_rtp_write_errors
                                            .fetch_add(1, Ordering::Relaxed)
                                            + 1;
                                        if count <= 5 || count.is_multiple_of(50) {
                                            log::warn!(
                                                event = "codex_uplink_rtp_write_error",
                                                error_count = count,
                                                bytes = encoded_len as u64,
                                                error = err.to_string().as_str();
                                                "ChatGPT Live uplink Opus RTP write failed"
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                    PumpCommand::SendCommentary { delegation_id, speech } => {
                        // Explicit app speech can start without a microphone transcript.
                        after_silent_action = None;
                        turn_complete_emitted_since_last_user = false;
                        pending_speak_after_muted_turn = schedule_speech(
                            delegation_id,
                            speech,
                            suppress_undelegated_downlink && assistant_turn_open,
                            last_vendor_delegation_id.is_some(),
                        );
                    }
                    PumpCommand::SendInstructions(text) => {
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            push_unique_history_message(
                                &mut brain_history,
                                "user",
                                &format!("[Context] {trimmed}"),
                            );
                            let target_del = active_delegation
                                .as_ref()
                                .map(|a| a.delegation_id.as_str())
                                .filter(|s| !s.is_empty())
                                .or(last_vendor_delegation_id.as_deref());
                            if let Some(del_id) = target_del {
                                send_status_note(&mut rtc, events_channel_id, del_id, trimmed);
                            } else {
                                if pending_silent_context.len() >= 8 {
                                    pending_silent_context.pop_front();
                                }
                                pending_silent_context.push_back(trimmed.to_string());
                            }
                        }
                    }
                    PumpCommand::ToolResponses(responses) => {
                        let mut emit_turn_complete = false;
                        if let Some(ref mut active) = active_delegation {
                            for (call_id, name, resp_val) in responses {
                                if let Some((tool_name, slot)) = active.pending_calls.get_mut(&call_id) {
                                    *slot = Some(if (active.local.timer.is_some() || active.local.question.is_some())
                                        && (*tool_name != name || slot.is_some()) {
                                        let silent = crate::voice::is_silent_tool_response_payload(&resp_val)
                                            || slot.as_ref().is_some_and(crate::voice::is_silent_tool_response_payload);
                                        json!({"ok":false, "silent_ack":silent})
                                    } else {
                                        resp_val
                                    });
                                }
                            }
                            let all_answered = !active.pending_calls.is_empty()
                                && active
                                    .pending_calls
                                    .values()
                                    .all(|(_, v)| v.is_some());
                            if all_answered {
                                let answered: Vec<(String, String, Value)> = active
                                    .pending_calls
                                    .drain()
                                    .filter_map(|(id, (name, v))| v.map(|val| (id, name, val)))
                                    .collect();
                                pending_batch_ids.lock().unwrap().clear();
                                let reading = active.reading(&answered);
                                if let Some(authorize) = &active.endpoint
                                    && !delegated_turn_saw_user_done
                                    && (reading.is_none() || !matches!(authorize(&mut || Ok(())), Ok(true)))
                                {
                                    // A revoked or unavailable read cannot start a reasoning round.
                                    // Wait for the speaker's correction or a confirmed handoff.
                                    active_delegation = None;
                                    last_delegated_user_norm.clear();
                                    last_delegated_asr_norm.clear();
                                    last_delegated_at = None;
                                    last_delegated_was_recovery = false;
                                    delegated_last_user_turn = false;
                                    log::info!(event = "codex_local_lookup_deferred";
                                        "Waiting for confirmation after an unavailable or revoked reading");
                                    continue 'pump;
                                }
                                let mut started = answered.iter().filter_map(|(_, name, val)| {
                                    crate::voice::extract_sound_lead_in_response(name, val)
                                        .map(|_| &val["presentation"])
                                });
                                if let (Some(pres), None) = (started.next(), started.next()) {
                                    last_sounds_tool_at = Some(Instant::now());
                                    sound_focus.confirmed(pres);
                                }
                                match reply_plan(&answered) {
                                    ToolReplyPlan::Silent => {
                                        let settled_media =
                                            settled_input.settle(&answered, &active.asr_norm);
                                        if settled_media || !active.delegation_id.is_empty() {
                                            media_complete = Some(active.delegation_id.clone());
                                        }
                                        let summary = summarize_fast_path_tools(&answered);
                                        push_unique_history_message(
                                            &mut brain_history,
                                            "assistant",
                                            &summary,
                                        );
                                        log::info!(
                                            event = "codex_tool_fast_path_complete",
                                            mode = "silent",
                                            tool_count = answered.len() as u64;
                                            "completed silent tool batch without extra LLM round"
                                        );
                                        active_delegation = None;
                                        if !assistant_turn_open {
                                            suppress_undelegated_downlink = false;
                                            suppressed_direct_audio_in_turn = false;
                                        }
                                        after_silent_action = Some(SilentFollowup::default());
                                        turn_complete_emitted_since_last_user = true;
                                        emit_turn_complete = true;
                                    }
                                    ToolReplyPlan::SoundLeadIn { text } => {
                                        let summary = summarize_fast_path_tools(&answered);
                                        push_unique_history_message(
                                            &mut brain_history,
                                            "assistant",
                                            &format!("{text} {summary}"),
                                        );
                                        let finished = active_delegation.take();
                                        let wire_del_id = finished
                                            .as_ref()
                                            .map(|a| a.delegation_id.clone())
                                            .filter(|s| !s.is_empty());
                                        log::info!(
                                            event = "codex_tool_fast_path_complete",
                                            mode = "sound_lead_in",
                                            tool_count = answered.len() as u64,
                                            lead_in_chars = text.chars().count() as u64;
                                            "sending live Sound Pack lead-in via ChatGPT Live voice"
                                        );
                                        settled_reply = Some((wire_del_id, Commentary::SoundLeadIn(text)));
                                    }
                                    ToolReplyPlan::Continue if let Some(timer) = active.local.timer.take() => {
                                        let text = match timer.finish(&mut timer_focus, &answered) {
                                            Ok(reply) => {
                                                // A native timer can settle without a user final.
                                                // Only the actual stream can identify it later.
                                                if !delegated_turn_saw_user_done {
                                                    settled_input.remember(&active.asr_norm);
                                                }
                                                reply
                                            }
                                            Err(failure) => failure,
                                        };
                                        let id = (!active.delegation_id.is_empty()).then(|| active.delegation_id.clone());
                                        active_delegation = None;
                                        push_unique_history_message(&mut brain_history, "assistant", &text);
                                        settled_reply = Some((id, Commentary::Reply(text)));
                                    }
                                    ToolReplyPlan::Continue if let Some(reading) = reading => {
                                        if !delegated_turn_saw_user_done {
                                            if active.is_recovery {
                                                settled_input.handoff(&pending_user);
                                                pending_user.retire();
                                            }
                                            settled_input.remember(&active.asr_norm);
                                        }
                                        let id = (!active.delegation_id.is_empty()).then(|| active.delegation_id.clone());
                                        let text = reading.caption();
                                        active_delegation = None;
                                        push_unique_history_message(&mut brain_history, "assistant", &text);
                                        settled_reply = Some((id, Commentary::Reply(text)));
                                    }
                                    ToolReplyPlan::Continue => {
                                        for (call_id, _name, val) in answered {
                                            let output_str = match val {
                                                Value::String(s) => s,
                                                other => other.to_string(),
                                            };
                                            active.brain_input.push(json!({
                                                "type": "function_call_output",
                                                "call_id": call_id,
                                                "output": output_str,
                                            }));
                                        }
                                        let next_input = active.brain_input.clone();
                                        let del_id = active.delegation_id.clone();
                                        let gen_id = delegation_generation;
                                        let started_epoch = interrupt_epoch.load(Ordering::Acquire);
                                        let client = Arc::clone(&brain_client);
                                        let tx = brain_tx.clone();
                                        active_brain_task = Some(tokio::spawn(async move {
                                            let result = client.run_step(&next_input).await;
                                            let _ = tx
                                                .send(BrainAsyncMsg::StepResult {
                                                    delegation_id: del_id,
                                                    generation: gen_id,
                                                    interrupt_epoch: started_epoch,
                                                    result,
                                                })
                                                .await;
                                        }));
                                    }
                                }
                            }
                        }
                        if emit_turn_complete
                            && matches!(
                                complete_delegated_turn(
                                last_seen_interrupt_epoch,
                                    &mut pending_user,
                                )
                                .await,
                                ControlSendOutcome::Closed
                            )
                        {
                            break 'pump;
                        }
                    }
                    PumpCommand::SettleCancelledTools(cancelled_ids) => {
                        let mut emit_turn_complete = false;
                        if let Some(ref mut active) = active_delegation {
                            if active.local.active()
                                && !cancelled_ids.iter().any(|id| active.pending_calls.contains_key(id))
                            {
                                continue 'pump;
                            }
                            for id in &cancelled_ids {
                                if active.pending_calls.remove(id).is_some() {
                                    active.brain_input.push(json!({
                                        "type": "function_call_output",
                                        "call_id": id,
                                        "output": "{\"ok\":false,\"cancelled\":true}",
                                    }));
                                }
                            }
                            pending_batch_ids
                                .lock()
                                .unwrap()
                                .retain(|id| !cancelled_ids.contains(id));
                            if active.pending_calls.is_empty() {
                                active_delegation = None;
                                pending_batch_ids.lock().unwrap().clear();
                                if !assistant_turn_open {
                                    suppress_undelegated_downlink = false;
                                    suppressed_direct_audio_in_turn = false;
                                }
                                turn_complete_emitted_since_last_user = true;
                                emit_turn_complete = true;
                            } else if active.pending_calls.values().all(|(_, v)| v.is_some()) {
                                let answered: Vec<(String, String, Value)> = active
                                    .pending_calls
                                    .drain()
                                    .filter_map(|(id, (name, v))| v.map(|val| (id, name, val)))
                                    .collect();
                                pending_batch_ids.lock().unwrap().clear();
                                match reply_plan(&answered) {
                                    ToolReplyPlan::Silent => {
                                        let settled_media =
                                            settled_input.settle(&answered, &active.asr_norm);
                                        if settled_media || !active.delegation_id.is_empty() {
                                            media_complete = Some(active.delegation_id.clone());
                                        }
                                        let summary = summarize_fast_path_tools(&answered);
                                        push_unique_history_message(
                                            &mut brain_history,
                                            "assistant",
                                            &summary,
                                        );
                                        active_delegation = None;
                                        if !assistant_turn_open {
                                            suppress_undelegated_downlink = false;
                                            suppressed_direct_audio_in_turn = false;
                                        }
                                        after_silent_action = Some(SilentFollowup::default());
                                        turn_complete_emitted_since_last_user = true;
                                        emit_turn_complete = true;
                                    }
                                    ToolReplyPlan::SoundLeadIn { text } => {
                                        let summary = summarize_fast_path_tools(&answered);
                                        push_unique_history_message(
                                            &mut brain_history,
                                            "assistant",
                                            &format!("{text} {summary}"),
                                        );
                                        let finished = active_delegation.take();
                                        let wire_del_id = finished
                                            .as_ref()
                                            .map(|a| a.delegation_id.clone())
                                            .filter(|s| !s.is_empty());
                                        settled_reply = Some((wire_del_id, Commentary::SoundLeadIn(text)));
                                    }
                                    ToolReplyPlan::Continue => {
                                        for (call_id, _name, val) in answered {
                                            let output_str = match val {
                                                Value::String(s) => s,
                                                other => other.to_string(),
                                            };
                                            active.brain_input.push(json!({
                                                "type": "function_call_output",
                                                "call_id": call_id,
                                                "output": output_str,
                                            }));
                                        }
                                        let next_input = active.brain_input.clone();
                                        let del_id = active.delegation_id.clone();
                                        let gen_id = delegation_generation;
                                        let started_epoch = interrupt_epoch.load(Ordering::Acquire);
                                        let client = Arc::clone(&brain_client);
                                        let tx = brain_tx.clone();
                                        active_brain_task = Some(tokio::spawn(async move {
                                            let result = client.run_step(&next_input).await;
                                            let _ = tx
                                                .send(BrainAsyncMsg::StepResult {
                                                    delegation_id: del_id,
                                                    generation: gen_id,
                                                    interrupt_epoch: started_epoch,
                                                    result,
                                                })
                                                .await;
                                        }));
                                    }
                                }
                            }
                        }
                        if emit_turn_complete
                            && matches!(
                                complete_delegated_turn(
                                last_seen_interrupt_epoch,
                                    &mut pending_user,
                                )
                                .await,
                                ControlSendOutcome::Closed
                            )
                        {
                            break 'pump;
                        }
                    }
                    // Both wake paths synchronize the epoch before polling the next RTC event.
                    PumpCommand::Interrupt => continue 'pump,
                    PumpCommand::Close => {
                        send_dc_json(&mut rtc, events_channel_id, json!({ "type": "session.close" }));
                        // Flush outbound close packet briefly before exiting.
                        for _ in 0..8 {
                            match rtc.poll_output() {
                                Ok(Output::Transmit(tx)) => {
                                    let _ = udp.send_to(&tx.contents, tx.destination).await;
                                }
                                _ => break,
                            }
                        }
                        break 'pump;
                    }
                }
            }
            _ = tokio::time::sleep(wait) => {
                if Instant::now() >= next_timeout
                    && rtc.handle_input(Input::Timeout(Instant::now())).is_err()
                {
                    break 'pump;
                }
            }
            recv = udp.recv_from(&mut udp_buf) => {
                match recv {
                    Ok((n, source)) => {
                        if let Ok(contents) = udp_buf[..n].try_into() {
                            let input = Input::Receive(
                                Instant::now(),
                                Receive {
                                    proto: Protocol::Udp,
                                    source,
                                    destination: local_addr,
                                    contents,
                                },
                            );
                            if rtc.handle_input(input).is_err() {
                                break 'pump;
                            }
                        }
                    }
                    Err(_) => break 'pump,
                }
            }
            brain_msg = brain_rx.recv() => {
                if let Some(BrainAsyncMsg::StepResult {
                    delegation_id,
                    generation,
                    interrupt_epoch: msg_epoch,
                    result,
                }) = brain_msg
                {
                    let cur_epoch = interrupt_epoch.load(Ordering::Acquire);
                    if generation != delegation_generation || msg_epoch != cur_epoch {
                        continue;
                    }
                    match result {
                        Ok(step) => {
                            let round_num = active_delegation
                                .as_ref()
                                .map_or(0, |a| a.round) as u64;
                            log::info!(
                                event = "codex_brain_step_ok",
                                round = round_num,
                                tool_calls = step.function_calls.len() as u64,
                                spoken_chars = step.spoken_text.trim().chars().count() as u64;
                                "delegated Codex /responses brain step completed"
                            );
                            if !step.function_calls.is_empty()
                                && let Some(ref mut active) = active_delegation
                                && (active.delegation_id == delegation_id || active.is_recovery || delegation_id.is_empty())
                                && active.round < MAX_BRAIN_TOOL_ROUNDS
                            {
                                active.round += 1;
                                active.pending_calls.clear();
                                if active.ga_delegated
                                    && !emitted_input_complete_for_turn
                                    && !active.raw_request.is_empty()
                                {
                                    // Delayed final for provisional/revisable GA delegations
                                    // (emitted right after REVISION_WAIT_MS settles so displayed
                                    // games receive finalized recognition before the tool call).
                                    emitted_input_complete_for_turn = true;
                                    if matches!(
                                        send_control_event(
                                            &event_tx,
                                            cur_epoch,
                                            VoiceEvent::InputTranscriptComplete(Some(
                                                active.raw_request.clone(),
                                            )),
                                            &interrupt_epoch,
                                            &closed,
                                            &wake_notify,
                                        )
                                        .await,
                                        ControlSendOutcome::Closed
                                    ) {
                                        break 'pump;
                                    }
                                }
                                if active.local.timer.is_none() && step.function_calls.iter().any(|fc| fc.name == "timer") {
                                    timer_focus = Default::default();
                                }
                                let mut ids = Vec::with_capacity(step.function_calls.len());
                                for fc in &step.function_calls {
                                    active.brain_input.push(json!({
                                        "type": "function_call",
                                        "call_id": fc.call_id,
                                        "name": fc.name,
                                        "arguments": fc.raw_arguments,
                                    }));
                                    active
                                        .pending_calls
                                        .insert(fc.call_id.clone(), (fc.name.clone(), None));
                                    ids.push(fc.call_id.clone());
                                }
                                *pending_batch_ids.lock().unwrap() = ids;
                                for fc in step.function_calls {
                                    if matches!(
                                        send_control_event(
                                            &event_tx,
                                            cur_epoch,
                                            VoiceEvent::ToolCall {
                                                call_id: fc.call_id,
                                                name: fc.name,
                                                arguments: fc.arguments,
                                            },
                                            &interrupt_epoch,
                                            &closed,
                                            &wake_notify,
                                        )
                                        .await,
                                        ControlSendOutcome::Closed
                                    ) {
                                        break 'pump;
                                    }
                                }
                            } else {
                                // Final spoken reply from brain -> send as commentary on oai-events.
                                let finished = active_delegation.take();
                                let was_recovery = finished.as_ref().is_some_and(|a| a.is_recovery);
                                let had_tool_round = finished.as_ref().is_some_and(|a| a.round > 0);
                                let wire_del_id = finished
                                    .as_ref()
                                    .map(|a| a.delegation_id.as_str())
                                    .filter(|s| !s.is_empty())
                                    .or_else(|| {
                                        (!delegation_id.is_empty()).then_some(delegation_id.as_str())
                                    });
                                let mut spoken = if was_recovery
                                    && !had_tool_round
                                    && !suppressed_direct_audio_in_turn
                                    && !suppress_undelegated_downlink
                                {
                                    String::new()
                                } else {
                                    step.spoken_text.trim().to_string()
                                };
                                pending_batch_ids.lock().unwrap().clear();
                                // The delegated assistant already has the whole string. Reject
                                // protocol text before TTS, even if RTP would precede captions.
                                if crate::voice::tool_speech::ToolSpeech::rejects_complete(&spoken) {
                                    spoken.clear();
                                    if matches!(
                                        send_control_event(&event_tx, cur_epoch, VoiceEvent::ToolSpeechBlocked,
                                            &interrupt_epoch, &closed, &wake_notify).await,
                                        ControlSendOutcome::Closed
                                    ) {
                                        break 'pump;
                                    }
                                }
                                if !spoken.is_empty() {
                                    push_unique_history_message(
                                        &mut brain_history,
                                        "assistant",
                                        &spoken,
                                    );
                                    pending_speak_after_muted_turn = schedule_speech(
                                        wire_del_id.map(str::to_owned),
                                        Commentary::Reply(spoken),
                                        suppress_undelegated_downlink && assistant_turn_open,
                                        last_vendor_delegation_id.is_some(),
                                    );
                                } else if !assistant_turn_open || suppress_undelegated_downlink {
                                    if let Some(del_id) = wire_del_id {
                                        media_complete = Some(del_id.to_string());
                                    }
                                    if !assistant_turn_open {
                                        suppress_undelegated_downlink = false;
                                        suppressed_direct_audio_in_turn = false;
                                    }
                                    turn_complete_emitted_since_last_user = true;
                                    if matches!(
                                        complete_delegated_turn(cur_epoch, &mut pending_user)
                                        .await,
                                        ControlSendOutcome::Closed
                                    ) {
                                        break 'pump;
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            log::warn!(
                                event = "codex_brain_step_failed",
                                error_kind = err.kind_tag();
                                "delegated Codex /responses brain step failed"
                            );
                            if matches!(
                                send_control_event(
                                    &event_tx,
                                    cur_epoch,
                                    VoiceEvent::Error(err.to_string()),
                                    &interrupt_epoch,
                                    &closed,
                                    &wake_notify,
                                )
                                .await,
                                ControlSendOutcome::Closed
                            ) {
                                break 'pump;
                            }
                            active_delegation = None;
                            pending_batch_ids.lock().unwrap().clear();
                        }
                    }
                }
            }
        }
        if let Some(id) = media_complete
            && last_seen_interrupt_epoch == interrupt_epoch.load(Ordering::Acquire)
        {
            // A native handoff needs a `[STATUS]` note even when there is no speech so
            // `gpt-live-1.2-codex` cancels any pending filler timer and stays silent.
            let note =
                "Action completed on the device. No further speech needed; stay silent and wait for a new request.";
            if id.is_empty() && last_delegated_was_recovery {
                pending_receipt = Some(note.to_owned());
            } else if !id.is_empty() {
                remember_device_delegation_id(&mut recent_device_delegation_ids, id.clone());
                send_status_note(&mut rtc, events_channel_id, &id, note);
            }
        }
        if let Some((id, text)) = settled_reply {
            let epoch = last_seen_interrupt_epoch;
            if epoch != interrupt_epoch.load(Ordering::Acquire) {
                continue 'pump;
            }
            if let Some(ref del_id) = id {
                remember_device_delegation_id(
                    &mut recent_device_delegation_ids,
                    del_id.clone(),
                );
            }
            pending_speak_after_muted_turn = schedule_speech(
                id,
                text,
                suppress_undelegated_downlink && assistant_turn_open,
                last_vendor_delegation_id.is_some(),
            );
            continue 'pump;
        }
    }

    if let Some(task) = active_brain_task.take() {
        task.abort();
    }
    closed.store(true, Ordering::Release);
}

fn append_bounded_transcript(buf: &mut String, delta: &str, max_chars: usize) {
    buf.push_str(delta);
    let count = buf.chars().count();
    if count > max_chars {
        let drop_n = count - max_chars;
        if let Some((idx, _)) = buf.char_indices().nth(drop_n) {
            buf.drain(..idx);
        }
    }
}

fn push_bounded_history(history: &mut VecDeque<Value>, item: Value) {
    if history.len() >= MAX_BRAIN_HISTORY_ITEMS {
        history.pop_front();
    }
    history.push_back(item);
}

fn push_unique_history_message(history: &mut VecDeque<Value>, role: &str, text: &str) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    let content_type = if role == "assistant" {
        "output_text"
    } else {
        "input_text"
    };
    if let Some(last) = history.back()
        && last.get("role").and_then(Value::as_str) == Some(role)
        && last
            .get("content")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|c| c.get("text"))
            .and_then(Value::as_str)
            .map(str::trim)
            == Some(trimmed)
    {
        return;
    }
    push_bounded_history(
        history,
        json!({
            "type": "message",
            "role": role,
            "content": [{"type": content_type, "text": trimmed}],
        }),
    );
}

fn normalize_utterance_key(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_lowercase().next().unwrap_or(c)
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn matches_delegated_norm(norm: &str, request: &str, asr: &str) -> bool {
    !norm.is_empty() && (norm == request || norm == asr)
}

/// Returns `true` when `gpt-live-1.2-codex` answered a turn directly without emitting
/// `session.delegation.created`, yet the utterance or reply clearly calls for a Quack tool (Sound Pack
/// playback, smart home control, timer/alarm, weather, media, camera/photos, settings, or an
/// unkept work promise / capability refusal). Pure greetings and general Q&A return `false`.
pub fn should_recover_missed_delegation(user_text: &str, assistant_text: &str) -> bool {
    should_recover_missed_delegation_with_context(user_text, assistant_text, false)
}

fn is_pure_social_banter(user_text: &str) -> bool {
    let norm = normalize_utterance_key(user_text);
    if norm.is_empty() {
        return true;
    }
    const SOCIAL_BANTER: &[&str] = &[
        "hi",
        "hello",
        "hey",
        "hey quack",
        "hi quack",
        "hello quack",
        "how are you",
        "how are you doing",
        "how are you doing today",
        "how s it going",
        "hows it going",
        "what s up",
        "whats up",
        "thanks",
        "thank you",
        "thank you so much",
        "thanks so much",
        "bye",
        "goodbye",
        "good bye",
        "see you",
        "see ya",
        "good night",
        "goodnight",
        "good morning",
        "good evening",
        "ok",
        "okay",
        "alright",
        "all right",
        "cool",
        "nice",
        "great",
        "awesome",
        "wow",
        "haha",
        "never mind",
        "nevermind",
        "no thanks",
        "היי",
        "שלום",
        "מה נשמע",
        "מה המצב",
        "מה קורה",
        "תודה",
        "תודה רבה",
        "ביי",
        "להתראות",
        "לילה טוב",
        "בוקר טוב",
        "ערב טוב",
        "סבבה",
        "יופי",
        "מגניב",
        "אחלה",
        "וואו",
        "הכל טוב",
        "לא משנה",
        "привет",
        "как дела",
        "спасибо",
        "пока",
        "до свидания",
        "спокойной ночи",
        "доброе утро",
        "хорошо",
        "ладно",
        "классно",
        "круто",
        "неважно",
    ];
    SOCIAL_BANTER.contains(&norm.as_str())
}

const SOUND_FOLLOWUP_WORDS: &[&str] = &[
    // Single English words matched ONLY at whole-word boundaries so words like "planets" (plane),
    // "million" (lion), "carbon" (car), or "caterpillar" (cat) never false-positive.
    "again", "another", "replay", "repeat", "different", "next", "עוד", "ещё", "еще",
    "cat", "cats", "dog", "dogs", "cow",
    "cows", "duck", "ducks", "lion", "lions", "pig", "pigs", "horse", "horses", "sheep", "frog",
    "frogs", "owl", "owls", "bird", "birds", "chicken", "chickens", "rooster", "roosters",
    "elephant", "elephants", "monkey", "monkeys", "tiger", "tigers", "bear", "bears", "wolf",
    "wolves", "whale", "whales", "dolphin", "dolphins", "train", "trains", "car", "cars", "truck",
    "trucks", "fire", "police", "ambulance", "plane", "planes", "helicopter", "helicopters",
    "boat", "boats", "bell", "bells", "drum", "drums",
];

const SOUND_FOLLOWUP_PHRASES: &[&str] = &[
    // Multi-word English phrases & non-Latin (HE / RU) stems
    "one more", "what about", "how about", "and a ", "and the ", "now a ", "now the ",
    "עוד פעם", "שוב", "אחד אחר", "עוד אחד", "ועכשיו", "ומה עם", "מה עם", "כלב", "חתול", "פרה",
    "אריה", "ברווז", "סוס", "כבשה", "צפרדע", "ינשוף", "ציפור", "תרנגול", "פיל", "קוף", "נמר",
    "דוב", "זאב", "רכבת", "אוטו", "משאית", "משטרה", "אמבולנס", "מטוס",
    "ещё раз", "еще раз", "другой", "другую", "повтори", "а теперь", "собак", "кошк", "коров", "лев", "утк",
];

fn matches_sound_followup_cue(lower: &str) -> bool {
    let norm = normalize_utterance_key(lower);
    norm.split_whitespace()
        .any(|w| SOUND_FOLLOWUP_WORDS.contains(&w))
        || SOUND_FOLLOWUP_PHRASES.iter().any(|m| lower.contains(m))
}

fn has_animal_sound_question(lower: &str) -> bool {
    let norm = normalize_utterance_key(lower);
    let starts_sound_q = norm.contains("what does a ")
        || norm.contains("what does the ")
        || norm.contains("how does a ")
        || norm.contains("how does the ");
    starts_sound_q
        && norm.split_whitespace().any(|w| {
            matches!(
                w,
                "say" | "says" | "go" | "goes" | "sound" | "sounds" | "noise" | "noises" | "make" | "makes"
            )
        })
}

/// Streaming partial-delta downlink mute predicate: strictly narrower than
/// [`should_recover_missed_delegation_with_context`] so incomplete 1-word social prefixes like
/// `"How"` (from `"How are you doing today?"`) NEVER clip Sol's opening audio right after a Sound
/// Pack finishes, while clear tool requests and Sound Pack follow-up cues mute immediately.
pub fn should_mute_streaming_user_delta(
    partial_user_text: &str,
    recent_sound_active: bool,
) -> bool {
    if crate::voice::spoken::WordGame::setup_prefix(partial_user_text) {
        return false;
    }
    if should_recover_missed_delegation(partial_user_text, "") {
        return true;
    }
    if !recent_sound_active {
        return false;
    }
    let u = partial_user_text.trim().to_lowercase();
    if u.is_empty() || is_pure_social_banter(&u) {
        return false;
    }
    matches_sound_followup_cue(&u)
}

/// Context-aware missed-delegation detector: extends [`should_recover_missed_delegation`] so
/// short Sound Pack follow-ups ("What about a dog?", "Again", "Another one", "עוד פעם",
/// "ועכשיו כלב") right after a `sounds` call are also recovered while pure social banter and
/// long general-knowledge questions stay direct and unmuted on `gpt-live-1.2-codex`.
pub fn should_recover_missed_delegation_with_context(
    user_text: &str,
    assistant_text: &str,
    recent_sound_active: bool,
) -> bool {
    let u = user_text.trim().to_lowercase();
    if u.is_empty() {
        return false;
    }
    let a = assistant_text.trim().to_lowercase();
    let norm_u = normalize_utterance_key(&u);
    // A spoken game may quote words such as play, light or rain. No
    // appliance action should be inferred from the example or the cue.
    if ["let s play a word game", "play a word game", "let us play a word game",
        "בוא נשחק משחק מילים", "בואי נשחק משחק מילים", "давай сыграем в слова",
        "сыграем в слова"].iter().any(|prefix| norm_u.starts_with(prefix))
        || crate::voice::spoken::WordGame::default().protects(&u)
        || crate::voice::spoken::spoken_story(&u)
        || crate::voice::spoken::veto_countdown(&u)
    {
        return false;
    }
    if crate::voice::spoken::transport(user_text).is_some() {
        return true;
    }
    if is_pure_social_banter(&u) && a.is_empty() {
        return false;
    }

    const USER_TOOL_WORDS: &[&str] = &[
        // Short English words matched at whole-word boundaries so substrings like "rainbow",
        // "sunlight", "flight", "embark", "mood", "display", or "stopwatch" never false-positive.
        "sound", "sounds", "noise", "noises", "meow", "woof", "bark", "roar", "moo", "oink",
        "chirp", "siren", "light", "lights", "lamp", "lamps", "switch", "switches", "dim",
        "bright", "brighter", "brightness", "blind", "blinds", "shutter", "shutters", "rain",
        "raining", "rainy", "snow", "snowing", "snowy", "sunny", "cloudy", "windy", "humid",
        "degrees", "celsius", "fahrenheit", "umbrella", "stop", "mute", "unmute", "pause",
        "resume", "play", "timer", "timers", "alarm", "alarms", "volume", "louder", "quieter",
        "camera", "cameras", "photo", "photos", "picture", "pictures", "music", "spotify",
        "youtube", "calendar", "weather", "forecast", "temperature", "thermostat", "screensaver",
    ];
    if norm_u
        .split_whitespace()
        .any(|w| USER_TOOL_WORDS.contains(&w))
    {
        return true;
    }

    const USER_TOOL_MARKERS: &[&str] = &[
        // Multi-word English phrases & non-Latin (HE / RU) stems
        "quack sound", "built-in", "builtin", "show me a ", "show me the ", "turn on", "turn off",
        "remind", "what time", "hot outside", "cold outside", "schedule", "sleep mode",
        "focus mode", "night mode",
        "צליל", "קול", "קולות", "חיה", "חיות", "איך עושה", "מה עושה", "איך נשמע", "איך נשמעת",
        "מה הצליל", "תראה לי", "שוב פעם", "מיאו", "האו", "געגע",
        "звук", "голос", "как говорит", "как кричит", "мяу", "гав",
        "אור", "אורות", "תאורה", "מנורה", "תדליק", "הדלק", "תכבה", "כבה", "מזגן", "תריס",
        "טיימר", "שעון מעורר", "תזכורת", "מה השעה", "מזג אוויר", "מזג האוויר", "טמפרטורה",
        "תחזית", "גשם", "שמש", "קר בחוץ", "חם בחוץ", "מעלות",
        "ספוטיפיי", "יוטיוב", "מוזיקה", "שיר", "תנגן", "נגן", "תשמיע", "השמע", "תעצור",
        "עצור", "ווליום", "עוצמה", "חלש יותר", "חזק יותר", "בהירות", "מצלמה", "תמונה",
        "תמונות", "יומן", "מצב שינה", "מצב לילה",
        "свет", "ламп", "включи", "выключи", "таймер", "будильник", "погод", "температур",
        "прогноз", "дожд", "снег", "солнеч", "холодно", "жарко", "градус",
        "музык", "спотифай", "ютуб", "громкост", "громче", "погромче", "тише", "потише",
        "яркост", "камер", "фото", "который час", "сколько времени",
    ];
    if has_animal_sound_question(&u) || USER_TOOL_MARKERS.iter().any(|m| u.contains(m)) {
        return true;
    }

    if recent_sound_active && !is_pure_social_banter(&u) && matches_sound_followup_cue(&u) {
        return true;
    }

    const ASSISTANT_REFUSAL_OR_PROMISE_MARKERS: &[&str] = &[
        "can't play", "cannot play", "can't control", "cannot control", "don't have access",
        "cannot access", "can't check", "cannot check", "unable to play", "unable to control",
        "i'll check", "let me check", "i'll turn", "i'll set", "i'll play", "i'll pull that up",
        "turning on", "turning off",
        "לא יכול לנגן", "לא יכול להשמיע", "לא יכולה להשמיע", "לא אחקה", "אין לי גישה",
        "לא יכול לשלוט", "בודק", "מדליק", "מכבה", "מפעיל", "מנגן", "משמיע",
    ];
    ASSISTANT_REFUSAL_OR_PROMISE_MARKERS
        .iter()
        .any(|m| a.contains(m))
}

/// Parse either `session.delegation.created` (WebRTC DataChannel) or `delegation.created`
/// (frameless bidi) into `(delegation_id, optional_explicit_text)`.
pub fn parse_delegation_event(parsed: &Value) -> Option<(String, String)> {
    if let Some(del) = parsed.get("delegation").and_then(Value::as_object) {
        let id = del.get("id").and_then(Value::as_str)?.trim().to_string();
        if id.is_empty() {
            return None;
        }
        let text = del
            .get("request")
            .or_else(|| del.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        return Some((id, text));
    }
    if let Some(item) = parsed.get("item").and_then(Value::as_object)
        && item.get("type").and_then(Value::as_str) == Some("delegation")
        && item.get("target").and_then(Value::as_str) == Some("client")
    {
        let id = item.get("id").and_then(Value::as_str)?.trim().to_string();
        if id.is_empty() {
            return None;
        }
        let text = item
            .get("content")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|c| c.get("type").and_then(Value::as_str) == Some("input_text"))
                    .filter_map(|c| c.get("text").and_then(Value::as_str))
                    .collect::<String>()
            })
            .unwrap_or_default();
        return Some((id, text));
    }
    if let Some(id) = parsed
        .get("delegation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let text = parsed
            .get("request")
            .or_else(|| parsed.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        return Some((id.to_string(), text));
    }
    None
}

#[async_trait]
impl VoiceSession for OpenAiCodexLiveSession {
    fn take_reasoning_activity(&self) -> Option<crate::trace::ReasoningActivity> {
        Some(self.reasoning.take())
    }

    fn take_turn_audio_seconds(&self) -> f64 {
        let reported = self.usage_seconds_reported.load(Ordering::Acquire);
        let prev = self.usage_seconds_drained.swap(reported, Ordering::AcqRel);
        reported.saturating_sub(prev) as f64 / 1000.0
    }

    fn backend_name(&self) -> &'static str {
        "openai-codex-webrtc"
    }

    fn attested_model(&self) -> Option<String> {
        OpenAiCodexLiveSession::attested_model(self)
    }

    fn can_send_proactive_text(&self) -> bool {
        self.has_vendor_delegation_id.load(Ordering::Acquire)
    }

    fn requires_transcribed_input(&self) -> bool {
        true
    }

    fn absorbs_tool_call_subturn_complete(&self) -> bool {
        true
    }

    async fn send_pcm16_16k(&self, pcm_bytes: &[u8]) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Err("ChatGPT Live session is closed".into());
        }
        self.cmd_tx
            .send(PumpCommand::SendPcm16(pcm_bytes.to_vec()))
            .await
            .map_err(|_| "ChatGPT Live pump stopped".to_string())
    }

    async fn commit_audio(&self) -> Result<(), String> {
        // WebRTC full-duplex continuous stream relies on server VAD; no explicit commit frame.
        Ok(())
    }

    async fn commit_audio_guarded(
        &self,
        authorize: Arc<VoiceFrameAuthorizer<'static>>,
    ) -> Result<bool, String> {
        let epoch = self.interrupt_epoch.load(Ordering::Acquire);
        let permit = self
            .cmd_tx
            .reserve()
            .await
            .map_err(|_| "ChatGPT Live pump stopped")?;
        let mut permit = Some(permit);
        authorize(&mut || {
            if let Some(slot) = permit.take() {
                slot.send(PumpCommand::LocalEndpoint(epoch, authorize.clone()));
            }
            Ok(())
        })
    }

    async fn send_text(&self, text: &str) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Err("ChatGPT Live session is closed".into());
        }
        if !self.has_vendor_delegation_id.load(Ordering::Acquire) {
            return Err(
                "ChatGPT Live GA session cannot initiate commentary before first server delegation"
                    .into(),
            );
        }
        self.cmd_tx
            .send(PumpCommand::SendCommentary {
                delegation_id: None,
                speech: Commentary::Reply(text.to_string()),
            })
            .await
            .map_err(|_| "ChatGPT Live pump stopped".to_string())
    }

    async fn announce(&self, phrase: &str) -> Result<bool, String> {
        if self.closed.load(Ordering::Acquire) || !self.can_send_proactive_text() {
            return Ok(false);
        }
        self.cmd_tx
            .send(PumpCommand::SendCommentary {
                delegation_id: None,
                speech: Commentary::SoundLeadIn(phrase.to_string()),
            })
            .await
            .map_err(|_| "ChatGPT Live pump stopped".to_string())?;
        Ok(true)
    }

    async fn send_silent_context(&self, text: &str) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        self.cmd_tx
            .send(PumpCommand::SendInstructions(text.to_string()))
            .await
            .map_err(|_| "ChatGPT Live pump stopped".to_string())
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
        if self.closed.load(Ordering::Acquire) {
            return Err("ChatGPT Live session is closed".into());
        }
        // Synchronously clear answered call IDs so `has_pending_batch_siblings(...)` reflects
        // settled siblings immediately (prevents deadlock when `conversation.end(not_addressed)`
        // is deferred behind a sibling tool call in the same parallel batch).
        {
            let mut guard = self.pending_batch_ids.lock().unwrap();
            guard.retain(|id| !responses.iter().any(|(answered_id, _, _)| answered_id == id));
        }
        self.cmd_tx
            .send(PumpCommand::ToolResponses(responses))
            .await
            .map_err(|_| "ChatGPT Live pump stopped".to_string())
    }

    async fn settle_tool_call_batch(&self, call_ids: &[String]) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        {
            let mut guard = self.pending_batch_ids.lock().unwrap();
            guard.retain(|id| !call_ids.contains(id));
        }
        let _ = self
            .cmd_tx
            .send(PumpCommand::SettleCancelledTools(call_ids.to_vec()))
            .await;
        Ok(())
    }

    fn has_pending_batch_siblings(&self, call_ids: &[&str]) -> bool {
        let guard = self.pending_batch_ids.lock().unwrap();
        if guard.is_empty() {
            return false;
        }
        let intersects = guard.iter().any(|id| call_ids.contains(&id.as_str()));
        intersects && guard.iter().any(|id| !call_ids.contains(&id.as_str()))
    }

    fn requires_explicit_local_barge_in_interrupt(&self) -> bool {
        true
    }

    fn drops_aborted_output_internally(&self) -> bool {
        true
    }

    fn post_eos_response_timeout(&self) -> Duration {
        POST_EOS_RESPONSE_TIMEOUT
    }

    async fn interrupt(&self) -> Result<(), String> {
        // Synchronously close the downlink gate BEFORE advancing the interrupt epoch so in-flight
        // WebRTC RTP Opus frames from the interrupted assistant response can never re-enter
        // Speaking under the new epoch, and wake the pump immediately to abort any brain task.
        self.downlink_gate.store(
            DownlinkGateState::DiscardingInterruptedResponse as u8,
            Ordering::Release,
        );
        self.interrupt_epoch.fetch_add(1, Ordering::AcqRel);
        self.pending_batch_ids.lock().unwrap().clear();
        self.wake_notify.notify_waiters();
        if self.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            self.cmd_tx.send(PumpCommand::Interrupt),
        )
        .await;
        Ok(())
    }

    async fn next_event(&self, timeout: Duration) -> Result<Option<VoiceEvent>, String> {
        if self.pending_session_ready.swap(false, Ordering::AcqRel) {
            return Ok(Some(VoiceEvent::SessionReady));
        }
        let mut rx = self.event_rx.lock().await;
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err("openai-codex next_event timed out".to_string());
            }
            match tokio::time::timeout(rem, rx.recv()).await {
                Ok(Some((ev_epoch, ev))) => {
                    if ev_epoch < self.interrupt_epoch.load(Ordering::Acquire) {
                        continue;
                    }
                    return Ok(Some(ev));
                }
                Ok(None) => return Ok(None),
                Err(_) => return Err("openai-codex next_event timed out".to_string()),
            }
        }
    }

    async fn close(&self) -> Result<(), String> {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.wake_notify.notify_waiters();
            let _ = self.cmd_tx.try_send(PumpCommand::Close);
        }
        if let Some(mut handle) = self.pump_handle.lock().await.take()
            && tokio::time::timeout(Duration::from_secs(2), &mut handle)
                .await
                .is_err()
        {
            handle.abort();
        }
        Ok(())
    }
}

/// Summary of the `0 dB` file-backed ChatGPT Live verification spike.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CodexVoiceSpikeReport {
    pub call_id: String,
    /// The WebRTC handshake can succeed even for an unrecognized alias.
    /// This identifies the request, never an attestation from the server.
    pub model: String,
    pub model_source: &'static str,
    pub voice: String,
    pub connected: bool,
    pub input_transcript: String,
    pub output_transcript: String,
    pub tool_calls: Vec<Value>,
    pub audio_wav_path: String,
    pub audio_stats: WavStats,
    pub errors: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub turns: Vec<Value>,
}

/// Optional WAV/prompt inputs for [`run_codex_voice_spike_with_options`].
#[derive(Debug, Clone, Default)]
pub struct CodexVoiceSpikeOptions<'a> {
    pub model: Option<&'a str>,
    pub prompt: Option<&'a str>,
    pub input_wav: Option<&'a Path>,
    pub followup_wav: Option<&'a Path>,
    pub prod_facade: bool,
}

/// Build the REAL production Quack voice system prompt + full ~21-tool facade definitions using
/// an isolated `MockHomeAdapter::sample_household()` runtime inside `out_dir` (never touches real
/// Home Assistant devices or physical audio hardware).
pub(crate) fn build_prod_facade_spike_config(
    out_dir: &Path,
) -> Result<(String, Vec<ToolDefinition>), String> {
    let rt_dir = out_dir.join("prod_facade_runtime");
    let _ = std::fs::remove_dir_all(&rt_dir);
    let mut rt_cfg = crate::tools::QuackRuntimeConfig::new(&rt_dir);
    rt_cfg.home_adapter = Some(Arc::new(crate::state::MockHomeAdapter::sample_household()));
    rt_cfg.safety.allowed_ha_entities = [
        "light.kitchen",
        "climate.living_room",
        "fan.bedroom",
        "cover.living_room_shutter",
        "scene.movie_night",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    rt_cfg.allow_media_fixtures = true;
    rt_cfg.screensaver_demo_fixtures = true;
    rt_cfg.web_search_provider = Some(Arc::new(
        crate::web_search::FixtureWebSearchProvider::single(
            "Mount Everest is 8,849 meters tall.",
            vec![crate::web_search::WebSearchSource {
                title: "Everest".into(),
                url: "https://example.org/everest".into(),
            }],
        ),
    ));
    // Runtime caches the locale at construction. A later settings patch
    // alone would leave the prompt and the tools advertising English only.
    rt_cfg.locale = crate::state::LocaleConfig {
        ui_language: "en".into(),
        spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
        follow_spoken_language: true,
    };
    let runtime = crate::tools::QuackRuntime::new(rt_cfg)?;
    let _ = runtime
        .ctx
        .home_entities_cached(Duration::from_secs(60));
    let (system_instruction, _) = runtime.voice_prompt_and_screen(None);
    let tools = crate::voice::voice_tool_definitions(&runtime);
    let sound = tools.iter().find(|t| t.name == "sounds")
        .and_then(|t| t.parameters.as_ref());
    if !system_instruction.contains("(en, he, ru)")
        || !sound.is_some_and(|schema| schema["properties"]["lang"]["enum"] == json!(["en","he","ru"]))
    {
        return Err("fixture locale unavailable".into());
    }
    Ok((system_instruction, tools))
}

/// Shared strict spike check: returns `true` ONLY when every recorded tool call in a turn is
/// legitimately silent (`conversation_end`).
/// Sound Pack plays (`sounds(play/replay/different)`) MUST speak a brief localized lead-in
/// ("Here's a cat.") before playback, so they require spoken audio just like other tools.
pub fn is_silent_only_spike_tool_calls(calls: &[Value]) -> bool {
    !calls.is_empty()
        && calls
            .iter()
            .all(|tc| tc["name"].as_str().unwrap_or("") == "conversation_end")
}

/// Safe dry-run responder matching real `tools.rs` JSON shapes across all ~21 production facade
/// tools for `0 dB` cloud verification spikes (never mutates real home hardware or opens speakers).
pub(crate) fn mock_prod_facade_tool_response(
    name: &str,
    arguments: &Value,
    last_played_subject: &mut String,
) -> Value {
    match name {
        "sounds" => {
            let action = arguments
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("play");
            // Replay/different refer to the active presentation. A search,
            // failed play or fabricated subject must never change that state.
            let subj = match action {
                "replay" | "different" => last_played_subject.clone(),
                _ => arguments["subject"].as_str().unwrap_or_default().trim().to_owned(),
            };
            if action == "play" && !subj.is_empty() && !subj.eq_ignore_ascii_case("platypus") {
                last_played_subject.clone_from(&subj);
            } else if action == "close" {
                last_played_subject.clear();
            }
            match action {
                "play" | "replay" | "different" if subj.is_empty() =>
                    json!({"ok":false,"error":"missing_subject","presentation":{"playing":false}}),
                "search" => json!({
                    "matches": [{"pack_id": "cat", "title": "Cat"}, {"pack_id": "dog", "title": "Dog"}]
                }),
                "close" => json!({
                    "ok": true,
                    "status": "closed",
                    "presentation": { "playing": false }
                }),
                "create" | "remix" | "answer_request" => json!({
                    "ok": false, "error": "unsupported_action"
                }),
                "ambient" => json!({
                    "ok": true,
                    "status": "ambient_started",
                    "subject": subj,
                    "presentation": { "playing": true }
                }),
                _ if subj.eq_ignore_ascii_case("platypus") => json!({
                    "status": "cache_miss",
                    "ask_parent": crate::sound_requests::question(arguments["lang"].as_str().unwrap_or("en"), false),
                    "subject": "platypus",
                    "presentation": { "playing": false }
                }),
                _ => {
                    let status = match action {
                        "replay" => "replaying",
                        "different" => "playing_alternate",
                        _ => "playing",
                    };
                    json!({
                        "status": status,
                        "presentation": {
                            "presentation_id": 1,
                            "pack_id": subj,
                            "subject": subj,
                            "title": subj,
                            "playing": true
                        }
                    })
                }
            }
        }
        "home_control" => {
            let action = arguments
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("set");
            let entity = arguments
                .get("entity_id")
                .and_then(Value::as_str)
                .unwrap_or("light.kitchen");
            let command = arguments
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("off");
            if action == "list" {
                json!({
                    "entities": [
                        {"entity_id": "light.kitchen", "name": "Kitchen Light", "state": "on"},
                        {"entity_id": "climate.living_room", "name": "Living Room AC", "state": "cool"}
                    ]
                })
            } else {
                json!({
                    "ok": true,
                    "entity_id": entity,
                    "command": command,
                    "state": command
                })
            }
        }
        "timer" => {
            let action = arguments
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("set");
            let duration_secs = arguments
                .get("duration_secs")
                .and_then(Value::as_u64)
                .unwrap_or(120);
            let label = arguments
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("Timer");
            json!({
                "ok": true,
                "action": action,
                "timer": { "id": "t-1", "label": label, "duration_secs": duration_secs, "remaining_secs": duration_secs }
            })
        }
        "weather" => {
            let loc = arguments
                .get("location")
                .and_then(Value::as_str)
                .unwrap_or("Tel Aviv");
            json!({
                "location": loc,
                "available": true, "is_home": arguments.get("location").is_none(),
                "temperature": 24, "unit": "°C",
                "condition": "sunny",
                "high_c": 27,
                "low_c": 19,
                "rain_chance_pct": 10
            })
        }
        "media_stop" => json!({"ok": true, "silent_ack":true, "status":"stopped"}),
        "music" if matches!(arguments["action"].as_str(),
            Some("play" | "pause" | "resume" | "seek" | "stop" | "next" | "previous")) =>
            json!({"ok":true, "silent_ack":true, "status":"applied"}),
        "youtube" if arguments["action"].as_str() == Some("play") =>
            json!({"ok":true, "silent_ack":true, "status":"playing"}),
        "youtube" if matches!(arguments["action"].as_str(),
            Some("pause" | "resume" | "seek" | "close" | "next" | "previous")) =>
            json!({"ok":true, "silent_ack":true, "status":"applied"}),
        "clock_now" => json!({ "local_time": "12:00 PM", "time_24h": "12:00" }),
        "device_control" => json!({
            "ok": true,
            "action": arguments.get("action").and_then(Value::as_str).unwrap_or("status"),
            "volume": 70
        }),
        "web_search" => json!({
            "ok": true,
            "answer": "Mount Everest is 8,849 meters tall.",
            "sources": [{"title": "Everest", "url": "https://example.org/everest"}]
        }),
        "conversation_end" => json!({
            "ok": true,
            "ended": true,
            "instruction": "Turn ended; stay silent."
        }),
        _ => json!({ "ok": true, "tool": name }),
    }
}

fn read_pcm16_wav_bytes(path: &Path) -> Result<Vec<u8>, CodexLiveError> {
    let raw = std::fs::read(path)
        .map_err(|e| CodexLiveError::Transport(format!("read {}: {e}", path.display())))?;
    if raw.len() < 44 || &raw[0..4] != b"RIFF" || &raw[8..12] != b"WAVE" {
        return Err(CodexLiveError::Protocol(format!(
            "{} is not a RIFF/WAVE file",
            path.display()
        )));
    }
    let mut pos = 12usize;
    let mut sample_rate = 16_000u32;
    let mut channels = 1u16;
    let mut bits_per_sample = 16u16;
    let mut data_slice: Option<&[u8]> = None;
    while pos + 8 <= raw.len() {
        let id = &raw[pos..pos + 4];
        let size = u32::from_le_bytes([raw[pos + 4], raw[pos + 5], raw[pos + 6], raw[pos + 7]])
            as usize;
        pos += 8;
        let end = pos.saturating_add(size).min(raw.len());
        if id == b"fmt " && end - pos >= 16 {
            channels = u16::from_le_bytes([raw[pos + 2], raw[pos + 3]]);
            sample_rate =
                u32::from_le_bytes([raw[pos + 4], raw[pos + 5], raw[pos + 6], raw[pos + 7]]);
            bits_per_sample = u16::from_le_bytes([raw[pos + 14], raw[pos + 15]]);
        } else if id == b"data" {
            data_slice = Some(&raw[pos..end]);
            break;
        }
        pos = end + (size & 1);
    }
    let data = data_slice
        .ok_or_else(|| CodexLiveError::Protocol(format!("{} missing data chunk", path.display())))?;
    if bits_per_sample != 16 || channels == 0 {
        return Err(CodexLiveError::Protocol(format!(
            "unsupported WAV format (channels={channels}, bits={bits_per_sample})"
        )));
    }
    let mut mono: Vec<i16> = Vec::with_capacity(data.len() / (2 * channels as usize));
    for frame in data.chunks_exact(2 * channels as usize) {
        mono.push(i16::from_le_bytes([frame[0], frame[1]]));
    }
    let resampled: Vec<i16> = if sample_rate == 16_000 {
        mono
    } else {
        let out_len = ((mono.len() as u64 * 16_000) / sample_rate.max(1) as u64) as usize;
        let mut out = Vec::with_capacity(out_len);
        for i in 0..out_len {
            let src_pos = (i as f64) * (sample_rate as f64) / 16_000.0;
            let idx = (src_pos as usize).min(mono.len().saturating_sub(1));
            out.push(mono[idx]);
        }
        out
    };
    let mut bytes = Vec::with_capacity(resampled.len() * 2);
    for s in resampled {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    Ok(bytes)
}

/// Synthesize a strictly `0 dB` file-only 16 kHz mono WAV fixture for `codex-voice-spike` when
/// `--input-wav` is omitted. Uses macOS `say -o` or Linux `espeak-ng`/`espeak -w` (never opens
/// an audio output device).
fn synthesize_0db_spike_wav(prompt: &str, out_path: &Path) -> Result<std::path::PathBuf, CodexLiveError> {
    let text = prompt.trim();
    if text.is_empty() {
        return Err(CodexLiveError::Protocol("spike prompt must not be empty".into()));
    }
    #[cfg(target_os = "macos")]
    {
        let status = std::process::Command::new("say")
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .args([
                "-v",
                "Samantha",
                "-o",
                &out_path.to_string_lossy(),
                "--file-format",
                "WAVE",
                "--data-format",
                "LEI16@16000",
                text,
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if let Ok(st) = status
            && st.success()
            && out_path.is_file()
        {
            return Ok(out_path.to_path_buf());
        }
    }
    for bin in ["espeak-ng", "espeak"] {
        let status = std::process::Command::new(bin)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .args(["-w", &out_path.to_string_lossy(), text])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if let Ok(st) = status
            && st.success()
            && out_path.is_file()
        {
            return Ok(out_path.to_path_buf());
        }
    }
    Err(CodexLiveError::Protocol(
        "codex-voice-spike on gpt-live-1.2-codex requires --input-wav (or local say/espeak-ng) because GA /live/sessions initiates turns from spoken audio".into(),
    ))
}

/// Run a `0 dB` silent live verification spike against ChatGPT Live (`gpt-live-1.2-codex`):
/// connects via WebRTC + Opus, asks the model to speak a short greeting via commentary, captures
/// returned 24 kHz audio to a WAV file on disk, and disconnects cleanly with zero speaker output.
pub async fn run_codex_voice_spike(
    state_dir: &Path,
    out_dir: &Path,
    voice: &str,
    model: Option<&str>,
) -> Result<CodexVoiceSpikeReport, CodexLiveError> {
    run_codex_voice_spike_with_options(
        state_dir,
        out_dir,
        voice,
        CodexVoiceSpikeOptions {
            model,
            prompt: None,
            input_wav: None,
            followup_wav: None,
            prod_facade: false,
        },
    )
    .await
}

/// Extended `0 dB` silent ChatGPT Live spike supporting custom prompt or 16 kHz spoken WAV input
/// with mock `sounds` + `clock_now` tools to verify live client delegation end to end.
pub async fn run_codex_voice_spike_with_options(
    state_dir: &Path,
    out_dir: &Path,
    voice: &str,
    spike_opts: CodexVoiceSpikeOptions<'_>,
) -> Result<CodexVoiceSpikeReport, CodexLiveError> {
    std::fs::create_dir_all(out_dir)
        .map_err(|e| CodexLiveError::Transport(format!("create out_dir: {e}")))?;

    let resolved_voice = resolve_chatgpt_live_voice(voice).to_string();
    let requested_model = requested_live_model(spike_opts.model.unwrap_or_default());

    let (system_instruction, tools) = if spike_opts.prod_facade {
        build_prod_facade_spike_config(out_dir).map_err(CodexLiveError::Transport)?
    } else {
        let tools = if spike_opts.input_wav.is_some() {
            // Mirror production `voice_facade` terse descriptions so `to_responses_tools` enrichment
            // and `DEFAULT_VOICE_RULES_MD` are verified end-to-end against real cloud models.
            vec![
                ToolDefinition {
                    name: "sounds".to_string(),
                    description: Some("Sounds.".to_string()),
                    parameters: Some(json!({
                        "type": "object",
                        "properties": {
                            "action": { "type": "string", "enum": ["play", "search", "ambient", "replay", "different", "close"] },
                            "subject": { "type": "string" },
                            "lang": { "type": "string", "enum": ["en", "he", "ru"] }
                        },
                        "required": ["action"]
                    })),
                },
                ToolDefinition {
                    name: "clock_now".to_string(),
                    description: Some("Current time.".to_string()),
                    parameters: Some(json!({ "type": "object", "properties": {} })),
                },
                ToolDefinition {
                    name: "conversation_end".to_string(),
                    description: Some("End turn silently.".to_string()),
                    parameters: Some(json!({
                        "type": "object",
                        "properties": {
                            "reason": { "type": "string", "enum": ["done", "not_addressed"] }
                        },
                        "required": ["reason"]
                    })),
                },
            ]
        } else {
            Vec::new()
        };
        let prompt = format!(
            "You are Quack, a calm smart-display voice assistant.\n\n\
# Language & Locale\n\
- spoken_languages: English, Hebrew, Russian (en, he, ru)\n\
- follow_spoken_language: true\n\n\
# Voice Rules\n{}",
            crate::prompt::DEFAULT_VOICE_RULES_MD
        );
        (prompt, tools)
    };

    let cfg = VoiceSessionConfig {
        model: requested_model.to_string(),
        system_instruction,
        voice: resolved_voice.clone(),
        tools,
        manual_vad: false,
    };

    let session = OpenAiCodexLiveSession::connect_from_state_dir(
        state_dir,
        cfg,
        CodexVoiceConnectOptions::default(),
    )
    .await?;

    let silence_frame = vec![0u8; OPUS_UPLINK_FRAME_BYTES_16K];
    if let Some(wav_in) = spike_opts.input_wav {
        let pcm_in = read_pcm16_wav_bytes(wav_in)?;
        for _ in 0..10 {
            let _ = session.send_pcm16_16k(&silence_frame).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        for chunk in pcm_in.chunks(OPUS_UPLINK_FRAME_BYTES_16K) {
            let _ = session.send_pcm16_16k(chunk).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        for _ in 0..50 {
            let _ = session.send_pcm16_16k(&silence_frame).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    } else {
        // GA `/live/sessions` initiates turns from spoken audio (commentary requires a server
        // delegation_id), so synthesize a silent `0 dB` file-only 16 kHz spoken fixture using
        // macOS `say` or Linux `espeak-ng` when `--input-wav` is omitted.
        let prompt = spike_opts
            .prompt
            .unwrap_or("Hi Quack, say hello in three words.");
        let synth_wav = out_dir.join(format!(".quack-spike-input-{}.wav", uuid::Uuid::new_v4()));
        let synthesized = synthesize_0db_spike_wav(prompt, &synth_wav)?;
        let pcm_in = read_pcm16_wav_bytes(&synthesized)?;
        let _ = std::fs::remove_file(&synthesized);
        for _ in 0..10 {
            let _ = session.send_pcm16_16k(&silence_frame).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        for chunk in pcm_in.chunks(OPUS_UPLINK_FRAME_BYTES_16K) {
            let _ = session.send_pcm16_16k(chunk).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        for _ in 0..50 {
            let _ = session.send_pcm16_16k(&silence_frame).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    let mut pcm24k = Vec::new();
    let mut input_transcript = String::new();
    let mut output_transcript = String::new();
    let mut tool_calls = Vec::new();
    let mut errors = Vec::new();
    let mut turns: Vec<Value> = Vec::new();
    let mut last_played_subject = String::from("cat");

    let run_turn = |turn_wav: Option<&Path>, is_followup: bool| {
        (turn_wav.map(Path::to_path_buf), is_followup)
    };
    let mut pending_turns: Vec<(Option<std::path::PathBuf>, bool)> = vec![run_turn(None, false)];
    if let Some(fu) = spike_opts.followup_wav {
        pending_turns.push(run_turn(Some(fu), true));
    }

    for (maybe_wav, is_followup) in pending_turns {
        if let Some(wav_in) = maybe_wav {
            // Wait briefly between turns so any muted direct Turn 1 finishes cleanly on WebRTC.
            for _ in 0..25 {
                let _ = session.send_pcm16_16k(&silence_frame).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let pcm_in = read_pcm16_wav_bytes(&wav_in)?;
            for chunk in pcm_in.chunks(OPUS_UPLINK_FRAME_BYTES_16K) {
                let _ = session.send_pcm16_16k(chunk).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            for _ in 0..50 {
                let _ = session.send_pcm16_16k(&silence_frame).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        let mut turn_pcm24k = Vec::new();
        let mut turn_in = String::new();
        let mut turn_out = String::new();
        let mut turn_tools = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut last_audio_at: Option<Instant> = None;

        while Instant::now() < deadline {
            // Keep WebRTC uplink alive with silent frames while waiting for cloud response.
            let _ = session.send_pcm16_16k(&silence_frame).await;
            match session.next_event(Duration::from_millis(250)).await {
                Ok(Some(VoiceEvent::AudioPcm24k(chunk))) => {
                    turn_pcm24k.extend_from_slice(&chunk);
                    pcm24k.extend_from_slice(&chunk);
                    last_audio_at = Some(Instant::now());
                }
                Ok(Some(VoiceEvent::InputTranscript(t))) => {
                    turn_in.push_str(&t);
                }
                Ok(Some(VoiceEvent::InputTranscriptComplete(Some(t)))) => {
                    if turn_in.trim().is_empty() {
                        turn_in = t;
                    }
                }
                Ok(Some(VoiceEvent::OutputTranscript(t))) => {
                    turn_out.push_str(&t);
                }
                Ok(Some(VoiceEvent::ToolCall {
                    call_id,
                    name,
                    arguments,
                })) => {
                    let record = json!({
                        "call_id": call_id,
                        "name": name,
                        "arguments": arguments,
                    });
                    turn_tools.push(record.clone());
                    tool_calls.push(record);
                    // Mirror REAL production `tools.rs` JSON shape across all facade tools.
                    let mock_resp = mock_prod_facade_tool_response(
                        &name,
                        &arguments,
                        &mut last_played_subject,
                    );
                    let _ = session.send_tool_response(&call_id, &name, mock_resp).await;
                }
                Ok(Some(VoiceEvent::TurnComplete)) => {
                    if !turn_pcm24k.is_empty() || !turn_tools.is_empty() {
                        break;
                    }
                }
                Ok(Some(VoiceEvent::Error(e))) => {
                    errors.push(e);
                    break;
                }
                Ok(None) => break,
                Ok(Some(_)) => {}
                Err(e) if e.contains("next_event timed out") => {
                    if let Some(t) = last_audio_at
                        && t.elapsed() > Duration::from_millis(6000)
                    {
                        break;
                    }
                }
                Err(e) => {
                    errors.push(e);
                    break;
                }
            }
        }
        if !turn_in.trim().is_empty() {
            if !input_transcript.is_empty() {
                input_transcript.push_str(" | ");
            }
            input_transcript.push_str(turn_in.trim());
        }
        if !turn_out.trim().is_empty() {
            if !output_transcript.is_empty() {
                output_transcript.push_str(" | ");
            }
            output_transcript.push_str(turn_out.trim());
        }
        if spike_opts.followup_wav.is_some() {
            turns.push(json!({
                "turn": if is_followup { 2 } else { 1 },
                "input_transcript": turn_in.trim(),
                "output_transcript": turn_out.trim(),
                "tool_calls": turn_tools,
                "audio_ms": (turn_pcm24k.len() / 2) * 1000 / 24_000,
            }));
        }
        if !errors.is_empty() {
            break;
        }
    }

    let call_id = session.call_id().to_string();
    let attested = session.attested_model();
    let _ = session.close().await;

    let wav_path = out_dir.join("codex-voice-spike.wav");
    let stats = crate::voice::write_and_analyze_pcm16_wav(&wav_path, &pcm24k, 24_000)
        .map_err(CodexLiveError::Transport)?;
    let (reported_model, model_source) = match attested {
        Some(m) => (m, "server_attested"),
        None => (requested_model.to_string(), "request"),
    };
    Ok(CodexVoiceSpikeReport {
        call_id,
        model: reported_model,
        model_source,
        voice: resolved_voice,
        connected: true,
        input_transcript: input_transcript.trim().to_string(),
        output_transcript: output_transcript.trim().to_string(),
        tool_calls,
        audio_wav_path: wav_path.display().to_string(),
        audio_stats: stats,
        errors,
        turns,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    mod ownership;
    mod timer;

    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn normalizes_voice_catalog_and_builds_session_json() {
        assert_eq!(resolve_chatgpt_live_voice("Kore"), "sol");
        assert_eq!(resolve_chatgpt_live_voice("cedar"), "sol");
        assert_eq!(resolve_chatgpt_live_voice("EMBER"), "ember");
        assert_eq!(resolve_chatgpt_live_voice("juniper"), "juniper");

        let cfg = VoiceSessionConfig {
            model: "models/gemini-4-live".into(),
            system_instruction: "Be brief.".into(),
            voice: "Aoede".into(),
            tools: Vec::new(),
            manual_vad: false,
        };
        let payload = build_chatgpt_live_session_json(&cfg);
        assert_eq!(payload["model"], DEFAULT_CODEX_LIVE_MODEL);
        let padded = VoiceSessionConfig {
            model: "  models/gemini-4-live  ".into(),
            ..cfg.clone()
        };
        assert_eq!(
            build_chatgpt_live_session_json(&padded)["model"],
            DEFAULT_CODEX_LIVE_MODEL
        );
        assert_eq!(payload["audio"]["output"]["voice"], "sol");
        for (requested, actual, form) in [
            ("Aoede", "sol", "neutrally"),
            ("Juniper", "juniper", "feminine forms for yourself"),
            ("Cove", "cove", "masculine forms for yourself"),
        ] {
            let frame = build_chatgpt_live_session_json(&VoiceSessionConfig {
                voice: requested.into(),
                ..cfg.clone()
            });
            assert_eq!(frame["audio"]["output"]["voice"], actual);
            let rules = frame["input"][0]["content"][0]["text"].as_str().unwrap();
            assert!(rules.contains(form) && rules.contains("להשמיע שוב?"));
        }
        assert_eq!(payload["speech_eagerness"], "medium");
        assert_eq!(payload["delegation"], json!({"type": "client"}));
        assert!(payload.get("instructions").is_none());
        assert_eq!(payload["input"][0]["role"], "developer");
        assert!(
            payload["input"][0]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Be brief.")
        );
        // Persisted legacy 1.1 configs automatically upgrade to GA 1.2.
        assert_eq!(
            requested_live_model("gpt-live-1.1-codex"),
            DEFAULT_CODEX_LIVE_MODEL
        );

        // Full Quack Gemini prompt must be stripped of `# Voice Rules` / `"NEVER imitate"`
        // so `gpt-live-1.2-codex` delegates instead of refusing, while preserving locale & room.
        let full_prompt = "\
You are Quack.\n\n\
# Language & Locale\n\
- spoken_languages: English, Hebrew, Russian (en, he, ru)\n\
- follow_spoken_language: true\n\
- Pass the utterance's ISO-639-1 code in `lang` on `sounds`, `canvas_show` and `web_search`.\n\n\
# Voice Rules\n\
- Call `sounds` with action=\"play\". NEVER imitate the sound yourself.\n\n\
# Live Device State\n\
- room: Office\n\
- active_app: clock\n";
        let voice_instr = build_delegation_voice_instructions(full_prompt);
        assert!(voice_instr.contains("spoken_languages: English, Hebrew, Russian"));
        assert!(voice_instr.contains("- room: Office"));
        assert!(voice_instr.contains("## Backend use and steering"));
        assert!(voice_instr.contains("NEVER answer ANY question or request from your own knowledge"));
        assert!(voice_instr.contains(r#"NEVER answer "Meow""#));
        assert!(!voice_instr.contains("\\\""));
        assert!(!voice_instr.contains("# Voice Rules"));
        assert!(!voice_instr.contains("NEVER imitate the sound yourself"));
        assert!(!voice_instr.contains("ISO-639-1 code in `lang`"));

        // Responses tools normalize None description/parameters into valid JSON (no nulls)
        // and expand terse Gemini facade descriptions like `"Sounds."` for OpenAI Responses.
        let tools = to_responses_tools(&[
            ToolDefinition {
                name: "custom_noop".into(),
                description: None,
                parameters: None,
            },
            ToolDefinition {
                name: "sounds".into(),
                description: Some("Sounds.".into()),
                parameters: None,
            },
        ]);
        assert_eq!(tools[0]["description"], "");
        assert_eq!(tools[0]["parameters"]["type"], "object");
        assert!(
            tools[1]["description"]
                .as_str()
                .unwrap()
                .contains("what sound does X make?")
        );
    }

    #[test]
    fn extracts_chatgpt_voice_limit_notice_and_fallback_eligibility() {
        let raw = json!({
            "voice_limit_message": {
                "description_markdown": "Voice is unavailable until usage resets in 6 hours."
            }
        })
        .to_string();
        let detail = extract_chatgpt_vendor_detail(&raw);
        assert_eq!(detail, "Voice is unavailable until usage resets in 6 hours.");

        let quota = CodexLiveError::QuotaExhausted {
            status: 429,
            detail,
        };
        assert!(quota.is_fallback_eligible());
        assert!(
            CodexLiveError::AuthRefused {
                status: 403,
                detail: "denied".into()
            }
            .is_fallback_eligible()
        );
        assert!(CodexLiveError::Transport("timeout".into()).is_fallback_eligible());
        assert!(!CodexLiveError::Protocol("bad frame".into()).is_fallback_eligible());
    }

    #[test]
    fn opus_16k_encode_to_24k_decode_roundtrip_preserves_tone_energy() {
        let mut enc = OpusEncoder::new(16_000, 1, OpusApplication::Voip).unwrap();
        let mut dec = OpusDecoder::new(24_000, 1).unwrap();
        let mut pkt = vec![0u8; MAX_PACKET_BYTES];
        let mut out = vec![0i16; OPUS_DECODE_MAX_SAMPLES_24K];

        let mut total_energy: f64 = 0.0;
        let mut total_decoded = 0usize;
        for frame_idx in 0..5 {
            let mut pcm = [0i16; OPUS_UPLINK_FRAME_SAMPLES_16K];
            for (i, sample) in pcm.iter_mut().enumerate() {
                let t = (frame_idx * OPUS_UPLINK_FRAME_SAMPLES_16K + i) as f64 / 16_000.0;
                *sample = (12_000.0 * (2.0 * std::f64::consts::PI * 440.0 * t).sin()) as i16;
            }
            let n = enc
                .encode_s16(&pcm, OPUS_UPLINK_FRAME_SAMPLES_16K, &mut pkt)
                .unwrap();
            assert!(n > 0);
            let decoded = dec
                .decode_s16(&pkt[..n], OPUS_DECODE_MAX_SAMPLES_24K, &mut out)
                .unwrap();
            assert_eq!(decoded, 480, "20 ms @ 24 kHz must decode to 480 samples");
            for &s in &out[..decoded] {
                total_energy += (s as f64) * (s as f64);
            }
            total_decoded += decoded;
        }
        let rms = (total_energy / total_decoded as f64).sqrt();
        assert!(rms > 1500.0, "expected audible decoded tone RMS, got {rms}");
    }

    #[test]
    fn parses_codex_responses_sse_function_call_and_text() {
        let sse = concat!(
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"fc_1\",\"name\":\"home.set_light\",\"arguments\":\"{\\\"room\\\":\\\"kitchen\\\",\\\"on\\\":true}\"}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n"
        );
        let step = parse_codex_responses_sse(sse).unwrap();
        assert_eq!(step.function_calls.len(), 1);
        assert_eq!(step.function_calls[0].call_id, "fc_1");
        assert_eq!(step.function_calls[0].name, "home.set_light");
        assert_eq!(step.function_calls[0].arguments["room"], "kitchen");

        let sse2 = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Kitchen lights \"}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"are on.\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n"
        );
        let step2 = parse_codex_responses_sse(sse2).unwrap();
        assert_eq!(step2.spoken_text, "Kitchen lights are on.");
        assert!(step2.function_calls.is_empty());

        // Truncated SSE without `response.completed` or `[DONE]` MUST fail as Transport so
        // `CodexResponsesClient::run_step` retries safely instead of returning an empty reply.
        let truncated_sse = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Partial\"}\n\n"
        );
        assert!(matches!(
            parse_codex_responses_sse(truncated_sse),
            Err(CodexLiveError::Transport(_))
        ));

        // Malformed / truncated tool JSON arguments MUST be rejected (never silently coerced to `{}`).
        let bad_args_sse = concat!(
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"fc_bad\",\"name\":\"sounds\",\"arguments\":\"{\\\"action\\\":\\\"play\\\",\\\"subject\\\":\\\"ca\"}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n"
        );
        assert!(matches!(
            parse_codex_responses_sse(bad_args_sse),
            Err(CodexLiveError::Protocol(_))
        ));

        // Non-object tool arguments (arrays/scalars) MUST be rejected.
        let array_args_sse = concat!(
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"fc_arr\",\"name\":\"sounds\",\"arguments\":\"[1,2,3]\"}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n"
        );
        assert!(matches!(
            parse_codex_responses_sse(array_args_sse),
            Err(CodexLiveError::Protocol(_))
        ));

        // Corrupted SSE JSON event payload MUST fail as Transport (triggering retry), never silently ignored.
        let bad_json_sse = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"unterminated\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n"
        );
        assert!(matches!(
            parse_codex_responses_sse(bad_json_sse),
            Err(CodexLiveError::Transport(_))
        ));
    }

    #[tokio::test]
    async fn full_loopback_webrtc_opus_and_delegated_tool_call_roundtrip() {
        ensure_str0m_crypto();

        // 1. Spawn a mock Codex `/responses` HTTP server (round 1 -> tool call, round 2 -> spoken answer).
        let brain_round = Arc::new(AtomicUsize::new(0));
        let brain_round_srv = Arc::clone(&brain_round);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let brain_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let round_c = Arc::clone(&brain_round_srv);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let round = round_c.fetch_add(1, Ordering::SeqCst);
                    let sse = if round == 0 {
                        concat!(
                            "event: response.output_item.done\n",
                            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"call_light_1\",\"name\":\"home.light\",\"arguments\":\"{\\\"on\\\":true}\"}}\n\n",
                            "event: response.completed\n",
                            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n"
                        )
                    } else {
                        assert!(
                            req.contains("function_call_output") && req.contains("call_light_1"),
                            "round 2 must include function_call_output"
                        );
                        concat!(
                            "event: response.output_text.delta\n",
                            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Done, kitchen light is on.\"}\n\n",
                            "event: response.completed\n",
                            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n"
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                        sse.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        // 2. Spawn a local str0m WebRTC peer acting as OpenAI's SFU.
        let (commentary_tx, mut commentary_rx) = mpsc::channel::<Value>(16);
        let cfg = VoiceSessionConfig {
            model: DEFAULT_CODEX_LIVE_MODEL.into(),
            system_instruction: "Test prompt".into(),
            voice: "sol".into(),
            tools: vec![ToolDefinition {
                name: "home.light".into(),
                description: Some("Toggle light".into()),
                parameters: Some(json!({"type": "object", "properties": {"on": {"type": "boolean"}}})),
            }],
            manual_vad: false,
        };
        let opts = CodexVoiceConnectOptions {
            base_url: format!("http://{brain_addr}"),
            brain_model: DEFAULT_CODEX_BRAIN_MODEL.into(),
            ready_timeout: Duration::from_secs(10),
            loopback_only: true,
            ..Default::default()
        };

        let session = OpenAiCodexLiveSession::connect_with_signaler(
            "test-token",
            cfg,
            opts,
            move |offer_sdp| async move {
                let server_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                let server_addr = server_udp.local_addr().unwrap();
                let mut server_rtc = RtcConfig::new().build(Instant::now());
                server_rtc
                    .add_local_candidate(Candidate::host(server_addr, "udp").unwrap());

                let offer = str0m::change::SdpOffer::from_sdp_string(&offer_sdp).unwrap();
                let answer = server_rtc.sdp_api().accept_offer(offer).unwrap();
                let answer_sdp = answer.to_sdp_string();

                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let mut server_audio_mid: Option<Mid> = None;
                    let mut enc = OpusEncoder::new(16_000, 1, OpusApplication::Voip).unwrap();
                    let mut pkt = vec![0u8; MAX_PACKET_BYTES];
                    let mut sent_delegation = false;
                    let mut got_commentary = false;
                    let mut sent_audio = false;
                    let mut server_dc: Option<ChannelId> = None;
                    let deadline = Instant::now() + Duration::from_secs(10);

                    while Instant::now() < deadline {
                        let timeout = loop {
                            match server_rtc.poll_output() {
                                Ok(Output::Timeout(at)) => break at,
                                Ok(Output::Transmit(tx)) => {
                                    let _ = server_udp.send_to(&tx.contents, tx.destination).await;
                                }
                                Ok(Output::Event(ev)) => match ev {
                                    RtcEvent::MediaAdded(ma) => {
                                        if ma.kind == MediaKind::Audio {
                                            server_audio_mid = Some(ma.mid);
                                        }
                                    }
                                    RtcEvent::ChannelOpen(cid, _label) => {
                                        server_dc = Some(cid);
                                        if let Some(mut ch) = server_rtc.channel(cid) {
                                            let _ = ch.write(
                                                false,
                                                br#"{"type":"session.started","session":{"id":"rtc_loopback_1"}}"#,
                                            );
                                            let _ = ch.write(
                                                false,
                                                br#"{"type":"session.input_transcript.delta","delta":"Turn on the kitchen light"}"#,
                                            );
                                        }
                                    }
                                    RtcEvent::ChannelData(cd) => {
                                        if let Ok(text) = std::str::from_utf8(&cd.data)
                                            && let Ok(val) = serde_json::from_str::<Value>(text)
                                        {
                                            if val["type"] == "session.commentary.append" {
                                                got_commentary = true;
                                                let _ = commentary_tx.send(val.clone()).await;
                                            }
                                            if val["type"] == "session.close" {
                                                return;
                                            }
                                        }
                                    }
                                    _ => {}
                                },
                                Err(_) => return,
                            }
                        };

                        if got_commentary
                            && !sent_audio
                            && let Some(mid) = server_audio_mid
                            && server_dc.is_some()
                            && let Some(writer) = server_rtc.writer(mid)
                        {
                            let opus_pt = writer
                                .payload_params()
                                .find(|p| p.spec().codec == Codec::Opus)
                                .map(|p| p.pt());
                            if let Some(pt) = opus_pt {
                                let mut tone = [0i16; OPUS_UPLINK_FRAME_SAMPLES_16K];
                                for (i, s) in tone.iter_mut().enumerate() {
                                    *s = (10_000.0 * (2.0 * std::f64::consts::PI * 440.0 * (i as f64 / 16_000.0)).sin()) as i16;
                                }
                                let n = enc.encode_s16(&tone, OPUS_UPLINK_FRAME_SAMPLES_16K, &mut pkt).unwrap();
                                let _ = writer.write(
                                    pt,
                                    Instant::now(),
                                    MediaTime::new(0, Frequency::FORTY_EIGHT_KHZ),
                                    pkt[..n].to_vec(),
                                );
                                sent_audio = true;
                            }
                        }

                        if !sent_delegation
                            && let Some(cid) = server_dc
                            && let Some(mut ch) = server_rtc.channel(cid)
                        {
                            let _ = ch.write(
                                false,
                                br#"{"type":"session.delegation.created","delegation":{"id":"del_42","type":"delegation","target":"client"}}"#,
                            );
                            sent_delegation = true;
                        }

                        let wait = timeout.saturating_duration_since(Instant::now());
                        if wait.is_zero() {
                            let _ = server_rtc.handle_input(Input::Timeout(Instant::now()));
                            continue;
                        }
                        tokio::select! {
                            _ = tokio::time::sleep(wait.min(Duration::from_millis(25))) => {
                                let _ = server_rtc.handle_input(Input::Timeout(Instant::now()));
                            }
                            Ok((n, src)) = server_udp.recv_from(&mut buf) => {
                                if let Ok(contents) = buf[..n].try_into() {
                                    let _ = server_rtc.handle_input(Input::Receive(
                                        Instant::now(),
                                        Receive {
                                            proto: Protocol::Udp,
                                            source: src,
                                            destination: server_addr,
                                            contents,
                                        },
                                    ));
                                }
                            }
                        }
                    }
                });

                Ok(("rtc_loopback_1".to_string(), answer_sdp))
            },
        )
        .await
        .expect("loopback WebRTC connect must succeed");

        assert_eq!(session.call_id(), "rtc_loopback_1");

        // First event MUST be SessionReady so the voice bridge opens mic uplink immediately!
        assert!(
            matches!(
                session.next_event(Duration::from_secs(1)).await.unwrap(),
                Some(VoiceEvent::SessionReady)
            ),
            "OpenAiCodexLiveSession must yield SessionReady on first next_event() after connect()"
        );

        // 3. Verify we receive InputTranscript + ToolCall from the Codex brain!
        let mut saw_transcript = false;
        let mut saw_tool_call = None;
        let loop_deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < loop_deadline && (!saw_transcript || saw_tool_call.is_none()) {
            match session.next_event(Duration::from_millis(200)).await {
                Ok(Some(ev)) => match ev {
                    VoiceEvent::InputTranscript(t) => {
                        if t.contains("kitchen light") {
                            saw_transcript = true;
                        }
                    }
                    VoiceEvent::ToolCall {
                        call_id,
                        name,
                        arguments,
                    } => {
                        saw_tool_call = Some((call_id, name, arguments));
                    }
                    _ => {}
                },
                Ok(None) => break,
                Err(e) if e.contains("next_event timed out") => continue,
                Err(e) => panic!("unexpected next_event error: {e}"),
            }
        }
        assert!(saw_transcript, "must emit InputTranscript from oai-events");
        let (call_id, name, args) = saw_tool_call.expect("must emit ToolCall from Codex brain");
        assert_eq!(call_id, "call_light_1");
        assert_eq!(name, "home.light");
        assert_eq!(args["on"], true);

        // 4. Send tool response, verify Codex brain replies with delegation.context.append,
        //    AND verify post-append Opus downlink unmutes and decodes cleanly to 24 kHz PCM!
        session
            .send_tool_response_batch(vec![(
                call_id,
                name,
                json!({"status": "ok", "state": "on"}),
            )])
            .await
            .unwrap();

        let mut saw_audio = false;
        let audio_deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < audio_deadline && !saw_audio {
            match session.next_event(Duration::from_millis(200)).await {
                Ok(Some(VoiceEvent::AudioPcm24k(pcm))) if !pcm.is_empty() => saw_audio = true,
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) if e.contains("next_event timed out") => continue,
                Err(e) => panic!("unexpected next_event error waiting for post-append audio: {e}"),
            }
        }
        assert!(saw_audio, "must decode post-delegation WebRTC Opus audio to PCM24k");

        let commentary = tokio::time::timeout(Duration::from_secs(5), commentary_rx.recv())
            .await
            .expect("timed out waiting for commentary")
            .expect("commentary frame");
        assert_eq!(commentary["type"], "session.commentary.append");
        assert_eq!(commentary["delegation_id"], "del_42");
        assert_eq!(commentary["content"], "[COMPLETE] Done, kitchen light is on.");

        session.close().await.unwrap();
    }

    async fn parallel_batch_brain() -> SocketAddr {
        // Mock /responses brain:
        // - Step 1 returns a 2-call parallel batch: `[conversation_end(not_addressed), timer(set)]`.
        // - Step 2 (after both outputs arrive) replies with final commentary.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let brain_addr = listener.local_addr().unwrap();
        let brain_step = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let brain_step_srv = Arc::clone(&brain_step);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let step_c = Arc::clone(&brain_step_srv);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 32768];
                    let _ = sock.read(&mut buf).await;
                    let step = step_c.fetch_add(1, Ordering::SeqCst);
                    let sse = if step == 0 {
                        concat!(
                            "event: response.completed\n",
                            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[",
                            "{\"type\":\"function_call\",\"call_id\":\"c-na\",\"name\":\"conversation_end\",\"arguments\":\"{\\\"reason\\\":\\\"not_addressed\\\"}\"},",
                            "{\"type\":\"function_call\",\"call_id\":\"c-timer\",\"name\":\"timer\",\"arguments\":\"{\\\"action\\\":\\\"set\\\",\\\"duration_secs\\\":60}\"}",
                            "]}}\n\n"
                        )
                    } else {
                        concat!(
                            "event: response.output_text.delta\n",
                            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Timer set for one minute.\"}\n\n",
                            "event: response.completed\n",
                            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n"
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                        sse.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        brain_addr
    }

    pub(crate) fn is_ga_complete(frame: &Value) -> bool {
        frame["type"] == "session.commentary.append"
            && frame["delegation_id"].as_str().is_some_and(|s| !s.is_empty())
            && frame["content"]
                .as_str()
                .is_some_and(|s| s.starts_with("[COMPLETE] "))
    }

    pub(crate) fn is_ga_status(frame: &Value) -> bool {
        frame["type"] == "session.commentary.append"
            && frame["delegation_id"].as_str().is_some_and(|s| !s.is_empty())
            && frame["content"]
                .as_str()
                .is_some_and(|s| s.starts_with("[STATUS] "))
    }

    pub(crate) fn ga_complete_text(frame: &Value) -> &str {
        frame["content"]
            .as_str()
            .and_then(|s| s.strip_prefix("[COMPLETE] "))
            .unwrap_or("")
    }

    /// A provider whose 20 ms audio packets have the peak level that the test asks for.
    pub(crate) async fn codex_data_channel_frames(
        base_url: String,
        tools: Vec<ToolDefinition>,
    ) -> (
        OpenAiCodexLiveSession,
        mpsc::Sender<Vec<&'static str>>,
        mpsc::Receiver<Value>,
        mpsc::Sender<i16>,
    ) {
        let (wire_tx, mut wire_rx) = mpsc::channel::<Vec<&'static str>>(16);
        let (commentary_tx, commentary_rx) = mpsc::channel::<Value>(32);
        let (audio_tx, mut audio_rx) = mpsc::channel::<i16>(64);
        let cfg = VoiceSessionConfig {
            model: DEFAULT_CODEX_LIVE_MODEL.into(),
            system_instruction: "Test parallel batch.".into(),
            voice: "sol".into(),
            tools,
            manual_vad: false,
        };
        let opts = CodexVoiceConnectOptions {
            base_url,
            brain_model: DEFAULT_CODEX_BRAIN_MODEL.into(),
            ready_timeout: Duration::from_secs(10),
            loopback_only: true,
            ..Default::default()
        };

        let session = OpenAiCodexLiveSession::connect_with_signaler(
            "test-loopback-jwt",
            cfg,
            opts,
            move |offer_sdp: String| async move {
                let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                let srv_addr = udp.local_addr().unwrap();
                let mut rtc = RtcConfig::new().build(Instant::now());
                rtc.add_local_candidate(Candidate::host(srv_addr, "udp").unwrap());
                let offer = str0m::change::SdpOffer::from_sdp_string(&offer_sdp).unwrap();
                let answer = rtc.sdp_api().accept_offer(offer).unwrap();
                let answer_sdp = answer.to_sdp_string();

                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let mut dc_id: Option<ChannelId> = None;
                    let mut audio_mid = None;
                    let mut ticks = 0;
                    let mut encoder = OpusEncoder::new(24_000, 1, OpusApplication::Voip).unwrap();
                    loop {
                        let next_timeout = loop {
                            match rtc.poll_output() {
                                Ok(Output::Timeout(at)) => break at,
                                Ok(Output::Transmit(tx)) => {
                                    let _ = udp.send_to(&tx.contents, tx.destination).await;
                                }
                                Ok(Output::Event(ev)) => match ev {
                                    RtcEvent::MediaAdded(m) if m.kind == MediaKind::Audio => {
                                        audio_mid = Some(m.mid);
                                    }
                                    RtcEvent::ChannelOpen(cid, _) => {
                                        dc_id = Some(cid);
                                        if let Some(mut ch) = rtc.channel(cid) {
                                            let _ = ch.write(false, br#"{"type":"session.started"}"#);
                                        }
                                    }
                                    RtcEvent::ChannelData(cd) => {
                                        if let Ok(text) = std::str::from_utf8(&cd.data)
                                            && let Ok(v) = serde_json::from_str::<Value>(text)
                                        {
                                            if v.get("type").and_then(Value::as_str)
                                                == Some("session.commentary.append")
                                            {
                                                let _ = commentary_tx.send(v.clone()).await;
                                            }
                                            if v.get("type").and_then(Value::as_str) == Some("session.close") {
                                                return;
                                            }
                                        }
                                    }
                                    _ => {}
                                },
                                Err(_) => return,
                            }
                        };
                        let wait = next_timeout.saturating_duration_since(Instant::now());
                        tokio::select! {
                            biased;
                            Some(peak) = audio_rx.recv() => {
                                let writer = rtc.writer(audio_mid.expect("audio negotiated")).unwrap();
                                let pt = writer.payload_params().find(|p| p.spec().codec == Codec::Opus).unwrap().pt();
                                let mut packet = vec![0u8; MAX_PACKET_BYTES];
                                let pcm: [i16; 480] = std::array::from_fn(|i| {
                                    (f32::from(peak) * (i as f32 * std::f32::consts::TAU / 60.0).sin()) as i16
                                });
                                let n = encoder.encode_s16(&pcm, pcm.len(), &mut packet).unwrap();
                                packet.truncate(n);
                                let mt = MediaTime::new(ticks, Frequency::FORTY_EIGHT_KHZ);
                                ticks += OPUS_RTP_TICKS_PER_20MS;
                                writer.write(pt, Instant::now(), mt, packet).unwrap();
                            }
                            Some(frames) = wire_rx.recv() => {
                                let mut ch = rtc.channel(dc_id.expect("session ready")).unwrap();
                                for frame in frames {
                                    assert!(ch.write(false, frame.as_bytes()).unwrap());
                                }
                            }
                            _ = tokio::time::sleep(wait.min(Duration::from_millis(20))) => {
                                let _ = rtc.handle_input(Input::Timeout(Instant::now()));
                            }
                            Ok((n, src)) = udp.recv_from(&mut buf) => {
                                if let Ok(contents) = buf[..n].try_into() {
                                    let _ = rtc.handle_input(Input::Receive(Instant::now(), Receive {
                                        proto: Protocol::Udp,
                                        source: src,
                                        destination: srv_addr,
                                        contents,
                                    }));
                                }
                            }
                        }
                    }
                });
                Ok(("rtc_par_1".to_string(), answer_sdp))
            },
        )
        .await
        .unwrap();

        (session, wire_tx, commentary_rx, audio_tx)
    }

    pub(crate) async fn codex_data_channel(
        base_url: String,
        tools: Vec<ToolDefinition>,
    ) -> (
        OpenAiCodexLiveSession,
        mpsc::Sender<Vec<&'static str>>,
        mpsc::Receiver<Value>,
        mpsc::Sender<()>,
    ) {
        let (session, wire_tx, commentary_rx, frame_tx) =
            codex_data_channel_frames(base_url, tools).await;
        let (audio_tx, mut audio_rx) = mpsc::channel::<()>(16);
        tokio::spawn(async move {
            while audio_rx.recv().await.is_some() {
                if frame_tx.send(8_000).await.is_err() {
                    break;
                }
            }
        });
        (session, wire_tx, commentary_rx, audio_tx)
    }

    #[tokio::test]
    async fn delegated_protocol_is_never_sent_to_speech_or_replayed_as_a_tool() {
        use VoiceEvent::*;
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 16384];
            let _ = sock.read(&mut request).await.unwrap();
            let data = json!({"type":"response.output_text.delta",
                "delta":"{\"name\":\"timer\",\"arguments\":{\"duration_secs\":60}}"});
            let sse = format!(
                "event: response.output_text.delta\ndata: {data}\n\nevent: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{\"output\":[]}}}}\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });
        let (session, wire, mut context, _) =
            codex_data_channel(format!("http://{addr}"), vec![]).await;
        assert!(matches!(next_loopback_event(&session).await, SessionReady));
        wire.send(vec![
            r#"{"type":"session.delegation.created","delegation":{"id":"question","request":"Tell me a fact about frogs"}}"#,
        ]).await.unwrap();
        loop {
            match next_loopback_event(&session).await {
                InputSpeechEnded
                | InputDelegated
                | InputTranscript(_)
                | InputTranscriptComplete(_) => {}
                ToolSpeechBlocked => break,
                other => panic!("protocol escaped as {other:?}"),
            }
        }
        assert!(matches!(next_loopback_event(&session).await, TurnComplete));
        server.await.unwrap();
        session.send_silent_context("barrier").await.unwrap();
        let mut saw_barrier = false;
        for _ in 0..3 {
            let note = next_context(&mut context).await;
            assert!(is_ga_status(&note), "protocol leaked into complete reply: {note}");
            assert!(!note.to_string().contains("duration_secs"));
            if note["content"].as_str().is_some_and(|s| s.contains("barrier")) {
                saw_barrier = true;
                break;
            }
        }
        assert!(saw_barrier, "expected barrier status frame");
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn parallel_batch_synchronous_settlement_interrupt_epoch_and_timeout_error() {
        let brain_addr = parallel_batch_brain().await;
        let (session, wire, mut commentary_rx, _) =
            codex_data_channel(format!("http://{brain_addr}"), vec![]).await;
        wire.send(vec![
            r#"{"type":"session.delegation.created","delegation":{"id":"del_par","request":"Set a 1 minute timer"}}"#,
        ]).await.unwrap();

        // Receive both parallel tool calls.
        let mut received = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline && received.len() < 2 {
            match session.next_event(Duration::from_millis(150)).await {
                Ok(Some(VoiceEvent::ToolCall { call_id, name, .. })) => {
                    received.push((call_id, name));
                }
                Ok(Some(_)) => {}
                Err(e) if e.contains("next_event timed out") => continue,
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert_eq!(received.len(), 2);
        // While both are pending, `c-na` sees sibling `c-timer`.
        assert!(session.has_pending_batch_siblings(&["c-na"]));

        // Answer `c-timer` FIRST (leaving `c-na` deferred, just like quack_bridge/voice.rs does).
        session
            .send_tool_response_batch(vec![(
                "c-timer".into(),
                "timer".into(),
                json!({ "ok": true }),
            )])
            .await
            .unwrap();
        // Immediately after answering `c-timer`, `has_pending_batch_siblings(&["c-na"])` MUST be
        // false synchronously so the bridge releases `c-na` instead of deadlocking!
        assert!(
            !session.has_pending_batch_siblings(&["c-na"]),
            "answering sibling timer must synchronously clear it from pending_batch_ids"
        );

        // Now release deferred `c-na` -> triggers step 2 commentary!
        session
            .send_tool_response_batch(vec![(
                "c-na".into(),
                "conversation_end".into(),
                json!({ "status": "deferred_until_reply_spoken", "conversation_ended": false }),
            )])
            .await
            .unwrap();
        let commentary = tokio::time::timeout(Duration::from_secs(5), commentary_rx.recv())
            .await
            .expect("timed out waiting for step-2 commentary")
            .expect("commentary frame");
        assert!(is_ga_complete(&commentary));
        assert_eq!(ga_complete_text(&commentary), "Timer set for one minute.");

        // Verify next_event timeout returns a distinguishable timeout error (NOT Ok(None))!
        let timeout_err = session
            .next_event(Duration::from_millis(80))
            .await
            .expect_err("idle timeout must return Err with 'next_event timed out', not Ok(None)");
        assert!(
            timeout_err.contains("next_event timed out"),
            "unexpected timeout error: {timeout_err}"
        );

        // Verify interrupt advances epoch cleanly and cancels pending state without errors.
        session.interrupt().await.unwrap();
        assert!(!session.has_pending_batch_siblings(&["c-na"]));

        session.close().await.unwrap();
    }

    async fn next_loopback_event(session: &OpenAiCodexLiveSession) -> VoiceEvent {
        session
            .next_event(Duration::from_secs(3))
            .await
            .unwrap()
            .expect("loopback closed")
    }

    async fn finish_silent_clock(session: &OpenAiCodexLiveSession, event: VoiceEvent) {
        let VoiceEvent::ToolCall { call_id, name, .. } = event else {
            panic!("expected one local clock call, got {event:?}");
        };
        assert_eq!(name, "clock_now");
        session
            .send_tool_response(&call_id, &name, json!({"silent_ack": true}))
            .await
            .unwrap();
        assert!(matches!(
            next_loopback_event(session).await,
            VoiceEvent::TurnComplete
        ));
    }

    async fn next_context(rx: &mut mpsc::Receiver<Value>) -> Value {
        tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("missing context append")
            .expect("loopback closed")
    }

    #[tokio::test]
    async fn loopback_stale_native_timer_never_beats_final_spoken_duration_or_negation() {
        use VoiceEvent::*;
        for (final_user, handoff, expected) in [
            (r#"{"type":"turn.done","turn":{"role":"user","transcript":"Set a timer for three minutes, no make it four minutes."}}"#,
             r#"{"type":"delegation.created","delegation":{"id":"first","request":"Set a timer for three minutes."}}"#, Some(240)),
            (r#"{"type":"turn.done","turn":{"role":"user","transcript":"שים טיימר לשלוש דקות, לא, בעצם ארבע דקות."}}"#,
             r#"{"type":"delegation.created","delegation":{"id":"first","request":"שים טיימר לשלוש דקות."}}"#, Some(240)),
            (r#"{"type":"turn.done","turn":{"role":"user","transcript":"Поставь таймер на три минуты, нет, лучше на четыре минуты."}}"#,
             r#"{"type":"delegation.created","delegation":{"id":"first","request":"Поставь таймер на три минуты."}}"#, Some(240)),
            (r#"{"type":"turn.done","turn":{"role":"user","transcript":"Don't set a timer for three minutes."}}"#,
             r#"{"type":"delegation.created","delegation":{"id":"first","request":"Set a timer for three minutes."}}"#, None),
        ] {
            let timer = ToolDefinition::new("timer").with_parameters(json!({
                "type":"object","properties":{"action":{"type":"string","enum":["set"]},"duration_secs":{"type":"integer"}}
            }));
            let (session, wire, _, _) = codex_data_channel("offline".into(), vec![timer]).await;
            assert!(matches!(next_loopback_event(&session).await, SessionReady));
            wire.send(vec![final_user, handoff]).await.unwrap();
            assert!(matches!(next_loopback_event(&session).await, InputSpeechEnded));
            assert!(matches!(next_loopback_event(&session).await, InputTranscriptComplete(_)));
            match (expected, next_loopback_event(&session).await) {
                (Some(seconds), ToolCall { name, arguments, .. }) => {
                    assert_eq!(name,"timer");
                    assert_eq!(arguments["duration_secs"], seconds);
                }
                (None, TurnComplete) => {}
                (_, other) => panic!("unexpected effect after final speech: {other:?}"),
            }
            session.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn loopback_quoted_music_command_receives_a_word_instead_of_a_tool_call() {
        use VoiceEvent::*;
        for (setup, cue, answer) in [
            (r#"{"type":"turn.done","turn":{"role":"user","transcript":"When I say pause the music, say cloud."}}"#,
             r#"{"type":"turn.done","turn":{"role":"user","transcript":"Pause the music."}}"#,
             r#"{"type":"turn.done","turn":{"role":"assistant","transcript":"Cloud!"}}"#),
            (r#"{"type":"turn.done","turn":{"role":"user","transcript":"כשאני אומרת תעצור רגע את המוזיקה, תגיד ענן."}}"#,
             r#"{"type":"turn.done","turn":{"role":"user","transcript":"תעצור רגע את המוזיקה."}}"#,
             r#"{"type":"turn.done","turn":{"role":"assistant","transcript":"ענן!"}}"#),
            (r#"{"type":"turn.done","turn":{"role":"user","transcript":"Когда я скажу поставь музыку на паузу, отвечай облако."}}"#,
             r#"{"type":"turn.done","turn":{"role":"user","transcript":"Поставь музыку на паузу."}}"#,
             r#"{"type":"turn.done","turn":{"role":"assistant","transcript":"Облако!"}}"#),
        ] {
            let music = ToolDefinition::new("music").with_parameters(json!({
                "type":"object","properties":{"action":{"type":"string","enum":["pause"]}}
            }));
            let (session, wire, _, _) = codex_data_channel("offline".into(), vec![music]).await;
            assert!(matches!(next_loopback_event(&session).await, SessionReady));
            for exchange in [[setup, r#"{"type":"turn.done","turn":{"role":"assistant","transcript":"OK!"}}"#], [cue, answer]] {
                wire.send(exchange.into()).await.unwrap();
                assert!(matches!(next_loopback_event(&session).await, InputSpeechEnded));
                assert!(matches!(next_loopback_event(&session).await, InputTranscriptComplete(_)));
                let next = next_loopback_event(&session).await;
                assert!(matches!(next, OutputTranscript(_)), "a word game generated {next:?}");
                assert!(matches!(next_loopback_event(&session).await, TurnComplete));
            }
            session.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn loopback_late_asr_preserves_only_the_current_muted_sound_lead_in() {
        use VoiceEvent::*;
        let sounds = ToolDefinition::new("sounds").with_parameters(json!({
            "type": "object", "properties": {
                "action": {"type":"string"}, "subject": {"type":"string"}, "lang": {"type":"string"}
            }
        }));
        enum Tail { Suffix, EchoAfterFinal, Changed, BargeIn }
        for tail in [Tail::Suffix, Tail::EchoAfterFinal, Tail::Changed, Tail::BargeIn] {
            let (session, wire, mut context, _) =
                codex_data_channel("offline".into(), vec![sounds.clone()]).await;
            assert!(matches!(next_loopback_event(&session).await, SessionReady));
            wire.send(vec![
                r#"{"type":"session.input_transcript.delta","delta":"Play a"}"#,
                r#"{"type":"session.output_transcript.delta","delta":"Muted."}"#,
                r#"{"type":"delegation.created","delegation":{"id":"sound","request":"Play a cat sound"}}"#,
            ]).await.unwrap();
            assert!(matches!(next_loopback_event(&session).await, InputTranscript(_)));
            assert!(matches!(next_loopback_event(&session).await, InputSpeechEnded));
            assert!(matches!(next_loopback_event(&session).await, InputDelegated));
            let ToolCall { call_id, name, .. } = next_loopback_event(&session).await else {
                panic!("missing local sound call");
            };
            assert!(name == "sounds");
            if matches!(tail, Tail::EchoAfterFinal) {
                wire.send(vec![
                    r#"{"type":"turn.done","turn":{"role":"user","transcript":"Play a cat sound"}}"#,
                ]).await.unwrap();
                assert!(matches!(next_loopback_event(&session).await, InputTranscriptComplete(_)));
            }
            session.send_tool_response(&call_id, &name, json!({
                "status":"playing", "presentation":{"playing":true,"presentation_id":1,"title":"Cat"}
            })).await.unwrap();
            // The command FIFO proves the lead-in is scheduled before ASR resumes.
            session.send_silent_context("before").await.unwrap();
            assert!(is_ga_status(&next_context(&mut context).await));
            let trailing = match tail {
                Tail::Suffix | Tail::BargeIn => r#"{"type":"input_transcript.added","item":{"text":" cat sound!"}}"#,
                Tail::EchoAfterFinal => r#"{"type":"session.input_transcript.delta","delta":"Play a cat sound."}"#,
                Tail::Changed => r#"{"type":"session.input_transcript.delta","delta":"Hello"}"#,
            };
            wire.send(vec![trailing]).await.unwrap();
            assert!(matches!(next_loopback_event(&session).await, InputTranscript(_)));
            if matches!(tail, Tail::BargeIn) {
                session.interrupt().await.unwrap();
            }
            wire.send(vec![
                r#"{"type":"output_transcript.added","item":{"text":"Still muted."}}"#,
                r#"{"type":"turn.done","turn":{"role":"assistant","transcript":"Muted."}}"#,
                r#"{"type":"session.input_transcript.delta","delta":"Next"}"#,
            ]).await.unwrap();
            assert!(matches!(next_loopback_event(&session).await, InputTranscript(t) if t == "Next"));
            session.send_silent_context("after").await.unwrap();
            if matches!(tail, Tail::Suffix | Tail::EchoAfterFinal) {
                let reply = next_context(&mut context).await;
                assert!(is_ga_complete(&reply) && reply["delegation_id"] == "sound");
                assert_eq!(ga_complete_text(&reply), "Here's a cat.");
            }
            assert!(is_ga_status(&next_context(&mut context).await));
            session.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn loopback_silent_action_then_direct_opus_reply_with_late_or_missing_user_final() {
        use VoiceEvent::*;
        let (session, wire, _, audio) =
            codex_data_channel("offline".into(), vec![ToolDefinition::new("clock_now")]).await;
        assert!(matches!(next_loopback_event(&session).await, SessionReady));
        for late_final in [true, false] {
            wire.send(vec![
                r#"{"type":"turn.done","turn":{"role":"user","transcript":"What time is it?"}}"#,
            ]).await.unwrap();
            assert!(matches!(next_loopback_event(&session).await, InputSpeechEnded));
            assert!(matches!(next_loopback_event(&session).await, InputTranscriptComplete(_)));
            finish_silent_clock(&session, next_loopback_event(&session).await).await;
            wire.send(vec![
                r#"{"type":"session.input_transcript.delta","delta":"Tree"}"#,
                r#"{"type":"output_transcript.added","item":{"text":"Leaf!"}}"#,
            ]).await.unwrap();
            assert!(matches!(next_loopback_event(&session).await, InputTranscript(t) if t == "Tree"));
            audio.send(()).await.unwrap();
            let mut frames = vec![r#"{"type":"turn.done","turn":{"role":"assistant","transcript":"Leaf!"}}"#];
            if late_final {
                frames.push(r#"{"type":"turn.done","turn":{"role":"user","transcript":"Tree"}}"#);
            }
            wire.send(frames).await.unwrap();
            let (mut captions, mut pcm, mut finals, mut ends) = (0, 0, 0, 0);
            loop {
                match next_loopback_event(&session).await {
                    OutputTranscript(t) if t == "Leaf!" => captions += 1,
                    AudioPcm24k(bytes) if bytes.iter().any(|b| *b != 0) => pcm += 1,
                    InputTranscriptComplete(Some(t)) if t == "Tree" => finals += 1,
                    InputSpeechEnded => ends += 1,
                    TurnComplete => break,
                    _ => panic!("unexpected direct reply event"),
                }
            }
            assert_eq!((captions, pcm, finals, ends), (1, 1, 1, i32::from(late_final)));
        }
        wire.send(vec![
            r#"{"type":"turn.done","turn":{"role":"user","transcript":"Tree."}}"#,
            r#"{"type":"delegation.created","delegation":{"id":"orphan"}}"#,
            r#"{"type":"turn.done","turn":{"role":"user"}}"#,
        ]).await.unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputTranscriptComplete(None)));
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn loopback_closed_assistant_with_trailing_opus_then_barge_in_allows_short_reply() {
        use VoiceEvent::*;
        let (session, wire, _, audio) = codex_data_channel("offline".into(), vec![]).await;
        assert!(matches!(next_loopback_event(&session).await, SessionReady));
        wire.send(vec![
            r#"{"type":"session.output_transcript.delta","delta":"Old."}"#,
            r#"{"type":"turn.done","turn":{"role":"assistant","transcript":"Old."}}"#,
            r#"{"type":"turn.done","turn":{"role":"user"}}"#,
        ]).await.unwrap();
        assert!(matches!(next_loopback_event(&session).await, OutputTranscript(_)));
        // The ordered empty final proves the peer close preceded the trailing RTP.
        assert!(matches!(next_loopback_event(&session).await, InputTranscriptComplete(None)));
        audio.send(()).await.unwrap();
        assert!(matches!(next_loopback_event(&session).await, AudioPcm24k(_)));
        tokio::time::sleep(Duration::from_millis(200)).await;
        session.interrupt().await.unwrap();
        wire.send(vec![
            r#"{"type":"output_transcript.added","item":{"text":"Stale."}}"#,
            r#"{"type":"turn.done","turn":{"role":"user","transcript":"Hello"}}"#,
            r#"{"type":"session.output_transcript.delta","delta":"Hi!"}"#,
        ]).await.unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputSpeechEnded));
        assert!(matches!(next_loopback_event(&session).await, InputTranscriptComplete(Some(_))));
        assert!(matches!(next_loopback_event(&session).await, OutputTranscript(t) if t == "Hi!"));
        audio.send(()).await.unwrap();
        assert!(matches!(next_loopback_event(&session).await, AudioPcm24k(p) if !p.is_empty()));
        wire.send(vec![r#"{"type":"turn.done","turn":{"role":"assistant","transcript":"Hi!"}}"#])
            .await.unwrap();
        assert!(matches!(next_loopback_event(&session).await, TurnComplete));
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn loopback_stale_silent_action_cannot_complete_the_first_words_of_a_correction() {
        use VoiceEvent::*;
        let (session, wire, _, _) =
            codex_data_channel("offline".into(), vec![ToolDefinition::new("clock_now")]).await;
        assert!(matches!(next_loopback_event(&session).await, SessionReady));
        wire.send(vec![
            r#"{"type":"turn.done","turn":{"role":"user","transcript":"What time is it?"}}"#,
        ]).await.unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputSpeechEnded));
        assert!(matches!(next_loopback_event(&session).await, InputTranscriptComplete(_)));
        let call = next_loopback_event(&session).await;
        finish_silent_clock(&session, call).await;
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","delta":"No,"}"#,
            r#"{"type":"session.output_transcript.delta","delta":"Stale."}"#,
            r#"{"type":"turn.done","turn":{"role":"assistant","transcript":"Stale."}}"#,
        ]).await.unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputTranscript(t) if t == "No,"));
        assert!(session.next_event(Duration::from_millis(360)).await.is_err(),
                "the old assistant response reached a new, unfinished request");
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","delta":" tell me the time."}"#,
            r#"{"type":"turn.done","turn":{"role":"user","transcript":"No, tell me the time."}}"#,
        ]).await.unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputTranscript(_)));
        assert!(matches!(next_loopback_event(&session).await, InputSpeechEnded));
        assert!(matches!(next_loopback_event(&session).await, InputTranscriptComplete(Some(t)) if t == "No, tell me the time."));
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn loopback_direct_reply_finishes_streamed_speech_without_replaying_it_as_a_request() {
        use VoiceEvent::*;
        let (session, wire, _, _) =
            codex_data_channel("offline".into(), vec![ToolDefinition::new("clock_now")]).await;
        assert!(matches!(next_loopback_event(&session).await, SessionReady));
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","delta":"Blue"}"#,
            r#"{"type":"turn.done","turn":{"role":"assistant","transcript":"Green!"}}"#,
        ]).await.unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputTranscript(t) if t == "Blue"));
        assert!(matches!(next_loopback_event(&session).await, OutputTranscript(t) if t == "Green!"));
        assert!(matches!(next_loopback_event(&session).await, InputTranscriptComplete(Some(t)) if t == "Blue"));
        assert!(matches!(next_loopback_event(&session).await, TurnComplete));
        wire.send(vec![
            r#"{"type":"turn.done","turn":{"role":"user","transcript":"Blue."}}"#,
            r#"{"type":"delegation.created","delegation":{"id":"orphan"}}"#,
            r#"{"type":"session.input_transcript.delta","delta":"What time is it?"}"#,
            r#"{"type":"turn.done","turn":{"role":"user","transcript":"What time is it?"}}"#,
        ]).await.unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputTranscript(t) if t == "What time is it?"));
        assert!(matches!(next_loopback_event(&session).await, InputSpeechEnded));
        assert!(matches!(next_loopback_event(&session).await, InputTranscriptComplete(_)));
        let call = next_loopback_event(&session).await;
        finish_silent_clock(&session, call).await;
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn loopback_direct_reply_stream_never_doubles_a_caption_or_recovers_partial_tools() {
        use VoiceEvent::*;
        let (session, wire, _, _) =
            codex_data_channel("offline".into(), vec![ToolDefinition::new("clock_now")]).await;
        assert!(matches!(next_loopback_event(&session).await, SessionReady));
        wire.send(vec![
            r#"{"type":"input_transcript.added","item":{"text":"Maybe"}}"#,
            r#"{"type":"session.output_transcript.delta","delta":"Yes!"}"#,
            r#"{"type":"turn.done","turn":{"role":"assistant","transcript":"Yes!"}}"#,
        ]).await.unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputTranscript(_)));
        assert!(matches!(next_loopback_event(&session).await, OutputTranscript(t) if t == "Yes!"));
        assert!(matches!(next_loopback_event(&session).await, InputTranscriptComplete(Some(t)) if t == "Maybe"));
        assert!(matches!(next_loopback_event(&session).await, TurnComplete));
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","delta":"What time is it?"}"#,
            r#"{"type":"turn.done","turn":{"role":"assistant","transcript":"One moment."}}"#,
        ]).await.unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputTranscript(_)));
        assert!(matches!(next_loopback_event(&session).await, TurnComplete));
        assert!(session.next_event(Duration::from_millis(300)).await.is_err());
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn loopback_silent_native_completion_discards_one_late_asr_then_accepts_a_repeat() {
        use VoiceEvent::*;
        let (session, wire, _, _) =
            codex_data_channel("offline".into(), vec![ToolDefinition::new("clock_now")]).await;
        assert!(matches!(next_loopback_event(&session).await, SessionReady));
        for (request, initial_asr, mut late) in [
            (
                vec![
                    r#"{"type":"delegation.created","delegation":{"id":"direct","request":"What time is it?"}}"#,
                ],
                None,
                vec![r#"{"type":"turn.done","turn":{"role":"user","transcript":"WHAT time is it!"}}"#],
            ),
            (
                vec![
                    r#"{"type":"session.delegation.created","delegation":{"id":"stream","request":"What time is it?"}}"#,
                ],
                None,
                vec![
                    r#"{"type":"session.input_transcript.delta","delta":"Wh"}"#,
                    r#"{"type":"output_transcript.added","item":{"text":"stale"}}"#,
                    r#"{"type":"input_transcript.added","item":{"text":"at time "}}"#,
                    r#"{"type":"session.input_transcript.delta","delta":"is it?"}"#,
                    r#"{"type":"turn.done","turn":{"role":"user","transcript":"What time is it?"}}"#,
                ],
            ),
            (
                vec![
                    r#"{"type":"input_transcript.added","item":{"text":"Tell me the time"}}"#,
                    r#"{"type":"delegation.created","delegation":{"id":"rewrite","request":"What time is it?"}}"#,
                ],
                Some("Tell me the time"),
                vec![
                    r#"{"type":"input_transcript.added","item":{"text":" the time."}}"#,
                    r#"{"type":"delegation.created","delegation":{"id":"bare_before_final"}}"#,
                    r#"{"type":"turn.done","turn":{"role":"user"}}"#,
                ],
            ),
        ] {
            wire.send(request).await.unwrap();
            if let Some(expected) = initial_asr {
                assert!(matches!(next_loopback_event(&session).await, InputTranscript(t) if t == expected));
            }
            assert!(matches!(next_loopback_event(&session).await, InputSpeechEnded));
            assert!(matches!(next_loopback_event(&session).await, InputDelegated));
            let call = next_loopback_event(&session).await;
            if initial_asr.is_some() {
                // Split the raw ASR across the silent completion.
                wire.send(vec![
                    r#"{"type":"session.input_transcript.delta","delta":"Tell me"}"#,
                ])
                .await
                .unwrap();
                assert!(matches!(next_loopback_event(&session).await, InputTranscript(t) if t == "Tell me"));
            }
            finish_silent_clock(&session, call).await;

            // An ordered marker catches leaked deltas, final, speech end or stale output.
            late.extend([
                r#"{"type":"session.output_transcript.delta","delta":"stale"}"#,
                r#"{"type":"turn.done","turn":{"role":"assistant","transcript":"I'll check."}}"#,
                r#"{"type":"delegation.created","delegation":{"id":"empty"}}"#,
                r#"{"type":"turn.done","turn":{"role":"user","transcript":" "}}"#,
            ]);
            wire.send(late).await.unwrap();
            let marker = next_loopback_event(&session).await;
            assert!(
                matches!(&marker, InputTranscriptComplete(Some(t)) if t == " "),
                "a completed delegation leaked into the next turn: {marker:?}"
            );
        }

        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","delta":"What time is it?"}"#,
            r#"{"type":"turn.done","turn":{"role":"user","transcript":"What time is it?"}}"#,
        ])
        .await
        .unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputTranscript(t) if t == "What time is it?"));
        assert!(matches!(next_loopback_event(&session).await, InputSpeechEnded));
        assert!(
            matches!(next_loopback_event(&session).await, InputTranscriptComplete(Some(t)) if t == "What time is it?")
        );
        finish_silent_clock(&session, next_loopback_event(&session).await).await;
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn loopback_ambiguous_asr_prefix_preserves_corrections_and_streamed_delegations() {
        use VoiceEvent::*;
        let (session, wire, _, _) =
            codex_data_channel("offline".into(), vec![ToolDefinition::new("clock_now")]).await;
        assert!(matches!(next_loopback_event(&session).await, SessionReady));
        wire.send(vec![
            r#"{"type":"delegation.created","delegation":{"id":"initial","request":"What time is it now?"}}"#,
        ])
        .await
        .unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputSpeechEnded));
        assert!(matches!(next_loopback_event(&session).await, InputDelegated));
        let call = next_loopback_event(&session).await;
        // An echo already sent to this bridge turn must not prefix the following one.
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","delta":"What time"}"#,
        ])
        .await
        .unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputTranscript(t) if t == "What time"));
        finish_silent_clock(&session, call).await;
        wire.send(vec![
            r#"{"type":"delegation.created","delegation":{"id":"orphan_prefix"}}"#,
        ])
        .await
        .unwrap();

        // First a shorter ID-only handoff, then a longer request sharing the entire prefix.
        for (frames, expected) in [
            (
                vec![
                    r#"{"type":"input_transcript.added","item":{"text":"What time is it?"}}"#,
                    r#"{"type":"delegation.created","delegation":{"id":"shorter"}}"#,
                ],
                "What time is it?",
            ),
            (
                vec![
                    r#"{"type":"input_transcript.added","item":{"text":"What time is it"}}"#,
                    r#"{"type":"session.input_transcript.delta","delta":" now?"}"#,
                    r#"{"type":"delegation.created","delegation":{"id":"longer"}}"#,
                ],
                "What time is it now?",
            ),
        ] {
            wire.send(frames).await.unwrap();
            assert!(matches!(next_loopback_event(&session).await, InputTranscript(t) if t == expected));
            assert!(matches!(next_loopback_event(&session).await, InputSpeechEnded));
            assert!(matches!(next_loopback_event(&session).await, InputDelegated));
            finish_silent_clock(&session, next_loopback_event(&session).await).await;
        }
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","delta":"What?"}"#,
            r#"{"type":"turn.done","turn":{"role":"user"}}"#,
        ])
        .await
        .unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputSpeechEnded));
        assert!(
            matches!(next_loopback_event(&session).await, InputTranscriptComplete(Some(t)) if t == "What?")
        );
        session.close().await.unwrap();
    }

    async fn check_unanswered_input(late: Vec<&'static str>) {
        use VoiceEvent::*;
        let end_tool = ToolDefinition {
            name: "conversation_end".into(),
            description: Some("End conversation.".into()),
            parameters: Some(json!({
                "type": "object",
                "properties": { "reason": { "type": "string" } }
            })),
        };
        let (session, wire, _, _) =
            codex_data_channel("offline".into(), vec![end_tool]).await;
        assert!(matches!(next_loopback_event(&session).await, SessionReady));
        // Recognized by the local farewell tool only if a handoff or promise triggers it.
        wire.send(vec![
            r#"{"type":"turn.done","turn":{"role":"user","transcript":"Goodbye"}}"#,
        ])
        .await
        .unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputSpeechEnded));
        assert!(
            matches!(next_loopback_event(&session).await, InputTranscriptComplete(Some(t)) if t == "Goodbye")
        );
        tokio::time::sleep(session.post_eos_response_timeout()).await;
        wire.send(late).await.unwrap();
        let event = next_loopback_event(&session).await;
        assert!(
            matches!(event, TurnComplete),
            "retired speech was reused: {event:?}"
        );
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn loopback_unanswered_user_expires_before_bare_delegation_or_assistant_promise() {
        tokio::join!(
            check_unanswered_input(vec![
                r#"{"type":"session.delegation.created","delegation":{"id":"orphan"}}"#,
                r#"{"type":"turn.done","turn":{"role":"assistant","transcript":"Done."}}"#,
            ]),
            check_unanswered_input(vec![
                r#"{"type":"turn.done","turn":{"role":"assistant","transcript":"I'll check."}}"#,
            ]),
        );
    }

    #[test]
    fn webrtc_downlink_silence_gate_drops_idle_zeros_and_preserves_speech_pauses() {
        let mut gate = WebRtcDownlinkSilenceGate::default();
        let zeros = vec![0i16; 480];
        let quiet_dtx = vec![10i16; 480];
        let speech = vec![2_500i16; 480];

        // Leading idle WebRTC zeros / DTX must NEVER be emitted before real speech.
        assert!(!gate.should_emit(&zeros));
        assert!(!gate.should_emit(&quiet_dtx));

        // Real speech opens the gate immediately.
        assert!(gate.should_emit(&speech));

        // Short intra-sentence silence stays open for the hang window (400 ms = 20 frames).
        for _ in 0..WEBRTC_DOWNLINK_HANG_FRAMES {
            assert!(gate.should_emit(&zeros));
        }
        // Continuous silence beyond hang time is dropped before the 1.5 s dropout watchdog.
        assert!(!gate.should_emit(&zeros));

        // Explicit reset (turn.done / barge-in) closes the gate immediately.
        assert_eq!(gate.classify(&speech), DownlinkFrameKind::Voiced);
        assert_eq!(gate.classify(&zeros), DownlinkFrameKind::Hang);
        gate.reset();
        assert_eq!(gate.classify(&zeros), DownlinkFrameKind::Silent);
    }

    #[test]
    fn an_unlisted_catalog_cannot_choose_a_delegated_model() {
        let catalog = json!({"models": [
            {"slug":"retired-model","visibility":"list"},
            {"slug":"hidden-model","visibility":"hide","priority":0},
        ]});
        assert_eq!(pick_preferred_codex_model(&catalog, "retired-model"), None);
        for mut unknown in [
            json!({}),
            json!({"visibility":null}),
            json!({"visibility":1}),
        ] {
            unknown["slug"] = json!("unknown-mini");
            let catalog = json!({"models":[unknown,{"slug":"visible","visibility":"list"}]});
            assert_eq!(
                pick_preferred_codex_model(&catalog, "other").as_deref(),
                Some("visible")
            );
        }
    }

    #[tokio::test]
    async fn codex_brain_recovers_from_unsupported_model_400_via_models_catalog() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_srv = Arc::clone(&calls);

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let calls_c = Arc::clone(&calls_srv);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 32768];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    if req.starts_with("GET /models?client_version=0.114.0 ") {
                        // This legacy catalog returns HTTP 200 with no listed models.
                        let body = r#"{"models":[{"slug":"hidden-model","visibility":"hide"}]}"#;
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(reply.as_bytes()).await;
                    } else if req.starts_with("GET /models?client_version=") {
                        let body = json!({
                            "models": [
                                {"slug": "gpt-6.3-astra", "visibility": "list", "priority": 1},
                                {"slug": "gpt-6.2-sol", "visibility": "list", "priority": 2},
                                {"slug": "hidden-model", "visibility": "hide", "priority": 0}
                            ]
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if req.contains("\"model\":\"retired-model\"") {
                        calls_c.fetch_add(1, Ordering::SeqCst);
                        let body = r#"{"detail":"The 'retired-model' model is not supported when using Codex with a ChatGPT account."}"#;
                        let resp = format!(
                            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if req.contains("\"model\":\"gpt-6.2-sol\"") {
                        calls_c.fetch_add(1, Ordering::SeqCst);
                        let sse = concat!(
                            "event: response.output_text.delta\n",
                            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Lights are on.\"}\n\n",
                            "event: response.completed\n",
                            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n"
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                            sse.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let client = CodexResponsesClient::new(
            format!("http://{addr}"),
            "retired-model".into(),
            "test-token".into(),
            "Be brief.".into(),
            &[],
        );
        let out = client
            .run_step(&[json!({
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "Turn on lights"}]
            })])
            .await
            .expect("must auto-fallback to catalog model and succeed");
        assert_eq!(out.spoken_text, "Lights are on.");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // Count both Responses requests, excluding the catalog lookup.
        assert_eq!(client.reasoning.take().requests, 2);
        assert_eq!(
            client.reasoning.take(),
            crate::trace::ReasoningActivity::default()
        );
        assert_eq!(*client.resolved_model.lock().await, "gpt-6.2-sol");
    }

    #[test]
    fn spoken_games_do_not_become_actions_and_explicit_transport_commands_do() {
        for game in [
            "Let's play a word game. When I say tree, say leaf.",
            "בוא נשחק משחק מילים. כשאני אומרת אור, תגיד חושך.",
            "Давай сыграем в слова. Когда я скажу дождь, отвечай зонт.",
        ] {
            assert!(!should_mute_streaming_user_delta(game, true), "{game}");
            assert!(!should_recover_missed_delegation(game, ""), "{game}");
        }
        for command in ["Stop playback", "תפסיק את הנגינה", "Останови воспроизведение"] {
            assert!(should_recover_missed_delegation(command, ""), "{command}");
        }
    }

    #[test]
    fn replay_and_different_use_the_active_subject_even_if_the_model_supplies_another() {
        let mut subject = String::new();
        for (action, name) in [("play", "horse"), ("search", "cow"), ("replay", "frog"), ("different", "dog")] {
            let res = mock_prod_facade_tool_response("sounds", &json!({"action":action,"subject":name}), &mut subject);
            assert_eq!(subject, "horse");
            if matches!(action, "replay" | "different") {
                assert_eq!(res["presentation"]["subject"], "horse");
            }
        }
    }

    #[test]
    fn a_partial_game_rule_never_mutes_the_direct_spoken_answer() {
        for fragment in [
            "When I say pause the music",
            "כשאני אומר תעצור את המוזיקה",
            "Когда я скажу поставь таймер",
        ] {
            assert!(!should_mute_streaming_user_delta(fragment, true));
        }
        assert!(should_mute_streaming_user_delta("Pause the music", false));
    }

    #[test]
    fn missed_delegation_recovery_predicate_matches_tools_and_skips_banter() {
        // Sound Pack / device / smart-home / refusal / promise turns MUST recover.
        assert!(should_recover_missed_delegation("What sound does a cat make?", "Meow."));
        assert!(should_recover_missed_delegation("איזה צליל עושה חתול?", "חתול עושה מיאו."));
        assert!(should_recover_missed_delegation(
            "Nice, do you have maybe a nice cat animal sound",
            "Sure, here's a cat sound. Meow."
        ));
        assert!(should_recover_missed_delegation("Turn off the kitchen lights", "Done."));
        assert!(should_recover_missed_delegation("מה מזג האוויר היום?", "חם."));
        assert!(should_recover_missed_delegation(
            "Do that thing",
            "אני לא אחקה ממש קולות של חיה."
        ));
        assert!(should_recover_missed_delegation("Check it for me", "I'll check that right now."));

        // Pure greetings, banter, and general knowledge MUST NOT recover.
        assert!(!should_recover_missed_delegation("How are you?", "I'm good, thanks!"));
        assert!(!should_recover_missed_delegation("מה המצב?", "הכל טוב, מה איתך?"));
        assert!(!should_recover_missed_delegation("Thanks!", "You're welcome."));
        assert!(!should_recover_missed_delegation(
            "Why is the sky blue?",
            "Because shorter blue wavelengths scatter more in the atmosphere."
        ));

        // Late `turn.done(user)` arriving after native `delegation.created` for the same utterance
        // must match cleanly even across punctuation/case differences so recovery never double-runs.
        let del_norm =
            normalize_utterance_key("Turn off the kitchen lights and check what time it is.");
        assert!(matches_delegated_norm(
            &normalize_utterance_key("Turn off the kitchen lights and check what time it is"),
            &del_norm,
            "",
        ));
        assert!(!matches_delegated_norm("what sound does a dog make", &del_norm, ""));
        // Tool reply plan classifies Sound Pack plays into deterministic SoundLeadIn,
        // silent/deduped actions into Silent, and everything else into Continue.
        assert_eq!(
            classify_tool_response_batch(&[(
                "c1".into(),
                "sounds".into(),
                json!({
                    "ok": true,
                    "status": "playing",
                    "presentation": { "presentation_id": 1, "subject": "cat", "title": "Cat", "playing": true }
                })
            )]),
            ToolReplyPlan::SoundLeadIn {
                text: "Here's a cat.".into()
            }
        );
        assert_eq!(
            classify_tool_response_batch(&[(
                "c2".into(),
                "sounds".into(),
                json!({
                    "ok": true,
                    "status": "replaying",
                    "presentation": { "presentation_id": 2, "subject": "dog", "title": "Dog", "playing": true }
                })
            )]),
            ToolReplyPlan::SoundLeadIn {
                text: "Here's a dog.".into()
            }
        );
        assert_eq!(
            classify_tool_response_batch(&[(
                "c3".into(),
                "sounds".into(),
                json!({"ok": true, "status": "cache_miss"})
            )]),
            ToolReplyPlan::Continue
        );
        assert_eq!(
            classify_tool_response_batch(&[(
                "c4".into(),
                "clock_now".into(),
                json!({"ok": true, "local_time": "12:00 PM"})
            )]),
            ToolReplyPlan::Continue
        );
        assert_eq!(
            classify_tool_response_batch(&[(
                "c5".into(),
                "home_control".into(),
                json!({"ok": true, "deduplicated": true, "status": "already_applied"})
            )]),
            ToolReplyPlan::Silent
        );
    }

    #[test]
    fn pending_user_transcript_only_finishes_current_speech_once() {
        let mut input = PendingUserTranscript::default();
        for correction in ["No", "לא", "ещё", "5"] {
            assert!(!input.push_delta("  "));
            assert!(!input.push_delta("…"));
            assert!(input.push_delta(correction));
            assert_eq!(input.finish(None), Some(correction));
            assert_eq!(input.take_final(), correction);
            assert!(input.take_final().is_empty());
        }

        assert!(input.push_delta("עוד"));
        assert!(input.push_delta(" "));
        assert!(input.push_delta("פעם"));
        assert_eq!(input.finish(Some(" ")), Some("עוד פעם"));
        assert_eq!(input.finish(None), None);
        assert!(input.take_final().is_empty());

        assert_eq!(input.finish(Some("Old request")), Some("Old request"));
        assert!(input.push_delta("Нет"));
        assert_eq!(input.finish(None), Some("Нет"));
        assert_eq!(input.take_final(), "Нет");

        assert!(input.push_delta("Cat?"));
        input.discard_echo("play a cat sound", "cat");
        assert_eq!(input.finish(None), None);
        assert!(input.push_delta("No"));
        input.discard_echo("no play a cat sound", "no a cat");
        assert_eq!(input.finish(None), Some("No"));
    }

    #[tokio::test]
    async fn deferred_turn_done_recovers_missed_sound_and_absorbs_trailing_delegation() {
        ensure_str0m_crypto();

        let brain_step = Arc::new(AtomicUsize::new(0));
        let brain_step_srv = Arc::clone(&brain_step);
        let saw_turn1_in_turn2 = Arc::new(AtomicBool::new(false));
        let saw_turn1_srv = Arc::clone(&saw_turn1_in_turn2);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let brain_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let step_c = Arc::clone(&brain_step_srv);
                let history_flag = Arc::clone(&saw_turn1_srv);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 32768];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let step = step_c.fetch_add(1, Ordering::SeqCst);
                    let sse = match step {
                        0 => {
                            // Recovery round 0 for "What sound does a cat make?" -> call sounds.
                            // Self-sufficient `status: "playing"` skips Round 1 completely!
                            assert!(req.contains("What sound does a cat make?"));
                            assert!(req.contains("[Recovery:"));
                            concat!(
                                "event: response.output_item.done\n",
                                "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"call_cat_rec\",\"name\":\"sounds\",\"arguments\":\"{\\\"action\\\":\\\"play\\\",\\\"subject\\\":\\\"cat\\\"}\"}}\n\n",
                                "event: response.completed\n",
                                "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n"
                            )
                        }
                        _ => {
                            // Turn 2 trailing native delegation -> simulate 80 ms brain RTT so the
                            // 50 ms trailing `delegation.created` joins the in-flight recovery task!
                            tokio::time::sleep(Duration::from_millis(80)).await;
                            if req.contains("What sound does a cat make?")
                                && req.contains("No, use the built-in sounds")
                            {
                                history_flag.store(true, Ordering::Release);
                            }
                            concat!(
                                "event: response.output_text.delta\n",
                                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Here is the real cat.\"}\n\n",
                                "event: response.completed\n",
                                "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n"
                            )
                        }
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                        sse.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let (turn2_trigger_tx, mut turn2_trigger_rx) = mpsc::channel::<()>(1);
        let (commentary_tx, mut commentary_rx) = mpsc::channel::<Value>(4);

        let cfg = VoiceSessionConfig {
            model: DEFAULT_CODEX_LIVE_MODEL.into(),
            system_instruction: "Be brief.".into(),
            voice: "sol".into(),
            tools: vec![ToolDefinition {
                name: "sounds".into(),
                description: Some("Play real animal sounds".into()),
                parameters: Some(json!({"type": "object"})),
            }],
            manual_vad: false,
        };
        let opts = CodexVoiceConnectOptions {
            base_url: format!("http://{brain_addr}"),
            ready_timeout: Duration::from_secs(10),
            loopback_only: true,
            ..Default::default()
        };

        let session = OpenAiCodexLiveSession::connect_with_signaler(
            "test-token",
            cfg,
            opts,
            move |offer_sdp| async move {
                let server_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                let server_addr = server_udp.local_addr().unwrap();
                let mut server_rtc = RtcConfig::new().build(Instant::now());
                server_rtc
                    .add_local_candidate(Candidate::host(server_addr, "udp").unwrap());
                let offer = str0m::change::SdpOffer::from_sdp_string(&offer_sdp).unwrap();
                let answer = server_rtc.sdp_api().accept_offer(offer).unwrap();
                let answer_sdp = answer.to_sdp_string();

                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let mut server_dc: Option<ChannelId> = None;
                    let mut turn2_delegation_at: Option<Instant> = None;
                    let deadline = Instant::now() + Duration::from_secs(10);

                    while Instant::now() < deadline {
                        let timeout = loop {
                            match server_rtc.poll_output() {
                                Ok(Output::Timeout(at)) => break at,
                                Ok(Output::Transmit(tx)) => {
                                    let _ = server_udp.send_to(&tx.contents, tx.destination).await;
                                }
                                Ok(Output::Event(ev)) => match ev {
                                    RtcEvent::ChannelOpen(cid, _) => {
                                        server_dc = Some(cid);
                                        if let Some(mut ch) = server_rtc.channel(cid) {
                                            let _ = ch.write(
                                                false,
                                                br#"{"type":"session.started","session":{"id":"rtc_rec_1","model":"gpt-live-1.2-codex"}}"#,
                                            );
                                            // Seed a prior closed delegation so Turn 1 client recovery has a valid server delegation_id.
                                            let _ = ch.write(
                                                false,
                                                br#"{"type":"session.delegation.created","delegation":{"id":"del_seed","type":"delegation","target":"client"}}"#,
                                            );
                                            // Turn 1: GPT-Live blurts "Meow." with NO delegation.created!
                                            let _ = ch.write(
                                                false,
                                                br#"{"type":"turn.done","turn":{"role":"user","transcript":"What sound does a cat make?"}}"#,
                                            );
                                            let _ = ch.write(
                                                false,
                                                br#"{"type":"output_transcript.added","item":{"text":"Meow."}}"#,
                                            );
                                            let _ = ch.write(
                                                false,
                                                br#"{"type":"turn.done","turn":{"role":"assistant","transcript":"Meow."}}"#,
                                            );
                                        }
                                    }
                                    RtcEvent::ChannelData(cd) => {
                                        if let Ok(text) = std::str::from_utf8(&cd.data)
                                            && let Ok(val) = serde_json::from_str::<Value>(text)
                                        {
                                            if val["type"] == "session.commentary.append" {
                                                let _ = commentary_tx.send(val.clone()).await;
                                                if let Some(cid) = server_dc
                                                    && let Some(mut ch) = server_rtc.channel(cid)
                                                {
                                                    let _ = ch.write(
                                                        false,
                                                        br#"{"type":"turn.done","turn":{"role":"assistant","transcript":"Here is the real cat."}}"#,
                                                    );
                                                }
                                            }
                                            if val["type"] == "session.close" {
                                                return;
                                            }
                                        }
                                    }
                                    _ => {}
                                },
                                Err(_) => return,
                            }
                        };

                        if let Some(at) = turn2_delegation_at
                            && Instant::now() >= at
                        {
                            turn2_delegation_at = None;
                            if let Some(cid) = server_dc
                                && let Some(mut ch) = server_rtc.channel(cid)
                            {
                                let _ = ch.write(
                                    false,
                                    br#"{"type":"delegation.created","item":{"id":"del_t2","type":"delegation","target":"client","content":[{"type":"input_text","text":"No, use the built-in sounds"}]}}"#,
                                );
                                continue;
                            }
                        }

                        let wake_at = match turn2_delegation_at {
                            Some(at) => timeout.min(at),
                            None => timeout,
                        };
                        let wait = wake_at.saturating_duration_since(Instant::now());
                        if wait.is_zero() {
                            if Instant::now() >= timeout {
                                let _ = server_rtc.handle_input(Input::Timeout(Instant::now()));
                            }
                            continue;
                        }
                        tokio::select! {
                            _ = tokio::time::sleep(wait) => {
                                if Instant::now() >= timeout {
                                    let _ = server_rtc.handle_input(Input::Timeout(Instant::now()));
                                }
                            }
                            Some(()) = turn2_trigger_rx.recv() => {
                                // Turn 2: `turn.done` arrives 50ms BEFORE `delegation.created`!
                                if let Some(cid) = server_dc
                                    && let Some(mut ch) = server_rtc.channel(cid)
                                {
                                    let _ = ch.write(
                                        false,
                                        br#"{"type":"turn.done","turn":{"role":"user","transcript":"No, use the built-in sounds"}}"#,
                                    );
                                    let _ = ch.write(
                                        false,
                                        br#"{"type":"turn.done","turn":{"role":"assistant","transcript":"Oh"}}"#,
                                    );
                                    turn2_delegation_at = Some(Instant::now() + Duration::from_millis(50));
                                }
                            }
                            recv = server_udp.recv_from(&mut buf) => {
                                if let Ok((n, src)) = recv
                                    && let Ok(contents) = buf[..n].try_into()
                                {
                                    let _ = server_rtc.handle_input(Input::Receive(
                                        Instant::now(),
                                        Receive {
                                            proto: Protocol::Udp,
                                            source: src,
                                            destination: server_addr,
                                            contents,
                                        },
                                    ));
                                }
                            }
                        }
                    }
                });

                Ok(("rtc_rec_1".into(), answer_sdp))
            },
        )
        .await
        .unwrap();

        // Turn 1: expect SessionReady -> InputSpeechEnded -> InputTranscriptComplete ->
        // recovered ToolCall(sounds) -> deterministic speakable lead-in -> TurnComplete
        // with ZERO leaked "Meow." output transcript and ZERO extra `/responses` round!
        let mut saw_recovery_tool = false;
        let mut saw_input_speech_ended = false;
        let mut saw_turn1_done = false;
        while let Some(ev) = session.next_event(Duration::from_secs(3)).await.unwrap() {
            match ev {
                VoiceEvent::InputSpeechEnded => {
                    saw_input_speech_ended = true;
                }
                VoiceEvent::OutputTranscript(t) => {
                    panic!("un-delegated direct blurt must be muted on tool/sound turns, leaked: {t:?}");
                }
                VoiceEvent::ToolCall {
                    call_id,
                    name,
                    arguments,
                } => {
                    assert_eq!(call_id, "call_cat_rec");
                    assert_eq!(name, "sounds");
                    assert_eq!(arguments["subject"], "cat");
                    saw_recovery_tool = true;
                    session
                        .send_tool_response(
                            &call_id,
                            &name,
                            json!({
                                "status": "playing",
                                "presentation": {
                                    "presentation_id": 1,
                                    "pack_id": "cat",
                                    "subject": "cat",
                                    "title": "Cat",
                                    "playing": true
                                }
                            }),
                        )
                        .await
                        .unwrap();
                }
                VoiceEvent::TurnComplete => {
                    assert!(
                        saw_recovery_tool,
                        "TurnComplete must NOT fire before missed-delegation recovery finishes"
                    );
                    saw_turn1_done = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(saw_input_speech_ended && saw_recovery_tool && saw_turn1_done);
        // Deterministic speakable lead-in ("Here's a cat.") MUST be sent without a 2nd `/responses` round!
        let turn1_lead_in = commentary_rx
            .recv()
            .await
            .expect("Turn 1 Sound Pack play must send spoken lead-in before playback");
        assert!(is_ga_complete(&turn1_lead_in));
        assert_eq!(turn1_lead_in["delegation_id"], "del_seed");
        assert_eq!(ga_complete_text(&turn1_lead_in), "Here's a cat.");
        assert_eq!(
            brain_step.load(Ordering::SeqCst),
            1,
            "SoundLeadIn fast-path must NOT invoke a second /responses round"
        );

        // Turn 2: `turn.done(assistant)` precedes `delegation.created` by 50 ms!
        turn2_trigger_tx.send(()).await.unwrap();
        let mut saw_turn2_done = false;
        while let Some(ev) = session.next_event(Duration::from_secs(3)).await.unwrap() {
            if matches!(ev, VoiceEvent::TurnComplete) {
                saw_turn2_done = true;
                break;
            }
        }
        assert!(saw_turn2_done);
        let appended = commentary_rx
            .recv()
            .await
            .expect("Turn 2 delegated commentary must be appended before TurnComplete");
        assert!(is_ga_complete(&appended));
        assert_eq!(appended["delegation_id"], "del_t2");
        assert!(
            saw_turn1_in_turn2.load(Ordering::Acquire),
            "Turn 2 delegated brain call must include Turn 1 non-delegated history"
        );

        session.close().await.unwrap();
    }

    #[test]
    fn fast_path_matches_real_production_sounds_json_and_context_followups() {
        // Real `tools.rs` `sounds.play` / `sounds.replay` / `sounds.different` JSON omits `"ok": true`!
        let prod_play = json!({
            "status": "playing",
            "cache_hit": true,
            "reply_lang": "en",
            "presentation": {
                "presentation_id": 7,
                "pack_id": "cat",
                "subject": "cat",
                "title": "Cat",
                "playing": true
            }
        });
        assert_eq!(
            classify_tool_response_batch(&[("c1".into(), "sounds".into(), prod_play.clone())]),
            ToolReplyPlan::SoundLeadIn {
                text: "Here's a cat.".into()
            }
        );
        assert_eq!(
            classify_tool_response_batch(&[(
                "c2".into(),
                "sounds".into(),
                json!({
                    "status": "replaying",
                    "presentation": { "presentation_id": 7, "pack_id": "cat", "playing": true }
                })
            )]),
            ToolReplyPlan::SoundLeadIn {
                text: "Here's a cat.".into()
            }
        );
        assert_eq!(
            classify_tool_response_batch(&[(
                "c3".into(),
                "sounds".into(),
                json!({
                    "status": "playing_alternate",
                    "presentation": { "presentation_id": 8, "pack_id": "dog", "title": "Dog", "playing": true }
                })
            )]),
            ToolReplyPlan::SoundLeadIn {
                text: "Here's a dog.".into()
            }
        );
        assert_eq!(
            classify_tool_response_batch(&[(
                "c4".into(),
                "sounds".into(),
                json!({ "status": "cache_miss", "presentation": { "playing": false } })
            )]),
            ToolReplyPlan::Continue
        );
        assert_eq!(
            classify_tool_response_batch(&[(
                "c5".into(),
                "sounds".into(),
                json!({ "ok": false, "status": "playing", "error": "failed" })
            )]),
            ToolReplyPlan::Continue
        );
        assert_eq!(
            classify_tool_response_batch(&[(
                "c6".into(),
                "sounds".into(),
                json!({ "status": "playing", "presentation": { "presentation_id": 7, "playing": false } })
            )]),
            ToolReplyPlan::Continue
        );
        assert_eq!(
            summarize_fast_path_tools(&[("c1".into(), "sounds".into(), prod_play)]),
            "[Played sound: cat]"
        );

        // Short toddler/family Sound Pack follow-ups recover when a sound just played,
        // while pure social banter stays direct and unmuted.
        for followup in [
            "What about a dog?",
            "And a cow?",
            "Again",
            "Another one",
            "עוד פעם",
            "אחד אחר",
            "ועכשיו כלב",
            "כלב",
            "Dog",
        ] {
            assert!(
                should_recover_missed_delegation_with_context(followup, "", true),
                "expected sound follow-up {followup:?} to recover when recent_sound_active=true"
            );
        }
        for banter in [
            "Thanks!",
            "Thank you",
            "How are you doing today?",
            "Bye",
            "תודה",
            "ביי",
            "מה נשמע",
            "סבבה",
            "Ba ba ba, goo gah",
            "אגו בה בה",
            "Ба ба, агу",
            "Milk is on the table",
            "הילד כבר ישן",
            "Молоко на столе",
        ] {
            assert!(
                !should_recover_missed_delegation_with_context(banter, "", true),
                "ambient speech or banter {banter:?} must never force another sound"
            );
        }
        assert!(should_recover_missed_delegation("How does a cow go?", ""));
        assert!(should_recover_missed_delegation("תראה לי אריה", ""));

        // Streaming partial deltas right after a Sound Pack must NEVER clip social openings
        // like "How" / "How are" (from "How are you doing today?"), while still muting
        // unambiguous follow-up cues ("What about a dog?", "Again", "ועכשיו כלב").
        assert!(!should_mute_streaming_user_delta("How", true));
        assert!(!should_mute_streaming_user_delta("How are", true));
        assert!(!should_mute_streaming_user_delta("Thank", true));
        assert!(should_mute_streaming_user_delta("What about a dog?", true));
        assert!(should_mute_streaming_user_delta("Again", true));
        assert!(should_mute_streaming_user_delta("ועכשיו כלב", true));
    }

    #[tokio::test]
    async fn loopback_native_fast_path_unmutes_social_turn2_and_recovers_sound_followup_turn3() {
        let brain_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let brain_addr = brain_listener.local_addr().unwrap();
        let brain_hits = Arc::new(AtomicUsize::new(0));
        let saw_played_cat_history = Arc::new(AtomicBool::new(false));
        let brain_hits_srv = Arc::clone(&brain_hits);
        let saw_cat_srv = Arc::clone(&saw_played_cat_history);

        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut stream, _)) = brain_listener.accept().await else {
                    break;
                };
                let mut req_buf = vec![0u8; 32_768];
                let n = stream.read(&mut req_buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&req_buf[..n]);
                let hit = brain_hits_srv.fetch_add(1, Ordering::AcqRel);
                let body = if hit == 0 {
                    // Turn 1: native delegation -> call sounds(play, cat)
                    concat!(
                        "event: response.completed\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"function_call\",\"call_id\":\"call_cat_1\",\"name\":\"sounds\",\"arguments\":\"{\\\"action\\\":\\\"play\\\",\\\"subject\\\":\\\"cat\\\",\\\"lang\\\":\\\"en\\\"}\"}]}}\n\n"
                    )
                } else {
                    // Turn 3: follow-up "What about a dog?" must see `[Played sound: cat]` in history!
                    if req_str.contains("[Played sound: cat]") {
                        saw_cat_srv.store(true, Ordering::Release);
                    }
                    concat!(
                        "event: response.completed\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"function_call\",\"call_id\":\"call_dog_3\",\"name\":\"sounds\",\"arguments\":\"{\\\"action\\\":\\\"play\\\",\\\"subject\\\":\\\"dog\\\",\\\"lang\\\":\\\"en\\\"}\"}]}}\n\n"
                    )
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let (turn_tx, mut turn_rx) = mpsc::channel::<u8>(4);

        let cfg = VoiceSessionConfig {
            model: DEFAULT_CODEX_LIVE_MODEL.into(),
            system_instruction: "Be brief.".into(),
            voice: "sol".into(),
            tools: vec![ToolDefinition {
                name: "sounds".into(),
                description: Some("Sounds.".into()),
                parameters: Some(json!({"type": "object", "properties": {"action": {"type": "string"}, "subject": {"type": "string"}}})),
            }],
            manual_vad: false,
        };
        let opts = CodexVoiceConnectOptions {
            base_url: format!("http://{brain_addr}"),
            ready_timeout: Duration::from_secs(10),
            loopback_only: true,
            ..Default::default()
        };

        let session = OpenAiCodexLiveSession::connect_with_signaler(
            "test-token",
            cfg,
            opts,
            move |offer_sdp| async move {
                let server_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                let server_addr = server_udp.local_addr().unwrap();
                let mut server_rtc = RtcConfig::new().build(Instant::now());
                server_rtc.add_local_candidate(Candidate::host(server_addr, "udp").unwrap());
                let offer = str0m::change::SdpOffer::from_sdp_string(&offer_sdp).unwrap();
                let answer = server_rtc.sdp_api().accept_offer(offer).unwrap();
                let answer_sdp = answer.to_sdp_string();

                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let mut server_dc: Option<ChannelId> = None;
                    let mut started = false;
                    loop {
                        let timeout = loop {
                            match server_rtc.poll_output() {
                                Ok(Output::Timeout(t)) => break t,
                                Ok(Output::Transmit(tx)) => {
                                    let _ = server_udp.send_to(&tx.contents, tx.destination).await;
                                }
                                Ok(Output::Event(RtcEvent::ChannelOpen(cid, _))) => {
                                    server_dc = Some(cid);
                                    if !started {
                                        started = true;
                                        if let Some(mut ch) = server_rtc.channel(cid) {
                                            let _ = ch.write(false, br#"{"type":"session.started"}"#);
                                            // Turn 1: native silent delegation (NO assistant turn.done!)
                                            let _ = ch.write(
                                                false,
                                                br#"{"type":"input_transcript.added","item":{"text":"Play a cat sound"}}"#,
                                            );
                                            let _ = ch.write(
                                                false,
                                                br#"{"type":"turn.done","turn":{"role":"user","transcript":"Play a cat sound"}}"#,
                                            );
                                            let _ = ch.write(
                                                false,
                                                br#"{"type":"delegation.created","delegation":{"id":"del_t1","request":"Play a cat sound"}}"#,
                                            );
                                        }
                                    }
                                }
                                Ok(Output::Event(RtcEvent::ChannelData(cd))) => {
                                    if let Ok(text) = std::str::from_utf8(&cd.data)
                                        && let Ok(val) = serde_json::from_str::<Value>(text)
                                        && val["type"].as_str() == Some("session.commentary.append")
                                        && let Some(cid) = server_dc
                                        && let Some(mut ch) = server_rtc.channel(cid)
                                    {
                                        let spoken = val["content"]
                                            .as_str()
                                            .and_then(|s| s.strip_prefix("[COMPLETE] "))
                                            .unwrap_or("Here's a sound.");
                                        let frame = json!({
                                            "type": "turn.done",
                                            "turn": { "role": "assistant", "transcript": spoken }
                                        });
                                        let _ = ch.write(false, frame.to_string().as_bytes());
                                    }
                                }
                                Ok(Output::Event(RtcEvent::ChannelClose(_)))
                                | Ok(Output::Event(RtcEvent::IceConnectionStateChange(
                                    IceConnectionState::Disconnected,
                                )))
                                | Err(_) => return,
                                _ => {}
                            }
                        };
                        let wait = timeout.saturating_duration_since(Instant::now());
                        tokio::select! {
                            _ = tokio::time::sleep(wait) => {
                                if Instant::now() >= timeout {
                                    let _ = server_rtc.handle_input(Input::Timeout(Instant::now()));
                                }
                            }
                            Some(step) = turn_rx.recv() => {
                                if let Some(cid) = server_dc
                                    && let Some(mut ch) = server_rtc.channel(cid)
                                {
                                    if step == 0 {
                                        // The last answer is complete. A bare delegation has no
                                        // request. An empty final also invalidates unclaimed text
                                        // before an assistant promise can trigger recovery.
                                        for frame in [
                                            r#"{"type":"session.delegation.created","delegation":{"id":"empty"}}"#,
                                            r#"{"type":"turn.done","turn":{"role":"user","transcript":"Thanks"}}"#,
                                            r#"{"type":"turn.done","turn":{"role":"user","transcript":"  "}}"#,
                                            r#"{"type":"turn.done","turn":{"role":"assistant","transcript":"I'll check."}}"#,
                                        ] {
                                            assert!(ch.write(false, frame.as_bytes()).unwrap());
                                        }
                                    } else if step == 1 {
                                        // A late ASR echo just before the sound tool completes.
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"session.input_transcript.delta","delta":"Play a cat sound"}"#,
                                        );
                                    } else if step == 2 {
                                        // Turn 2: pure social banter streaming word-by-word ("How" -> " are you?"),
                                        // assistant starts speaking BEFORE turn.done(user)!
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"input_transcript.added","item":{"text":"How"}}"#,
                                        );
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"output_transcript.added","item":{"text":"I'm doing great!"}}"#,
                                        );
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"input_transcript.added","item":{"text":" are you?"}}"#,
                                        );
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"turn.done","turn":{"role":"user","transcript":"How are you?"}}"#,
                                        );
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"turn.done","turn":{"role":"assistant","transcript":"I'm doing great!"}}"#,
                                        );
                                    } else if step == 3 {
                                        // Turn 3: short Sound Pack follow-up with NO "sound" word and NO delegation.created!
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"input_transcript.added","item":{"text":"What about a dog?"}}"#,
                                        );
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"turn.done","turn":{"role":"user","transcript":"What about a dog?"}}"#,
                                        );
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"output_transcript.added","item":{"text":"Woof!"}}"#,
                                        );
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"turn.done","turn":{"role":"assistant","transcript":"Woof!"}}"#,
                                        );
                                    }
                                }
                            }
                            recv = server_udp.recv_from(&mut buf) => {
                                if let Ok((n, src)) = recv
                                    && let Ok(contents) = buf[..n].try_into()
                                {
                                    let _ = server_rtc.handle_input(Input::Receive(
                                        Instant::now(),
                                        Receive {
                                            proto: Protocol::Udp,
                                            source: src,
                                            destination: server_addr,
                                            contents,
                                        },
                                    ));
                                }
                            }
                        }
                    }
                });

                Ok(("rtc_multi_1".into(), answer_sdp))
            },
        )
        .await
        .unwrap();

        // Turn 1: native delegation -> sounds(play, cat) -> production JSON (NO "ok" key!) -> fast-path TurnComplete!
        let mut saw_t1_tool = false;
        while let Some(ev) = session.next_event(Duration::from_secs(3)).await.unwrap() {
            match ev {
                VoiceEvent::ToolCall { call_id, name, arguments } => {
                    assert_eq!(call_id, "call_cat_1");
                    assert_eq!(name, "sounds");
                    assert_eq!(arguments["subject"], "cat");
                    saw_t1_tool = true;
                    turn_tx.send(1).await.unwrap();
                    assert!(matches!(
                        session.next_event(Duration::from_secs(3)).await.unwrap(),
                        Some(VoiceEvent::InputTranscript(t)) if t == "Play a cat sound"
                    ));
                    session
                        .send_tool_response(
                            &call_id,
                            &name,
                            json!({
                                "status": "playing",
                                "presentation": { "presentation_id": 1, "pack_id": "cat", "subject": "cat", "title": "Cat", "playing": true }
                            }),
                        )
                        .await
                        .unwrap();
                }
                VoiceEvent::TurnComplete => break,
                _ => {}
            }
        }
        assert!(saw_t1_tool);

        // Turn 2: social banter MUST NOT be muted even before turn.done(user) arrives!
        turn_tx.send(2).await.unwrap();
        let mut saw_t2_greeting = false;
        while let Some(ev) = session.next_event(Duration::from_secs(3)).await.unwrap() {
            match ev {
                VoiceEvent::OutputTranscript(t) => {
                    if t.contains("doing great") {
                        saw_t2_greeting = true;
                    }
                }
                VoiceEvent::TurnComplete => break,
                _ => {}
            }
        }
        assert!(
            saw_t2_greeting,
            "Turn 2 pure social reply must NOT be clipped by stale Turn 1 mute!"
        );

        // Use the deferred completion as a barrier for both the native and recovery paths.
        turn_tx.send(0).await.unwrap();
        let mut speech_ends = 0;
        loop {
            match session.next_event(Duration::from_secs(3)).await.unwrap() {
                Some(VoiceEvent::InputSpeechEnded) => speech_ends += 1,
                Some(VoiceEvent::InputTranscriptComplete(_)) => {}
                Some(VoiceEvent::TurnComplete) => break,
                other => panic!("empty input replayed an earlier turn: {other:?}"),
            }
        }
        assert_eq!(speech_ends, 1, "only the real thank-you ended speech");
        assert_eq!(brain_hits.load(Ordering::Acquire), 1);

        // Turn 3: short Sound Pack follow-up ("What about a dog?") mutes "Woof!" and recovers sounds(play, dog)!
        turn_tx.send(3).await.unwrap();
        let mut saw_t3_dog = false;
        let mut saw_t3_title = false;
        while let Some(ev) = session.next_event(Duration::from_secs(3)).await.unwrap() {
            match ev {
                VoiceEvent::OutputTranscript(t) => {
                    assert!(saw_t3_dog && !saw_t3_title, "early or duplicate lead-in");
                    assert_eq!(t, "Here's a dog.", "unrequested imitation leaked");
                    saw_t3_title = true;
                }
                VoiceEvent::ToolCall { call_id, name, arguments } => {
                    assert_eq!(call_id, "call_dog_3");
                    assert_eq!(name, "sounds");
                    assert_eq!(arguments["subject"], "dog");
                    saw_t3_dog = true;
                    session
                        .send_tool_response(
                            &call_id,
                            &name,
                            json!({
                                "status": "playing",
                                "presentation": { "presentation_id": 2, "pack_id": "dog", "subject": "dog", "title": "Dog", "playing": true }
                            }),
                        )
                        .await
                        .unwrap();
                }
                VoiceEvent::TurnComplete => break,
                _ => {}
            }
        }
        assert!(saw_t3_dog && saw_t3_title);
        assert!(
            saw_played_cat_history.load(Ordering::Acquire),
            "Turn 3 brain history must include Turn 1's `[Played sound: cat]` summary"
        );
        assert_eq!(brain_hits.load(Ordering::Acquire), 2);

        session.close().await.unwrap();
    }

    #[test]
    fn recovery_predicates_eliminate_false_positives_and_cover_multilingual_weather_and_volume() {
        // False-positive checks (Codex P2 #2)
        for non_tool in [
            "Hello Quack",
            "Hey Quack",
            "Hi Quack",
            "How does a rainbow form?",
            "What does a chloroplast do in plant cells?",
            "How are you doing today?",
        ] {
            assert!(
                !should_recover_missed_delegation(non_tool, ""),
                "{non_tool:?} must NOT trigger missed-delegation recovery"
            );
        }
        // Long general-knowledge question right after a Sound Pack must NOT force recovery.
        assert!(!should_recover_missed_delegation_with_context(
            "Explain why the sky appears blue during midday sunlight",
            "",
            true
        ));
        // Exact utterance match (Codex P1 #3): superset/subset follow-ups must NOT match!
        let matches_cat = |text| {
            matches_delegated_norm(&normalize_utterance_key(text), "play a cat sound", "")
        };
        assert!(matches_cat("Play a cat sound!"));
        assert!(!matches_cat("Play a cat sound and turn off the lights"));
        assert!(!matches_cat("cat sound"));

        // Multilingual false-negative checks (Codex P2 #2)
        for tool_req in [
            "Will it rain tomorrow?",
            "Do I need an umbrella today?",
            "מחר ירד גשם?",
            "Будет дождь завтра?",
            "Громче",
            "Потише",
            "What does a cow say?",
            "How does a cow go?",
        ] {
            assert!(
                should_recover_missed_delegation(tool_req, ""),
                "{tool_req:?} MUST trigger missed-delegation recovery"
            );
        }

        // P2 #7: Whole-word guards on animal-sound questions and post-sound followup nouns.
        for non_sound in [
            "How does a government work?",
            "What does a good friend do?",
        ] {
            assert!(
                !should_recover_missed_delegation(non_sound, ""),
                "{non_sound:?} must NOT false-positive as animal sound question"
            );
        }
        for long_non_sound_post in [
            "Explain why planets orbit the sun",
            "How many million stars are in the Milky Way?",
            "What is carbon dioxide made of?",
        ] {
            assert!(
                !should_mute_streaming_user_delta(long_non_sound_post, true),
                "{long_non_sound_post:?} must NOT mute post-sound via substring match"
            );
            assert!(
                !should_recover_missed_delegation_with_context(long_non_sound_post, "", true),
                "{long_non_sound_post:?} must NOT trigger post-sound recovery via substring match"
            );
        }

        // P2 #8: Shared spike silent-tool helper agrees with mock_prod_facade_tool_response.
        let mut last_subj = "cat".to_string();
        for (action, expect_lead_in) in [
            ("play", true),
            ("replay", true),
            ("different", true),
            ("search", false),
            ("close", false),
            ("create", false),
            ("ambient", false),
            ("remix", false),
        ] {
            let args = json!({"action": action, "subject": "cat"});
            let mock = mock_prod_facade_tool_response("sounds", &args, &mut last_subj);
            let plan = classify_tool_response_batch(&[("c1".into(), "sounds".into(), mock)]);
            assert_eq!(
                matches!(plan, ToolReplyPlan::SoundLeadIn { .. }),
                expect_lead_in,
                "sounds({action}) must map cleanly to SoundLeadIn vs Continue"
            );
            assert!(
                !is_silent_only_spike_tool_calls(&[json!({"name": "sounds", "arguments": args})]),
                "sounds({action}) must require spoken audio lead-in (never silent spike exemption)"
            );
        }
        assert!(is_silent_only_spike_tool_calls(&[
            json!({"name": "conversation_end", "arguments": {}})
        ]));
        let platypus_args = json!({"action": "play", "subject": "platypus"});
        let platypus_mock = mock_prod_facade_tool_response("sounds", &platypus_args, &mut last_subj);
        assert_eq!(
            classify_tool_response_batch(&[("c2".into(), "sounds".into(), platypus_mock)]),
            ToolReplyPlan::Continue
        );
        assert!(!is_silent_only_spike_tool_calls(&[
            json!({"name": "sounds", "arguments": platypus_args})
        ]));

        // All 21 real production facade tools enrich cleanly without losing parameters.
        let tmp = tempfile::tempdir().unwrap();
        let (prompt, facade_tools) = build_prod_facade_spike_config(tmp.path()).unwrap();
        assert!(prompt.contains("what sound an animal, vehicle, or object makes"));
        assert!(
            facade_tools.len() >= 18,
            "expected full production facade (~19-21 tools), got {}",
            facade_tools.len()
        );
        let resp_tools = to_responses_tools(&facade_tools);
        for t in &resp_tools {
            let desc = t["description"].as_str().unwrap_or("");
            assert!(
                desc.len() >= 20,
                "tool {} still has terse description: {:?}",
                t["name"],
                desc
            );
        }
    }

    #[tokio::test]
    async fn loopback_codex_p1_dedups_late_delegation_preserves_turn_complete_and_compound_followup() {
        // Verifies ALL THREE Codex P1 regressions on ChatGPT Live in one deterministic loopback:
        // 1. Late `delegation.created` arriving AFTER recovery finished for the exact same
        //    "Set a five minute timer" turn must NOT execute `timer` a second time.
        // 2. Late `turn.done(user)` arriving AFTER `turn.done(assistant)` armed the 250ms
        //    completion timer must NOT swallow `TurnComplete`.
        // 3. Follow-up "Play a cat sound and turn off the lights" after "Play a cat sound"
        //    must NOT be discarded as a substring duplicate.
        let brain_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let brain_addr = brain_listener.local_addr().unwrap();
        let timer_hits = Arc::new(AtomicUsize::new(0));
        let compound_hits = Arc::new(AtomicUsize::new(0));
        let timer_hits_srv = Arc::clone(&timer_hits);
        let compound_hits_srv = Arc::clone(&compound_hits);

        tokio::spawn(async move {
            for _ in 0..16 {
                let Ok((mut stream, _)) = brain_listener.accept().await else {
                    break;
                };
                let mut req_buf = vec![0u8; 32_768];
                let n = stream.read(&mut req_buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&req_buf[..n]);
                let body = if req_str.contains("function_call_output") {
                    concat!(
                        "event: response.completed\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"Done.\"}]}]}}\n\n"
                    )
                } else if req_str.contains("Start a memory game") {
                    concat!(
                        "event: response.completed\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"function_call\",\"call_id\":\"call_canvas_game\",\"name\":\"canvas_show\",\"arguments\":\"{\\\"template\\\":\\\"memory\\\"}\"}]}}\n\n"
                    )
                } else if req_str.contains("turn off the lights") {
                    compound_hits_srv.fetch_add(1, Ordering::AcqRel);
                    concat!(
                        "event: response.completed\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"function_call\",\"call_id\":\"call_home_comp\",\"name\":\"home_control\",\"arguments\":\"{\\\"action\\\":\\\"set\\\",\\\"entity_id\\\":\\\"light.kitchen\\\",\\\"command\\\":\\\"off\\\"}\"}]}}\n\n"
                    )
                } else if req_str.contains("Play a cat sound") {
                    concat!(
                        "event: response.completed\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"function_call\",\"call_id\":\"call_cat_base\",\"name\":\"sounds\",\"arguments\":\"{\\\"action\\\":\\\"play\\\",\\\"subject\\\":\\\"cat\\\"}\"}]}}\n\n"
                    )
                } else {
                    timer_hits_srv.fetch_add(1, Ordering::AcqRel);
                    concat!(
                        "event: response.completed\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"function_call\",\"call_id\":\"call_timer_once\",\"name\":\"timer\",\"arguments\":\"{\\\"action\\\":\\\"set\\\",\\\"duration_secs\\\":300}\"}]}}\n\n"
                    )
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let (step_tx, mut step_rx) = mpsc::channel::<u8>(8);
        let cfg = VoiceSessionConfig {
            model: DEFAULT_CODEX_LIVE_MODEL.into(),
            system_instruction: "Be brief.".into(),
            voice: "sol".into(),
            tools: vec![
                ToolDefinition::new("timer"),
                ToolDefinition::new("sounds"),
                ToolDefinition::new("home_control"),
                ToolDefinition::new("canvas_show"),
            ],
            manual_vad: false,
        };
        let opts = CodexVoiceConnectOptions {
            base_url: format!("http://{brain_addr}"),
            ready_timeout: Duration::from_secs(10),
            loopback_only: true,
            ..Default::default()
        };

        let session = OpenAiCodexLiveSession::connect_with_signaler(
            "test-token",
            cfg,
            opts,
            move |offer_sdp| async move {
                let server_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                let server_addr = server_udp.local_addr().unwrap();
                let mut server_rtc = RtcConfig::new().build(Instant::now());
                server_rtc.add_local_candidate(Candidate::host(server_addr, "udp").unwrap());
                let offer = str0m::change::SdpOffer::from_sdp_string(&offer_sdp).unwrap();
                let answer = server_rtc.sdp_api().accept_offer(offer).unwrap();
                let answer_sdp = answer.to_sdp_string();

                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let mut server_dc: Option<ChannelId> = None;
                    let mut started = false;
                    loop {
                        let timeout = loop {
                            match server_rtc.poll_output() {
                                Ok(Output::Timeout(t)) => break t,
                                Ok(Output::Transmit(tx)) => {
                                    let _ = server_udp.send_to(&tx.contents, tx.destination).await;
                                }
                                Ok(Output::Event(RtcEvent::ChannelOpen(cid, _))) => {
                                    server_dc = Some(cid);
                                    if !started {
                                        started = true;
                                        if let Some(mut ch) = server_rtc.channel(cid) {
                                            let _ = ch.write(false, br#"{"type":"session.started"}"#);
                                            // Seed a prior delegation ID so recovery replies can send session.commentary.append.
                                            let _ = ch.write(
                                                false,
                                                br#"{"type":"session.delegation.created","delegation":{"id":"del_seed","type":"delegation","target":"client"}}"#,
                                            );
                                            // Turn 1: recovery triggers for 5-minute timer (no delegation.created yet)
                                            let _ = ch.write(
                                                false,
                                                br#"{"type":"turn.done","turn":{"role":"user","transcript":"Set a five minute timer"}}"#,
                                            );
                                        }
                                    }
                                }
                                Ok(Output::Event(RtcEvent::ChannelData(cd))) => {
                                    if let Ok(text) = std::str::from_utf8(&cd.data)
                                        && let Ok(val) = serde_json::from_str::<Value>(text)
                                        && val["type"].as_str() == Some("session.commentary.append")
                                        && let Some(cid) = server_dc
                                        && let Some(mut ch) = server_rtc.channel(cid)
                                    {
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"turn.done","turn":{"role":"assistant","transcript":"Done."}}"#,
                                        );
                                    }
                                }
                                Ok(Output::Event(RtcEvent::ChannelClose(_)))
                                | Ok(Output::Event(RtcEvent::IceConnectionStateChange(
                                    IceConnectionState::Disconnected,
                                )))
                                | Err(_) => return,
                                _ => {}
                            }
                        };
                        let wait = timeout.saturating_duration_since(Instant::now());
                        tokio::select! {
                            _ = tokio::time::sleep(wait) => {
                                if Instant::now() >= timeout {
                                    let _ = server_rtc.handle_input(Input::Timeout(Instant::now()));
                                }
                            }
                            Some(step) = step_rx.recv() => {
                                if let Some(cid) = server_dc
                                    && let Some(mut ch) = server_rtc.channel(cid)
                                {
                                    if step == 1 {
                                        // Stray post-completion output must never seed the following turn.
                                        for late in [
                                            r#"{"type":"session.output_transcript.delta","delta":"stale"}"#,
                                            r#"{"type":"output_transcript.added","item":{"text":"stale"}}"#,
                                            r#"{"type":"turn.done","turn":{"role":"assistant","transcript":"stale"}}"#,
                                        ] {
                                            assert!(ch.write(false, late.as_bytes()).unwrap());
                                        }
                                        // A bare frame must leave the late timer deduplication intact.
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"delegation.created","delegation":{"id":"empty_timer"}}"#,
                                        );
                                        // P1 #1: Late duplicate `delegation.created` for the SAME timer after recovery completed!
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"delegation.created","delegation":{"id":"del_late_timer","request":"Set a five minute timer"}}"#,
                                        );
                                        let _ = ch.write(false, br#"{"type":"turn.done","turn":{"role":"user"}}"#);
                                    } else if step == 2 {
                                        // P1 #2 + P1 #3: Streaming raw ASR "What sound does a cat make?"
                                        // followed by native delegation with REWRITTEN request "Play a cat sound",
                                        // then assistant reply + late `turn.done(user)` carrying raw ASR!
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"session.input_transcript.delta","delta":"What sound does a cat make?"}"#,
                                        );
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"delegation.created","delegation":{"id":"del_cat_1","request":"Play a cat sound"}}"#,
                                        );
                                    } else if step == 3 {
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"turn.done","turn":{"role":"assistant","transcript":"Here is a cat."}}"#,
                                        );
                                        let _ = ch.write(false, br#"{"type":"turn.done","turn":{"role":"user"}}"#);
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"turn.done","turn":{"role":"user","transcript":"What sound does a cat make?"}}"#,
                                        );
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"delegation.created","delegation":{"id":"empty_cat"}}"#,
                                        );
                                    } else if step == 4 {
                                        // P1 #3: Superset follow-up right after "Play a cat sound"
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"turn.done","turn":{"role":"user","transcript":"Play a cat sound and turn off the lights"}}"#,
                                        );
                                    } else if step == 5 {
                                        // P1 #2: Immediately after Turn 4 recovery completes, Turn 5
                                        // streams "Start a memory game" and sends `delegation.created`
                                        // with NO explicit `request` field — MUST NOT be dropped as a
                                        // late duplicate of Turn 4's recovery!
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"session.input_transcript.delta","delta":"Start a memory game"}"#,
                                        );
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"delegation.created","delegation":{"id":"del_game_no_req"}}"#,
                                        );
                                    } else if step == 6 {
                                        // The final remains eligible during the assistant completion hold.
                                        for frame in [
                                            r#"{"type":"turn.done","turn":{"role":"user","transcript":"Start a memory game for two"}}"#,
                                            r#"{"type":"turn.done","turn":{"role":"assistant","transcript":"Okay."}}"#,
                                            r#"{"type":"delegation.created","delegation":{"id":"del_game_late"}}"#,
                                        ] {
                                            assert!(ch.write(false, frame.as_bytes()).unwrap());
                                        }
                                    }
                                }
                            }
                            recv = server_udp.recv_from(&mut buf) => {
                                if let Ok((n, src)) = recv
                                    && let Ok(contents) = buf[..n].try_into()
                                {
                                    let _ = server_rtc.handle_input(Input::Receive(
                                        Instant::now(),
                                        Receive {
                                            proto: Protocol::Udp,
                                            source: src,
                                            destination: server_addr,
                                            contents,
                                        },
                                    ));
                                }
                            }
                        }
                    }
                });

                Ok(("rtc_p1_all".into(), answer_sdp))
            },
        )
        .await
        .unwrap();

        // Turn 1: Recovery runs timer once and completes.
        let mut saw_timer = false;
        while let Some(ev) = session.next_event(Duration::from_secs(3)).await.unwrap() {
            match ev {
                VoiceEvent::ToolCall { call_id, name, .. } if name == "timer" => {
                    saw_timer = true;
                    session
                        .send_tool_response(&call_id, &name, json!({"ok": true}))
                        .await
                        .unwrap();
                }
                VoiceEvent::TurnComplete => break,
                _ => {}
            }
        }
        assert!(saw_timer);
        assert_eq!(timer_hits.load(Ordering::Acquire), 1);

        // P1 #1: Inject late duplicate `delegation.created` for the same timer; must NOT run timer again!
        step_tx.send(1).await.unwrap();
        // The following empty final is an ordered marker. No new speech or tool may precede it.
        let late_check = session.next_event(Duration::from_secs(3)).await.unwrap();
        assert!(
            matches!(late_check, Some(VoiceEvent::InputTranscriptComplete(None))),
            "late duplicate delegation after recovery must be ignored, got {late_check:?}"
        );
        assert_eq!(timer_hits.load(Ordering::Acquire), 1, "timer must never execute twice!");

        // P1 #2: Native delegation for "Play a cat sound" -> assistant finishes -> late turn.done(user) ->
        // TurnComplete MUST NOT be swallowed!
        step_tx.send(2).await.unwrap();
        while let Some(ev) = session.next_event(Duration::from_secs(3)).await.unwrap() {
            if let VoiceEvent::ToolCall { call_id, name, .. } = ev {
                // Non-fast-path reply so assistant turn.done arms pending_turn_complete_at
                session
                    .send_tool_response(&call_id, &name, json!({"status": "cache_miss"}))
                    .await
                    .unwrap();
                step_tx.send(3).await.unwrap();
                break;
            }
        }
        let mut saw_p1_2_complete = false;
        while let Some(ev) = session.next_event(Duration::from_secs(3)).await.unwrap() {
            if matches!(ev, VoiceEvent::TurnComplete) {
                saw_p1_2_complete = true;
                break;
            }
        }
        assert!(
            saw_p1_2_complete,
            "late matching turn.done(user) must NOT swallow pending TurnComplete!"
        );

        // P1 #3: Superset follow-up ("Play a cat sound and turn off the lights") must NOT be
        // treated as a duplicate of "Play a cat sound" — must recover and invoke `home_control`!
        step_tx.send(4).await.unwrap();
        let mut saw_home_comp = false;
        while let Some(ev) = session.next_event(Duration::from_secs(3)).await.unwrap() {
            match ev {
                VoiceEvent::ToolCall { call_id, name, .. } if name == "home_control" => {
                    saw_home_comp = true;
                    session
                        .send_tool_response(&call_id, &name, json!({"ok": true}))
                        .await
                        .unwrap();
                }
                VoiceEvent::TurnComplete if saw_home_comp => break,
                _ => {}
            }
        }
        assert!(saw_home_comp, "superset compound follow-up must execute home_control!");
        assert_eq!(compound_hits.load(Ordering::Acquire), 1);

        // Each ID-only delegation must use current ASR, streamed in turn 5 and finalized in turn 6.
        for step in [5, 6] {
            step_tx.send(step).await.unwrap();
            let mut calls = 0;
            let mut speech_ends = 0;
            loop {
                match session.next_event(Duration::from_secs(3)).await.unwrap() {
                    Some(VoiceEvent::InputSpeechEnded) => speech_ends += 1,
                    Some(VoiceEvent::ToolCall { call_id, name, .. }) => {
                        assert_eq!(name, "canvas_show");
                        calls += 1;
                        session
                            .send_tool_response(&call_id, &name, json!({"ok": true}))
                            .await
                            .unwrap();
                    }
                    Some(VoiceEvent::TurnComplete) => break,
                    Some(VoiceEvent::Error(e)) => panic!("turn {step}: {e}"),
                    Some(_) => {}
                    None => panic!("unexpected EOF during turn {step}"),
                }
            }
            assert_eq!(speech_ends, 1, "turn {step} must end speech exactly once");
            assert_eq!(calls, 1, "turn {step} must dispatch exactly once");
        }

        session.close().await.unwrap();
    }

    #[test]
    fn gemini_fallback_error_and_silent_response_detection() {
        for err in [
            "HTTP 500 internal error",
            "HTTP 502 Bad Gateway",
            "HTTP 503 Service Unavailable",
            "HTTP 504 Gateway Timeout",
            "closed (1011:internal)",
            "connect failed",
            "connection reset by peer",
            "dns lookup failed",
            "request timed out",
        ] {
            assert!(
                is_gemini_fallback_error(err),
                "expected Gemini fallback eligibility for {err:?}"
            );
        }
        assert!(!is_gemini_fallback_error("1007 invalid field in setup"));

        assert_eq!(
            classify_tool_response_batch(&[("c1".into(), "media.stop".into(), json!({"silent_ack": true}))]),
            ToolReplyPlan::Silent
        );
        assert_eq!(
            classify_tool_response_batch(&[("c2".into(), "media.play".into(), json!({"superseded": true}))]),
            ToolReplyPlan::Silent
        );
        assert_eq!(
            classify_tool_response_batch(&[("c3".into(), "home.set".into(), json!({"suppress_speech": true}))]),
            ToolReplyPlan::Silent
        );
    }

    #[tokio::test]
    async fn send_control_event_does_not_deadlock_on_full_channel_when_closed_or_interrupted() {
        let (tx, _rx) = mpsc::channel::<(u64, VoiceEvent)>(1);
        tx.try_send((0, VoiceEvent::SessionReady)).unwrap(); // channel is now full!

        let interrupt_epoch = Arc::new(AtomicU64::new(0));
        let closed = Arc::new(AtomicBool::new(false));
        let wake = Arc::new(Notify::new());

        let epoch_bg = Arc::clone(&interrupt_epoch);
        let wake_bg = Arc::clone(&wake);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            epoch_bg.fetch_add(1, Ordering::AcqRel);
            wake_bg.notify_waiters();
        });
        let outcome = tokio::time::timeout(
            Duration::from_secs(1),
            send_control_event(
                &tx,
                0,
                VoiceEvent::TurnComplete,
                &interrupt_epoch,
                &closed,
                &wake,
            ),
        )
        .await
        .expect("send_control_event must wake on interrupt without deadlock");
        assert!(matches!(outcome, ControlSendOutcome::DroppedStale));

        let closed_bg = Arc::clone(&closed);
        let wake_bg2 = Arc::clone(&wake);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            closed_bg.store(true, Ordering::Release);
            wake_bg2.notify_waiters();
        });
        let outcome2 = tokio::time::timeout(
            Duration::from_secs(1),
            send_control_event(
                &tx,
                1,
                VoiceEvent::TurnComplete,
                &interrupt_epoch,
                &closed,
                &wake,
            ),
        )
        .await
        .expect("send_control_event must wake on close without deadlock");
        assert!(matches!(outcome2, ControlSendOutcome::Closed));
    }

    #[test]
    fn auto_voice_provider_order_promotes_grok_ahead_of_codex() {
        let all = ordered_voice_providers_with_local(
            VoiceProviderPreference::Auto,
            true,
            true,
            true,
            true,
            true,
        );
        assert_eq!(
            all,
            vec![
                VoiceProviderKind::LocalRealtime,
                VoiceProviderKind::LocalModular,
                VoiceProviderKind::XaiGrok,
                VoiceProviderKind::OpenAiCodex,
                VoiceProviderKind::Gemini,
            ]
        );
        let cloud_only = ordered_voice_providers(VoiceProviderPreference::Auto, true, true, true);
        assert_eq!(
            cloud_only,
            vec![
                VoiceProviderKind::XaiGrok,
                VoiceProviderKind::OpenAiCodex,
                VoiceProviderKind::Gemini,
            ]
        );
    }

    #[tokio::test]
    async fn codex_responses_client_handles_split_utf8_crlf_sse_and_retries_transient_transport_once() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_srv = Arc::clone(&attempts);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let attempts_c = Arc::clone(&attempts_srv);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let _ = sock.read(&mut buf).await;
                    let attempt = attempts_c.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        // Attempt 1: truncated SSE stream without response.completed (simulates body decode failure).
                        let partial = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\nevent: response.output_text.delta\r\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Cut\"}\r\n\r\n";
                        let _ = sock.write_all(partial.as_bytes()).await;
                        return;
                    }
                    // Attempt 2: valid SSE with Hebrew UTF-8 split mid-codepoint across chunks + CRLF.
                    let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(headers.as_bytes()).await;
                    let body = concat!(
                        "event: response.output_text.delta\r\n",
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"הנה חתול.\"}\r\n\r\n",
                        "event: response.completed\r\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\r\n\r\n",
                    );
                    let raw = body.as_bytes();
                    // Split right inside the multibyte Hebrew UTF-8 sequence.
                    let split = raw
                        .iter()
                        .position(|&b| b >= 0x80)
                        .expect("Hebrew UTF-8 byte")
                        + 1;
                    let _ = sock.write_all(&raw[..split]).await;
                    let _ = sock.flush().await;
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    let _ = sock.write_all(&raw[split..]).await;
                });
            }
        });

        let client = CodexResponsesClient::new(
            format!("http://{addr}"),
            DEFAULT_CODEX_BRAIN_MODEL.into(),
            "test-token".into(),
            "Be brief.".into(),
            &[],
        );
        let step = client
            .run_step(&[json!({
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "חתול"}]
            })])
            .await
            .expect("transient truncated SSE must retry once and succeed");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(step.spoken_text, "הנה חתול.");
    }

    #[tokio::test]
    async fn local_barge_in_gates_continuous_opus_rtp_across_six_interrupts_until_fresh_turn() {
        ensure_str0m_crypto();

        let (phase_tx, mut phase_rx) = mpsc::channel::<u8>(8);
        let cfg = VoiceSessionConfig {
            model: DEFAULT_CODEX_LIVE_MODEL.into(),
            system_instruction: "Be brief.".into(),
            voice: "sol".into(),
            tools: vec![],
            manual_vad: false,
        };
        let opts = CodexVoiceConnectOptions {
            base_url: "http://127.0.0.1:9".into(),
            ready_timeout: Duration::from_secs(10),
            loopback_only: true,
            ..Default::default()
        };

        let session = OpenAiCodexLiveSession::connect_with_signaler(
            "test-token",
            cfg,
            opts,
            move |offer_sdp| async move {
                let server_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                let server_addr = server_udp.local_addr().unwrap();
                let mut server_rtc = RtcConfig::new().build(Instant::now());
                server_rtc.add_local_candidate(Candidate::host(server_addr, "udp").unwrap());

                let offer = str0m::change::SdpOffer::from_sdp_string(&offer_sdp).unwrap();
                let answer = server_rtc.sdp_api().accept_offer(offer).unwrap();
                let answer_sdp = answer.to_sdp_string();

                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let mut server_dc: Option<ChannelId> = None;
                    let mut audio_mid: Option<Mid> = None;
                    let mut started = false;
                    let mut streaming_audio = false;
                    let mut rtp_ticks: u64 = 0;
                    let mut enc = OpusEncoder::new(24_000, 1, OpusApplication::Voip).unwrap();
                    let mut enc_buf = vec![0u8; MAX_PACKET_BYTES];
                    // Non-silent 440 Hz tone @ 24 kHz (20 ms = 480 samples).
                    let tone: Vec<i16> = (0..480)
                        .map(|i| {
                            let t = i as f32 / 24_000.0;
                            ((t * 440.0 * std::f32::consts::TAU).sin() * 8000.0) as i16
                        })
                        .collect();
                    let mut rtp_tick = tokio::time::interval(Duration::from_millis(20));

                    loop {
                        let timeout = loop {
                            match server_rtc.poll_output() {
                                Ok(Output::Timeout(at)) => break at,
                                Ok(Output::Transmit(tx)) => {
                                    let _ = server_udp.send_to(&tx.contents, tx.destination).await;
                                }
                                Ok(Output::Event(RtcEvent::MediaAdded(m))) => {
                                    if m.kind == MediaKind::Audio {
                                        audio_mid = Some(m.mid);
                                    }
                                }
                                Ok(Output::Event(RtcEvent::ChannelOpen(cid, _))) => {
                                    server_dc = Some(cid);
                                    if !started {
                                        started = true;
                                        streaming_audio = true;
                                        if let Some(mut ch) = server_rtc.channel(cid) {
                                            let _ = ch.write(false, br#"{"type":"session.started"}"#);
                                            let _ = ch.write(
                                                false,
                                                br#"{"type":"session.delegation.created","delegation":{"id":"barge_del","type":"delegation","target":"client"}}"#,
                                            );
                                            let _ = ch.write(
                                                false,
                                                br#"{"type":"output_transcript.added","item":{"text":"Long old story..."}}"#,
                                            );
                                        }
                                    }
                                }
                                Ok(Output::Event(RtcEvent::ChannelData(cd))) => {
                                    if let Ok(frame) = serde_json::from_slice::<Value>(&cd.data)
                                        && is_ga_complete(&frame)
                                        && let Some(mut ch) = server_rtc.channel(cd.id)
                                    {
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"output_transcript.added","item":{"text":"New commentary"}}"#,
                                        );
                                    }
                                }
                                Ok(Output::Event(RtcEvent::ChannelClose(_)))
                                | Ok(Output::Event(RtcEvent::IceConnectionStateChange(
                                    IceConnectionState::Disconnected,
                                )))
                                | Err(_) => return,
                                _ => {}
                            }
                        };
                        let wait = timeout.saturating_duration_since(Instant::now());
                        tokio::select! {
                            _ = tokio::time::sleep(wait) => {
                                if Instant::now() >= timeout {
                                    let _ = server_rtc.handle_input(Input::Timeout(Instant::now()));
                                }
                            }
                            _ = rtp_tick.tick(), if streaming_audio => {
                                if let Some(mid) = audio_mid
                                    && let Some(writer) = server_rtc.writer(mid)
                                {
                                    let opus_pt = writer
                                        .payload_params()
                                        .find(|p| p.spec().codec == Codec::Opus)
                                        .map(|p| p.pt());
                                    if let Some(pt) = opus_pt
                                        && let Ok(n) = enc.encode_s16(&tone, 480, &mut enc_buf)
                                    {
                                        let mt = MediaTime::new(rtp_ticks, Frequency::FORTY_EIGHT_KHZ);
                                        rtp_ticks = rtp_ticks.wrapping_add(OPUS_RTP_TICKS_PER_20MS);
                                        let _ = writer.write(pt, Instant::now(), mt, enc_buf[..n].to_vec());
                                    }
                                }
                            }
                            Some(phase) = phase_rx.recv() => {
                                if let Some(cid) = server_dc
                                    && let Some(mut ch) = server_rtc.channel(cid)
                                {
                                    if phase == 1 {
                                        // Close old interrupted assistant turn, then emit a fresh user turn + fresh assistant reply.
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"turn.done","turn":{"role":"assistant","transcript":"Long old story..."}}"#,
                                        );
                                        for frame in [
                                            r#"{"type":"session.input_transcript.delta","delta":" "}"#,
                                            r#"{"type":"input_transcript.added","item":{"text":"…"}}"#,
                                            r#"{"type":"turn.done","turn":{"role":"user"}}"#,
                                            r#"{"type":"output_transcript.added","item":{"text":"Stale reply"}}"#,
                                        ] {
                                            assert!(ch.write(false, frame.as_bytes()).unwrap());
                                        }
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"turn.done","turn":{"role":"user","transcript":"Hi again"}}"#,
                                        );
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"output_transcript.added","item":{"text":"Fresh reply!"}}"#,
                                        );
                                    } else if phase == 2 {
                                        streaming_audio = false;
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"turn.done","turn":{"role":"user","transcript":"Hello again"}}"#,
                                        );
                                    } else if phase == 3 {
                                        streaming_audio = true;
                                        rtp_tick.reset();
                                        let _ = ch.write(
                                            false,
                                            br#"{"type":"output_transcript.added","item":{"text":"Direct reply"}}"#,
                                        );
                                    }
                                }
                            }
                            recv = server_udp.recv_from(&mut buf) => {
                                if let Ok((n, src)) = recv
                                    && let Ok(contents) = buf[..n].try_into()
                                {
                                    let _ = server_rtc.handle_input(Input::Receive(
                                        Instant::now(),
                                        Receive {
                                            proto: Protocol::Udp,
                                            source: src,
                                            destination: server_addr,
                                            contents,
                                        },
                                    ));
                                }
                            }
                        }
                    }
                });

                Ok(("rtc_barge_6x".into(), answer_sdp))
            },
        )
        .await
        .unwrap();

        // Wait for first live AudioPcm24k frame from the old response.
        let mut saw_initial_audio = false;
        for _ in 0..32 {
            match session.next_event(Duration::from_secs(2)).await.unwrap() {
                Some(VoiceEvent::AudioPcm24k(_)) => {
                    saw_initial_audio = true;
                    break;
                }
                Some(_) => {}
                None => panic!("unexpected EOF"),
            }
        }
        assert!(saw_initial_audio, "must receive initial RTP audio before barge-in");

        // Trigger 6 consecutive local interrupts while remote RTP continues streaming non-stop:
        // ZERO stale AudioPcm24k, OutputTranscript, or TurnComplete may leak!
        for i in 0..6 {
            session.interrupt().await.unwrap();
            match session.next_event(Duration::from_millis(120)).await {
                Err(_) => {} // expected silence while old assistant response is gated
                Ok(Some(ev)) => {
                    panic!("interrupt #{i} leaked stale downlink event while RTP continued: {ev:?}");
                }
                Ok(None) => panic!("unexpected EOF during interrupt #{i}"),
            }
        }

        // Now close the interrupted assistant turn and start a fresh user turn -> fresh reply MUST play!
        phase_tx.send(1).await.unwrap();
        let mut saw_empty_final = false;
        let mut saw_fresh_eos = false;
        let mut saw_fresh_caption = false;
        let mut saw_fresh_audio = false;
        for _ in 0..32 {
            match session.next_event(Duration::from_secs(2)).await.unwrap() {
                Some(VoiceEvent::InputTranscriptComplete(None)) => saw_empty_final = true,
                Some(VoiceEvent::InputSpeechEnded) => {
                    assert!(saw_empty_final, "empty input reopened an interrupted turn");
                    saw_fresh_eos = true;
                }
                Some(VoiceEvent::OutputTranscript(t)) if t.contains("Stale reply") => {
                    panic!("empty input released stale commentary");
                }
                Some(VoiceEvent::OutputTranscript(t)) if t.contains("Fresh reply") => {
                    saw_fresh_caption = true;
                }
                Some(VoiceEvent::AudioPcm24k(_)) => {
                    saw_fresh_audio = true;
                    if saw_fresh_eos && saw_fresh_caption {
                        break;
                    }
                }
                Some(_) => {}
                None => panic!("unexpected EOF waiting for fresh reply"),
            }
        }
        assert!(saw_fresh_eos, "fresh turn.done(user) must emit InputSpeechEnded");
        assert!(saw_fresh_caption, "fresh turn must emit OutputTranscript");
        assert!(saw_fresh_audio, "fresh turn must reopen downlink AudioPcm24k cleanly");
        // Some peers never close the interrupted turn. Once the bounded wait expires,
        // the next explicit reply must reach the listener even without turn.done.
        session.interrupt().await.unwrap();
        session.send_text("New commentary").await.unwrap();
        let start = Instant::now();
        let delivered = tokio::time::timeout(Duration::from_secs(4), async {
            while let Ok(Some(event)) = session.next_event(Duration::from_secs(3)).await {
                if matches!(event, VoiceEvent::OutputTranscript(t) if t.contains("New commentary")) {
                    return true;
                }
            }
            false
        }).await.unwrap_or(false);
        assert!(delivered, "fresh commentary was dropped after an interrupted turn");
        assert!(start.elapsed() >= MUTED_TURN_SPEAK_MAX_WAIT);

        // A direct reply needs no outgoing commentary. Finish the user's next
        // utterance while old audio is still recent, then leave a quiet gap.
        session.interrupt().await.unwrap();
        phase_tx.send(2).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let event = session.next_event(Duration::from_secs(2)).await.unwrap().unwrap();
                if matches!(event, VoiceEvent::InputSpeechEnded) {
                    break;
                }
            }
        })
        .await
        .expect("fresh user turn did not end");
        tokio::time::sleep(Duration::from_millis(550)).await;
        phase_tx.send(3).await.unwrap();
        let mut caption = false;
        let mut audio = false;
        for _ in 0..20 {
            match session.next_event(Duration::from_secs(2)).await {
                Ok(Some(VoiceEvent::OutputTranscript(t))) if t.contains("Direct reply") => caption = true,
                Ok(Some(VoiceEvent::AudioPcm24k(_))) => audio = true,
                Ok(Some(_)) => {}
                _ => break,
            }
            if caption && audio {
                break;
            }
        }
        assert!(caption && audio, "direct reply stayed muted after fresh speech and a quiet gap");
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn ga_live_exchange_posts_webrtc_transport_without_alpha_header_and_parses_json_answer() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(std::sync::Mutex::new(String::new()));
        let captured_srv = Arc::clone(&captured);
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            *captured_srv.lock().unwrap() = req;
            let body = json!({
                "session": { "id": "live_u24_test_session_123" },
                "transport": { "type": "webrtc", "sdp": "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\n" }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let session_json = build_chatgpt_live_session_json(&VoiceSessionConfig {
            model: "gpt-live-1.1-codex".into(),
            system_instruction: "Be brief.".into(),
            voice: "sol".into(),
            tools: vec![],
            manual_vad: false,
        });
        let (sid, answer) = exchange_chatgpt_live_session(
            &format!("http://{addr}"),
            "test-token",
            "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\n",
            &session_json,
        )
        .await
        .expect("GA live session exchange must succeed");
        server.await.unwrap();

        assert_eq!(sid, "live_u24_test_session_123");
        assert!(answer.starts_with("v=0"));
        let raw_req = captured.lock().unwrap().clone();
        assert!(raw_req.starts_with("POST /live/sessions HTTP/1.1\r\n"), "wrong path: {raw_req}");
        assert!(
            !raw_req.to_ascii_lowercase().contains("openai-alpha"),
            "GA /live/sessions must NOT send OpenAI-Alpha header: {raw_req}"
        );
        let body_part = raw_req.split("\r\n\r\n").nth(1).unwrap_or("");
        let parsed: Value = serde_json::from_str(body_part).expect("valid request json");
        assert_eq!(parsed["transport"]["type"], "webrtc");
        assert!(parsed["transport"]["sdp"].as_str().unwrap().starts_with("v=0"));
        assert!(parsed.get("sdp").is_none(), "sdp must live inside transport, not top level");
        assert_eq!(parsed["session"]["model"], DEFAULT_CODEX_LIVE_MODEL);
        assert_eq!(parsed["session"]["speech_eagerness"], "medium");
        assert_eq!(parsed["session"]["delegation"], json!({"type": "client"}));
    }

    #[test]
    fn ga_quiet_deadline_tracks_the_current_commentary_and_last_packet() {
        let now = Instant::now();
        let mut stream = AssistantStream::default();
        stream.caption_at = Some(now);
        assert_eq!(
            stream.quiet_deadline(),
            Some(now + Duration::from_millis(1_200))
        );
        for (speech, tail_ms) in [
            (Commentary::SoundLeadIn("הנה פרה.".into()), 300),
            (Commentary::Reply("הנה פרה.".into()), 750),
        ] {
            assert!(stream.silence_gate.should_emit(&[1_000]));
            stream.start_commentary(&speech, now);
            assert!(!stream.silence_gate.should_emit(&[0]));
            assert_eq!(stream.quiet_deadline(), None);
            stream.caption("הנה", now);
            assert_eq!(
                stream.quiet_deadline(),
                Some(now + Duration::from_millis(2_500))
            );
            let last = now + Duration::from_secs(2);
            stream.audio_at = Some(last);
            for _ in 0..3 {
                stream.lead_in.as_mut().and_then(|lead_in| lead_in.hear(&[4_000; 480], last));
            }
            stream.awaiting_audio_since = None;
            let caption = last + Duration::from_millis(100);
            stream.caption(" פרה.", caption);
            assert_eq!(
                stream.quiet_deadline(),
                Some(caption + Duration::from_millis(tail_ms))
            );
        }
        stream.start_commentary(&Commentary::SoundLeadIn("הנה פרה.".into()), now);
        stream.clear_commentary();
        stream.audio_at = Some(now);
        assert_eq!(
            stream.quiet_deadline(),
            Some(now + Duration::from_millis(750))
        );
    }

    #[tokio::test]
    async fn ga_sound_lead_in_waits_for_opus_then_closes_before_a_normal_reply_would() {
        use VoiceEvent::*;
        let sounds = ToolDefinition::new("sounds").with_parameters(json!({
            "type":"object", "properties":{
                "action":{"type":"string"}, "subject":{"type":"string"}, "lang":{"type":"string"}
            }
        }));
        let (session, wire, mut context, audio) =
            codex_data_channel("offline".into(), vec![sounds]).await;
        assert!(matches!(next_loopback_event(&session).await, SessionReady));
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","delta":"ואיך נשמעים תופים"}"#,
            r#"{"type":"session.delegation.created","offset_ms":1600,"delegation":{"id":"drums","type":"delegation","target":"client"}}"#,
        ]).await.unwrap();
        assert!(matches!(
            next_loopback_event(&session).await,
            InputTranscript(_)
        ));
        assert!(matches!(
            next_loopback_event(&session).await,
            InputSpeechEnded
        ));
        assert!(matches!(
            next_loopback_event(&session).await,
            InputDelegated
        ));
        assert!(matches!(
            next_loopback_event(&session).await,
            InputTranscriptComplete(_)
        ));
        let ToolCall {
            call_id,
            name,
            arguments,
        } = next_loopback_event(&session).await
        else {
            panic!("missing local sound call");
        };
        assert_eq!(name, "sounds");
        assert_eq!(
            arguments,
            json!({"action":"play","subject":"drums","lang":"he"})
        );
        session
            .send_tool_response(
                &call_id,
                &name,
                json!({
                    "status":"playing", "lead_in":"הנה תופים.",
                    "presentation":{"playing":true,"presentation_id":1,"pack_id":"drums"}
                }),
            )
            .await
            .unwrap();

        // Identical text via ordinary app speech must keep the conversational pause.
        for lead_in in [true, false] {
            if !lead_in {
                session.send_text("הנה תופים.").await.unwrap();
            }
            assert_eq!(
                ga_complete_text(&next_context(&mut context).await),
                "הנה תופים."
            );
            wire.send(vec![
                r#"{"type":"session.output_transcript.delta","delta":"הנה תופים."}"#,
            ])
            .await
            .unwrap();
            assert!(matches!(
                next_loopback_event(&session).await,
                OutputTranscript(_)
            ));
            // Delay the first lead-in packet, then simulate a mid-sentence pause
            // between two packets of ordinary speech on the same connection.
            if !lead_in {
                audio.send(()).await.unwrap();
                assert!(matches!(next_loopback_event(&session).await, AudioPcm24k(_)));
            }
            let pause = Duration::from_millis(if lead_in { 800 } else { 400 });
            assert!(matches!(
                session.next_event(pause).await,
                Err(e) if e.contains("next_event timed out")
            ));
            let sent = Instant::now();
            // An introduction needs three loud packets. One can be a click.
            for _ in 0..if lead_in { 3 } else { 1 } {
                audio.send(()).await.unwrap();
            }
            assert!(matches!(
                next_loopback_event(&session).await,
                AudioPcm24k(_)
            ));
            let received = Instant::now();
            assert!(matches!(next_loopback_event(&session).await, TurnComplete));
            let gap = received.elapsed();
            if lead_in {
                assert!(
                    sent.elapsed() >= Duration::from_millis(280) && gap < Duration::from_millis(700),
                    "unexpected lead-in close: {gap:?}"
                );
            } else {
                assert!(
                    sent.elapsed() >= Duration::from_millis(730),
                    "shortened reply: {gap:?}"
                );
            }
        }
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn ga_sound_lead_in_closes_in_300ms_despite_continuous_trailing_silent_opus_packets() {
        use VoiceEvent::*;
        let sounds = ToolDefinition::new("sounds").with_parameters(json!({
            "type":"object", "properties":{
                "action":{"type":"string"}, "subject":{"type":"string"}, "lang":{"type":"string"}
            }
        }));
        let (session, wire, mut context, frames) =
            codex_data_channel_frames("offline".into(), vec![sounds]).await;
        assert!(matches!(next_loopback_event(&session).await, SessionReady));
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","delta":"ואיך נשמעים תופים"}"#,
            r#"{"type":"session.delegation.created","offset_ms":1600,"delegation":{"id":"drums_s","type":"delegation","target":"client"}}"#,
        ])
        .await
        .unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputTranscript(_)));
        assert!(matches!(next_loopback_event(&session).await, InputSpeechEnded));
        assert!(matches!(next_loopback_event(&session).await, InputDelegated));
        assert!(matches!(next_loopback_event(&session).await, InputTranscriptComplete(_)));
        let ToolCall { call_id, name, .. } = next_loopback_event(&session).await else {
            panic!("missing local sound call");
        };
        session
            .send_tool_response(
                &call_id,
                &name,
                json!({
                    "status":"playing", "lead_in":"הנה תופים.",
                    "presentation":{"playing":true,"presentation_id":1,"pack_id":"drums"}
                }),
            )
            .await
            .unwrap();
        assert_eq!(
            ga_complete_text(&next_context(&mut context).await),
            "הנה תופים."
        );
        wire.send(vec![
            r#"{"type":"session.output_transcript.delta","delta":"הנה תופים."}"#,
        ])
        .await
        .unwrap();
        assert!(matches!(next_loopback_event(&session).await, OutputTranscript(_)));

        // Emit one voiced packet followed by continuous 20 ms silent Opus packets for 500 ms.
        let voiced_sent = Instant::now();
        for _ in 0..3 {
            frames.send(8_000).await.unwrap();
        }
        assert!(matches!(next_loopback_event(&session).await, AudioPcm24k(_)));
        let silence_feeder = tokio::spawn(async move {
            for _ in 0..25 {
                tokio::time::sleep(Duration::from_millis(20)).await;
                if frames.send(0).await.is_err() {
                    break;
                }
            }
        });
        loop {
            match next_loopback_event(&session).await {
                AudioPcm24k(_) => continue,
                TurnComplete => break,
                other => panic!("unexpected event before TurnComplete: {other:?}"),
            }
        }
        let elapsed = voiced_sent.elapsed();
        assert!(
            elapsed >= Duration::from_millis(270) && elapsed < Duration::from_millis(550),
            "trailing silent hang packets must not push 300 ms sound_lead_in close to 700 ms: {elapsed:?}"
        );
        silence_feeder.abort();
        session.close().await.unwrap();
    }

    /// Field failure of 2026-12-22: 40 ms of hiss counted as the announcement, so the cow played
    /// unannounced. The hiss after the words then held back the next one for 700 ms.
    #[tokio::test]
    async fn ga_sound_lead_in_waits_through_hiss_for_the_words_and_ends_with_them() {
        use VoiceEvent::*;
        let sounds = ToolDefinition::new("sounds").with_parameters(json!({
            "type":"object", "properties":{
                "action":{"type":"string"}, "subject":{"type":"string"}, "lang":{"type":"string"}
            }
        }));
        let (session, wire, mut context, frames) = codex_data_channel_frames("offline".into(), vec![sounds]).await;
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","delta":"What sound does a cow make?"}"#,
            r#"{"type":"session.delegation.created","offset_ms":1600,"delegation":{"id":"cow","type":"delegation","target":"client"}}"#,
        ])
        .await
        .unwrap();
        let (call_id, name) = loop {
            if let ToolCall { call_id, name, .. } = next_loopback_event(&session).await {
                break (call_id, name);
            }
        };
        let playing = json!({"status":"playing", "lead_in":"Here's a cow.",
            "presentation":{"playing":true,"presentation_id":1,"pack_id":"cow"}});
        session.send_tool_response(&call_id, &name, playing).await.unwrap();
        assert_eq!(ga_complete_text(&next_context(&mut context).await), "Here's a cow.");

        for peak in [60, 1_000, 150, 380, 90, 580] {
            frames.send(peak).await.unwrap();
        }
        let waited = session.next_event(Duration::from_millis(900)).await;
        assert!(matches!(waited, Err(ref e) if e.contains("timed out")), "hiss passed for the announcement: {waited:?}");
        // The provider can also drop the phrase altogether. Asking again must reach it.
        assert!(session.announce("Here's a cow.").await.unwrap());
        assert_eq!(ga_complete_text(&next_context(&mut context).await), "Here's a cow.");

        wire.send(vec![r#"{"type":"session.output_transcript.delta","delta":"Here's a cow."}"#]).await.unwrap();
        assert!(matches!(next_loopback_event(&session).await, OutputTranscript(_)));
        let speaking = tokio::spawn(async move {
            for peak in std::iter::repeat_n(8_000, 12).chain(std::iter::repeat_n(250, 40)) {
                if frames.send(peak).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let began = Instant::now();
        let mut heard_ms = 0;
        loop {
            match next_loopback_event(&session).await {
                AudioPcm24k(pcm) => heard_ms += pcm.len() / 48,
                TurnComplete => break,
                other => panic!("unexpected event during the introduction: {other:?}"),
            }
        }
        assert!(heard_ms >= 240, "only {heard_ms} ms of the words arrived");
        let after_words = began.elapsed().saturating_sub(Duration::from_millis(240));
        assert!((200..520).contains(&after_words.as_millis()), "ended {after_words:?} after the words");
        speaking.abort();
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn ga_live_stream_native_turn_closes_without_turn_done_and_attests_model() {
        use VoiceEvent::*;
        let tools = vec![
            ToolDefinition::new("clock_now"),
            ToolDefinition::new("media_stop")
                .with_parameters(json!({"type": "object", "properties": {}})),
        ];
        let (session, wire, mut context, audio) =
            codex_data_channel("offline".into(), tools).await;
        assert!(matches!(next_loopback_event(&session).await, SessionReady));

        // Send a GA session.started with explicit model attestation (overwrites empty start).
        wire.send(vec![
            r#"{"type":"session.started","session":{"id":"live_1","model":"gpt-live-1.2-codex","speech_eagerness":"medium"}}"#,
            r#"{"type":"session.input_transcript.delta","start_ms":1000,"end_ms":1400,"delta":"מה השעה?"}"#,
            r#"{"type":"session.delegation.created","offset_ms":1600,"delegation":{"id":"item_del_1","type":"delegation","target":"client"}}"#,
        ])
        .await
        .unwrap();

        assert!(matches!(next_loopback_event(&session).await, InputTranscript(_)));
        assert!(matches!(next_loopback_event(&session).await, InputSpeechEnded));
        assert!(matches!(next_loopback_event(&session).await, InputDelegated));
        assert!(matches!(
            next_loopback_event(&session).await,
            InputTranscriptComplete(Some(ref t)) if t == "מה השעה?"
        ));
        assert_eq!(
            session.attested_model().as_deref(),
            Some("gpt-live-1.2-codex")
        );

        let ToolCall { call_id, name, .. } = next_loopback_event(&session).await else {
            panic!("expected clock_now tool call");
        };
        assert_eq!(name, "clock_now");
        session
            .send_tool_response(&call_id, &name, json!({"time_24h":"11:30"}))
            .await
            .unwrap();

        let reply = next_context(&mut context).await;
        assert!(is_ga_complete(&reply), "expected GA [COMPLETE], got {reply}");
        assert_eq!(reply["delegation_id"], "item_del_1");
        assert_eq!(ga_complete_text(&reply), "השעה 11:30.");

        // Server acknowledges commentary and streams output deltas + 2 voiced Opus frames,
        // with ZERO `turn.done` events (exact `gpt-live-1.2-codex` GA wire behavior!).
        wire.send(vec![
            r#"{"type":"session.commentary.appended","start_ms":2000,"end_ms":2200}"#,
            r#"{"type":"session.output_transcript.delta","start_ms":2200,"end_ms":2600,"delta":"השעה אחת עשרה וחצי."}"#,
        ])
        .await
        .unwrap();
        audio.send(()).await.unwrap();
        audio.send(()).await.unwrap();

        let mut saw_caption = false;
        let mut saw_audio = false;
        let mut saw_complete = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match session.next_event(Duration::from_millis(300)).await {
                Ok(Some(OutputTranscript(t))) if t.contains("אחת עשרה") => saw_caption = true,
                Ok(Some(AudioPcm24k(p))) if !p.is_empty() => saw_audio = true,
                Ok(Some(TurnComplete)) => {
                    saw_complete = true;
                    break;
                }
                Ok(Some(_)) => {}
                Err(e) if e.contains("next_event timed out") => continue,
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert!(saw_caption && saw_audio && saw_complete, "stream-native turn must close cleanly without turn.done");

        // Turn 2: silent native delegation (`media_stop`) must emit `[STATUS]` immediately so
        // `gpt-live-1.2-codex` cancels any pending filler timer and stays silent.
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","start_ms":5000,"end_ms":5400,"delta":"Stop the music."}"#,
            r#"{"type":"session.delegation.created","offset_ms":5600,"delegation":{"id":"item_del_2","type":"delegation","target":"client"}}"#,
        ])
        .await
        .unwrap();
        let mut stop_call = None;
        for _ in 0..8 {
            if let ToolCall { call_id, name, .. } = next_loopback_event(&session).await {
                stop_call = Some((call_id, name));
                break;
            }
        }
        let (call_id, name) = stop_call.expect("expected media_stop tool call");
        assert_eq!(name, "media_stop");
        session
            .send_tool_response(&call_id, &name, json!({"ok":true,"silent_ack":true,"status":"stopped"}))
            .await
            .unwrap();
        assert!(matches!(next_loopback_event(&session).await, TurnComplete));
        let status = next_context(&mut context).await;
        assert!(is_ga_status(&status), "silent native delegation must send GA [STATUS]: {status}");
        assert_eq!(status["delegation_id"], "item_del_2");

        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn ga_live_never_emits_empty_delegation_id_before_first_server_handoff() {
        use VoiceEvent::*;
        let (session, wire, mut context, _) =
            codex_data_channel("offline".into(), vec![ToolDefinition::new("clock_now")]).await;
        assert!(matches!(next_loopback_event(&session).await, SessionReady));

        // Proactive send_text() before any server delegation_id exists must fail closed so
        // VoiceInbox does not mark messages delivered when GA cannot accept commentary yet.
        assert!(
            session.send_text("Proactive reminder").await.is_err(),
            "send_text must fail closed before first server delegation_id"
        );
        // Calling send_silent_context before any server delegation_id exists must NOT emit an
        // invalid empty-delegation_id frame; instead it buffers and flushes once the first
        // `session.delegation.created` arrives.
        session
            .send_silent_context("Screen shows memory game choices.")
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(200), context.recv())
                .await
                .is_err(),
            "must NOT send session.commentary.append before a real server delegation_id exists"
        );

        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","start_ms":100,"end_ms":400,"delta":"What time is it?"}"#,
            r#"{"type":"session.delegation.created","offset_ms":600,"delegation":{"id":"item_first","type":"delegation","target":"client"}}"#,
        ])
        .await
        .unwrap();
        let flushed = next_context(&mut context).await;
        assert!(is_ga_status(&flushed), "buffered context must flush as [STATUS]: {flushed}");
        assert_eq!(flushed["delegation_id"], "item_first");
        assert!(
            flushed["content"]
                .as_str()
                .unwrap()
                .contains("memory game choices")
        );

        session.close().await.unwrap();
    }

    #[test]
    fn ga_commentary_frame_enforces_caller_prefix_and_parses_flat_delegation_id() {
        let status = build_live_commentary_frame("del_1", "[STATUS]", "[COMPLETE] Do not speak");
        assert_eq!(status["type"], "session.commentary.append");
        assert_eq!(status["delegation_id"], "del_1");
        assert_eq!(status["content"], "[STATUS] Do not speak");

        let complete = build_live_commentary_frame("del_1", "[COMPLETE]", "[STATUS] Say this");
        assert_eq!(complete["content"], "[COMPLETE] Say this");

        let parsed_flat = parse_delegation_event(&json!({
            "type": "session.delegation.created",
            "delegation_id": "del_flat_99",
            "offset_ms": 900
        }));
        assert_eq!(parsed_flat, Some(("del_flat_99".into(), String::new())));
    }

    #[tokio::test]
    async fn ga_live_exchange_maps_http_400_to_protocol_and_requires_webrtc_and_session_id() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        async fn serve_once(status_line: &'static str, body: String) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
            format!("http://{addr}")
        }

        let session_json = build_chatgpt_live_session_json(&VoiceSessionConfig {
            model: DEFAULT_CODEX_LIVE_MODEL.into(),
            system_instruction: "Be brief.".into(),
            voice: "sol".into(),
            tools: vec![],
            manual_vad: false,
        });
        let offer = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\n";

        let bad_req_url = serve_once(
            "400 Bad Request",
            json!({"error":{"message":"invalid field"}}).to_string(),
        )
        .await;
        let err = exchange_chatgpt_live_session(&bad_req_url, "tok", offer, &session_json)
            .await
            .unwrap_err();
        assert!(
            matches!(err, CodexLiveError::Protocol(_)),
            "HTTP 400 must be Protocol (never AuthRefused), got {err:?}"
        );

        let wrong_transport_url = serve_once(
            "201 Created",
            json!({
                "session": {"id": "live_1"},
                "transport": {"type": "websocket", "sdp": "v=0\r\n"}
            })
            .to_string(),
        )
        .await;
        let err = exchange_chatgpt_live_session(&wrong_transport_url, "tok", offer, &session_json)
            .await
            .unwrap_err();
        assert!(matches!(err, CodexLiveError::Protocol(_)));

        let missing_sid_url = serve_once(
            "201 Created",
            json!({
                "session": {},
                "transport": {"type": "webrtc", "sdp": "v=0\r\n"}
            })
            .to_string(),
        )
        .await;
        let err = exchange_chatgpt_live_session(&missing_sid_url, "tok", offer, &session_json)
            .await
            .unwrap_err();
        assert!(matches!(err, CodexLiveError::Protocol(_)));

        // Even with a `Location: /live/sessions` header, missing `session.id` must fail closed.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let loc_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let _ = sock.read(&mut buf).await;
            let body = json!({
                "session": {},
                "transport": {"type": "webrtc", "sdp": "v=0\r\n"}
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 201 Created\r\nLocation: /live/sessions\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });
        let err = exchange_chatgpt_live_session(
            &format!("http://{loc_addr}"),
            "tok",
            offer,
            &session_json,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CodexLiveError::Protocol(_)));
    }

    #[tokio::test]
    async fn ga_live_direct_reply_finalizes_within_bridge_deadline_and_recovers_after_barge_in() {
        use VoiceEvent::*;
        let (session, wire, _, audio) = codex_data_channel("offline".into(), vec![]).await;
        assert!(matches!(next_loopback_event(&session).await, SessionReady));

        // 1. Direct GA reply without `turn.done` must emit `InputTranscriptComplete` within
        //    DIRECT_INPUT_FINALIZE_WAIT (~450 ms) — well under the bridge's 1,600 ms timeout —
        //    even while the assistant keeps speaking.
        let started = Instant::now();
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","start_ms":100,"end_ms":500,"delta":"Tell me a short fact."}"#,
            r#"{"type":"session.output_transcript.delta","start_ms":600,"end_ms":900,"delta":"Penguins swim fast."}"#,
        ])
        .await
        .unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputTranscript(_)));
        assert!(matches!(next_loopback_event(&session).await, OutputTranscript(_)));
        // Keep audio active beyond 500 ms so the turn stays open while recognition finalizes.
        tokio::time::sleep(Duration::from_millis(250)).await;
        audio.send(()).await.unwrap();
        let mut saw_final = false;
        let deadline = Instant::now() + Duration::from_millis(900);
        while Instant::now() < deadline {
            match session.next_event(Duration::from_millis(150)).await {
                Ok(Some(InputTranscriptComplete(Some(t)))) if t == "Tell me a short fact." => {
                    saw_final = true;
                    break;
                }
                Ok(Some(AudioPcm24k(_))) => {}
                Ok(Some(other)) => panic!("unexpected event before direct finalize: {other:?}"),
                Err(e) if e.contains("next_event timed out") => continue,
                other => panic!("unexpected error: {other:?}"),
            }
        }
        assert!(saw_final, "direct GA turn must finalize recognition before 1,600 ms bridge timeout");
        assert!(started.elapsed() < Duration::from_millis(1_300));

        // 2. Barge-in during active speech (with zero `turn.done` on GA) must NOT permanently mute
        //    the subsequent direct reply.
        session.interrupt().await.unwrap();
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","start_ms":3000,"end_ms":3400,"delta":"How about owls?"}"#,
        ])
        .await
        .unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputTranscript(t) if t == "How about owls?"));
        tokio::time::sleep(INTERRUPTED_AUDIO_QUIET + Duration::from_millis(80)).await;
        wire.send(vec![
            r#"{"type":"session.output_transcript.delta","start_ms":3900,"end_ms":4200,"delta":"Owls fly silently."}"#,
        ])
        .await
        .unwrap();
        let mut saw_owls = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match session.next_event(Duration::from_millis(200)).await {
                Ok(Some(OutputTranscript(t))) if t.contains("Owls fly silently") => {
                    saw_owls = true;
                    break;
                }
                Ok(Some(_)) => {}
                Err(e) if e.contains("next_event timed out") => continue,
                other => panic!("unexpected event after barge-in: {other:?}"),
            }
        }
        assert!(saw_owls, "direct GA reply after barge-in must reopen without user turn.done");
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn ga_live_silent_followup_releases_and_ga_timer_dispatches_locally_without_turn_done() {
        use VoiceEvent::*;
        let dir = tempfile::tempdir().unwrap();
        let (_, tools) = build_prod_facade_spike_config(dir.path()).unwrap();
        let (session, wire, mut context, _) = codex_data_channel("offline".into(), tools).await;
        assert!(matches!(next_loopback_event(&session).await, SessionReady));

        // 1. GA ID-only timer delegation (`offset_ms` present, no `request`, no `turn.done`)
        //    must execute locally with ZERO remote `/responses` calls after revision wait.
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","start_ms":100,"end_ms":700,"delta":"שים טיימר לשלוש דקות."}"#,
            r#"{"type":"session.delegation.created","offset_ms":800,"delegation":{"id":"del_timer_ga","type":"delegation","target":"client"}}"#,
        ])
        .await
        .unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputTranscript(_)));
        assert!(matches!(next_loopback_event(&session).await, InputSpeechEnded));
        assert!(matches!(next_loopback_event(&session).await, InputDelegated));
        assert!(matches!(
            next_loopback_event(&session).await,
            InputTranscriptComplete(Some(_))
        ));
        let ToolCall { call_id, name, arguments } = next_loopback_event(&session).await else {
            panic!("expected local timer tool call on GA offset_ms delegation");
        };
        assert_eq!(name, "timer");
        assert_eq!(arguments, json!({"action": "set", "duration_secs": 180}));
        assert_eq!(session.take_reasoning_activity().unwrap().requests, 0);
        session
            .send_tool_response(&call_id, &name, json!({"timer": {"id": "t1", "duration_secs": 180}}))
            .await
            .unwrap();
        let timer_reply = next_context(&mut context).await;
        assert!(is_ga_complete(&timer_reply));
        assert_eq!(timer_reply["delegation_id"], "del_timer_ga");

        // 2. Silent action (`media_stop`) followed immediately by a direct GA reply (no `turn.done`)
        //    must release from `SilentFollowup` and emit `OutputTranscript` + `TurnComplete`.
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","start_ms":2000,"end_ms":2400,"delta":"Stop the music."}"#,
            r#"{"type":"session.delegation.created","offset_ms":2500,"delegation":{"id":"del_stop_ga","type":"delegation","target":"client"}}"#,
        ])
        .await
        .unwrap();
        let mut stop_call = None;
        for _ in 0..8 {
            if let ToolCall { call_id, name, .. } = next_loopback_event(&session).await {
                stop_call = Some((call_id, name));
                break;
            }
        }
        let (call_id, name) = stop_call.expect("expected media_stop");
        session
            .send_tool_response(&call_id, &name, json!({"ok":true,"silent_ack":true,"status":"stopped"}))
            .await
            .unwrap();
        assert!(matches!(next_loopback_event(&session).await, TurnComplete));
        assert!(is_ga_status(&next_context(&mut context).await));

        // Now user asks a direct conversational question right after `media_stop` with no `turn.done`.
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","start_ms":4000,"end_ms":4400,"delta":"Thanks Quack."}"#,
            r#"{"type":"session.output_transcript.delta","start_ms":4600,"end_ms":4900,"delta":"You are welcome."}"#,
        ])
        .await
        .unwrap();
        let mut saw_welcome = false;
        let mut saw_done = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match session.next_event(Duration::from_millis(250)).await {
                Ok(Some(OutputTranscript(t))) if t.contains("You are welcome") => saw_welcome = true,
                Ok(Some(TurnComplete)) if saw_welcome => {
                    saw_done = true;
                    break;
                }
                Ok(Some(_)) => {}
                Err(e) if e.contains("next_event timed out") => continue,
                other => panic!("unexpected event in silent followup: {other:?}"),
            }
        }
        assert!(saw_welcome && saw_done, "SilentFollowup must release without turn.done on GA");
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn ga_turn1_local_endpoint_defers_until_first_server_delegation_id() {
        use VoiceEvent::*;
        for attested in [true, false] {
            let tools = vec![ToolDefinition::new("clock_now")];
            let (session, wire, mut context, _) = codex_data_channel("offline".into(), tools).await;
            assert!(matches!(next_loopback_event(&session).await, SessionReady));

            // Test both attested `session.started` and model-less `session.started`: Turn 1 has
            // no server delegation_id yet, so LocalEndpoint must never start a local lookup.
            let mut frames = Vec::new();
            if attested {
                frames.push(
                    r#"{"type":"session.started","session":{"id":"live_ga_1","model":"gpt-live-1.2-codex"}}"#,
                );
            }
            frames.push(
                r#"{"type":"session.input_transcript.delta","start_ms":100,"end_ms":500,"delta":"What time is it?"}"#,
            );
            wire.send(frames).await.unwrap();
            assert!(matches!(next_loopback_event(&session).await, InputTranscript(_)));

            // LocalEndpoint on Turn 1 must NOT prematurely emit InputLocalLookup before a delegation_id exists.
            session
                .commit_audio_guarded(Arc::new(|enqueue| {
                    enqueue()?;
                    Ok(true)
                }))
                .await
                .unwrap();
            assert!(
                session
                    .next_event(Duration::from_millis(
                        crate::voice::spoken::REVISION_WAIT_MS + 120,
                    ))
                    .await
                    .is_err(),
                "GA Turn 1 LocalEndpoint must defer until a server delegation_id exists (attested={attested})"
            );

            // Native GA delegation arrives with a real delegation_id -> dispatches immediately & speaks.
            wire.send(vec![
                r#"{"type":"session.delegation.created","offset_ms":600,"delegation":{"id":"del_t1","type":"delegation","target":"client"}}"#,
            ])
            .await
            .unwrap();
            assert!(matches!(next_loopback_event(&session).await, InputSpeechEnded));
            assert!(matches!(next_loopback_event(&session).await, InputDelegated));
            assert!(matches!(
                next_loopback_event(&session).await,
                InputTranscriptComplete(Some(ref t)) if t == "What time is it?"
            ));
            let ToolCall { call_id, name, .. } = next_loopback_event(&session).await else {
                panic!("expected clock_now on native GA Turn 1 delegation");
            };
            assert_eq!(name, "clock_now");
            session
                .send_tool_response(&call_id, &name, json!({"time_24h": "12:00"}))
                .await
                .unwrap();
            let reply = next_context(&mut context).await;
            assert!(is_ga_complete(&reply));
            assert_eq!(reply["delegation_id"], "del_t1");

            session.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn ga_provisional_timer_correction_and_silent_replay_dedup_work_without_turn_done() {
        use VoiceEvent::*;
        let dir = tempfile::tempdir().unwrap();
        let (_, tools) = build_prod_facade_spike_config(dir.path()).unwrap();
        let (session, wire, mut context, _) = codex_data_channel("offline".into(), tools).await;
        assert!(matches!(next_loopback_event(&session).await, SessionReady));

        // 1. GA ID-only timer delegation followed within REVISION_WAIT_MS by a fragmented
        //    spoken correction ("no," then "make it four minutes.") MUST execute 240s,
        //    never the superseded 180s, and emit delayed InputTranscriptComplete before ToolCall.
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","start_ms":100,"end_ms":500,"delta":"Set a timer for three minutes"}"#,
            r#"{"type":"session.delegation.created","offset_ms":900,"delegation":{"id":"del_rev_1","type":"delegation","target":"client"}}"#,
        ])
        .await
        .unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputTranscript(_)));
        assert!(matches!(next_loopback_event(&session).await, InputSpeechEnded));
        assert!(matches!(next_loopback_event(&session).await, InputDelegated));
        tokio::time::sleep(Duration::from_millis(60)).await;
        // Delayed fragment inside unobserved 550..850 ms (below offset_ms=900) must NOT be dropped!
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","start_ms":550,"end_ms":700,"delta":"no,"}"#,
        ])
        .await
        .unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputTranscript(_)));
        tokio::time::sleep(Duration::from_millis(60)).await;
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","start_ms":720,"end_ms":880,"delta":"make it four minutes."}"#,
        ])
        .await
        .unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputTranscript(_)));
        assert!(matches!(
            next_loopback_event(&session).await,
            InputTranscriptComplete(Some(_))
        ));
        let ToolCall { call_id, name, arguments } = next_loopback_event(&session).await else {
            panic!("expected corrected timer call");
        };
        assert_eq!(name, "timer");
        assert_eq!(
            arguments,
            json!({"action": "set", "duration_secs": 240}),
            "GA provisional timer correction must NOT execute the superseded 180s timer"
        );
        session
            .send_tool_response(&call_id, &name, json!({"timer": {"id": "t1", "duration_secs": 240}}))
            .await
            .unwrap();
        let reply = next_context(&mut context).await;
        assert!(is_ga_complete(&reply));

        // 1b. Spoken withdrawal ("actually no, don't set a timer") MUST cancel without running
        //     any tool and MUST still emit TurnComplete (never cleared by fall-through).
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","start_ms":1200,"end_ms":1500,"delta":"Set a timer for five minutes"}"#,
            r#"{"type":"session.delegation.created","offset_ms":1600,"delegation":{"id":"del_veto_1","type":"delegation","target":"client"}}"#,
        ])
        .await
        .unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputTranscript(_)));
        assert!(matches!(next_loopback_event(&session).await, InputSpeechEnded));
        assert!(matches!(next_loopback_event(&session).await, InputDelegated));
        tokio::time::sleep(Duration::from_millis(60)).await;
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","start_ms":1650,"end_ms":1900,"delta":"actually never mind, don't set it."}"#,
        ])
        .await
        .unwrap();
        assert!(matches!(next_loopback_event(&session).await, InputTranscript(_)));
        assert!(matches!(next_loopback_event(&session).await, TurnComplete));
        assert!(is_ga_status(&next_context(&mut context).await));

        // 2. Completed silent delegation ID must enter recent_device_delegation_ids so a late
        //    replay cannot hijack the next turn's pending words.
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","start_ms":2000,"end_ms":2400,"delta":"Stop the music."}"#,
            r#"{"type":"session.delegation.created","offset_ms":2500,"delegation":{"id":"del_silent_A","type":"delegation","target":"client"}}"#,
        ])
        .await
        .unwrap();
        let mut stop_call = None;
        for _ in 0..8 {
            if let ToolCall { call_id, name, .. } = next_loopback_event(&session).await {
                stop_call = Some((call_id, name));
                break;
            }
        }
        let (call_id, name) = stop_call.expect("expected media_stop");
        session
            .send_tool_response(&call_id, &name, json!({"ok":true,"silent_ack":true,"status":"stopped"}))
            .await
            .unwrap();
        assert!(matches!(next_loopback_event(&session).await, TurnComplete));
        assert!(is_ga_status(&next_context(&mut context).await));

        // Fresh Turn B starts; replayed del_silent_A arrives first and MUST be ignored so del_B gets Turn B!
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","start_ms":4000,"end_ms":4400,"delta":"What time is it?"}"#,
            r#"{"type":"session.delegation.created","offset_ms":2500,"delegation":{"id":"del_silent_A","type":"delegation","target":"client"}}"#,
            r#"{"type":"session.delegation.created","offset_ms":4500,"delegation":{"id":"del_clock_B","type":"delegation","target":"client"}}"#,
        ])
        .await
        .unwrap();
        let mut clock_call = None;
        for _ in 0..8 {
            if let ToolCall { call_id, name, .. } = next_loopback_event(&session).await {
                clock_call = Some((call_id, name));
                break;
            }
        }
        let (call_id, name) = clock_call.expect("del_clock_B must still receive Turn B's words");
        assert_eq!(name, "clock_now");
        session
            .send_tool_response(&call_id, &name, json!({"time_24h": "12:00"}))
            .await
            .unwrap();
        let clock_reply = next_context(&mut context).await;
        assert!(is_ga_complete(&clock_reply));
        assert_eq!(clock_reply["delegation_id"], "del_clock_B");

        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn ga_muted_recovery_emits_admission_and_direct_finalize_updates_word_game() {
        use VoiceEvent::*;
        let dir = tempfile::tempdir().unwrap();
        let (_, tools) = build_prod_facade_spike_config(dir.path()).unwrap();
        let (session, wire, mut context, _) = codex_data_channel("offline".into(), tools).await;
        assert!(matches!(next_loopback_event(&session).await, SessionReady));

        // 1. Spoken word-game setup finalized via GA direct-reply timer (zero `turn.done(user)`)
        //    must call `word_game.observe()` so the cue turn stays unmuted and direct!
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","start_ms":100,"end_ms":600,"delta":"When I say pause the music, say moon."}"#,
            r#"{"type":"session.output_transcript.delta","start_ms":700,"end_ms":1000,"delta":"Got it, ready!"}"#,
        ])
        .await
        .unwrap();
        let mut saw_setup_final = false;
        let mut saw_setup_done = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match session.next_event(Duration::from_millis(200)).await {
                Ok(Some(InputTranscriptComplete(Some(_)))) => saw_setup_final = true,
                Ok(Some(TurnComplete)) => {
                    saw_setup_done = true;
                    break;
                }
                Ok(Some(_)) => {}
                Err(e) if e.contains("next_event timed out") => continue,
                other => panic!("unexpected event in word game setup: {other:?}"),
            }
        }
        assert!(saw_setup_final && saw_setup_done);

        // Now speak the cue: must NOT be muted or trigger media recovery!
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","start_ms":3000,"end_ms":3400,"delta":"Pause the music."}"#,
            r#"{"type":"session.output_transcript.delta","start_ms":3500,"end_ms":3800,"delta":"Moon!"}"#,
        ])
        .await
        .unwrap();
        let mut saw_moon = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match session.next_event(Duration::from_millis(200)).await {
                Ok(Some(OutputTranscript(t))) if t.contains("Moon") => saw_moon = true,
                Ok(Some(ToolCall { name, .. })) => {
                    panic!("word game cue must stay direct, not invoke tool {name}");
                }
                Ok(Some(TurnComplete)) if saw_moon => break,
                Ok(Some(_)) => {}
                Err(e) if e.contains("next_event timed out") => continue,
                other => panic!("unexpected event in word game cue: {other:?}"),
            }
        }
        assert!(saw_moon, "word game cue must stay unmuted after GA direct setup");

        // 2. Muted direct clock answer that quiet-closes without delegation on GA MUST emit
        //    `InputTranscriptComplete` before recovery `ToolCall` so the bridge grants admission.
        wire.send(vec![
            r#"{"type":"session.delegation.created","offset_ms":3900,"delegation":{"id":"prior_del","type":"delegation","target":"client"}}"#,
            r#"{"type":"session.input_transcript.delta","start_ms":5000,"end_ms":5400,"delta":"What time is it?"}"#,
            r#"{"type":"session.output_transcript.delta","start_ms":5500,"end_ms":5800,"delta":"I cannot check the time."}"#,
        ])
        .await
        .unwrap();
        let mut saw_admission = false;
        let mut saw_clock = None;
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            match session.next_event(Duration::from_millis(200)).await {
                Ok(Some(InputTranscriptComplete(Some(t)))) if t == "What time is it?" => {
                    saw_admission = true;
                }
                Ok(Some(ToolCall { call_id, name, .. })) if name == "clock_now" => {
                    assert!(
                        saw_admission,
                        "muted GA recovery must emit InputTranscriptComplete before ToolCall"
                    );
                    saw_clock = Some((call_id, name));
                    break;
                }
                Ok(Some(_)) => {}
                Err(e) if e.contains("next_event timed out") => continue,
                other => panic!("unexpected event in muted recovery: {other:?}"),
            }
        }
        let (call_id, name) = saw_clock.expect("expected recovered clock_now tool call");
        session
            .send_tool_response(&call_id, &name, json!({"time_24h": "12:00"}))
            .await
            .unwrap();
        let reply = next_context(&mut context).await;
        assert!(is_ga_complete(&reply));
        session.close().await.unwrap();
    }
}

#[cfg(test)]
mod brain_rule_tests {
    #[test]
    fn brain_is_told_to_finish_a_stop_and_play_request() {
        let rules = super::build_codex_brain_instructions("");
        assert!(rules.contains("never answer it with `media_stop` alone"), "{rules}");
    }
}
