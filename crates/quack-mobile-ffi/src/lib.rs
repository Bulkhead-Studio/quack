// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! MIT-licensed C ABI staticlib exposing Project Quack's pure-Rust voice harness to iOS Swift.
//!
//! Runs the exact same `QuackRuntime`, `PromptAssembler`, `VoiceFacade` (`<= 6.8 KB`),
//! `TungsteniteGeminiLiveSession`, `SessionManager`, `DuplexTurnController`, `HouseholdMemory`,
//! and `TraceStore` locally on iPhone. Paired LAN displays admit one voice owner at a time.

mod voice_claim;

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::PathBuf;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use quack_agent::duplex::{
    DuplexTurnController, FollowupPolicy, MediaSourceId, ToolTurnOutcome, TurnClosurePolicy,
    classify_turn_closure,
};
use quack_agent::mobile_priority::{MobileSyncBundle, VOICE_CLAIM_TTL};
use quack_agent::policy::CallerPrincipal;
use quack_agent::state::{HomeEntity, LocaleConfig};
use quack_agent::tools::{QuackRuntime, QuackRuntimeConfig};
use quack_agent::trace::ActiveTurnTimer;
use quack_agent::voice::{
    DEFAULT_GEMINI_LIVE_MODEL, DEFAULT_GEMINI_LIVE_VOICE, TungsteniteGeminiLiveSession,
    VoiceConnectOptions, VoiceEvent, VoiceSession, VoiceSessionConfig,
};
use quack_agent::voice_facade::{resolve_voice_facade_call, voice_facade_tool_definitions};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::runtime::Runtime;
use tokio::sync::{mpsc, oneshot};
use voice_claim::DisplayClaims;

pub type QuackMobileEventCallback = Option<unsafe extern "C" fn(*const c_char, *mut c_void)>;
pub type QuackMobileAudioCallback = Option<unsafe extern "C" fn(*const i16, usize, *mut c_void)>;

#[derive(Clone)]
struct CallbackSink {
    event_cb: QuackMobileEventCallback,
    audio_cb: QuackMobileAudioCallback,
    user_data: usize,
    turn_open: Option<Arc<AtomicBool>>,
}

impl CallbackSink {
    fn emit_event(&self, payload: &Value) {
        if self
            .turn_open
            .as_ref()
            .is_some_and(|open| !open.load(Ordering::Acquire))
        {
            return;
        }
        let Some(cb) = self.event_cb else {
            return;
        };
        if let Ok(json_str) = serde_json::to_string(payload)
            && let Ok(cstr) = CString::new(json_str)
        {
            // SAFETY: Callback pointer and user_data remain valid until `quack_mobile_destroy`.
            unsafe { cb(cstr.as_ptr(), self.user_data as *mut c_void) };
        }
    }

    fn emit_pcm24k_bytes(&self, pcm_bytes: &[u8]) {
        if self
            .turn_open
            .as_ref()
            .is_some_and(|open| !open.load(Ordering::Acquire))
        {
            return;
        }
        let Some(cb) = self.audio_cb else {
            return;
        };
        if pcm_bytes.len() < 2 {
            return;
        }
        let sample_count = pcm_bytes.len() / 2;
        let mut samples = Vec::with_capacity(sample_count);
        for chunk in pcm_bytes.chunks_exact(2) {
            samples.push(i16::from_le_bytes([chunk[0], chunk[1]]));
        }
        // SAFETY: `samples` buffer is live across the synchronous callback invocation.
        unsafe {
            cb(
                samples.as_ptr(),
                samples.len(),
                self.user_data as *mut c_void,
            )
        };
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct MobileEngineConfig {
    pub data_dir: String,
    #[serde(default)]
    pub unit_id: Option<String>,
    #[serde(default)]
    pub friendly_name: Option<String>,
    #[serde(default)]
    pub ui_language: Option<String>,
    #[serde(default)]
    pub spoken_languages: Option<Vec<String>>,
}

#[derive(Clone, Deserialize)]
pub struct StartVoiceTurnOptions {
    pub api_key: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub voice: Option<String>,
    #[serde(default)]
    pub trigger: Option<String>,
    #[serde(default)]
    pub initial_text: Option<String>,
    #[serde(default)]
    pub claim_id: String,
    #[serde(default)]
    pub peers: Vec<HomePeerEndpoint>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct HomePeerEndpoint {
    pub unit_id: String,
    pub friendly_name: String,
    pub base_url: String,
    pub bearer_token: String,
    #[serde(default)]
    pub is_lan: bool,
}

enum VoiceControlMsg {
    MicPcm16(Vec<u8>),
    VideoJpeg(Vec<u8>),
    CommitAudio,
    SendText(String),
    Interrupt,
}

struct ActiveTurnChannel {
    turn_id: u64,
    tx: Option<mpsc::Sender<VoiceControlMsg>>,
    activate: Option<oneshot::Sender<()>>,
    // Dropping the slot cancels negotiation, activation, connection or streaming.
    _cancel: oneshot::Sender<()>,
    open: Arc<AtomicBool>,
}

impl Drop for ActiveTurnChannel {
    fn drop(&mut self) {
        self.open.store(false, Ordering::Release);
    }
}

fn is_next_event_timeout(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("timed out") || lower.contains("timeout")
}

pub struct QuackMobileHandle {
    tokio_rt: Runtime,
    runtime: Arc<QuackRuntime>,
    // Replacing a turn waits for any older peer releases and callbacks to finish.
    claim_serial: Arc<tokio::sync::Mutex<()>>,
    home_peer: Arc<Mutex<Option<HomePeerEndpoint>>>,
    active_turn: Arc<Mutex<Option<ActiveTurnChannel>>>,
    http: reqwest::Client,
    sink: CallbackSink,
}

fn build_http_client() -> Result<reqwest::Client, String> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|e| format!("http client build failed: {e}"))
}

fn sanitize_peer_base_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty()
        || (!trimmed.starts_with("http://") && !trimmed.starts_with("https://"))
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("invalid peer base_url".to_string());
    }
    Ok(trimmed.to_string())
}

impl QuackMobileHandle {
    pub fn new(
        cfg: MobileEngineConfig,
        event_cb: QuackMobileEventCallback,
        audio_cb: QuackMobileAudioCallback,
        user_data: *mut c_void,
    ) -> Result<Self, String> {
        let tokio_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| format!("tokio runtime failed: {e}"))?;

        let mut rt_cfg = QuackRuntimeConfig::new(PathBuf::from(&cfg.data_dir));
        rt_cfg.unit_name = cfg.friendly_name.clone().or_else(|| Some("iPhone".into()));
        let mut locale = LocaleConfig::default();
        if let Some(ui) = cfg.ui_language.filter(|s| !s.trim().is_empty()) {
            locale.ui_language = ui;
        }
        if let Some(spoken) = cfg.spoken_languages.filter(|v| !v.is_empty()) {
            locale.spoken_languages = spoken;
        }
        rt_cfg.locale = locale.normalized();
        rt_cfg.strict_disk_packs = false;

        let runtime = QuackRuntime::new(rt_cfg)?;
        let http = build_http_client()?;
        Ok(Self {
            tokio_rt,
            runtime,
            claim_serial: Arc::new(tokio::sync::Mutex::new(())),
            home_peer: Arc::new(Mutex::new(None)),
            active_turn: Arc::new(Mutex::new(None)),
            http,
            sink: CallbackSink {
                event_cb,
                audio_cb,
                user_data: user_data as usize,
                turn_open: None,
            },
        })
    }

    pub fn set_home_peer(&self, peer: Option<HomePeerEndpoint>) -> Result<(), String> {
        let sanitized = match peer {
            Some(mut p) => {
                p.base_url = sanitize_peer_base_url(&p.base_url)?;
                Some(p)
            }
            None => None,
        };
        *self.home_peer.lock().unwrap() = sanitized;
        Ok(())
    }

    pub fn apply_sync_bundle(&self, bundle: &MobileSyncBundle) -> Result<usize, String> {
        let mut locale = self.runtime.ctx.locale();
        if !bundle.ui_language.trim().is_empty() {
            locale.ui_language = bundle.ui_language.clone();
        }
        if !bundle.spoken_languages.is_empty() {
            locale.spoken_languages = bundle.spoken_languages.clone();
        }
        self.runtime.ctx.set_locale(locale);

        let entities: Vec<HomeEntity> = bundle
            .home_entities
            .iter()
            .map(|e| {
                let mut attrs = serde_json::Map::new();
                if let Some(area) = &e.area_name {
                    attrs.insert("area_name".into(), json!(area));
                }
                HomeEntity {
                    domain: e
                        .entity_id
                        .split('.')
                        .next()
                        .unwrap_or_default()
                        .to_string(),
                    entity_id: e.entity_id.clone(),
                    friendly_name: e.friendly_name.clone(),
                    state: e.state.clone(),
                    device_class: String::new(),
                    attributes: Value::Object(attrs),
                }
            })
            .collect();
        self.runtime.ctx.set_home_cache_snapshot(entities);

        let existing: std::collections::HashSet<String> = self
            .runtime
            .ctx
            .memory
            .top_facts(64)
            .unwrap_or_default()
            .into_iter()
            .map(|f| f.text.trim().to_ascii_lowercase())
            .collect();
        let mut merged_facts = 0usize;
        for fact in &bundle.household_memory_facts {
            let trimmed = fact.trim();
            if !trimmed.is_empty() && !existing.contains(&trimmed.to_ascii_lowercase()) {
                let _ = self.runtime.ctx.memory.remember(trimmed, "synced_home", 2);
                merged_facts += 1;
            }
        }
        Ok(merged_facts)
    }

    pub fn sync_from_home(&self) -> Result<Value, String> {
        let peer = self
            .home_peer
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| "no paired home peer configured".to_string())?;
        let url = format!("{}/api/mobile/sync-bundle", peer.base_url);
        let http = self.http.clone();
        let token = peer.bearer_token.clone();

        let bundle: MobileSyncBundle = self.tokio_rt.block_on(async move {
            let resp = http
                .get(&url)
                .bearer_auth(&token)
                .timeout(Duration::from_secs(5))
                .send()
                .await
                .map_err(|e| format!("sync request failed: {e}"))?;
            if !resp.status().is_success() {
                return Err(format!("home peer returned HTTP {}", resp.status()));
            }
            resp.json::<MobileSyncBundle>()
                .await
                .map_err(|e| format!("invalid sync bundle json: {e}"))
        })?;

        let merged_facts = self.apply_sync_bundle(&bundle)?;
        Ok(json!({
            "ok": true,
            "merged_facts": merged_facts,
            "bundle": bundle,
        }))
    }

    pub fn invoke_tool(&self, tool: &str, args: Value) -> Result<Value, String> {
        let (tool, args) = resolve_voice_facade_call(tool, args)?;
        let peer = self.home_peer.lock().unwrap().clone();
        self.tokio_rt.block_on(execute_mobile_tool(
            &self.runtime,
            &self.http,
            peer.as_ref(),
            &tool,
            args,
        ))
    }

    /// Reserve the turn, holding the claim until Swift has either started audio or cancelled.
    pub fn start_voice_turn(&self, opts: StartVoiceTurnOptions) -> Result<Option<u64>, String> {
        if opts.api_key.trim().is_empty() {
            return Err("missing Gemini API key".to_string());
        }
        let mut claims = DisplayClaims::new(self.http.clone(), opts.claim_id, opts.peers)?;
        let (cancel, mut cancelled) = oneshot::channel::<()>();
        let open = Arc::new(AtomicBool::new(true));
        let turn_id = {
            let mut slot = self.active_turn.lock().unwrap();
            let id = self.runtime.ctx.sessions.begin_turn();
            *slot = Some(ActiveTurnChannel {
                turn_id: id,
                tx: None,
                activate: None,
                _cancel: cancel,
                open: open.clone(),
            });
            id
        };

        let serial = self
            .tokio_rt
            .block_on(self.claim_serial.clone().lock_owned());
        if !open.load(Ordering::Acquire) {
            return Ok(None);
        }
        let presentation_id = self.runtime.ctx.sessions.current_presentation_id();
        let mut trace = ActiveTurnTimer::start(turn_id, presentation_id);
        if !self.tokio_rt.block_on(claims.acquire()) {
            tracing::info!(
                event = "voice_claim_declined",
                "A reachable display declined voice admission"
            );
            self.runtime
                .ctx
                .traces
                .push(trace.finish("voice_claim_declined"));
            self.stop_voice_turn(turn_id);
            return Ok(None);
        }

        let (tx, rx) = mpsc::channel(128);
        let (activate, activated) = oneshot::channel();
        let admitted = {
            let mut slot = self.active_turn.lock().unwrap();
            if let Some(owner) = slot.as_mut().filter(|a| a.turn_id == turn_id) {
                owner.tx = Some(tx);
                owner.activate = Some(activate);
                true
            } else {
                false
            }
        };
        if !admitted {
            self.tokio_rt.block_on(claims.release());
            return Ok(None);
        }

        let runtime = self.runtime.clone();
        let home_peer = self.home_peer.clone();
        let active_slot = self.active_turn.clone();
        let http = self.http.clone();
        let sink = CallbackSink {
            turn_open: Some(open),
            ..self.sink.clone()
        };
        self.tokio_rt.spawn(async move {
            let _serial = serial;
            let mut did_activate = false;
            let status = tokio::select! {
                biased;
                _ = &mut cancelled => "stopped",
                _ = claims.lost() => "voice_claim_lost",
                status = async {
                    // A phone that never activates its local audio cannot hold the room indefinitely.
                    if !matches!(tokio::time::timeout(VOICE_CLAIM_TTL, activated).await, Ok(Ok(()))) {
                        return "activation_cancelled";
                    }
                    did_activate = true;
                    let trigger = opts.trigger.as_deref().unwrap_or("tap");
                    sink.emit_event(&json!({ "type": "state", "state": "connecting", "turn_id": turn_id, "trigger": trigger }));
                    let initial_text = opts.initial_text.filter(|s| !s.trim().is_empty());
                    let cfg = VoiceSessionConfig {
                        model: opts.model.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| DEFAULT_GEMINI_LIVE_MODEL.into()),
                        system_instruction: runtime.prompt_preview_cached(initial_text.as_deref()),
                        voice: opts.voice.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| DEFAULT_GEMINI_LIVE_VOICE.into()),
                        tools: voice_facade_tool_definitions(&runtime),
                        manual_vad: false,
                    }.with_voice_grammar();
                    let connect = VoiceConnectOptions::default().with_resume_handle(runtime.ctx.sessions.resume_token());
                    match connect_session_bounded(
                        TungsteniteGeminiLiveSession::connect_with_options(opts.api_key.trim(), cfg, connect),
                        VOICE_CONNECT_TIMEOUT,
                    )
                    .await
                    {
                        Ok(session) => run_voice_session_loop(
                            Arc::new(session), turn_id, &mut trace, initial_text, rx, trigger == "wake",
                            &runtime, &home_peer, &http, &sink,
                        ).await,
                        Err((status, msg)) => {
                            sink.emit_event(&json!({ "type": "error", "turn_id": turn_id, "message": msg }));
                            status
                        }
                    }
                } => status,
            };
            runtime.ctx.sessions.mark_closed();
            runtime.ctx.traces.push(trace.finish(status));
            if did_activate {
                sink.emit_event(&json!({ "type": "state", "state": "idle", "turn_id": turn_id }));
            }
            claims.release().await;
            let mut slot = active_slot.lock().unwrap();
            if slot.as_ref().is_some_and(|a| a.turn_id == turn_id) { *slot = None; }
        });
        Ok(Some(turn_id))
    }

    pub fn activate_voice_turn(&self, turn_id: u64) -> bool {
        self.active_turn
            .lock()
            .unwrap()
            .as_mut()
            .filter(|a| a.turn_id == turn_id)
            .and_then(|a| a.activate.take())
            .is_some_and(|activate| activate.send(()).is_ok())
    }

    pub fn push_mic_pcm16(&self, samples: &[i16]) -> i32 {
        let tx = {
            let guard = self.active_turn.lock().unwrap();
            guard.as_ref().and_then(|a| a.tx.clone())
        };
        let Some(tx) = tx else {
            return -1;
        };
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for &s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        match tx.try_send(VoiceControlMsg::MicPcm16(bytes)) {
            Ok(()) => 0,
            Err(_) => -2,
        }
    }

    pub fn push_video_jpeg(&self, jpeg_bytes: &[u8]) -> i32 {
        if jpeg_bytes.len() < 4
            || jpeg_bytes.len() > 192 * 1024
            || jpeg_bytes[0] != 0xFF
            || jpeg_bytes[1] != 0xD8
        {
            return -3;
        }
        let tx = {
            let guard = self.active_turn.lock().unwrap();
            guard.as_ref().and_then(|a| a.tx.clone())
        };
        let Some(tx) = tx else {
            return -1;
        };
        match tx.try_send(VoiceControlMsg::VideoJpeg(jpeg_bytes.to_vec())) {
            Ok(()) => 0,
            Err(_) => -2,
        }
    }

    pub fn commit_audio(&self) {
        if let Some(tx) = self
            .active_turn
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|a| a.tx.clone())
        {
            let _ = tx.try_send(VoiceControlMsg::CommitAudio);
        }
    }

    pub fn send_text_turn(&self, text: &str) -> Result<(), String> {
        let tx = {
            let guard = self.active_turn.lock().unwrap();
            guard.as_ref().and_then(|a| a.tx.clone())
        };
        let Some(tx) = tx else {
            return Err("no active voice turn".to_string());
        };
        tx.try_send(VoiceControlMsg::SendText(text.to_string()))
            .map_err(|_| "voice control queue full".to_string())
    }

    pub fn interrupt(&self) {
        if let Some(tx) = self
            .active_turn
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|a| a.tx.clone())
        {
            let _ = tx.try_send(VoiceControlMsg::Interrupt);
        }
    }

    pub fn stop_voice_turn(&self, turn_id: u64) {
        let mut slot = self.active_turn.lock().unwrap();
        if turn_id == 0 || slot.as_ref().is_some_and(|a| a.turn_id == turn_id) {
            *slot = None;
        }
    }

    pub fn recent_traces(&self, limit: usize) -> Value {
        let traces = self.runtime.ctx.traces.recent(limit.clamp(1, 50));
        serde_json::to_value(traces).unwrap_or_else(|_| json!([]))
    }
}

impl Drop for QuackMobileHandle {
    fn drop(&mut self) {
        self.stop_voice_turn(0);
        // Finish callbacks and release ownership while the Tokio runtime and C callback box are live.
        drop(self.tokio_rt.block_on(self.claim_serial.lock()));
    }
}

const VOICE_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const THINKING_RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

async fn connect_session_bounded<F, S>(
    connect_fut: F,
    timeout: Duration,
) -> Result<S, (&'static str, String)>
where
    F: std::future::Future<Output = Result<S, String>>,
{
    match tokio::time::timeout(timeout, connect_fut).await {
        Ok(Ok(session)) => Ok(session),
        Ok(Err(e)) => Err(("connect_error", e)),
        Err(_) => Err(("connect_timeout", "voice connect timed out".to_string())),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_voice_session_loop<S: VoiceSession + 'static>(
    session: Arc<S>,
    turn_id: u64,
    trace: &mut ActiveTurnTimer,
    initial_text: Option<String>,
    rx: mpsc::Receiver<VoiceControlMsg>,
    is_wake: bool,
    runtime: &Arc<QuackRuntime>,
    home_peer: &Mutex<Option<HomePeerEndpoint>>,
    http: &reqwest::Client,
    sink: &CallbackSink,
) -> &'static str {
    run_voice_session_loop_with_timeouts(
        session,
        turn_id,
        trace,
        initial_text,
        rx,
        is_wake,
        runtime,
        home_peer,
        http,
        sink,
        THINKING_RESPONSE_TIMEOUT,
        Duration::from_millis(250),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_voice_session_loop_with_timeouts<S: VoiceSession + 'static>(
    session: Arc<S>,
    turn_id: u64,
    trace: &mut ActiveTurnTimer,
    initial_text: Option<String>,
    mut rx: mpsc::Receiver<VoiceControlMsg>,
    is_wake: bool,
    runtime: &Arc<QuackRuntime>,
    home_peer: &Mutex<Option<HomePeerEndpoint>>,
    http: &reqwest::Client,
    sink: &CallbackSink,
    thinking_timeout: Duration,
    tick_interval: Duration,
) -> &'static str {
    let duplex = Mutex::new(DuplexTurnController::<MediaSourceId>::new(
        FollowupPolicy::default(),
    ));
    // Rolling response-inactivity deadline across Thinking and Speaking so neither a silent
    // provider nor a partial/stalled reply can hold a paired display's room lease forever.
    let response_idle_since: Mutex<Option<Instant>> = Mutex::new(None);
    duplex
        .lock()
        .unwrap()
        .start_listening_for(Instant::now(), is_wake);
    trace.mark_ws_ready();
    runtime.ctx.sessions.mark_connected();
    sink.emit_event(&json!({
        "type": "state",
        "state": "listening",
        "turn_id": turn_id,
    }));

    if let Some(prompt_text) = initial_text {
        let _ = session.send_text(&prompt_text).await;
        let _ = duplex.lock().unwrap().on_thinking();
        *response_idle_since.lock().unwrap() = Some(Instant::now());
        sink.emit_event(&json!({
            "type": "state",
            "state": "thinking",
            "turn_id": turn_id,
        }));
    }

    // Poll independent uplink and downlink futures. Cancelling the turn drops both.
    let uplink = async {
        while let Some(msg) = rx.recv().await {
            match msg {
                VoiceControlMsg::MicPcm16(bytes) => {
                    let allow = {
                        let d = duplex.lock().unwrap();
                        d.can_stream_mic_at(Instant::now(), true)
                    };
                    if allow && let Err(e) = session.send_pcm16_16k(&bytes).await {
                        sink.emit_event(
                            &json!({ "type": "error", "turn_id": turn_id, "message": e }),
                        );
                        break;
                    }
                }
                VoiceControlMsg::VideoJpeg(jpeg) => {
                    if let Err(e) = session.send_video_jpeg(&jpeg).await {
                        sink.emit_event(
                            &json!({ "type": "error", "turn_id": turn_id, "message": e }),
                        );
                    }
                }
                VoiceControlMsg::CommitAudio => {
                    if let Err(e) = session.commit_audio().await {
                        sink.emit_event(
                            &json!({ "type": "error", "turn_id": turn_id, "message": e }),
                        );
                    } else {
                        let _ = duplex.lock().unwrap().on_thinking();
                        *response_idle_since.lock().unwrap() = Some(Instant::now());
                        sink.emit_event(
                            &json!({ "type": "state", "state": "thinking", "turn_id": turn_id }),
                        );
                    }
                }
                VoiceControlMsg::SendText(text) => {
                    if let Err(e) = session.send_text(&text).await {
                        sink.emit_event(
                            &json!({ "type": "error", "turn_id": turn_id, "message": e }),
                        );
                    } else {
                        let _ = duplex.lock().unwrap().on_thinking();
                        *response_idle_since.lock().unwrap() = Some(Instant::now());
                        sink.emit_event(
                            &json!({ "type": "state", "state": "thinking", "turn_id": turn_id }),
                        );
                    }
                }
                VoiceControlMsg::Interrupt => {
                    *response_idle_since.lock().unwrap() = None;
                    let _ = duplex.lock().unwrap().on_interrupted(Instant::now());
                    let _ = session.interrupt().await;
                    sink.emit_event(&json!({ "type": "barge_in", "turn_id": turn_id }));
                    sink.emit_event(
                        &json!({ "type": "state", "state": "listening", "turn_id": turn_id }),
                    );
                }
            }
        }
    };

    let downlink = async {
        let mut turn_outcomes: Vec<ToolTurnOutcome> = Vec::new();
        let mut final_status = "ok";
        let mut deadline_tick = tokio::time::interval(tick_interval);
        deadline_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                ev_res = session.next_event(Duration::from_secs(25)) => {
                    match ev_res {
                        Ok(Some(VoiceEvent::AudioPcm24k(bytes))) => {
                            let now = Instant::now();
                            *response_idle_since.lock().unwrap() = Some(now);
                            trace.mark_first_audio();
                            {
                                let mut d = duplex.lock().unwrap();
                                if !matches!(d.state(), quack_agent::duplex::DuplexState::Speaking { .. }) {
                                    let _ = d.on_speaking(now, true);
                                    sink.emit_event(&json!({ "type": "state", "state": "speaking", "turn_id": turn_id }));
                                }
                            }
                            sink.emit_pcm24k_bytes(&bytes);
                        }
                        Ok(Some(VoiceEvent::InputTranscript(raw))) => {
                            let locale = runtime.ctx.locale();
                            if let Some(clean) = quack_agent::asr_filter::sanitize_input_transcript(
                                &raw,
                                &locale.spoken_languages,
                            ) {
                                let _ = duplex.lock().unwrap().on_user_activity(Instant::now());
                                sink.emit_event(&json!({
                                    "type": "input_caption",
                                    "turn_id": turn_id,
                                    "text": clean,
                                }));
                            }
                        }
                        Ok(Some(VoiceEvent::InputTranscriptComplete(Some(raw)))) => {
                            let locale = runtime.ctx.locale();
                            if let Some(clean) = quack_agent::asr_filter::sanitize_input_transcript(
                                &raw,
                                &locale.spoken_languages,
                            ) {
                                let _ = duplex.lock().unwrap().on_user_activity(Instant::now());
                                sink.emit_event(&json!({
                                    "type": "input_caption",
                                    "turn_id": turn_id,
                                    "text": clean,
                                }));
                            }
                        }
                        Ok(Some(VoiceEvent::InputSpeechEnded)) => {
                            let entered_thinking = {
                                let mut d = duplex.lock().unwrap();
                                if matches!(d.state(), quack_agent::duplex::DuplexState::Listening { .. }) {
                                    let _ = d.on_thinking();
                                    true
                                } else {
                                    false
                                }
                            };
                            if entered_thinking {
                                *response_idle_since.lock().unwrap() = Some(Instant::now());
                                sink.emit_event(&json!({
                                    "type": "state",
                                    "state": "thinking",
                                    "turn_id": turn_id,
                                }));
                            }
                        }
                        Ok(Some(VoiceEvent::OutputTranscript(delta))) => {
                            if !delta.is_empty() {
                                *response_idle_since.lock().unwrap() = Some(Instant::now());
                                sink.emit_event(&json!({
                                    "type": "output_caption",
                                    "turn_id": turn_id,
                                    "text": delta,
                                }));
                            }
                        }
                        Ok(Some(VoiceEvent::ToolCall { call_id, name, arguments })) => {
                            *response_idle_since.lock().unwrap() = Some(Instant::now());
                            trace.mark_tool_call();
                            let _ = duplex.lock().unwrap().on_thinking();
                            sink.emit_event(&json!({ "type": "state", "state": "thinking", "turn_id": turn_id }));

                            let (canonical, canonical_args) =
                                match resolve_voice_facade_call(&name, arguments.clone()) {
                                    Ok(pair) => pair,
                                    Err(_) => (name.clone(), arguments.clone()),
                                };
                            let peer_snap = home_peer.lock().unwrap().clone();
                            sink.emit_event(&json!({
                                "type": "tool_call",
                                "turn_id": turn_id,
                                "call_id": call_id,
                                "tool": canonical,
                            }));

                            let exec_res = match tokio::time::timeout(
                                thinking_timeout,
                                execute_mobile_tool(
                                    runtime,
                                    http,
                                    peer_snap.as_ref(),
                                    &canonical,
                                    canonical_args.clone(),
                                ),
                            )
                            .await
                            {
                                Ok(res) => res,
                                Err(_) => Err("tool execution timed out".to_string()),
                            };
                            trace.mark_tool_done();

                            let (ok, payload) = match exec_res {
                                Ok(v) => (true, v),
                                Err(e) => (false, json!({ "status": "error", "retryable": false, "error": e })),
                            };
                            turn_outcomes.push(ToolTurnOutcome::from_invocation(
                                &canonical,
                                &canonical_args,
                                ok,
                                &payload,
                                false, // The iOS voice bridge has no Sound Pack player.
                            ));
                            sink.emit_event(&json!({
                                "type": "tool_result",
                                "turn_id": turn_id,
                                "call_id": call_id,
                                "tool": canonical,
                                "ok": ok,
                                "output": payload,
                            }));

                            match tokio::time::timeout(
                                thinking_timeout,
                                session.send_tool_response_batch(vec![(call_id, name, payload)]),
                            )
                            .await
                            {
                                Ok(Ok(())) => {
                                    *response_idle_since.lock().unwrap() = Some(Instant::now());
                                }
                                Ok(Err(e)) => {
                                    sink.emit_event(&json!({ "type": "error", "turn_id": turn_id, "message": e }));
                                    final_status = "transport_error";
                                    break;
                                }
                                Err(_) => {
                                    sink.emit_event(&json!({
                                        "type": "error",
                                        "turn_id": turn_id,
                                        "message": "voice response timed out",
                                    }));
                                    final_status = "thinking_timeout";
                                    break;
                                }
                            }
                        }
                        Ok(Some(VoiceEvent::ToolCallCancelled(ids))) => {
                            let _ = tokio::time::timeout(
                                thinking_timeout,
                                session.settle_tool_call_batch(&ids),
                            )
                            .await;
                        }
                        Ok(Some(VoiceEvent::Interrupted)) => {
                            *response_idle_since.lock().unwrap() = None;
                            trace.mark_barge_in();
                            let _ = duplex.lock().unwrap().on_interrupted(Instant::now());
                            sink.emit_event(&json!({ "type": "barge_in", "turn_id": turn_id }));
                            sink.emit_event(&json!({ "type": "state", "state": "listening", "turn_id": turn_id }));
                        }
                        Ok(Some(VoiceEvent::ResumeToken(tok))) => {
                            runtime.ctx.sessions.set_resume_token(tok);
                        }
                        Ok(Some(VoiceEvent::ResumeUnavailable)) => {
                            runtime.ctx.sessions.clear_resume_token();
                        }
                        Ok(Some(VoiceEvent::UsageMetadata(usage))) => {
                            trace.record_token_usage(&usage, 0.0);
                        }
                        Ok(Some(VoiceEvent::TurnComplete)) => {
                            *response_idle_since.lock().unwrap() = None;
                            let closure = classify_turn_closure(&turn_outcomes);
                            turn_outcomes.clear();
                            sink.emit_event(&json!({
                                "type": "turn_complete",
                                "turn_id": turn_id,
                                "closure": match closure {
                                    TurnClosurePolicy::CloseMicPreserveSession => "close_mic",
                                    TurnClosurePolicy::KeepBoundedFollowUp => "follow_up",
                                },
                            }));
                            if closure == TurnClosurePolicy::CloseMicPreserveSession {
                                break;
                            }
                            duplex.lock().unwrap().resume_followup(Instant::now(), false);
                            sink.emit_event(&json!({ "type": "state", "state": "listening", "turn_id": turn_id }));
                        }
                        Ok(Some(VoiceEvent::Error(e))) => {
                            sink.emit_event(&json!({ "type": "error", "turn_id": turn_id, "message": e }));
                            final_status = "provider_error";
                            break;
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            // Clean WebSocket EOF from provider.
                            final_status = "eof";
                            break;
                        }
                        Err(e) if is_next_event_timeout(&e) => {
                            // Normal idle read timeout on `TungsteniteGeminiLiveSession::next_event` —
                            // never surface as a transport error; close quietly if listen deadline expired,
                            // or fail cleanly if a Thinking/Speaking reply stalled without completing.
                            let now = Instant::now();
                            if response_idle_since
                                .lock()
                                .unwrap()
                                .is_some_and(|since| now.saturating_duration_since(since) >= thinking_timeout)
                            {
                                sink.emit_event(&json!({
                                    "type": "error",
                                    "turn_id": turn_id,
                                    "message": "voice response timed out",
                                }));
                                final_status = "thinking_timeout";
                                break;
                            }
                            if duplex.lock().unwrap().is_listen_expired(now) {
                                final_status = "idle_timeout";
                                break;
                            }
                        }
                        Err(e) => {
                            sink.emit_event(&json!({ "type": "error", "turn_id": turn_id, "message": e }));
                            final_status = "transport_error";
                            break;
                        }
                    }
                }
                _ = deadline_tick.tick() => {
                    let now = Instant::now();
                    if response_idle_since
                        .lock()
                        .unwrap()
                        .is_some_and(|since| now.saturating_duration_since(since) >= thinking_timeout)
                    {
                        sink.emit_event(&json!({
                            "type": "error",
                            "turn_id": turn_id,
                            "message": "voice response timed out",
                        }));
                        final_status = "thinking_timeout";
                        break;
                    }
                    if duplex.lock().unwrap().is_listen_expired(now) {
                        final_status = "idle_timeout";
                        break;
                    }
                }
            }
        }

        final_status
    };
    let status = tokio::select! {
        status = downlink => status,
        _ = uplink => "uplink_closed",
    };
    let _ = session.close().await;
    status
}

async fn execute_mobile_tool(
    runtime: &Arc<QuackRuntime>,
    http: &reqwest::Client,
    home_peer: Option<&HomePeerEndpoint>,
    canonical_tool: &str,
    args: Value,
) -> Result<Value, String> {
    let registered = runtime.resolve_tool(canonical_tool);
    let canonical_tool = registered
        .as_ref()
        .map_or(canonical_tool, |tool| tool.name());
    // The iOS audio bridge renders Gemini PCM. Appliance media has no iOS playback adapter.
    if matches!(
        canonical_tool,
        "sounds.play"
            | "sounds.close"
            | "sounds.replay"
            | "sounds.remix"
            | "sounds.different"
            | "sounds.ambient"
            | "music.play"
            | "music.control"
            | "music.lyrics"
            | "music.sleep_timer"
            | "youtube.play"
            | "youtube.control"
            | "media.stop"
            | "ambient.start"
            | "ambient.stop"
            | "speaker.volume"
    ) {
        return Err("Media playback controls are unavailable on this device".into());
    }
    if canonical_tool.starts_with("home.")
        && !runtime.ctx.has_home_adapter()
        && let Some(peer) = home_peer
    {
        let url = format!("{}/api/tool", peer.base_url);
        let resp = http
            .post(&url)
            .bearer_auth(&peer.bearer_token)
            .json(&json!({ "tool": canonical_tool, "args": args }))
            .timeout(Duration::from_secs(6))
            .send()
            .await
            .map_err(|e| format!("home tool delegation failed: {e}"))?;
        let status = resp.status();
        let body: Value = resp
            .json()
            .await
            .unwrap_or_else(|_| json!({ "status": "error", "http_status": status.as_u16() }));
        if !status.is_success() {
            return Err(format!("home peer rejected tool {canonical_tool}: {body}"));
        }
        return body
            .get("result")
            .cloned()
            .ok_or_else(|| "invalid home tool response".into());
    }

    let inv = runtime
        .invoke(CallerPrincipal::FamilyVoice, canonical_tool, args)
        .await;
    if inv.ok {
        Ok(inv.output)
    } else {
        let msg = inv
            .output
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("tool {canonical_tool} failed"));
        Err(msg)
    }
}

// ---------------------------------------------------------------------------
// C ABI Exports
// ---------------------------------------------------------------------------

fn into_c_string(val: Value) -> *mut c_char {
    let s = serde_json::to_string(&val).unwrap_or_else(|_| "{\"ok\":false}".to_string());
    CString::new(s)
        .unwrap_or_else(|_| CString::new("{\"ok\":false}").unwrap())
        .into_raw()
}

unsafe fn read_c_str<'a>(ptr: *const c_char) -> Result<&'a str, String> {
    if ptr.is_null() {
        return Err("null string pointer".to_string());
    }
    // SAFETY: Caller guarantees valid NUL-terminated UTF-8 string across FFI call.
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map_err(|_| "invalid UTF-8 string".to_string())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn quack_mobile_create(
    config_json: *const c_char,
    event_cb: QuackMobileEventCallback,
    audio_cb: QuackMobileAudioCallback,
    user_data: *mut c_void,
) -> *mut QuackMobileHandle {
    let Ok(cfg_str) = (unsafe { read_c_str(config_json) }) else {
        return std::ptr::null_mut();
    };
    let Ok(cfg) = serde_json::from_str::<MobileEngineConfig>(cfg_str) else {
        return std::ptr::null_mut();
    };
    match QuackMobileHandle::new(cfg, event_cb, audio_cb, user_data) {
        Ok(handle) => Box::into_raw(Box::new(handle)),
        Err(_) => std::ptr::null_mut(),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn quack_mobile_destroy(handle: *mut QuackMobileHandle) {
    if handle.is_null() {
        return;
    }
    // SAFETY: Ownership transfers back from C caller; drop stops any live turn cleanly.
    drop(unsafe { Box::from_raw(handle) });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn quack_mobile_start_voice_turn(
    handle: *mut QuackMobileHandle,
    options_json: *const c_char,
) -> *mut c_char {
    if handle.is_null() {
        return into_c_string(json!({ "ok": false, "error": "null handle" }));
    }
    let h = unsafe { &*handle };
    let opts: StartVoiceTurnOptions = match unsafe { read_c_str(options_json) }
        .and_then(|s| serde_json::from_str(s).map_err(|e| e.to_string()))
    {
        Ok(o) => o,
        Err(e) => return into_c_string(json!({ "ok": false, "error": e })),
    };
    match h.start_voice_turn(opts) {
        Ok(turn_id) => into_c_string(json!({ "ok": true, "turn_id": turn_id })),
        Err(e) => into_c_string(json!({ "ok": false, "error": e })),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn quack_mobile_push_mic_pcm16(
    handle: *mut QuackMobileHandle,
    samples: *const i16,
    sample_count: usize,
) -> i32 {
    if handle.is_null() || samples.is_null() || sample_count == 0 {
        return -1;
    }
    let h = unsafe { &*handle };
    let buf = unsafe { slice::from_raw_parts(samples, sample_count) };
    h.push_mic_pcm16(buf)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn quack_mobile_push_video_jpeg(
    handle: *mut QuackMobileHandle,
    jpeg_bytes: *const u8,
    byte_len: usize,
) -> i32 {
    if handle.is_null() || jpeg_bytes.is_null() || byte_len == 0 {
        return -1;
    }
    let h = unsafe { &*handle };
    let buf = unsafe { slice::from_raw_parts(jpeg_bytes, byte_len) };
    h.push_video_jpeg(buf)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn quack_mobile_commit_audio(handle: *mut QuackMobileHandle) {
    if !handle.is_null() {
        unsafe { &*handle }.commit_audio();
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn quack_mobile_activate_voice_turn(
    handle: *mut QuackMobileHandle,
    turn_id: u64,
) -> i32 {
    if handle.is_null() || !unsafe { &*handle }.activate_voice_turn(turn_id) {
        return -1;
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn quack_mobile_send_text_turn(
    handle: *mut QuackMobileHandle,
    text_utf8: *const c_char,
) -> *mut c_char {
    if handle.is_null() {
        return into_c_string(json!({ "ok": false, "error": "null handle" }));
    }
    let h = unsafe { &*handle };
    match unsafe { read_c_str(text_utf8) }.and_then(|t| h.send_text_turn(t)) {
        Ok(()) => into_c_string(json!({ "ok": true })),
        Err(e) => into_c_string(json!({ "ok": false, "error": e })),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn quack_mobile_interrupt(handle: *mut QuackMobileHandle) {
    if !handle.is_null() {
        unsafe { &*handle }.interrupt();
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn quack_mobile_stop_voice_turn(
    handle: *mut QuackMobileHandle,
    turn_id: u64,
) {
    if !handle.is_null() {
        unsafe { &*handle }.stop_voice_turn(turn_id);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn quack_mobile_set_home_peer(
    handle: *mut QuackMobileHandle,
    peer_json: *const c_char,
) -> *mut c_char {
    if handle.is_null() {
        return into_c_string(json!({ "ok": false, "error": "null handle" }));
    }
    let h = unsafe { &*handle };
    if peer_json.is_null() {
        let _ = h.set_home_peer(None);
        return into_c_string(json!({ "ok": true }));
    }
    let parsed: Result<Option<HomePeerEndpoint>, String> = unsafe { read_c_str(peer_json) }
        .and_then(|s| serde_json::from_str(s).map_err(|e| e.to_string()));
    match parsed.and_then(|p| h.set_home_peer(p)) {
        Ok(()) => into_c_string(json!({ "ok": true })),
        Err(e) => into_c_string(json!({ "ok": false, "error": e })),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn quack_mobile_sync_from_home(
    handle: *mut QuackMobileHandle,
) -> *mut c_char {
    if handle.is_null() {
        return into_c_string(json!({ "ok": false, "error": "null handle" }));
    }
    let h = unsafe { &*handle };
    match h.sync_from_home() {
        Ok(val) => into_c_string(val),
        Err(e) => into_c_string(json!({ "ok": false, "error": e })),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn quack_mobile_invoke_tool(
    handle: *mut QuackMobileHandle,
    tool_name: *const c_char,
    args_json: *const c_char,
) -> *mut c_char {
    if handle.is_null() {
        return into_c_string(json!({ "ok": false, "error": "null handle" }));
    }
    let h = unsafe { &*handle };
    let name = match unsafe { read_c_str(tool_name) } {
        Ok(s) => s,
        Err(e) => return into_c_string(json!({ "ok": false, "error": e })),
    };
    let args: Value = unsafe { read_c_str(args_json) }
        .ok()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_else(|| json!({}));
    match h.invoke_tool(name, args) {
        Ok(output) => into_c_string(json!({ "ok": true, "output": output })),
        Err(e) => into_c_string(json!({ "ok": false, "error": e })),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn quack_mobile_recent_traces(
    handle: *mut QuackMobileHandle,
    limit: u32,
) -> *mut c_char {
    if handle.is_null() {
        return into_c_string(json!([]));
    }
    let h = unsafe { &*handle };
    into_c_string(h.recent_traces(limit as usize))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn quack_mobile_string_free(ptr: *mut c_char) {
    if !ptr.is_null() {
        // SAFETY: Pointer was allocated by `CString::into_raw` inside this crate.
        unsafe { drop(CString::from_raw(ptr)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quack_agent::mobile_priority::{SyncedHomeEntity, WakePhaseSnapshot};

    #[test]
    fn mobile_engine_applies_sync_bundle_and_executes_local_tools_standalone() {
        let dir = tempfile::tempdir().unwrap();
        let engine = QuackMobileHandle::new(
            MobileEngineConfig {
                data_dir: dir.path().to_string_lossy().into_owned(),
                unit_id: Some("ios-test-1".into()),
                friendly_name: Some("Test iPhone".into()),
                ui_language: Some("en".into()),
                spoken_languages: Some(vec!["en".into(), "he".into()]),
            },
            None,
            None,
            std::ptr::null_mut(),
        )
        .unwrap();

        let bundle = MobileSyncBundle {
            schema_version: 1,
            unit_id: "unit-kitchen".into(),
            friendly_name: "Kitchen".into(),
            room: Some("Kitchen".into()),
            ui_language: "en".into(),
            spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
            voice_name: "Kore".into(),
            home_assistant_connected: true,
            home_entities: vec![SyncedHomeEntity {
                entity_id: "light.kitchen_main".into(),
                friendly_name: "Kitchen Light".into(),
                state: "off".into(),
                area_name: Some("Kitchen".into()),
            }],
            household_memory_facts: vec!["Family prefers Celsius temperatures".into()],
            active_timers: vec![],
            wake_phase: WakePhaseSnapshot::Idle,
            synced_at_unix_ms: 42,
        };

        let merged = engine.apply_sync_bundle(&bundle).unwrap();
        assert_eq!(merged, 1);
        assert_eq!(engine.runtime.ctx.cached_home_entities().len(), 1);
        assert_eq!(
            engine.runtime.ctx.locale().spoken_languages,
            vec!["en", "he", "ru"]
        );

        // Standalone local timer works with zero home display paired.
        let res = engine
            .invoke_tool("timer.set", json!({ "seconds": 90, "label": "Pasta" }))
            .unwrap();
        assert!(res.get("timer").is_some() || res.get("id").is_some());

        // Video JPEG rejects non-JPEG bytes cleanly and fails closed when no turn is active.
        assert_eq!(engine.push_video_jpeg(b"not-a-jpeg"), -3);
        assert_eq!(engine.push_video_jpeg(&[0xFF, 0xD8, 0xFF, 0xD9]), -1);
    }

    struct MockTimeoutVoiceSession {
        script: Mutex<std::collections::VecDeque<Result<Option<VoiceEvent>, String>>>,
        mic_chunks: Mutex<usize>,
    }

    #[async_trait::async_trait]
    impl VoiceSession for MockTimeoutVoiceSession {
        fn backend_name(&self) -> &'static str {
            "mock-timeout"
        }

        async fn send_pcm16_16k(&self, _pcm_bytes: &[u8]) -> Result<(), String> {
            *self.mic_chunks.lock().unwrap() += 1;
            Ok(())
        }

        async fn commit_audio(&self) -> Result<(), String> {
            Ok(())
        }

        async fn send_text(&self, _text: &str) -> Result<(), String> {
            Ok(())
        }

        async fn send_tool_response(&self, _: &str, _: &str, _: Value) -> Result<(), String> {
            Ok(())
        }

        async fn interrupt(&self) -> Result<(), String> {
            Ok(())
        }

        async fn next_event(&self, _timeout: Duration) -> Result<Option<VoiceEvent>, String> {
            if let Some(item) = self.script.lock().unwrap().pop_front() {
                return item;
            }
            Ok(None)
        }

        async fn close(&self) -> Result<(), String> {
            Ok(())
        }
    }

    #[derive(Default)]
    pub(super) struct CaptureState {
        pub(super) events: Mutex<Vec<Value>>,
        pub(super) audio_samples: Mutex<usize>,
    }

    pub(super) unsafe extern "C" fn capture_event_cb(
        json_ptr: *const c_char,
        user_data: *mut c_void,
    ) {
        let state = unsafe { &*(user_data as *const CaptureState) };
        if let Ok(raw) = unsafe { CStr::from_ptr(json_ptr) }.to_str()
            && let Ok(val) = serde_json::from_str::<Value>(raw)
        {
            state.events.lock().unwrap().push(val);
        }
    }

    pub(super) unsafe extern "C" fn capture_audio_cb(
        _samples: *const i16,
        sample_count: usize,
        user_data: *mut c_void,
    ) {
        let state = unsafe { &*(user_data as *const CaptureState) };
        *state.audio_samples.lock().unwrap() += sample_count;
    }

    #[test]
    fn session_loop_survives_next_event_timeouts_and_delivers_audio_and_captions() {
        let dir = tempfile::tempdir().unwrap();
        let rt_cfg = QuackRuntimeConfig::new(dir.path().to_path_buf());
        let runtime = QuackRuntime::new(rt_cfg).unwrap();
        let home_peer = Mutex::new(None);
        let http = build_http_client().unwrap();

        let cap = Box::new(CaptureState {
            events: Mutex::new(Vec::new()),
            audio_samples: Mutex::new(0),
        });
        let cap_ptr = (&*cap as *const CaptureState) as *mut c_void;
        let sink = CallbackSink {
            event_cb: Some(capture_event_cb),
            audio_cb: Some(capture_audio_cb),
            user_data: cap_ptr as usize,
            turn_open: None,
        };

        let mock = Arc::new(MockTimeoutVoiceSession {
            script: Mutex::new(std::collections::VecDeque::from([
                Err("tungstenite next_event timed out".to_string()),
                Err("tungstenite next_event timed out".to_string()),
                Ok(Some(VoiceEvent::AudioPcm24k(vec![0u8; 480]))),
                Ok(Some(VoiceEvent::OutputTranscript(
                    "Hello from Quack!".into(),
                ))),
                Ok(Some(VoiceEvent::TurnComplete)),
                Ok(None),
            ])),
            mic_chunks: Mutex::new(0),
        });

        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (_tx, rx) = mpsc::channel(16);
        let mut trace = ActiveTurnTimer::start(1, 1);

        tokio_rt.block_on(run_voice_session_loop(
            Arc::clone(&mock),
            1,
            &mut trace,
            None,
            rx,
            false,
            &runtime,
            &home_peer,
            &http,
            &sink,
        ));

        let events = cap.events.lock().unwrap();
        let errors: Vec<_> = events.iter().filter(|e| e["type"] == "error").collect();
        assert!(
            errors.is_empty(),
            "idle next_event timeouts must never emit errors: {errors:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| e["type"] == "output_caption" && e["text"] == "Hello from Quack!"),
            "expected output caption after surviving timeouts; got: {events:?}"
        );
        assert_eq!(*cap.audio_samples.lock().unwrap(), 240);
    }

    struct StalledThinkingSession;

    #[async_trait::async_trait]
    impl VoiceSession for StalledThinkingSession {
        fn backend_name(&self) -> &'static str {
            "mock-stalled"
        }
        async fn send_pcm16_16k(&self, _pcm: &[u8]) -> Result<(), String> {
            Ok(())
        }
        async fn commit_audio(&self) -> Result<(), String> {
            Ok(())
        }
        async fn send_text(&self, _text: &str) -> Result<(), String> {
            Ok(())
        }
        async fn send_tool_response(&self, _: &str, _: &str, _: Value) -> Result<(), String> {
            Ok(())
        }
        async fn interrupt(&self) -> Result<(), String> {
            Ok(())
        }
        async fn next_event(&self, timeout: Duration) -> Result<Option<VoiceEvent>, String> {
            tokio::time::sleep(timeout).await;
            Err("tungstenite next_event timed out".to_string())
        }
        async fn close(&self) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn stalled_thinking_turn_times_out_so_room_claim_is_released() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = QuackRuntime::new(QuackRuntimeConfig::new(dir.path().to_path_buf())).unwrap();
        let home_peer = Mutex::new(None);
        let http = build_http_client().unwrap();
        let cap = Box::new(CaptureState::default());
        let cap_ptr = (&*cap as *const CaptureState) as *mut c_void;
        let sink = CallbackSink {
            event_cb: Some(capture_event_cb),
            audio_cb: Some(capture_audio_cb),
            user_data: cap_ptr as usize,
            turn_open: None,
        };
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (_tx, rx) = mpsc::channel(16);
        let mut trace = ActiveTurnTimer::start(1, 1);

        let status = tokio_rt.block_on(run_voice_session_loop_with_timeouts(
            Arc::new(StalledThinkingSession),
            7,
            &mut trace,
            Some("What time is it?".into()),
            rx,
            false,
            &runtime,
            &home_peer,
            &http,
            &sink,
            Duration::from_millis(80),
            Duration::from_millis(20),
        ));
        assert_eq!(status, "thinking_timeout");
        let events = cap.events.lock().unwrap();
        assert!(
            events
                .iter()
                .any(|e| e["type"] == "error" && e["message"] == "voice response timed out"),
            "expected thinking timeout error event; got: {events:?}"
        );
    }

    struct PartialThenStallSession {
        script: Mutex<std::collections::VecDeque<VoiceEvent>>,
        hang_tool_response: bool,
    }

    #[async_trait::async_trait]
    impl VoiceSession for PartialThenStallSession {
        fn backend_name(&self) -> &'static str {
            "mock-partial-stall"
        }
        async fn send_pcm16_16k(&self, _pcm: &[u8]) -> Result<(), String> {
            Ok(())
        }
        async fn commit_audio(&self) -> Result<(), String> {
            Ok(())
        }
        async fn send_text(&self, _text: &str) -> Result<(), String> {
            Ok(())
        }
        async fn send_tool_response(&self, _: &str, _: &str, _: Value) -> Result<(), String> {
            if self.hang_tool_response {
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
            Ok(())
        }
        async fn interrupt(&self) -> Result<(), String> {
            Ok(())
        }
        async fn next_event(&self, timeout: Duration) -> Result<Option<VoiceEvent>, String> {
            if let Some(ev) = self.script.lock().unwrap().pop_front() {
                return Ok(Some(ev));
            }
            tokio::time::sleep(timeout).await;
            Err("tungstenite next_event timed out".to_string())
        }
        async fn close(&self) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn partial_reply_and_stalled_tool_response_time_out_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = QuackRuntime::new(QuackRuntimeConfig::new(dir.path().to_path_buf())).unwrap();
        let home_peer = Mutex::new(None);
        let http = build_http_client().unwrap();
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        for (label, events, hang_tool_response) in [
            (
                "partial_caption",
                vec![VoiceEvent::OutputTranscript("Sure, ".into())],
                false,
            ),
            (
                "partial_audio_speaking",
                vec![VoiceEvent::AudioPcm24k(vec![0u8; 480])],
                false,
            ),
            (
                "stalled_tool_write",
                vec![VoiceEvent::ToolCall {
                    call_id: "c1".into(),
                    name: "clock_now".into(),
                    arguments: json!({}),
                }],
                true,
            ),
        ] {
            let cap = Box::new(CaptureState::default());
            let cap_ptr = (&*cap as *const CaptureState) as *mut c_void;
            let sink = CallbackSink {
                event_cb: Some(capture_event_cb),
                audio_cb: Some(capture_audio_cb),
                user_data: cap_ptr as usize,
                turn_open: None,
            };
            let (_tx, rx) = mpsc::channel(16);
            let mut trace = ActiveTurnTimer::start(1, 1);
            let status = tokio_rt.block_on(run_voice_session_loop_with_timeouts(
                Arc::new(PartialThenStallSession {
                    script: Mutex::new(events.into()),
                    hang_tool_response,
                }),
                9,
                &mut trace,
                Some("Hello".into()),
                rx,
                false,
                &runtime,
                &home_peer,
                &http,
                &sink,
                Duration::from_millis(80),
                Duration::from_millis(20),
            ));
            assert_eq!(status, "thinking_timeout", "{label} must time out cleanly");
        }
    }

    #[test]
    fn stalled_connect_upgrade_times_out_cleanly() {
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let res: Result<(), (&'static str, String)> = tokio_rt.block_on(connect_session_bounded(
            std::future::pending::<Result<(), String>>(),
            Duration::from_millis(40),
        ));
        assert_eq!(
            res,
            Err(("connect_timeout", "voice connect timed out".to_string()))
        );
    }

    #[test]
    fn input_speech_ended_after_first_audio_never_downgrades_speaking_to_thinking() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = QuackRuntime::new(QuackRuntimeConfig::new(dir.path().to_path_buf())).unwrap();
        let home_peer = Mutex::new(None);
        let http = build_http_client().unwrap();
        let cap = Box::new(CaptureState::default());
        let cap_ptr = (&*cap as *const CaptureState) as *mut c_void;
        let sink = CallbackSink {
            event_cb: Some(capture_event_cb),
            audio_cb: Some(capture_audio_cb),
            user_data: cap_ptr as usize,
            turn_open: None,
        };
        let mock = Arc::new(MockTimeoutVoiceSession {
            script: Mutex::new(std::collections::VecDeque::from([
                Ok(Some(VoiceEvent::AudioPcm24k(vec![0u8; 480]))),
                Ok(Some(VoiceEvent::InputSpeechEnded)),
                Ok(Some(VoiceEvent::AudioPcm24k(vec![0u8; 480]))),
                Ok(Some(VoiceEvent::TurnComplete)),
                Ok(None),
            ])),
            mic_chunks: Mutex::new(0),
        });
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (_tx, rx) = mpsc::channel(16);
        let mut trace = ActiveTurnTimer::start(1, 1);

        tokio_rt.block_on(run_voice_session_loop(
            mock,
            11,
            &mut trace,
            None,
            rx,
            false,
            &runtime,
            &home_peer,
            &http,
            &sink,
        ));

        let states: Vec<String> = cap
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "state")
            .filter_map(|e| e["state"].as_str().map(str::to_string))
            .collect();
        assert!(
            !states.iter().any(|s| s == "thinking"),
            "InputSpeechEnded arriving after AudioPcm24k must never emit thinking: {states:?}"
        );
        assert!(
            states.iter().any(|s| s == "speaking"),
            "expected speaking state: {states:?}"
        );
    }

    #[test]
    #[ignore = "Live 0 dB E2E test requiring GEMINI_API_KEY in env or ~/.config/quack/secrets.env"]
    fn live_e2e_gemini_voice_turn_0db() {
        let mut api_key = std::env::var("GEMINI_API_KEY")
            .or_else(|_| std::env::var("GOOGLE_API_KEY"))
            .unwrap_or_default();
        if api_key.trim().is_empty()
            && let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
            && let Ok(raw) = std::fs::read_to_string(home.join(".config/quack/secrets.env"))
        {
            for line in raw.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = trimmed.split_once('=') {
                    let k = k.trim();
                    let v = v.trim().trim_matches('"').trim_matches('\'');
                    if matches!(k, "GEMINI_API_KEY" | "GOOGLE_API_KEY") && !v.is_empty() {
                        api_key = v.to_string();
                        break;
                    }
                }
            }
        }
        assert!(
            !api_key.trim().is_empty(),
            "GEMINI_API_KEY required for live 0 dB E2E test"
        );
        let dir = tempfile::tempdir().unwrap();
        let cap = Box::new(CaptureState {
            events: Mutex::new(Vec::new()),
            audio_samples: Mutex::new(0),
        });
        let cap_ptr = (&*cap as *const CaptureState) as *mut c_void;

        let engine = QuackMobileHandle::new(
            MobileEngineConfig {
                data_dir: dir.path().to_string_lossy().into_owned(),
                unit_id: Some("ios-live-e2e".into()),
                friendly_name: Some("iPhone E2E".into()),
                ui_language: Some("en".into()),
                spoken_languages: Some(vec!["en".into(), "he".into()]),
            },
            Some(capture_event_cb),
            Some(capture_audio_cb),
            cap_ptr,
        )
        .unwrap();

        let display = super::ownership_tests::Display::pair(&engine, "Kitchen");
        let tid = engine
            .start_voice_turn(StartVoiceTurnOptions {
                api_key,
                model: None,
                voice: None,
                trigger: Some("tap".into()),
                initial_text: None,
                peers: vec![display.peer.clone()],
                claim_id: "1c271d18-8034-4714-b928-b01d7958c74a".into(),
            })
            .unwrap()
            .expect("phone admitted");
        assert!(
            display
                .runtime
                .ctx
                .wake_arbitration
                .try_begin_local()
                .is_none()
        );
        assert!(engine.activate_voice_turn(tid));

        // Wait until listening, then stream 1.2s of silent 16 kHz PCM frames (must survive well past 250ms!).
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            let events = cap.events.lock().unwrap();
            if events.iter().any(|e| e["type"] == "error") {
                panic!("live connect error: {:?}", *events);
            }
            if events
                .iter()
                .any(|e| e["type"] == "state" && e["state"] == "listening")
            {
                break;
            }
            drop(events);
            std::thread::sleep(Duration::from_millis(50));
        }
        let silent_20ms = [0i16; 320];
        for _ in 0..60 {
            assert_eq!(engine.push_mic_pcm16(&silent_20ms), 0);
            std::thread::sleep(Duration::from_millis(20));
        }

        // Now send a live text prompt over the open session and verify real 24 kHz audio + caption!
        engine
            .send_text_turn("Reply with exactly three words: Quack is ready.")
            .unwrap();

        let reply_start = Instant::now();
        while reply_start.elapsed() < Duration::from_secs(20) {
            let events = cap.events.lock().unwrap();
            if events.iter().any(|e| e["type"] == "error") {
                panic!("live session error: {:?}", *events);
            }
            if events.iter().any(|e| e["type"] == "turn_complete") {
                break;
            }
            drop(events);
            std::thread::sleep(Duration::from_millis(100));
        }

        engine.stop_voice_turn(tid);
        super::ownership_tests::wait_for(|| {
            display
                .runtime
                .ctx
                .wake_arbitration
                .try_begin_local()
                .is_some()
        });

        let events = cap.events.lock().unwrap();
        let errors: Vec<_> = events.iter().filter(|e| e["type"] == "error").collect();
        let captions: String = events
            .iter()
            .filter(|e| e["type"] == "output_caption")
            .filter_map(|e| e["text"].as_str())
            .collect();
        let audio_samples = *cap.audio_samples.lock().unwrap();
        assert!(errors.is_empty(), "unexpected live errors: {errors:?}");
        assert!(
            audio_samples > 0,
            "expected real 24 kHz PCM audio from Gemini Live; events={events:?}"
        );
        assert!(
            !captions.trim().is_empty(),
            "expected non-empty output caption; events={events:?}"
        );
        eprintln!(
            "LIVE 0 dB E2E PASS: {audio_samples} PCM24k samples ({:.2}s), caption={captions:?}",
            audio_samples as f64 / 24000.0
        );
    }

    #[test]
    #[ignore = "Live 0 dB spoken-PCM E2E test requiring GEMINI_API_KEY and QUACK_TEST_WAV (16kHz mono PCM16 WAV)"]
    fn live_e2e_gemini_spoken_pcm_0db() {
        let wav_path = std::env::var("QUACK_TEST_WAV")
            .unwrap_or_else(|_| "/tmp/quack-voice-probe.wav".to_string());
        let raw_wav = std::fs::read(&wav_path).expect("read QUACK_TEST_WAV");
        let data_pos = raw_wav
            .windows(4)
            .position(|w| w == b"data")
            .expect("WAV data chunk")
            + 8;
        let pcm_bytes = &raw_wav[data_pos..];
        let samples: Vec<i16> = pcm_bytes
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert!(samples.len() > 3200, "spoken WAV too short");

        let mut api_key = std::env::var("GEMINI_API_KEY")
            .or_else(|_| std::env::var("GOOGLE_API_KEY"))
            .unwrap_or_default();
        if api_key.trim().is_empty()
            && let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
            && let Ok(raw) = std::fs::read_to_string(home.join(".config/quack/secrets.env"))
        {
            for line in raw.lines() {
                let trimmed = line.trim();
                if let Some((k, v)) = trimmed.split_once('=') {
                    let k = k.trim();
                    let v = v.trim().trim_matches('"').trim_matches('\'');
                    if matches!(k, "GEMINI_API_KEY" | "GOOGLE_API_KEY") && !v.is_empty() {
                        api_key = v.to_string();
                        break;
                    }
                }
            }
        }
        assert!(!api_key.trim().is_empty(), "GEMINI_API_KEY required");

        let dir = tempfile::tempdir().unwrap();
        let cap = Box::new(CaptureState::default());
        let cap_ptr = (&*cap as *const CaptureState) as *mut c_void;
        let engine = QuackMobileHandle::new(
            MobileEngineConfig {
                data_dir: dir.path().to_string_lossy().into_owned(),
                unit_id: Some("ios-spoken-e2e".into()),
                friendly_name: Some("iPhone Spoken E2E".into()),
                ui_language: Some("en".into()),
                spoken_languages: Some(vec!["en".into(), "he".into()]),
            },
            Some(capture_event_cb),
            Some(capture_audio_cb),
            cap_ptr,
        )
        .unwrap();

        let tid = engine
            .start_voice_turn(StartVoiceTurnOptions {
                api_key,
                model: None,
                voice: None,
                trigger: Some("tap".into()),
                initial_text: None,
                peers: vec![],
                claim_id: "2c271d18-8034-4714-b928-b01d7958c74b".into(),
            })
            .unwrap()
            .expect("phone admitted");
        assert!(engine.activate_voice_turn(tid));

        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            let events = cap.events.lock().unwrap();
            if events.iter().any(|e| e["type"] == "error") {
                panic!("live connect error: {:?}", *events);
            }
            if events
                .iter()
                .any(|e| e["type"] == "state" && e["state"] == "listening")
            {
                break;
            }
            drop(events);
            std::thread::sleep(Duration::from_millis(50));
        }

        for chunk in samples.chunks(320) {
            assert_eq!(engine.push_mic_pcm16(chunk), 0);
            std::thread::sleep(Duration::from_millis(20));
        }
        let silence = [0i16; 320];
        for _ in 0..100 {
            let _ = engine.push_mic_pcm16(&silence);
            std::thread::sleep(Duration::from_millis(20));
            let events = cap.events.lock().unwrap();
            if events.iter().any(|e| e["type"] == "turn_complete") {
                break;
            }
        }

        let wait_start = Instant::now();
        while wait_start.elapsed() < Duration::from_secs(15) {
            let events = cap.events.lock().unwrap();
            if events.iter().any(|e| e["type"] == "error") {
                panic!("live spoken error: {:?}", *events);
            }
            if events.iter().any(|e| e["type"] == "turn_complete") {
                break;
            }
            drop(events);
            std::thread::sleep(Duration::from_millis(100));
        }

        engine.stop_voice_turn(tid);
        let events = cap.events.lock().unwrap();
        let captions: String = events
            .iter()
            .filter(|e| e["type"] == "output_caption")
            .filter_map(|e| e["text"].as_str())
            .collect();
        let heard: String = events
            .iter()
            .filter(|e| e["type"] == "input_caption")
            .filter_map(|e| e["text"].as_str())
            .collect();
        let audio_samples = *cap.audio_samples.lock().unwrap();
        assert!(audio_samples > 0, "expected 24 kHz reply audio from spoken PCM; events={events:?}");
        eprintln!(
            "LIVE SPOKEN PCM E2E PASS: heard={heard:?}, reply={captions:?}, audio_samples={audio_samples} ({:.2}s)",
            audio_samples as f64 / 24000.0
        );
    }
}

#[cfg(test)]
mod ownership_tests;
