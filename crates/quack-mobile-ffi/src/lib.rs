// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! MIT-licensed C ABI staticlib exposing Project Quack's pure-Rust voice harness to iOS Swift.
//!
//! Runs the exact same `QuackRuntime`, `PromptAssembler`, `VoiceFacade` (`<= 6.8 KB`),
//! `TungsteniteGeminiLiveSession`, `SessionManager`, `DuplexTurnController`, `HouseholdMemory`,
//! `TraceStore`, `WakeArbitrationTracker`, and `SoundRoutingDecision` locally on iPhone.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::PathBuf;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use quack_agent::duplex::{
    DuplexTurnController, FollowupPolicy, MediaSourceId, ToolTurnOutcome, TurnClosurePolicy,
    classify_turn_closure,
};
use quack_agent::mobile_priority::{
    DeviceClass, MOBILE_ARBITRATION_TIMEOUT_MS, MobileProximityContext, MobileSyncBundle,
    MobileWakeDecision, SoundRoutingDecision, WakeArbitrationReply, WakeClaimRequest,
    WakePhaseSnapshot, decide_mobile_wake, route_mobile_tool_call,
};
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
use tokio::sync::{Notify, mpsc};

pub type QuackMobileEventCallback = Option<unsafe extern "C" fn(*const c_char, *mut c_void)>;
pub type QuackMobileAudioCallback = Option<unsafe extern "C" fn(*const i16, usize, *mut c_void)>;

#[derive(Clone, Copy)]
struct CallbackSink {
    event_cb: QuackMobileEventCallback,
    audio_cb: QuackMobileAudioCallback,
    user_data: usize,
}

impl CallbackSink {
    fn emit_event(&self, payload: &Value) {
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
        unsafe { cb(samples.as_ptr(), samples.len(), self.user_data as *mut c_void) };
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

#[derive(Debug, Clone, Deserialize)]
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HomePeerEndpoint {
    pub unit_id: String,
    pub friendly_name: String,
    pub base_url: String,
    pub bearer_token: String,
    #[serde(default = "default_true")]
    pub is_lan: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct ArbitrationPeerInput {
    pub unit_id: String,
    pub friendly_name: String,
    pub base_url: String,
    pub bearer_token: String,
}

enum VoiceControlMsg {
    MicPcm16(Vec<u8>),
    VideoJpeg(Vec<u8>),
    CommitAudio,
    SendText(String),
    Interrupt,
    Stop,
}

struct ActiveTurnChannel {
    turn_id: u64,
    tx: mpsc::Sender<VoiceControlMsg>,
    stopped: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
}

fn is_next_event_timeout(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("timed out") || lower.contains("timeout")
}

pub struct QuackMobileHandle {
    tokio_rt: Runtime,
    runtime: Arc<QuackRuntime>,
    duplex: Arc<Mutex<DuplexTurnController<MediaSourceId>>>,
    proximity: Arc<Mutex<MobileProximityContext>>,
    device_class: Arc<Mutex<DeviceClass>>,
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

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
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
        let mobile_uid = cfg
            .unit_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("ios-{}", runtime.ctx.family_link.unit_id()));
        let mobile_name = cfg
            .friendly_name
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "iPhone".to_string());
        runtime
            .ctx
            .wake_arbitration
            .update_identity(&mobile_uid, &mobile_name);

        let http = build_http_client()?;
        Ok(Self {
            tokio_rt,
            runtime,
            duplex: Arc::new(Mutex::new(DuplexTurnController::new(FollowupPolicy::default()))),
            proximity: Arc::new(Mutex::new(MobileProximityContext {
                prefer_nearby_display_for_sound: true,
                ..MobileProximityContext::default()
            })),
            device_class: Arc::new(Mutex::new(DeviceClass::Mobile)),
            home_peer: Arc::new(Mutex::new(None)),
            active_turn: Arc::new(Mutex::new(None)),
            http,
            sink: CallbackSink {
                event_cb,
                audio_cb,
                user_data: user_data as usize,
            },
        })
    }

    pub fn set_proximity(&self, ctx: MobileProximityContext) {
        *self.proximity.lock().unwrap() = ctx;
    }

    pub fn set_device_class(&self, class: DeviceClass) {
        *self.device_class.lock().unwrap() = class;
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

    pub fn arbitrate_wake(
        &self,
        peers: Vec<ArbitrationPeerInput>,
        acoustic_rms_dbfs: Option<f32>,
    ) -> MobileWakeDecision {
        if peers.is_empty() {
            return MobileWakeDecision::ProceedLocal;
        }
        let (uid, name, _, _, _, _) = self.runtime.ctx.wake_arbitration.snapshot();
        let dev_class = *self.device_class.lock().unwrap();
        let claim = WakeClaimRequest {
            unit_id: uid,
            friendly_name: name,
            device_class: dev_class,
            priority: dev_class.default_priority(),
            wake_unix_ms: now_unix_ms(),
            acoustic_rms_dbfs,
        };
        let http = self.http.clone();
        let claim_clone = claim.clone();
        let replies: Vec<WakeArbitrationReply> = self.tokio_rt.block_on(async move {
            let mut set = tokio::task::JoinSet::new();
            for peer in peers {
                let Ok(base) = sanitize_peer_base_url(&peer.base_url) else {
                    continue;
                };
                let client = http.clone();
                let req_body = claim_clone.clone();
                set.spawn(async move {
                    let url = format!("{base}/api/wake/arbitrate");
                    let fut = client
                        .post(&url)
                        .bearer_auth(&peer.bearer_token)
                        .json(&req_body)
                        .timeout(Duration::from_millis(MOBILE_ARBITRATION_TIMEOUT_MS))
                        .send();
                    let resp = tokio::time::timeout(
                        Duration::from_millis(MOBILE_ARBITRATION_TIMEOUT_MS),
                        fut,
                    )
                    .await
                    .ok()?
                    .ok()?;
                    if !resp.status().is_success() {
                        return None;
                    }
                    resp.json::<WakeArbitrationReply>().await.ok()
                });
            }
            let mut collected = Vec::new();
            while let Some(res) = set.join_next().await {
                if let Ok(Some(reply)) = res {
                    collected.push(reply);
                }
            }
            collected
        });

        let decision = decide_mobile_wake(&claim, &replies);
        if let MobileWakeDecision::YieldToDisplay {
            ref unit_id,
            ref friendly_name,
            ref reason,
        } = decision
        {
            self.sink.emit_event(&json!({
                "type": "yielded",
                "unit_id": unit_id,
                "friendly_name": friendly_name,
                "reason": reason,
            }));
        }
        decision
    }

    pub fn invoke_tool_routed(&self, tool_name: &str, args: Value) -> Result<Value, String> {
        let rt = Arc::clone(&self.runtime);
        let prox = self.proximity.lock().unwrap().clone();
        let peer = self.home_peer.lock().unwrap().clone();
        let http = self.http.clone();
        let tool_owned = tool_name.to_string();
        self.tokio_rt.block_on(async move {
            execute_mobile_tool(&rt, &http, &prox, peer.as_ref(), &tool_owned, args).await
        })
    }

    pub fn start_voice_turn(&self, opts: StartVoiceTurnOptions) -> Result<u64, String> {
        let api_key = opts.api_key.trim().to_string();
        if api_key.is_empty() {
            return Err("missing Gemini API key".to_string());
        }
        self.stop_voice_turn();

        let turn_id = self.runtime.ctx.sessions.begin_turn();
        let presentation_id = self.runtime.ctx.sessions.current_presentation_id();
        let trigger = opts
            .trigger
            .as_deref()
            .unwrap_or("tap")
            .to_string();
        let is_wake = trigger == "wake";
        {
            let mut d = self.duplex.lock().unwrap();
            d.start_listening_for(Instant::now(), is_wake);
        }
        self.runtime
            .ctx
            .wake_arbitration
            .set_phase(WakePhaseSnapshot::Listening);

        let (tx, rx) = mpsc::channel::<VoiceControlMsg>(128);
        let stopped = Arc::new(AtomicBool::new(false));
        let stop_notify = Arc::new(Notify::new());
        *self.active_turn.lock().unwrap() = Some(ActiveTurnChannel {
            turn_id,
            tx,
            stopped: Arc::clone(&stopped),
            stop_notify: Arc::clone(&stop_notify),
        });

        let runtime = Arc::clone(&self.runtime);
        let duplex = Arc::clone(&self.duplex);
        let proximity = Arc::clone(&self.proximity);
        let home_peer = Arc::clone(&self.home_peer);
        let active_turn_slot = Arc::clone(&self.active_turn);
        let http = self.http.clone();
        let sink = self.sink;

        let model = opts
            .model
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_GEMINI_LIVE_MODEL.to_string());
        let voice = opts
            .voice
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_GEMINI_LIVE_VOICE.to_string());
        let initial_text = opts.initial_text.filter(|s| !s.trim().is_empty());

        self.tokio_rt.spawn(async move {
            sink.emit_event(&json!({
                "type": "state",
                "state": "connecting",
                "turn_id": turn_id,
                "trigger": trigger,
            }));

            let trace = ActiveTurnTimer::start(turn_id, presentation_id);
            let prompt = runtime.prompt_preview_cached(initial_text.as_deref());
            let tools = voice_facade_tool_definitions(&runtime);
            let resume_handle = runtime.ctx.sessions.resume_token();

            let cfg = VoiceSessionConfig {
                model,
                system_instruction: prompt,
                voice,
                tools,
                manual_vad: false,
            };
            let connect_opts = VoiceConnectOptions::default().with_resume_handle(resume_handle);

            let session = match TungsteniteGeminiLiveSession::connect_with_options(
                &api_key,
                cfg,
                connect_opts,
            )
            .await
            {
                Ok(s) => Arc::new(s),
                Err(e) => {
                    sink.emit_event(&json!({
                        "type": "error",
                        "turn_id": turn_id,
                        "message": e,
                    }));
                    runtime.ctx.traces.push(trace.finish("connect_error"));
                    runtime
                        .ctx
                        .wake_arbitration
                        .set_phase(WakePhaseSnapshot::Idle);
                    {
                        let mut slot = active_turn_slot.lock().unwrap();
                        if slot.as_ref().is_some_and(|a| a.turn_id == turn_id) {
                            *slot = None;
                        }
                    }
                    sink.emit_event(&json!({
                        "type": "state",
                        "state": "idle",
                        "turn_id": turn_id,
                    }));
                    return;
                }
            };

            run_voice_session_loop(
                session,
                turn_id,
                trace,
                initial_text,
                rx,
                stopped,
                stop_notify,
                runtime,
                duplex,
                proximity,
                home_peer,
                active_turn_slot,
                http,
                sink,
            )
            .await;
        });

        Ok(turn_id)
    }

    pub fn push_mic_pcm16(&self, samples: &[i16]) -> i32 {
        let tx = {
            let guard = self.active_turn.lock().unwrap();
            guard.as_ref().map(|a| a.tx.clone())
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
            guard.as_ref().map(|a| a.tx.clone())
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
        if let Some(tx) = self.active_turn.lock().unwrap().as_ref().map(|a| a.tx.clone()) {
            let _ = tx.try_send(VoiceControlMsg::CommitAudio);
        }
    }

    pub fn send_text_turn(&self, text: &str) -> Result<(), String> {
        let tx = {
            let guard = self.active_turn.lock().unwrap();
            guard.as_ref().map(|a| a.tx.clone())
        };
        let Some(tx) = tx else {
            return Err("no active voice turn".to_string());
        };
        tx.try_send(VoiceControlMsg::SendText(text.to_string()))
            .map_err(|_| "voice control queue full".to_string())
    }

    pub fn interrupt(&self) {
        if let Some(tx) = self.active_turn.lock().unwrap().as_ref().map(|a| a.tx.clone()) {
            let _ = tx.try_send(VoiceControlMsg::Interrupt);
        }
    }

    pub fn stop_voice_turn(&self) {
        if let Some(active) = self.active_turn.lock().unwrap().take() {
            active.stopped.store(true, Ordering::Release);
            let _ = active.tx.try_send(VoiceControlMsg::Stop);
            active.stop_notify.notify_waiters();
        }
    }

    pub fn recent_traces(&self, limit: usize) -> Value {
        let traces = self.runtime.ctx.traces.recent(limit.clamp(1, 50));
        serde_json::to_value(traces).unwrap_or_else(|_| json!([]))
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_voice_session_loop<S: VoiceSession + 'static>(
    session: Arc<S>,
    turn_id: u64,
    mut trace: ActiveTurnTimer,
    initial_text: Option<String>,
    mut rx: mpsc::Receiver<VoiceControlMsg>,
    stopped: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
    runtime: Arc<QuackRuntime>,
    duplex: Arc<Mutex<DuplexTurnController<MediaSourceId>>>,
    proximity: Arc<Mutex<MobileProximityContext>>,
    home_peer: Arc<Mutex<Option<HomePeerEndpoint>>>,
    active_turn_slot: Arc<Mutex<Option<ActiveTurnChannel>>>,
    http: reqwest::Client,
    sink: CallbackSink,
) {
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
        sink.emit_event(&json!({
            "type": "state",
            "state": "thinking",
            "turn_id": turn_id,
        }));
    }

    // Run uplink (mic PCM16, camera JPEGs, PTT commits, text turns, interrupts) on its own task
    // so 20 ms capture frames never cancel or starve `session.next_event(...)` on the receive path.
    let uplink_session = Arc::clone(&session);
    let uplink_stopped = Arc::clone(&stopped);
    let uplink_notify = Arc::clone(&stop_notify);
    let uplink_duplex = Arc::clone(&duplex);
    let uplink_runtime = Arc::clone(&runtime);
    let uplink_task = tokio::spawn(async move {
        while !uplink_stopped.load(Ordering::Acquire) {
            let Some(msg) = rx.recv().await else {
                break;
            };
            match msg {
                VoiceControlMsg::MicPcm16(bytes) => {
                    let allow = {
                        let d = uplink_duplex.lock().unwrap();
                        d.can_stream_mic_at(Instant::now(), true)
                    };
                    if allow && let Err(e) = uplink_session.send_pcm16_16k(&bytes).await {
                        sink.emit_event(&json!({ "type": "error", "turn_id": turn_id, "message": e }));
                        uplink_stopped.store(true, Ordering::Release);
                        uplink_notify.notify_waiters();
                        break;
                    }
                }
                VoiceControlMsg::VideoJpeg(jpeg) => {
                    if let Err(e) = uplink_session.send_video_jpeg(&jpeg).await {
                        sink.emit_event(&json!({ "type": "error", "turn_id": turn_id, "message": e }));
                    }
                }
                VoiceControlMsg::CommitAudio => {
                    if let Err(e) = uplink_session.commit_audio().await {
                        sink.emit_event(&json!({ "type": "error", "turn_id": turn_id, "message": e }));
                    } else {
                        let _ = uplink_duplex.lock().unwrap().on_thinking();
                        uplink_runtime
                            .ctx
                            .wake_arbitration
                            .set_phase(WakePhaseSnapshot::Thinking);
                        sink.emit_event(&json!({ "type": "state", "state": "thinking", "turn_id": turn_id }));
                    }
                }
                VoiceControlMsg::SendText(text) => {
                    if let Err(e) = uplink_session.send_text(&text).await {
                        sink.emit_event(&json!({ "type": "error", "turn_id": turn_id, "message": e }));
                    } else {
                        let _ = uplink_duplex.lock().unwrap().on_thinking();
                        sink.emit_event(&json!({ "type": "state", "state": "thinking", "turn_id": turn_id }));
                    }
                }
                VoiceControlMsg::Interrupt => {
                    let _ = uplink_duplex.lock().unwrap().on_interrupted(Instant::now());
                    let _ = uplink_session.interrupt().await;
                    sink.emit_event(&json!({ "type": "barge_in", "turn_id": turn_id }));
                    sink.emit_event(&json!({ "type": "state", "state": "listening", "turn_id": turn_id }));
                }
                VoiceControlMsg::Stop => {
                    uplink_stopped.store(true, Ordering::Release);
                    uplink_notify.notify_waiters();
                    break;
                }
            }
        }
    });

    let mut turn_outcomes: Vec<ToolTurnOutcome> = Vec::new();
    let mut final_status = "ok";
    let mut deadline_tick = tokio::time::interval(Duration::from_millis(250));
    deadline_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    while !stopped.load(Ordering::Acquire) {
        tokio::select! {
            biased;
            _ = stop_notify.notified() => {
                final_status = "stopped";
                break;
            }
            ev_res = session.next_event(Duration::from_secs(25)) => {
                match ev_res {
                    Ok(Some(VoiceEvent::AudioPcm24k(bytes))) => {
                        trace.mark_first_audio();
                        {
                            let mut d = duplex.lock().unwrap();
                            if !matches!(d.state(), quack_agent::duplex::DuplexState::Speaking { .. }) {
                                let _ = d.on_speaking(Instant::now(), true);
                                runtime.ctx.wake_arbitration.set_phase(WakePhaseSnapshot::Speaking);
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
                    Ok(Some(VoiceEvent::OutputTranscript(delta))) => {
                        if !delta.is_empty() {
                            sink.emit_event(&json!({
                                "type": "output_caption",
                                "turn_id": turn_id,
                                "text": delta,
                            }));
                        }
                    }
                    Ok(Some(VoiceEvent::ToolCall { call_id, name, arguments })) => {
                        trace.mark_tool_call();
                        let _ = duplex.lock().unwrap().on_thinking();
                        runtime.ctx.wake_arbitration.set_phase(WakePhaseSnapshot::Thinking);
                        sink.emit_event(&json!({ "type": "state", "state": "thinking", "turn_id": turn_id }));

                        let (canonical, canonical_args) =
                            match resolve_voice_facade_call(&name, arguments.clone()) {
                                Ok(pair) => pair,
                                Err(_) => (name.clone(), arguments.clone()),
                            };
                        let prox_snap = proximity.lock().unwrap().clone();
                        let peer_snap = home_peer.lock().unwrap().clone();
                        let routing = route_mobile_tool_call(&canonical, &prox_snap);
                        sink.emit_event(&json!({
                            "type": "tool_call",
                            "turn_id": turn_id,
                            "call_id": call_id,
                            "tool": canonical,
                            "routing": routing,
                        }));

                        let exec_res = execute_mobile_tool(
                            &runtime,
                            &http,
                            &prox_snap,
                            peer_snap.as_ref(),
                            &canonical,
                            canonical_args.clone(),
                        )
                        .await;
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
                            canonical == "sounds.play" && ok,
                        ));
                        sink.emit_event(&json!({
                            "type": "tool_result",
                            "turn_id": turn_id,
                            "call_id": call_id,
                            "tool": canonical,
                            "ok": ok,
                            "output": payload,
                        }));

                        let _ = session
                            .send_tool_response_batch(vec![(call_id, name, payload)])
                            .await;
                    }
                    Ok(Some(VoiceEvent::ToolCallCancelled(ids))) => {
                        let _ = session.settle_tool_call_batch(&ids).await;
                    }
                    Ok(Some(VoiceEvent::Interrupted)) => {
                        trace.mark_barge_in();
                        let _ = duplex.lock().unwrap().on_interrupted(Instant::now());
                        runtime.ctx.wake_arbitration.set_phase(WakePhaseSnapshot::Listening);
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
                        runtime.ctx.wake_arbitration.set_phase(WakePhaseSnapshot::Listening);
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
                        // never surface as a transport error; close quietly only if listen deadline expired.
                        if duplex.lock().unwrap().is_listen_expired(Instant::now()) {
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
                if duplex.lock().unwrap().is_listen_expired(Instant::now()) {
                    final_status = "idle_timeout";
                    break;
                }
            }
        }
    }

    stopped.store(true, Ordering::Release);
    uplink_task.abort();
    let _ = session.close().await;
    runtime.ctx.sessions.mark_closed();
    duplex.lock().unwrap().reset_idle();
    runtime
        .ctx
        .wake_arbitration
        .set_phase(WakePhaseSnapshot::Idle);
    runtime.ctx.traces.push(trace.finish(final_status));

    {
        let mut slot = active_turn_slot.lock().unwrap();
        if slot.as_ref().is_some_and(|a| a.turn_id == turn_id) {
            *slot = None;
        }
    }
    sink.emit_event(&json!({
        "type": "state",
        "state": "idle",
        "turn_id": turn_id,
    }));
}

async fn execute_mobile_tool(
    runtime: &Arc<QuackRuntime>,
    http: &reqwest::Client,
    proximity: &MobileProximityContext,
    home_peer: Option<&HomePeerEndpoint>,
    canonical_tool: &str,
    args: Value,
) -> Result<Value, String> {
    let sound_route = route_mobile_tool_call(canonical_tool, proximity);
    let delegate_to_home = match &sound_route {
        SoundRoutingDecision::DelegateToNearbyDisplay { unit_id, .. } => {
            home_peer.is_some_and(|p| p.unit_id == *unit_id && p.is_lan)
        }
        SoundRoutingDecision::ExecuteLocal { .. } => {
            canonical_tool.starts_with("home.")
                && !runtime.ctx.has_home_adapter()
                && home_peer.is_some()
        }
    };

    if delegate_to_home && let Some(peer) = home_peer {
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
        return Ok(json!({
            "status": "delegated",
            "handled_by": peer.friendly_name,
            "unit_id": peer.unit_id,
            "result": body,
        }));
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
    let boxed = unsafe { Box::from_raw(handle) };
    boxed.stop_voice_turn();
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
pub unsafe extern "C" fn quack_mobile_set_device_class(
    handle: *mut QuackMobileHandle,
    device_class_utf8: *const c_char,
) -> *mut c_char {
    if handle.is_null() {
        return into_c_string(json!({ "ok": false, "error": "null handle" }));
    }
    let h = unsafe { &*handle };
    let raw = match unsafe { read_c_str(device_class_utf8) } {
        Ok(s) => s,
        Err(e) => return into_c_string(json!({ "ok": false, "error": e })),
    };
    let parsed = match raw.trim() {
        "fixed_display" => DeviceClass::FixedDisplay,
        "tablet_display" => DeviceClass::TabletDisplay,
        "mobile" => DeviceClass::Mobile,
        other => {
            return into_c_string(json!({
                "ok": false,
                "error": format!("unknown device_class '{other}'"),
            }));
        }
    };
    h.set_device_class(parsed);
    into_c_string(json!({
        "ok": true,
        "device_class": parsed,
        "priority": parsed.default_priority(),
    }))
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
pub unsafe extern "C" fn quack_mobile_stop_voice_turn(handle: *mut QuackMobileHandle) {
    if !handle.is_null() {
        unsafe { &*handle }.stop_voice_turn();
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn quack_mobile_set_proximity(
    handle: *mut QuackMobileHandle,
    proximity_json: *const c_char,
) -> *mut c_char {
    if handle.is_null() {
        return into_c_string(json!({ "ok": false, "error": "null handle" }));
    }
    let h = unsafe { &*handle };
    match unsafe { read_c_str(proximity_json) }
        .and_then(|s| serde_json::from_str::<MobileProximityContext>(s).map_err(|e| e.to_string()))
    {
        Ok(ctx) => {
            h.set_proximity(ctx);
            into_c_string(json!({ "ok": true }))
        }
        Err(e) => into_c_string(json!({ "ok": false, "error": e })),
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
pub unsafe extern "C" fn quack_mobile_arbitrate_wake(
    handle: *mut QuackMobileHandle,
    peers_json: *const c_char,
    acoustic_rms_dbfs: f32,
    has_rms: u8,
) -> *mut c_char {
    if handle.is_null() {
        return into_c_string(json!({ "decision": "proceed_local" }));
    }
    let h = unsafe { &*handle };
    let peers: Vec<ArbitrationPeerInput> = unsafe { read_c_str(peers_json) }
        .ok()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let rms = (has_rms != 0).then_some(acoustic_rms_dbfs);
    let decision = h.arbitrate_wake(peers, rms);
    into_c_string(serde_json::to_value(decision).unwrap_or_else(|_| json!({ "decision": "proceed_local" })))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn quack_mobile_sync_from_home(handle: *mut QuackMobileHandle) -> *mut c_char {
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
    match h.invoke_tool_routed(name, args) {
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
    use quack_agent::mobile_priority::{
        MobileAudioRoute, NearbyDisplayTarget, SyncedHomeEntity, WakePhaseSnapshot,
    };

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
            synced_at_unix_ms: now_unix_ms(),
        };

        let merged = engine.apply_sync_bundle(&bundle).unwrap();
        assert_eq!(merged, 1);
        assert_eq!(engine.runtime.ctx.cached_home_entities().len(), 1);
        assert_eq!(engine.runtime.ctx.locale().spoken_languages, vec!["en", "he", "ru"]);

        // Standalone local timer works with zero home display paired.
        let res = engine
            .invoke_tool_routed("timer.set", json!({ "seconds": 90, "label": "Pasta" }))
            .unwrap();
        assert!(res.get("timer").is_some() || res.get("id").is_some());

        // Wake arbitration fails open to ProceedLocal when no LAN peers are passed.
        assert_eq!(
            engine.arbitrate_wake(vec![], Some(-24.0)),
            MobileWakeDecision::ProceedLocal
        );

        // Proximity setting accepts nearby display + speaker route.
        engine.set_proximity(MobileProximityContext {
            nearby_display: Some(NearbyDisplayTarget {
                unit_id: "unit-kitchen".into(),
                friendly_name: "Kitchen".into(),
                is_lan: true,
                seen_age_ms: 500,
            }),
            audio_route: MobileAudioRoute::BuiltInSpeaker,
            prefer_nearby_display_for_sound: true,
            explicit_local_override: false,
        });

        // Video JPEG rejects non-JPEG bytes cleanly and fails closed when no turn is active.
        assert_eq!(engine.push_video_jpeg(b"not-a-jpeg"), -3);
        assert_eq!(engine.push_video_jpeg(&[0xFF, 0xD8, 0xFF, 0xD9]), -1);

        // Wall Hub mode promotes device class to FixedDisplay (priority 100).
        engine.set_device_class(DeviceClass::FixedDisplay);
        assert_eq!(*engine.device_class.lock().unwrap(), DeviceClass::FixedDisplay);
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

    struct CaptureState {
        events: Mutex<Vec<Value>>,
        audio_samples: Mutex<usize>,
    }

    unsafe extern "C" fn capture_event_cb(json_ptr: *const c_char, user_data: *mut c_void) {
        let state = unsafe { &*(user_data as *const CaptureState) };
        if let Ok(raw) = unsafe { CStr::from_ptr(json_ptr) }.to_str()
            && let Ok(val) = serde_json::from_str::<Value>(raw)
        {
            state.events.lock().unwrap().push(val);
        }
    }

    unsafe extern "C" fn capture_audio_cb(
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
        let duplex = Arc::new(Mutex::new(DuplexTurnController::new(FollowupPolicy::default())));
        duplex.lock().unwrap().start_listening_for(Instant::now(), false);
        let proximity = Arc::new(Mutex::new(MobileProximityContext::default()));
        let home_peer = Arc::new(Mutex::new(None));
        let active_slot = Arc::new(Mutex::new(None));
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
        };

        let mock = Arc::new(MockTimeoutVoiceSession {
            script: Mutex::new(std::collections::VecDeque::from([
                Err("tungstenite next_event timed out".to_string()),
                Err("tungstenite next_event timed out".to_string()),
                Ok(Some(VoiceEvent::AudioPcm24k(vec![0u8; 480]))),
                Ok(Some(VoiceEvent::OutputTranscript("Hello from Quack!".into()))),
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
        let stopped = Arc::new(AtomicBool::new(false));
        let stop_notify = Arc::new(Notify::new());
        let trace = ActiveTurnTimer::start(1, 1);

        tokio_rt.block_on(run_voice_session_loop(
            Arc::clone(&mock),
            1,
            trace,
            None,
            rx,
            stopped,
            stop_notify,
            runtime,
            duplex,
            proximity,
            home_peer,
            active_slot,
            http,
            sink,
        ));

        let events = cap.events.lock().unwrap();
        let errors: Vec<_> = events.iter().filter(|e| e["type"] == "error").collect();
        assert!(errors.is_empty(), "idle next_event timeouts must never emit errors: {errors:?}");
        assert!(
            events
                .iter()
                .any(|e| e["type"] == "output_caption" && e["text"] == "Hello from Quack!"),
            "expected output caption after surviving timeouts; got: {events:?}"
        );
        assert_eq!(*cap.audio_samples.lock().unwrap(), 240);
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
        assert!(!api_key.trim().is_empty(), "GEMINI_API_KEY required for live 0 dB E2E test");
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

        let _tid = engine
            .start_voice_turn(StartVoiceTurnOptions {
                api_key,
                model: None,
                voice: None,
                trigger: Some("tap".into()),
                initial_text: None,
            })
            .unwrap();

        // Wait until listening, then stream 1.2s of silent 16 kHz PCM frames (must survive well past 250ms!).
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            let events = cap.events.lock().unwrap();
            if events.iter().any(|e| e["type"] == "error") {
                panic!("live connect error: {:?}", *events);
            }
            if events.iter().any(|e| e["type"] == "state" && e["state"] == "listening") {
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

        engine.stop_voice_turn();
        std::thread::sleep(Duration::from_millis(150));

        let events = cap.events.lock().unwrap();
        let errors: Vec<_> = events.iter().filter(|e| e["type"] == "error").collect();
        let captions: String = events
            .iter()
            .filter(|e| e["type"] == "output_caption")
            .filter_map(|e| e["text"].as_str())
            .collect();
        let audio_samples = *cap.audio_samples.lock().unwrap();
        assert!(errors.is_empty(), "unexpected live errors: {errors:?}");
        assert!(audio_samples > 0, "expected real 24 kHz PCM audio from Gemini Live; events={events:?}");
        assert!(!captions.trim().is_empty(), "expected non-empty output caption; events={events:?}");
        eprintln!("LIVE 0 dB E2E PASS: {audio_samples} PCM24k samples ({:.2}s), caption={captions:?}", audio_samples as f64 / 24000.0);
    }
}
