// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Project Quack pure-Rust appliance bridge: connects `quack-agent`'s unified `QuackRuntime`,
//! direct realtime `VoiceSession` loop, and inbound Streamable HTTP MCP server to the Slint
//! `Screen` (`CompanionWindow`) and dynamic `CharacterSwitcher`.
//!
//! Design guarantees:
//! - **Zero Wyoming / Zero Vosk Reflex dependency:** Direct voice turns stream PCM16 / prompts
//!   straight to `VoiceSession` and execute tool calls against `QuackRuntime` (`FamilyVoice`).
//! - **Clean No-HA Boot:** `HttpHomeAssistantAdapter` is attached ONLY when `home_assistant.url`
//!   is configured; otherwise `home.*` tools and Home UI tiles stay hidden cleanly.
//! - **Single Source of Truth:** Voice, Slint touchscreen callbacks (`TouchUi`), `quackctl`, and
//!   inbound MCP (`ExternalMcp`) all route through the exact same `QuackRuntime` Tool Registry.
//! - **100% Silent in Tests:** `run_direct_voice_turn` never opens ALSA/speakers; audio deltas
//!   are accounted for without touching audio hardware.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use audio::{Clip, Player, SourceId, Stream, StreamFormat};
use quack_agent::calendar_ical::CalendarService;
use quack_agent::home_ha::HttpHomeAssistantAdapter;
use quack_agent::jobs::JobStatus;
use quack_agent::lyrics::{SyncedLyrics, active_lyric_window};
use quack_agent::mcp_server;
use quack_agent::policy::CallerPrincipal;
use quack_agent::state::{ClockFace, LauncherMode, SoundPackEntry};
use quack_agent::tools::{QuackRuntime, QuackRuntimeConfig, ToolInvocationResult};
use quack_agent::trace::{ActiveTurnTimer, ToolTraceEntry};
use quack_agent::voice::{
    AdkRealtimeVoiceSession, TungsteniteGeminiLiveSession, VoiceEvent, VoiceSession,
    VoiceSessionConfig, voice_tool_definitions,
};
use quack_agent::youtube::{
    FixtureYouTubeProvider, YouTubeLinkState, YouTubeService, YouTubeStatus, YouTubeViewerBackend,
};
use serde_json::{Value, json};
use slint::{Color, Image, Rgba8Pixel, SharedPixelBuffer};

use crate::config::Config;
use crate::core::{CoreEvent, UiCommand, UiEvent};
use crate::ui::character_switch::{CharacterSwitcher, load_portrait_thumbnail};
use crate::ui::{
    CardView, CharacterTileView, HomeSceneView, HomeTileView, JobCardView, QuackSettingsView,
    Screen, SoundPackTileView, TimerLineView,
};
use crate::volume::VolumeRequest;

/// 20 ms of 16 kHz mono 16-bit PCM = 320 samples = 640 bytes.
const VOICE_PCM16_CHUNK_BYTES: usize = 640;

/// Default timeout while awaiting the next `VoiceEvent` during a direct voice turn.
const DIRECT_VOICE_EVENT_TIMEOUT: Duration = Duration::from_secs(5);

/// Structured outcome of one direct voice turn (bypassing Wyoming and Vosk reflexes).
#[derive(Debug, Clone)]
pub struct DirectVoiceTurnOutcome {
    pub turn_id: u64,
    pub presentation_id: u64,
    pub interrupted: bool,
    pub input_transcript: String,
    pub output_transcript: String,
    pub text_deltas: Vec<String>,
    pub audio_pcm24k_bytes: usize,
    pub tool_calls: Vec<ToolInvocationResult>,
    pub stale_events_dropped: usize,
}

struct ActiveLyricsState {
    lyrics: SyncedLyrics,
    position_ms: u64,
}

/// Top-level Project Quack controller owning the shared Tokio runtime, `QuackRuntime`,
/// optional inbound MCP HTTP server handle, and UI projection state.
pub struct QuackApplianceController {
    tokio_rt: tokio::runtime::Runtime,
    runtime: Arc<QuackRuntime>,
    model: String,
    api_key_env: String,
    language: String,
    characters_dir: PathBuf,
    packs_dir: PathBuf,
    airplay_device_name: String,
    airplay_hls_enabled: bool,
    ui_dirty: Arc<AtomicBool>,
    mcp_server: Mutex<Option<(SocketAddr, tokio::task::JoinHandle<()>)>>,
    active_lyrics: Mutex<Option<ActiveLyricsState>>,
}

/// Active live direct-voice turn handle held by `Core` for streaming 16 kHz mic PCM16
/// and instant (<1 ms) local Stop / barge-in cancellation.
pub struct LiveVoiceTurnHandle {
    pcm_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    cancel: Arc<AtomicBool>,
    voice_stream: Arc<Mutex<Option<Stream>>>,
    turn_id: u64,
}

impl LiveVoiceTurnHandle {
    /// Non-blocking enqueue of a 20 ms 16 kHz mono capture frame into the Gemini Live uplink.
    pub fn push_pcm(&self, samples: &[i16]) {
        if self.cancel.load(Ordering::Acquire) {
            return;
        }
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for &s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        let _ = self.pcm_tx.try_send(bytes);
    }

    /// Immediately cancels the turn, bumps `turn_id` fencing, and flushes/aborts speaker audio.
    pub fn cancel(&self, controller: &QuackApplianceController) {
        self.cancel.store(true, Ordering::Release);
        controller.runtime().ctx.sessions.barge_in();
        if let Some(stream) = self.voice_stream.lock().unwrap().take() {
            let _ = stream.flush();
            stream.abort();
        }
        controller.mark_ui_dirty();
        log::info!(
            event = "quack_voice_cancelled",
            turn_id = self.turn_id;
            "Project Quack direct voice turn {} cancelled",
            self.turn_id
        );
    }
}

impl QuackApplianceController {
    /// Construct a controller directly from `home-companion`'s `Config`.
    pub fn from_config(cfg: &Config) -> Result<Arc<Self>, String> {
        Self::from_config_with_override(cfg, None)
    }

    /// Construct a controller from `Config` with an optional explicit `QuackRuntimeConfig` override
    /// (useful for deterministic offline/headless tests).
    pub fn from_config_with_override(
        cfg: &Config,
        override_rt_cfg: Option<QuackRuntimeConfig>,
    ) -> Result<Arc<Self>, String> {
        let tokio_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("quack-tokio")
            .enable_all()
            .build()
            .map_err(|e| format!("create quack tokio runtime: {e}"))?;

        let characters_dir = resolve_characters_dir(cfg);
        let packs_dir = resolve_packs_dir(cfg);
        let rt_cfg = match override_rt_cfg {
            Some(c) => c,
            None => build_runtime_config(cfg, &characters_dir)?,
        };
        let runtime = QuackRuntime::new(rt_cfg)?;
        discover_local_sound_packs(&packs_dir, &runtime);

        let language = if cfg.character.language.trim().is_empty() {
            "en".to_string()
        } else {
            cfg.character.language.clone()
        };

        Ok(Arc::new(Self {
            tokio_rt,
            runtime,
            model: cfg.quack.model.clone(),
            api_key_env: cfg.quack.api_key_env.clone(),
            language,
            characters_dir,
            packs_dir,
            airplay_device_name: cfg.satellite.name.clone(),
            airplay_hls_enabled: cfg.airplay.enabled,
            ui_dirty: Arc::new(AtomicBool::new(true)),
            mcp_server: Mutex::new(None),
            active_lyrics: Mutex::new(None),
        }))
    }

    pub fn runtime(&self) -> &Arc<QuackRuntime> {
        &self.runtime
    }

    pub fn characters_dir(&self) -> &Path {
        &self.characters_dir
    }

    pub fn packs_dir(&self) -> &Path {
        &self.packs_dir
    }

    pub fn language(&self) -> &str {
        &self.language
    }

    pub fn mark_ui_dirty(&self) {
        self.ui_dirty.store(true, Ordering::Release);
    }

    pub fn take_ui_dirty(&self) -> bool {
        self.ui_dirty.swap(false, Ordering::AcqRel)
    }

    /// Starts a live direct-voice turn on the shared Tokio runtime, streaming 16 kHz mic PCM16
    /// straight into `adk-realtime` (`GeminiRealtimeModel` -> `TungsteniteGeminiLiveSession`
    /// fallback) and playing returned 24 kHz audio through `audio::Player::open_voice_stream`.
    pub fn start_live_voice_turn(
        &self,
        player: Player,
        core_tx: std::sync::mpsc::Sender<CoreEvent>,
        ui_tx: std::sync::mpsc::Sender<UiCommand>,
    ) -> Result<LiveVoiceTurnHandle, String> {
        let api_key = std::env::var(&self.api_key_env)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("missing voice API key in env {}", self.api_key_env))?;

        let (pcm_tx, mut pcm_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
        let cancel = Arc::new(AtomicBool::new(false));
        let voice_stream: Arc<Mutex<Option<Stream>>> = Arc::new(Mutex::new(None));

        let runtime = Arc::clone(&self.runtime);
        let turn_id = runtime.ctx.sessions.begin_turn();
        let presentation_id = runtime.ctx.sessions.current_presentation_id();
        let model = self.model.clone();
        let ui_dirty = Arc::clone(&self.ui_dirty);
        let cancel_bg = Arc::clone(&cancel);
        let stream_bg = Arc::clone(&voice_stream);

        self.tokio_rt.spawn(async move {
            let mut timer = ActiveTurnTimer::start(turn_id, presentation_id);
            let system_instruction = runtime.prompt_preview(None);
            let tools = voice_tool_definitions(&runtime);
            let cfg = VoiceSessionConfig {
                model: model.clone(),
                system_instruction,
                voice: "Puck".to_string(),
                tools,
                manual_vad: false,
            };

            let session: Arc<dyn VoiceSession> =
                match AdkRealtimeVoiceSession::connect(&api_key, cfg.clone()).await {
                    Ok(s) => Arc::new(s),
                    Err(adk_err) => {
                        log::warn!(
                            "adk-realtime connect failed ({adk_err}); falling back to direct Gemini Live WebSocket"
                        );
                        match TungsteniteGeminiLiveSession::connect(&api_key, cfg).await {
                            Ok(s) => Arc::new(s),
                            Err(ws_err) => {
                                let err = format!("voice connect failed: {adk_err} / {ws_err}");
                                timer.trace.reply_summary = Some(err.clone());
                                runtime.ctx.traces.push(timer.finish("error"));
                                let _ = core_tx.send(CoreEvent::QuackVoiceDone {
                                    ok: false,
                                    error: Some(err),
                                });
                                return;
                            }
                        }
                    }
                };
            timer.mark_ws_ready();

            let uplink_session = Arc::clone(&session);
            let uplink_cancel = Arc::clone(&cancel_bg);
            let uplink_task = tokio::spawn(async move {
                while let Some(chunk) = pcm_rx.recv().await {
                    if uplink_cancel.load(Ordering::Acquire) {
                        break;
                    }
                    if uplink_session.send_pcm16_16k(&chunk).await.is_err() {
                        break;
                    }
                }
            });

            let mut heard = String::new();
            let mut answer = String::new();
            let mut speaking_notified = false;
            let mut outcome_ok = true;
            let mut outcome_err: Option<String> = None;

            loop {
                if cancel_bg.load(Ordering::Acquire) || !runtime.ctx.sessions.is_turn_current(turn_id) {
                    break;
                }
                match session.next_event(Duration::from_secs(25)).await {
                    Ok(Some(VoiceEvent::SessionReady)) => {
                        timer.mark_ws_ready();
                    }
                    Ok(Some(VoiceEvent::ResumeToken(tok))) => {
                        runtime.ctx.sessions.set_resume_token(tok);
                    }
                    Ok(Some(VoiceEvent::InputTranscript(delta))) => {
                        heard.push_str(&delta);
                        timer.trace.utterance_summary = Some(heard.clone());
                        let _ = ui_tx.send(UiCommand::Heard(heard.clone()));
                    }
                    Ok(Some(VoiceEvent::OutputTranscript(delta)))
                    | Ok(Some(VoiceEvent::TextDelta(delta))) => {
                        if !runtime.ctx.sessions.is_turn_current(turn_id) {
                            continue;
                        }
                        answer.push_str(&delta);
                        let _ = ui_tx.send(UiCommand::Answer(answer.clone()));
                    }
                    Ok(Some(VoiceEvent::AudioPcm24k(bytes))) => {
                        if cancel_bg.load(Ordering::Acquire)
                            || !runtime.ctx.sessions.is_turn_current(turn_id)
                        {
                            runtime.ctx.traces.record_dropped_stale_audio(1);
                            continue;
                        }
                        timer.mark_first_audio();
                        if !speaking_notified {
                            speaking_notified = true;
                            let _ = core_tx.send(CoreEvent::QuackVoiceSpeaking);
                        }
                        let mut guard = stream_bg.lock().unwrap();
                        if guard.is_none() {
                            *guard = Some(player.open_voice_stream(StreamFormat {
                                rate: 24_000,
                                width: 2,
                                channels: 1,
                            }));
                        }
                        if let Some(ref st) = *guard {
                            let _ = st.push(&bytes);
                        }
                    }
                    Ok(Some(VoiceEvent::ToolCall {
                        call_id,
                        name,
                        arguments,
                    })) => {
                        if cancel_bg.load(Ordering::Acquire)
                            || !runtime.ctx.sessions.is_turn_current(turn_id)
                        {
                            continue;
                        }
                        timer.mark_tool_call();
                        let started_ms = timer.elapsed_ms();
                        let res = runtime
                            .invoke(CallerPrincipal::FamilyVoice, &name, arguments.clone())
                            .await;
                        timer.mark_tool_done();
                        ui_dirty.store(true, Ordering::Release);
                        if res.tool == "sounds.play" && res.ok {
                            timer.mark_first_frame();
                        }
                        timer.trace.tools.push(ToolTraceEntry {
                            tool: res.tool.clone(),
                            principal: CallerPrincipal::FamilyVoice.as_str().to_string(),
                            started_ms,
                            duration_ms: res.duration_ms,
                            ok: res.ok,
                            input_summary: arguments,
                            output_summary: res.output.clone(),
                        });
                        if !cancel_bg.load(Ordering::Acquire)
                            && runtime.ctx.sessions.is_turn_current(turn_id)
                        {
                            let _ = session
                                .send_tool_response(&call_id, &name, res.output)
                                .await;
                        }
                    }
                    Ok(Some(VoiceEvent::Interrupted)) => {
                        runtime.ctx.sessions.barge_in();
                        timer.mark_barge_in();
                        if let Some(st) = stream_bg.lock().unwrap().take() {
                            let _ = st.flush();
                            st.abort();
                        }
                        break;
                    }
                    Ok(Some(VoiceEvent::TurnComplete)) | Ok(None) => {
                        break;
                    }
                    Ok(Some(VoiceEvent::Error(e))) => {
                        outcome_ok = false;
                        outcome_err = Some(e);
                        break;
                    }
                    Err(e) => {
                        if !cancel_bg.load(Ordering::Acquire) {
                            outcome_ok = false;
                            outcome_err = Some(e);
                        }
                        break;
                    }
                }
            }

            uplink_task.abort();
            let _ = session.close().await;

            // Finish voice stream and let remaining queued audio drain cleanly unless cancelled.
            let taken_stream = stream_bg.lock().unwrap().take();
            if let Some(st) = taken_stream {
                if cancel_bg.load(Ordering::Acquire) {
                    let _ = st.flush();
                    st.abort();
                } else {
                    st.finish();
                    let drain = st.queued().min(Duration::from_secs(12));
                    let start = Instant::now();
                    while start.elapsed() < drain && !cancel_bg.load(Ordering::Acquire) {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    if cancel_bg.load(Ordering::Acquire) {
                        st.abort();
                    }
                }
            }

            timer.trace.reply_summary = outcome_err
                .clone()
                .or_else(|| (!answer.is_empty()).then_some(answer));
            let status = if cancel_bg.load(Ordering::Acquire) {
                "interrupted"
            } else if outcome_ok {
                "ok"
            } else {
                "error"
            };
            runtime.ctx.traces.push(timer.finish(status));
            ui_dirty.store(true, Ordering::Release);
            let _ = core_tx.send(CoreEvent::QuackVoiceDone {
                ok: outcome_ok,
                error: outcome_err,
            });
        });

        Ok(LiveVoiceTurnHandle {
            pcm_tx,
            cancel,
            voice_stream,
            turn_id,
        })
    }

    pub fn tokio_handle(&self) -> tokio::runtime::Handle {
        self.tokio_rt.handle().clone()
    }

    pub fn block_on<F: std::future::Future>(&self, f: F) -> F::Output {
        self.tokio_rt.block_on(f)
    }

    /// Synchronously invoke any Quack tool through the single governed `QuackRuntime` registry.
    pub fn invoke_sync(
        &self,
        principal: CallerPrincipal,
        name: &str,
        args: Value,
    ) -> ToolInvocationResult {
        let res = self
            .tokio_rt
            .block_on(self.runtime.invoke(principal, name, args));
        self.mark_ui_dirty();
        res
    }

    /// Update the active synced lyrics state projected onto the Music Lyrics 4-line window.
    pub fn set_active_lyrics(&self, lyrics: Option<SyncedLyrics>, position_ms: u64) {
        let mut guard = self.active_lyrics.lock().unwrap();
        *guard = lyrics.map(|l| ActiveLyricsState {
            lyrics: l,
            position_ms,
        });
    }

    /// Start the inbound Streamable HTTP JSON-RPC 2.0 MCP server on `bind_addr`
    /// (supports `"127.0.0.1:0"` for ephemeral test ports) and return the bound `SocketAddr`.
    pub fn start_mcp_http(&self, bind_addr: &str) -> Result<SocketAddr, String> {
        let (listener, local_addr) = self
            .tokio_rt
            .block_on(mcp_server::bind_http(bind_addr))
            .map_err(|e| format!("bind quack MCP HTTP on {bind_addr}: {e}"))?;

        let runtime = Arc::clone(&self.runtime);
        let handle = self.tokio_rt.spawn(async move {
            if let Err(e) =
                mcp_server::serve_http(runtime, CallerPrincipal::ExternalMcp, listener, Vec::new())
                    .await
            {
                log::warn!(event = "quack_mcp_stopped", error = e.to_string().as_str(); "quack MCP HTTP stopped: {e}");
            }
        });

        let mut slot = self.mcp_server.lock().unwrap();
        if let Some((_, prev)) = slot.replace((local_addr, handle)) {
            prev.abort();
        }
        Ok(local_addr)
    }

    /// Return the bound MCP HTTP socket address if the server is currently running.
    pub fn mcp_addr(&self) -> Option<SocketAddr> {
        self.mcp_server.lock().unwrap().as_ref().map(|(a, _)| *a)
    }

    /// Stop the inbound MCP HTTP server if running.
    pub fn stop_mcp_http(&self) {
        if let Some((_, handle)) = self.mcp_server.lock().unwrap().take() {
            handle.abort();
        }
    }

    /// Execute one direct voice turn bypassing Wyoming and Alfred's blocking Vosk `crates/reflex`
    /// pipeline completely.
    ///
    /// Streams optional 16 kHz PCM16 audio chunks and/or a text prompt directly to `session`,
    /// dispatches any `VoiceEvent::ToolCall` against `QuackRuntime` (`CallerPrincipal::FamilyVoice`),
    /// returns tool results back to `session`, enforces monotonic `turn_id` fencing on barge-in /
    /// interrupt, and records the completed `TurnTrace` in `runtime.ctx.traces`.
    pub fn run_direct_voice_turn(
        &self,
        session: &dyn VoiceSession,
        user_input: &str,
        pcm_fixture: Option<&[u8]>,
    ) -> Result<DirectVoiceTurnOutcome, String> {
        self.tokio_rt.block_on(async {
            let sessions = &self.runtime.ctx.sessions;
            let turn_id = sessions.begin_turn();
            let presentation_id = sessions.current_presentation_id();
            let mut timer = ActiveTurnTimer::start(turn_id, presentation_id);
            if !user_input.trim().is_empty() {
                timer.trace.utterance_summary = Some(user_input.to_string());
            }

            // Stream optional 16 kHz PCM16 audio fixture directly (zero Vosk reflex buffering).
            if let Some(pcm) = pcm_fixture {
                for chunk in pcm.chunks(VOICE_PCM16_CHUNK_BYTES) {
                    session.send_pcm16_16k(chunk).await?;
                }
                session.commit_audio().await?;
            }
            if !user_input.trim().is_empty() {
                session.send_text(user_input).await?;
            }
            timer.mark_end_of_speech();

            let mut interrupted = false;
            let mut input_transcript = String::new();
            let mut output_transcript = String::new();
            let mut text_deltas = Vec::new();
            let mut audio_pcm24k_bytes = 0usize;
            let mut tool_calls = Vec::new();
            let mut stale_events_dropped = 0usize;

            loop {
                let maybe_evt = session.next_event(DIRECT_VOICE_EVENT_TIMEOUT).await?;
                let Some(evt) = maybe_evt else {
                    break;
                };

                match evt {
                    VoiceEvent::SessionReady => {
                        timer.mark_ws_ready();
                    }
                    VoiceEvent::ResumeToken(tok) => {
                        sessions.set_resume_token(tok);
                    }
                    VoiceEvent::InputTranscript(s) => {
                        input_transcript.push_str(&s);
                        if timer.trace.utterance_summary.is_none() && !input_transcript.is_empty() {
                            timer.trace.utterance_summary = Some(input_transcript.clone());
                        }
                    }
                    VoiceEvent::OutputTranscript(s) => {
                        if !sessions.is_turn_current(turn_id) {
                            stale_events_dropped += 1;
                            continue;
                        }
                        output_transcript.push_str(&s);
                    }
                    VoiceEvent::TextDelta(s) => {
                        if !sessions.is_turn_current(turn_id) {
                            stale_events_dropped += 1;
                            continue;
                        }
                        text_deltas.push(s);
                    }
                    VoiceEvent::AudioPcm24k(bytes) => {
                        if !sessions.is_turn_current(turn_id) {
                            stale_events_dropped += 1;
                            self.runtime.ctx.traces.record_dropped_stale_audio(1);
                            continue;
                        }
                        timer.mark_first_audio();
                        audio_pcm24k_bytes += bytes.len();
                    }
                    VoiceEvent::ToolCall {
                        call_id,
                        name,
                        arguments,
                    } => {
                        if !sessions.is_turn_current(turn_id) {
                            stale_events_dropped += 1;
                            continue;
                        }
                        timer.mark_tool_call();
                        let started_ms = timer.elapsed_ms();
                        let res = self
                            .runtime
                            .invoke(CallerPrincipal::FamilyVoice, &name, arguments.clone())
                            .await;
                        timer.mark_tool_done();
                        if res.tool == "sounds.play" && res.ok {
                            timer.mark_first_frame();
                        }
                        timer.trace.tools.push(ToolTraceEntry {
                            tool: res.tool.clone(),
                            principal: CallerPrincipal::FamilyVoice.as_str().to_string(),
                            started_ms,
                            duration_ms: res.duration_ms,
                            ok: res.ok,
                            input_summary: arguments,
                            output_summary: res.output.clone(),
                        });
                        // Only deliver tool output back if this turn has not been superseded.
                        if sessions.is_turn_current(turn_id) {
                            session
                                .send_tool_response(&call_id, &name, res.output.clone())
                                .await?;
                        } else {
                            stale_events_dropped += 1;
                        }
                        tool_calls.push(res);
                    }
                    VoiceEvent::Interrupted => {
                        sessions.barge_in();
                        timer.mark_barge_in();
                        interrupted = true;
                        break;
                    }
                    VoiceEvent::TurnComplete => {
                        break;
                    }
                    VoiceEvent::Error(err_msg) => {
                        timer.trace.reply_summary = Some(err_msg.clone());
                        self.runtime.ctx.traces.push(timer.finish("error"));
                        return Err(err_msg);
                    }
                }
            }

            let reply_summary = if !output_transcript.is_empty() {
                Some(output_transcript.clone())
            } else if !text_deltas.is_empty() {
                Some(text_deltas.join(""))
            } else {
                None
            };
            timer.trace.reply_summary = reply_summary;
            let status = if interrupted { "interrupted" } else { "ok" };
            self.runtime.ctx.traces.push(timer.finish(status));

            Ok(DirectVoiceTurnOutcome {
                turn_id,
                presentation_id,
                interrupted,
                input_transcript,
                output_transcript,
                text_deltas,
                audio_pcm24k_bytes,
                tool_calls,
                stale_events_dropped,
            })
        })
    }

    /// Synchronously project the current `QuackRuntime` state onto a Slint `Screen`
    /// (and optional dynamic `CharacterSwitcher`).
    pub fn sync_runtime_to_screen(
        &self,
        screen: &impl Screen,
        char_switcher: Option<&mut CharacterSwitcher>,
    ) {
        let empty = HashMap::new();
        self.sync_runtime_to_screen_with_thumbs(screen, char_switcher, &empty, &empty, false);
    }

    /// Project the current `QuackRuntime` state onto `screen` using cached portrait and pack
    /// thumbnails (and non-blocking `CharacterSwitcher` switches when `async_switch` is true).
    pub fn sync_runtime_to_screen_with_thumbs(
        &self,
        screen: &impl Screen,
        char_switcher: Option<&mut CharacterSwitcher>,
        char_thumbs: &HashMap<String, Image>,
        sound_thumbs: &HashMap<String, Image>,
        async_switch: bool,
    ) {
        let ctx = &self.runtime.ctx;
        let settings = ctx.settings.get();
        let undo_depth = ctx.settings.undo_depth();
        let ha_configured = self.runtime.home_configured();

        // 1. Settings, clock face, launcher mode, Night mode, volume, and Quack Settings page.
        let ui_clock_face = clock_face_to_ui(settings.clock_face);
        let ui_launcher = launcher_to_ui(settings.launcher);
        let is_night = settings.night_mode || settings.clock_face == ClockFace::Night;

        screen.set_ha_configured(ha_configured);
        screen.set_clock_face(ui_clock_face);
        screen.set_apps_layout(ui_launcher);
        screen.set_night(is_night, "", false);
        screen.set_volume(settings.volume, false);

        let yt_link_state = ctx.youtube.link_state();
        let yt_status = match &yt_link_state {
            YouTubeLinkState::Unlinked => "TV code".to_string(),
            YouTubeLinkState::PendingCode { user_code, .. } => format!("Code {user_code}"),
            YouTubeLinkState::Linked { account_label } => format!("Linked · {account_label}"),
        };
        let cal_status = if ctx.calendar.is_linked() {
            "Linked"
        } else {
            "Not linked"
        };
        let ha_status = if ha_configured {
            "Connected"
        } else {
            "Not configured"
        };
        let airplay_status = if self.airplay_hls_enabled {
            "HLS ready"
        } else {
            "Off"
        };

        screen.set_quack_settings(&QuackSettingsView {
            clock_face: ui_clock_face.to_string(),
            apps_layout: ui_launcher.to_string(),
            speech_pace: speech_pace_label(settings.speech_pace).to_string(),
            volume: settings.volume as i32,
            brightness: settings.brightness as i32,
            night_schedule: "23:00 – 07:00".to_string(),
            ha_status: ha_status.to_string(),
            youtube_status: yt_status,
            calendar_status: cal_status.to_string(),
            airplay_status: airplay_status.to_string(),
            revision: settings.revision as i32,
            can_undo: undo_depth > 0,
        });
        screen.set_airplay_meta(&self.airplay_device_name, self.airplay_hls_enabled);

        // 2. Active Character & Character Library (off-by-default on pure #000000).
        ctx.characters.refresh();
        screen.set_character_id(&settings.active_character_id);
        if settings.character_visible {
            if let Some(switcher) = char_switcher {
                if switcher.active_id() != Some(settings.active_character_id.as_str()) {
                    if switcher
                        .request_switch(screen, &settings.active_character_id, &self.language)
                        .is_ok()
                        && !async_switch
                    {
                        let _ = switcher.wait_and_apply(
                            screen,
                            character::State::Idle,
                            Duration::from_secs(3),
                        );
                        switcher.finish_transition(screen);
                    }
                }
            } else if let Some(pack) = ctx.characters.get(&settings.active_character_id) {
                screen.set_character_name(&pack.name);
                if let Some((r, g, b)) = parse_hex_rgb(&pack.background) {
                    screen.set_character_background(Color::from_rgb_u8(r, g, b));
                }
            }
            screen.set_character_visible(true);
        } else {
            screen.set_character_visible(false);
            if let Some(switcher) = char_switcher
                && switcher.active_id().is_some()
            {
                switcher.evict_active(screen);
            }
        }

        let char_tiles: Vec<CharacterTileView> = ctx
            .characters
            .list(
                &settings.active_character_id,
                settings.character_visible,
                &settings.disabled_characters,
            )
            .into_iter()
            .map(|c| {
                let (r, g, b) = parse_hex_rgb(&c.background).unwrap_or((0x03, 0x05, 0x0d));
                let thumb = char_thumbs.get(&c.id).cloned().unwrap_or_default();
                CharacterTileView {
                    id: c.id,
                    name: c.name,
                    bg: Color::from_rgb_u8(r, g, b),
                    thumb,
                    active: c.active,
                    enabled: c.enabled,
                    generating: false,
                    stage: String::new(),
                    progress: 1.0,
                    just_settled: false,
                }
            })
            .collect();
        screen.set_character_library_tiles(&char_tiles);

        // 3. Unified JobRegistry -> Clock & Jobs sheet.
        let job_views: Vec<JobCardView> = ctx
            .jobs
            .list(None, None)
            .jobs
            .into_iter()
            .map(|j| {
                let status = job_status_str(j.status).to_string();
                let action_label = if j.status == JobStatus::Ready {
                    match j.kind.as_str() {
                        "sounds.create" => "Play".to_string(),
                        "character.create" => "Meet".to_string(),
                        _ => "Open".to_string(),
                    }
                } else {
                    String::new()
                };
                JobCardView {
                    id: j.job_id,
                    kind: j.kind,
                    label: j.label,
                    status,
                    stage: j.stage,
                    progress: j.progress.clamp(0.0, 1.0),
                    action_label,
                    error: j.error.unwrap_or_default(),
                }
            })
            .collect();
        screen.set_jobs(&job_views);

        // 4. Active Timers -> Clock CardView rows + Timers page rows.
        let timers = ctx.timers.list();
        let mut cards = Vec::with_capacity(timers.len());
        let mut timer_rows = Vec::with_capacity(timers.len());
        for t in timers {
            let rem_secs = t.remaining_secs();
            let fraction = if t.duration_secs > 0 {
                (rem_secs as f32 / t.duration_secs as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let left = fmt_mmss(rem_secs);
            cards.push(CardView {
                kind: "timer",
                title: t.label.clone(),
                text: String::new(),
                left: left.clone(),
                remaining: fraction,
                paused: false,
            });
            timer_rows.push(TimerLineView {
                id: t.id,
                name: t.label,
                detail: fmt_mmss(t.duration_secs),
                left,
                remaining: fraction,
                paused: false,
            });
        }
        screen.set_cards(&cards);
        screen.set_timer_rows(&timer_rows);

        // 5. Optional CalendarService -> Clock next-event glance (hidden cleanly when unlinked).
        if let Some(ev) = ctx.calendar.cached_next_now() {
            screen.set_calendar_glance(true, &ev.title, &ev.when_label);
        } else {
            screen.set_calendar_glance(false, "", "");
        }

        // 6. Optional HomeAdapter -> Home App tiles & scenes (empty/hidden when HA unconfigured).
        if let Some(home) = &ctx.home {
            let allow = ctx.safety.lock().unwrap().allowed_ha_entities.clone();
            let entities = home.list_entities();
            let mut tiles = Vec::new();
            let mut scenes = Vec::new();
            for ent in entities {
                if !allow.is_empty() && !allow.contains(&ent.entity_id) {
                    continue;
                }
                if ent.domain == "scene" {
                    scenes.push(HomeSceneView {
                        id: ent.entity_id,
                        name: ent.friendly_name,
                    });
                } else {
                    let is_on = matches!(
                        ent.state.to_ascii_lowercase().as_str(),
                        "on" | "open" | "playing" | "heat" | "cool"
                    );
                    let detail = ent
                        .attributes
                        .get("brightness_pct")
                        .and_then(Value::as_u64)
                        .map(|pct| format!("{pct}%"))
                        .unwrap_or_else(|| ent.state.clone());
                    tiles.push(HomeTileView {
                        id: ent.entity_id,
                        name: ent.friendly_name,
                        room: ent.device_class,
                        kind: ent.domain,
                        on: is_on,
                        detail,
                    });
                }
            }
            screen.set_home_tiles(&tiles);
            screen.set_home_scenes(&scenes);
        } else {
            screen.set_home_tiles(&[]);
            screen.set_home_scenes(&[]);
        }

        // 7. YouTubeService playback state.
        let yt = ctx.youtube.playback_state();
        let yt_playing = matches!(yt.status, YouTubeStatus::Playing | YouTubeStatus::Paused);
        let yt_paused = yt.status == YouTubeStatus::Paused;
        let yt_progress = if yt.duration_secs > 0 {
            (yt.position_secs as f32 / yt.duration_secs as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        screen.set_youtube_playback(
            yt_playing,
            Image::default(),
            yt.title.as_deref().unwrap_or(""),
            yt.channel.as_deref().unwrap_or(""),
            &fmt_mmss(yt.position_secs),
            &fmt_mmss(yt.duration_secs),
            yt_progress,
            yt_paused,
        );

        // 8. Sounds active stage + Grid Library metadata.
        let sound_tiles: Vec<SoundPackTileView> = ctx
            .sounds
            .list_packs()
            .into_iter()
            .map(|p| {
                let thumb = sound_thumbs.get(&p.id).cloned().unwrap_or_default();
                SoundPackTileView {
                    id: p.id,
                    title: p.title,
                    subtitle: p.subject,
                    thumb,
                    pinned: p.pinned,
                    generated: p.generated,
                    generating: false,
                    stage: String::new(),
                    progress: 1.0,
                    just_settled: false,
                }
            })
            .collect();
        screen.set_sounds_library_packs(&sound_tiles);

        if let Some(active_sound) = ctx.sounds.active() {
            if active_sound.playing {
                let img = load_image_if_exists(Path::new(&active_sound.visual_path));
                screen.set_sounds_fullbleed(
                    &active_sound.title,
                    &active_sound.take_id,
                    img,
                    active_sound.generated,
                    "",
                );
            } else {
                screen.clear_sounds_fullbleed();
            }
        } else {
            screen.clear_sounds_fullbleed();
        }

        // 9. Synced Lyrics 4-line window (Apple Music–style).
        if let Some(ref lyr) = *self.active_lyrics.lock().unwrap() {
            let win = active_lyric_window(&lyr.lyrics.lines, lyr.position_ms);
            screen.set_music_lyrics(
                win.prev_line.as_deref().unwrap_or(""),
                win.current_line.as_deref().unwrap_or(""),
                win.next_line.as_deref().unwrap_or(""),
                win.next_line_2.as_deref().unwrap_or(""),
            );
        } else {
            screen.set_music_lyrics("", "", "", "");
        }
    }

    /// Bind Slint touchscreen callbacks straight into `QuackRuntime` (`CallerPrincipal::TouchUi`)
    /// so touch, voice, `quackctl`, and MCP share ONE single governed Rust Tool Registry.
    pub fn wire_screen_callbacks(screen: &impl Screen, controller: Arc<QuackApplianceController>) {
        {
            let c = Arc::clone(&controller);
            screen.on_character_visible_changed(move |visible| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "settings.patch",
                    json!({ "character_visible": visible }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_character_switch_requested(move |id| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "character.set",
                    json!({ "id": id }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_character_enabled_toggled(move |id, enabled| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "character.set_enabled",
                    json!({ "id": id, "enabled": enabled }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_apps_layout_changed(move |layout| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "settings.patch",
                    json!({ "launcher": layout }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_app_opened(move |app| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "app.open",
                    json!({ "app": app }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_pin_toggled(move |pack_id| {
                let currently_pinned = c
                    .runtime()
                    .ctx
                    .sounds
                    .get_pack(&pack_id)
                    .is_some_and(|p| p.pinned);
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "sounds.pin",
                    json!({ "canonical_id": pack_id, "pinned": !currently_pinned }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_again(move || {
                let _ = c.invoke_sync(CallerPrincipal::TouchUi, "sounds.replay", json!({}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_different(move || {
                let _ = c.invoke_sync(CallerPrincipal::TouchUi, "sounds.different", json!({}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_stop(move || {
                let _ = c.invoke_sync(CallerPrincipal::TouchUi, "media.stop", json!({}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_job_cancel_clicked(move |job_id| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "jobs.cancel",
                    json!({ "job_id": job_id }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_settings_undo(move || {
                let _ = c.invoke_sync(CallerPrincipal::TouchUi, "settings.undo", json!({}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_voice_tool_undo(move || {
                let _ = c.invoke_sync(CallerPrincipal::TouchUi, "settings.undo", json!({}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_clock_face_changed(move |face| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "settings.patch",
                    json!({ "clock_face": face }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_volume_changed(move |vol| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "settings.patch",
                    json!({ "volume": vol.clamp(0, 100) }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_brightness_changed(move |b| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "settings.patch",
                    json!({ "brightness": b.clamp(0, 100) }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_home_tile_toggled(move |entity_id| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "home.set",
                    json!({ "entity_id": entity_id, "action": "toggle" }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_home_scene_clicked(move |scene_id| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "home.scene",
                    json!({ "scene_id": scene_id }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_stop(move || {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "youtube.control",
                    json!({ "action": "stop" }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_pack_opened(move |pack_id| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "sounds.play",
                    json!({ "query": pack_id }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_clicked(move || {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "app.open",
                    json!({ "app": "sounds" }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_back(move || {
                let _ = c.invoke_sync(CallerPrincipal::TouchUi, "media.stop", json!({}));
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "app.open",
                    json!({ "app": "clock" }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_video_clicked(move |video_id| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "youtube.play",
                    json!({ "video_id": video_id }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_job_dismiss_clicked(move |job_id| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "jobs.cancel",
                    json!({ "job_id": job_id }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_stop_clicked(move || {
                let _ = c.invoke_sync(CallerPrincipal::TouchUi, "media.stop", json!({}));
            });
        }
    }
}

/// UI-thread live Project Quack driver run inside `renderer::run`'s 20 ms tick loop.
///
/// Owns the dynamic `CharacterSwitcher`, caches compact library thumbnails so repeated syncs
/// never re-decode PNGs, synchronizes `QuackRuntime` changes (from touch, voice, `quackctl`,
/// or MCP) onto the Slint screen, drives real Sounds Pack WAV playback through `audio::Player`,
/// and forwards volume updates to the device amplifier.
pub struct QuackUiDriver {
    controller: Arc<QuackApplianceController>,
    switcher: Option<CharacterSwitcher>,
    player: Player,
    core_tx: std::sync::mpsc::Sender<CoreEvent>,
    char_thumbs: HashMap<String, Image>,
    sound_thumbs: HashMap<String, Image>,
    last_sync: Instant,
    last_sound_presentation_id: Option<u64>,
    active_sound_source: Option<SourceId>,
    last_volume: Option<u8>,
    last_active_app: String,
    last_state: character::State,
    initialized: bool,
}

impl QuackUiDriver {
    pub fn new(
        controller: Arc<QuackApplianceController>,
        player: Player,
        core_tx: std::sync::mpsc::Sender<CoreEvent>,
    ) -> Self {
        let switcher = CharacterSwitcher::new(vec![controller.characters_dir().to_path_buf()])
            .map_err(|e| log::warn!("CharacterSwitcher init failed: {e}"))
            .ok();
        let initial_app = controller.runtime().ctx.settings.get().active_app;
        Self {
            controller,
            switcher,
            player,
            core_tx,
            char_thumbs: HashMap::new(),
            sound_thumbs: HashMap::new(),
            last_sync: Instant::now() - Duration::from_secs(10),
            last_sound_presentation_id: None,
            active_sound_source: None,
            last_volume: None,
            last_active_app: initial_app,
            last_state: character::State::Idle,
            initialized: false,
        }
    }

    /// Binds all Project Quack Slint callbacks AFTER `Ui::new` (`ui.wire`), chaining
    /// `on_stop_clicked` so tapping Stop halts both active direct voice and active Sounds audio.
    pub fn wire_callbacks(&self, screen: &impl Screen) {
        QuackApplianceController::wire_screen_callbacks(screen, Arc::clone(&self.controller));
        let c = Arc::clone(&self.controller);
        let tx = self.core_tx.clone();
        screen.on_stop_clicked(move || {
            let _ = tx.send(CoreEvent::Ui(UiEvent::Stop));
            let _ = c.invoke_sync(CallerPrincipal::TouchUi, "media.stop", json!({}));
        });
    }

    /// Immediate initial projection (loads compact thumbnails once and syncs state).
    pub fn sync_now(&mut self, screen: &impl Screen) {
        self.refresh_thumbnails();
        self.project(screen, false);
        self.initialized = true;
        self.last_sync = Instant::now();
    }

    /// Called every 20 ms from `renderer::run`'s Slint drain timer.
    pub fn poll(&mut self, screen: &impl Screen, phase: crate::core::Phase) {
        let state = phase_to_character_state(phase);
        if let Some(ref mut switcher) = self.switcher {
            let _ = switcher.poll(screen, state);
            if state != self.last_state && switcher.active_id().is_some() {
                switcher.set_active_state_pose(screen, state);
            }
        }
        self.last_state = state;
        let dirty = self.controller.take_ui_dirty();
        if dirty || self.last_sync.elapsed() >= Duration::from_millis(250) {
            self.refresh_thumbnails();
            self.project(screen, true);
            self.last_sync = Instant::now();
        }
    }

    fn refresh_thumbnails(&mut self) {
        if let Some(ref switcher) = self.switcher {
            for pack in switcher.packs() {
                if !self.char_thumbs.contains_key(&pack.id) {
                    if let Ok(img) = load_portrait_thumbnail(pack, 220, 260) {
                        self.char_thumbs.insert(pack.id.clone(), img);
                    }
                }
            }
        }
        let packs_dir = self.controller.packs_dir().to_path_buf();
        for p in self.controller.runtime().ctx.sounds.list_packs() {
            if self.sound_thumbs.contains_key(&p.id) {
                continue;
            }
            let thumb_candidates = [
                packs_dir.join(&p.id).join("thumb.png"),
                packs_dir.join(&p.id).join("thumb.jpg"),
                PathBuf::from(&p.visual_path),
                packs_dir.join(&p.id).join("visual.png"),
                packs_dir.join(&p.id).join("visual.jpg"),
            ];
            for cand in &thumb_candidates {
                if cand.is_file() {
                    let img = load_image_if_exists(cand);
                    if img.size().width > 0 {
                        self.sound_thumbs.insert(p.id.clone(), img);
                        break;
                    }
                }
            }
        }
    }

    fn project(&mut self, screen: &impl Screen, async_switch: bool) {
        self.controller.sync_runtime_to_screen_with_thumbs(
            screen,
            self.switcher.as_mut(),
            &self.char_thumbs,
            &self.sound_thumbs,
            async_switch,
        );

        let settings = self.controller.runtime().ctx.settings.get();
        if settings.active_app != self.last_active_app {
            if let Some(page) = quack_app_to_slint_page(&settings.active_app) {
                screen.set_page(page);
            }
            self.last_active_app = settings.active_app.clone();
        }

        if self.initialized && self.last_volume != Some(settings.volume) {
            let _ = self
                .core_tx
                .send(CoreEvent::Volume(VolumeRequest::Set(settings.volume)));
        }
        self.last_volume = Some(settings.volume);

        // Drive real WAV audio playback for active Sounds Packs through `audio::Player`.
        match self.controller.runtime().ctx.sounds.active() {
            Some(active) if active.playing => {
                if self.last_sound_presentation_id != Some(active.presentation_id) {
                    if let Some(prev) = self.active_sound_source.take() {
                        self.player.stop(prev);
                    }
                    if let Some(wav_path) = resolve_sound_wav_path(
                        self.controller.packs_dir(),
                        &active.pack_id,
                        &active.take_id,
                    ) {
                        match Clip::from_wav(&wav_path) {
                            Ok(clip) => {
                                let src = self.player.play(&clip);
                                self.active_sound_source = Some(src);
                                log::info!(
                                    event = "quack_sound_play",
                                    pack = active.pack_id.as_str(),
                                    take = active.take_id.as_str(),
                                    wav = wav_path.to_string_lossy().as_ref();
                                    "Playing sound pack {} ({})",
                                    active.pack_id,
                                    wav_path.display()
                                );
                            }
                            Err(e) => {
                                log::warn!("sound wav {}: {e}", wav_path.display());
                            }
                        }
                    }
                    self.last_sound_presentation_id = Some(active.presentation_id);
                }
            }
            _ => {
                if let Some(prev) = self.active_sound_source.take() {
                    self.player.stop(prev);
                }
                self.last_sound_presentation_id = None;
            }
        }
    }
}

fn phase_to_character_state(phase: crate::core::Phase) -> character::State {
    match phase {
        crate::core::Phase::Listening => character::State::Listening,
        crate::core::Phase::Thinking => character::State::Thinking,
        crate::core::Phase::Speaking => character::State::Speaking,
        crate::core::Phase::Error => character::State::Error,
        crate::core::Phase::Ringing => character::State::TimerFinished,
        crate::core::Phase::Offline => character::State::Offline,
        crate::core::Phase::Home => character::State::Idle,
    }
}

fn quack_app_to_slint_page(app: &str) -> Option<&'static str> {
    match app.trim().to_ascii_lowercase().as_str() {
        "clock" | "home_clock" => Some("home"),
        "apps" | "launcher" => Some("apps"),
        "sounds" | "sounds-library" => Some("sounds-library"),
        "characters" | "character-library" => Some("character-library"),
        "home" | "home-app" => Some("home-app"),
        "youtube" => Some("youtube"),
        "airplay" => Some("airplay"),
        "music" => Some("music"),
        "timers" => Some("timers"),
        "settings" | "quack-settings" => Some("quack-settings"),
        _ => None,
    }
}

fn resolve_packs_dir(cfg: &Config) -> PathBuf {
    if !cfg.quack.packs_dir.trim().is_empty() {
        return PathBuf::from(&cfg.quack.packs_dir);
    }
    cfg.state_dir().join("packs")
}

fn resolve_sound_wav_path(packs_dir: &Path, pack_id: &str, take_id: &str) -> Option<PathBuf> {
    let dir = packs_dir.join(pack_id);
    if !dir.is_dir() {
        return None;
    }
    let candidates = [
        dir.join(format!("{take_id}.wav")),
        dir.join("takes").join(format!("{take_id}.wav")),
        dir.join("sound.wav"),
        dir.join("audio.wav"),
    ];
    for c in candidates {
        if c.is_file() {
            return Some(c);
        }
    }
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return None;
    };
    let mut wavs: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("wav"))
        })
        .collect();
    wavs.sort();
    wavs.into_iter().next()
}

fn discover_local_sound_packs(packs_dir: &Path, runtime: &QuackRuntime) {
    let Ok(rd) = std::fs::read_dir(packs_dir) else {
        return;
    };
    let mut dirs: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    let mut discovered = Vec::new();
    for dir in dirs {
        let Some(id) = dir.file_name().and_then(|n| n.to_str()).map(String::from) else {
            continue;
        };
        let visual = [dir.join("visual.png"), dir.join("visual.jpg")]
            .into_iter()
            .find(|p| p.is_file());
        let Some(visual_path) = visual else {
            continue;
        };
        let meta_path = dir.join("pack.json");
        let meta: Option<Value> = std::fs::read_to_string(&meta_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok());
        let title = meta
            .as_ref()
            .and_then(|m| m.get("title").and_then(Value::as_str))
            .map(String::from)
            .unwrap_or_else(|| id.replace('-', " "));
        let subject = meta
            .as_ref()
            .and_then(|m| m.get("subject").and_then(Value::as_str))
            .map(String::from)
            .unwrap_or_else(|| id.replace('-', " "));
        let pinned = meta
            .as_ref()
            .and_then(|m| m.get("pinned").and_then(Value::as_bool))
            .unwrap_or(true);
        let generated = meta
            .as_ref()
            .and_then(|m| m.get("generated").and_then(Value::as_bool))
            .unwrap_or(false);
        let mut takes: Vec<String> = std::fs::read_dir(&dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("wav"))
            })
            .filter_map(|p| p.file_stem().and_then(|s| s.to_str()).map(String::from))
            .collect();
        takes.sort();
        if takes.is_empty() {
            takes.push(format!("{id}-take-1"));
        }
        discovered.push(SoundPackEntry {
            id,
            subject,
            title,
            qualifier: None,
            generated,
            pinned,
            visual_path: visual_path.to_string_lossy().into_owned(),
            takes,
        });
    }
    if !discovered.is_empty() {
        // Remove unbacked default stubs (e.g. 'lion') so every Sounds Library tile has real art.
        for existing in runtime.ctx.sounds.list_packs() {
            if !Path::new(&existing.visual_path).is_file() {
                runtime.ctx.sounds.remove_pack(&existing.id);
            }
        }
        for entry in discovered {
            runtime.ctx.sounds.register_pack(entry);
        }
    }
}

impl Drop for QuackApplianceController {
    fn drop(&mut self) {
        self.stop_mcp_http();
    }
}

fn resolve_characters_dir(cfg: &Config) -> PathBuf {
    if !cfg.quack.characters_dir.trim().is_empty() {
        return PathBuf::from(&cfg.quack.characters_dir);
    }
    if let Some(parent) = Path::new(&cfg.character.dir)
        .parent()
        .filter(|p| !p.as_os_str().is_empty() && p.is_dir())
    {
        return parent.to_path_buf();
    }
    character::repo_characters()
}

fn build_runtime_config(cfg: &Config, characters_dir: &Path) -> Result<QuackRuntimeConfig, String> {
    let data_dir = cfg.state_dir();
    let mut rt_cfg = QuackRuntimeConfig::new(data_dir);
    rt_cfg.characters_dir = Some(characters_dir.to_path_buf());
    rt_cfg.archive_dir = (!cfg.quack.archive_dir.trim().is_empty())
        .then(|| PathBuf::from(&cfg.quack.archive_dir));

    // Home Assistant adapter: ONLY wired when `home_assistant.url` is configured.
    // Clean no-HA boot when empty (zero HA credentials or server required).
    if !cfg.home_assistant.url.trim().is_empty() {
        let token = std::env::var("QUACK_HA_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                let p = Path::new(&cfg.home_assistant.token_file);
                std::fs::read_to_string(p)
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| cfg.ha_auth().access_token().ok());
        if let Some(tok) = token {
            let adapter = HttpHomeAssistantAdapter::new(&cfg.home_assistant.url, tok, None)?;
            rt_cfg.home_adapter = Some(Arc::new(adapter));
        } else {
            log::warn!(
                "home_assistant.url is set but no token found in QUACK_HA_TOKEN, {}, or ha-auth.json: starting without Home tools",
                cfg.home_assistant.token_file
            );
        }
    }
    if !cfg.quack.ha_allowed_entities.is_empty() {
        rt_cfg.safety.allowed_ha_entities = cfg.quack.ha_allowed_entities.iter().cloned().collect();
    }

    // Optional read-only iCal Calendar service (hidden cleanly when URL is empty).
    if !cfg.quack.calendar_ics_url.trim().is_empty() {
        let cal = CalendarService::from_feed_url(&cfg.quack.calendar_ics_url, None)?;
        rt_cfg.calendar_service = Some(Arc::new(cal));
    }

    // YouTube TV viewer backend (`wpe_tv` | `cattube` | `mpv_ytdlp`).
    let viewer_backend = match cfg.quack.youtube_viewer.trim().to_ascii_lowercase().as_str() {
        "cattube" => YouTubeViewerBackend::CatTube,
        "mpv_ytdlp" => YouTubeViewerBackend::MpvYtDlp,
        _ => YouTubeViewerBackend::WpeTv,
    };
    let yt = YouTubeService::with_backend(
        Arc::new(FixtureYouTubeProvider::default()),
        viewer_backend,
        None,
    )?;
    rt_cfg.youtube_service = Some(Arc::new(yt));

    Ok(rt_cfg)
}

fn clock_face_to_ui(face: ClockFace) -> &'static str {
    match face {
        ClockFace::Flip => "flip",
        ClockFace::MintLight => "minimal",
        ClockFace::Night => "night",
    }
}

fn launcher_to_ui(mode: LauncherMode) -> &'static str {
    match mode {
        LauncherMode::Carousel => "carousel",
        LauncherMode::Watch => "watch",
        LauncherMode::Grid => "grid",
    }
}

fn speech_pace_label(pace: f32) -> &'static str {
    if pace < 0.9 {
        "calm"
    } else if pace > 1.1 {
        "brisk"
    } else {
        "normal"
    }
}

fn job_status_str(status: JobStatus) -> &'static str {
    match status {
        JobStatus::Queued => "queued",
        JobStatus::Running => "running",
        JobStatus::Ready => "ready",
        JobStatus::Failed => "failed",
        JobStatus::Cancelled => "cancelled",
    }
}

fn fmt_mmss(secs: u64) -> String {
    let mins = secs / 60;
    let rem = secs % 60;
    format!("{mins:02}:{rem:02}")
}

fn parse_hex_rgb(hex: &str) -> Option<(u8, u8, u8)> {
    let clean = hex.trim().trim_start_matches('#');
    if clean.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&clean[0..2], 16).ok()?;
    let g = u8::from_str_radix(&clean[2..4], 16).ok()?;
    let b = u8::from_str_radix(&clean[4..6], 16).ok()?;
    Some((r, g, b))
}

fn load_image_if_exists(path: &Path) -> Image {
    if !path.is_file() {
        return Image::default();
    }
    let Ok(dyn_img) = image::open(path) else {
        return Image::default();
    };
    let rgba = dyn_img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    let out = buf.make_mut_slice();
    for (dst, px) in out.iter_mut().zip(rgba.pixels()) {
        *dst = Rgba8Pixel {
            r: px[0],
            g: px[1],
            b: px[2],
            a: px[3],
        };
    }
    Image::from_rgba8(buf)
}
