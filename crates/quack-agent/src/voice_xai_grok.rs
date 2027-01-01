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
use futures_util::{Sink, SinkExt, StreamExt};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use reqwest::redirect::Policy;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, Notify, oneshot};
use tokio_tungstenite::MaybeTlsStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use crate::voice::{
    DEFAULT_UPLINK_BATCH_MS, PcmUplinkBatcher, ToolDefinition, ToolReplyPlan, VoiceEvent,
    VoiceSession, VoiceSessionConfig, ensure_rustls_crypto_provider,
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
const CLIENT_SECRET_MIN_REMAINING: Duration = Duration::from_secs(45);
// WHY: xAI server_vad adds ~530 ms of internal end-of-speech hangover on top of
// `silence_duration_ms`. Paired 5-trial family runs proved 240 ms (~770 ms real
// silence) prematurely split 800–900 ms mid-utterance pauses (`paused-en`, `paused-ru`);
// 380 ms (~910 ms real silence) keeps 15/15 paused compound requests intact while
// staying below the 1,000 ms local EOS fallback timer.
const END_OF_TURN_SILENCE_MS: u32 = 380;
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const SETUP_ACK_TIMEOUT: Duration = Duration::from_secs(15);
/// How long one silent connection stays ready after a conversation. Kitchen traces put more than
/// half of all wakes within 30 s of the previous goodbye, each paying 1.6–4.6 s to reconnect;
/// periodic pings retire dead sockets before a later wake hits them.
const STANDBY_TTL: Duration = Duration::from_secs(180);
const STANDBY_PING_INTERVAL: Duration = Duration::from_secs(30);
/// A standby that cannot confirm fresh instructions this fast is worse than a new connection.
const STANDBY_ACK_TIMEOUT: Duration = Duration::from_millis(2_500);
const MAX_HTTP_BODY_BYTES: usize = 64 * 1024;
/// Minimum 16 kHz mono PCM16 bytes (100 ms) required by Realtime `input_audio_buffer.commit`.
const MIN_COMMIT_PCM16_BYTES: usize = 3_200;
/// Maximum 16 kHz mono PCM16 bytes per `input_audio_buffer.append` frame (`40 ms`, matching
/// `DEFAULT_UPLINK_BATCH_MS`). Slicing larger cold-connect backlog bursts (`16 KB` / `500 ms`)
/// into `40 ms` WebSocket frames prevents Grok `server_vad` / `grok-transcribe` from shifting
/// `audio_start_ms` or corrupting short Hebrew Turn-1 commands.
const MAX_GROK_APPEND_PCM_BYTES: usize =
    DEFAULT_UPLINK_BATCH_MS as usize * crate::voice::PCM16_16K_BYTES_PER_MS;
mod input;
mod receipt;
mod sound;
use input::{GrokInputAsrState, RejectedFinal};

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
    /// Where this display keeps a ready connection between conversations. None by default, so
    /// replays never leave a second live session behind.
    pub standby: Option<GrokStandby>,
}

impl fmt::Debug for XaiVoiceConnectOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XaiVoiceConnectOptions")
            .field("api_base_url", &self.api_base_url)
            .field("issuer_override", &self.issuer_override)
            .field("uplink_batch_ms", &self.uplink_batch_ms)
            .field("silence_duration_ms", &self.silence_duration_ms)
            .field("setup_timeout", &self.setup_timeout)
            .field("standby", &self.standby.is_some())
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
            standby: None,
        }
    }
}

/// Convert Quack `ToolDefinition`s into OpenAI-Realtime function tool declarations for `session.update`.
pub fn to_grok_realtime_tools(tools: &[ToolDefinition]) -> Vec<Value> {
    // xAI realtime and GPT's delegated solver use the same flat schema.
    crate::voice_openai_codex::to_responses_tools(tools)
}

/// Construct the exact system instruction string sent to Grok Voice (`grok-voice-latest`),
/// also used by `voice.rs` to stamp an accurate `TurnTrace.prompt_sha256`.
pub fn build_grok_voice_instructions(base_instruction: &str) -> String {
    let grok_discipline = "\
GROK VOICE STYLE & TOOL DISCIPLINE:
- First distinguish quoted words, pretend play and corrections from real commands. During a call-and-response game, even an apparent command can be the cue. Say the agreed answer with NO tool call. Respect requests for voice only.
- When asked to say or repeat specific words or a number (e.g. \"say ...\", \"תגיד ...\", \"скажи ...\"), speak ONLY those exact words with NO tool call (never call `conversation_end`) and stay ready for follow-up.
- For a timer control use the timer ID from the most recent successful receipt. A pause, resume, cancellation or status check never starts a new timer. Ask about an ambiguous duration or target. Do not guess a unit or repeat a failed change.
- Match each new request independently and switch languages immediately mid-session (including between Hebrew, Russian, and English). On tool results obey `reply_lang` strictly for that single result: he means Hebrew, ru means Russian, en means English. Speak numbers, units and times in that language and ignore the language of field names.
- Use a warm, lively voice. Give the answer first in one short sentence unless asked for detail.
- Call tools SILENTLY first with ZERO pre-tool filler (never say \"Checking\", \"Let me check\", \"One moment\", or \"בודק את זה\" before invoking a tool).
- Launching `canvas_show` automatically stops active music or media; never pair `media_stop` with `canvas_show`.
- For weather, give only current temperature and sky plus today's high/low in Celsius/metric unless the user explicitly asked for Fahrenheit or a multi-day forecast; never recite a multi-day essay.
- Avoid sign-offs and filler such as \"Enjoy!\", \"תהנו!\" or \"שימו לב!\".
- For any requested sound, call `sounds(action=\"play\")` silently first with English `subject` (use `sounds(action=\"search\")` only for open browsing). When a `sounds` result has status `playing`, `replaying`, or `playing_alternate`: if `say` is present, speak ONLY those exact words; otherwise say one brief, warm, natural 2–5 word phrase in `reply_lang` naming `subject` (and `variant` if present), varying your phrasing rather than repeating a fixed script, as a single phrase with no second sentence, no sign-off, and no sound imitation—never say \"I replayed it\" without naming `subject`, because the device plays the real recording next. Never describe the picture, repeat the tool call, or speak JSON or tool details.";
    let trimmed = base_instruction.trim();
    format!("{}\n\n{grok_discipline}\n\n{trimmed}", crate::prompt::LIVE_TURN_RULES)
}

/// Build the initial `session.update` frame sent right after opening the Grok Voice WebSocket.
pub fn build_grok_session_update(cfg: &VoiceSessionConfig, silence_duration_ms: u32) -> Value {
    let voice = resolve_xai_live_voice(&cfg.voice);
    let instructions = if cfg.tools.is_empty() {
        cfg.system_instruction.trim().to_string()
    } else {
        crate::prompt::with_voice_grammar(build_grok_voice_instructions(&cfg.system_instruction), voice)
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
            "threshold": 0.55,
            "prefix_padding_ms": 300,
            "silence_duration_ms": silence_duration_ms,
        });
    }
    json!({
        "type": "session.update",
        "session": session,
    })
}

#[derive(Clone)]
struct CachedClientSecret {
    api_base: String,
    token_hash: [u8; 32],
    secret: String,
    expires_at: Instant,
}

#[derive(Default)]
struct ClientSecretCacheState {
    slot: Option<CachedClientSecret>,
    in_flight: bool,
    generation: u64,
}

impl ClientSecretCacheState {
    fn take_fresh(
        &mut self,
        api_base: &str,
        token_hash: [u8; 32],
        now: Instant,
    ) -> Option<String> {
        let entry = self.slot.take()?;
        if entry.api_base == api_base
            && entry.token_hash == token_hash
            && entry.expires_at.saturating_duration_since(now) >= CLIENT_SECRET_MIN_REMAINING
        {
            Some(entry.secret)
        } else {
            None
        }
    }

    fn try_start_refill(&mut self) -> Option<u64> {
        if self.in_flight {
            return None;
        }
        self.in_flight = true;
        Some(self.generation)
    }

    fn finish_refill(&mut self, expected_generation: u64, entry: Option<CachedClientSecret>) {
        if self.generation == expected_generation {
            self.in_flight = false;
            self.slot = entry;
        }
    }

    /// Also releases the refill claim: a refill cut short never reports back, and one that still
    /// does belongs to the old generation.
    fn clear(&mut self) {
        *self = Self {
            generation: self.generation.wrapping_add(1),
            ..Self::default()
        };
    }
}

fn client_secret_cache() -> &'static std::sync::Mutex<ClientSecretCacheState> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<ClientSecretCacheState>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(ClientSecretCacheState::default()))
}

fn normalized_api_base(api_base_url: &str) -> String {
    api_base_url.trim().trim_end_matches('/').to_string()
}

fn token_sha256(access_token: &str) -> [u8; 32] {
    let digest = Sha256::digest(access_token.trim().as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn take_cached_xai_client_secret(api_base: &str, token_hash: [u8; 32]) -> Option<String> {
    client_secret_cache()
        .lock()
        .unwrap()
        .take_fresh(api_base, token_hash, Instant::now())
}

fn xai_auth_epoch_watch() -> &'static tokio::sync::watch::Sender<u64> {
    static EPOCH: std::sync::OnceLock<tokio::sync::watch::Sender<u64>> =
        std::sync::OnceLock::new();
    EPOCH.get_or_init(|| tokio::sync::watch::channel(0).0)
}

fn current_xai_auth_epoch() -> u64 {
    *xai_auth_epoch_watch().borrow()
}

async fn wait_for_xai_auth_epoch_change(
    rx: &mut tokio::sync::watch::Receiver<u64>,
    expected: u64,
) {
    while *rx.borrow_and_update() == expected {
        if rx.changed().await.is_err() {
            return;
        }
    }
}

fn clear_cached_xai_client_secret_cache_only() {
    client_secret_cache().lock().unwrap().clear();
}

/// Clear any process-cached ephemeral xAI realtime `client_secret`, retire any
/// active or queued standby connection for older credentials, and prevent any
/// in-flight background pre-mint from repopulating stale credentials.
pub fn clear_cached_xai_client_secret() {
    xai_auth_epoch_watch().send_modify(|epoch| *epoch = epoch.wrapping_add(1));
    clear_cached_xai_client_secret_cache_only();
}

/// What a finished conversation needs to prepare the next connection.
#[derive(Clone)]
struct StandbyPlan {
    slot: GrokStandby,
    api_base: String,
    ws_url: String,
    access_token: String,
    token_hash: [u8; 32],
    auth_epoch: u64,
    session_update: String,
    setup_timeout: Duration,
}

/// One idle connection, owned by the task that answers its keepalives.
struct ReadySocket {
    ws_url: String,
    token_hash: [u8; 32],
    auth_epoch: u64,
    take: oneshot::Sender<oneshot::Sender<WsStream>>,
}

#[derive(Default)]
struct StandbyState {
    ready: Option<ReadySocket>,
    generation: u64,
}

/// The connection a display keeps ready for [`STANDBY_TTL`] after a conversation.
///
/// INVARIANT: a standby has carried instructions but never microphone audio. The next wake sends
/// its own `session.update` before anything else, so it can never act on the previous state.
/// Another sign-in or model never matches the key, and dropping the slot closes the socket.
#[derive(Clone, Default)]
pub struct GrokStandby(Arc<std::sync::Mutex<StandbyState>>);

impl GrokStandby {
    /// Close whatever is ready. A connection still being prepared sees the new generation and
    /// closes itself.
    fn retire(&self) -> u64 {
        let mut state = self.0.lock().unwrap();
        state.ready = None;
        state.generation = state.generation.wrapping_add(1);
        state.generation
    }

    fn offer(&self, generation: u64, ready: ReadySocket) -> bool {
        let mut state = self.0.lock().unwrap();
        let current = state.generation == generation;
        if current {
            state.ready = Some(ready);
        }
        current
    }

    async fn take(&self, ws_url: &str, token_hash: [u8; 32], auth_epoch: u64) -> Option<WsStream> {
        let ready = {
            let mut state = self.0.lock().unwrap();
            state.generation = state.generation.wrapping_add(1);
            state.ready.take()?
        };
        if ready.ws_url != ws_url || ready.token_hash != token_hash || ready.auth_epoch != auth_epoch
        {
            return None;
        }
        let (reply, socket) = oneshot::channel();
        ready.take.send(reply).ok()?;
        socket.await.ok()
    }
}

/// Answer keepalives and probe socket liveness until a wake takes the socket, auth signs out,
/// a ping goes unanswered, or its time is up.
async fn hold_grok_standby(
    ws: WsStream,
    taken: oneshot::Receiver<oneshot::Sender<WsStream>>,
    ttl: Duration,
    ping_interval: Duration,
    auth_epoch: u64,
) -> &'static str {
    hold_grok_standby_with_auth_watch(
        ws,
        taken,
        ttl,
        ping_interval,
        auth_epoch,
        xai_auth_epoch_watch().subscribe(),
    )
    .await
}

async fn hold_grok_standby_with_auth_watch(
    mut ws: WsStream,
    mut taken: oneshot::Receiver<oneshot::Sender<WsStream>>,
    ttl: Duration,
    ping_interval: Duration,
    auth_epoch: u64,
    mut auth_rx: tokio::sync::watch::Receiver<u64>,
) -> &'static str {
    let started = Instant::now();
    let log_close = |reason: &'static str| -> &'static str {
        log::info!(
            event = "xai_grok_standby_closed",
            reason = reason,
            age_ms = started.elapsed().as_millis() as u64;
            "Standby Grok connection closed ({reason})"
        );
        reason
    };

    if *auth_rx.borrow_and_update() != auth_epoch {
        let _ = tokio::time::timeout(Duration::from_millis(500), ws.close(None)).await;
        return log_close("auth_change");
    }
    let expiry = tokio::time::sleep(ttl);
    let mut ping_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + ping_interval,
        ping_interval,
    );
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tokio::pin!(expiry);
    let mut awaiting_liveness = false;
    loop {
        tokio::select! {
            biased;
            changed = auth_rx.changed() => {
                if changed.is_err() || *auth_rx.borrow_and_update() != auth_epoch {
                    let _ = tokio::time::timeout(Duration::from_millis(500), ws.close(None)).await;
                    return log_close("auth_change");
                }
            }
            request = &mut taken => {
                let reason = match request {
                    Ok(reply) => {
                        if let Err(mut ws) = reply.send(ws) {
                            let _ = tokio::time::timeout(Duration::from_millis(500), ws.close(None)).await;
                        }
                        "taken"
                    }
                    Err(_) => {
                        // retired: signed out, replaced or shutting down
                        let _ = tokio::time::timeout(Duration::from_millis(500), ws.close(None)).await;
                        "retired"
                    }
                };
                return log_close(reason);
            }
            _ = &mut expiry => {
                let _ = tokio::time::timeout(Duration::from_millis(500), ws.close(None)).await;
                return log_close("ttl");
            }
            _ = ping_tick.tick() => {
                if awaiting_liveness {
                    let _ = tokio::time::timeout(Duration::from_millis(500), ws.close(None)).await;
                    return log_close("ping_timeout");
                }
                match tokio::time::timeout(
                    ping_interval,
                    ws.send(Message::Ping(Vec::new().into())),
                )
                .await
                {
                    Ok(Ok(())) => {
                        awaiting_liveness = true;
                    }
                    Ok(Err(_)) => {
                        return log_close("error");
                    }
                    Err(_) => {
                        return log_close("ping_timeout");
                    }
                }
            }
            frame = ws.next() => match frame {
                Some(Ok(Message::Close(_))) | None => {
                    return log_close("server_close");
                }
                Some(Err(_)) => {
                    return log_close("error");
                }
                Some(Ok(Message::Ping(_))) => {
                    awaiting_liveness = false;
                    if ws.flush().await.is_err() {
                        return log_close("error");
                    }
                }
                Some(Ok(_)) => {
                    awaiting_liveness = false;
                }
            },
        }
    }
}

fn spawn_grok_standby(plan: StandbyPlan) {
    let generation = plan.slot.retire();
    if current_xai_auth_epoch() != plan.auth_epoch {
        return;
    }
    let mut auth_rx = xai_auth_epoch_watch().subscribe();
    tokio::spawn(async move {
        if *auth_rx.borrow_and_update() != plan.auth_epoch {
            return;
        }
        let prepared = async {
            let secret = match take_cached_xai_client_secret(&plan.api_base, plan.token_hash) {
                Some(secret) => secret,
                None => mint_xai_client_secret(&plan.api_base, &plan.access_token).await?,
            };
            if current_xai_auth_epoch() != plan.auth_epoch {
                return Err(XaiLiveError::AuthRefused {
                    status: 401,
                    detail: "xAI auth disconnected before standby connect".into(),
                });
            }
            // The pre-minted secret still speeds up a wake that comes after the standby expired.
            spawn_xai_client_secret_refill(
                plan.api_base.clone(),
                plan.access_token.clone(),
                plan.auth_epoch,
            );
            let mut ws = open_grok_websocket(&plan.ws_url, &secret, plan.setup_timeout).await?;
            configure_grok_session(&mut ws, plan.session_update, plan.setup_timeout).await?;
            Ok::<_, XaiLiveError>(ws)
        };
        let prepared = tokio::select! {
            biased;
            _ = wait_for_xai_auth_epoch_change(&mut auth_rx, plan.auth_epoch) => return,
            res = prepared => res,
        };
        let mut ws = match prepared {
            Ok(ws) => ws,
            Err(err) => {
                log::debug!(event = "xai_grok_standby_unavailable", kind = err.kind_tag();
                    "Could not prepare a standby Grok connection");
                return;
            }
        };
        if current_xai_auth_epoch() != plan.auth_epoch {
            let _ = ws.close(None).await;
            return;
        }
        let (take, taken) = oneshot::channel();
        let ready = ReadySocket {
            ws_url: plan.ws_url,
            token_hash: plan.token_hash,
            auth_epoch: plan.auth_epoch,
            take,
        };
        if current_xai_auth_epoch() == plan.auth_epoch && plan.slot.offer(generation, ready) {
            drop(plan.slot); // The display owns the slot. This task must not keep it alive.
            let _ = hold_grok_standby(
                ws,
                taken,
                STANDBY_TTL,
                STANDBY_PING_INTERVAL,
                plan.auth_epoch,
            )
            .await;
        } else {
            let _ = ws.close(None).await;
        }
    });
}

fn spawn_xai_client_secret_refill(
    api_base_url: String,
    access_token: String,
    expected_auth_epoch: u64,
) {
    if current_xai_auth_epoch() != expected_auth_epoch {
        return;
    }
    let Some(generation) = client_secret_cache().lock().unwrap().try_start_refill() else {
        return;
    };
    let mut auth_rx = xai_auth_epoch_watch().subscribe();
    tokio::spawn(async move {
        if *auth_rx.borrow_and_update() != expected_auth_epoch {
            client_secret_cache()
                .lock()
                .unwrap()
                .finish_refill(generation, None);
            return;
        }
        let norm_base = normalized_api_base(&api_base_url);
        let token_hash = token_sha256(&access_token);
        let started = Instant::now();
        let minted = tokio::select! {
            biased;
            _ = wait_for_xai_auth_epoch_change(&mut auth_rx, expected_auth_epoch) => {
                client_secret_cache()
                    .lock()
                    .unwrap()
                    .finish_refill(generation, None);
                return;
            }
            res = mint_xai_client_secret(&norm_base, &access_token) => res,
        };
        match minted {
            Ok(secret) => {
                let entry = (current_xai_auth_epoch() == expected_auth_epoch).then_some(
                    CachedClientSecret {
                        api_base: norm_base,
                        token_hash,
                        secret,
                        expires_at: started + Duration::from_secs(CLIENT_SECRET_TTL_SECS),
                    },
                );
                client_secret_cache()
                    .lock()
                    .unwrap()
                    .finish_refill(generation, entry);
            }
            Err(err) => {
                client_secret_cache()
                    .lock()
                    .unwrap()
                    .finish_refill(generation, None);
                log::debug!(
                    event = "xai_grok_client_secret_premint_failed",
                    kind = err.kind_tag();
                    "Background xAI client_secret pre-mint failed"
                );
            }
        }
    });
}

fn xai_http_client() -> Result<&'static reqwest::Client, XaiLiveError> {
    ensure_rustls_crypto_provider();
    // A mint is on the cold-wake critical path. Reuse only connections across
    // sessions. Each request supplies its own current authorization header.
    static CLIENT: std::sync::OnceLock<Result<reqwest::Client, String>> =
        std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .redirect(Policy::none())
                .timeout(HTTP_TIMEOUT)
                .pool_idle_timeout(Some(Duration::from_secs(300)))
                .tcp_keepalive(Some(Duration::from_secs(30)))
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(|e| XaiLiveError::Transport(e.clone()))
}

/// Mint a short-lived realtime client secret via `POST {api_base_url}/realtime/client_secrets`.
pub async fn mint_xai_client_secret(
    api_base_url: &str,
    bearer: &str,
) -> Result<String, XaiLiveError> {
    let client = xai_http_client()?;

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

const MAX_RETIRED_RESPONSE_IDS: usize = 32;
const MAX_RESPONSE_ID_BYTES: usize = 256;
const PRE_PLAY_HOLD_MAX_WAIT: Duration = Duration::from_millis(1_500);

fn is_sound_tool_name(name: &str) -> bool {
    name == "sounds" || name.starts_with("sounds.")
}

fn is_sound_search_response(name: &str, resp_val: &Value) -> bool {
    if name == "sounds.search" {
        return true;
    }
    if name == "sounds" {
        let status = resp_val.get("status").and_then(Value::as_str).unwrap_or("");
        let is_playing = matches!(status, "playing" | "replaying" | "playing_alternate");
        return !is_playing
            && (resp_val.get("results").is_some()
                || resp_val.get("matches").is_some()
                || resp_val.get("candidates").is_some());
    }
    false
}

/// Bounded pre-play speech hold armed right after a non-playing `sounds` lookup (`search` /
/// `candidates`) response. If Grok speaks before invoking `sounds(action="play")` in the same
/// response (e.g. `"Вот пингвин."` + `sounds.play`), the held pre-play speech is dropped and a
/// response-scoped suppression latch blocks any trailing pre-play audio until `response.done`.
/// Pure browse replies flush cleanly on `response.done` or at `PRE_PLAY_HOLD_MAX_WAIT` measured
/// from the first held speech chunk.
#[derive(Debug)]
struct PrePlaySpeechHold {
    deadline: Option<Instant>,
    events: Vec<VoiceEvent>,
    pcm_bytes: usize,
    transcript_chars: usize,
}

impl PrePlaySpeechHold {
    fn new() -> Self {
        Self {
            deadline: None,
            events: Vec::new(),
            pcm_bytes: 0,
            transcript_chars: 0,
        }
    }

    fn had_speech(&self) -> bool {
        self.pcm_bytes > 0 || self.transcript_chars > 0
    }

    fn push(&mut self, ev: VoiceEvent) -> Result<(), Vec<VoiceEvent>> {
        let now = Instant::now();
        match &ev {
            VoiceEvent::AudioPcm24k(pcm) => {
                let deadline = *self
                    .deadline
                    .get_or_insert_with(|| now + PRE_PLAY_HOLD_MAX_WAIT);
                if now >= deadline || self.pcm_bytes + pcm.len() > sound::MAX_PCM_BYTES {
                    let mut out = std::mem::take(&mut self.events);
                    out.push(ev);
                    return Err(out);
                }
                self.pcm_bytes += pcm.len();
                self.events.push(ev);
            }
            VoiceEvent::OutputTranscript(text) => {
                let deadline = *self
                    .deadline
                    .get_or_insert_with(|| now + PRE_PLAY_HOLD_MAX_WAIT);
                if now >= deadline {
                    let mut out = std::mem::take(&mut self.events);
                    out.push(ev);
                    return Err(out);
                }
                self.transcript_chars += text.chars().count();
                self.events.push(ev);
            }
            VoiceEvent::ToolSpeechBlocked => {
                self.events.push(ev);
            }
            _ => {
                let mut out = std::mem::take(&mut self.events);
                out.push(ev);
                return Err(out);
            }
        }
        Ok(())
    }
}

fn continue_frame() -> Value {
    json!({ "type": "response.create" })
}

/// One reply with its own instructions. The session's return with the next one.
fn say_frame(phrase: &str) -> Value {
    json!({"type": "response.create", "response": {
        "modalities": ["audio", "text"],
        "instructions": crate::voice::say_exactly(phrase),
        "tool_choice": "none",
    }})
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BatchContinuation {
    Silent,
    MediaStopOnly,
    SoundLeadIn { text: String },
    Continue,
}

impl From<ToolReplyPlan> for BatchContinuation {
    fn from(plan: ToolReplyPlan) -> Self {
        match plan {
            ToolReplyPlan::Silent => Self::Silent,
            ToolReplyPlan::SoundLeadIn { text } => Self::SoundLeadIn { text },
            ToolReplyPlan::Continue => Self::Continue,
        }
    }
}

impl BatchContinuation {
    fn into_plan(self) -> ToolReplyPlan {
        match self {
            Self::Silent => ToolReplyPlan::Silent,
            Self::MediaStopOnly | Self::Continue => ToolReplyPlan::Continue,
            Self::SoundLeadIn { text } => ToolReplyPlan::SoundLeadIn { text },
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
enum ResponseLifecycle {
    #[default]
    Idle,
    /// Client sent `response.create`; awaiting server `response.created`.
    PendingCreate,
    /// Client interrupted/barged-in while `response.create` was in flight before `response.created`.
    RetiredPendingCreate,
    /// Server `response.created` arrived for a live response.
    Active { id: Option<String> },
    /// Server `response.created` arrived for a retired/interrupted response; drop outputs until done.
    AbortedActive { id: Option<String> },
}

/// Tracks in-flight response ownership and parallel tool calls within one Grok model response so:
/// 1. While a live response is active, `ToolCall` events are buffered and flushed atomically on
///    `response.done`, guaranteeing every sibling ID is already registered before the voice bridge
///    calls `has_pending_batch_siblings(...)` (no solo `conversation_end(not_addressed)` deadlock
///    and no premature `QuackVoicePauseMic`).
/// 2. Continuation (live or silent) waits until BOTH `response.done`
///    has arrived AND every parallel `function_call` in that response is answered or settled.
/// 3. Server barge-in (`input_audio_buffer.speech_started`), local `interrupt()` (including during
///    the `response.create -> response.created` RTT), or aborted `response.done` retires stale
///    responses cleanly without swallowing subsequent legitimate responses.
fn pcm24k_has_nonzero_sample(pcm: &[u8]) -> bool {
    pcm.chunks_exact(2)
        .any(|bytes| i16::from_le_bytes([bytes[0], bytes[1]]) != 0)
}

fn is_conversation_end_tool_name(name: &str) -> bool {
    matches!(name, "conversation_end" | "conversation.end")
}

#[derive(Debug, Default)]
struct GrokToolBatchState {
    lifecycle: ResponseLifecycle,
    interrupt_epoch: u64,
    retired_response_ids: VecDeque<String>,
    pending_retired_anon_dones: u8,
    unanswered_call_ids: Vec<String>,
    buffered_tool_calls: Vec<VoiceEvent>,
    first_buffered_tool_at: Option<Instant>,
    last_tool_buffer_wait_ms: Option<u64>,
    continuation: Option<BatchContinuation>,
    sound: Option<sound::Introduction>,
    last_sound_lang: Option<String>,
    arm_pre_play_hold: bool,
    pre_play_hold: Option<PrePlaySpeechHold>,
    suppress_pre_play_for_response: bool,
    response_emitted_voiced_audio: bool,
    dropped_conv_end_in_response: bool,
    last_sound_intro_reject_reason: Option<&'static str>,
    pre_play_speech_suppressed: bool,
    stale_input_transcript_dropped: u16,
}

impl GrokToolBatchState {
    fn clean_response_id(id: Option<&str>) -> Option<&str> {
        id.filter(|s| s.len() <= MAX_RESPONSE_ID_BYTES)
    }

    fn is_retired_id(&self, id: Option<&str>) -> bool {
        Self::clean_response_id(id)
            .is_some_and(|s| self.retired_response_ids.iter().any(|old| old == s))
    }

    fn remember_retired_id(&mut self, id: Option<&str>) {
        let Some(id) = Self::clean_response_id(id) else {
            return;
        };
        if self.retired_response_ids.iter().any(|old| old == id) {
            return;
        }
        if self.retired_response_ids.len() == MAX_RETIRED_RESPONSE_IDS {
            self.retired_response_ids.pop_front();
        }
        self.retired_response_ids.push_back(id.to_owned());
    }

    fn clear_batch_buffers(&mut self) {
        self.unanswered_call_ids.clear();
        self.buffered_tool_calls.clear();
        self.first_buffered_tool_at = None;
        self.continuation = None;
        self.suppress_pre_play_for_response = false;
        self.response_emitted_voiced_audio = false;
        self.dropped_conv_end_in_response = false;
    }

    fn live_response_in_progress(&self) -> bool {
        matches!(self.lifecycle, ResponseLifecycle::Active { .. })
    }

    fn has_live_or_pending_response(&self) -> bool {
        matches!(
            self.lifecycle,
            ResponseLifecycle::PendingCreate | ResponseLifecycle::Active { .. }
        )
    }

    fn is_aborted(&self) -> bool {
        matches!(
            self.lifecycle,
            ResponseLifecycle::AbortedActive { .. } | ResponseLifecycle::RetiredPendingCreate
        )
    }

    fn can_commit_create_response(&self) -> bool {
        !matches!(
            self.lifecycle,
            ResponseLifecycle::Active { .. } | ResponseLifecycle::PendingCreate
        )
    }

    fn begin_response_create(
        &mut self,
        expected_epoch: Option<u64>,
    ) -> Option<(ResponseLifecycle, u8)> {
        if expected_epoch.is_some_and(|e| e != self.interrupt_epoch) {
            return None;
        }
        let prev_anon = self.pending_retired_anon_dones;
        let prev = std::mem::replace(&mut self.lifecycle, ResponseLifecycle::PendingCreate);
        if let ResponseLifecycle::AbortedActive { ref id } = prev {
            if id.is_none() {
                self.pending_retired_anon_dones =
                    self.pending_retired_anon_dones.saturating_add(1);
            } else {
                self.remember_retired_id(id.as_deref());
            }
        }
        Some((prev, prev_anon))
    }

    fn rollback_response_create(&mut self, prev: ResponseLifecycle, prev_anon: u8) {
        if matches!(self.lifecycle, ResponseLifecycle::PendingCreate) {
            self.sound = None;
            self.pre_play_hold = None;
            self.suppress_pre_play_for_response = false;
            self.lifecycle = prev;
            self.pending_retired_anon_dones = prev_anon;
        }
    }

    /// Record `response.created`; returns `true` for a live response, or `false` when it matches
    /// a locally retired `response.create` (transitioning to `AbortedActive` so its deltas and
    /// `response.done` are dropped cleanly).
    fn on_response_created(&mut self, id: Option<&str>) -> bool {
        let clean_id = Self::clean_response_id(id);
        if self.is_retired_id(clean_id) {
            if self.sound.is_some() {
                return false; // A delayed duplicate cannot claim the live introduction.
            }
            self.lifecycle = ResponseLifecycle::AbortedActive {
                id: clean_id.map(str::to_owned),
            };
            self.clear_batch_buffers();
            return false;
        }
        match std::mem::take(&mut self.lifecycle) {
            ResponseLifecycle::RetiredPendingCreate => {
                self.remember_retired_id(clean_id);
                self.lifecycle = ResponseLifecycle::AbortedActive {
                    id: clean_id.map(str::to_owned),
                };
                self.clear_batch_buffers();
                false
            }
            ResponseLifecycle::AbortedActive { id: old_id } => {
                if old_id.is_none() {
                    self.pending_retired_anon_dones =
                        self.pending_retired_anon_dones.saturating_add(1);
                } else {
                    self.remember_retired_id(old_id.as_deref());
                }
                self.lifecycle = ResponseLifecycle::Active {
                    id: clean_id.map(str::to_owned),
                };
                self.clear_batch_buffers();
                true
            }
            ResponseLifecycle::Idle
            | ResponseLifecycle::PendingCreate
            | ResponseLifecycle::Active { .. } => {
                self.lifecycle = ResponseLifecycle::Active {
                    id: clean_id.map(str::to_owned),
                };
                self.clear_batch_buffers();
                true
            }
        }
    }

    /// A fresh accepted turn boundary (`speech_stopped`, `committed`, or fresh ASR) proves any
    /// unacknowledged prior `response.create` was never materialized by the server; clear
    /// `RetiredPendingCreate` so the new turn's legitimate `response.created` is never swallowed.
    fn on_new_turn_boundary(&mut self) {
        if matches!(self.lifecycle, ResponseLifecycle::RetiredPendingCreate) {
            self.lifecycle = ResponseLifecycle::Idle;
        }
    }

    /// Invoked on server barge-in (`input_audio_buffer.speech_started`) and local `interrupt()`.
    /// Drops any buffered/pending tool calls immediately and retires either an active response
    /// (`AbortedActive`) or an unacknowledged `response.create` (`RetiredPendingCreate`) so
    /// late frames from the cancelled response cannot leak out.
    fn on_barge_in(&mut self) {
        self.interrupt_epoch = self.interrupt_epoch.wrapping_add(1);
        self.sound = None;
        self.arm_pre_play_hold = false;
        self.pre_play_hold = None;
        self.suppress_pre_play_for_response = false;
        self.clear_batch_buffers();
        self.lifecycle = match std::mem::take(&mut self.lifecycle) {
            ResponseLifecycle::Idle => ResponseLifecycle::Idle,
            ResponseLifecycle::PendingCreate | ResponseLifecycle::RetiredPendingCreate => {
                ResponseLifecycle::RetiredPendingCreate
            }
            ResponseLifecycle::Active { id } | ResponseLifecycle::AbortedActive { id } => {
                self.remember_retired_id(id.as_deref());
                ResponseLifecycle::AbortedActive { id }
            }
        };
    }

    fn should_drop_response_event(&self, response_id: Option<&str>) -> bool {
        let clean_id = Self::clean_response_id(response_id);
        if self.is_retired_id(clean_id) {
            return true;
        }
        match &self.lifecycle {
            ResponseLifecycle::AbortedActive { .. } | ResponseLifecycle::RetiredPendingCreate => {
                true
            }
            ResponseLifecycle::Active {
                id: Some(active_id),
            } => clean_id.is_some_and(|rid| rid != active_id),
            ResponseLifecycle::Idle
            | ResponseLifecycle::PendingCreate
            | ResponseLifecycle::Active { id: None } => false,
        }
    }

    /// If `response.done` belongs to a locally retired, aborted, or foreign response, consume it
    /// and return `true` so callers skip parsing and leave any live replacement response intact.
    fn consume_retired_response_done(
        &mut self,
        status: Option<&str>,
        response_id: Option<&str>,
    ) -> bool {
        let clean_id = Self::clean_response_id(response_id);
        if self.is_retired_id(clean_id) {
            if matches!(
                &self.lifecycle,
                ResponseLifecycle::AbortedActive { id: Some(cur) }
                    if Some(cur.as_str()) == clean_id
            ) {
                self.lifecycle = ResponseLifecycle::Idle;
                self.clear_batch_buffers();
            }
            return true;
        }
        match &self.lifecycle {
            ResponseLifecycle::AbortedActive { .. } | ResponseLifecycle::RetiredPendingCreate => {
                self.remember_retired_id(clean_id);
                self.lifecycle = ResponseLifecycle::Idle;
                self.clear_batch_buffers();
                true
            }
            ResponseLifecycle::Active {
                id: Some(active_id),
            } if clean_id.is_some_and(|rid| rid != active_id) => true,
            ResponseLifecycle::Active { .. }
            | ResponseLifecycle::PendingCreate
            | ResponseLifecycle::Idle
                if clean_id.is_none()
                    && status == Some("cancelled")
                    && self.pending_retired_anon_dones > 0 =>
            {
                self.pending_retired_anon_dones -= 1;
                true
            }
            _ => false,
        }
    }

    /// Register one incoming `VoiceEvent::ToolCall`. Drops calls belonging to a barged-in/aborted
    /// response; while a live response is active, buffers the event until `response.done` so
    /// parallel batches are delivered with complete sibling sets.
    fn record_or_buffer_tool_call(
        &mut self,
        ev: VoiceEvent,
        response_id: Option<&str>,
    ) -> Option<VoiceEvent> {
        if matches!(
            ev,
            VoiceEvent::AudioPcm24k(_)
                | VoiceEvent::OutputTranscript(_)
                | VoiceEvent::ToolSpeechBlocked
                | VoiceEvent::ToolCall { .. }
        ) && self.should_drop_response_event(response_id)
        {
            return None;
        }
        if let VoiceEvent::ToolCall { ref call_id, .. } = ev {
            if !self.unanswered_call_ids.iter().any(|id| id == call_id) {
                self.unanswered_call_ids.push(call_id.clone());
            }
            if self.live_response_in_progress() {
                self.first_buffered_tool_at.get_or_insert_with(Instant::now);
                self.buffered_tool_calls.push(ev);
                return None;
            }
        }
        Some(ev)
    }

    /// Fold sibling results in order. A substantive question always needs
    /// the provider. A silent acknowledgement or succeeded media-stop companion
    /// never displaces a playing sound introduction.
    #[cfg(test)]
    fn record_responses(
        &mut self,
        call_ids: &[String],
        plan: ToolReplyPlan,
    ) -> Option<(ToolReplyPlan, u64)> {
        self.record_continuation(call_ids, BatchContinuation::from(plan))
    }

    fn record_continuation(
        &mut self,
        call_ids: &[String],
        next: BatchContinuation,
    ) -> Option<(ToolReplyPlan, u64)> {
        if !self
            .unanswered_call_ids
            .iter()
            .any(|id| call_ids.contains(id))
        {
            return None; // Interrupted, already settled, or superseded while sending.
        }
        self.continuation = Some(match (self.continuation.take(), next) {
            (Some(BatchContinuation::Continue), _) | (_, BatchContinuation::Continue) => {
                BatchContinuation::Continue
            }
            (Some(BatchContinuation::SoundLeadIn { text }), BatchContinuation::Silent | BatchContinuation::MediaStopOnly) => {
                BatchContinuation::SoundLeadIn { text }
            }
            (Some(BatchContinuation::Silent | BatchContinuation::MediaStopOnly) | None, BatchContinuation::SoundLeadIn { text }) => {
                BatchContinuation::SoundLeadIn { text }
            }
            (Some(BatchContinuation::SoundLeadIn { .. }), BatchContinuation::SoundLeadIn { text }) => {
                BatchContinuation::SoundLeadIn { text }
            }
            (Some(BatchContinuation::MediaStopOnly), BatchContinuation::Silent)
            | (Some(BatchContinuation::Silent) | None, BatchContinuation::MediaStopOnly) => {
                BatchContinuation::MediaStopOnly
            }
            (Some(BatchContinuation::MediaStopOnly), BatchContinuation::MediaStopOnly) => {
                BatchContinuation::MediaStopOnly
            }
            (Some(BatchContinuation::Silent) | None, BatchContinuation::Silent) => {
                BatchContinuation::Silent
            }
        });
        self.settle_cancelled(call_ids)
    }

    fn settle_cancelled(&mut self, call_ids: &[String]) -> Option<(ToolReplyPlan, u64)> {
        self.unanswered_call_ids
            .retain(|id| !call_ids.contains(id));
        self.take_ready_continuation()
    }

    /// Mark live `response.done` received; returns `(flushed_tool_calls, ready_continuation, was_aborted)`.
    /// On an aborted (`cancelled` / `failed` / `incomplete` or barged-in) response, drops all
    /// buffered calls and resets the batch so no stale tool call, `TurnComplete`, or `response.create` fires.
    fn on_response_done(
        &mut self,
        aborted: bool,
    ) -> (Vec<VoiceEvent>, Option<(ToolReplyPlan, u64)>, bool) {
        if aborted || self.is_aborted() {
            self.lifecycle = ResponseLifecycle::Idle;
            self.clear_batch_buffers();
            return (Vec::new(), None, true);
        }
        self.lifecycle = ResponseLifecycle::Idle;
        self.pending_retired_anon_dones = 0;
        self.suppress_pre_play_for_response = false;
        self.response_emitted_voiced_audio = false;
        self.dropped_conv_end_in_response = false;
        let flushed = std::mem::take(&mut self.buffered_tool_calls);
        if let Some(first_at) = self.first_buffered_tool_at.take()
            && !flushed.is_empty()
        {
            let wait_ms = first_at.elapsed().as_millis() as u64;
            self.last_tool_buffer_wait_ms = Some(
                self.last_tool_buffer_wait_ms
                    .map_or(wait_ms, |prev| prev.max(wait_ms)),
            );
        }
        let ready = self.take_ready_continuation();
        (flushed, ready, false)
    }

    fn take_ready_continuation(&mut self) -> Option<(ToolReplyPlan, u64)> {
        if self.live_response_in_progress()
            || self.is_aborted()
            || !self.unanswered_call_ids.is_empty()
        {
            return None;
        }
        self.continuation
            .take()
            .map(|c| (c.into_plan(), self.interrupt_epoch))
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

fn normalize_item_id<'a>(parsed: &'a Value, field: &str) -> Option<&'a str> {
    parsed
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn extract_input_item_id(parsed: &Value) -> Option<&str> {
    normalize_item_id(parsed, "item_id").or_else(|| {
        parsed
            .get("item")
            .and_then(|item| normalize_item_id(item, "id"))
    })
}

fn extract_response_id(parsed: &Value) -> Option<&str> {
    normalize_item_id(parsed, "response_id").or_else(|| {
        parsed
            .get("response")
            .and_then(|resp| normalize_item_id(resp, "id"))
    })
}

fn sanitize_turn_detection_summary(td: &Value) -> Option<String> {
    if let Some(td_obj) = td.as_object() {
        let td_type = match td_obj.get("type").and_then(Value::as_str) {
            Some("server_vad") => "server_vad",
            Some("semantic_vad") => "semantic_vad",
            Some("none") => "none",
            _ => "other",
        };
        let sil = td_obj.get("silence_duration_ms").and_then(Value::as_u64);
        let thr = td_obj.get("threshold").and_then(Value::as_f64);
        let cr = td_obj.get("create_response").and_then(Value::as_bool);
        Some(format!(
            "type={td_type},silence_ms={sil:?},threshold={thr:?},create_response={cr:?}"
        ))
    } else if td.is_null() {
        Some("null".to_string())
    } else {
        None
    }
}

struct GrokWsConnectTiming {
    ws_connect_ms: u64,
    session_update_ms: u64,
    echoed_turn_detection: Option<String>,
}

fn log_grok_connect(
    timing: &GrokWsConnectTiming,
    token_ms: u64,
    mint_ms: u64,
    mint_cache_hit: bool,
    standby: bool,
) {
    let td_summary = timing.echoed_turn_detection.as_deref().unwrap_or("none");
    log::info!(
        event = "xai_grok_connect_timing",
        standby = standby,
        token_ms = token_ms,
        mint_ms = mint_ms,
        mint_cache_hit = mint_cache_hit,
        ws_connect_ms = timing.ws_connect_ms,
        session_update_ms = timing.session_update_ms,
        echoed_turn_detection = td_summary;
        "Grok Voice Realtime session connected (turn_detection={td_summary})"
    );
}

async fn connect_grok_websocket(
    req: tokio_tungstenite::tungstenite::handshake::client::Request,
    timeout: Duration,
) -> Result<WsStream, XaiLiveError> {
    let uri = req.uri();
    let host = uri
        .host()
        .ok_or_else(|| XaiLiveError::Transport("Grok WebSocket URL has no host".into()))?;
    let clean_host = host.trim_start_matches('[').trim_end_matches(']').to_owned();
    let tls = match uri.scheme_str() {
        Some("ws") => false,
        Some("wss") => true,
        _ => {
            return Err(XaiLiveError::Transport(
                "unsupported Grok WebSocket URL scheme".into(),
            ));
        }
    };
    let port = uri.port_u16().unwrap_or(if tls { 443 } else { 80 });

    let connect_fut = async move {
        let tcp = crate::voice::connect_tcp_happy_eyeballs(&clean_host, port, timeout)
            .await
            .map_err(XaiLiveError::Transport)?;
        let stream = if tls {
            let server_name = rustls::pki_types::ServerName::try_from(clean_host)
                .map_err(|e| XaiLiveError::Transport(format!("invalid TLS server name: {e}")))?;
            let connector = tokio_rustls::TlsConnector::from(crate::voice::shared_tls_config());
            let tls_stream = connector
                .connect(server_name, tcp)
                .await
                .map_err(|e| XaiLiveError::Transport(format!("Grok TLS handshake failed: {e}")))?;
            MaybeTlsStream::Rustls(tls_stream)
        } else {
            MaybeTlsStream::Plain(tcp)
        };
        let (ws_stream, _) = tokio_tungstenite::client_async(req, stream)
            .await
            .map_err(|err| match err {
                tokio_tungstenite::tungstenite::Error::Http(resp) => {
                    let status = resp.status().as_u16();
                    let detail = resp
                        .body()
                        .as_deref()
                        .map(|b| {
                            String::from_utf8_lossy(b)
                                .trim()
                                .chars()
                                .take(240)
                                .collect::<String>()
                        })
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| format!("HTTP {status}"));
                    if status == 429 {
                        XaiLiveError::QuotaExhausted { status, detail }
                    } else if matches!(status, 400 | 401 | 403) {
                        XaiLiveError::AuthRefused { status, detail }
                    } else {
                        XaiLiveError::Transport(format!(
                            "Grok WebSocket connect failed (HTTP {status}): {detail}"
                        ))
                    }
                }
                other => XaiLiveError::Transport(format!("Grok WebSocket connect failed: {other}")),
            })?;
        Ok(ws_stream)
    };

    tokio::time::timeout(timeout, connect_fut)
        .await
        .map_err(|_| {
            XaiLiveError::Transport(format!(
                "timed out after {}s connecting to Grok Voice WS",
                timeout.as_secs()
            ))
        })?
}

async fn open_grok_websocket(
    ws_url: &str,
    client_secret: &str,
    timeout: Duration,
) -> Result<WsStream, XaiLiveError> {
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
    connect_grok_websocket(req, timeout).await
}

#[derive(Default)]
struct GrokSessionSetup {
    queued: VecDeque<VoiceEvent>,
    seen_tools: HashSet<String>,
    echoed_turn_detection: Option<String>,
}

/// Send `session.update` and wait for `session.updated` (mirrors Gemini Live `setupComplete`).
async fn configure_grok_session(
    ws: &mut WsStream,
    session_update: String,
    timeout: Duration,
) -> Result<GrokSessionSetup, XaiLiveError> {
    let mut setup = GrokSessionSetup::default();
    let acknowledged = tokio::time::timeout(timeout, async {
        ws.send(Message::Text(session_update.into()))
            .await
            .map_err(|e| XaiLiveError::Transport(format!("send session.update: {e}")))?;
        let setup_tool_in_resp = AtomicBool::new(false);
        while let Some(frame) = ws.next().await {
            match frame {
                Ok(Message::Text(text)) => {
                    if let Ok(parsed) = serde_json::from_str::<Value>(&text)
                        && parsed.get("type").and_then(Value::as_str) == Some("session.updated")
                        && let Some(td) = parsed
                            .pointer("/session/turn_detection")
                            .or_else(|| parsed.pointer("/session/audio/input/turn_detection"))
                    {
                        setup.echoed_turn_detection = sanitize_turn_detection_summary(td);
                    }
                    let parsed_events = parse_grok_frame_with_state(
                        &text,
                        &mut setup.seen_tools,
                        None,
                        Some(&setup_tool_in_resp),
                    );
                    let mut ready = false;
                    for ev in parsed_events {
                        match ev {
                            VoiceEvent::SessionReady => ready = true,
                            VoiceEvent::Error(msg) => return Err(XaiLiveError::Protocol(msg)),
                            other => setup.queued.push_back(other),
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
    match acknowledged {
        Ok(result) => result.map(|()| setup),
        Err(_) => Err(XaiLiveError::Transport(format!(
            "timed out after {}ms waiting for Grok Voice session.updated",
            timeout.as_millis()
        ))),
    }
}

async fn mint_xai_client_secret_with_refresh(
    state_dir: &Path,
    opts: &XaiVoiceConnectOptions,
    active_token: &mut crate::xai_auth::XaiOAuthTokens,
    token_ms: &mut u64,
) -> Result<(String, u64), XaiLiveError> {
    let mint_started = Instant::now();
    match mint_xai_client_secret(&opts.api_base_url, &active_token.access_token).await {
        Ok(tok) => Ok((tok, mint_started.elapsed().as_millis() as u64)),
        Err(XaiLiveError::AuthRefused {
            status: 401 | 403, ..
        }) => {
            // Force one coalesced token refresh and retry minting (handles early server-side revocation).
            let refresh_started = Instant::now();
            let refreshed = resolve_xai_access_token_after_unauthorized(
                state_dir,
                opts.issuer_override.as_deref(),
                &active_token.access_token,
                opts.broker_from_owner.clone(),
                opts.on_rotated_broadcast.clone(),
            )
            .await?;
            *token_ms = token_ms.saturating_add(refresh_started.elapsed().as_millis() as u64);
            if refreshed.access_token == active_token.access_token {
                return Err(XaiLiveError::AuthRefused {
                    status: 401,
                    detail: "xAI OAuth token refused even after refresh".into(),
                });
            }
            *active_token = refreshed;
            let retry_mint_started = Instant::now();
            let tok = mint_xai_client_secret(&opts.api_base_url, &active_token.access_token).await?;
            Ok((tok, retry_mint_started.elapsed().as_millis() as u64))
        }
        Err(err) => Err(err),
    }
}

/// Pure-Rust `tokio-tungstenite` Grok Voice Realtime session implementing [`VoiceSession`].
pub struct GrokRealtimeVoiceSession {
    sink: Mutex<WsSink>,
    source: Mutex<WsSource>,
    batcher: Mutex<PcmUplinkBatcher>,
    max_append_bytes: usize,
    pending_events: Mutex<VecDeque<VoiceEvent>>,
    pending_notify: Notify,
    seen_tool_calls: Mutex<HashSet<String>>,
    tool_batch: std::sync::Mutex<GrokToolBatchState>,
    input_asr: std::sync::Mutex<GrokInputAsrState>,
    assistant_speaking: AtomicBool,
    tool_call_in_response: AtomicBool,
    manual_vad: bool,
    audio_bytes_since_commit: AtomicUsize,
    closed: AtomicBool,
    standby: Option<StandbyPlan>,
}

impl GrokRealtimeVoiceSession {
    /// Connect using stored Sign in with xAI credentials from `<state_dir>/ai-auth.json`,
    /// proactively refreshing (and retrying once on 401/403 with forced refresh).
    pub async fn connect_from_state_dir(
        state_dir: &Path,
        cfg: VoiceSessionConfig,
        opts: XaiVoiceConnectOptions,
    ) -> Result<Self, XaiLiveError> {
        // One-time best-effort cleanup of the retired `grok-sound-intros` on-disk PCM cache so
        // upgraded units do not keep stale cached intro files on eMMC.
        let legacy_intro_cache = state_dir.join("grok-sound-intros");
        if legacy_intro_cache.is_dir() {
            let _ = std::fs::remove_dir_all(&legacy_intro_cache);
        }
        let auth_epoch = current_xai_auth_epoch();
        let token_started = Instant::now();
        let mut active_token = resolve_xai_access_token_with_flock(
            state_dir,
            opts.issuer_override.as_deref(),
            false,
            opts.broker_from_owner.clone(),
            opts.on_rotated_broadcast.clone(),
        )
        .await?;
        let mut token_ms = token_started.elapsed().as_millis() as u64;

        let norm_base = normalized_api_base(&opts.api_base_url);
        let token_hash = token_sha256(&active_token.access_token);
        let ws_url = realtime_ws_url(&opts.api_base_url, &cfg.model);
        let plan = |access_token: &str| {
            opts.standby.clone().map(|slot| StandbyPlan {
                slot,
                api_base: norm_base.clone(),
                ws_url: ws_url.clone(),
                access_token: access_token.to_owned(),
                token_hash: token_sha256(access_token),
                auth_epoch,
                session_update: build_grok_session_update(&cfg, opts.silence_duration_ms)
                    .to_string(),
                setup_timeout: opts.setup_timeout,
            })
        };
        if let Some(slot) = &opts.standby
            && let Some(ws) = slot.take(&ws_url, token_hash, auth_epoch).await
        {
            match Self::start_on(ws, &cfg, &opts, 0, STANDBY_ACK_TIMEOUT).await {
                Ok((mut session, timing)) => {
                    session.standby = plan(&active_token.access_token);
                    log_grok_connect(&timing, token_ms, 0, false, true);
                    return Ok(session);
                }
                Err(err) => log::info!(event = "xai_grok_standby_rejected", kind = err.kind_tag();
                    "Standby Grok connection failed; opening a new one"),
            }
        }
        let (secret, mut mint_cache_hit, mut mint_ms) =
            if let Some(cached) = take_cached_xai_client_secret(&norm_base, token_hash) {
                (cached, true, 0u64)
            } else {
                let (minted, ms) = mint_xai_client_secret_with_refresh(
                    state_dir,
                    &opts,
                    &mut active_token,
                    &mut token_ms,
                )
                .await?;
                (minted, false, ms)
            };

        let (mut session, timing) = match Self::connect_with_client_secret_inner(
            &ws_url,
            &secret,
            &cfg,
            &opts,
        )
        .await
        {
            Ok(connected) => connected,
            Err(XaiLiveError::AuthRefused {
                status: 401 | 403, ..
            }) if mint_cache_hit => {
                // Cached secret was rejected during WS handshake: invalidate and retry once.
                clear_cached_xai_client_secret_cache_only();
                mint_cache_hit = false;
                let (fresh_secret, ms) = mint_xai_client_secret_with_refresh(
                    state_dir,
                    &opts,
                    &mut active_token,
                    &mut token_ms,
                )
                .await?;
                mint_ms = ms;
                Self::connect_with_client_secret_inner(
                    &ws_url,
                    &fresh_secret,
                    &cfg,
                    &opts,
                )
                .await?
            }
            Err(err) => return Err(err),
        };

        session.standby = plan(&active_token.access_token);
        // Refill the 1-slot ephemeral token cache in the background for a wake with no standby.
        spawn_xai_client_secret_refill(
            norm_base.clone(),
            active_token.access_token,
            auth_epoch,
        );
        log_grok_connect(&timing, token_ms, mint_ms, mint_cache_hit, false);
        Ok(session)
    }

    /// Connect directly to a Grok Voice Realtime WebSocket using an already-minted client secret
    /// (used both in production after minting and in deterministic offline loopback tests).
    pub async fn connect_with_client_secret(
        ws_url: &str,
        client_secret: &str,
        cfg: VoiceSessionConfig,
        opts: XaiVoiceConnectOptions,
    ) -> Result<Self, XaiLiveError> {
        let (session, _) =
            Self::connect_with_client_secret_inner(ws_url, client_secret, &cfg, &opts).await?;
        Ok(session)
    }

    async fn connect_with_client_secret_inner(
        ws_url: &str,
        client_secret: &str,
        cfg: &VoiceSessionConfig,
        opts: &XaiVoiceConnectOptions,
    ) -> Result<(Self, GrokWsConnectTiming), XaiLiveError> {
        let ws_started = Instant::now();
        let ws = open_grok_websocket(ws_url, client_secret, opts.setup_timeout).await?;
        let ws_connect_ms = ws_started.elapsed().as_millis() as u64;
        Self::start_on(ws, cfg, opts, ws_connect_ms, opts.setup_timeout).await
    }

    /// Configure an open socket for this conversation and take it over.
    async fn start_on(
        mut ws: WsStream,
        cfg: &VoiceSessionConfig,
        opts: &XaiVoiceConnectOptions,
        ws_connect_ms: u64,
        ack_timeout: Duration,
    ) -> Result<(Self, GrokWsConnectTiming), XaiLiveError> {
        let update_started = Instant::now();
        let update = build_grok_session_update(cfg, opts.silence_duration_ms).to_string();
        let GrokSessionSetup {
            mut queued,
            seen_tools,
            echoed_turn_detection,
        } = configure_grok_session(&mut ws, update, ack_timeout).await?;
        let session_update_ms = update_started.elapsed().as_millis() as u64;
        let (sink, source) = ws.split();
        // INVARIANT: Every `VoiceSession` MUST yield `VoiceEvent::SessionReady` on its
        // first `next_event()` call after `connect()` returns so the voice bridge opens
        // microphone PCM uplink immediately (otherwise all mic frames drop on full channel).
        queued.push_front(VoiceEvent::SessionReady);
        let batcher = PcmUplinkBatcher::new(opts.uplink_batch_ms);
        let max_append_bytes = MAX_GROK_APPEND_PCM_BYTES.max(batcher.target_bytes());
        Ok((
            Self {
                sink: Mutex::new(sink),
                source: Mutex::new(source),
                batcher: Mutex::new(batcher),
                max_append_bytes,
                pending_events: Mutex::new(queued),
                pending_notify: Notify::new(),
                seen_tool_calls: Mutex::new(seen_tools),
                tool_batch: std::sync::Mutex::new(GrokToolBatchState::default()),
                input_asr: std::sync::Mutex::new(GrokInputAsrState::default()),
                assistant_speaking: AtomicBool::new(false),
                tool_call_in_response: AtomicBool::new(false),
                manual_vad: cfg.manual_vad,
                audio_bytes_since_commit: AtomicUsize::new(0),
                closed: AtomicBool::new(false),
                standby: None,
            },
            GrokWsConnectTiming {
                ws_connect_ms,
                session_update_ms,
                echoed_turn_detection,
            },
        ))
    }

    fn can_commit_audio(&self, extra_buffered_bytes: usize) -> bool {
        let total = self
            .audio_bytes_since_commit
            .load(Ordering::Acquire)
            .saturating_add(extra_buffered_bytes);
        if total < MIN_COMMIT_PCM16_BYTES {
            return false;
        }
        if self.assistant_speaking.load(Ordering::Acquire)
            || self.tool_call_in_response.load(Ordering::Acquire)
        {
            return false;
        }
        let batch_idle = {
            let batch = self.tool_batch.lock().unwrap();
            !batch.has_live_or_pending_response() && batch.unanswered_call_ids.is_empty()
        };
        if !batch_idle {
            return false;
        }
        // In server-VAD mode, only rescue a segment the server actually opened with
        // `speech_started` (never synthesize a commit from unconfirmed room noise).
        self.manual_vad || self.input_asr.lock().unwrap().has_open_speech()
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

    async fn continue_reply(&self, ready: Option<(ToolReplyPlan, u64)>) -> Result<(), String> {
        let Some((plan, epoch)) = ready else {
            return Ok(());
        };
        match plan {
            ToolReplyPlan::Continue => {
                return self.send_response_create(continue_frame(), Some(epoch), None).await;
            }
            ToolReplyPlan::Silent => {}
            ToolReplyPlan::SoundLeadIn { text } => {
                let fallback_lang = self.tool_batch.lock().unwrap().last_sound_lang.take();
                let (frame, intro) = match sound::Introduction::scripted(&text) {
                    Some(intro) => (say_frame(&text), intro),
                    None => (continue_frame(), sound::Introduction::new(fallback_lang)),
                };
                return self.send_response_create(frame, Some(epoch), Some(intro)).await;
            }
        }
        let mut queue = self.pending_events.lock().await;
        let batch = self.tool_batch.lock().unwrap();
        if self.closed.load(Ordering::Acquire) || epoch != batch.interrupt_epoch {
            return Ok(());
        }
        queue.push_back(VoiceEvent::TurnComplete);
        self.pending_notify.notify_one();
        Ok(())
    }

    async fn send_response_create(
        &self,
        frame: Value,
        expected_epoch: Option<u64>,
        sound_intro: Option<sound::Introduction>,
    ) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Err("Grok Voice session is closed".into());
        }
        let mut sink = self.sink.lock().await;
        self.send_response_create_locked(&mut sink, frame, expected_epoch, sound_intro)
            .await
    }

    async fn send_response_create_locked(
        &self,
        sink: &mut WsSink,
        frame: Value,
        expected_epoch: Option<u64>,
        sound_intro: Option<sound::Introduction>,
    ) -> Result<(), String> {
        let (prev_lifecycle, prev_anon) = {
            let mut batch = self.tool_batch.lock().unwrap();
            let Some(previous) = batch.begin_response_create(expected_epoch) else {
                log::debug!(
                    event = "xai_grok_stale_response_create_skipped";
                    "skipped stale Grok response.create after interrupt"
                );
                return Ok(());
            };
            batch.sound = sound_intro;
            let arm_hold = std::mem::take(&mut batch.arm_pre_play_hold);
            batch.pre_play_hold = (batch.sound.is_none() && arm_hold).then(PrePlaySpeechHold::new);
            if batch.sound.is_some() || batch.pre_play_hold.is_some() {
                self.pending_notify.notify_one();
            }
            previous
        };
        let res = sink
            .send(Message::Text(frame.to_string().into()))
            .await
            .map_err(|e| format!("Grok WebSocket response.create error: {e}"));
        if res.is_err() {
            self.tool_batch
                .lock()
                .unwrap()
                .rollback_response_create(prev_lifecycle, prev_anon);
        }
        res
    }

    async fn send_pcm_chunk(&self, pcm_bytes: &[u8]) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Err("Grok Voice session is closed".into());
        }
        if pcm_bytes.is_empty() {
            return Ok(());
        }
        let chunk_limit = self.max_append_bytes;
        let mut sink = self.sink.lock().await;
        if self.closed.load(Ordering::Acquire) {
            return Err("Grok Voice session is closed".into());
        }
        for slice in pcm_bytes.chunks(chunk_limit) {
            let b64 = BASE64_STANDARD.encode(slice);
            let frame = json!({
                "type": "input_audio_buffer.append",
                "audio": b64,
            })
            .to_string();
            sink.feed(Message::Text(frame.into()))
                .await
                .map_err(|e| format!("Grok WebSocket send error: {e}"))?;
        }
        sink.flush()
            .await
            .map_err(|e| format!("Grok WebSocket flush error: {e}"))?;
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
        "response.audio_transcript.done" | "response.output_audio_transcript.done" => {
            // A final may reveal syntax missing from the streaming fragments.
            // Never repeat a cumulative caption or parse it as a real action.
            if parsed["transcript"]
                .as_str()
                .is_some_and(crate::voice::tool_speech::ToolSpeech::rejects_complete)
            {
                out.push(VoiceEvent::ToolSpeechBlocked);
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
            if let Some(usage) = parsed
                .get("response")
                .and_then(|r| r.get("usage"))
                .and_then(crate::api_usage::TurnTokenUsage::from_openai_usage)
                && !usage.is_empty()
            {
                out.push(VoiceEvent::UsageMetadata(usage));
            }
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
    fn take_tool_buffer_wait_ms(&self) -> Option<u64> {
        self.tool_batch
            .lock()
            .unwrap()
            .last_tool_buffer_wait_ms
            .take()
    }

    fn take_sound_intro_rejection(&self) -> Option<&'static str> {
        self.tool_batch
            .lock()
            .unwrap()
            .last_sound_intro_reject_reason
            .take()
    }

    fn take_pre_play_speech_suppressed(&self) -> bool {
        std::mem::take(&mut self.tool_batch.lock().unwrap().pre_play_speech_suppressed)
    }

    fn take_stale_input_transcript_dropped(&self) -> u16 {
        std::mem::take(&mut self.tool_batch.lock().unwrap().stale_input_transcript_dropped)
    }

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
        let should_create_response = self
            .tool_batch
            .lock()
            .unwrap()
            .can_commit_create_response();
        if should_create_response {
            self.send_response_create(continue_frame(), None, None).await?;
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
        if self.closed.load(Ordering::Acquire) {
            return Err("Grok Voice session is closed".into());
        }
        let mut batcher = self.batcher.lock().await;
        let buffered_len = batcher.buffered_len();
        let already_sent = self.audio_bytes_since_commit.load(Ordering::Acquire);
        let total_buffered = already_sent.saturating_add(buffered_len);
        let server_vad_rescue = !self.manual_vad && self.can_commit_audio(buffered_len);
        if (self.manual_vad && total_buffered < MIN_COMMIT_PCM16_BYTES)
            || (!self.manual_vad && buffered_len == 0 && !server_vad_rescue)
        {
            return Ok(false);
        }
        if buffered_len > 0 {
            std::future::poll_fn(|cx| std::pin::Pin::new(&mut *sink).poll_ready(cx))
                .await
                .map_err(|e| format!("Grok WebSocket ready error: {e}"))?;
            let mut flushed_len = 0usize;
            let enqueued = {
                let sink_ref = &mut *sink;
                let batcher_ref = &mut *batcher;
                let mut enqueue = || {
                    if let Some(chunk) = batcher_ref.flush() {
                        let len = chunk.len();
                        let b64 = BASE64_STANDARD.encode(&chunk);
                        let frame = Message::Text(
                            json!({
                                "type": "input_audio_buffer.append",
                                "audio": b64,
                            })
                            .to_string()
                            .into(),
                        );
                        std::pin::Pin::new(&mut *sink_ref)
                            .start_send(frame)
                            .map_err(|e| format!("Grok WebSocket send error: {e}"))?;
                        flushed_len = len;
                    }
                    Ok(())
                };
                authorize_and_enqueue(&mut enqueue)?
            };
            drop(batcher);
            if !enqueued {
                return Ok(false);
            }
            if flushed_len > 0 {
                self.audio_bytes_since_commit
                    .fetch_add(flushed_len, Ordering::AcqRel);
                std::future::poll_fn(|cx| std::pin::Pin::new(&mut *sink).poll_flush(cx))
                    .await
                    .map_err(|e| format!("Grok WebSocket flush error: {e}"))?;
            }
        } else {
            drop(batcher);
        }

        if !self.manual_vad && !self.can_commit_audio(0) {
            return Ok(false);
        }

        std::future::poll_fn(|cx| std::pin::Pin::new(&mut *sink).poll_ready(cx))
            .await
            .map_err(|e| format!("Grok WebSocket ready error: {e}"))?;
        let mut commit_frame = Some(Message::Text(
            json!({ "type": "input_audio_buffer.commit" })
                .to_string()
                .into(),
        ));
        let mut committed_bytes = 0usize;
        let mut skipped_rescue = false;
        let enqueued = {
            let sink_ref = &mut *sink;
            let mut enqueue = || {
                if !self.manual_vad && !self.can_commit_audio(0) {
                    skipped_rescue = true;
                    return Ok(());
                }
                let frame = commit_frame
                    .take()
                    .ok_or_else(|| "guarded Grok commit frame already taken".to_string())?;
                std::pin::Pin::new(&mut *sink_ref)
                    .start_send(frame)
                    .map_err(|e| format!("Grok WebSocket commit error: {e}"))?;
                committed_bytes = self.audio_bytes_since_commit.swap(0, Ordering::AcqRel);
                Ok(())
            };
            authorize_and_enqueue(&mut enqueue)?
        };
        if !enqueued || skipped_rescue {
            return Ok(false);
        }
        std::future::poll_fn(|cx| std::pin::Pin::new(&mut *sink).poll_flush(cx))
            .await
            .map_err(|e| format!("Grok WebSocket commit flush error: {e}"))?;

        if !self.manual_vad {
            log::info!(
                event = "xai_grok_local_eos_commit",
                committed_bytes = committed_bytes;
                "Committed stalled Grok server-VAD buffer after local silence confirmation"
            );
            return Ok(true);
        }
        let should_create_response = self
            .tool_batch
            .lock()
            .unwrap()
            .can_commit_create_response();
        if should_create_response {
            self.send_response_create_locked(&mut sink, continue_frame(), None, None).await?;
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
        self.send_response_create(continue_frame(), None, None).await
    }

    async fn send_silent_context(&self, text: &str) -> Result<(), String> {
        let _ = self
            .send_silent_context_guarded(
                text,
                &|enqueue: &mut (dyn FnMut() -> Result<(), String> + '_)| {
                    enqueue()?;
                    Ok(true)
                },
            )
            .await?;
        Ok(())
    }

    async fn send_silent_context_guarded(
        &self,
        text: &str,
        authorize_and_enqueue: &(dyn for<'a> Fn(
            &'a mut (dyn FnMut() -> Result<(), String> + 'a),
        ) -> Result<bool, String>
              + Send
              + Sync),
    ) -> Result<bool, String> {
        if self.closed.load(Ordering::Acquire) {
            return Err("Grok Voice session is closed".into());
        }
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        let payload = json!({
            "type": "conversation.item.create",
            "item": {
                "type": "message",
                "role": "system",
                "content": [{ "type": "input_text", "text": trimmed }],
            },
        })
        .to_string();
        let mut sink = self.sink.lock().await;
        if self.closed.load(Ordering::Acquire) {
            return Err("Grok Voice session is closed".into());
        }
        std::future::poll_fn(|cx| std::pin::Pin::new(&mut *sink).poll_ready(cx))
            .await
            .map_err(|e| format!("Grok WebSocket ready error: {e}"))?;
        let mut msg = Some(Message::Text(payload.into()));
        let enqueued = {
            let sink_ref = &mut *sink;
            let mut enqueue = || {
                let frame = msg
                    .take()
                    .ok_or_else(|| "guarded Grok payload already taken".to_string())?;
                std::pin::Pin::new(&mut *sink_ref)
                    .start_send(frame)
                    .map_err(|e| format!("Grok WebSocket start_send error: {e}"))
            };
            authorize_and_enqueue(&mut enqueue)?
        };
        if !enqueued {
            return Ok(false);
        }
        std::future::poll_fn(|cx| std::pin::Pin::new(&mut *sink).poll_flush(cx))
            .await
            .map_err(|e| format!("Grok WebSocket flush error: {e}"))?;
        Ok(true)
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
        let mut ready = None;
        let mut saw_sound_search = false;
        for (call_id, name, resp_val) in responses {
            {
                let batch = self.tool_batch.lock().unwrap();
                if !batch.unanswered_call_ids.contains(&call_id) {
                    continue;
                }
            }
            let silent = crate::voice::is_silent_tool_response_payload(&resp_val);
            if !silent && is_sound_search_response(&name, &resp_val) {
                saw_sound_search = true;
            }
            let sound_reply_lang = resp_val
                .get("reply_lang")
                .and_then(Value::as_str)
                .map(crate::state::normalize_lang_tag)
                .filter(|s| !s.is_empty());
            let media_stop_companion =
                !silent && crate::voice::is_media_stop_companion_for_sound(&name, &resp_val);
            let (frame, plan) =
                receipt::function_call_output_frame(&call_id, &name, resp_val, silent);
            self.send_json(&frame).await?;
            let mut batch = self.tool_batch.lock().unwrap();
            if matches!(plan, ToolReplyPlan::SoundLeadIn { .. }) {
                batch.last_sound_lang = sound_reply_lang;
            }
            if saw_sound_search && matches!(plan, ToolReplyPlan::Continue) {
                batch.arm_pre_play_hold = true;
            }
            let next_cont = if media_stop_companion && matches!(plan, ToolReplyPlan::Continue) {
                BatchContinuation::MediaStopOnly
            } else {
                BatchContinuation::from(plan)
            };
            ready = batch.record_continuation(&[call_id], next_cont);
        }
        self.continue_reply(ready).await
    }

    async fn settle_tool_call_batch(&self, call_ids: &[String]) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) || call_ids.is_empty() {
            return Ok(());
        }
        let ready = self.tool_batch.lock().unwrap().settle_cancelled(call_ids);
        self.continue_reply(ready).await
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
        let Some(intro) = sound::Introduction::scripted(phrase) else {
            return Ok(false);
        };
        let Some(prompt) = crate::voice::say_exactly(phrase) else {
            return Ok(false);
        };
        self.send_json(&json!({
            "type": "conversation.item.create",
            "item": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": prompt }],
            },
        }))
        .await?;
        self.send_response_create(say_frame(phrase), None, Some(intro))
            .await?;
        Ok(true)
    }

    async fn interrupt(&self) -> Result<(), String> {
        let was_speaking = self.assistant_speaking.swap(false, Ordering::AcqRel);
        self.tool_call_in_response.store(false, Ordering::Release);
        self.audio_bytes_since_commit.store(0, Ordering::Release);
        if !self.closed.load(Ordering::Acquire) {
            let mut sink = self.sink.lock().await;
            {
                let mut batch = self.tool_batch.lock().unwrap();
                let mut asr = self.input_asr.lock().unwrap();
                let response_active = was_speaking || batch.has_live_or_pending_response();
                batch.on_barge_in();
                asr.on_local_interrupt(response_active);
            }
            let _ = sink
                .send(Message::Text(
                    json!({ "type": "response.cancel" }).to_string().into(),
                ))
                .await;
        } else {
            let mut batch = self.tool_batch.lock().unwrap();
            let mut asr = self.input_asr.lock().unwrap();
            let response_active = was_speaking || batch.has_live_or_pending_response();
            batch.on_barge_in();
            asr.on_local_interrupt(response_active);
        }
        {
            let mut batcher = self.batcher.lock().await;
            batcher.clear();
        }
        {
            let mut q = self.pending_events.lock().await;
            q.clear();
        }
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
            let now = Instant::now();
            let (wait_until, flushed_pre_play, sound_timed_out) = {
                let mut batch = self.tool_batch.lock().unwrap();
                let mut asr = self.input_asr.lock().unwrap();
                if asr.fallback_at().is_some_and(|at| at <= now)
                    && let Some(text) = asr.take_early_final()
                {
                    return Ok(Some(VoiceEvent::InputTranscriptComplete(Some(text))));
                }
                let wait = asr.fallback_at().map_or(deadline, |at| deadline.min(at));
                let intro = batch.sound.as_ref();
                let heard = intro.is_some_and(sound::Introduction::was_heard);
                let mut timed_out = false;
                let wait = if let Some(due) = intro.and_then(sound::Introduction::deadline) {
                    if now >= due {
                        // Retire all late output and cancel on server so follow-up announce() never collides.
                        if !heard {
                            batch.last_sound_intro_reject_reason = Some("deadline_expired");
                        }
                        batch.on_barge_in();
                        asr.on_response_done(false, true);
                        self.assistant_speaking.store(false, Ordering::Release);
                        self.tool_call_in_response.store(false, Ordering::Release);
                        log::info!(event = "xai_grok_sound_timeout"; "Expired live sound introduction");
                        timed_out = true;
                        wait
                    } else {
                        wait.min(due)
                    }
                } else {
                    wait
                };
                if timed_out {
                    (wait, None, true)
                } else if let Some(hold_deadline) = batch.pre_play_hold.as_ref().and_then(|h| h.deadline) {
                    if now >= hold_deadline {
                        let hold = batch.pre_play_hold.take().unwrap();
                        let has_buffered_sound_call = batch.buffered_tool_calls.iter().any(|ev| {
                            matches!(ev, VoiceEvent::ToolCall { name, .. } if is_sound_tool_name(name))
                        });
                        if has_buffered_sound_call {
                            batch.suppress_pre_play_for_response = true;
                            if hold.had_speech() {
                                batch.pre_play_speech_suppressed = true;
                                self.assistant_speaking.store(false, Ordering::Release);
                                log::info!(
                                    event = "xai_grok_pre_play_speech_suppressed",
                                    dropped_pcm_bytes = hold.pcm_bytes as u64,
                                    dropped_transcript_chars = hold.transcript_chars as u64;
                                    "Suppressed pre-play Grok speech emitted before sounds tool call"
                                );
                            }
                            (wait, None, false)
                        } else if !hold.events.is_empty() {
                            (wait, Some(hold.events), false)
                        } else {
                            (wait, None, false)
                        }
                    } else {
                        (wait.min(hold_deadline), None, false)
                    }
                } else {
                    (wait, None, false)
                }
            };
            if sound_timed_out {
                let _ = self.send_json(&json!({ "type": "response.cancel" })).await;
                return Ok(Some(VoiceEvent::TurnComplete));
            }
            if let Some(flushed) = flushed_pre_play {
                let mut iter = flushed.into_iter();
                if let Some(first) = iter.next() {
                    let mut q = self.pending_events.lock().await;
                    for rest in iter {
                        q.push_back(rest);
                    }
                    return Ok(Some(first));
                }
            }
            let rem = wait_until.saturating_duration_since(now);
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
                        Err(_) if wait_until < deadline => continue,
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
                    let item_id = parsed.as_ref().and_then(extract_input_item_id);
                    let previous_item_id = parsed
                        .as_ref()
                        .and_then(|v| normalize_item_id(v, "previous_item_id"));
                    let response_id = parsed.as_ref().and_then(extract_response_id);
                    let mut barge_in_from_thinking_or_tool = false;
                    let mut drop_stale_input_event = false;
                    match parsed_ev_type {
                        Some("input_audio_buffer.speech_started") => {
                            let mut batch = self.tool_batch.lock().unwrap();
                            let mut asr = self.input_asr.lock().unwrap();
                            let was_speaking = self.assistant_speaking.load(Ordering::Acquire);
                            let response_active =
                                was_speaking || batch.has_live_or_pending_response();
                            let barge_in =
                                response_active || !batch.unanswered_call_ids.is_empty();
                            if asr.on_speech_started(item_id, barge_in, response_active) {
                                self.tool_call_in_response.store(false, Ordering::Release);
                                barge_in_from_thinking_or_tool =
                                    batch.has_live_or_pending_response()
                                        || !batch.unanswered_call_ids.is_empty();
                                if barge_in {
                                    batch.on_barge_in();
                                }
                            } else {
                                drop_stale_input_event = true;
                            }
                        }
                        Some("input_audio_buffer.speech_stopped") => {
                            let mut batch = self.tool_batch.lock().unwrap();
                            let mut asr = self.input_asr.lock().unwrap();
                            if asr.on_speech_stopped(item_id) {
                                batch.on_new_turn_boundary();
                                self.audio_bytes_since_commit.store(0, Ordering::Release);
                            } else {
                                drop_stale_input_event = true;
                            }
                        }
                        Some("input_audio_buffer.committed") => {
                            let mut batch = self.tool_batch.lock().unwrap();
                            let mut asr = self.input_asr.lock().unwrap();
                            if asr.on_committed(item_id, previous_item_id) {
                                batch.on_new_turn_boundary();
                                self.audio_bytes_since_commit.store(0, Ordering::Release);
                            }
                        }
                        Some("response.created") => {
                            let mut batch = self.tool_batch.lock().unwrap();
                            let mut asr = self.input_asr.lock().unwrap();
                            if batch.on_response_created(response_id) {
                                asr.on_response_created();
                            } else {
                                self.tool_call_in_response.store(false, Ordering::Release);
                                self.assistant_speaking.store(false, Ordering::Release);
                                log::debug!(
                                    event = "xai_grok_retired_response_dropped",
                                    frame_type = "response.created",
                                    has_response_id = response_id.is_some();
                                    "retired late Grok response.created after interrupt"
                                );
                                continue;
                            }
                        }
                        Some("response.done") => {
                            let status = parsed
                                .as_ref()
                                .and_then(|v| v.get("response"))
                                .and_then(|r| r.get("status"))
                                .and_then(Value::as_str);
                            if self
                                .tool_batch
                                .lock()
                                .unwrap()
                                .consume_retired_response_done(status, response_id)
                            {
                                log::debug!(
                                    event = "xai_grok_retired_response_dropped",
                                    frame_type = "response.done",
                                    has_response_id = response_id.is_some();
                                    "dropped response.done from locally retired Grok response"
                                );
                                continue;
                            }
                        }
                        Some(
                            "response.audio.delta"
                            | "response.output_audio.delta"
                            | "response.audio_transcript.delta"
                            | "response.output_audio_transcript.delta"
                            | "response.audio_transcript.done"
                            | "response.output_audio_transcript.done"
                            | "response.content_part.done"
                            | "response.function_call_arguments.done"
                            | "response.output_item.done",
                        ) if self
                            .tool_batch
                            .lock()
                            .unwrap()
                            .should_drop_response_event(response_id) =>
                        {
                            log::debug!(
                                event = "xai_grok_retired_response_dropped",
                                frame_type = parsed_ev_type.unwrap_or("unknown"),
                                has_response_id = response_id.is_some();
                                "dropped output frame from locally retired Grok response"
                            );
                            continue;
                        }
                        Some("conversation.item.input_audio_transcription.updated") => {
                            let text = parsed.as_ref().and_then(|v| v["transcript"].as_str())
                                .unwrap_or_default().trim();
                            if self.input_asr.lock().unwrap().partial(item_id, text, false)
                                && text.len() <= 16 * 1024
                            {
                                return Ok(Some(VoiceEvent::InputTranscriptSnapshot(text.to_owned())));
                            }
                            continue;
                        }
                        Some("conversation.item.input_audio_transcription.failed") => {
                            self.input_asr.lock().unwrap().retract_early_final(item_id);
                        }
                        Some("conversation.item.input_audio_transcription.completed")
                            if parsed.as_ref().and_then(|v| v["transcript"].as_str())
                                .is_none_or(|s| s.trim().is_empty() || s.len() > 16 * 1024) =>
                        {
                            self.input_asr.lock().unwrap().retract_early_final(item_id);
                            continue;
                        }
                        _ => {}
                    }
                    if drop_stale_input_event {
                        continue;
                    }
                    let mut seen = self.seen_tool_calls.lock().await;
                    let mut raw_events = parse_grok_frame_with_state(
                        &text,
                        &mut seen,
                        Some(&self.assistant_speaking),
                        Some(&self.tool_call_in_response),
                    );
                    drop(seen);
                    if parsed_ev_type
                        == Some("conversation.item.input_audio_transcription.completed")
                        && !raw_events.is_empty()
                    {
                        let transcript_text = raw_events.iter().find_map(|ev| match ev {
                            VoiceEvent::InputTranscript(t) => Some(t.clone()),
                            _ => None,
                        });
                        let mut batch = self.tool_batch.lock().unwrap();
                        let mut asr = self.input_asr.lock().unwrap();
                        match asr.accept_transcription_completed_text(
                            item_id,
                            transcript_text.as_deref().unwrap_or(""),
                        ) {
                            Err(reason) => {
                                let identical = reason == RejectedFinal::Delivered
                                    && asr.is_identical_to_delivered(
                                        item_id,
                                        transcript_text.as_deref().unwrap_or(""),
                                    );
                                batch.stale_input_transcript_dropped =
                                    batch.stale_input_transcript_dropped.saturating_add(1);
                                log::info!(
                                    event = "xai_grok_stale_input_transcript_dropped",
                                    reason: ? = reason,
                                    has_item_id = item_id.is_some(),
                                    identical = identical;
                                    "dropped superseded or late Grok input transcription"
                                );
                                continue;
                            }
                            Ok(true) => {
                                if let Some(ref text) = transcript_text {
                                    asr.finish_transcription(text);
                                }
                                // Same-`item_id` in-place ASR revision: emit `InputTranscriptRevised`
                                // so downstream updates caption/heard/trace without treating this as
                                // a second utterance (never cancels personal voice memory capture or
                                // aborts active playback).
                                raw_events = transcript_text
                                    .filter(|t| !t.trim().is_empty())
                                    .map(VoiceEvent::InputTranscriptRevised)
                                    .into_iter()
                                    .collect();
                            }
                            Ok(false) => {
                                batch.on_new_turn_boundary();
                                if let Some(VoiceEvent::InputTranscript(text)) = raw_events.first() {
                                    if asr.partial(item_id, text, true) {
                                        return Ok(Some(VoiceEvent::InputTranscriptSnapshot(
                                            text.clone(),
                                        )));
                                    }
                                    asr.finish_transcription(text);
                                }
                            }
                        }
                    }
                    let mut events = Vec::with_capacity(raw_events.len() + 1);
                    let mut dropped_conv_end_ids: Vec<String> = Vec::new();
                    {
                        let mut batch = self.tool_batch.lock().unwrap();
                        if let (Some(intro), Some(frame)) = (&mut batch.sound, parsed.as_ref()) {
                            intro.hold(frame, &mut raw_events);
                        }
                        for ev in raw_events {
                            let is_audio = matches!(ev, VoiceEvent::AudioPcm24k(_));
                            if let Some(pass_through) =
                                batch.record_or_buffer_tool_call(ev, response_id)
                            {
                                let is_pre_play_output = matches!(
                                    pass_through,
                                    VoiceEvent::AudioPcm24k(_)
                                        | VoiceEvent::OutputTranscript(_)
                                        | VoiceEvent::ToolSpeechBlocked
                                );
                                if batch.sound.is_none()
                                    && is_pre_play_output
                                    && batch.suppress_pre_play_for_response
                                {
                                    if matches!(
                                        pass_through,
                                        VoiceEvent::AudioPcm24k(_)
                                            | VoiceEvent::OutputTranscript(_)
                                    ) {
                                        batch.pre_play_speech_suppressed = true;
                                        self.assistant_speaking.store(false, Ordering::Release);
                                    }
                                } else if batch.sound.is_none()
                                    && is_pre_play_output
                                    && batch.pre_play_hold.is_some()
                                {
                                    let has_buffered_sound_call =
                                        batch.buffered_tool_calls.iter().any(|b| {
                                            matches!(b, VoiceEvent::ToolCall { name, .. } if is_sound_tool_name(name))
                                        });
                                    if has_buffered_sound_call {
                                        batch.suppress_pre_play_for_response = true;
                                        let dropped = batch.pre_play_hold.take();
                                        if dropped.as_ref().is_some_and(PrePlaySpeechHold::had_speech)
                                            || matches!(
                                                pass_through,
                                                VoiceEvent::AudioPcm24k(_)
                                                    | VoiceEvent::OutputTranscript(_)
                                            )
                                        {
                                            batch.pre_play_speech_suppressed = true;
                                            self.assistant_speaking
                                                .store(false, Ordering::Release);
                                            log::info!(
                                                event = "xai_grok_pre_play_speech_suppressed",
                                                dropped_pcm_bytes = dropped
                                                    .as_ref()
                                                    .map_or(0u64, |h| h.pcm_bytes as u64),
                                                dropped_transcript_chars = dropped
                                                    .as_ref()
                                                    .map_or(0u64, |h| h.transcript_chars as u64);
                                                "Suppressed pre-play Grok speech emitted before sounds tool call"
                                            );
                                        }
                                    } else {
                                        let push_res = batch
                                            .pre_play_hold
                                            .as_mut()
                                            .unwrap()
                                            .push(pass_through);
                                        if let Err(flushed) = push_res {
                                            let _ = batch.pre_play_hold.take();
                                            if flushed.iter().any(|e| {
                                                matches!(
                                                    e,
                                                    VoiceEvent::AudioPcm24k(pcm)
                                                        if pcm24k_has_nonzero_sample(pcm)
                                                )
                                            }) {
                                                batch.response_emitted_voiced_audio = true;
                                            }
                                            events.extend(flushed);
                                        }
                                    }
                                } else if batch.response_emitted_voiced_audio
                                    && matches!(
                                        &pass_through,
                                        VoiceEvent::ToolCall { name, .. }
                                            if is_conversation_end_tool_name(name)
                                    )
                                {
                                    if let VoiceEvent::ToolCall { call_id, .. } = pass_through {
                                        batch.unanswered_call_ids.retain(|id| id != &call_id);
                                        batch.dropped_conv_end_in_response = true;
                                        dropped_conv_end_ids.push(call_id);
                                    }
                                } else {
                                    if matches!(
                                        &pass_through,
                                        VoiceEvent::AudioPcm24k(pcm)
                                            if pcm24k_has_nonzero_sample(pcm)
                                    ) {
                                        batch.response_emitted_voiced_audio = true;
                                    }
                                    events.push(pass_through);
                                }
                            } else {
                                // A tool call was buffered: if it is a sounds tool call, latch
                                // response-scoped suppression immediately (even if a prior 1.5s
                                // pre-play hold already expired) so no trailing speech can leak
                                // before response.done.
                                if batch.buffered_tool_calls.iter().any(|b| {
                                    matches!(b, VoiceEvent::ToolCall { name, .. } if is_sound_tool_name(name))
                                }) {
                                    batch.suppress_pre_play_for_response = true;
                                    if let Some(dropped) = batch.pre_play_hold.take()
                                        && dropped.had_speech()
                                    {
                                        batch.pre_play_speech_suppressed = true;
                                        self.assistant_speaking.store(false, Ordering::Release);
                                        log::info!(
                                            event = "xai_grok_pre_play_speech_suppressed",
                                            dropped_pcm_bytes = dropped.pcm_bytes as u64,
                                            dropped_transcript_chars = dropped.transcript_chars as u64;
                                            "Suppressed pre-play Grok speech emitted before sounds tool call"
                                        );
                                    }
                                }
                                if is_audio && batch.is_aborted() {
                                    self.assistant_speaking.store(false, Ordering::Release);
                                }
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
                        let mut aborted =
                            matches!(status, Some("cancelled" | "failed" | "incomplete"));
                        let mut is_tool_subturn =
                            parsed.as_ref().is_some_and(response_done_has_function_call)
                                || !events.iter().any(|e| matches!(e, VoiceEvent::TurnComplete));
                        let (
                            flushed_calls,
                            released_pre_play,
                            ready,
                            was_aborted,
                            was_locally_aborted,
                        ) = {
                            let mut batch = self.tool_batch.lock().unwrap();
                            let mut asr = self.input_asr.lock().unwrap();
                            let locally_aborted = batch.is_aborted();
                            let held_pre_play = batch.pre_play_hold.take();
                            let emitted_voiced = batch.response_emitted_voiced_audio;
                            let mut dropped_conv_end = batch.dropped_conv_end_in_response;
                            if let Some(intro) = batch.sound.take() {
                                batch.remember_retired_id(response_id);
                                if !locally_aborted && let Some(frame) = &parsed {
                                    // The tool already succeeded. A failed introduction
                                    // must release the recording and keep the session open.
                                    events.clear();
                                    let settlement = intro.finish(frame, &mut events);
                                    if let Some(reason) = settlement.reject_reason {
                                        batch.last_sound_intro_reject_reason = Some(reason);
                                    }
                                    aborted = false;
                                    is_tool_subturn = false;
                                }
                            }
                            let (mut flushed, mut ready, was_aborted) =
                                batch.on_response_done(aborted);
                            let has_sound_tool = flushed.iter().any(|event| {
                                matches!(
                                    event,
                                    VoiceEvent::ToolCall { name, .. } if is_sound_tool_name(name)
                                )
                            });
                            if has_sound_tool {
                                batch.remember_retired_id(response_id);
                            }
                            let released_pre_play = if locally_aborted || was_aborted {
                                Vec::new()
                            } else if let Some(hold) = held_pre_play {
                                if has_sound_tool {
                                    if hold.had_speech() {
                                        batch.pre_play_speech_suppressed = true;
                                        self.assistant_speaking.store(false, Ordering::Release);
                                        log::info!(
                                            event = "xai_grok_pre_play_speech_suppressed",
                                            dropped_pcm_bytes = hold.pcm_bytes as u64,
                                            dropped_transcript_chars = hold.transcript_chars as u64;
                                            "Suppressed pre-play Grok speech emitted before sounds tool call"
                                        );
                                    }
                                    Vec::new()
                                } else {
                                    hold.events
                                }
                            } else {
                                Vec::new()
                            };
                            let spoke_voiced = emitted_voiced
                                || released_pre_play.iter().any(|e| {
                                    matches!(
                                        e,
                                        VoiceEvent::AudioPcm24k(pcm)
                                            if pcm24k_has_nonzero_sample(pcm)
                                    )
                                });
                            if !locally_aborted && !was_aborted && spoke_voiced {
                                let mut kept = Vec::with_capacity(flushed.len());
                                for call in flushed {
                                    if let VoiceEvent::ToolCall {
                                        ref call_id,
                                        ref name,
                                        ..
                                    } = call
                                        && is_conversation_end_tool_name(name)
                                    {
                                        batch.unanswered_call_ids.retain(|id| id != call_id);
                                        dropped_conv_end_ids.push(call_id.clone());
                                        dropped_conv_end = true;
                                        continue;
                                    }
                                    kept.push(call);
                                }
                                flushed = kept;
                                if ready.is_none() && dropped_conv_end {
                                    ready = batch.take_ready_continuation();
                                }
                            }
                            if !locally_aborted
                                && !was_aborted
                                && dropped_conv_end
                                && flushed.is_empty()
                            {
                                is_tool_subturn = false;
                                if !events.iter().any(|e| matches!(e, VoiceEvent::TurnComplete)) {
                                    events.push(VoiceEvent::TurnComplete);
                                }
                            }
                            asr.on_response_done(was_aborted, !was_aborted && !is_tool_subturn);
                            (flushed, released_pre_play, ready, was_aborted, locally_aborted)
                        };
                        if was_locally_aborted {
                            events.clear();
                        } else if was_aborted && !matches!(status, Some("incomplete" | "cancelled"))
                        {
                            events.retain(|e| !matches!(e, VoiceEvent::TurnComplete));
                        }
                        if !released_pre_play.is_empty() {
                            let mut combined = released_pre_play;
                            combined.extend(events);
                            events = combined;
                        }
                        if !flushed_calls.is_empty() {
                            let mut combined = flushed_calls;
                            combined.extend(events);
                            events = combined;
                        }
                        if ready.is_some() {
                            events.retain(|e| !matches!(e, VoiceEvent::TurnComplete));
                            self.continue_reply(ready).await?;
                        }
                    }
                    if !dropped_conv_end_ids.is_empty() {
                        log::info!(
                            event = "xai_grok_spurious_conversation_end_dropped",
                            count = dropped_conv_end_ids.len() as u64;
                            "Dropped conversation_end emitted after spoken audio in the same Grok response"
                        );
                        for call_id in dropped_conv_end_ids {
                            let frame = json!({
                                "type": "conversation.item.create",
                                "item": {
                                    "type": "function_call_output",
                                    "call_id": call_id,
                                    "output": "{\"conversation_ended\":false,\"status\":\"ignored_after_speech\"}",
                                }
                            });
                            self.send_json(&frame).await?;
                        }
                    }
                    // If a provider starts its response with no later final,
                    // publish the recognized words before releasing any effects.
                    let has_response_output = events.iter().any(|ev| {
                        matches!(
                            ev,
                            VoiceEvent::OutputTranscript(_)
                                | VoiceEvent::AudioPcm24k(_)
                                | VoiceEvent::ToolCall { .. }
                        )
                    });
                    if has_response_output {
                        let mut asr = self.input_asr.lock().unwrap();
                        if let Some(text) = asr.take_early_final() {
                            events.insert(0, VoiceEvent::InputTranscriptComplete(Some(text)));
                        } else {
                            asr.on_response_output();
                        }
                    } else if events
                        .iter()
                        .any(|ev| matches!(ev, VoiceEvent::TurnComplete))
                    {
                        self.input_asr.lock().unwrap().on_response_output();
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
            {
                let mut sink = self.sink.lock().await;
                let _ = sink.send(Message::Close(None)).await;
            }
            // Only a healthy conversation prepares the next one. A transport error set `closed`.
            if let Some(plan) = self.standby.clone() {
                spawn_grok_standby(plan);
            }
        }
        Ok(())
    }
}

pub use crate::voice_replay::{
    XaiVoiceSpikeOptions, XaiVoiceSpikeReport, run_xai_voice_spike,
    run_xai_voice_spike_with_options, run_xai_voice_spike_with_prompt,
};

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
        let rules = frame["session"]["instructions"].as_str().unwrap();
        assert!(rules.contains("masculine forms for yourself"));
        assert!(rules.contains("להשמיע שוב?") && rules.contains("ask_parent"));
        let fallback = build_grok_session_update(&VoiceSessionConfig {
            voice: "Kore".into(),
            ..cfg.clone()
        }, 700);
        assert_eq!(fallback["session"]["voice"], "ara");
        assert!(fallback["session"]["instructions"].as_str().unwrap()
            .contains("feminine forms for yourself"));
        assert_eq!(frame["session"]["audio"]["input"]["format"]["rate"], 16_000);
        assert_eq!(frame["session"]["audio"]["output"]["format"]["rate"], 24_000);
        assert_eq!(frame["session"]["tools"][0]["name"], "home.light");
        assert_eq!(
            frame["session"]["turn_detection"],
            json!({
                "type": "server_vad",
                "threshold": 0.55,
                "prefix_padding_ms": 300,
                "silence_duration_ms": 700,
            })
        );
        assert_eq!(
            realtime_ws_url("https://api.x.ai/v1", "models/gemini-4-live"),
            "wss://api.x.ai/v1/realtime?model=grok-voice-latest"
        );
        // Provider-controlled turn_detection.type strings are restricted to a closed tag set.
        let safe_td = sanitize_turn_detection_summary(&json!({
            "type": "private-sentinel-token",
            "silence_duration_ms": 240
        }))
        .unwrap();
        assert!(safe_td.starts_with("type=other,"), "{safe_td}");
        assert!(!safe_td.contains("private-sentinel-token"));
        assert_eq!(
            sanitize_turn_detection_summary(&json!({"type": "server_vad", "silence_duration_ms": 240}))
                .as_deref(),
            Some("type=server_vad,silence_ms=Some(240),threshold=None,create_response=None")
        );
    }

    #[tokio::test]
    async fn connection_pool_reuses_the_socket_without_reusing_authorization() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            for expected in ["first", "next"] {
                let mut length = None;
                let mut matched = false;
                loop {
                    let mut line = String::new();
                    assert!(stream.read_line(&mut line).await.unwrap() > 0);
                    if line.trim().is_empty() { break; }
                    if let Some((key, value)) = line.split_once(':') {
                        if key.eq_ignore_ascii_case("authorization") {
                            matched = value.trim() == format!("Bearer {expected}");
                        }
                        if key.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse::<usize>().ok();
                        }
                    }
                }
                assert!(matched);
                let mut body = vec![0; length.unwrap()];
                stream.read_exact(&mut body).await.unwrap();
                let body = json!({"value":"test-only"}).to_string();
                stream.get_mut().write_all(format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()
                ).as_bytes()).await.unwrap();
            }
        });
        tokio::time::timeout(Duration::from_secs(4), async {
            for input in ["first", "next"] {
                assert_eq!(mint_xai_client_secret(&base, input).await.unwrap(), "test-only");
            }
            server.await.unwrap();
        }).await.unwrap();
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
        // A short tool output followed by response.create must not wait
        // for an acknowledgement of the first write. Check the real socket
        // rather than setting a wall-clock threshold on a busy builder.
        let ws = session
            .sink
            .into_inner()
            .reunite(session.source.into_inner())
            .unwrap();
        let tokio_tungstenite::MaybeTlsStream::Plain(tcp) = ws.get_ref() else {
            panic!("expected the loopback socket");
        };
        assert!(tcp.nodelay().unwrap());
    }

    #[test]
    fn final_grok_transcript_can_stop_speech_but_never_dispatch_or_repeat_it() {
        let mut seen = HashSet::new();
        for kind in [
            "response.output_audio_transcript.done",
            "response.audio_transcript.done",
        ] {
            for transcript in [
                r#"{"name":"sounds","arguments":{"subject":"owl"}}"#,
                "clock_now()",
                "sounds(action=play)",
                "functions.timer",
                "web_search",
                "music dot play",
                "sounds action play subject duck",
                "Вот звук. tool_call: sounds",
                "הנה צליל. canvas_show({})",
            ] {
                let frame = json!({"type":kind, "transcript":transcript});
                let result = parse_grok_frame(&frame.to_string(), &mut seen, None);
                assert!(
                    matches!(result.as_slice(), [VoiceEvent::ToolSpeechBlocked]),
                    "{transcript}"
                );
            }
            for transcript in ["Music.", "A timer is a useful tool.", "תודה", "Вот утка."]
            {
                let frame = json!({"type":kind, "transcript":transcript});
                assert!(parse_grok_frame(&frame.to_string(), &mut seen, None).is_empty());
            }
        }
        assert!(seen.is_empty());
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
        let deployed = build_grok_voice_instructions(crate::prompt::DEFAULT_VOICE_RULES_MD);
        assert!(deployed.contains("varying your phrasing rather than repeating a fixed script"));
        assert!(!deployed.contains("Say that exact sentence once and stop."));
        assert!(!deployed.contains("The device introduces"));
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
                json!({"status": "playing", "presentation": {"pack_id":"cat", "playing":true, "presentation_id":1}}),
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
        assert!(batch.on_response_created(None));
        batch.on_barge_in();
        assert!(batch
            .record_or_buffer_tool_call(VoiceEvent::AudioPcm24k(vec![1, 2]), None)
            .is_none());
        assert!(batch
            .record_or_buffer_tool_call(VoiceEvent::OutputTranscript("trailing".into()), None)
            .is_none());
        assert!(batch
            .record_or_buffer_tool_call(
                VoiceEvent::ToolCall {
                    call_id: "g1".into(),
                    name: "timer".into(),
                    arguments: json!({})
                },
                None,
            )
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

    async fn accept_grok_loopback(
        listener: TcpListener,
    ) -> tokio_tungstenite::WebSocketStream<tokio::net::TcpStream> {
        accept_grok_update(listener).await.0
    }

    async fn accept_grok_update(
        listener: TcpListener,
    ) -> (
        tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        Value,
    ) {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = accept_hdr_async(tcp, |req: &Request, mut resp: Response| {
            if let Some(proto) = req.headers().get("sec-websocket-protocol") {
                resp.headers_mut()
                    .insert("sec-websocket-protocol", proto.clone());
            }
            Ok(resp)
        })
        .await
        .unwrap();
        let update = ws.next().await.unwrap().unwrap().into_text().unwrap();
        ws.send(Message::Text(
            json!({"type": "session.updated"}).to_string().into(),
        ))
        .await
        .unwrap();
        (ws, serde_json::from_str(&update).unwrap())
    }

    async fn connect_grok_loopback(addr: std::net::SocketAddr) -> GrokRealtimeVoiceSession {
        connect_grok_with_config(
            addr,
            VoiceSessionConfig {
                model: DEFAULT_XAI_LIVE_MODEL.into(),
                system_instruction: "Be brief.".into(),
                voice: DEFAULT_XAI_LIVE_VOICE.into(),
                tools: vec![],
                manual_vad: false,
            },
        )
        .await
    }

    async fn connect_grok_with_config(
        addr: std::net::SocketAddr,
        cfg: VoiceSessionConfig,
    ) -> GrokRealtimeVoiceSession {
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
    }

    #[tokio::test]
    async fn grok_live_revisions_seal_only_the_latest_request_after_speech_stops() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut ws = accept_grok_loopback(listener).await;
            for frame in [
                json!({"type":"input_audio_buffer.speech_started","item_id":"q"}),
                json!({"type":"conversation.item.input_audio_transcription.completed","item_id":"q","transcript":"Play a sound"}),
                json!({"type":"conversation.item.input_audio_transcription.updated","item_id":"q","transcript":"Play a sound of a crow"}),
                json!({"type":"conversation.item.input_audio_transcription.completed","item_id":"q","transcript":"Play a sound of a cow"}),
                json!({"type":"input_audio_buffer.speech_stopped","item_id":"q"}),
                json!({"type":"input_audio_buffer.committed","item_id":"q"}),
                json!({"type":"response.created"}),
                json!({"type":"conversation.item.input_audio_transcription.completed","item_id":"q","transcript":"Play a sound of an owl"}),
                json!({"type":"response.done","response":{"status":"completed"}}),
            ] {
                ws.send(Message::Text(frame.to_string().into())).await.unwrap();
            }
            let _ = ws.next().await;
        });
        let session = connect_grok_loopback(addr).await;
        let mut complete = Vec::new();
        let mut updates = Vec::new();
        loop {
            match session.next_event(Duration::from_secs(2)).await.unwrap().unwrap() {
                VoiceEvent::InputTranscriptComplete(t) => complete.push(t.unwrap()),
                VoiceEvent::InputTranscriptSnapshot(s) => updates.push(s),
                VoiceEvent::TurnComplete => break,
                _ => {}
            }
        }
        assert_eq!(complete, ["Play a sound of an owl"]);
        assert_eq!(updates, ["Play a sound", "Play a sound of a crow", "Play a sound of a cow"]);
        session.close().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn grok_barge_in_and_local_interrupt_reject_late_previous_asr_and_accept_fresh_turn() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (step_tx, mut step_rx) = tokio::sync::mpsc::channel::<u8>(4);

        let server = tokio::spawn(async move {
            let mut ws = accept_grok_loopback(listener).await;
            let audio_b64 = BASE64_STANDARD.encode([1u8, 2, 3, 4]);

            // Part A: Server barge-in while Turn 1 response is speaking, followed by delayed
            // Turn 1 ASR + stale stop/commit, then fresh Turn 2.
            for frame in [
                json!({"type": "input_audio_buffer.speech_started", "item_id": "item_1"}),
                json!({"type": "input_audio_buffer.speech_stopped", "item_id": "item_1"}),
                json!({"type": "input_audio_buffer.committed", "item_id": "item_1"}),
                json!({"type": "response.created"}),
                json!({"type": "response.output_audio.delta", "delta": audio_b64}),
                json!({"type": "input_audio_buffer.speech_started", "item_id": "item_2"}),
                json!({"type": "response.done", "response": {"status": "cancelled"}}),
                json!({
                    "type": "conversation.item.input_audio_transcription.completed",
                    "item_id": "item_1",
                    "transcript": "Stale turn one"
                }),
                json!({"type": "input_audio_buffer.speech_stopped", "item_id": "item_1"}),
                json!({"type": "input_audio_buffer.committed", "item_id": "item_1"}),
                json!({"type": "input_audio_buffer.speech_stopped", "item_id": "item_2"}),
                json!({
                    "type": "input_audio_buffer.committed",
                    "item_id": "item_2",
                    "previous_item_id": "item_1"
                }),
                json!({
                    "type": "conversation.item.input_audio_transcription.completed",
                    "item_id": "item_2",
                    "transcript": "Fresh turn two"
                }),
            ] {
                ws.send(Message::Text(frame.to_string().into()))
                    .await
                    .unwrap();
            }

            // Part B: Local interrupt() during Turn 3 response, delayed Turn 3 ASR, then fresh
            // Turn 4 where raw Grok emits ASR before speech_stopped.
            assert_eq!(step_rx.recv().await, Some(1));
            for frame in [
                json!({"type": "input_audio_buffer.speech_started", "item_id": "item_3"}),
                json!({"type": "input_audio_buffer.speech_stopped", "item_id": "item_3"}),
                json!({"type": "input_audio_buffer.committed", "item_id": "item_3"}),
                json!({"type": "response.created"}),
                json!({"type": "response.output_audio.delta", "delta": audio_b64}),
            ] {
                ws.send(Message::Text(frame.to_string().into()))
                    .await
                    .unwrap();
            }

            let cancel_txt = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let cancel_json: Value = serde_json::from_str(&cancel_txt).unwrap();
            assert_eq!(cancel_json["type"], "response.cancel");

            for frame in [
                json!({"type": "response.done", "response": {"status": "cancelled"}}),
                json!({
                    "type": "conversation.item.input_audio_transcription.completed",
                    "item_id": "item_3",
                    "transcript": "Stale interrupted turn three"
                }),
                json!({"type": "input_audio_buffer.speech_started", "item_id": "item_4"}),
                json!({
                    "type": "conversation.item.input_audio_transcription.completed",
                    "item_id": "item_4",
                    "transcript": "Fresh turn four early"
                }),
                json!({"type": "input_audio_buffer.speech_stopped", "item_id": "item_4"}),
                json!({
                    "type": "input_audio_buffer.committed",
                    "item_id": "item_4",
                    "previous_item_id": "item_3"
                }),
            ] {
                ws.send(Message::Text(frame.to_string().into()))
                    .await
                    .unwrap();
            }

            let _ = ws.next().await;
        });

        let session = connect_grok_loopback(addr).await;

        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechStarted)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechEnded)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::AudioPcm24k(_))
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::Interrupted)
        ));
        // Late Turn 1 ASR + stale Turn 1 speech_stopped must be dropped cleanly before Turn 2.
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechEnded)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputTranscript(ref t)) if t == "Fresh turn two"
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputTranscriptComplete(Some(ref t))) if t == "Fresh turn two"
        ));

        step_tx.send(1).await.unwrap();
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechStarted)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechEnded)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::AudioPcm24k(_))
        ));

        session.interrupt().await.unwrap();

        // Stale Turn 3 ASR after interrupt() must be dropped; Turn 4 early ASR before
        // speech_stopped must pass through intact.
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechStarted)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputTranscriptSnapshot(ref t)) if t == "Fresh turn four early"
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechEnded)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputTranscriptComplete(Some(ref t))) if t == "Fresh turn four early"
        ));

        session.close().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn grok_no_id_loopback_rejects_late_asr_after_barge_in_and_preserves_valid_no_id_turns() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (step_tx, mut step_rx) = tokio::sync::mpsc::channel::<u8>(4);

        let server = tokio::spawn(async move {
            let mut ws = accept_grok_loopback(listener).await;
            let audio_b64 = BASE64_STANDARD.encode([3u8, 4, 5, 6]);

            // 1. Valid no-ID turn whose ASR arrives AFTER normal response.done(completed).
            for frame in [
                json!({"type": "input_audio_buffer.speech_started"}),
                json!({"type": "input_audio_buffer.speech_stopped"}),
                json!({"type": "response.created"}),
                json!({"type": "response.output_audio.delta", "delta": audio_b64}),
                json!({"type": "response.done", "response": {"status": "completed"}}),
                json!({
                    "type": "conversation.item.input_audio_transcription.completed",
                    "transcript": "Valid post-normal no-id turn"
                }),
            ] {
                ws.send(Message::Text(frame.to_string().into()))
                    .await
                    .unwrap();
            }

            // 2. Server barge-in without IDs: late un-ID'd ASR before Turn 3 speech_stopped
            //    must be rejected; fresh un-ID'd ASR after speech_stopped must be accepted.
            for frame in [
                json!({"type": "input_audio_buffer.speech_started"}),
                json!({"type": "input_audio_buffer.speech_stopped"}),
                json!({"type": "input_audio_buffer.committed"}),
                json!({"type": "response.created"}),
                json!({"type": "response.output_audio.delta", "delta": audio_b64}),
                json!({"type": "input_audio_buffer.speech_started"}),
                json!({"type": "response.done", "response": {"status": "cancelled"}}),
                json!({
                    "type": "conversation.item.input_audio_transcription.completed",
                    "transcript": "Stale no-id after server barge-in"
                }),
                json!({"type": "input_audio_buffer.speech_stopped"}),
                json!({"type": "input_audio_buffer.committed"}),
                json!({
                    "type": "conversation.item.input_audio_transcription.completed",
                    "transcript": "Fresh no-id after server barge-in"
                }),
            ] {
                ws.send(Message::Text(frame.to_string().into()))
                    .await
                    .unwrap();
            }

            // 3. Local interrupt() without IDs: late un-ID'd ASR before fresh speech must drop.
            assert_eq!(step_rx.recv().await, Some(1));
            for frame in [
                json!({"type": "input_audio_buffer.speech_started"}),
                json!({"type": "input_audio_buffer.speech_stopped"}),
                json!({"type": "response.created"}),
                json!({"type": "response.output_audio.delta", "delta": audio_b64}),
            ] {
                ws.send(Message::Text(frame.to_string().into()))
                    .await
                    .unwrap();
            }
            let cancel_txt = ws.next().await.unwrap().unwrap().into_text().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&cancel_txt).unwrap()["type"],
                "response.cancel"
            );
            for frame in [
                json!({"type": "response.done", "response": {"status": "cancelled"}}),
                json!({
                    "type": "conversation.item.input_audio_transcription.completed",
                    "transcript": "Stale no-id after local interrupt"
                }),
                json!({"type": "input_audio_buffer.speech_started"}),
                json!({
                    "type": "conversation.item.input_audio_transcription.completed",
                    "transcript": "Stale no-id before fresh speech_stopped"
                }),
                json!({"type": "input_audio_buffer.speech_stopped"}),
                json!({
                    "type": "conversation.item.input_audio_transcription.completed",
                    "transcript": "Fresh no-id after local interrupt"
                }),
            ] {
                ws.send(Message::Text(frame.to_string().into()))
                    .await
                    .unwrap();
            }

            let _ = ws.next().await;
        });

        let session = connect_grok_loopback(addr).await;

        // 1. Valid post-normal no-ID turn.
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechStarted)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechEnded)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::AudioPcm24k(_))
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::TurnComplete)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputTranscript(ref t)) if t == "Valid post-normal no-id turn"
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputTranscriptComplete(Some(ref t)))
                if t == "Valid post-normal no-id turn"
        ));

        // 2. Server barge-in without IDs.
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechStarted)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechEnded)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::AudioPcm24k(_))
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::Interrupted)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechEnded)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputTranscript(ref t)) if t == "Fresh no-id after server barge-in"
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputTranscriptComplete(Some(ref t)))
                if t == "Fresh no-id after server barge-in"
        ));

        // 3. Local interrupt without IDs.
        step_tx.send(1).await.unwrap();
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechStarted)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechEnded)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::AudioPcm24k(_))
        ));
        session.interrupt().await.unwrap();
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechStarted)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechEnded)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputTranscript(ref t)) if t == "Fresh no-id after local interrupt"
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputTranscriptComplete(Some(ref t)))
                if t == "Fresh no-id after local interrupt"
        ));

        session.close().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn grok_aborted_vs_normal_response_cancellation_and_valid_early_asr_sequences() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut ws = accept_grok_loopback(listener).await;

            for frame in [
                // 1. Server-cancelled response (no prior speech_started barge-in) must invalidate
                //    late ASR for c1.
                json!({"type": "input_audio_buffer.speech_started", "item_id": "c1"}),
                json!({"type": "input_audio_buffer.speech_stopped", "item_id": "c1"}),
                json!({"type": "input_audio_buffer.committed", "item_id": "c1"}),
                json!({"type": "response.created"}),
                json!({"type": "response.done", "response": {"status": "cancelled"}}),
                json!({
                    "type": "conversation.item.input_audio_transcription.completed",
                    "item_id": "c1",
                    "transcript": "Cancelled turn stale"
                }),
                // 2. Valid raw Grok turn where ASR arrives BEFORE speech_stopped and committed.
                json!({"type": "input_audio_buffer.speech_started", "item_id": "v1"}),
                json!({
                    "type": "conversation.item.input_audio_transcription.completed",
                    "item_id": "v1",
                    "transcript": "Early raw Grok turn"
                }),
                json!({"type": "input_audio_buffer.speech_stopped", "item_id": "v1"}),
                json!({
                    "type": "input_audio_buffer.committed",
                    "item_id": "v1",
                    "previous_item_id": "c1"
                }),
                json!({"type": "response.created"}),
                json!({"type": "response.output_audio_transcript.delta", "delta": "Reply one"}),
                json!({"type": "response.done", "response": {"status": "completed"}}),
                // 3. Failed response must also reject late ASR for f1.
                json!({"type": "input_audio_buffer.speech_started", "item_id": "f1"}),
                json!({"type": "input_audio_buffer.speech_stopped", "item_id": "f1"}),
                json!({"type": "response.created"}),
                json!({
                    "type": "response.done",
                    "response": {
                        "status": "failed",
                        "status_details": {"error": {"message": "upstream failure"}}
                    }
                }),
                json!({
                    "type": "conversation.item.input_audio_transcription.completed",
                    "item_id": "f1",
                    "transcript": "Failed turn stale"
                }),
                // 4. Valid turn with committed BEFORE speech_stopped and ASR AFTER normal
                //    response.done(completed); duplicate late v1 must be dropped.
                json!({"type": "input_audio_buffer.speech_started", "item_id": "v2"}),
                json!({
                    "type": "input_audio_buffer.committed",
                    "item_id": "v2",
                    "previous_item_id": "v1"
                }),
                json!({"type": "input_audio_buffer.speech_stopped", "item_id": "v2"}),
                json!({"type": "response.created"}),
                json!({"type": "response.output_audio_transcript.delta", "delta": "Reply two"}),
                json!({"type": "response.done", "response": {"status": "completed"}}),
                json!({
                    "type": "conversation.item.input_audio_transcription.completed",
                    "item_id": "v1",
                    "transcript": "Duplicate superseded v1"
                }),
                json!({
                    "type": "conversation.item.input_audio_transcription.completed",
                    "item_id": "v2",
                    "transcript": "Valid post-normal v2"
                }),
            ] {
                ws.send(Message::Text(frame.to_string().into()))
                    .await
                    .unwrap();
            }

            let _ = ws.next().await;
        });

        let session = connect_grok_loopback(addr).await;

        // 1. Cancelled turn c1: no "Cancelled turn stale" transcript leaks.
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechStarted)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechEnded)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::TurnComplete)
        ));

        // 2. Valid early ASR turn v1.
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechStarted)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputTranscriptSnapshot(ref t)) if t == "Early raw Grok turn"
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechEnded)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputTranscriptComplete(Some(ref t))) if t == "Early raw Grok turn"
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::OutputTranscript(ref t)) if t == "Reply one"
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::TurnComplete)
        ));

        // 3. Failed turn f1: error surfaces, late ASR dropped.
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechStarted)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechEnded)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::Error(ref msg)) if msg == "upstream failure"
        ));

        // 4. Valid turn v2 (committed before speech_stopped, ASR after normal response.done).
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechStarted)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechEnded)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::OutputTranscript(ref t)) if t == "Reply two"
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::TurnComplete)
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputTranscript(ref t)) if t == "Valid post-normal v2"
        ));
        assert!(matches!(
            session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputTranscriptComplete(Some(ref t))) if t == "Valid post-normal v2"
        ));

        session.close().await.unwrap();
        server.await.unwrap();
    }

    #[test]
    fn grok_tool_batch_retires_inflight_create_and_bounds_retired_response_ids() {
        let mut batch = GrokToolBatchState::default();

        // 1. response.create -> local interrupt in create->created RTT -> late response.created
        //    with ID is retired, its outputs/done dropped, and a new response succeeds.
        assert!(batch.begin_response_create(None).is_some());
        assert!(batch.has_live_or_pending_response());
        let old_epoch = batch.interrupt_epoch;
        batch.on_barge_in();
        assert!(batch.begin_response_create(Some(old_epoch)).is_none());
        assert!(!batch.on_response_created(Some("resp_old")));
        assert!(batch
            .record_or_buffer_tool_call(
                VoiceEvent::OutputTranscript("stale clock".into()),
                Some("resp_old"),
            )
            .is_none());
        assert!(batch.consume_retired_response_done(Some("cancelled"), Some("resp_old")));
        assert!(batch.on_response_created(Some("resp_new")));
        // Delayed duplicate done for resp_old must not touch resp_new.
        assert!(batch.consume_retired_response_done(Some("cancelled"), Some("resp_old")));
        assert!(batch.live_response_in_progress());
        assert!(batch
            .record_or_buffer_tool_call(
                VoiceEvent::OutputTranscript("fresh reply".into()),
                Some("resp_new"),
            )
            .is_some());
        assert!(!batch.consume_retired_response_done(Some("completed"), Some("resp_new")));
        let (_, _, aborted) = batch.on_response_done(false);
        assert!(!aborted);

        // 2. Missing IDs: delayed anonymous cancelled done after replacement response.created
        //    is absorbed without closing the replacement response.
        assert!(batch.begin_response_create(None).is_some());
        batch.on_barge_in();
        assert!(!batch.on_response_created(None));
        assert!(batch.on_response_created(None));
        assert!(batch.consume_retired_response_done(Some("cancelled"), None));
        assert!(batch.live_response_in_progress());
        assert!(!batch.consume_retired_response_done(Some("completed"), None));
        let (_, _, aborted) = batch.on_response_done(false);
        assert!(!aborted);

        // 3. Server never materializes interrupted create -> new turn boundary clears pending
        //    retirement so the next legitimate response.created is not swallowed.
        assert!(batch.begin_response_create(None).is_some());
        batch.on_barge_in();
        batch.on_new_turn_boundary();
        assert!(batch.on_response_created(None));
        let (_, _, aborted) = batch.on_response_done(false);
        assert!(!aborted);

        // 4. Retired response ID tracking stays strictly bounded and ignores oversized IDs.
        let huge = "r".repeat(MAX_RESPONSE_ID_BYTES + 16);
        assert!(batch.begin_response_create(None).is_some());
        batch.on_barge_in();
        assert!(!batch.on_response_created(Some(&huge)));
        assert!(batch.consume_retired_response_done(Some("cancelled"), Some(&huge)));
        for idx in 0..(MAX_RETIRED_RESPONSE_IDS * 2) {
            let rid = format!("retired_{idx}");
            assert!(batch.begin_response_create(None).is_some());
            batch.on_barge_in();
            assert!(!batch.on_response_created(Some(&rid)));
            assert!(batch.consume_retired_response_done(Some("cancelled"), Some(&rid)));
        }
        assert_eq!(batch.retired_response_ids.len(), MAX_RETIRED_RESPONSE_IDS);
    }

    async fn send_grok_frames(
        ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        frames: &[Value],
    ) {
        for frame in frames {
            ws.send(Message::Text(frame.to_string().into()))
                .await
                .unwrap();
        }
    }

    async fn expect_client_types(
        ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        expected: &[&str],
    ) {
        for &ty in expected {
            let raw = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["type"], ty);
        }
    }

    async fn next_ev(session: &GrokRealtimeVoiceSession) -> VoiceEvent {
        session
            .next_event(Duration::from_secs(2))
            .await
            .unwrap()
            .unwrap()
    }

    #[test]
    fn verified_sound_waits_for_all_siblings_and_is_retired_once() {
        let sound = || ToolReplyPlan::SoundLeadIn {
            text: "Вот утка.".into(),
        };
        for other in [
            None,
            Some(ToolReplyPlan::Silent),
            Some(ToolReplyPlan::Continue),
        ] {
            for sound_first in [false, true] {
                let mut state = GrokToolBatchState::default();
                state.unanswered_call_ids = vec!["a".into(), "b".into()];
                let settle_other = |s: &mut GrokToolBatchState| match other.clone() {
                    Some(plan) => s.record_responses(&["b".into()], plan),
                    None => s.settle_cancelled(&["b".into()]),
                };
                let ready = if sound_first {
                    assert_eq!(state.record_responses(&["a".into()], sound()), None);
                    settle_other(&mut state)
                } else {
                    assert_eq!(settle_other(&mut state), None);
                    state.record_responses(&["a".into()], sound())
                };
                let expected = if other == Some(ToolReplyPlan::Continue) {
                    ToolReplyPlan::Continue
                } else {
                    sound()
                };
                assert_eq!(ready, Some((expected, 0)));
                assert_eq!(state.record_responses(&["a".into()], sound()), None);
                state.unanswered_call_ids.push("c".into());
                state.on_barge_in();
                assert_eq!(state.record_responses(&["c".into()], sound()), None);
            }
        }
    }

    #[test]
    fn split_media_stop_and_sound_batch_preserves_sound_lead_in() {
        let mut state = GrokToolBatchState::default();
        state.unanswered_call_ids = vec!["stop".into(), "cow".into()];
        assert_eq!(
            state.record_continuation(&["stop".into()], BatchContinuation::MediaStopOnly),
            None
        );
        assert_eq!(
            state.record_continuation(
                &["cow".into()],
                BatchContinuation::SoundLeadIn {
                    text: "Here's a cow.".into(),
                },
            ),
            Some((
                ToolReplyPlan::SoundLeadIn {
                    text: "Here's a cow.".into(),
                },
                0
            ))
        );
        let mut solo = GrokToolBatchState::default();
        solo.unanswered_call_ids = vec!["stop".into()];
        assert_eq!(
            solo.record_continuation(&["stop".into()], BatchContinuation::MediaStopOnly),
            Some((ToolReplyPlan::Continue, 0))
        );
    }

    #[tokio::test]
    async fn clock_and_weather_always_use_live_grok_voice_with_zero_local_tts() {
        use VoiceEvent::*;
        let clock = json!({"time_24h":"11:38"});
        let outside = json!({"available":true,"is_home":true,"unit":"°C","temperature":17.2});
        for (question, name, data) in [
            ("What's the time?", "clock_now", clock.clone()),
            ("מה השעה?", "clock_now", clock.clone()),
            ("Сколько градусов?", "weather", outside.clone()),
            ("What day is it?", "clock_now", clock),
            ("Will it rain?", "weather", outside),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (mut ws, session) =
                tokio::join!(accept_grok_loopback(listener), connect_grok_loopback(addr));
            let args = if name == "clock_now" {
                "{}"
            } else {
                r#"{"action":"get"}"#
            };
            send_grok_frames(&mut ws, &[
                json!({"type":"input_audio_buffer.speech_stopped","item_id":"q"}),
                json!({"type":"conversation.item.input_audio_transcription.completed","item_id":"q","transcript":question}),
                json!({"type":"response.created","response":{"id":"r"}}),
                json!({"type":"response.function_call_arguments.done","response_id":"r","call_id":"c","name":name,"arguments":args}),
                json!({"type":"response.done","response":{"id":"r","status":"completed","output":[{"type":"function_call","call_id":"c"}]}}),
            ]).await;
            assert!(matches!(next_ev(&session).await, InputSpeechEnded));
            assert!(matches!(next_ev(&session).await, InputTranscript(_)));
            assert!(matches!(
                next_ev(&session).await,
                InputTranscriptComplete(Some(_))
            ));
            assert!(matches!(next_ev(&session).await, ToolCall {call_id, ..} if call_id == "c"));
            session.send_tool_response("c", name, data).await.unwrap();
            tokio::time::timeout(
                Duration::from_secs(2),
                expect_client_types(&mut ws, &["conversation.item.create", "response.create"]),
            )
            .await
            .unwrap_or_else(|_| panic!("{question} must send response.create to live Grok voice"));
            // Zero local TTS PCM or OutputTranscript may be injected by the device.
            assert!(
                session
                    .next_event(Duration::from_millis(80))
                    .await
                    .is_err(),
                "{question} unexpectedly emitted local device audio"
            );
            session.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn grok_playing_sound_uses_agentic_live_continuation_with_sanitized_receipt() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let cfg = VoiceSessionConfig {
            model: DEFAULT_XAI_LIVE_MODEL.into(),
            system_instruction: crate::prompt::DEFAULT_VOICE_RULES_MD.into(),
            voice: "rex".into(),
            tools: vec![ToolDefinition::new("sounds")],
            manual_vad: false,
        };
        let ((mut ws, update), session) = tokio::join!(
            accept_grok_update(listener),
            connect_grok_with_config(addr, cfg)
        );
        assert_eq!(update["session"]["voice"], "rex");
        for (count, (status, lang, title, expected_subject, spoken_intro)) in [
            ("playing", "en", "Tiger", Some("Tiger"), "Listen to this tiger!"),
            ("replaying", "he", "טיגריס", Some("טיגריס"), "הנה שוב הטיגריס!"),
            ("playing_alternate", "ru", "Тигр", Some("Тигр"), "Вот ещё один тигр!"),
            ("playing", "en", "sounds.play({})", None, "Here's that sound!"),
            ("replaying", "he", "timer.set(1)", None, "הנה הצליל שוב!"),
            ("playing_alternate", "ru", "reply_lang: ru", None, "Послушай этот звук!"),
        ]
        .into_iter()
        .enumerate()
        {
            let id = format!("sound-{count}");
            submit_sound(&mut ws, &session, &id, status, lang, title, expected_subject).await;
            session
                .send_tool_response(&id, "sounds", json!({}))
                .await
                .unwrap();
            let pcm = [1u8, 2, 3, 4];
            let part = json!({"type":"audio","transcript":spoken_intro});
            let item = json!({"type":"message","id":id,"content":[part]});
            send_grok_frames(&mut ws, &[
                json!({"type":"response.created"}),
                json!({"type":"response.output_audio.delta","delta":BASE64_STANDARD.encode(pcm)}),
                json!({"type":"response.output_audio_transcript.delta","delta":spoken_intro}),
                json!({"type":"response.output_audio_transcript.done","transcript":spoken_intro}),
                json!({"type":"response.content_part.done","item_id":id,"content_index":0,"part":part}),
                json!({"type":"response.output_item.done","output_index":0,"item":item}),
                json!({"type":"response.done","response":{"status":"completed","output":[item]}}),
            ]).await;
            assert!(
                matches!(next_ev(&session).await, VoiceEvent::OutputTranscript(text) if text == spoken_intro)
            );
            assert!(
                matches!(next_ev(&session).await, VoiceEvent::AudioPcm24k(bytes) if bytes == pcm)
            );
            assert!(matches!(next_ev(&session).await, VoiceEvent::TurnComplete));
        }
        // No response.create outstanding, even on the last turn.
        session.interrupt().await.unwrap();
        expect_client_types(&mut ws, &["response.cancel"]).await;
    }

    async fn submit_sound(
        ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        session: &GrokRealtimeVoiceSession,
        id: &str,
        status: &str,
        lang: &str,
        title: &str,
        expected_subject: Option<&str>,
    ) {
        send_grok_frames(ws, &[
            json!({"type": "response.created"}),
            json!({"type":"response.function_call_arguments.done","call_id":id,"name":"sounds","arguments":"{}"}),
            json!({"type":"response.done","response":{"status":"completed","output":[{"type":"function_call"}]}}),
        ]).await;
        assert!(
            matches!(next_ev(session).await, VoiceEvent::ToolCall {call_id, ..} if call_id == id)
        );
        session
            .send_tool_response(
                id,
                "sounds",
                json!({
                    "ok":true,"status":status,"reply_lang":lang,
                    "presentation":{"playing":true, "presentation_id":9, "title":title},
                    "instruction":"clock_now()"
                }),
            )
            .await
            .unwrap();
        let item_msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("function_call_output")
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap();
        let item_val: Value = serde_json::from_str(&item_msg).unwrap();
        assert_eq!(item_val["type"], "conversation.item.create");
        assert_eq!(item_val["item"]["type"], "function_call_output");
        assert_eq!(item_val["item"]["call_id"], id);
        let out_str = item_val["item"]["output"].as_str().unwrap();
        assert!(!out_str.contains("clock_now"), "{out_str}");
        let out_val: Value = serde_json::from_str(out_str).unwrap();
        assert_eq!(out_val["status"], status);
        assert_eq!(out_val["reply_lang"], lang);
        assert_eq!(out_val.get("subject").and_then(Value::as_str), expected_subject);

        let create_msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("one live continuation")
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap();
        let create: Value = serde_json::from_str(&create_msg).unwrap();
        assert_eq!(create["type"], "response.create");
        match expected_subject {
            // An unsafe title never reaches the instructions.
            None => assert!(create.get("response").is_none(), "{create}"),
            Some(_) => assert_eq!(
                create["response"]["instructions"],
                format!("Say exactly these words, then stop: {}", crate::voice::format_sound_lead_in(title, Some(lang)))
            ),
        }
    }

    #[tokio::test]
    async fn grok_sound_rejects_spoken_tools_unrequested_calls_and_interrupted_audio() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (mut ws, session) =
            tokio::join!(accept_grok_loopback(listener), connect_grok_loopback(addr));
        let lead = "Here's a duck.";
        for (id, frame) in [
            (
                "spoof",
                json!({"type":"response.audio_transcript.done","transcript":"Here's a duck. sounds.play({})"}),
            ),
            (
                "call",
                json!({"type":"response.function_call_arguments.done","name":"timer","call_id":"extra","arguments":"{}"}),
            ),
            (
                "unsafe-item",
                json!({"type":"response.output_item.done","item":{"type":"message",
                    "content":[{"type":"audio","transcript":"sounds.play({})"}]}}),
            ),
            (
                "unsafe-part",
                json!({"type":"response.content_part.done","part":{"type":"audio","transcript":"sounds.play({})"}}),
            ),
        ] {
            submit_sound(&mut ws, &session, id, "playing", "en", "Duck", Some("Duck")).await;
            send_grok_frames(
                &mut ws,
                &[
                    json!({"type":"response.created","response":{"id":id}}),
                    json!({"type":"response.audio.delta","delta":"AQACAA=="}),
                    json!({"type":"response.audio_transcript.delta","delta":lead}),
                    frame,
                    json!({"type":"response.done","response":{"id":id,"status":"completed"}}),
                    json!({"type":"response.audio.delta","response_id":id,"delta":"AQACAA=="}),
                    json!({"type":"response.done","response":{"id":id,"status":"completed"}}),
                ],
            )
            .await;
            // The announcement came first and was clean. Nothing after it is spoken or executed.
            assert!(matches!(next_ev(&session).await, VoiceEvent::OutputTranscript(text) if text == lead), "{id}");
            assert!(matches!(next_ev(&session).await, VoiceEvent::AudioPcm24k(pcm) if pcm == [1, 0, 2, 0]), "{id}");
            assert!(matches!(next_ev(&session).await, VoiceEvent::TurnComplete), "{id}");
        }
        submit_sound(&mut ws, &session, "spoken-tool", "playing", "en", "Duck", Some("Duck")).await;
        send_grok_frames(&mut ws, &[
            json!({"type":"response.created"}),
            json!({"type":"response.audio.delta","delta":"AQACAA=="}),
            json!({"type":"response.audio_transcript.delta","delta":"sounds.play({})"}),
            json!({"type":"response.done","response":{"status":"completed"}}),
        ])
        .await;
        assert!(matches!(next_ev(&session).await, VoiceEvent::ToolSpeechBlocked));
        assert!(matches!(next_ev(&session).await, VoiceEvent::TurnComplete));
        submit_sound(&mut ws, &session, "late", "playing", "en", "Duck", Some("Duck")).await;
        session.interrupt().await.unwrap();
        expect_client_types(&mut ws, &["response.cancel"]).await;
        send_grok_frames(
            &mut ws,
            &[
                json!({"type":"response.created","response":{"id":"late"}}),
                json!({"type":"response.audio.delta","delta":"AQACAA=="}),
                json!({"type":"response.audio_transcript.delta","delta":lead}),
                json!({"type":"response.done","response":{"id":"late","status":"completed"}}),
                json!({"type":"response.created","response":{"id":"fresh"}}),
                json!({"type":"response.audio_transcript.delta","delta":"Fresh reply."}),
                json!({"type":"response.done","response":{"id":"fresh","status":"completed"}}),
            ],
        )
        .await;
        assert!(
            matches!(next_ev(&session).await, VoiceEvent::OutputTranscript(text) if text == "Fresh reply.")
        );
        assert!(matches!(next_ev(&session).await, VoiceEvent::TurnComplete));
    }

    #[tokio::test]
    async fn grok_sound_aborted_introduction_settles_the_pack_but_ordinary_errors_surface() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (mut ws, session) =
            tokio::join!(accept_grok_loopback(listener), connect_grok_loopback(addr));
        for status in ["failed", "incomplete", "cancelled"] {
            submit_sound(&mut ws, &session, status, "playing", "en", "Duck", Some("Duck")).await;
            send_grok_frames(&mut ws, &[
                json!({"type":"response.created","response":{"id":status}}),
                json!({"type":"response.done","response":{"id":status,"status":status,"output":[]}}),
            ]).await;
            assert!(
                matches!(next_ev(&session).await, VoiceEvent::TurnComplete),
                "{status}"
            );
        }
        for status in ["failed", "incomplete"] {
            send_grok_frames(
                &mut ws,
                &[
                    json!({"type":"response.created"}),
                    json!({"type":"response.done","response":{"status":status,"output":[]}}),
                ],
            )
            .await;
            assert!(
                matches!(next_ev(&session).await, VoiceEvent::Error(_)),
                "{status}"
            );
        }
        session.interrupt().await.unwrap();
        expect_client_types(&mut ws, &["response.cancel"]).await;
    }

    #[tokio::test]
    async fn grok_sound_speaks_once_when_a_second_item_or_part_repeats_the_words() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (mut ws, session) =
            tokio::join!(accept_grok_loopback(listener), connect_grok_loopback(addr));
        let lead = "Here's a duck.";
        let part = json!({"type":"audio","transcript":lead});
        for (id, second) in [
            (
                "items",
                json!({"type":"response.output_item.done","item":{"id":"second",
                "type":"message","content":[part]}}),
            ),
            (
                "parts",
                json!({"type":"response.content_part.done","item_id":"first",
                "content_index":1,"part":part}),
            ),
            (
                "finals",
                json!({"type":"response.audio_transcript.done","item_id":"second","transcript":lead}),
            ),
        ] {
            submit_sound(&mut ws, &session, id, "playing", "en", "Duck", Some("Duck")).await;
            send_grok_frames(&mut ws, &[
                json!({"type":"response.created"}),
                json!({"type":"response.audio.delta","delta":"AQACAA==","item_id":"first","content_index":0}),
                json!({"type":"response.audio_transcript.done","transcript":lead,"item_id":"first","content_index":0}),
                second,
                json!({"type":"response.audio.delta","delta":"AQACAA==","item_id":"second","content_index":1}),
                json!({"type":"response.done","response":{"status":"completed"}}),
            ]).await;
            assert!(matches!(next_ev(&session).await, VoiceEvent::OutputTranscript(text) if text == lead), "{id}");
            assert!(matches!(next_ev(&session).await, VoiceEvent::AudioPcm24k(pcm) if pcm == [1, 0, 2, 0]), "{id}");
            assert!(matches!(next_ev(&session).await, VoiceEvent::TurnComplete), "{id}");
        }
    }

    #[tokio::test]
    async fn grok_announces_the_devices_phrase_when_asked() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (mut ws, session) = tokio::join!(accept_grok_loopback(listener), connect_grok_loopback(addr));
        submit_sound(&mut ws, &session, "silent", "playing", "he", "פרה", Some("פרה")).await;
        send_grok_frames(&mut ws, &[
            json!({"type":"response.created","response":{"id":"r1"}}),
            json!({"type":"response.done","response":{"id":"r1","status":"completed"}}),
        ])
        .await;
        assert!(matches!(next_ev(&session).await, VoiceEvent::TurnComplete));
        assert_eq!(session.take_sound_intro_rejection(), Some("empty"));

        assert!(session.announce("הנה פרה.").await.unwrap());
        let item_msg: Value =
            serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        assert_eq!(item_msg["type"], "conversation.item.create");
        assert_eq!(item_msg["item"]["role"], "user");
        assert!(
            item_msg["item"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .ends_with("הנה פרה.")
        );
        let asked: Value = serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        assert_eq!(asked["type"], "response.create");
        assert_eq!(asked["response"]["modalities"], json!(["audio", "text"]));
        assert_eq!(asked["response"]["tool_choice"], "none");
        assert!(asked["response"]["instructions"].as_str().unwrap().ends_with("הנה פרה."));
        send_grok_frames(&mut ws, &[
            json!({"type":"response.created","response":{"id":"r2"}}),
            json!({"type":"response.output_audio_transcript.delta","delta":"הנה פרה."}),
            json!({"type":"response.output_audio.delta","delta":"AQACAA=="}),
            json!({"type":"response.done","response":{"id":"r2","status":"completed"}}),
        ])
        .await;
        assert!(matches!(next_ev(&session).await, VoiceEvent::OutputTranscript(t) if t == "הנה פרה."));
        assert!(matches!(next_ev(&session).await, VoiceEvent::AudioPcm24k(pcm) if pcm == [1, 0, 2, 0]));
        assert!(matches!(next_ev(&session).await, VoiceEvent::TurnComplete));
        assert!(!session.announce("sounds.play({})").await.unwrap(), "never speak tool syntax");
    }

    #[tokio::test]
    async fn grok_sound_with_no_response_done_expires_once_and_retires_late_frames() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (mut ws, session) =
            tokio::join!(accept_grok_loopback(listener), connect_grok_loopback(addr));
        let lead = "Here's a duck.";
        submit_sound(&mut ws, &session, "timeout", "playing", "en", "Duck", Some("Duck")).await;
        send_grok_frames(
            &mut ws,
            &[
                json!({"type":"response.created","response":{"id":"slow"}}),
                json!({"type":"response.audio.delta","delta":"AQACAA=="}),
                json!({"type":"response.audio_transcript.delta","delta":lead}),
            ],
        )
        .await;
        assert!(matches!(next_ev(&session).await, VoiceEvent::OutputTranscript(_)));
        assert!(matches!(next_ev(&session).await, VoiceEvent::AudioPcm24k(_)));
        assert!(matches!(
            session.next_event(Duration::from_secs(4)).await.unwrap(),
            Some(VoiceEvent::TurnComplete)
        ));
        assert_eq!(session.take_sound_intro_rejection(), None, "it was heard");
        send_grok_frames(
            &mut ws,
            &[
                json!({"type":"response.audio.delta","response_id":"slow","delta":"AQACAA=="}),
                json!({"type":"response.done","response":{"id":"slow","status":"completed"}}),
                json!({"type":"input_audio_buffer.speech_started","item_id":"next"}),
            ],
        )
        .await;
        assert!(matches!(
            next_ev(&session).await,
            VoiceEvent::InputSpeechStarted
        ));
    }

    #[tokio::test]
    async fn grok_early_completed_before_tool_and_delayed_speech_stopped_delivers_within_budget_and_honors_revisions() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (step_tx, mut step_rx) = tokio::sync::mpsc::channel::<u8>(4);

        let server = tokio::spawn(async move {
            let mut ws = accept_grok_loopback(listener).await;
            let tool_turn = |item: &str, resp: &str, call: &str, secs: u32, text: &str| {
                vec![
                    json!({"type": "input_audio_buffer.speech_started", "item_id": item}),
                    json!({"type": "conversation.item.input_audio_transcription.completed", "item_id": item, "transcript": text}),
                    json!({"type": "response.created", "response": {"id": resp}}),
                    json!({"type": "response.function_call_arguments.done", "response_id": resp, "call_id": call, "name": "timer", "arguments": format!("{{\"seconds\":{secs}}}")}),
                    json!({"type": "response.done", "response": {"id": resp, "status": "completed", "output": [{"type": "function_call", "call_id": call, "name": "timer"}]}}),
                ]
            };

            // Case 1: early .completed -> timer tool + response.done -> speech_stopped 20 ms later.
            send_grok_frames(&mut ws, &tool_turn("t1", "r_t1", "fc_t1", 120, "Set a timer for two minutes")).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            send_grok_frames(&mut ws, &[json!({"type": "input_audio_buffer.speech_stopped", "item_id": "t1"})]).await;
            expect_client_types(&mut ws, &["conversation.item.create"]).await;
            assert_eq!(step_rx.recv().await, Some(2));

            // Case 2: same race + genuine post-endpoint revision 30 ms after speech_stopped.
            send_grok_frames(&mut ws, &tool_turn("t2", "r_t2", "fc_t2", 300, "Set a timer")).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            send_grok_frames(&mut ws, &[json!({"type": "input_audio_buffer.speech_stopped", "item_id": "t2"})]).await;
            tokio::time::sleep(Duration::from_millis(30)).await;
            send_grok_frames(&mut ws, &[json!({"type": "conversation.item.input_audio_transcription.completed", "item_id": "t2", "transcript": "Set a timer for five minutes"})]).await;
            expect_client_types(&mut ws, &["conversation.item.create"]).await;
            assert_eq!(step_rx.recv().await, Some(3));

            // Case 3: early prefix superseded by `.updated` alone must never promote to final.
            send_grok_frames(&mut ws, &[
                json!({"type": "input_audio_buffer.speech_started", "item_id": "t3"}),
                json!({"type": "conversation.item.input_audio_transcription.completed", "item_id": "t3", "transcript": "Set a"}),
                json!({"type": "conversation.item.input_audio_transcription.updated", "item_id": "t3", "transcript": "Set a timer"}),
                json!({"type": "response.created", "response": {"id": "r_t3"}}),
                json!({"type": "response.function_call_arguments.done", "response_id": "r_t3", "call_id": "fc_t3", "name": "timer", "arguments": "{\"seconds\":60}"}),
                json!({"type": "response.done", "response": {"id": "r_t3", "status": "completed", "output": [{"type": "function_call", "call_id": "fc_t3", "name": "timer"}]}}),
            ]).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            send_grok_frames(&mut ws, &[json!({"type": "input_audio_buffer.speech_stopped", "item_id": "t3"})]).await;
            let _ = ws.next().await;
        });

        let session = connect_grok_loopback(addr).await;

        // Case 1: ordered words delivered strictly within 800 ms PendingRecognition budget.
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputSpeechStarted));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputTranscriptSnapshot(ref t) if t == "Set a timer for two minutes"));
        assert!(matches!(next_ev(&session).await, VoiceEvent::ToolCall { ref call_id, ref name, .. } if call_id == "fc_t1" && name == "timer"));
        let tool_seen = Instant::now();
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputSpeechEnded));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputTranscriptComplete(Some(ref t)) if t == "Set a timer for two minutes"));
        assert!(
            tool_seen.elapsed() < Duration::from_millis(crate::voice::room::MAX_RECOGNITION_WAIT_MS),
            "early final must arrive inside 800 ms PendingRecognition budget"
        );
        session
            .send_tool_response("fc_t1", "timer", json!({"ok": true, "instruction": "Stay silent."}))
            .await
            .unwrap();
        assert!(matches!(next_ev(&session).await, VoiceEvent::TurnComplete));

        // Case 2: genuine post-endpoint revision wins over early snapshot.
        step_tx.send(2).await.unwrap();
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputSpeechStarted));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputTranscriptSnapshot(ref t) if t == "Set a timer"));
        assert!(matches!(next_ev(&session).await, VoiceEvent::ToolCall { ref call_id, .. } if call_id == "fc_t2"));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputSpeechEnded));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputTranscript(ref t) if t == "Set a timer for five minutes"));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputTranscriptComplete(Some(ref t)) if t == "Set a timer for five minutes"));
        session
            .send_tool_response("fc_t2", "timer", json!({"ok": true, "instruction": "Stay silent."}))
            .await
            .unwrap();
        assert!(matches!(next_ev(&session).await, VoiceEvent::TurnComplete));

        // Case 3: `.updated` alone never seals a prefix into InputTranscriptComplete.
        step_tx.send(3).await.unwrap();
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputSpeechStarted));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputTranscriptSnapshot(ref t) if t == "Set a"));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputTranscriptSnapshot(ref t) if t == "Set a timer"));
        assert!(matches!(next_ev(&session).await, VoiceEvent::ToolCall { ref call_id, .. } if call_id == "fc_t3"));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputSpeechEnded));
        assert!(session.next_event(Duration::from_millis(300)).await.is_err());

        session.close().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn grok_local_interrupt_during_tool_response_create_rtt_retires_stale_followup_without_swallowing_next_turn() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut ws = accept_grok_loopback(listener).await;
            let stale_audio = BASE64_STANDARD.encode([9u8, 8, 7, 6]);
            let fresh_audio = BASE64_STANDARD.encode([1u8, 2, 3, 4]);

            // Scenario 1 (with IDs): clock tool -> response.create -> interrupt() in RTT ->
            // late r_clock_stale created/caption/audio/cancelled done dropped before Turn 2.
            send_grok_frames(&mut ws, &[
                json!({"type": "input_audio_buffer.speech_started", "item_id": "u1"}),
                json!({"type": "input_audio_buffer.speech_stopped", "item_id": "u1"}),
                json!({"type": "conversation.item.input_audio_transcription.completed", "item_id": "u1", "transcript": "What time is it?"}),
                json!({"type": "response.created", "response": {"id": "r_clock_tool"}}),
                json!({"type": "response.function_call_arguments.done", "response_id": "r_clock_tool", "call_id": "fc_clock_1", "name": "clock", "arguments": "{}"}),
                json!({"type": "response.done", "response": {"id": "r_clock_tool", "status": "completed", "output": [{"type": "function_call", "call_id": "fc_clock_1", "name": "clock"}]}}),
            ]).await;
            expect_client_types(&mut ws, &["conversation.item.create", "response.create", "response.cancel"]).await;
            send_grok_frames(&mut ws, &[
                json!({"type": "response.created", "response": {"id": "r_clock_stale"}}),
                json!({"type": "response.output_audio_transcript.delta", "response_id": "r_clock_stale", "delta": "It is 11:26."}),
                json!({"type": "response.output_audio.delta", "response_id": "r_clock_stale", "delta": stale_audio}),
                json!({"type": "response.done", "response": {"id": "r_clock_stale", "status": "cancelled"}}),
                json!({"type": "input_audio_buffer.speech_started", "item_id": "u2"}),
                json!({"type": "input_audio_buffer.speech_stopped", "item_id": "u2"}),
                json!({"type": "conversation.item.input_audio_transcription.completed", "item_id": "u2", "transcript": "Turn on kitchen lights"}),
                json!({"type": "response.created", "response": {"id": "r_turn2"}}),
                json!({"type": "response.output_audio_transcript.delta", "response_id": "r_turn2", "delta": "Kitchen lights are on."}),
                json!({"type": "response.output_audio.delta", "response_id": "r_turn2", "delta": fresh_audio}),
                json!({"type": "response.done", "response": {"id": "r_turn2", "status": "completed", "output": [{"type": "message"}]}}),
                // Tool call setting up Scenario 2 (missing IDs + delayed cancelled done).
                json!({"type": "input_audio_buffer.speech_started"}),
                json!({"type": "input_audio_buffer.speech_stopped"}),
                json!({"type": "conversation.item.input_audio_transcription.completed", "transcript": "Check clock again"}),
                json!({"type": "response.created"}),
                json!({"type": "response.function_call_arguments.done", "call_id": "fc_clock_2", "name": "clock", "arguments": "{}"}),
                json!({"type": "response.done", "response": {"status": "completed", "output": [{"type": "function_call", "call_id": "fc_clock_2", "name": "clock"}]}}),
            ]).await;

            // Scenario 2 (missing IDs): delayed anonymous cancelled done arrives AFTER Turn 3 created.
            expect_client_types(&mut ws, &["conversation.item.create", "response.create", "response.cancel"]).await;
            send_grok_frames(&mut ws, &[
                json!({"type": "response.created"}),
                json!({"type": "response.output_audio_transcript.delta", "delta": "Stale anonymous clock"}),
                json!({"type": "response.output_audio.delta", "delta": stale_audio}),
                json!({"type": "input_audio_buffer.speech_started"}),
                json!({"type": "input_audio_buffer.speech_stopped"}),
                json!({"type": "conversation.item.input_audio_transcription.completed", "transcript": "Play a duck"}),
                json!({"type": "response.created"}),
                json!({"type": "response.done", "response": {"status": "cancelled"}}),
                json!({"type": "response.output_audio_transcript.delta", "delta": "Here is a duck."}),
                json!({"type": "response.done", "response": {"status": "completed", "output": [{"type": "message"}]}}),
                // Tool call setting up Scenario 3 (interrupted create never produces response.created).
                json!({"type": "input_audio_buffer.speech_started", "item_id": "u4"}),
                json!({"type": "input_audio_buffer.speech_stopped", "item_id": "u4"}),
                json!({"type": "conversation.item.input_audio_transcription.completed", "item_id": "u4", "transcript": "Check clock third time"}),
                json!({"type": "response.created", "response": {"id": "r_clock_3"}}),
                json!({"type": "response.function_call_arguments.done", "response_id": "r_clock_3", "call_id": "fc_clock_3", "name": "clock", "arguments": "{}"}),
                json!({"type": "response.done", "response": {"id": "r_clock_3", "status": "completed", "output": [{"type": "function_call", "call_id": "fc_clock_3", "name": "clock"}]}}),
            ]).await;

            // Scenario 3: server cancels before response.created; Turn 5 must not be swallowed.
            expect_client_types(&mut ws, &["conversation.item.create", "response.create", "response.cancel"]).await;
            send_grok_frames(&mut ws, &[
                json!({"type": "error", "error": {"code": "response_cancel_not_active", "message": "Cancellation failed: no active response found"}}),
                json!({"type": "input_audio_buffer.speech_started", "item_id": "u5"}),
                json!({"type": "input_audio_buffer.speech_stopped", "item_id": "u5"}),
                json!({"type": "conversation.item.input_audio_transcription.completed", "item_id": "u5", "transcript": "How is the weather?"}),
                json!({"type": "response.created"}),
                json!({"type": "response.output_audio_transcript.delta", "delta": "Sunny 24 degrees."}),
                json!({"type": "response.done", "response": {"status": "completed", "output": [{"type": "message"}]}}),
            ]).await;
            let _ = ws.next().await;
        });

        let session = connect_grok_loopback(addr).await;

        // Scenario 1
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputSpeechStarted));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputSpeechEnded));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputTranscript(ref t) if t == "What time is it?"));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputTranscriptComplete(Some(ref t)) if t == "What time is it?"));
        assert!(matches!(next_ev(&session).await, VoiceEvent::ToolCall { ref call_id, ref name, .. } if call_id == "fc_clock_1" && name == "clock"));
        session.send_tool_response_batch(vec![("fc_clock_1".into(), "clock".into(), json!({"time_24h": "11:26"}))]).await.unwrap();
        session.interrupt().await.unwrap();

        assert!(matches!(next_ev(&session).await, VoiceEvent::InputSpeechStarted));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputSpeechEnded));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputTranscript(ref t) if t == "Turn on kitchen lights"));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputTranscriptComplete(Some(ref t)) if t == "Turn on kitchen lights"));
        assert!(matches!(next_ev(&session).await, VoiceEvent::OutputTranscript(ref t) if t == "Kitchen lights are on."));
        assert!(matches!(next_ev(&session).await, VoiceEvent::AudioPcm24k(ref b) if b == &[1u8, 2, 3, 4]));
        assert!(matches!(next_ev(&session).await, VoiceEvent::TurnComplete));

        // Scenario 2
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputSpeechStarted));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputSpeechEnded));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputTranscript(ref t) if t == "Check clock again"));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputTranscriptComplete(Some(ref t)) if t == "Check clock again"));
        assert!(matches!(next_ev(&session).await, VoiceEvent::ToolCall { ref call_id, .. } if call_id == "fc_clock_2"));
        session.send_tool_response_batch(vec![("fc_clock_2".into(), "clock".into(), json!({"time_24h": "11:27"}))]).await.unwrap();
        session.interrupt().await.unwrap();

        assert!(matches!(next_ev(&session).await, VoiceEvent::InputSpeechStarted));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputSpeechEnded));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputTranscript(ref t) if t == "Play a duck"));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputTranscriptComplete(Some(ref t)) if t == "Play a duck"));
        assert!(matches!(next_ev(&session).await, VoiceEvent::OutputTranscript(ref t) if t == "Here is a duck."));
        assert!(matches!(next_ev(&session).await, VoiceEvent::TurnComplete));

        // Scenario 3
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputSpeechStarted));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputSpeechEnded));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputTranscript(ref t) if t == "Check clock third time"));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputTranscriptComplete(Some(ref t)) if t == "Check clock third time"));
        assert!(matches!(next_ev(&session).await, VoiceEvent::ToolCall { ref call_id, .. } if call_id == "fc_clock_3"));
        session.send_tool_response_batch(vec![("fc_clock_3".into(), "clock".into(), json!({"time_24h": "11:28"}))]).await.unwrap();
        session.interrupt().await.unwrap();

        assert!(matches!(next_ev(&session).await, VoiceEvent::InputSpeechStarted));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputSpeechEnded));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputTranscript(ref t) if t == "How is the weather?"));
        assert!(matches!(next_ev(&session).await, VoiceEvent::InputTranscriptComplete(Some(ref t)) if t == "How is the weather?"));
        assert!(matches!(next_ev(&session).await, VoiceEvent::OutputTranscript(ref t) if t == "Sunny 24 degrees."));
        assert!(matches!(next_ev(&session).await, VoiceEvent::TurnComplete));

        session.close().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn grok_late_local_barge_in_keeps_the_follow_up_item_the_server_already_opened() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut ws = accept_grok_loopback(listener).await;
            let audio = BASE64_STANDARD.encode([1u8, 2, 3, 4]);
            send_grok_frames(&mut ws, &[
                json!({"type": "input_audio_buffer.speech_started", "item_id": "b1"}),
                json!({"type": "conversation.item.input_audio_transcription.completed", "item_id": "b1", "transcript": "Set a pasta timer"}),
                json!({"type": "input_audio_buffer.speech_stopped", "item_id": "b1"}),
                json!({"type": "input_audio_buffer.committed", "item_id": "b1"}),
                json!({"type": "response.created", "response": {"id": "r_b1"}}),
                json!({"type": "response.output_audio.delta", "response_id": "r_b1", "delta": audio}),
                // Server VAD opens the follow-up before the device confirms its local barge-in.
                json!({"type": "input_audio_buffer.speech_started", "item_id": "b2"}),
            ]).await;
            expect_client_types(&mut ws, &["response.cancel"]).await;
            send_grok_frames(&mut ws, &[
                json!({"type": "response.done", "response": {"id": "r_b1", "status": "cancelled"}}),
                json!({"type": "conversation.item.input_audio_transcription.completed", "item_id": "b1", "transcript": "Stale revision of the first turn"}),
                json!({"type": "conversation.item.input_audio_transcription.completed", "item_id": "b2", "transcript": "Make it eight minutes"}),
                json!({"type": "input_audio_buffer.speech_stopped", "item_id": "b2"}),
                json!({"type": "input_audio_buffer.committed", "item_id": "b2", "previous_item_id": "b1"}),
                json!({"type": "response.created", "response": {"id": "r_b2"}}),
                json!({"type": "response.output_audio.delta", "response_id": "r_b2", "delta": audio}),
                json!({"type": "response.done", "response": {"id": "r_b2", "status": "completed", "output": [{"type": "message"}]}}),
            ]).await;
            let _ = ws.next().await;
        });

        let session = connect_grok_loopback(addr).await;
        assert!(matches!(
            next_ev(&session).await,
            VoiceEvent::InputSpeechStarted
        ));
        assert!(
            matches!(next_ev(&session).await, VoiceEvent::InputTranscriptSnapshot(ref t) if t == "Set a pasta timer")
        );
        assert!(matches!(
            next_ev(&session).await,
            VoiceEvent::InputSpeechEnded
        ));
        assert!(
            matches!(next_ev(&session).await, VoiceEvent::InputTranscriptComplete(Some(ref t)) if t == "Set a pasta timer")
        );
        assert!(matches!(
            next_ev(&session).await,
            VoiceEvent::AudioPcm24k(_)
        ));
        assert!(matches!(next_ev(&session).await, VoiceEvent::Interrupted));
        // The bridge's explicit local barge-in lands after the server already opened b2.
        session.interrupt().await.unwrap();

        // The stale b1 revision stays dropped. The follow-up b2 is recognized before its reply.
        assert!(
            matches!(next_ev(&session).await, VoiceEvent::InputTranscriptSnapshot(ref t) if t == "Make it eight minutes")
        );
        assert!(matches!(
            next_ev(&session).await,
            VoiceEvent::InputSpeechEnded
        ));
        assert!(
            matches!(next_ev(&session).await, VoiceEvent::InputTranscriptComplete(Some(ref t)) if t == "Make it eight minutes")
        );
        assert!(matches!(
            next_ev(&session).await,
            VoiceEvent::AudioPcm24k(_)
        ));
        assert!(matches!(next_ev(&session).await, VoiceEvent::TurnComplete));

        session.close().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn grok_four_late_transcripts_cannot_relaunch_or_block_a_fresh_request() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut ws = accept_grok_loopback(listener).await;
            let transcript = |id: &str, words: &str| {
                json!({
                    "type": "conversation.item.input_audio_transcription.completed",
                    "item_id": id, "transcript": words
                })
            };
            // A missing provider reply and four rejected finals were observed
            // together. Exercise both a repeated ID and a different unbound ID.
            send_grok_frames(&mut ws, &[
                json!({"type":"input_audio_buffer.speech_started","item_id":"a"}),
                json!({"type":"input_audio_buffer.speech_stopped","item_id":"a"}),
                json!({"type":"input_audio_buffer.committed","item_id":"a"}),
                transcript("a", "Play a song"),
                transcript("a", "Play a song"),
                transcript("a", "Set a timer"),
                transcript("unknown", "Open a video"),
                transcript("a", "Play a song"),
                json!({"type":"input_audio_buffer.speech_started","item_id":"b"}),
                json!({"type":"input_audio_buffer.speech_stopped","item_id":"b"}),
                json!({"type":"input_audio_buffer.committed","item_id":"b","previous_item_id":"a"}),
                transcript("b", "What time is it"),
                json!({"type":"response.created","response":{"id":"fresh"}}),
                json!({"type":"response.output_audio.delta","response_id":"fresh","delta":"AAECAw=="}),
                json!({"type":"response.done","response":{"id":"fresh","status":"completed"}}),
            ]).await;
            let _ = ws.next().await;
        });
        let session = connect_grok_loopback(addr).await;
        for words in ["Play a song", "What time is it"] {
            assert!(matches!(
                next_ev(&session).await,
                VoiceEvent::InputSpeechStarted
            ));
            assert!(matches!(
                next_ev(&session).await,
                VoiceEvent::InputSpeechEnded
            ));
            assert!(
                matches!(next_ev(&session).await, VoiceEvent::InputTranscript(ref s) if s == words)
            );
            assert!(
                matches!(next_ev(&session).await, VoiceEvent::InputTranscriptComplete(Some(ref s)) if s == words)
            );
        }
        assert!(matches!(
            next_ev(&session).await,
            VoiceEvent::AudioPcm24k(_)
        ));
        assert!(matches!(next_ev(&session).await, VoiceEvent::TurnComplete));
        session.close().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn grok_silent_reply_after_endpoint_delivers_held_words_inside_recognition_budget() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut ws = accept_grok_loopback(listener).await;
            send_grok_frames(&mut ws, &[
                json!({"type": "input_audio_buffer.speech_started", "item_id": "s1"}),
                json!({"type": "conversation.item.input_audio_transcription.completed", "item_id": "s1", "transcript": "Thanks, that's all"}),
                json!({"type": "input_audio_buffer.speech_stopped", "item_id": "s1"}),
                json!({"type": "input_audio_buffer.committed", "item_id": "s1"}),
                json!({"type": "response.created", "response": {"id": "r_s1"}}),
                json!({"type": "response.done", "response": {"id": "r_s1", "status": "completed", "output": []}}),
            ]).await;
            let _ = ws.next().await;
        });

        let session = connect_grok_loopback(addr).await;
        assert!(matches!(
            next_ev(&session).await,
            VoiceEvent::InputSpeechStarted
        ));
        assert!(
            matches!(next_ev(&session).await, VoiceEvent::InputTranscriptSnapshot(ref t) if t == "Thanks, that's all")
        );
        assert!(matches!(
            next_ev(&session).await,
            VoiceEvent::InputSpeechEnded
        ));
        assert!(matches!(next_ev(&session).await, VoiceEvent::TurnComplete));
        // The bridge holds this wordless reply for only MAX_RECOGNITION_WAIT_MS.
        let reply_seen = Instant::now();
        assert!(
            matches!(next_ev(&session).await, VoiceEvent::InputTranscriptComplete(Some(ref t)) if t == "Thanks, that's all")
        );
        assert!(
            reply_seen.elapsed()
                < Duration::from_millis(crate::voice::room::MAX_RECOGNITION_WAIT_MS),
            "held words must reach the bridge before it closes the silent reply as unrecognized"
        );

        session.close().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn grok_measures_tool_buffer_wait_between_arguments_done_and_response_done() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let mut ws = accept_grok_loopback(listener).await;
            send_grok_frames(
                &mut ws,
                &[json!({"type": "input_audio_buffer.speech_started", "item_id": "s_buf"})],
            )
            .await;
            let _ = ready_rx.await;
            send_grok_frames(
                &mut ws,
                &[
                    json!({"type": "response.created", "response": {"id": "r_buf"}}),
                    json!({
                        "type": "response.function_call_arguments.done",
                        "response_id": "r_buf",
                        "call_id": "fc_buf_1",
                        "name": "sounds",
                        "arguments": "{\"subject\":\"cow\"}"
                    }),
                ],
            )
            .await;
            tokio::time::sleep(Duration::from_millis(80)).await;
            send_grok_frames(
                &mut ws,
                &[json!({
                    "type": "response.done",
                    "response": {"id": "r_buf", "status": "completed", "output": [{"type": "function_call", "call_id": "fc_buf_1"}]}
                })],
            )
            .await;
            let _ = ws.next().await;
        });

        let session = connect_grok_loopback(addr).await;
        assert!(matches!(
            next_ev(&session).await,
            VoiceEvent::InputSpeechStarted
        ));
        let _ = ready_tx.send(());
        let ev = next_ev(&session).await;
        assert!(matches!(ev, VoiceEvent::ToolCall { ref call_id, .. } if call_id == "fc_buf_1"));
        let wait_ms = session
            .take_tool_buffer_wait_ms()
            .expect("buffered tool call must report wire-to-flush buffer wait");
        assert!(
            wait_ms >= 50 && wait_ms < 2_000,
            "expected ~80ms buffer wait, got {wait_ms}ms"
        );
        // Draining clears the measurement for the next turn.
        assert_eq!(session.take_tool_buffer_wait_ms(), None);

        session.close().await.unwrap();
        server.await.unwrap();
    }

    #[test]
    fn client_secret_cache_enforces_single_use_ttl_token_hash_and_inflight_dedup() {
        let mut cache = ClientSecretCacheState::default();
        let base = "https://api.x.ai/v1";
        let hash_a = token_sha256("token-a");
        let hash_b = token_sha256("token-b");
        let now = Instant::now();

        // Deduplicated in-flight guard blocks concurrent refills.
        let gen1 = cache.try_start_refill().expect("first refill allowed");
        assert!(cache.try_start_refill().is_none(), "concurrent refill must dedup");
        cache.finish_refill(
            gen1,
            Some(CachedClientSecret {
                api_base: base.into(),
                token_hash: hash_a,
                secret: "sec-1".into(),
                expires_at: now + Duration::from_secs(CLIENT_SECRET_TTL_SECS),
            }),
        );

        // Token-hash mismatch invalidates and drops the slot.
        assert_eq!(cache.take_fresh(base, hash_b, now), None);
        assert_eq!(cache.take_fresh(base, hash_a, now), None);

        // Fresh single-use take returns the secret once, then empties the slot.
        let gen2 = cache.try_start_refill().unwrap();
        cache.finish_refill(
            gen2,
            Some(CachedClientSecret {
                api_base: base.into(),
                token_hash: hash_a,
                secret: "sec-2".into(),
                expires_at: now + Duration::from_secs(CLIENT_SECRET_TTL_SECS),
            }),
        );
        assert_eq!(
            cache.take_fresh(base, hash_a, now + Duration::from_secs(200)).as_deref(),
            Some("sec-2")
        );
        assert_eq!(
            cache.take_fresh(base, hash_a, now + Duration::from_secs(201)),
            None,
            "cached secret must be single-use"
        );

        // TTL expiry (< 45 s remaining) is treated as stale.
        let gen3 = cache.try_start_refill().unwrap();
        let expiring_val = ["ephemeral", "expiring"].join("-");
        cache.finish_refill(
            gen3,
            Some(CachedClientSecret {
                api_base: base.into(),
                token_hash: hash_a,
                secret: expiring_val,
                expires_at: now + Duration::from_secs(CLIENT_SECRET_TTL_SECS),
            }),
        );
        assert_eq!(
            cache.take_fresh(base, hash_a, now + Duration::from_secs(CLIENT_SECRET_TTL_SECS - 44)),
            None
        );

        // clear() bumps generation so an in-flight refill cannot repopulate stale creds.
        let gen4 = cache.try_start_refill().unwrap();
        let stale_val = ["ephemeral", "stale"].join("-");
        cache.clear();
        cache.finish_refill(
            gen4,
            Some(CachedClientSecret {
                api_base: base.into(),
                token_hash: hash_a,
                secret: stale_val,
                expires_at: now + Duration::from_secs(CLIENT_SECRET_TTL_SECS),
            }),
        );
        assert_eq!(cache.take_fresh(base, hash_a, now), None);
    }

    /// The client-secret cache is process-wide, so tests that connect from a state dir take turns.
    static STATE_DIR_CONNECTS: Mutex<()> = Mutex::const_new(());

    /// Mints a secret for every POST and acknowledges every `session.update`. Returns the API base
    /// and the text frames each connection received, in the order the connections were opened.
    async fn standby_loopback() -> (String, Arc<std::sync::Mutex<Vec<Vec<String>>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let sessions: Arc<std::sync::Mutex<Vec<Vec<String>>>> = Default::default();
        let log = Arc::clone(&sessions);
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let log = Arc::clone(&log);
                tokio::spawn(async move {
                    let mut prefix = [0u8; 4];
                    if tcp.peek(&mut prefix).await.is_err() {
                        return;
                    }
                    if &prefix == b"POST" {
                        let (mut request, mut chunk) = (Vec::new(), [0u8; 1024]);
                        while !request.ends_with(b"}}") {
                            match tcp.read(&mut chunk).await {
                                Ok(n) if n > 0 => request.extend_from_slice(&chunk[..n]),
                                _ => return,
                            }
                        }
                        let body = r#"{"value":"loopback-secret"}"#;
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = tcp.write_all(reply.as_bytes()).await;
                        return;
                    }
                    let Ok(mut ws) = accept_hdr_async(tcp, |req: &Request, mut resp: Response| {
                        if let Some(proto) = req.headers().get("sec-websocket-protocol") {
                            resp.headers_mut()
                                .insert("sec-websocket-protocol", proto.clone());
                        }
                        Ok(resp)
                    })
                    .await
                    else {
                        return;
                    };
                    let index = {
                        let mut log = log.lock().unwrap();
                        log.push(Vec::new());
                        log.len() - 1
                    };
                    while let Some(Ok(frame)) = ws.next().await {
                        if let Message::Text(text) = frame {
                            let update = text.contains("session.update");
                            log.lock().unwrap()[index].push(text.to_string());
                            if update {
                                let ack = json!({"type": "session.updated"}).to_string();
                                let _ = ws.send(Message::Text(ack.into())).await;
                            }
                        }
                    }
                });
            }
        });
        (base, sessions)
    }

    fn standby_sign_in(access: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        crate::xai_auth::save_xai_tokens(
            dir.path(),
            &crate::xai_auth::XaiOAuthTokens {
                access_token: access.into(),
                refresh_token: None,
                expires_at: Some(u64::MAX / 4),
                token_endpoint: None,
                owner_unit_id: None,
            },
        )
        .unwrap();
        dir
    }

    async fn standby_connect(
        state: &tempfile::TempDir,
        base: &str,
        slot: Option<&GrokStandby>,
        instructions: &str,
    ) -> GrokRealtimeVoiceSession {
        GrokRealtimeVoiceSession::connect_from_state_dir(
            state.path(),
            VoiceSessionConfig {
                model: DEFAULT_XAI_LIVE_MODEL.into(),
                system_instruction: instructions.into(),
                voice: "rex".into(),
                tools: vec![],
                manual_vad: false,
            },
            XaiVoiceConnectOptions {
                api_base_url: base.into(),
                standby: slot.cloned(),
                ..Default::default()
            },
        )
        .await
        .unwrap()
    }

    async fn standby_ready(slot: &GrokStandby) -> bool {
        for _ in 0..300 {
            if slot.0.lock().unwrap().ready.is_some() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    #[tokio::test]
    async fn the_next_wake_takes_the_ready_connection_and_sends_its_own_instructions_first() {
        let _turn = STATE_DIR_CONNECTS.lock().await;
        let (base, sessions) = standby_loopback().await;
        let state = standby_sign_in("synthetic-standby-a");
        let slot = GrokStandby::default();
        let first = standby_connect(&state, &base, Some(&slot), "It is Monday.").await;
        assert!(slot.0.lock().unwrap().ready.is_none(), "nothing idles during a conversation");
        first.close().await.unwrap();
        assert!(standby_ready(&slot).await);
        assert_eq!(sessions.lock().unwrap().len(), 2);

        let second = standby_connect(&state, &base, Some(&slot), "It is Tuesday.").await;
        assert!(matches!(
            second.next_event(Duration::from_secs(1)).await,
            Ok(Some(VoiceEvent::SessionReady))
        ));
        second.send_pcm16_16k(&[1u8; 2_560]).await.unwrap();
        second.flush_pcm_uplink().await.unwrap();
        for _ in 0..100 {
            if sessions.lock().unwrap()[1].len() > 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let seen = sessions.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "the wake opened no new connection");
        assert!(seen[1][0].contains("It is Monday."));
        assert!(seen[1][1].contains("It is Tuesday.") && !seen[1][1].contains("Monday"));
        assert!(
            seen[1][..2].iter().all(|frame| !frame.contains("input_audio_buffer")),
            "no microphone audio reached the idle connection"
        );
        assert!(seen[1][2].contains("input_audio_buffer.append"));
    }

    #[tokio::test]
    async fn a_standby_is_never_shared_across_sign_ins_and_never_kept_unasked() {
        let _turn = STATE_DIR_CONNECTS.lock().await;
        let (base, sessions) = standby_loopback().await;
        let slot = GrokStandby::default();
        let state = standby_sign_in("synthetic-standby-b");
        let first = standby_connect(&state, &base, Some(&slot), "Home.").await;
        first.close().await.unwrap();
        assert!(standby_ready(&slot).await);
        let other = standby_sign_in("synthetic-standby-c");
        let _second = standby_connect(&other, &base, Some(&slot), "Home.").await;
        assert_eq!(sessions.lock().unwrap().len(), 3, "a different sign-in reconnects");
        assert!(slot.0.lock().unwrap().ready.is_none());

        let (plain_base, plain) = standby_loopback().await;
        let session = standby_connect(&state, &plain_base, None, "Home.").await;
        session.close().await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(plain.lock().unwrap().len(), 1, "a replay leaves nothing behind");
    }

    #[tokio::test]
    async fn a_dead_standby_falls_back_to_a_new_connection() {
        let _turn = STATE_DIR_CONNECTS.lock().await;
        let (base, sessions) = standby_loopback().await;
        let state = standby_sign_in("synthetic-standby-d");
        let slot = GrokStandby::default();
        let first = standby_connect(&state, &base, Some(&slot), "Home.").await;
        first.close().await.unwrap();
        assert!(standby_ready(&slot).await);
        // The peer went away while the display was idle: nobody answers the take request.
        let (gone, _) = oneshot::channel();
        slot.0.lock().unwrap().ready.as_mut().unwrap().take = gone;
        let second = standby_connect(&state, &base, Some(&slot), "Home.").await;
        assert!(matches!(
            second.next_event(Duration::from_secs(1)).await,
            Ok(Some(VoiceEvent::SessionReady))
        ));
        assert_eq!(sessions.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn disconnecting_xai_prevents_standby_reconnect_and_closes_idle_socket() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _turn = STATE_DIR_CONNECTS.lock().await;
        clear_cached_xai_client_secret();

        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let mint_calls = Arc::new(AtomicUsize::new(0));
        let ws_opens = Arc::new(AtomicUsize::new(0));
        let ws_closes = Arc::new(AtomicUsize::new(0));
        let (mint_c, ws_c, close_c) = (
            Arc::clone(&mint_calls),
            Arc::clone(&ws_opens),
            Arc::clone(&ws_closes),
        );
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let (mint_c, ws_c, close_c) = (
                    Arc::clone(&mint_c),
                    Arc::clone(&ws_c),
                    Arc::clone(&close_c),
                );
                tokio::spawn(async move {
                    let mut prefix = [0u8; 4];
                    if tcp.peek(&mut prefix).await.is_err() {
                        return;
                    }
                    if &prefix == b"POST" {
                        mint_c.fetch_add(1, Ordering::SeqCst);
                        let (mut req, mut buf) = (Vec::new(), [0u8; 1024]);
                        while !req.ends_with(b"}}") {
                            match tcp.read(&mut buf).await {
                                Ok(n) if n > 0 => req.extend_from_slice(&buf[..n]),
                                _ => return,
                            }
                        }
                        let body = r#"{"value":"loopback-secret"}"#;
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = tcp.write_all(reply.as_bytes()).await;
                        return;
                    }
                    let Ok(mut ws) = accept_hdr_async(tcp, |req: &Request, mut resp: Response| {
                        if let Some(proto) = req.headers().get("sec-websocket-protocol") {
                            resp.headers_mut()
                                .insert("sec-websocket-protocol", proto.clone());
                        }
                        Ok(resp)
                    })
                    .await
                    else {
                        return;
                    };
                    ws_c.fetch_add(1, Ordering::SeqCst);
                    while let Some(Ok(frame)) = ws.next().await {
                        match frame {
                            Message::Text(text) if text.contains("session.update") => {
                                let ack = json!({"type": "session.updated"}).to_string();
                                let _ = ws.send(Message::Text(ack.into())).await;
                            }
                            Message::Close(_) => break,
                            _ => {}
                        }
                    }
                    close_c.fetch_add(1, Ordering::SeqCst);
                });
            }
        });

        let state = standby_sign_in("synthetic-standby-signout");
        let slot = GrokStandby::default();
        let active = standby_connect(&state, &base, Some(&slot), "Home.").await;
        // Wait briefly for the initial background refill triggered on connect to finish.
        tokio::time::sleep(Duration::from_millis(120)).await;

        // Disconnect xAI while the conversation is active, then close it.
        crate::ai_auth_store::disconnect_provider_credential(
            state.path(),
            "xai_oauth",
            Some("unit-test"),
        )
        .unwrap();
        let mints_before_close = mint_calls.load(Ordering::SeqCst);
        let ws_before_close = ws_opens.load(Ordering::SeqCst);
        active.close().await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            mint_calls.load(Ordering::SeqCst),
            mints_before_close,
            "closing after sign-out must not mint or refill client secrets"
        );
        assert_eq!(
            ws_opens.load(Ordering::SeqCst),
            ws_before_close,
            "closing after sign-out must not open a standby WebSocket"
        );
        assert!(slot.0.lock().unwrap().ready.is_none());

        // Sign back in, allow standby to become ready, then disconnect -> idle socket closes immediately.
        let state2 = standby_sign_in("synthetic-standby-signout-2");
        let second = standby_connect(&state2, &base, Some(&slot), "Home.").await;
        second.close().await.unwrap();
        assert!(standby_ready(&slot).await);
        let closes_before = ws_closes.load(Ordering::SeqCst);
        crate::ai_auth_store::disconnect_provider_credential(
            state2.path(),
            "xai_oauth",
            Some("unit-test"),
        )
        .unwrap();
        for _ in 0..100 {
            if ws_closes.load(Ordering::SeqCst) > closes_before {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            ws_closes.load(Ordering::SeqCst) > closes_before,
            "disconnecting xAI must close an already-idle standby WebSocket promptly"
        );

        // Case 3: disconnect while standby preparation is stalled mid-flight (waiting on mint)
        // must cancel preparation immediately so no WebSocket auth handshake is ever opened.
        clear_cached_xai_client_secret();
        let gated_listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let gated_base = format!("http://{}/v1", gated_listener.local_addr().unwrap());
        let stall_mint = Arc::new(AtomicBool::new(false));
        let mint_stalled = Arc::new(tokio::sync::Notify::new());
        let release_mint = Arc::new(tokio::sync::Notify::new());
        let gated_ws_opens = Arc::new(AtomicUsize::new(0));
        let (stall_flag, stalled_n, release_n, gated_ws_c) = (
            Arc::clone(&stall_mint),
            Arc::clone(&mint_stalled),
            Arc::clone(&release_mint),
            Arc::clone(&gated_ws_opens),
        );
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = gated_listener.accept().await {
                let (stall_flag, stalled_n, release_n, gated_ws_c) = (
                    Arc::clone(&stall_flag),
                    Arc::clone(&stalled_n),
                    Arc::clone(&release_n),
                    Arc::clone(&gated_ws_c),
                );
                tokio::spawn(async move {
                    let mut prefix = [0u8; 4];
                    if tcp.peek(&mut prefix).await.is_err() {
                        return;
                    }
                    if &prefix == b"POST" {
                        let (mut req, mut buf) = (Vec::new(), [0u8; 1024]);
                        while !req.ends_with(b"}}") {
                            match tcp.read(&mut buf).await {
                                Ok(n) if n > 0 => req.extend_from_slice(&buf[..n]),
                                _ => return,
                            }
                        }
                        if stall_flag.load(Ordering::Acquire) {
                            stalled_n.notify_one();
                            release_n.notified().await;
                        }
                        let body = r#"{"value":"loopback-secret"}"#;
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = tcp.write_all(reply.as_bytes()).await;
                        return;
                    }
                    let Ok(mut ws) = accept_hdr_async(tcp, |req: &Request, mut resp: Response| {
                        if let Some(proto) = req.headers().get("sec-websocket-protocol") {
                            resp.headers_mut()
                                .insert("sec-websocket-protocol", proto.clone());
                        }
                        Ok(resp)
                    })
                    .await
                    else {
                        return;
                    };
                    gated_ws_c.fetch_add(1, Ordering::SeqCst);
                    while let Some(Ok(frame)) = ws.next().await {
                        if let Message::Text(text) = frame
                            && text.contains("session.update")
                        {
                            let ack = json!({"type": "session.updated"}).to_string();
                            let _ = ws.send(Message::Text(ack.into())).await;
                        }
                    }
                });
            }
        });
        let state3 = standby_sign_in("synthetic-standby-inflight");
        let slot3 = GrokStandby::default();
        let third = standby_connect(&state3, &gated_base, Some(&slot3), "Home.").await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        // Consume any cached secret so standby preparation must mint and stall in-flight.
        clear_cached_xai_client_secret_cache_only();
        stall_mint.store(true, Ordering::Release);
        let ws_before = gated_ws_opens.load(Ordering::SeqCst);
        third.close().await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), mint_stalled.notified())
            .await
            .expect("standby mint should have started and stalled");
        crate::ai_auth_store::disconnect_provider_credential(
            state3.path(),
            "xai_oauth",
            Some("unit-test"),
        )
        .unwrap();
        release_mint.notify_waiters();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            gated_ws_opens.load(Ordering::SeqCst),
            ws_before,
            "disconnecting mid-flight must cancel standby preparation before WebSocket auth"
        );
        assert!(slot3.0.lock().unwrap().ready.is_none());
    }

    #[tokio::test]
    async fn standby_closes_dead_socket_with_ping_timeout_and_keeps_healthy_socket_alive_until_taken_or_ttl() {
        assert_eq!(STANDBY_TTL, Duration::from_secs(180));
        assert_eq!(STANDBY_PING_INTERVAL, Duration::from_secs(30));

        // Use a test-local auth epoch watch so parallel tests calling
        // `clear_cached_xai_client_secret()` cannot race this standby liveness test.
        let (auth_tx, auth_rx) = tokio::sync::watch::channel(0u64);
        let auth_epoch = 0u64;

        // 1. Dead/half-open socket (accepts WS handshake, then never answers pings or sends frames):
        //    must close cleanly with reason `"ping_timeout"` well before TTL.
        let dead_listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        let release_dead = Arc::new(tokio::sync::Notify::new());
        let release_dead_srv = Arc::clone(&release_dead);
        let dead_srv = tokio::spawn(async move {
            let (tcp, _) = dead_listener.accept().await.unwrap();
            let _ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            // Deliberately never poll or write so no Pong or server frame ever arrives.
            release_dead_srv.notified().await;
        });

        let (dead_ws, _) = tokio_tungstenite::connect_async(format!("ws://{dead_addr}"))
            .await
            .unwrap();
        let (_take_tx, take_rx) = oneshot::channel();
        let dead_started = Instant::now();
        let dead_reason = hold_grok_standby_with_auth_watch(
            dead_ws,
            take_rx,
            Duration::from_secs(5),
            Duration::from_millis(40),
            auth_epoch,
            auth_rx.clone(),
        )
        .await;
        assert_eq!(dead_reason, "ping_timeout");
        assert!(
            dead_started.elapsed() < Duration::from_secs(2),
            "dead socket must close on missed pong before 5 s TTL"
        );
        release_dead.notify_one();
        dead_srv.await.unwrap();

        // 2. Healthy socket answering Ping with Pong survives multiple ping intervals until taken.
        let healthy_listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let healthy_addr = healthy_listener.local_addr().unwrap();
        let pings_seen = Arc::new(AtomicUsize::new(0));
        let pings_srv = Arc::clone(&pings_seen);
        let healthy_srv = tokio::spawn(async move {
            while let Ok((tcp, _)) = healthy_listener.accept().await {
                let pings = Arc::clone(&pings_srv);
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    while let Some(Ok(frame)) = ws.next().await {
                        match frame {
                            Message::Ping(_) => {
                                pings.fetch_add(1, Ordering::SeqCst);
                                if ws.flush().await.is_err() {
                                    break;
                                }
                            }
                            Message::Close(_) => break,
                            _ => {}
                        }
                    }
                });
            }
        });

        let (ws_taken, _) = tokio_tungstenite::connect_async(format!("ws://{healthy_addr}"))
            .await
            .unwrap();
        let (take_tx, take_rx) = oneshot::channel();
        let hold_task = tokio::spawn(hold_grok_standby_with_auth_watch(
            ws_taken,
            take_rx,
            Duration::from_secs(5),
            Duration::from_millis(30),
            auth_epoch,
            auth_rx.clone(),
        ));
        let wait_pings = Instant::now() + Duration::from_secs(2);
        while pings_seen.load(Ordering::SeqCst) < 3 && Instant::now() < wait_pings {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            pings_seen.load(Ordering::SeqCst) >= 3,
            "expected healthy standby to exchange >= 3 ping/pongs before take"
        );
        let (reply_tx, reply_rx) = oneshot::channel();
        take_tx.send(reply_tx).unwrap();
        let mut reclaimed_ws = tokio::time::timeout(Duration::from_secs(1), reply_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(hold_task.await.unwrap(), "taken");
        let _ = reclaimed_ws.close(None).await;

        // 3. Healthy socket answering Ping with Pong survives until TTL and closes with `"ttl"`.
        let pings_before_ttl = pings_seen.load(Ordering::SeqCst);
        let (ws_ttl, _) = tokio_tungstenite::connect_async(format!("ws://{healthy_addr}"))
            .await
            .unwrap();
        let (_take_tx2, take_rx2) = oneshot::channel();
        let ttl_reason = hold_grok_standby_with_auth_watch(
            ws_ttl,
            take_rx2,
            Duration::from_millis(140),
            Duration::from_millis(30),
            auth_epoch,
            auth_rx,
        )
        .await;
        assert_eq!(ttl_reason, "ttl");
        assert!(
            pings_seen.load(Ordering::SeqCst) >= pings_before_ttl + 2,
            "healthy standby should have survived multiple ping/pong cycles until TTL"
        );
        drop(auth_tx);
        healthy_srv.abort();
    }

    #[tokio::test]
    async fn connect_from_state_dir_uses_preminted_cache_background_refill_and_401_single_retry() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        let _turn = STATE_DIR_CONNECTS.lock().await;
        clear_cached_xai_client_secret();

        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let mint_calls = Arc::new(AtomicUsize::new(0));
        let ws_secrets_seen: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let reject_secret: Arc<std::sync::Mutex<Option<String>>> =
            Arc::new(std::sync::Mutex::new(None));
        let reject_all_ws = Arc::new(AtomicBool::new(false));

        let mint_srv = Arc::clone(&mint_calls);
        let ws_seen_srv = Arc::clone(&ws_secrets_seen);
        let reject_srv = Arc::clone(&reject_secret);
        let reject_all_srv = Arc::clone(&reject_all_ws);

        let server = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let mint_c = Arc::clone(&mint_srv);
                let ws_seen = Arc::clone(&ws_seen_srv);
                let rej_s = Arc::clone(&reject_srv);
                let rej_all = Arc::clone(&reject_all_srv);
                tokio::spawn(async move {
                    let mut prefix = [0u8; 4];
                    if tcp.peek(&mut prefix).await.is_err() {
                        return;
                    }
                    if &prefix == b"POST" {
                        let mut reader = BufReader::new(tcp);
                        loop {
                            let mut request_line = String::new();
                            let Ok(n) = reader.read_line(&mut request_line).await else {
                                break;
                            };
                            if n == 0 {
                                break;
                            }
                            let mut content_len = 0usize;
                            loop {
                                let mut line = String::new();
                                let Ok(m) = reader.read_line(&mut line).await else {
                                    return;
                                };
                                if m == 0 || line.trim().is_empty() {
                                    break;
                                }
                                if let Some((k, v)) = line.split_once(':')
                                    && k.eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                            let mut body = vec![0u8; content_len];
                            if content_len > 0 && reader.read_exact(&mut body).await.is_err() {
                                break;
                            }
                            let idx = mint_c.fetch_add(1, Ordering::SeqCst) + 1;
                            let resp_body = json!({"value": format!("secret-{idx}")}).to_string();
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{resp_body}",
                                resp_body.len()
                            );
                            if reader.get_mut().write_all(resp.as_bytes()).await.is_err() {
                                break;
                            }
                        }
                    } else {
                        let seen_proto: Arc<std::sync::Mutex<String>> =
                            Arc::new(std::sync::Mutex::new(String::new()));
                        let seen_proto_cb = Arc::clone(&seen_proto);
                        let rej_s_cb = Arc::clone(&rej_s);
                        let rej_all_cb = Arc::clone(&rej_all);
                        let ws_res = accept_hdr_async(tcp, move |req: &Request, mut resp: Response| {
                            let proto = req
                                .headers()
                                .get("sec-websocket-protocol")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_string();
                            let secret_val = proto
                                .strip_prefix("xai-client-secret.")
                                .unwrap_or(&proto)
                                .to_string();
                            *seen_proto_cb.lock().unwrap() = secret_val.clone();
                            let should_reject = rej_all_cb.load(Ordering::Acquire)
                                || rej_s_cb.lock().unwrap().as_deref() == Some(secret_val.as_str());
                            if should_reject {
                                let err_resp = tokio_tungstenite::tungstenite::http::Response::builder()
                                    .status(401)
                                    .body(Some("unauthorized secret".into()))
                                    .unwrap();
                                return Err(err_resp);
                            }
                            resp.headers_mut().insert(
                                "sec-websocket-protocol",
                                HeaderValue::from_str(&proto).unwrap(),
                            );
                            Ok(resp)
                        })
                        .await;
                        let secret_val = seen_proto.lock().unwrap().clone();
                        ws_seen.lock().unwrap().push(secret_val);
                        if let Ok(mut ws) = ws_res {
                            let _ = ws.next().await;
                            let _ = ws
                                .send(Message::Text(
                                    json!({"type": "session.updated"}).to_string().into(),
                                ))
                                .await;
                            while ws.next().await.is_some() {}
                        }
                    }
                });
            }
        });

        let state_dir = tempfile::tempdir().unwrap();
        let future_exp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        let fake_access = ["xai", "loopback", "grant", "01"].join("-");
        crate::xai_auth::save_xai_tokens(
            state_dir.path(),
            &crate::xai_auth::XaiOAuthTokens {
                access_token: fake_access,
                refresh_token: None,
                expires_at: Some(future_exp),
                token_endpoint: None,
                owner_unit_id: None,
            },
        )
        .unwrap();

        let api_base = format!("http://{addr}/v1");
        let make_cfg = || VoiceSessionConfig {
            model: DEFAULT_XAI_LIVE_MODEL.into(),
            system_instruction: "Test".into(),
            voice: "ara".into(),
            tools: vec![],
            manual_vad: false,
        };
        let make_opts = || XaiVoiceConnectOptions {
            api_base_url: api_base.clone(),
            ..Default::default()
        };

        // 1. Cold connect: synchronous mint #1 -> WS connects with secret-1 -> background pre-mint #2 refills cache.
        let s1 = GrokRealtimeVoiceSession::connect_from_state_dir(
            state_dir.path(),
            make_cfg(),
            make_opts(),
        )
        .await
        .unwrap();
        s1.close().await.unwrap();

        // Wait for background pre-mint (#2) to finish populating the 1-slot cache.
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while mint_calls.load(Ordering::SeqCst) < 2 && Instant::now() < wait_deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Wait briefly for finish_refill lock write after HTTP response.
        while client_secret_cache().lock().unwrap().slot.is_none()
            && Instant::now() < wait_deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(mint_calls.load(Ordering::SeqCst), 2);

        // 2. Warm connect: hits cached secret-2 with ZERO synchronous mint calls during handshake!
        let s2 = GrokRealtimeVoiceSession::connect_from_state_dir(
            state_dir.path(),
            make_cfg(),
            make_opts(),
        )
        .await
        .unwrap();
        assert_eq!(
            ws_secrets_seen.lock().unwrap().as_slice(),
            ["secret-1", "secret-2"]
        );
        s2.close().await.unwrap();

        // Wait for background refill (#3) to settle.
        let wait_deadline2 = Instant::now() + Duration::from_secs(2);
        while (mint_calls.load(Ordering::SeqCst) < 3
            || client_secret_cache().lock().unwrap().slot.is_none())
            && Instant::now() < wait_deadline2
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(mint_calls.load(Ordering::SeqCst), 3);

        // 3. Cached secret gets WS 401 -> invalidates cache, mints secret-4 once, retries WS once, succeeds!
        *reject_secret.lock().unwrap() = Some("secret-3".into());
        let s3 = GrokRealtimeVoiceSession::connect_from_state_dir(
            state_dir.path(),
            make_cfg(),
            make_opts(),
        )
        .await
        .unwrap();
        assert_eq!(
            ws_secrets_seen.lock().unwrap().as_slice(),
            ["secret-1", "secret-2", "secret-3", "secret-4"]
        );
        s3.close().await.unwrap();

        // Wait for background refill (#5).
        let wait_deadline3 = Instant::now() + Duration::from_secs(2);
        while (mint_calls.load(Ordering::SeqCst) < 5
            || client_secret_cache().lock().unwrap().slot.is_none())
            && Instant::now() < wait_deadline3
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // 4. Persistent WS 401 on BOTH cached secret and fresh retry -> fails cleanly with AuthRefused (no infinite loop!).
        reject_all_ws.store(true, Ordering::Release);
        let mints_before = mint_calls.load(Ordering::SeqCst);
        let err = GrokRealtimeVoiceSession::connect_from_state_dir(
            state_dir.path(),
            make_cfg(),
            make_opts(),
        )
        .await
        .err()
        .expect("double WS 401 must return AuthRefused");
        assert!(
            matches!(err, XaiLiveError::AuthRefused { status: 401, .. }),
            "expected AuthRefused(401), got {err:?}"
        );
        assert_eq!(
            mint_calls.load(Ordering::SeqCst),
            mints_before + 1,
            "401 fallback must mint exactly ONCE (no infinite retry)"
        );

        clear_cached_xai_client_secret();
        server.abort();
    }

    #[tokio::test]
    async fn grok_repeated_sound_calls_always_use_fresh_live_agentic_intros_never_frozen_cache() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (mut ws, session) =
            tokio::join!(accept_grok_loopback(listener), connect_grok_loopback(addr));

        for (id, spoken, pcm) in [
            ("duck-1", "Here comes a duck!", [11u8, 22, 33, 44]),
            ("duck-2", "Listen to the duck quack!", [55u8, 66, 77, 88]),
        ] {
            submit_sound(&mut ws, &session, id, "playing", "en", "Duck", Some("Duck")).await;
            let part = json!({"type": "audio", "transcript": spoken});
            let item = json!({"type": "message", "id": id, "content": [part]});
            send_grok_frames(
                &mut ws,
                &[
                    json!({"type": "response.created"}),
                    json!({"type": "response.output_audio.delta", "delta": BASE64_STANDARD.encode(pcm)}),
                    json!({"type": "response.output_audio_transcript.delta", "delta": spoken}),
                    json!({"type": "response.output_audio_transcript.done", "transcript": spoken}),
                    json!({"type": "response.content_part.done", "item_id": id, "content_index": 0, "part": part}),
                    json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
                    json!({"type": "response.done", "response": {"status": "completed", "output": [item]}}),
                ],
            )
            .await;
            assert!(matches!(next_ev(&session).await, VoiceEvent::OutputTranscript(ref t) if t == spoken));
            assert!(matches!(next_ev(&session).await, VoiceEvent::AudioPcm24k(ref b) if b == &pcm));
            assert!(matches!(next_ev(&session).await, VoiceEvent::TurnComplete));
        }
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn grok_server_vad_local_eos_rescue_commits_stalled_buffer_without_response_create() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let received: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let recv_srv = Arc::clone(&received);
        let (speech_tx, mut speech_rx) = tokio::sync::mpsc::unbounded_channel::<&'static str>();

        let server = tokio::spawn(async move {
            let mut ws = accept_grok_loopback(listener).await;
            loop {
                tokio::select! {
                    Some(item_id) = speech_rx.recv() => {
                        let ev = json!({
                            "type": "input_audio_buffer.speech_started",
                            "item_id": item_id,
                        });
                        if ws.send(Message::Text(ev.to_string().into())).await.is_err() {
                            break;
                        }
                    }
                    msg = ws.next() => match msg {
                        Some(Ok(Message::Text(txt))) => {
                            if let Ok(v) = serde_json::from_str::<Value>(&txt)
                                && let Some(ty) = v.get("type").and_then(Value::as_str)
                            {
                                recv_srv.lock().unwrap().push(ty.to_string());
                            }
                        }
                        _ => break,
                    }
                }
            }
        });

        let cfg = VoiceSessionConfig {
            model: DEFAULT_XAI_LIVE_MODEL.into(),
            system_instruction: "test".into(),
            voice: DEFAULT_XAI_LIVE_VOICE.into(),
            tools: vec![],
            manual_vad: false,
        };
        let opts = XaiVoiceConnectOptions {
            uplink_batch_ms: 40,
            ..Default::default()
        };
        let session = GrokRealtimeVoiceSession::connect_with_client_secret(
            &format!("ws://{addr}"),
            "test-secret",
            cfg,
            opts,
        )
        .await
        .unwrap();
        assert!(matches!(next_ev(&session).await, VoiceEvent::SessionReady));

        // 1. Local room noise with NO server `speech_started`: never commit!
        session.send_pcm16_16k(&vec![7u8; 3_840]).await.unwrap();
        assert!(!session
            .commit_audio_guarded(Arc::new(|enqueue| {
                enqueue()?;
                Ok(true)
            }))
            .await
            .unwrap());

        // 2. Open server VAD speech (`speech_started`) + split audio across wire (2560 B)
        //    and 40 ms batcher (640 B) -> total 3200 B == MIN_COMMIT_PCM16_BYTES.
        session.audio_bytes_since_commit.store(0, Ordering::Release);
        speech_tx.send("item_stalled_1").unwrap();
        assert!(matches!(
            next_ev(&session).await,
            VoiceEvent::InputSpeechStarted
        ));
        session.send_pcm16_16k(&vec![7u8; 2_560]).await.unwrap();
        session.send_pcm16_16k(&vec![8u8; 640]).await.unwrap();

        // Unauthorized rescue must send nothing (including buffered batcher tail).
        assert!(!session
            .commit_audio_guarded(Arc::new(|_enqueue| Ok(false)))
            .await
            .unwrap());

        // Authorized rescue flushes buffered 640 B tail, counts it toward MIN_COMMIT_PCM16_BYTES,
        // and commits the stalled server-VAD buffer once (NO response.create!).
        assert!(session
            .commit_audio_guarded(Arc::new(|enqueue| {
                enqueue()?;
                Ok(true)
            }))
            .await
            .unwrap());

        // Second rescue immediately after has 0 buffered bytes -> no-op.
        assert!(!session
            .commit_audio_guarded(Arc::new(|enqueue| {
                enqueue()?;
                Ok(true)
            }))
            .await
            .unwrap());

        // While a response or tool call is active, rescue must NOT commit even with open speech.
        session.send_pcm16_16k(&vec![5u8; 3_840]).await.unwrap();
        session.assistant_speaking.store(true, Ordering::Release);
        assert!(!session
            .commit_audio_guarded(Arc::new(|enqueue| {
                enqueue()?;
                Ok(true)
            }))
            .await
            .unwrap());
        session.assistant_speaking.store(false, Ordering::Release);
        session.tool_call_in_response.store(true, Ordering::Release);
        assert!(!session
            .commit_audio_guarded(Arc::new(|enqueue| {
                enqueue()?;
                Ok(true)
            }))
            .await
            .unwrap());

        tokio::time::sleep(Duration::from_millis(50)).await;
        session.close().await.unwrap();
        drop(speech_tx);
        server.await.unwrap();

        let frames = received.lock().unwrap().clone();
        assert_eq!(
            frames,
            [
                // 3,840 B sliced into 3 x 1,280 B (40 ms)
                "input_audio_buffer.append",
                "input_audio_buffer.append",
                "input_audio_buffer.append",
                // 2,560 B sliced into 2 x 1,280 B (40 ms)
                "input_audio_buffer.append",
                "input_audio_buffer.append",
                // 640 B buffered tail flushed before rescue commit
                "input_audio_buffer.append",
                "input_audio_buffer.commit",
                // 3,840 B sliced into 3 x 1,280 B (40 ms)
                "input_audio_buffer.append",
                "input_audio_buffer.append",
                "input_audio_buffer.append",
            ],
            "server_vad EOS rescue must slice bursts into 40 ms appends, skip unconfirmed noise, and commit open stalled speech once without sending response.create"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn grok_cold_connect_burst_slices_into_40ms_append_frames_preserving_bytes() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let decoded_chunks: Arc<std::sync::Mutex<Vec<Vec<u8>>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let decoded_srv = Arc::clone(&decoded_chunks);

        let server = tokio::spawn(async move {
            let mut ws = accept_grok_loopback(listener).await;
            while let Some(Ok(Message::Text(txt))) = ws.next().await {
                if let Ok(v) = serde_json::from_str::<Value>(&txt)
                    && v.get("type").and_then(Value::as_str) == Some("input_audio_buffer.append")
                    && let Some(b64) = v.get("audio").and_then(Value::as_str)
                {
                    let pcm = BASE64_STANDARD.decode(b64).unwrap();
                    decoded_srv.lock().unwrap().push(pcm);
                }
            }
        });

        let cfg = VoiceSessionConfig {
            model: DEFAULT_XAI_LIVE_MODEL.into(),
            system_instruction: "test".into(),
            voice: DEFAULT_XAI_LIVE_VOICE.into(),
            tools: vec![],
            manual_vad: false,
        };
        let session = GrokRealtimeVoiceSession::connect_with_client_secret(
            &format!("ws://{addr}"),
            "test-secret",
            cfg,
            XaiVoiceConnectOptions::default(),
        )
        .await
        .unwrap();
        assert!(matches!(next_ev(&session).await, VoiceEvent::SessionReady));

        // Send a 16,000 B (500 ms) cold-connect burst plus a 640 B (20 ms) sub-batch tail,
        // then flush_pcm_uplink() without committing.
        let mut burst = Vec::with_capacity(16_000);
        for i in 0..8_000u16 {
            burst.extend_from_slice(&i.to_le_bytes());
        }
        let tail = vec![0x5Au8; 640];
        session.send_pcm16_16k(&burst).await.unwrap();
        session.send_pcm16_16k(&tail).await.unwrap();
        session.flush_pcm_uplink().await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        session.close().await.unwrap();
        server.await.unwrap();

        let chunks = decoded_chunks.lock().unwrap();
        assert_eq!(
            chunks.len(),
            14,
            "16,000 B + 640 B tail must slice into 12 x 1,280 B + 2 x 640 B after flush_pcm_uplink"
        );
        assert!(
            chunks
                .iter()
                .all(|c| c.len() <= MAX_GROK_APPEND_PCM_BYTES && c.len() % 2 == 0),
            "every append frame must be whole PCM16 samples <= 1,280 B (40 ms)"
        );
        let mut expected = burst;
        expected.extend_from_slice(&tail);
        assert_eq!(
            chunks.concat(),
            expected,
            "sliced append frames + flushed tail must reconstruct the cold-connect bytes byte-for-byte"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn grok_send_silent_context_guarded_rechecks_authorization_after_sink_lock_wait() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let received: Arc<std::sync::Mutex<Vec<Value>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let recv_srv = Arc::clone(&received);

        let server = tokio::spawn(async move {
            let mut ws = accept_grok_loopback(listener).await;
            while let Some(Ok(Message::Text(txt))) = ws.next().await {
                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                    recv_srv.lock().unwrap().push(v);
                }
            }
        });

        let session = Arc::new(connect_grok_loopback(addr).await);
        let allowed = Arc::new(AtomicBool::new(true));

        // Hold sink lock, start guarded send, flip authorization to false BEFORE releasing lock.
        let sink_guard = session.sink.lock().await;
        let sess_task = Arc::clone(&session);
        let allowed_task = Arc::clone(&allowed);
        let send_task = tokio::spawn(async move {
            sess_task
                .send_silent_context_guarded(
                    "revoked-screen-update",
                    &|enqueue: &mut (dyn FnMut() -> Result<(), String> + '_)| {
                        if !allowed_task.load(Ordering::Acquire) {
                            return Ok(false);
                        }
                        enqueue()?;
                        Ok(true)
                    },
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        allowed.store(false, Ordering::Release);
        drop(sink_guard);

        assert!(
            !send_task.await.unwrap().unwrap(),
            "revoked silent context must abort after sink lock wait"
        );

        // Authorized silent context sends cleanly over the wire.
        let sent = session
            .send_silent_context_guarded(
                "authorized-screen-update",
                &|enqueue: &mut (dyn FnMut() -> Result<(), String> + '_)| {
                    enqueue()?;
                    Ok(true)
                },
            )
            .await
            .unwrap();
        assert!(sent);

        tokio::time::sleep(Duration::from_millis(50)).await;
        session.close().await.unwrap();
        server.await.unwrap();

        let frames = received.lock().unwrap().clone();
        assert_eq!(frames.len(), 1, "only authorized frame must hit wire: {frames:?}");
        assert_eq!(frames[0]["type"], "conversation.item.create");
        assert_eq!(frames[0]["item"]["role"], "system");
        assert_eq!(
            frames[0]["item"]["content"][0]["text"],
            "authorized-screen-update"
        );
    }

    #[tokio::test]
    async fn grok_suppresses_pre_play_speech_after_sound_search_and_preserves_browse_replies() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut ws = accept_grok_loopback(listener).await;
            let pre_play_pcm = BASE64_STANDARD.encode([9u8, 9, 9, 9]);
            let intro_pcm = BASE64_STANDARD.encode([1u8, 2, 3, 4]);
            let browse_pcm = BASE64_STANDARD.encode([5u8, 6, 7, 8]);

            // Turn 1: Grok calls sounds(action="search") first.
            send_grok_frames(&mut ws, &[
                json!({"type":"input_audio_buffer.speech_started","item_id":"u1"}),
                json!({"type":"input_audio_buffer.speech_stopped","item_id":"u1"}),
                json!({"type":"conversation.item.input_audio_transcription.completed","item_id":"u1","transcript":"Какой звук"}),
                // Progressive extension on the same item_id must be delivered, not dropped.
                json!({"type":"conversation.item.input_audio_transcription.completed","item_id":"u1","transcript":"Какой звук издает пингвин?"}),
                json!({"type":"response.created","response":{"id":"r1"}}),
                json!({
                    "type":"response.function_call_arguments.done",
                    "response_id":"r1",
                    "call_id":"fc_search_1",
                    "name":"sounds",
                    "arguments":"{\"action\":\"search\",\"query\":\"penguin\"}"
                }),
                json!({"type":"response.done","response":{"id":"r1","status":"completed","output":[{"type":"function_call"}]}}),
            ]).await;

            // Expect search tool output + response.create.
            let _ = ws.next().await.unwrap().unwrap();
            let _ = ws.next().await.unwrap().unwrap();

            // Response 2: Grok speaks pre-play filler ("Вот пингвин.") AND calls sounds(action="play")
            // in the same response. Pre-play speech MUST be suppressed!
            send_grok_frames(&mut ws, &[
                json!({"type":"response.created","response":{"id":"r2"}}),
                json!({"type":"response.output_audio.delta","response_id":"r2","delta":pre_play_pcm}),
                json!({"type":"response.output_audio_transcript.delta","response_id":"r2","delta":"Вот пингвин."}),
                json!({
                    "type":"response.function_call_arguments.done",
                    "response_id":"r2",
                    "call_id":"fc_play_1",
                    "name":"sounds",
                    "arguments":"{\"action\":\"play\",\"subject\":\"penguin\",\"lang\":\"ru\"}"
                }),
                json!({"type":"response.done","response":{"id":"r2","status":"completed","output":[{"type":"function_call"}]}}),
            ]).await;

            // Expect play tool output + response.create for bounded SoundLeadIn.
            let _ = ws.next().await.unwrap().unwrap();
            let _ = ws.next().await.unwrap().unwrap();

            // Response 3: Clean single-phrase Russian introduction passes.
            send_grok_frames(&mut ws, &[
                json!({"type":"response.created","response":{"id":"r3"}}),
                json!({"type":"response.output_audio.delta","response_id":"r3","delta":intro_pcm}),
                json!({"type":"response.output_audio_transcript.delta","response_id":"r3","delta":"Вот пингвин!"}),
                json!({"type":"response.done","response":{"id":"r3","status":"completed","output":[{"content":[{"type":"output_audio","transcript":"Вот пингвин!"}]}]}}),
            ]).await;

            // Turn 2: Pure browse search (NO sounds.play follows) MUST flush normally!
            send_grok_frames(&mut ws, &[
                json!({"type":"input_audio_buffer.speech_started","item_id":"u2"}),
                json!({"type":"input_audio_buffer.speech_stopped","item_id":"u2"}),
                json!({"type":"conversation.item.input_audio_transcription.completed","item_id":"u2","transcript":"What animal sounds do you have?"}),
                json!({"type":"response.created","response":{"id":"r4"}}),
                json!({
                    "type":"response.function_call_arguments.done",
                    "response_id":"r4",
                    "call_id":"fc_search_2",
                    "name":"sounds",
                    "arguments":"{\"action\":\"search\",\"query\":\"animal\"}"
                }),
                json!({"type":"response.done","response":{"id":"r4","status":"completed","output":[{"type":"function_call"}]}}),
            ]).await;

            let _ = ws.next().await.unwrap().unwrap();
            let _ = ws.next().await.unwrap().unwrap();

            send_grok_frames(&mut ws, &[
                json!({"type":"response.created","response":{"id":"r5"}}),
                json!({"type":"response.output_audio.delta","response_id":"r5","delta":browse_pcm}),
                json!({"type":"response.output_audio_transcript.delta","response_id":"r5","delta":"I have cow, duck, and lion."}),
                json!({"type":"response.done","response":{"id":"r5","status":"completed","output":[{"content":[{"type":"output_audio","transcript":"I have cow, duck, and lion."}]}]}}),
            ]).await;

            // Turn 3: a spoken stage direction is muted and surfaces its reject_reason.
            send_grok_frames(&mut ws, &[
                json!({"type":"input_audio_buffer.speech_started","item_id":"u3"}),
                json!({"type":"input_audio_buffer.speech_stopped","item_id":"u3"}),
                json!({"type":"conversation.item.input_audio_transcription.completed","item_id":"u3","transcript":"איזה קול עושה מכונית?"}),
                json!({"type":"response.created","response":{"id":"r6"}}),
                json!({
                    "type":"response.function_call_arguments.done",
                    "response_id":"r6",
                    "call_id":"fc_play_3",
                    "name":"sounds",
                    "arguments":"{\"action\":\"play\",\"subject\":\"car\",\"lang\":\"he\"}"
                }),
                json!({"type":"response.done","response":{"id":"r6","status":"completed","output":[{"type":"function_call"}]}}),
            ]).await;

            let _ = ws.next().await.unwrap().unwrap();
            let _ = ws.next().await.unwrap().unwrap();

            send_grok_frames(&mut ws, &[
                json!({"type":"response.created","response":{"id":"r7"}}),
                json!({"type":"response.output_audio.delta","response_id":"r7","delta":intro_pcm}),
                json!({"type":"response.output_audio_transcript.delta","response_id":"r7","delta":"הנה מכונית שתיקה"}),
                json!({"type":"response.done","response":{"id":"r7","status":"completed","output":[{"content":[{"type":"output_audio","transcript":"הנה מכונית שתיקה"}]}]}}),
            ]).await;

            let _ = ws.next().await;
        });

        let session = connect_grok_loopback(addr).await;

        // Turn 1: progressive ASR revision arrives without drop, then sounds.search.
        let mut saw_finals = Vec::new();
        loop {
            match next_ev(&session).await {
                VoiceEvent::InputTranscriptComplete(Some(t))
                | VoiceEvent::InputTranscriptRevised(t) => saw_finals.push(t),
                VoiceEvent::ToolCall { call_id, name, .. } => {
                    assert_eq!(call_id, "fc_search_1");
                    assert_eq!(name, "sounds");
                    session
                        .send_tool_response(
                            &call_id,
                            &name,
                            json!({"ok": true, "results": [{"slug": "penguin", "title": "Penguin"}]}),
                        )
                        .await
                        .unwrap();
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(
            saw_finals,
            ["Какой звук", "Какой звук издает пингвин?"]
        );
        assert_eq!(session.take_stale_input_transcript_dropped(), 0);

        // Next event MUST be sounds.play directly — zero leaked pre-play AudioPcm24k/OutputTranscript!
        match next_ev(&session).await {
            VoiceEvent::ToolCall { call_id, name, .. } => {
                assert_eq!(call_id, "fc_play_1");
                assert_eq!(name, "sounds");
                assert!(session.take_pre_play_speech_suppressed());
                session
                    .send_tool_response(
                        &call_id,
                        &name,
                        json!({
                            "ok": true,
                            "status": "playing",
                            "reply_lang": "ru",
                            "presentation": {
                                "playing": true,
                                "presentation_id": 7,
                                "title": "Пингвин",
                            }
                        }),
                    )
                    .await
                    .unwrap();
            }
            other => panic!("pre-play speech leaked before sounds.play: {other:?}"),
        }

        // Clean post-play intro arrives once with [1, 2, 3, 4].
        assert!(matches!(
            next_ev(&session).await,
            VoiceEvent::OutputTranscript(ref t) if t == "Вот пингвин!"
        ));
        assert!(matches!(
            next_ev(&session).await,
            VoiceEvent::AudioPcm24k(ref b) if b == &[1, 2, 3, 4]
        ));
        assert!(matches!(next_ev(&session).await, VoiceEvent::TurnComplete));
        assert_eq!(session.take_sound_intro_rejection(), None);

        // Turn 2: pure browse reply flushes cleanly.
        loop {
            if let VoiceEvent::ToolCall { call_id, name, .. } = next_ev(&session).await {
                assert_eq!(call_id, "fc_search_2");
                session
                    .send_tool_response(
                        &call_id,
                        &name,
                        json!({"ok": true, "results": [{"slug": "cow"}, {"slug": "duck"}]}),
                    )
                    .await
                    .unwrap();
                break;
            }
        }
        let mut browse_text = String::new();
        let mut browse_pcm = Vec::new();
        loop {
            match next_ev(&session).await {
                VoiceEvent::AudioPcm24k(b) => browse_pcm.extend(b),
                VoiceEvent::OutputTranscript(t) => browse_text.push_str(&t),
                VoiceEvent::TurnComplete => break,
                _ => {}
            }
        }
        assert_eq!(browse_text, "I have cow, duck, and lion.");
        assert_eq!(browse_pcm, [5, 6, 7, 8]);
        assert!(!session.take_pre_play_speech_suppressed());

        // Turn 3: bad stage-direction intro is muted cleanly and reports reject_reason.
        loop {
            if let VoiceEvent::ToolCall { call_id, name, .. } = next_ev(&session).await {
                assert_eq!(call_id, "fc_play_3");
                session
                    .send_tool_response(
                        &call_id,
                        &name,
                        json!({
                            "ok": true,
                            "status": "playing",
                            "reply_lang": "he",
                            "presentation": {
                                "playing": true,
                                "presentation_id": 8,
                                "title": "מכונית",
                            }
                        }),
                    )
                    .await
                    .unwrap();
                break;
            }
        }
        assert!(
            matches!(next_ev(&session).await, VoiceEvent::TurnComplete),
            "bad intro must mute silently and emit only TurnComplete"
        );
        assert_eq!(session.take_sound_intro_rejection(), Some("stage_direction"));

        session.close().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn grok_pre_play_suppression_latch_blocks_trailing_pcm_after_buffered_sound_call() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let pre_pcm = BASE64_STANDARD.encode([9u8, 9, 9, 9]);
        let trail_pcm = BASE64_STANDARD.encode([7u8, 7, 7, 7]);
        let server = tokio::spawn(async move {
            let mut ws = accept_grok_loopback(listener).await;
            send_grok_frames(&mut ws, &[
                json!({"type":"response.created","response":{"id":"rs1"}}),
                json!({
                    "type":"response.function_call_arguments.done",
                    "response_id":"rs1",
                    "call_id":"fc_s1",
                    "name":"sounds",
                    "arguments":"{\"action\":\"search\",\"query\":\"lion\"}"
                }),
                json!({"type":"response.done","response":{"id":"rs1","status":"completed","output":[{"type":"function_call"}]}}),
            ]).await;
            // Read function_call_output + response.create (which arms pre_play_hold).
            let _ = ws.next().await.unwrap().unwrap();
            let _ = ws.next().await.unwrap().unwrap();
            // Case 1: sounds.play buffered BEFORE 1.5s, trailing PCM arrives AFTER >1.5s.
            send_grok_frames(&mut ws, &[
                json!({"type":"response.created","response":{"id":"rs2"}}),
                json!({"type":"response.output_audio.delta","response_id":"rs2","delta":pre_pcm}),
                json!({"type":"response.output_audio_transcript.delta","response_id":"rs2","delta":"Here comes a lion."}),
                json!({
                    "type":"response.function_call_arguments.done",
                    "response_id":"rs2",
                    "call_id":"fc_p1",
                    "name":"sounds",
                    "arguments":"{\"action\":\"play\",\"subject\":\"lion\"}"
                }),
            ]).await;
            tokio::time::sleep(PRE_PLAY_HOLD_MAX_WAIT + Duration::from_millis(80)).await;
            send_grok_frames(&mut ws, &[
                json!({"type":"response.output_audio.delta","response_id":"rs2","delta":trail_pcm}),
                json!({"type":"response.output_audio_transcript.delta","response_id":"rs2","delta":" Trailing."}),
                json!({"type":"response.done","response":{"id":"rs2","status":"completed","output":[{"type":"function_call"}]}}),
            ]).await;
            // Read fc_p1 tool response + intro response.create, then close intro cleanly.
            let _ = ws.next().await.unwrap().unwrap();
            let _ = ws.next().await.unwrap().unwrap();
            send_grok_frames(&mut ws, &[
                json!({"type":"response.created","response":{"id":"rs3"}}),
                json!({"type":"response.done","response":{"id":"rs3","status":"completed","output":[]}}),
            ]).await;

            // Case 2: hold expires at 1.5s first, THEN sounds.play arrives, THEN trailing PCM.
            send_grok_frames(&mut ws, &[
                json!({"type":"response.created","response":{"id":"rs4"}}),
                json!({
                    "type":"response.function_call_arguments.done",
                    "response_id":"rs4",
                    "call_id":"fc_s2",
                    "name":"sounds",
                    "arguments":"{\"action\":\"search\",\"query\":\"duck\"}"
                }),
                json!({"type":"response.done","response":{"id":"rs4","status":"completed","output":[{"type":"function_call"}]}}),
            ]).await;
            let _ = ws.next().await.unwrap().unwrap();
            let _ = ws.next().await.unwrap().unwrap();
            send_grok_frames(&mut ws, &[
                json!({"type":"response.created","response":{"id":"rs5"}}),
                json!({"type":"response.output_audio.delta","response_id":"rs5","delta":pre_pcm}),
            ]).await;
            tokio::time::sleep(PRE_PLAY_HOLD_MAX_WAIT + Duration::from_millis(80)).await;
            send_grok_frames(&mut ws, &[
                json!({
                    "type":"response.function_call_arguments.done",
                    "response_id":"rs5",
                    "call_id":"fc_p2",
                    "name":"sounds",
                    "arguments":"{\"action\":\"play\",\"subject\":\"duck\"}"
                }),
                json!({"type":"response.output_audio.delta","response_id":"rs5","delta":trail_pcm}),
                json!({"type":"response.output_audio_transcript.delta","response_id":"rs5","delta":" Late trailing."}),
                json!({"type":"response.done","response":{"id":"rs5","status":"completed","output":[{"type":"function_call"}]}}),
            ]).await;
            let _ = ws.next().await;
        });

        let session = connect_grok_loopback(addr).await;
        let VoiceEvent::ToolCall { call_id, name, .. } = next_ev(&session).await else {
            panic!("expected search tool call");
        };
        assert_eq!(call_id, "fc_s1");
        session
            .send_tool_response(
                &call_id,
                &name,
                json!({"ok": true, "results": [{"slug": "lion"}]}),
            )
            .await
            .unwrap();
        // Case 1: neither pre-play audio nor trailing audio after 1.5s leaks before sounds.play.
        let ev = session
            .next_event(PRE_PLAY_HOLD_MAX_WAIT + Duration::from_secs(2))
            .await
            .unwrap()
            .unwrap();
        match ev {
            VoiceEvent::ToolCall { call_id, name, .. } => {
                assert_eq!(call_id, "fc_p1");
                assert_eq!(name, "sounds");
                assert!(session.take_pre_play_speech_suppressed());
                session
                    .send_tool_response(
                        &call_id,
                        &name,
                        json!({"ok": true, "status": "playing", "presentation": {"playing": true}}),
                    )
                    .await
                    .unwrap();
            }
            other => panic!("trailing pre-play speech leaked after buffered sound call: {other:?}"),
        }
        assert!(matches!(next_ev(&session).await, VoiceEvent::TurnComplete));

        // Case 2: hold expires and flushes pre_pcm, then sounds.play arrives and suppresses trail_pcm!
        let VoiceEvent::ToolCall { call_id, name, .. } = next_ev(&session).await else {
            panic!("expected second search tool call");
        };
        assert_eq!(call_id, "fc_s2");
        session
            .send_tool_response(
                &call_id,
                &name,
                json!({"ok": true, "results": [{"slug": "duck"}]}),
            )
            .await
            .unwrap();
        let flushed = session
            .next_event(PRE_PLAY_HOLD_MAX_WAIT + Duration::from_secs(2))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(flushed, VoiceEvent::AudioPcm24k(ref b) if b == &[9, 9, 9, 9]));
        let next = session
            .next_event(Duration::from_secs(2))
            .await
            .unwrap()
            .unwrap();
        match next {
            VoiceEvent::ToolCall { call_id, name, .. } => {
                assert_eq!(call_id, "fc_p2");
                assert_eq!(name, "sounds");
                assert!(session.take_pre_play_speech_suppressed());
            }
            other => panic!("trailing audio after late sounds.play leaked: {other:?}"),
        }
        session.close().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn drops_spurious_conversation_end_after_voiced_speech_but_keeps_silent_end() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let voiced_pcm = BASE64_STANDARD.encode(vec![0u8, 8, 0, 8, 0, 8]);
        let zero_pcm = BASE64_STANDARD.encode(vec![0u8; 16]);
        let server = tokio::spawn(async move {
            let mut ws = accept_grok_loopback(listener).await;
            send_grok_frames(
                &mut ws,
                &[
                    // Turn 1: voiced speech followed by spurious conversation_end(done) in same response.
                    json!({"type": "response.created", "response": {"id": "r_voiced_end"}}),
                    json!({"type": "response.output_audio.delta", "response_id": "r_voiced_end", "delta": voiced_pcm}),
                    json!({"type": "response.output_audio_transcript.delta", "response_id": "r_voiced_end", "delta": "Пять."}),
                    json!({
                        "type": "response.function_call_arguments.done",
                        "response_id": "r_voiced_end",
                        "call_id": "fc_spurious_end",
                        "name": "conversation_end",
                        "arguments": "{\"reason\":\"done\"}"
                    }),
                    json!({"type": "response.done", "response": {"id": "r_voiced_end", "status": "completed", "output": [{"type": "function_call"}]}}),
                ],
            )
            .await;

            // Client must balance the server conversation with function_call_output and NO response.create.
            let ack = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let ack_json: Value = serde_json::from_str(&ack).unwrap();
            assert_eq!(ack_json["type"], "conversation.item.create");
            assert_eq!(ack_json["item"]["type"], "function_call_output");
            assert_eq!(ack_json["item"]["call_id"], "fc_spurious_end");

            // Turn 2: silent (all-zero PCM only) conversation_end(done) MUST pass through intact.
            send_grok_frames(
                &mut ws,
                &[
                    json!({"type": "response.created", "response": {"id": "r_silent_end"}}),
                    json!({"type": "response.output_audio.delta", "response_id": "r_silent_end", "delta": zero_pcm}),
                    json!({
                        "type": "response.function_call_arguments.done",
                        "response_id": "r_silent_end",
                        "call_id": "fc_real_bye",
                        "name": "conversation_end",
                        "arguments": "{\"reason\":\"done\"}"
                    }),
                    json!({"type": "response.done", "response": {"id": "r_silent_end", "status": "completed", "output": [{"type": "function_call"}]}}),
                ],
            )
            .await;
            // Ensure no unexpected response.create arrived between Turn 1 ack and close.
            while let Some(Ok(msg)) = ws.next().await {
                if let Ok(txt) = msg.into_text()
                    && let Ok(val) = serde_json::from_str::<Value>(&txt)
                {
                    assert_ne!(
                        val["type"], "response.create",
                        "spurious conversation_end ack must not trigger response.create"
                    );
                }
            }
        });

        let session = connect_grok_loopback(addr).await;
        assert!(matches!(next_ev(&session).await, VoiceEvent::AudioPcm24k(_)));
        assert!(matches!(next_ev(&session).await, VoiceEvent::OutputTranscript(t) if t == "Пять."));
        assert!(
            matches!(next_ev(&session).await, VoiceEvent::TurnComplete),
            "Turn 1 must complete cleanly without emitting spurious conversation_end"
        );

        // Turn 2: zero-PCM audio still allows silent conversation_end through.
        assert!(matches!(next_ev(&session).await, VoiceEvent::AudioPcm24k(_)));
        match next_ev(&session).await {
            VoiceEvent::ToolCall { call_id, name, arguments } => {
                assert_eq!(call_id, "fc_real_bye");
                assert_eq!(name, "conversation_end");
                assert_eq!(arguments["reason"], "done");
            }
            other => panic!("expected silent conversation_end ToolCall, got {other:?}"),
        }
        session.close().await.unwrap();
        server.await.unwrap();
    }
}
