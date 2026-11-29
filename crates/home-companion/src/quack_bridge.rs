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
//! - **Optional Home Assistant:** Home tools appear when a REST adapter is attached through
//!   a configured URL/token or QR OAuth.
//! - **Single Source of Truth:** Voice, Slint touchscreen callbacks (`TouchUi`), `quackctl`, and
//!   inbound MCP (`ExternalMcp`) all route through the exact same `QuackRuntime` Tool Registry.
//! - **100% Silent in Tests:** `run_direct_voice_turn` never opens ALSA/speakers; audio deltas
//!   are accounted for without touching audio hardware.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use audio::{Clip, Player, SourceId, Stream, StreamFormat};
use quack_agent::calendar_ical::CalendarService;
use quack_agent::cloud_media::{ChainedAudioProvider, ChainedVisualProvider};
use quack_agent::home_ha::HttpHomeAssistantAdapter;
use quack_agent::jobs::JobStatus;
use quack_agent::lyrics::{SyncedLyrics, active_lyric_window};
use quack_agent::mcp_server;
use quack_agent::policy::CallerPrincipal;
use quack_agent::state::{
    ClockFace, DeviceSettings, FocusMode, HomeAdapter, LocaleConfig, SettingsPatch,
    SoundPackEntry,
};
use quack_agent::tools::{QuackRuntime, QuackRuntimeConfig, ToolInvocationResult};
use quack_agent::trace::{ActiveTurnTimer, ToolTraceEntry};
use quack_agent::voice::{
    VoiceConnectOptions, VoiceEvent, VoiceSession, VoiceSessionConfig, connect_voice_session,
    voice_tool_definitions,
};
use quack_agent::youtube::{
    FixtureYouTubeProvider, YouTubeDeviceFlowConfig, YouTubeLinkState, YouTubeService,
    YouTubeStatus, YouTubeViewerBackend,
};
use serde_json::{Value, json};
use slint::{Color, Image};

use crate::camera_ui::CameraPrivacyMonitor;
use crate::config::{Config, FocusCfg, QuackWakeCfg};
#[path = "canvas_ui.rs"]
mod canvas_ui;
#[path = "screensaver_ui.rs"]
mod screensaver_ui;
use crate::core::{CoreEvent, MicControl, UiCommand, UiEvent};
use crate::presence::{self, GatheringSpriteLoader, PresenceConfig, PresenceRoster, StageDirector, StageMood};
use crate::ui::auto_presence::{
    AutoPresenceEngine, AutoPresenceSourceKind, PresenceAction, PresenceContext, PresencePolicy,
    PresenceSignal, PresenceZone, default_sources,
};
use crate::ui::bidi::wrap_rtl_isolate;
use crate::ui::character_switch::{
    CharacterPackMeta, CharacterSwitcher, discover_character_packs,
};
use crate::ui::sounds_bench::DecodedRgba;
use crate::ui::{
    CardView, CharacterTileView, HomeControlSheetView, HomeSceneView, HomeTileView, JobCardView,
    MusicView, QuackAutoPresenceView, QuackSettingsView, QuackWeatherDayView,
    QuackWeatherHourView, QuackWeatherView, Screen, SoundPackTileView, TimerLineView,
    WakeEnrollView, WakePresetItemView, WakeWordItemView, WakeWordsPageView,
};
use crate::volume::VolumeRequest;
use crate::wake_enroll::WakeEnrollController;

/// 20 ms of 16 kHz mono 16-bit PCM = 320 samples = 640 bytes.
const VOICE_PCM16_CHUNK_BYTES: usize = 640;

/// Default timeout while awaiting the next `VoiceEvent` during a direct voice turn.
const DIRECT_VOICE_EVENT_TIMEOUT: Duration = Duration::from_secs(5);

/// Keep the default Home grid to two 16-device pages. Room and activity filters see all devices.
const HOME_FAVORITES_LIMIT: usize = 32;

/// Embedded chime-only startup welcome WAV decoded once on boot (`DESIGN.md`).
const STARTUP_CHIME_WAV: &[u8] = include_bytes!("../../../brand/startup/chime.wav");

/// Total startup welcome + staggered home-screen entrance duration in seconds (`DESIGN.md`).
pub const STARTUP_WELCOME_DURATION_SECS: f32 = 1.64;

/// Sampling rate (Hz) for the precomputed startup chime RMS envelope.
const STARTUP_RMS_HZ: usize = 60;

struct StartupWelcomeState {
    started_at: Instant,
    rms_bins: Arc<[f32]>,
    source: Option<SourceId>,
}

fn compute_chime_rms_envelope(samples: &[i16], sample_rate: u32, fps: usize) -> Vec<f32> {
    if samples.is_empty() || sample_rate == 0 || fps == 0 {
        return Vec::new();
    }
    let hop = (sample_rate as usize / fps).max(1);
    let mut bins: Vec<f32> = samples
        .chunks(hop)
        .map(|chunk| {
            let sum_sq: f64 = chunk
                .iter()
                .map(|&s| {
                    let f = s as f64 / 32768.0;
                    f * f
                })
                .sum();
            (sum_sq / chunk.len() as f64).sqrt() as f32
        })
        .collect();

    let raw_peak = bins.iter().copied().fold(0.0_f32, f32::max);
    if raw_peak > 1e-6 {
        for bin in &mut bins {
            *bin /= raw_peak;
        }
    }

    let mut env = 0.0_f32;
    for bin in &mut bins {
        let coeff = if *bin > env { 0.45 } else { 0.16 };
        env += coeff * (*bin - env);
        *bin = env.clamp(0.0, 1.0);
    }

    let smoothed_peak = bins.iter().copied().fold(0.0_f32, f32::max);
    if smoothed_peak > 1e-6 {
        for bin in &mut bins {
            *bin = (*bin / smoothed_peak).clamp(0.0, 1.0);
        }
    }
    bins
}

static STARTUP_CHIME_CACHE: std::sync::OnceLock<Option<(Arc<Clip>, Arc<[f32]>)>> =
    std::sync::OnceLock::new();

fn decode_startup_chime() -> Option<(Arc<Clip>, Arc<[f32]>)> {
    STARTUP_CHIME_CACHE
        .get_or_init(|| {
            let clip = Clip::from_wav_bytes(STARTUP_CHIME_WAV).ok()?;
            let rms_bins: Arc<[f32]> =
                compute_chime_rms_envelope(&clip.samples, audio::OUTPUT_RATE, STARTUP_RMS_HZ)
                    .into();
            Some((clip, rms_bins))
        })
        .clone()
}

fn startup_audio_silenced() -> bool {
    std::env::var_os("QUACK_SILENT_STARTUP").is_some_and(|v| !v.is_empty() && v != "0")
}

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

#[derive(Clone)]
struct PresenceHardware {
    vcnl_active: Arc<AtomicBool>,
    ultrasonic_set: Arc<dyn Fn(bool) + Send + Sync>,
    ultrasonic_obs: Arc<dyn Fn() -> Option<audio::UltrasonicObservation> + Send + Sync>,
    capture_rate: u32,
}

/// Coalesced event-driven UI dirty signal bridging background Tokio/worker threads and
/// the Slint UI thread (`renderer.rs` `QUACK_POLL_CB`).
#[derive(Clone)]
pub(crate) struct UiDirtyWake {
    dirty: Arc<AtomicBool>,
    wake_pending: Arc<AtomicBool>,
    callback: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>,
}

impl UiDirtyWake {
    fn new(initial_dirty: bool) -> Self {
        Self {
            dirty: Arc::new(AtomicBool::new(initial_dirty)),
            wake_pending: Arc::new(AtomicBool::new(false)),
            callback: Arc::new(Mutex::new(None)),
        }
    }

    fn set_callback(&self, cb: Box<dyn Fn() + Send + Sync>) {
        let mut guard = self.callback.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(Arc::from(cb));
    }

    pub(crate) fn mark(&self) {
        self.dirty.store(true, Ordering::Release);
        if !self.wake_pending.swap(true, Ordering::AcqRel) {
            let cb = {
                let guard = self.callback.lock().unwrap_or_else(|e| e.into_inner());
                guard.as_ref().map(Arc::clone)
            };
            if let Some(cb) = cb {
                cb();
            }
        }
    }

    pub(crate) fn take(&self) -> bool {
        // Clear wake_pending before dirty so a concurrent mark() cannot be dropped without a wake.
        self.wake_pending.store(false, Ordering::Release);
        self.dirty.swap(false, Ordering::AcqRel)
    }

    fn dirty_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.dirty)
    }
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
    ui_dirty: UiDirtyWake,
    discovered_packs: Arc<Mutex<Vec<CharacterPackMeta>>>,
    mcp_server: Mutex<Option<(SocketAddr, tokio::task::JoinHandle<()>)>>,
    active_lyrics: Mutex<Option<ActiveLyricsState>>,
    voice_speaking: Arc<AtomicBool>,
    live_turns: Arc<Mutex<usize>>,
    camera: Option<CameraPrivacyMonitor>,
    voice_sound_boundary: Arc<AtomicU64>,
    dial: Arc<Mutex<Option<crate::dial::DialServer>>>,
    spotify: Mutex<Option<crate::music::SpotifyConnectSupervisor>>,
    camera_touch: Mutex<HashMap<String, bool>>,
    active_home_sheet: Mutex<Option<String>>,
    roster: Arc<Mutex<Option<PresenceRoster>>>,
    presence_config: PresenceConfig,
    stage_animations: bool,
    focus_config: FocusCfg,
    state_dir: PathBuf,
    character_dir: PathBuf,
    configured_wake_model: String,
    wake_cfg: QuackWakeCfg,
    wake_detector_cfg: wakeword::DetectorConfig,
    wake_models: Arc<Mutex<Vec<crate::wake_models::WakeWordModelInfo>>>,
    wake_enroll: Arc<Mutex<Option<Arc<WakeEnrollController>>>>,
    wake_toast: Arc<Mutex<Option<(String, Instant)>>>,
    youtube_pairing: Mutex<Option<tokio::task::JoinHandle<()>>>,
    screensaver_sync_notify: Arc<tokio::sync::Notify>,
    screensaver_syncing: Arc<AtomicBool>,
    photos_setup_requested: Arc<AtomicBool>,
    companion_server: Mutex<Option<quack_agent::companion::CompanionServerHandle>>,
    companion_avahi: Mutex<Option<crate::companion_ui::AvahiPublisher>>,
    companion_mdns_hostname: Mutex<String>,
    companion_dirty: Arc<AtomicBool>,
    active_glance_note_id: Mutex<Option<String>>,
    last_remote_focus: Arc<Mutex<Option<FocusMode>>>,
    family_link_sync_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    presence_hardware: Mutex<Option<PresenceHardware>>,
    #[cfg(feature = "qa")]
    qa_tx: tokio::sync::mpsc::Sender<crate::quack_qa::Request>,
    #[cfg(feature = "qa")]
    qa_rx: Mutex<tokio::sync::mpsc::Receiver<crate::quack_qa::Request>>,
    #[cfg(feature = "qa")]
    qa_next_voice: Mutex<Option<Arc<dyn VoiceSession>>>,
    #[cfg(feature = "qa")]
    qa_home_fixture: Option<Arc<crate::quack_qa::QaDemoHomeAdapter>>,
    touch_tx: tokio::sync::mpsc::UnboundedSender<(&'static str, Value)>,
}

struct VoiceActivity {
    speaking: Arc<AtomicBool>,
    turns: Arc<Mutex<usize>>,
}

impl Drop for VoiceActivity {
    fn drop(&mut self) {
        let mut turns = self.turns.lock().unwrap();
        *turns -= 1;
        self.speaking.store(*turns > 0, Ordering::Release);
    }
}

/// Bounded 20 ms PCM16 frame buffer between the capture/wake thread and the Gemini Live uplink.
/// 256 frames = 5.12 s (~160 KiB peak), ensuring one-shot wake-word + continuous prompt audio
/// never drops frames even during slow/cold TLS + WebSocket handshakes.
pub const LIVE_VOICE_PCM_CHANNEL_CAPACITY: usize = 256;

/// Maximum PCM16 bytes coalesced into a single uplink burst when draining queued connect backlog
/// (16,000 B = 500 ms at 16 kHz mono PCM16). Steady-state live frames flush immediately at 40 ms.
pub const LIVE_VOICE_MAX_BURST_BYTES: usize = 16_000;

/// Active live direct-voice turn handle held by `Core` for streaming 16 kHz mic PCM16
/// and instant (<1 ms) local Stop / barge-in cancellation.
pub struct LiveVoiceTurnHandle {
    pcm_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    cancel: Arc<AtomicBool>,
    preserve_resume: Arc<AtomicBool>,
    cancel_wake: Arc<tokio::sync::Notify>,
    voice_stream: Arc<Mutex<Option<Arc<Stream>>>>,
    dropped_pcm_frames: Arc<AtomicU64>,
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
        if let Err(tokio::sync::mpsc::error::TrySendError::Full(_)) = self.pcm_tx.try_send(bytes) {
            self.dropped_pcm_frames.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Number of capture frames dropped due to uplink channel saturation.
    pub fn dropped_pcm_frames(&self) -> u64 {
        self.dropped_pcm_frames.load(Ordering::Relaxed)
    }

    /// Immediately cancels the turn, bumps `turn_id` fencing, clears session resumption, and
    /// flushes/aborts speaker audio.
    pub fn cancel(&self, controller: &QuackApplianceController) {
        self.preserve_resume.store(false, Ordering::Release);
        self.cancel.store(true, Ordering::Release);
        self.cancel_wake.notify_one();
        controller.voice_sound_boundary.store(0, Ordering::Release);
        controller.runtime().ctx.sessions.barge_in();
        controller.runtime().ctx.clear_resume_token();
        if let Some(stream) = self.voice_stream.lock().unwrap().take() {
            let _ = stream.flush();
            stream.abort();
        }
        controller.mark_ui_dirty();
        log::info!(
            event = "quack_voice_cancelled",
            turn_id = self.turn_id,
            dropped_pcm_frames = self.dropped_pcm_frames();
            "Project Quack direct voice turn {} cancelled",
            self.turn_id
        );
    }

    /// Quietly closes an idle multi-turn session after follow-up timeout while preserving the
    /// latest `ResumeToken` so a follow-up wake retains conversational context.
    pub fn finish_idle(&self, controller: &QuackApplianceController) {
        self.preserve_resume.store(true, Ordering::Release);
        self.cancel.store(true, Ordering::Release);
        self.cancel_wake.notify_one();
        controller.voice_sound_boundary.store(0, Ordering::Release);
        if let Some(stream) = self.voice_stream.lock().unwrap().take() {
            let _ = stream.flush();
            stream.abort();
        }
        controller.mark_ui_dirty();
        log::info!(
            event = "quack_voice_idle_closed",
            turn_id = self.turn_id,
            dropped_pcm_frames = self.dropped_pcm_frames();
            "Project Quack direct voice turn {} closed quietly (resume token preserved)",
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
        let production = override_rt_cfg.is_none();
        let rt_cfg = match override_rt_cfg {
            Some(c) => c,
            None => build_runtime_config(cfg, &characters_dir)?,
        };
        let runtime = QuackRuntime::new(rt_cfg)?;
        discover_local_sound_packs(&packs_dir, &runtime);
        #[cfg(feature = "qa")]
        let qa_home_fixture = (std::env::var_os("HOME_COMPANION_QA_FIXTURES").is_some()
            && !runtime.home_configured())
            .then(|| Arc::new(crate::quack_qa::QaDemoHomeAdapter::new()));
        #[cfg(feature = "qa")]
        if std::env::var_os("HOME_COMPANION_QA_FIXTURES").is_some() {
            if let Some(home) = &qa_home_fixture {
                runtime.ctx.attach_home(home.clone());
                runtime.ctx.home_refresh.notify_one();
            }
            if runtime.ctx.sounds.list_packs().is_empty() {
                let repo_hint = std::env::var_os("QUACK_REPO_ROOT").map(PathBuf::from);
                for pack in crate::quack_qa::seed_demo_sound_packs(&packs_dir, repo_hint.as_deref()) {
                    runtime.ctx.sounds.register_pack(pack);
                }
            }
        }

        let language = if cfg.character.language.trim().is_empty() {
            "en".to_string()
        } else {
            cfg.character.language.clone()
        };

        let (touch_tx, mut touch_rx) =
            tokio::sync::mpsc::unbounded_channel::<(&'static str, Value)>();
        let touch_runtime = Arc::clone(&runtime);
        let ui_dirty = UiDirtyWake::new(true);
        let touch_dirty = ui_dirty.clone();
        let photos_setup_requested = Arc::new(AtomicBool::new(false));
        let touch_photos_setup = Arc::clone(&photos_setup_requested);
        tokio_rt.spawn(async move {
            while let Some((tool, args)) = touch_rx.recv().await {
                let volume_only = tool == "settings.patch"
                    && args.as_object()
                        .is_some_and(|args| args.len() == 1 && args.contains_key("volume"));
                let result = touch_runtime
                    .invoke(CallerPrincipal::TouchUi, tool, args)
                    .await;
                if !result.ok {
                    eprintln!("quack: {tool}: {}", result.output);
                } else if tool == "app.open"
                    && result.output.get("app").and_then(Value::as_str) == Some("photos")
                    && result.output.get("screensaver_started").and_then(Value::as_bool)
                        == Some(false)
                {
                    touch_photos_setup.store(true, Ordering::Release);
                }
                if !result.ok || !volume_only {
                    touch_dirty.mark();
                }
            }
        });
        let discovered_packs = discover_character_packs(&characters_dir);
        let initial_roster = PresenceRoster::from_entities(
            std::iter::empty(),
            &discovered_packs,
            &cfg.quack.presence,
        );
        #[cfg(feature = "qa")]
        let (qa_tx, qa_rx) = tokio::sync::mpsc::channel(32);
        let controller = Arc::new(Self {
            #[cfg(feature = "qa")]
            qa_tx,
            #[cfg(feature = "qa")]
            qa_rx: Mutex::new(qa_rx),
            #[cfg(feature = "qa")]
            qa_next_voice: Mutex::new(None),
            #[cfg(feature = "qa")]
            qa_home_fixture,
            tokio_rt,
            runtime,
            model: cfg.quack.model.clone(),
            api_key_env: cfg.quack.api_key_env.clone(),
            language,
            characters_dir,
            packs_dir,
            airplay_device_name: cfg.satellite.name.clone(),
            airplay_hls_enabled: cfg.airplay.enabled
                && cfg.airplay.hls != crate::airplay::HlsMode::Off,
            ui_dirty,
            discovered_packs: Arc::new(Mutex::new(discovered_packs)),
            touch_tx,
            youtube_pairing: Mutex::new(None),
            screensaver_sync_notify: Arc::new(tokio::sync::Notify::new()),
            screensaver_syncing: Arc::new(AtomicBool::new(false)),
            photos_setup_requested,
            companion_server: Mutex::new(None),
            companion_avahi: Mutex::new(None),
            companion_mdns_hostname: Mutex::new(crate::companion_ui::CompanionUiState::detect_hostname()),
            companion_dirty: Arc::new(AtomicBool::new(false)),
            active_glance_note_id: Mutex::new(None),
            last_remote_focus: Arc::new(Mutex::new(None)),
            family_link_sync_task: Mutex::new(None),
            presence_hardware: Mutex::new(None),
            mcp_server: Mutex::new(None),
            active_lyrics: Mutex::new(None),
            roster: Arc::new(Mutex::new(Some(initial_roster))),
            presence_config: cfg.quack.presence.clone(),
            stage_animations: cfg.screen.animations,
            focus_config: cfg.quack.focus.clone(),
            state_dir: cfg.state_dir(),
            character_dir: PathBuf::from(&cfg.character.dir),
            configured_wake_model: cfg.wake_word.model.clone(),
            wake_cfg: cfg.quack.wake.clone(),
            wake_detector_cfg: cfg.detector_config(),
            wake_models: Arc::new(Mutex::new(
                crate::wake_models::discover_wake_models_with_config(
                    &cfg.state_dir(),
                    Path::new(&cfg.character.dir),
                    &cfg.wake_word.model,
                    &cfg.quack.wake,
                ),
            )),
            wake_enroll: Arc::new(Mutex::new(None)),
            wake_toast: Arc::new(Mutex::new(None)),
            voice_speaking: Arc::new(AtomicBool::new(false)),
            live_turns: Arc::new(Mutex::new(0)),
            voice_sound_boundary: Arc::new(AtomicU64::new(0)),
            dial: Arc::new(Mutex::new(None)),
            spotify: Mutex::new(None),
            camera_touch: Mutex::new(HashMap::new()),
            active_home_sheet: Mutex::new(None),
            camera: if production && cfg.quack.enabled {
                CameraPrivacyMonitor::start()
                    .map_err(|err| log::warn!("camera monitor: {err}"))
                    .ok()
            } else {
                None
            },
        });
        // Pre-warm the embedded startup chime WAV decode + RMS envelope off the UI thread.
        controller.tokio_rt.spawn_blocking(|| {
            let _ = decode_startup_chime();
        });
        controller.start_home_refresh(production.then(|| cfg.clone()));
        controller.start_camera_discovery(cfg, production);
        if (std::env::var_os("HOME_COMPANION_QA_FIXTURES").is_some()
            || cfg!(feature = "simulator"))
            && !controller.runtime.ctx.weather.has_configured_sources()
        {
            controller
                .runtime
                .ctx
                .weather
                .set_snapshot(quack_agent::WeatherSnapshot::demo());
        } else {
            let saved_settings = controller.runtime.ctx.settings.get();
            if let (Some(latitude), Some(longitude)) = (
                saved_settings.weather_latitude,
                saved_settings.weather_longitude,
            ) {
                controller
                    .runtime
                    .ctx
                    .weather
                    .set_home_override(Some(quack_agent::DiscoveredLocation {
                        latitude,
                        longitude,
                        location_name: saved_settings
                            .weather_location_name
                            .unwrap_or_else(|| "Home".to_string()),
                        fahrenheit: saved_settings.weather_fahrenheit.unwrap_or(false),
                    }));
            }
            if !controller.runtime.ctx.weather.has_configured_sources() {
                let (ha_url, ha_token) = if production {
                    discover_ha_weather_credentials(cfg)
                } else {
                    (None, None)
                };
                controller
                    .runtime
                    .ctx
                    .weather
                    .add_fallback_provider(Arc::new(
                        quack_agent::AutoLocationWeatherProvider::new(ha_url, ha_token),
                    ));
            }
            let ctx = Arc::clone(&controller.runtime.ctx);
            let dirty = controller.ui_dirty.clone();
            let interval_secs = ctx.weather.config().effective_refresh_interval_secs();
            controller.tokio_rt.spawn(async move {
                loop {
                    match ctx.weather.refresh().await {
                        Ok(snap) => {
                            ctx.events.publish(quack_agent::QuackEvent::WeatherUpdated {
                                condition: snap.condition.clone(),
                                temperature_c: snap.temperature,
                                rain_soon: snap.rain_expected_soon(),
                                location: snap.location.clone(),
                            });
                            dirty.mark();
                        }
                        Err(err) => {
                            log::debug!("quack weather refresh: {err}");
                        }
                    }
                    tokio::time::sleep(Duration::from_secs(interval_secs)).await;
                }
            });
        }
        screensaver_ui::spawn_periodic_sync(
            &controller.tokio_rt,
            Arc::clone(&controller.runtime.ctx.screensaver),
            Arc::clone(&controller.screensaver_syncing),
            Arc::clone(&controller.screensaver_sync_notify),
            controller.ui_dirty.dirty_flag(),
        );
        controller.runtime.ctx.attach_wake_backend(Arc::new(QuackWakeBackend {
            state_dir: controller.state_dir.clone(),
            character_dir: controller.character_dir.clone(),
            configured_wake_model: controller.configured_wake_model.clone(),
            wake_cfg: controller.wake_cfg.clone(),
            wake_models: Arc::clone(&controller.wake_models),
            wake_enroll: Arc::clone(&controller.wake_enroll),
            runtime: Arc::clone(&controller.runtime),
            ui_dirty: controller.ui_dirty.clone(),
        }));
        Ok(controller)
    }

    fn start_camera_discovery(&self, cfg: &Config, production: bool) {
        use quack_agent::cameras::CameraAggregator;

        let ha_auth = if production {
            discover_ha_camera_auth(cfg)
        } else {
            None
        };
        let aggregator = Arc::new(CameraAggregator::from_config(
            &cfg.quack.cameras,
            cfg.quack.go2rtc.as_ref(),
            ha_auth,
        ));
        if !aggregator.has_providers() {
            return;
        }
        *self.runtime.ctx.camera_aggregator.write().unwrap() = Some(Arc::clone(&aggregator));
        let ctx = Arc::clone(&self.runtime.ctx);
        let dirty = self.ui_dirty.clone();
        let refresh_secs = cfg.quack.cameras.refresh_interval_seconds;
        self.tokio_rt.spawn(async move {
            loop {
                let (merged, health) = aggregator.refresh_all().await;
                {
                    let mut state = ctx.cameras.lock().unwrap();
                    if !merged.is_empty() || !health.is_empty() {
                        state.replace_catalog(merged, health);
                    }
                }
                dirty.mark();
                if refresh_secs == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(refresh_secs.max(15))).await;
            }
        });
    }

    pub fn start_dial(&self, cfg: &Config) {
        let port = cfg.quack.dial_port;
        if port == 0 || !cfg.web.enabled || self.runtime.ctx.youtube.viewer_backend() != YouTubeViewerBackend::WpeTv {
            return;
        }
        let name = self.airplay_device_name.clone();
        let state_dir = cfg.state_dir();
        let ctx = Arc::clone(&self.runtime.ctx);
        let dirty = self.ui_dirty.clone();
        let dial = Arc::downgrade(&self.dial);
        self.tokio_rt.spawn(async move {
            let config = match tokio::task::spawn_blocking(move || crate::dial::device_config(name, port, &state_dir)).await {
                Ok(Ok(config)) => config,
                Ok(Err(err)) => {
                    log::warn!("DIAL unavailable: {err}");
                    return;
                }
                Err(err) => {
                    log::warn!("DIAL startup worker: {err}");
                    return;
                }
            };
            let (server, mut events) = match crate::dial::DialServer::start(config).await {
                Ok(started) => started,
                Err(err) => {
                    log::warn!("DIAL unavailable: {err}");
                    return;
                }
            };
            if let Some(owner) = dial.upgrade() {
                *owner.lock().unwrap() = Some(server);
            } else {
                return;
            }
            while let Some(event) = events.recv().await {
                match event {
                    crate::dial::DialEvent::LaunchYouTube { url } => {
                        if let Err(err) = ctx.settings.set_active_app("youtube") {
                            log::warn!("DIAL could not open YouTube: {err}");
                            if let Some(owner) = dial.upgrade() && let Some(server) = owner.lock().unwrap().as_ref() {
                                server.mark_youtube_stopped();
                            }
                            continue;
                        }
                        ctx.youtube.open_dial(url);
                    }
                    crate::dial::DialEvent::LaunchYouTubeMusic { url } => {
                        if let Err(err) = ctx.settings.set_active_app("youtube") {
                            log::warn!("DIAL could not open YouTube Music: {err}");
                            if let Some(owner) = dial.upgrade() && let Some(server) = owner.lock().unwrap().as_ref() {
                                server.mark_youtube_stopped();
                            }
                            continue;
                        }
                        ctx.music.ingest_receiver_state(
                            "youtube_music",
                            quack_agent::music::MusicProviderKind::YouTubeMusic,
                            "YouTube Music",
                            "YouTube Music Cast",
                            "Connected via DIAL",
                            None,
                            None,
                            true,
                            0,
                            None,
                            150,
                            quack_agent::music::ClockConfidence::Estimated,
                            None,
                        );
                        ctx.youtube.open_dial(url);
                    }
                    crate::dial::DialEvent::StopYouTube => {
                        ctx.youtube.stop();
                        ctx.music.stop_local();
                        crate::ui::webview::request_close_youtube();
                    }
                }
                dirty.mark();
            }
        });
    }

    /// Start native Spotify Connect (`librespot`) when configured and installed on the host.
    /// Audio streams into Quack's single `audio::Player` mixer; `--onevent` metadata feeds
    /// `MusicService` and wakes the UI immediately.
    pub fn start_spotify_connect(&self, cfg: &Config, player: Player) {
        let Some(source) = cfg
            .quack
            .music
            .effective_sources()
            .into_iter()
            .find(|s| s.enabled && s.kind == quack_agent::music::MusicProviderKind::Spotify)
        else {
            return;
        };
        match crate::music::SpotifyConnectSupervisor::start_if_available(
            &source,
            &self.airplay_device_name,
            &cfg.state_dir(),
            player,
            Arc::clone(&self.runtime.ctx.music),
            Some(self.ui_dirty.dirty_flag()),
        ) {
            Ok(Some(supervisor)) => {
                log::info!(
                    event = "quack_spotify_connect_active",
                    device = supervisor.device_name(),
                    port = supervisor.zeroconf_port() as u64;
                    "Spotify Connect active as '{}' on port {}",
                    supervisor.device_name(),
                    supervisor.zeroconf_port()
                );
                *self.spotify.lock().unwrap() = Some(supervisor);
            }
            Ok(None) => {}
            Err(err) => {
                log::warn!("Spotify Connect unavailable: {err}");
            }
        }
    }

    fn start_home_refresh(&self, config: Option<Config>) {
        let ctx = Arc::clone(&self.runtime.ctx);
        let dirty = self.ui_dirty.clone();
        let roster = Arc::clone(&self.roster);
        let discovered_packs = Arc::clone(&self.discovered_packs);
        let presence_config = Arc::new(self.presence_config.clone());
        let focus_config = Arc::new(self.focus_config.clone());
        let last_observed_ha_focus_state = Arc::new(Mutex::new(None));
        let characters_dir = self.characters_dir.clone();
        let state_dir = self.state_dir.clone();
        let character_dir = self.character_dir.clone();
        let configured_wake_model = self.configured_wake_model.clone();
        let wake_cfg = self.wake_cfg.clone();
        let wake_models = Arc::clone(&self.wake_models);
        self.tokio_rt.spawn(async move {
            loop {
                let worker_ctx = Arc::clone(&ctx);
                let config = config.clone();
                let roster = Arc::clone(&roster);
                let discovered_packs = Arc::clone(&discovered_packs);
                let presence_config = Arc::clone(&presence_config);
                let focus_config = Arc::clone(&focus_config);
                let last_observed_ha_focus_state = Arc::clone(&last_observed_ha_focus_state);
                let characters_dir = characters_dir.clone();
                let state_dir = state_dir.clone();
                let character_dir = character_dir.clone();
                let configured_wake_model = configured_wake_model.clone();
                let wake_cfg = wake_cfg.clone();
                let wake_models = Arc::clone(&wake_models);
                if let Err(err) = tokio::task::spawn_blocking(move || {
                    if !worker_ctx.home_configured()
                        && let Some(config) = config
                    {
                        match discover_home_adapter(&config) {
                            Ok(Some(home)) => worker_ctx.attach_home(home),
                            Ok(None) => {}
                            Err(err) => log::warn!("quack: Home Assistant setup: {err}"),
                        }
                    }
                    let entities = if worker_ctx.home_configured() {
                        worker_ctx.home_entities_cached(Duration::ZERO)
                    } else {
                        Vec::new()
                    };
                    if !focus_config.ha_entity.trim().is_empty()
                        && let Some(entity) = entities.iter().find(|entity| {
                            entity.entity_id == focus_config.ha_entity.trim()
                        })
                    {
                        let mut last = last_observed_ha_focus_state.lock().unwrap();
                        if last.as_deref() != Some(entity.state.as_str()) {
                            let result = match focus_config.map_ha_state(&entity.state) {
                                Some(mode) if mode != worker_ctx.settings.get().focus_mode => {
                                    worker_ctx.settings.patch(SettingsPatch {
                                        focus_mode: Some(mode),
                                        ..Default::default()
                                    }).map(|_| ())
                                }
                                _ => Ok(()),
                            };
                            match result {
                                Ok(()) => *last = Some(entity.state.clone()),
                                Err(err) => log::warn!("quack: update Home Focus: {err}"),
                            }
                        }
                    }
                    let auto_sync = worker_ctx.settings.get().presence_auto_sync;
                    let kits = discover_character_packs(&characters_dir);
                    *discovered_packs.lock().unwrap() = kits.clone();
                    let roster_next = PresenceRoster::from_entities(
                        entities
                            .iter()
                            .filter(|entity| {
                                auto_sync
                                    || presence_config.guest_entity.as_deref()
                                        == Some(entity.entity_id.as_str())
                            })
                            .map(|entity| presence::HaEntity {
                                entity_id: &entity.entity_id,
                                state: &entity.state,
                                friendly_name: Some(&entity.friendly_name),
                            }),
                        &kits,
                        &presence_config,
                    );
                    *roster.lock().unwrap() = Some(roster_next);
                    let discovered_wake = crate::wake_models::discover_wake_models_with_config(
                        &state_dir,
                        &character_dir,
                        &configured_wake_model,
                        &wake_cfg,
                    );
                    *wake_models.lock().unwrap() = discovered_wake;
                })
                .await
                {
                    log::warn!("quack: Home Assistant refresh worker: {err}");
                }
                dirty.mark();
                let interval = if ctx.home_configured() { 30 } else { 2 };
                tokio::select! {
                    _ = ctx.home_refresh.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(interval)) => {}
                }
            }
        });
    }

    pub fn is_voice_speaking(&self) -> bool {
        self.voice_speaking.load(Ordering::Acquire)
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

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Cached list of installed post-install + bundled wake-word models (mWW v2 + Rustpotter).
    pub fn available_wake_models(&self) -> Vec<crate::wake_models::WakeWordModelInfo> {
        self.wake_models.lock().unwrap().clone()
    }

    /// Re-scan wake word directories off the UI thread so post-install drop-ins & recordings appear live.
    pub fn refresh_wake_models(&self) {
        let discovered = crate::wake_models::discover_wake_models_with_config(
            &self.state_dir,
            &self.character_dir,
            &self.configured_wake_model,
            &self.wake_cfg,
        );
        *self.wake_models.lock().unwrap() = discovered;
    }

    /// Attach live VCNL4200 Active Force and 48 kHz ultrasonic sonar hardware handles for `QuackUiDriver`.
    pub fn attach_presence_hardware(
        &self,
        vcnl_active: Arc<AtomicBool>,
        ultrasonic_set: Arc<dyn Fn(bool) + Send + Sync>,
        ultrasonic_obs: Arc<dyn Fn() -> Option<audio::UltrasonicObservation> + Send + Sync>,
        capture_rate: u32,
    ) {
        *self.presence_hardware.lock().unwrap() = Some(PresenceHardware {
            vcnl_active,
            ultrasonic_set,
            ultrasonic_obs,
            capture_rate,
        });
    }

    /// Attaches the live on-device wake-word enrollment worker consuming frames from `wake_thread`.
    pub fn attach_wake_enrollment(
        &self,
        mic: Arc<MicControl>,
        frames_rx: std::sync::mpsc::Receiver<audio::CaptureFrame>,
    ) {
        let wakewords_dir = self.state_dir.join("wakewords");
        let state_dir = self.state_dir.clone();
        let character_dir = self.character_dir.clone();
        let configured_wake_model = self.configured_wake_model.clone();
        let wake_cfg = self.wake_cfg.clone();
        let wake_models = Arc::clone(&self.wake_models);
        let runtime = Arc::clone(&self.runtime);
        let touch_tx = self.touch_tx.clone();
        let wake_toast = Arc::clone(&self.wake_toast);
        let ui_dirty = self.ui_dirty.clone();
        let enroll_dirty_flag = self.ui_dirty.dirty_flag();
        let on_saved = Arc::new(move |saved_id: String, saved_phrase: String| {
            let discovered = crate::wake_models::discover_wake_models_with_config(
                &state_dir,
                &character_dir,
                &configured_wake_model,
                &wake_cfg,
            );
            let settings = runtime.ctx.settings.get();
            let mut active: Vec<String> = crate::wake_models::resolve_active_wake_models(
                &discovered,
                &settings.active_wake_words,
                settings.wake_word.as_deref(),
                &wake_cfg.active,
                &configured_wake_model,
                wake_cfg.max_active,
            )
            .into_iter()
            .map(|m| m.id)
            .collect();
            *wake_models.lock().unwrap() = discovered;
            let max_cap = wake_cfg.max_active.clamp(1, wakeword::MAX_ACTIVE_WAKE_WORDS);
            if active.contains(&saved_id) {
                let _ = touch_tx.send(("wake.set_active", json!({ "ids": active })));
                *wake_toast.lock().unwrap() = Some((
                    format!("Updated \"{saved_phrase}\""),
                    Instant::now() + Duration::from_secs(4),
                ));
            } else if active.len() < max_cap {
                active.push(saved_id);
                let _ = touch_tx.send(("wake.set_active", json!({ "ids": active })));
                *wake_toast.lock().unwrap() = Some((
                    format!("Saved \"{saved_phrase}\" & turned on"),
                    Instant::now() + Duration::from_secs(4),
                ));
            } else {
                *wake_toast.lock().unwrap() = Some((
                    format!("Saved \"{saved_phrase}\" — turn one off to activate ({max_cap}/{max_cap})"),
                    Instant::now() + Duration::from_secs(5),
                ));
            }
            ui_dirty.mark();
        });
        let ctrl = Arc::new(WakeEnrollController::spawn(
            wakewords_dir,
            mic,
            frames_rx,
            enroll_dirty_flag,
            on_saved,
        ));
        *self.wake_enroll.lock().unwrap() = Some(ctrl);
    }

    pub fn wake_enroll_controller(&self) -> Option<Arc<WakeEnrollController>> {
        self.wake_enroll.lock().unwrap().clone()
    }

    /// Resolve up to `max_active` (1..=4) concurrently active wake words for current settings.
    pub fn active_wake_models(&self) -> Vec<crate::wake_models::WakeWordModelInfo> {
        let models = self.wake_models.lock().unwrap();
        let settings = self.runtime.ctx.settings.get();
        crate::wake_models::resolve_active_wake_models(
            &models,
            &settings.active_wake_words,
            settings.wake_word.as_deref(),
            &self.wake_cfg.active,
            &self.configured_wake_model,
            self.wake_cfg.max_active,
        )
    }

    /// Resolve the primary active wake word model (backward-compatible helper).
    pub fn active_wake_model(&self) -> Option<crate::wake_models::WakeWordModelInfo> {
        self.active_wake_models().into_iter().next()
    }

    pub fn wake_sensitivity_level(&self) -> wakeword::WakeSensitivityLevel {
        let s = self.runtime.ctx.settings.get().wake_sensitivity;
        let raw = if s.trim().is_empty() {
            self.wake_cfg.sensitivity.as_str()
        } else {
            s.as_str()
        };
        wakeword::WakeSensitivityLevel::parse(raw).unwrap_or_default()
    }

    fn set_wake_toast(&self, msg: impl Into<String>, secs: u64) {
        *self.wake_toast.lock().unwrap() =
            Some((msg.into(), Instant::now() + Duration::from_secs(secs)));
        self.mark_ui_dirty();
    }

    fn active_wake_toast(&self) -> String {
        let mut guard = self.wake_toast.lock().unwrap();
        if let Some((ref msg, until)) = *guard {
            if Instant::now() < until {
                return msg.clone();
            }
            *guard = None;
        }
        String::new()
    }

    /// Toggle one wake word on/off (enforcing `1..=max_active` with calm household toasts).
    pub fn toggle_wake_word(&self, id: &str, enable: bool) {
        let mut active: Vec<String> = self
            .active_wake_models()
            .into_iter()
            .map(|m| m.id)
            .collect();
        let needle = id.trim().to_ascii_lowercase();
        let max_cap = self
            .wake_cfg
            .max_active
            .clamp(1, wakeword::MAX_ACTIVE_WAKE_WORDS);
        if enable {
            if active.iter().any(|x| x == &needle) {
                return;
            }
            if active.len() >= max_cap {
                self.set_wake_toast(
                    format!("Up to {max_cap} wake words can be active at once"),
                    4,
                );
                return;
            }
            active.push(needle);
        } else {
            if active.len() <= 1 && active.iter().any(|x| x == &needle) {
                self.set_wake_toast("Keep at least 1 wake word active", 3);
                return;
            }
            active.retain(|x| x != &needle);
        }
        self.invoke_touch("wake.set_active", json!({ "ids": active }));
    }

    /// Cycle to the next installed wake word model and persist it via `settings.patch`.
    pub fn cycle_wake_word(&self) {
        let models = self.available_wake_models();
        if models.len() < 2 {
            return;
        }
        let current_id = self
            .active_wake_model()
            .map(|m| m.id)
            .unwrap_or_default();
        if let Some(next) = crate::wake_models::next_wake_model(&models, &current_id) {
            self.invoke_touch("wake.set_active", json!({ "ids": [next.id] }));
        }
    }

    pub fn set_ui_wake_callback(&self, cb: Box<dyn Fn() + Send + Sync>) {
        self.ui_dirty.set_callback(cb);
    }

    pub fn mark_ui_dirty(&self) {
        self.ui_dirty.mark();
    }

    pub fn take_ui_dirty(&self) -> bool {
        self.ui_dirty.take()
    }

    pub(crate) fn ui_dirty_flag(&self) -> Arc<AtomicBool> {
        self.ui_dirty.dirty_flag()
    }

    pub(crate) fn discovered_character_packs(&self) -> Vec<CharacterPackMeta> {
        self.discovered_packs.lock().unwrap().clone()
    }

    pub(crate) fn screensaver_syncing(&self) -> bool {
        self.screensaver_syncing.load(Ordering::Acquire)
    }

    pub(crate) fn take_photos_setup_requested(&self) -> bool {
        self.photos_setup_requested.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn trigger_screensaver_sync(&self) {
        self.screensaver_sync_notify.notify_one();
    }

    pub(crate) fn trigger_screensaver_sync_via_tool(&self) {
        if self.screensaver_syncing.swap(true, Ordering::AcqRel) {
            return;
        }
        self.mark_ui_dirty();
        let rt = Arc::clone(&self.runtime);
        let syncing = Arc::clone(&self.screensaver_syncing);
        let dirty = self.ui_dirty.clone();
        self.tokio_rt.spawn(async move {
            let res = rt
                .invoke(CallerPrincipal::TouchUi, "screensaver.sync_now", json!({}))
                .await;
            if !res.ok {
                log::warn!("screensaver.sync_now failed: {}", res.output);
            }
            syncing.store(false, Ordering::Release);
            dirty.mark();
        });
    }

    /// Substitutes the transport for the next real Core-triggered voice turn.
    #[cfg(feature = "qa")]
    pub fn inject_qa_voice(&self, session: Arc<dyn VoiceSession>) {
        *self.qa_next_voice.lock().unwrap() = Some(session);
    }

    /// Starts a live direct-voice turn on the shared Tokio runtime, streaming 16 kHz mic PCM16
    /// straight into `adk-realtime` (`GeminiRealtimeModel` -> `TungsteniteGeminiLiveSession`
    /// fallback) and playing returned 24 kHz audio through `audio::Player::open_voice_stream`.
    pub fn start_live_voice_turn(
        &self,
        player: Player,
        core_tx: std::sync::mpsc::Sender<CoreEvent>,
        ui_tx: std::sync::mpsc::Sender<UiCommand>,
        wake_language_hint: Option<String>,
    ) -> Result<LiveVoiceTurnHandle, String> {
        #[cfg(feature = "qa")]
        let injected = self.qa_next_voice.lock().unwrap().take();
        #[cfg(not(feature = "qa"))]
        let injected: Option<Arc<dyn VoiceSession>> = None;
        let api_key = if injected.is_some() {
            String::new()
        } else {
            std::env::var(&self.api_key_env)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("missing voice API key in env {}", self.api_key_env))?
        };

        let (pcm_tx, mut pcm_rx) =
            tokio::sync::mpsc::channel::<Vec<u8>>(LIVE_VOICE_PCM_CHANNEL_CAPACITY);
        let cancel = Arc::new(AtomicBool::new(false));
        let preserve_resume = Arc::new(AtomicBool::new(false));
        let cancel_wake = Arc::new(tokio::sync::Notify::new());
        let wake_bg = Arc::clone(&cancel_wake);
        let voice_stream: Arc<Mutex<Option<Arc<Stream>>>> = Arc::new(Mutex::new(None));
        let dropped_pcm_frames = Arc::new(AtomicU64::new(0));

        let runtime = Arc::clone(&self.runtime);
        let initial_turn_id = runtime.ctx.sessions.begin_turn();
        let presentation_id = runtime.ctx.sessions.current_presentation_id();
        let model = self.model.clone();
        let ui_dirty = self.ui_dirty.clone();
        let sound_boundary = Arc::clone(&self.voice_sound_boundary);
        let cancel_bg = Arc::clone(&cancel);
        let preserve_resume_bg = Arc::clone(&preserve_resume);
        let stream_bg = Arc::clone(&voice_stream);
        let dropped_bg = Arc::clone(&dropped_pcm_frames);

        let activity = VoiceActivity {
            speaking: Arc::clone(&self.voice_speaking),
            turns: Arc::clone(&self.live_turns),
        };
        {
            let mut turns = activity.turns.lock().unwrap();
            *turns += 1;
            activity.speaking.store(true, Ordering::Release);
        }
        self.tokio_rt.spawn(async move {
            struct CompletedToolCall {
                call_id: String,
                wire_name: String,
                started_ms: u64,
                arguments: Value,
                res: ToolInvocationResult,
            }
            struct VoiceAudioFeeder {
                tx: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
                task: tokio::task::JoinHandle<()>,
            }
            enum LoopAction {
                Voice(Result<Option<VoiceEvent>, String>),
                ToolDone(CompletedToolCall),
                AudioDrained,
                InboxWake,
                Cancelled,
            }

            let mut turn_id = initial_turn_id;
            let mut timer = ActiveTurnTimer::start(turn_id, presentation_id);
            let lead_id = runtime
                .ctx
                .settings
                .get()
                .effective_lead_character_id()
                .to_string();
            let voice = runtime.ctx.characters.resolve_voice(
                &lead_id,
                quack_agent::voice::GEMINI_LIVE_VOICES,
                quack_agent::voice::DEFAULT_GEMINI_LIVE_VOICE,
            );
            let system_instruction =
                runtime.prompt_preview_cached_with_wake_hint(None, wake_language_hint.as_deref());
            let tools = voice_tool_definitions(&runtime);
            log::info!("quack voice turn {turn_id}: lead={lead_id} voice={voice}");
            let cfg = VoiceSessionConfig {
                model: model.clone(),
                system_instruction,
                voice,
                tools,
                manual_vad: false,
            };

            let opts = VoiceConnectOptions::default()
                .with_resume_handle(runtime.ctx.sessions.resume_token());
            let connection = if let Some(session) = injected {
                Ok(session)
            } else {
                tokio::select! {
                    result = connect_voice_session(&api_key, cfg, opts) => result.map(|c| c.session),
                    _ = wake_bg.notified() => return,
                }
            };
            let session = match connection {
                Ok(session) => session,
                Err(err) => {
                    timer.trace.reply_summary = Some(err.clone());
                    runtime.ctx.traces.push(timer.finish("error"));
                    drop(activity);
                    if runtime.ctx.sessions.is_turn_current(turn_id) {
                        let _ = core_tx.send(CoreEvent::QuackVoiceDone {
                            ok: false,
                            error: Some(err),
                        });
                    }
                    return;
                }
            };
            timer.mark_ws_ready();
            runtime.ctx.sessions.mark_connected();

            // Gate audio uplink on `setupComplete` (`SessionReady` or first non-error server
            // event for mocks), then coalesce queued one-shot connect backlog into bursts up to
            // `LIVE_VOICE_MAX_BURST_BYTES` (500 ms) so opening words never drop or crawl.
            let setup_ready = Arc::new(AtomicBool::new(false));
            let setup_ready_notify = Arc::new(tokio::sync::Notify::new());
            let uplink_session = Arc::clone(&session);
            let uplink_cancel = Arc::clone(&cancel_bg);
            let uplink_cancel_wake = Arc::clone(&wake_bg);
            let uplink_ready = Arc::clone(&setup_ready);
            let uplink_ready_notify = Arc::clone(&setup_ready_notify);
            let uplink_task = tokio::spawn(async move {
                while !uplink_ready.load(Ordering::Acquire) {
                    if uplink_cancel.load(Ordering::Acquire) {
                        return;
                    }
                    tokio::select! {
                        _ = uplink_ready_notify.notified() => {}
                        _ = uplink_cancel_wake.notified() => return,
                    }
                }
                while let Some(mut chunk) = pcm_rx.recv().await {
                    if uplink_cancel.load(Ordering::Acquire) {
                        break;
                    }
                    while chunk.len() < LIVE_VOICE_MAX_BURST_BYTES {
                        match pcm_rx.try_recv() {
                            Ok(next) => chunk.extend_from_slice(&next),
                            Err(_) => break,
                        }
                    }
                    if uplink_session.send_pcm16_16k(&chunk).await.is_err() {
                        break;
                    }
                }
            });

            let mut job_rx = runtime.ctx.jobs.subscribe();
            let job_inbox_runtime = Arc::clone(&runtime);
            let job_inbox_task = tokio::spawn(async move {
                loop {
                    match job_rx.recv().await {
                        Ok(ev) => job_inbox_runtime.ctx.voice_inbox.push_job_event(ev),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });

            let (tool_res_tx, mut tool_res_rx) =
                tokio::sync::mpsc::unbounded_channel::<CompletedToolCall>();
            let mut in_flight_tools: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
            let inbox_notify = runtime.ctx.voice_inbox.notify_handle();

            let mut audio_feeder: Option<VoiceAudioFeeder> = None;
            let mut audio_drain_rx: Option<tokio::sync::oneshot::Receiver<()>> = None;
            let mut audio_drain_task: Option<tokio::task::JoinHandle<()>> = None;
            let mut go_away_received = false;

            let mut heard = String::new();
            let mut answer = String::new();
            let mut speaking_notified = false;
            let mut thinking_notified = false;
            let mut pending_sound = None;
            let mut outcome_ok = true;
            let mut outcome_err: Option<String> = None;

            let mark_setup_ready = || {
                if !setup_ready.swap(true, Ordering::AcqRel) {
                    setup_ready_notify.notify_waiters();
                }
            };

            loop {
                if cancel_bg.load(Ordering::Acquire)
                    || !runtime.ctx.sessions.is_turn_current(turn_id)
                {
                    break;
                }
                let turn_idle = !thinking_notified
                    && !speaking_notified
                    && audio_drain_rx.is_none()
                    && in_flight_tools.is_empty();
                let has_pending_inbox = runtime.ctx.voice_inbox.pending_count() > 0;
                let action = tokio::select! {
                    event = session.next_event(Duration::from_secs(25)) => LoopAction::Voice(event),
                    Some(completed) = tool_res_rx.recv() => LoopAction::ToolDone(completed),
                    _ = async {
                        if let Some(rx) = audio_drain_rx.as_mut() {
                            let _ = rx.await;
                        }
                    }, if audio_drain_rx.is_some() => LoopAction::AudioDrained,
                    _ = inbox_notify.notified(), if turn_idle => LoopAction::InboxWake,
                    _ = tokio::time::sleep(Duration::from_millis(80)), if turn_idle && has_pending_inbox => LoopAction::InboxWake,
                    _ = wake_bg.notified() => LoopAction::Cancelled,
                };
                if cancel_bg.load(Ordering::Acquire) || !runtime.ctx.sessions.is_turn_current(turn_id) {
                    break;
                }
                match action {
                    LoopAction::Cancelled => break,
                    LoopAction::AudioDrained => {
                        audio_drain_rx = None;
                        audio_drain_task = None;
                        if cancel_bg.load(Ordering::Acquire)
                            || !runtime.ctx.sessions.is_turn_current(turn_id)
                        {
                            break;
                        }
                        timer.trace.reply_summary = (!answer.is_empty()).then(|| answer.clone());
                        runtime.ctx.traces.push(timer.finish("ok"));
                        timer = ActiveTurnTimer::start(
                            turn_id,
                            runtime.ctx.sessions.current_presentation_id(),
                        );
                        timer.mark_ws_ready();
                        heard.clear();
                        answer.clear();
                        thinking_notified = false;
                        speaking_notified = false;
                        if let Some(id) = pending_sound.take().filter(|id| {
                            runtime.ctx.sounds.active().is_some_and(|sound| {
                                sound.playing && sound.presentation_id == *id
                            })
                        }) {
                            let _ = core_tx.send(CoreEvent::QuackVoicePauseMic);
                            sound_boundary.store(id, Ordering::Release);
                        } else if !go_away_received {
                            let _ = core_tx.send(CoreEvent::QuackVoiceResumeListening);
                        }
                        if go_away_received {
                            log::info!(
                                event = "quack_voice_go_away_rotate",
                                turn_id = turn_id;
                                "rotating Gemini Live session cleanly at idle boundary after GoAway"
                            );
                            break;
                        }
                        if in_flight_tools.is_empty()
                            && let Some(msg) = runtime.ctx.voice_inbox.drain_when_idle(
                                runtime.ctx.settings.get().focus_mode,
                                Some(turn_id),
                            )
                        {
                            let _ = session.send_text(&msg).await;
                        }
                    }
                    LoopAction::InboxWake => {
                        if !thinking_notified
                            && !speaking_notified
                            && audio_drain_rx.is_none()
                            && in_flight_tools.is_empty()
                            && let Some(msg) = runtime.ctx.voice_inbox.drain_when_idle(
                                runtime.ctx.settings.get().focus_mode,
                                Some(turn_id),
                            )
                        {
                            let _ = session.send_text(&msg).await;
                        }
                    }
                    LoopAction::ToolDone(completed) => {
                        if in_flight_tools.remove(&completed.call_id).is_none() {
                            continue;
                        }
                        timer.mark_tool_done();
                        ui_dirty.mark();
                        if completed.res.ok
                            && matches!(
                                completed.res.tool.as_str(),
                                "sounds.play" | "sounds.replay" | "sounds.different"
                            )
                        {
                            pending_sound = runtime
                                .ctx
                                .sounds
                                .active()
                                .filter(|s| s.playing)
                                .map(|s| s.presentation_id);
                            timer.mark_first_frame();
                        }
                        timer.trace.tools.push(ToolTraceEntry {
                            tool: completed.res.tool.clone(),
                            principal: CallerPrincipal::FamilyVoice.as_str().to_string(),
                            started_ms: completed.started_ms,
                            duration_ms: completed.res.duration_ms,
                            ok: completed.res.ok,
                            input_summary: completed.arguments,
                            output_summary: completed.res.output.clone(),
                        });
                        if !cancel_bg.load(Ordering::Acquire)
                            && runtime.ctx.sessions.is_turn_current(turn_id)
                        {
                            let _ = session
                                .send_tool_response(
                                    &completed.call_id,
                                    &completed.wire_name,
                                    completed.res.output,
                                )
                                .await;
                        }
                        if runtime.ctx.is_conversation_ended(turn_id) {
                            break;
                        }
                    }
                    LoopAction::Voice(event) => match event {
                        Ok(Some(VoiceEvent::SessionReady)) => {
                            timer.mark_ws_ready();
                            mark_setup_ready();
                        }
                        Ok(Some(VoiceEvent::ResumeToken(tok))) => {
                            mark_setup_ready();
                            runtime.ctx.sessions.set_resume_token(tok);
                        }
                        Ok(Some(VoiceEvent::InputTranscript(delta))) => {
                            mark_setup_ready();
                            heard.push_str(&delta);
                            timer.trace.utterance_summary = Some(heard.clone());
                            let _ = ui_tx.send(UiCommand::Heard(heard.clone()));
                        }
                        Ok(Some(VoiceEvent::InputTranscriptComplete(transcript))) => {
                            mark_setup_ready();
                            if let Some(transcript) = transcript {
                                heard = transcript;
                                timer.trace.utterance_summary = Some(heard.clone());
                                let _ = ui_tx.send(UiCommand::Heard(heard.clone()));
                            }
                            if !thinking_notified && !speaking_notified {
                                thinking_notified = true;
                                timer.mark_end_of_speech();
                                let _ = core_tx.send(CoreEvent::QuackVoiceThinking);
                            }
                        }
                        Ok(Some(event)) if event.spoken_caption_delta().is_some() => {
                            mark_setup_ready();
                            if !runtime.ctx.sessions.is_turn_current(turn_id) {
                                continue;
                            }
                            if !thinking_notified && !speaking_notified {
                                thinking_notified = true;
                                timer.mark_end_of_speech();
                                let _ = core_tx.send(CoreEvent::QuackVoiceThinking);
                            }
                            answer.push_str(event.spoken_caption_delta().unwrap());
                            let _ = ui_tx.send(UiCommand::Answer(answer.clone()));
                        }
                        Ok(Some(VoiceEvent::AudioPcm24k(bytes))) => {
                            mark_setup_ready();
                            if cancel_bg.load(Ordering::Acquire)
                                || !runtime.ctx.sessions.is_turn_current(turn_id)
                            {
                                runtime.ctx.traces.record_dropped_stale_audio(1);
                                continue;
                            }
                            // If a previous reply's audio drain was still finishing when new
                            // speech audio arrives, cancel the stale drain immediately.
                            if let Some(handle) = audio_drain_task.take() {
                                handle.abort();
                            }
                            audio_drain_rx = None;
                            timer.mark_first_audio();
                            if !speaking_notified {
                                speaking_notified = true;
                                let _ = core_tx.send(CoreEvent::QuackVoiceSpeaking);
                            }
                            if audio_feeder.is_none() {
                                let st = Arc::new(player.open_voice_stream(StreamFormat {
                                    rate: 24_000,
                                    width: 2,
                                    channels: 1,
                                }));
                                *stream_bg.lock().unwrap() = Some(Arc::clone(&st));
                                let (tx, mut rx) =
                                    tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
                                let task = tokio::task::spawn_blocking(move || {
                                    while let Some(chunk) = rx.blocking_recv() {
                                        if st.push(&chunk).is_err() {
                                            break;
                                        }
                                    }
                                });
                                audio_feeder = Some(VoiceAudioFeeder { tx: Some(tx), task });
                            }
                            if let Some(ref feeder) = audio_feeder
                                && let Some(ref tx) = feeder.tx
                            {
                                let _ = tx.send(bytes);
                            }
                        }
                        Ok(Some(VoiceEvent::ToolCall {
                            call_id,
                            name,
                            mut arguments,
                        })) => {
                            mark_setup_ready();
                            if cancel_bg.load(Ordering::Acquire)
                                || !runtime.ctx.sessions.is_turn_current(turn_id)
                            {
                                continue;
                            }
                            if !thinking_notified && !speaking_notified {
                                thinking_notified = true;
                                timer.mark_end_of_speech();
                                let _ = core_tx.send(CoreEvent::QuackVoiceThinking);
                            }
                            timer.mark_tool_call();
                            let started_ms = timer.elapsed_ms();
                            let needs_sound_lang = matches!(
                                name.as_str(),
                                "sounds_play"
                                    | "sounds.play"
                                    | "sounds_create"
                                    | "sounds.create"
                                    | "sounds_different"
                                    | "sounds.different"
                            ) || (name == "sounds"
                                && arguments
                                    .get("action")
                                    .and_then(Value::as_str)
                                    .is_some_and(|a| matches!(a, "play" | "create" | "different")));
                            if needs_sound_lang
                                && let Some(args) = arguments.as_object_mut()
                            {
                                args.entry("lang").or_insert_with(|| {
                                    json!(runtime.ctx.language_for_transcript_with_hint(
                                        &heard,
                                        wake_language_hint.as_deref()
                                    ))
                                });
                            }
                            remove_model_confirmation(&mut arguments);
                            let rt_bg = Arc::clone(&runtime);
                            let tx_bg = tool_res_tx.clone();
                            let call_id_bg = call_id.clone();
                            let wire_name_bg = name.clone();
                            let args_bg = arguments.clone();
                            let handle = tokio::spawn(async move {
                                let res = rt_bg
                                    .invoke(CallerPrincipal::FamilyVoice, &wire_name_bg, args_bg.clone())
                                    .await;
                                let _ = tx_bg.send(CompletedToolCall {
                                    call_id: call_id_bg,
                                    wire_name: wire_name_bg,
                                    started_ms,
                                    arguments: args_bg,
                                    res,
                                });
                            });
                            if let Some(prev) = in_flight_tools.insert(call_id, handle) {
                                prev.abort();
                            }
                        }
                        Ok(Some(VoiceEvent::ToolCallCancelled(ids))) => {
                            for id in ids {
                                if let Some(handle) = in_flight_tools.remove(&id) {
                                    handle.abort();
                                }
                            }
                        }
                        Ok(Some(VoiceEvent::GoAway { time_left_ms })) => {
                            go_away_received = true;
                            log::warn!(
                                event = "quack_voice_go_away",
                                time_left_ms = time_left_ms;
                                "Gemini Live GoAway received (time_left_ms={time_left_ms:?}); will rotate cleanly at next idle boundary"
                            );
                        }
                        Ok(Some(VoiceEvent::Interrupted)) => {
                            // Full-duplex server barge-in: abort tools and flush speaker audio in
                            // <1 ms, advance monotonic turn fencing, and keep the live WebSocket
                            // session open so Gemini answers the user's interruption seamlessly.
                            timer.mark_barge_in();
                            for (_, handle) in in_flight_tools.drain() {
                                handle.abort();
                            }
                            if let Some(handle) = audio_drain_task.take() {
                                handle.abort();
                            }
                            audio_drain_rx = None;
                            if let Some(mut feeder) = audio_feeder.take() {
                                feeder.tx.take();
                                feeder.task.abort();
                            }
                            if let Some(st) = stream_bg.lock().unwrap().take() {
                                let _ = st.flush();
                                st.abort();
                            }
                            timer.trace.reply_summary = (!answer.is_empty()).then(|| answer.clone());
                            runtime.ctx.traces.push(timer.finish("interrupted"));
                            turn_id = runtime.ctx.sessions.barge_in();
                            timer = ActiveTurnTimer::start(
                                turn_id,
                                runtime.ctx.sessions.current_presentation_id(),
                            );
                            timer.mark_ws_ready();
                            heard.clear();
                            answer.clear();
                            thinking_notified = false;
                            speaking_notified = false;
                            pending_sound = None;
                            let _ = ui_tx.send(UiCommand::Heard(String::new()));
                            let _ = ui_tx.send(UiCommand::Answer(String::new()));
                            let _ = core_tx.send(CoreEvent::QuackVoiceResumeListening);
                            ui_dirty.mark();
                        }
                        Ok(Some(VoiceEvent::TurnComplete)) => {
                            mark_setup_ready();
                            if audio_feeder.is_some() || stream_bg.lock().unwrap().is_some() {
                                // Drain buffered playback asynchronously so `select!` stays 100%
                                // responsive to barge-in (`Interrupted`) and `cancel` while the
                                // tail of the spoken reply plays out.
                                let feeder = audio_feeder.take();
                                if let Some(prev) = audio_drain_task.take() {
                                    prev.abort();
                                }
                                let (done_tx, done_rx) = tokio::sync::oneshot::channel();
                                let drain_stream = Arc::clone(&stream_bg);
                                let drain_player = player.clone();
                                let drain_cancel = Arc::clone(&cancel_bg);
                                let handle = tokio::spawn(async move {
                                    if let Some(mut f) = feeder {
                                        f.tx.take();
                                        let _ = f.task.await;
                                    }
                                    drain_voice_audio(&drain_stream, &drain_player, &drain_cancel)
                                        .await;
                                    let _ = done_tx.send(());
                                });
                                audio_drain_task = Some(handle);
                                audio_drain_rx = Some(done_rx);
                            } else {
                                // Silent/tool-only turn: complete immediately on the hot path.
                                if cancel_bg.load(Ordering::Acquire)
                                    || !runtime.ctx.sessions.is_turn_current(turn_id)
                                {
                                    break;
                                }
                                timer.trace.reply_summary =
                                    (!answer.is_empty()).then(|| answer.clone());
                                runtime.ctx.traces.push(timer.finish("ok"));
                                timer = ActiveTurnTimer::start(
                                    turn_id,
                                    runtime.ctx.sessions.current_presentation_id(),
                                );
                                timer.mark_ws_ready();
                                heard.clear();
                                answer.clear();
                                thinking_notified = false;
                                speaking_notified = false;
                                if let Some(id) = pending_sound.take().filter(|id| {
                                    runtime.ctx.sounds.active().is_some_and(|sound| {
                                        sound.playing && sound.presentation_id == *id
                                    })
                                }) {
                                    let _ = core_tx.send(CoreEvent::QuackVoicePauseMic);
                                    sound_boundary.store(id, Ordering::Release);
                                } else if !go_away_received {
                                    let _ = core_tx.send(CoreEvent::QuackVoiceResumeListening);
                                }
                                if go_away_received {
                                    log::info!(
                                        event = "quack_voice_go_away_rotate",
                                        turn_id = turn_id;
                                        "rotating Gemini Live session cleanly at idle boundary after GoAway"
                                    );
                                    break;
                                }
                                if in_flight_tools.is_empty()
                                    && let Some(msg) = runtime.ctx.voice_inbox.drain_when_idle(
                                        runtime.ctx.settings.get().focus_mode,
                                        Some(turn_id),
                                    )
                                {
                                    let _ = session.send_text(&msg).await;
                                }
                            }
                        }
                        Ok(None) => break,
                        Ok(Some(VoiceEvent::Error(e))) => {
                            outcome_ok = false;
                            outcome_err = Some(e);
                            break;
                        }
                        Ok(Some(_)) => {}
                        Err(e) => {
                            if !cancel_bg.load(Ordering::Acquire) {
                                outcome_ok = false;
                                outcome_err = Some(e);
                            }
                            break;
                        }
                    },
                }
            }

            uplink_task.abort();
            job_inbox_task.abort();
            for (_, handle) in in_flight_tools.drain() {
                handle.abort();
            }
            let preserve_idle = preserve_resume_bg.load(Ordering::Acquire);
            if runtime.ctx.sessions.is_turn_current(turn_id) {
                if !outcome_ok
                    || (cancel_bg.load(Ordering::Acquire) && !preserve_idle)
                    || runtime.ctx.is_conversation_ended(turn_id)
                {
                    runtime.ctx.clear_resume_token();
                }
                sound_boundary.store(0, Ordering::Release);
            }
            runtime.ctx.sessions.mark_closed();
            let _ = session.close().await;

            if cancel_bg.load(Ordering::Acquire) {
                if let Some(handle) = audio_drain_task.take() {
                    handle.abort();
                }
                if let Some(mut f) = audio_feeder.take() {
                    f.tx.take();
                    f.task.abort();
                }
                if let Some(st) = stream_bg.lock().unwrap().take() {
                    let _ = st.flush();
                    st.abort();
                }
            } else {
                if let Some(handle) = audio_drain_task.take() {
                    let _ = handle.await;
                }
                if let Some(mut f) = audio_feeder.take() {
                    f.tx.take();
                    let _ = f.task.await;
                }
                drain_voice_audio(&stream_bg, &player, &cancel_bg).await;
            }

            let dropped = dropped_bg.load(Ordering::Relaxed);
            if dropped > 0 {
                log::warn!(
                    event = "quack_voice_pcm_dropped",
                    turn_id = turn_id,
                    dropped_frames = dropped;
                    "Project Quack voice turn {turn_id} dropped {dropped} mic PCM frame(s)"
                );
            }

            timer.trace.reply_summary = outcome_err
                .clone()
                .or_else(|| (!answer.is_empty()).then_some(answer));
            let status = if cancel_bg.load(Ordering::Acquire) && !preserve_idle {
                "interrupted"
            } else if outcome_ok {
                "ok"
            } else {
                "error"
            };
            runtime.ctx.traces.push(timer.finish(status));
            ui_dirty.mark();
            drop(activity);
            if !cancel_bg.load(Ordering::Acquire) && runtime.ctx.sessions.is_turn_current(turn_id) {
                let _ = core_tx.send(CoreEvent::QuackVoiceDone {
                    ok: outcome_ok,
                    error: outcome_err,
                });
            }
        });

        Ok(LiveVoiceTurnHandle {
            pcm_tx,
            cancel,
            preserve_resume,
            cancel_wake,
            voice_stream,
            dropped_pcm_frames,
            turn_id: initial_turn_id,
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

    fn invoke_touch(&self, tool: &'static str, args: Value) {
        if let Err(err) = self.touch_tx.send((tool, args)) {
            eprintln!("quack: queue {tool}: {err}");
        }
    }

    fn cancel_youtube_pairing(&self) {
        if let Some(task) = self.youtube_pairing.lock().unwrap().take() {
            task.abort();
        }
        self.runtime.ctx.youtube.cancel_pairing();
        self.mark_ui_dirty();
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
        self.start_mcp_http_with_auth(bind_addr, Vec::new(), None)
    }

    /// Start the inbound Streamable HTTP JSON-RPC 2.0 MCP server on `bind_addr` with
    /// optional peer IP allowlist and Bearer token authentication.
    /// Non-loopback bind addresses fail closed unless `allow_ips` or `bearer_token` is set.
    pub fn start_mcp_http_with_auth(
        &self,
        bind_addr: &str,
        allow_ips: Vec<std::net::IpAddr>,
        bearer_token: Option<String>,
    ) -> Result<SocketAddr, String> {
        let bearer_token = bearer_token.filter(|t| !t.trim().is_empty());
        if let Ok(addr) = bind_addr.parse::<SocketAddr>()
            && !addr.ip().is_loopback()
            && allow_ips.is_empty()
            && bearer_token.is_none()
        {
            return Err(format!(
                "refusing non-loopback MCP HTTP bind {bind_addr:?} without allow_ips or bearer_token"
            ));
        }

        let (listener, local_addr) = self
            .tokio_rt
            .block_on(mcp_server::bind_http(bind_addr))
            .map_err(|e| format!("bind quack MCP HTTP on {bind_addr}: {e}"))?;
        if !local_addr.ip().is_loopback() && allow_ips.is_empty() && bearer_token.is_none() {
            return Err(format!(
                "refusing non-loopback MCP HTTP bind {local_addr} without allow_ips or bearer_token"
            ));
        }

        let runtime = Arc::clone(&self.runtime);
        #[cfg(feature = "qa")]
        let tool: Option<mcp_server::LoopbackTool> = {
            let tx = self.qa_tx.clone();
            Some(Arc::new(move |name, args| {
                let tx = tx.clone();
                Box::pin(async move {
                    let (reply, answer) = tokio::sync::oneshot::channel();
                    let timeout = qa_reply_timeout(&name, &args);
                    tx.try_send(crate::quack_qa::Request { name, args, reply })
                        .map_err(|err| format!("queue QA request: {err}"))?;
                    tokio::time::timeout(timeout, answer).await
                        .map_err(|_| "UI did not answer QA request".to_string())?
                        .map_err(|_| "UI dropped QA request".to_string())?
                })
            }))
        };
        #[cfg(not(feature = "qa"))]
        let tool = None;
        let handle = self.tokio_rt.spawn(async move {
            if let Err(e) = mcp_server::serve_http_with_options(
                runtime,
                CallerPrincipal::ExternalMcp,
                listener,
                allow_ips,
                bearer_token,
                tool,
            )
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

    /// Start the embedded Local Web Companion HTTP server (`Phone Companion`) and optional Avahi mDNS publisher.
    pub fn start_companion_server(&self, cfg: &Config) -> Result<SocketAddr, String> {
        let friendly_name = {
            let custom = cfg.quack.companion_name.trim();
            if !custom.is_empty() {
                custom.to_string()
            } else {
                let sat = cfg.satellite.name.trim();
                if !sat.is_empty() {
                    sat.to_string()
                } else {
                    "Quack".to_string()
                }
            }
        };
        let mdns_hostname = crate::companion_ui::CompanionUiState::detect_hostname();
        let companion_cfg = quack_agent::companion::CompanionConfig {
            bind_addr: cfg.quack.companion_bind.clone(),
            friendly_name: friendly_name.clone(),
            mdns_hostname: mdns_hostname.clone(),
            state_dir: cfg.state_dir(),
            ui_dirty: Some(Arc::clone(&self.companion_dirty)),
        };
        let handle = self.tokio_rt.block_on(
            quack_agent::companion::start_companion_server(Arc::clone(&self.runtime), companion_cfg),
        )?;
        let local_addr = handle.local_addr();
        let avahi = if !local_addr.ip().is_loopback() {
            Some(crate::companion_ui::AvahiPublisher::spawn(
                &friendly_name,
                local_addr.port(),
                &mdns_hostname,
            ))
        } else {
            None
        };
        *self.companion_mdns_hostname.lock().unwrap() = mdns_hostname;
        *self.companion_avahi.lock().unwrap() = avahi;
        if let Some(prev) = self.companion_server.lock().unwrap().replace(handle) {
            prev.shutdown();
        }
        let sync_ctx = Arc::clone(&self.runtime.ctx);
        let sync_dirty = self.ui_dirty.clone();
        let sync_last_remote_focus = Arc::clone(&self.last_remote_focus);
        let sync_task = self.tokio_rt.spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(300));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            loop {
                if sync_ctx.family_link.linked_peer_count() > 0 {
                    let reports = sync_ctx.family_link.sync_all_peers(&sync_ctx.screensaver).await;
                    let current_focus = sync_ctx.settings.get().focus_mode;
                    if let Some(peer_mode) = reports
                        .into_iter()
                        .find_map(|r| r.ok.then_some(r.peer_focus).flatten())
                        && peer_mode != current_focus
                    {
                        *sync_last_remote_focus.lock().unwrap() = Some(peer_mode);
                        if let Err(err) = sync_ctx.settings.patch(SettingsPatch {
                            focus_mode: Some(peer_mode),
                            ..Default::default()
                        }) {
                            *sync_last_remote_focus.lock().unwrap() = None;
                            log::warn!("quack: apply synced peer focus: {err}");
                        }
                    }
                    sync_dirty.mark();
                }
                ticker.tick().await;
            }
        });
        if let Some(prev_sync) = self.family_link_sync_task.lock().unwrap().replace(sync_task) {
            prev_sync.abort();
        }
        self.companion_dirty.store(true, Ordering::Release);
        self.mark_ui_dirty();
        Ok(local_addr)
    }

    pub fn companion_handle(&self) -> Option<quack_agent::companion::CompanionServerHandle> {
        self.companion_server.lock().unwrap().clone()
    }

    pub fn companion_port(&self) -> Option<u16> {
        self.companion_server
            .lock()
            .unwrap()
            .as_ref()
            .map(|h| h.local_addr().port())
    }

    pub fn companion_dirty_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.companion_dirty)
    }

    pub fn companion_mdns_hostname(&self) -> String {
        self.companion_mdns_hostname.lock().unwrap().clone()
    }

    pub fn take_companion_avahi(&self) -> Option<crate::companion_ui::AvahiPublisher> {
        self.companion_avahi.lock().unwrap().take()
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
                    VoiceEvent::InputTranscriptComplete(transcript) => {
                        if let Some(transcript) = transcript {
                            input_transcript = transcript;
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
                        mut arguments,
                    } => {
                        if !sessions.is_turn_current(turn_id) {
                            stale_events_dropped += 1;
                            continue;
                        }
                        timer.mark_tool_call();
                        let started_ms = timer.elapsed_ms();
                        remove_model_confirmation(&mut arguments);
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
                    VoiceEvent::ToolCallCancelled(_) => {}
                    VoiceEvent::GoAway { time_left_ms } => {
                        log::warn!(
                            event = "quack_direct_voice_go_away",
                            time_left_ms = time_left_ms;
                            "direct voice turn received GoAway (time_left_ms={time_left_ms:?})"
                        );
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
        self.sync_runtime_to_screen_with_thumbs(screen, char_switcher, &empty, None, false);
        let ctx = &self.runtime.ctx;
        Self::project_sound_library(
            screen,
            ctx.sounds.list_packs(),
            &HashMap::new(),
            &ctx.locale(),
        );
    }

    /// Project the current `QuackRuntime` state using cached portraits and active Sounds artwork.
    /// Character switches are non-blocking when `async_switch` is true.
    fn sync_runtime_to_screen_with_thumbs(
        &self,
        screen: &impl Screen,
        char_switcher: Option<&mut CharacterSwitcher>,
        char_thumbs: &HashMap<String, Image>,
        sound_image: Option<(&str, &Image)>,
        async_switch: bool,
    ) {
        let ctx = &self.runtime.ctx;
        let settings = ctx.settings.get();
        let undo_depth = ctx.settings.undo_depth();
        let ha_configured = self.runtime.home_configured();

        // 1. Settings, clock face, launcher mode (Grid-only), Focus, volume, and Quack Settings page.
        let ui_clock_face = clock_face_to_ui(settings.clock_face);
        let ui_launcher = "grid";
        let focus = settings.focus_mode;

        screen.set_ha_configured(ha_configured);
        screen.set_clock_face(ui_clock_face);
        screen.set_accent_preset(settings.accent.as_str());
        screen.set_apps_layout(ui_launcher);
        if !async_switch {
            screen.set_night(focus.is_sleep(), "", false);
            screen.set_dnd(focus.is_quiet(), crate::ui::focus_line(focus));
        }
        screen.set_volume_level(settings.volume);

        let yt_link_state = ctx.youtube.link_state();
        let yt_status = match &yt_link_state {
            YouTubeLinkState::Unlinked => "Link TV".to_string(),
            YouTubeLinkState::PendingCode { user_code, .. } => format!("Code {user_code}"),
            YouTubeLinkState::Linked { account_label } => format!("Linked · {account_label}"),
        };
        let cal_status = if ctx.calendar.is_linked() {
            "Linked"
        } else {
            "Not linked"
        };
        let ha_status = if !ha_configured {
            "Not configured"
        } else if ctx.home_refresh_failed() {
            "Offline"
        } else if ctx.has_home_snapshot() {
            "Connected"
        } else {
            "Connecting"
        };
        let airplay_status = if self.airplay_hls_enabled {
            "HLS ready"
        } else {
            "Off"
        };

        let wake_models = self.available_wake_models();
        let active_wakes = self.active_wake_models();
        let max_wake = self
            .wake_cfg
            .max_active
            .clamp(1, wakeword::MAX_ACTIVE_WAKE_WORDS);
        let wake_word_label = crate::wake_models::format_active_wake_summary(&active_wakes);
        let wake_word_switchable = true;
        let wake_word_subtitle = format!("{} of {max_wake} active", active_wakes.len());

        let active_ids: std::collections::HashSet<&str> =
            active_wakes.iter().map(|m| m.id.as_str()).collect();
        let wake_items: Vec<WakeWordItemView> = wake_models
            .iter()
            .map(|m| WakeWordItemView {
                id: m.id.clone(),
                phrase: m.phrase.clone(),
                subtitle: m.household_subtitle(),
                active: active_ids.contains(m.id.as_str()),
                user_recorded: m.user_recorded,
                can_add_voice: m.user_recorded && m.voice_clusters < wakeword::MAX_VOICE_CLUSTERS,
                read_only: m.read_only,
            })
            .collect();
        screen.set_wake_words_page(&WakeWordsPageView {
            items: wake_items,
            active_count: active_wakes.len() as i32,
            max_active: max_wake as i32,
            sensitivity: self.wake_sensitivity_level().as_str().to_string(),
            toast: self.active_wake_toast(),
        });

        if let Some(enroll) = self.wake_enroll_controller() {
            let snap = enroll.snapshot();
            screen.set_wake_enroll(&WakeEnrollView {
                open: snap.open,
                step: snap.step,
                phase: snap.phase,
                phrase: snap.phrase,
                status_title: snap.status_title,
                feedback: snap.feedback,
                feedback_error: snap.feedback_is_error,
                takes_done: snap.takes_done,
                takes_total: snap.takes_total,
                voice_clusters: snap.voice_clusters,
                can_add_voice: snap.can_add_voice,
                test_hits: snap.test_hits,
                heard_flash: snap.heard_flash,
                can_save: snap.can_save,
                selected_preset: snap.selected_preset_index,
                custom_selected: snap.custom_selected,
                presets: snap
                    .presets
                    .into_iter()
                    .map(|p| WakePresetItemView {
                        language_code: p.language_code,
                        language_label: p.language_label,
                        phrase: p.phrase,
                    })
                    .collect(),
                wave: snap.wave,
            });
        } else {
            screen.set_wake_enroll(&WakeEnrollView::default());
        }
        let orientation_snap = ctx.orientation_snapshot();
        screen.set_quack_settings(&QuackSettingsView {
            clock_face: ui_clock_face.to_string(),
            apps_layout: ui_launcher.to_string(),
            speech_pace: speech_pace_label(settings.speech_pace).to_string(),
            volume: settings.volume as i32,
            brightness: settings.brightness as i32,
            focus_mode: focus,
            focus_subtitle: if !self.focus_config.ha_entity.trim().is_empty() {
                "Synced with Home".into()
            } else {
                String::new()
            },
            wake_word_label,
            wake_word_subtitle,
            wake_word_switchable,
            orientation_mode: settings.orientation_mode,
            orientation_sensor_available: orientation_snap.sensor_available,
            ha_status: ha_status.to_string(),
            youtube_status: yt_status.clone(),
            calendar_status: cal_status.to_string(),
            airplay_status: airplay_status.to_string(),
            revision: settings.revision as i32,
            can_undo: undo_depth > 0,
            presence_auto_sync: settings.presence_auto_sync,
        });
        screen.set_airplay_meta(&self.airplay_device_name, self.airplay_hls_enabled);
        screen.set_dial_name(&self.airplay_device_name);

        // 2. Active Character & Character Library (off-by-default on pure #000000).
        let roster = self.roster.lock().unwrap().clone();
        let selected = roster.as_ref().map(|roster| {
            roster.gathering_with_options(
                settings.presence_auto_sync,
                &settings.custom_family_group,
                &settings.disabled_characters,
                self.presence_config.effective_max_members(),
            )
        }).unwrap_or_default();
        let single_member = selected.first().filter(|_| selected.len() == 1);
        let character_id = single_member.map_or(settings.active_character_id.as_str(), |member| member.slug.as_str());
        screen.set_character_id(character_id);
        screen.set_character_scale(
            self.stage_role(roster.as_ref(), character_id).single_stage_scale(),
        );
        if settings.character_visible {
            if let Some(switcher) = char_switcher {
                // On the ordinary Clock the mood stage supplies Sleep/DND and
                // Idle images. A warm re-show can avoid reading secondary
                // images until a legacy screen or a voice turn needs them.
                let hydrate_warm_now = !async_switch
                    || screen.get_page() != "home"
                    || screen.get_state() != "home"
                    || settings.focus_mode != FocusMode::Off
                    || roster.as_ref().is_none_or(|roster| roster.installed_member(character_id).is_none());
                if let Err(err) = switcher.request_switch_with_warm_hydration(
                    screen, character_id, &self.language, hydrate_warm_now,
                ) {
                    log::debug!("character switch: {err}");
                } else if !async_switch && !switcher.is_ready_for(character_id) {
                    let _ = switcher.wait_and_apply(
                        screen,
                        character::State::Idle,
                        Duration::from_secs(3),
                    );
                    switcher.finish_transition(screen);
                }
                screen.set_character_visible(switcher.is_ready());
            } else if let Some(pack) = ctx.characters.get(character_id) {
                screen.set_character_name(&pack.name);
                if let Some((r, g, b)) = parse_hex_rgb(&pack.background) {
                    screen.set_character_background(Color::from_rgb_u8(r, g, b));
                }
                screen.set_character_visible(!async_switch);
            }
        } else {
            let was_visible = screen.get_character_visible();
            screen.set_character_visible(false);
            if let Some(switcher) = char_switcher
                && (was_visible || switcher.has_stage())
            {
                switcher.evict_active(screen);
            }
        }

        let lead_id = settings.effective_lead_character_id().to_string();
        let mut characters = ctx.characters.list_with_lead(
            &settings.active_character_id,
            &lead_id,
            settings.character_visible,
            &settings.disabled_characters,
        );
        characters.sort_by(|a, b| {
            (self.stage_role(roster.as_ref(), &a.id).is_extra(), &a.name, &a.id)
                .cmp(&(self.stage_role(roster.as_ref(), &b.id).is_extra(), &b.name, &b.id))
        });
        let ids: Vec<_> = characters.iter().map(|c| c.id.clone()).collect();
        let depth = self.stage_depth_order(roster.as_ref(), &ids, &settings);
        let char_tiles: Vec<CharacterTileView> = characters
            .into_iter()
            .map(|c| {
                let (r, g, b) = parse_hex_rgb(&c.background).unwrap_or((0x03, 0x05, 0x0d));
                let thumb = char_thumbs.get(&c.id).cloned().unwrap_or_default();
                let family_group_included = if !c.enabled {
                    false
                } else if settings.presence_auto_sync {
                    settings.custom_family_group.contains(&c.id)
                } else if !settings.custom_family_group.is_empty() {
                    settings.custom_family_group.contains(&c.id)
                } else {
                    settings.character_visible && settings.active_character_id == c.id
                };
                let role = self.stage_role(roster.as_ref(), &c.id);
                let profile = quack_agent::character::height_profile(role.as_str()).unwrap();
                let height_cm = self.stage_height(roster.as_ref(), &settings, &c.id, role);
                CharacterTileView {
                    family_group_included,
                    height_cm: height_cm.round() as i32,
                    height_min_cm: i32::from(profile.min_cm),
                    height_max_cm: i32::from(profile.max_cm),
                    depth_index: depth.iter().position(|id| id == &c.id).unwrap_or(0) as i32,
                    id: c.id,
                    name: c.name,
                    bg: Color::from_rgb_u8(r, g, b),
                    thumb,
                    active: c.active,
                    is_lead: c.is_lead,
                    voice_name: c.resolved_voice,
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
        screen.set_quack_timer_rows(&timer_rows);

        // 5. Clock Family / Calendar Glance (notes in Off, today's celebrations, calendar next-event,
        // upcoming celebrations; suppressed in Sleep focus) + linked unit count for Companion overlay.
        let cal_next = ctx.calendar.cached_next_now();
        let glance = ctx.family_link.clock_glance(
            utc_now_from_system_time(),
            cal_next.as_ref(),
            settings.focus_mode,
        );
        if let Some(g) = glance {
            *self.active_glance_note_id.lock().unwrap() = g.note_id;
            screen.set_calendar_glance_typed(true, &g.kind, &g.title, &g.when_label);
        } else {
            *self.active_glance_note_id.lock().unwrap() = None;
            screen.set_calendar_glance_typed(false, "calendar", "", "");
        }
        screen.set_companion_linked_count(ctx.family_link.linked_peer_count() as i32);

        // Home models are only needed while the app is open.
        if !async_switch {
            self.project_home(screen);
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
        let linked = matches!(yt_link_state, YouTubeLinkState::Linked { .. });
        screen.set_youtube_link_status(&yt_status, linked);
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

        // 8. Active Sounds overlay, independent of the library page.
        if let Some(active_sound) = ctx.sounds.active() {
            if active_sound.playing {
                // Keep the previous decoded frame visible while the next take's image decodes on
                // the background thread so tapping "Different" (dice) never flashes back to the
                // Sounds Library before showing the next photo.
                let image = if async_switch {
                    sound_image
                        .filter(|(path, img)| *path == active_sound.visual_path && img.size().width > 0)
                        .or_else(|| sound_image.filter(|(_, img)| img.size().width > 0))
                        .map(|(_, image)| image.clone())
                } else {
                    Some(
                        decode_pack_image(Path::new(&active_sound.visual_path), SOUND_ARTWORK_BOUNDS)
                            .map(DecodedRgba::into_image)
                            .unwrap_or_default(),
                    )
                };
                if let Some(image) = image {
                    let locale = ctx.locale();
                    let overlay_subtitle = quack_agent::state::multilingual_subtitle(
                        &active_sound.titles,
                        &active_sound.title,
                        &locale.spoken_languages,
                        &active_sound.subtitle,
                    );
                    screen.set_sounds_pinned(ctx.sounds.is_pack_pinned(&active_sound.pack_id));
                    screen.set_sounds_fullbleed(
                        &active_sound.title,
                        &overlay_subtitle,
                        image,
                        active_sound.generated,
                        "",
                    );
                } else {
                    screen.clear_sounds_fullbleed();
                }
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

    fn project_sound_library(
        screen: &impl Screen,
        packs: Vec<SoundPackEntry>,
        sound_thumbs: &HashMap<String, Image>,
        locale: &LocaleConfig,
    ) {
        let sound_tiles: Vec<SoundPackTileView> = packs
            .into_iter()
            .map(|p| {
                let thumb = sound_thumbs.get(&p.id).cloned().unwrap_or_default();
                let title = p.title_for_lang(&locale.ui_language);
                let subtitle = quack_agent::state::multilingual_subtitle(
                    &p.titles,
                    &title,
                    &locale.spoken_languages,
                    p.qualifier.as_deref().unwrap_or(""),
                );
                SoundPackTileView {
                    id: p.id,
                    title,
                    subtitle,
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
    }

    fn project_home(&self, screen: &impl Screen) {
        let ctx = &self.runtime.ctx;
        let ha_configured = self.runtime.home_configured();
        let active_sheet_id = self.active_home_sheet.lock().unwrap().clone();
        if ha_configured {
            let allow = ctx.safety.lock().unwrap().allowed_ha_entities.clone();
            let entities = ctx.cached_home_entities();
            let mut tiles = Vec::new();
            let mut scenes = Vec::new();
            let mut rooms = std::collections::BTreeSet::new();
            let mut active_sheet_view: Option<HomeControlSheetView> = None;
            let selected_room = screen.home_room();
            let recent = (selected_room == "__recent__").then(|| ctx.recently_controlled_home_entities());
            let guest_available = self.presence_config.guest_entity.as_ref().is_some_and(|guest| {
                (allow.is_empty() || allow.contains(guest))
                    && entities.iter().any(|entity| entity.entity_id == *guest)
            });
            screen.set_home_guest_available(guest_available);
            for ent in entities {
                if !allow.is_empty() && !allow.contains(&ent.entity_id) {
                    continue;
                }
                if active_sheet_id.as_deref() == Some(ent.entity_id.as_str())
                    && matches!(ent.domain.as_str(), "climate" | "light" | "fan" | "cover")
                {
                    active_sheet_view = Some(build_home_control_sheet(&ent));
                }
                if ent.domain == "scene" {
                    let mdi = ent.attributes.get("icon").and_then(Value::as_str);
                    let icon_kind = scene_icon_kind(mdi, &ent.friendly_name).to_string();
                    scenes.push(HomeSceneView {
                        id: ent.entity_id,
                        name: ent.friendly_name,
                        icon_kind,
                    });
                } else if matches!(
                    ent.domain.as_str(),
                    "light" | "switch" | "climate" | "cover" | "lock" | "fan" | "media_player"
                ) {
                    let room = ent
                        .attributes
                        .get("area_name")
                        .and_then(Value::as_str)
                        .or_else(|| ent.attributes.get("room").and_then(Value::as_str))
                        .unwrap_or("")
                        .to_owned();
                    if !room.is_empty() {
                        rooms.insert(room.clone());
                    }
                    let state_lower = ent.state.to_ascii_lowercase();
                    let is_on = matches!(
                        state_lower.as_str(),
                        "on" | "open" | "playing" | "heat" | "cool" | "heat_cool" | "auto" | "dry" | "fan_only" | "locked"
                    );
                    let show = match selected_room.as_str() {
                        "" => true,
                        "__active__" => is_on,
                        "__recent__" => recent.as_ref().is_some_and(|ids| ids.contains(&ent.entity_id)),
                        room_filter => room_filter == room,
                    };
                    if !show {
                        continue;
                    }
                    let level = match ent.domain.as_str() {
                        "light" => ent
                            .attributes
                            .get("brightness_pct")
                            .and_then(Value::as_u64)
                            .or_else(|| {
                                ent.attributes
                                    .get("brightness")
                                    .and_then(Value::as_u64)
                                    .map(|brightness| (brightness.min(255) * 100 + 127) / 255)
                            }),
                        "fan" => ent.attributes.get("percentage").and_then(Value::as_u64),
                        "cover" => ent.attributes.get("current_position").and_then(Value::as_u64),
                        _ => None,
                    };
                    let detail = if ent.domain == "fan" {
                        if let Some(pct) = level {
                            format!("{pct}%")
                        } else if matches!(state_lower.as_str(), "on" | "off") {
                            String::new()
                        } else {
                            ent.state.clone()
                        }
                    } else if ent.domain == "cover" {
                        if let Some(pos) = level {
                            format!("{pos}%")
                        } else if matches!(state_lower.as_str(), "on" | "off") {
                            String::new()
                        } else {
                            ent.state.clone()
                        }
                    } else if let Some(pct) = level {
                        format!("{pct}%")
                    } else if ent.domain == "climate" {
                        let temp = ent
                            .attributes
                            .get("temperature")
                            .and_then(Value::as_f64)
                            .or_else(|| ent.attributes.get("current_temperature").and_then(Value::as_f64));
                        let mode_label = match state_lower.as_str() {
                            "cool" => Some("Cool"),
                            "heat" => Some("Heat"),
                            "heat_cool" | "auto" => Some("Auto"),
                            "dry" => Some("Dry"),
                            "fan_only" => Some("Fan"),
                            _ => None,
                        };
                        match (temp, mode_label) {
                            (Some(t), Some(m)) => format!("{}° · {m}", t.round() as i32),
                            (Some(t), None) => format!("{}°", t.round() as i32),
                            (None, Some(m)) => m.to_string(),
                            (None, None) => String::new(),
                        }
                    } else if matches!(state_lower.as_str(), "on" | "off") {
                        String::new()
                    } else {
                        ent.state.clone()
                    };
                    let tone = if ent.domain == "climate" {
                        match state_lower.as_str() {
                            "cool" | "dry" | "fan_only" => "cool",
                            "heat" => "heat",
                            _ => "",
                        }
                    } else {
                        ""
                    };
                    let has_controls = matches!(
                        ent.domain.as_str(),
                        "climate" | "light" | "fan" | "cover"
                    );
                    tiles.push(HomeTileView {
                        id: ent.entity_id,
                        name: ent.friendly_name,
                        room,
                        available: !matches!(ent.state.as_str(), "unavailable" | "unknown"),
                        level: level.map(|level| level.min(100) as i32).unwrap_or(-1),
                        kind: ent.domain,
                        tone: tone.to_string(),
                        on: is_on,
                        detail,
                        has_controls,
                    });
                }
            }
            scenes.sort_by(|a, b| {
                (a.name.to_lowercase(), &a.id).cmp(&(b.name.to_lowercase(), &b.id))
            });
            if let Some(ids) = recent {
                tiles.sort_by_key(|tile| ids.iter().position(|id| id == &tile.id));
            } else {
                // Keep a deterministic stable order across Favorites, Active, and every Room tab
                // so tapping switches never reshuffles tiles under the user's finger.
                tiles.sort_by(|a, b| {
                    (!a.available, a.name.to_lowercase(), &a.id)
                        .cmp(&(!b.available, b.name.to_lowercase(), &b.id))
                });
                if selected_room.is_empty() {
                    tiles.truncate(HOME_FAVORITES_LIMIT);
                }
            }
            screen.set_home_rooms(&rooms.into_iter().collect::<Vec<_>>());
            screen.set_home_tiles(&tiles);
            screen.set_home_scenes(&scenes);
            screen.set_home_control_sheet(&active_sheet_view.unwrap_or_default());
        } else {
            screen.set_home_tiles(&[]);
            screen.set_home_scenes(&[]);
            screen.set_home_control_sheet(&HomeControlSheetView::default());
        }

        let roster = self.roster.lock().unwrap().clone();
        let connection = if !ha_configured {
            "reauth"
        } else if ctx.home_refresh_failed() {
            "offline"
        } else if ctx.has_home_snapshot() {
            "ready"
        } else {
            "connecting"
        };
        screen.set_home_presence(roster.as_ref(), connection);
    }

    fn stage_role(&self, roster: Option<&PresenceRoster>, id: &str) -> presence::MemberRole {
        roster.and_then(|roster| roster.installed_member(id))
            .map_or_else(|| self.presence_config.role_for_kit(id), |member| member.role)
    }

    fn stage_height(
        &self,
        roster: Option<&PresenceRoster>,
        settings: &DeviceSettings,
        id: &str,
        role: presence::MemberRole,
    ) -> f32 {
        let profile = quack_agent::character::height_profile(role.as_str()).unwrap();
        settings.character_heights_cm.get(id).map(|&cm| f32::from(cm))
            .or_else(|| roster.and_then(|roster| roster.configured_member_height_cm(id)))
            .or_else(|| self.presence_config.height_cm_for(id))
            .or_else(|| roster.and_then(|roster| roster.kit_height_cm(id)))
            .unwrap_or(f32::from(profile.default_cm))
            .clamp(f32::from(profile.min_cm), f32::from(profile.max_cm))
    }

    fn stage_depth_order(
        &self,
        roster: Option<&PresenceRoster>,
        ids: &[String],
        settings: &DeviceSettings,
    ) -> Vec<String> {
        let order = if settings.character_order.is_empty() {
            &self.presence_config.order
        } else {
            &settings.character_order
        };
        let heights = ids.iter().map(|id| {
            let role = self.stage_role(roster, id);
            (id.clone(), self.stage_height(roster, settings, id, role))
        }).collect();
        presence::effective_depth_order(ids, |id| self.stage_role(roster, id), &heights, order)
    }

    /// Bind Slint touchscreen callbacks straight into `QuackRuntime` (`CallerPrincipal::TouchUi`)
    /// so touch, voice, `quackctl`, and MCP share ONE single governed Rust Tool Registry.
    pub fn wire_screen_callbacks(screen: &impl Screen, controller: Arc<QuackApplianceController>) {
        {
            let c = Arc::clone(&controller);
            screen.on_character_visible_changed(move |visible| {
                c.invoke_touch("settings.patch", json!({ "character_visible": visible }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_presence_auto_sync_changed(move |enabled| {
                c.invoke_touch("settings.patch", json!({ "presence_auto_sync": enabled }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_character_depth_move(move |id, rank| {
                let settings = c.runtime.ctx.settings.get();
                let mut ids = c.runtime.ctx.characters.list(
                    &settings.active_character_id,
                    settings.character_visible,
                    &settings.disabled_characters,
                ).into_iter().map(|kit| kit.id).collect::<Vec<_>>();
                ids.sort();
                let roster = c.roster.lock().unwrap();
                let mut order = c.stage_depth_order(roster.as_ref(), &ids, &settings);
                if let Some(index) = order.iter().position(|member| member == &id) {
                    order.remove(index);
                    order.insert((rank.max(0) as usize).min(order.len()), id);
                    c.invoke_touch("settings.patch", json!({ "character_order": order }));
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_character_height_changed(move |id, cm| {
                c.invoke_touch("settings.patch", json!({ "character_heights_cm": [{ "id": id, "cm": cm }] }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_family_group_toggled(move |id, included| {
                c.invoke_touch(
                    "settings.patch",
                    json!({ "family_group_member": { "id": id, "included": included } }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_character_lead_selected(move |id| {
                c.invoke_touch("settings.patch", json!({ "lead_character_id": id }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_character_switch_requested(move |id| {
                c.invoke_touch("character.set", json!({ "id": id }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_character_enabled_toggled(move |id, enabled| {
                c.invoke_touch(
                    "character.set_enabled",
                    json!({ "id": id, "enabled": enabled }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_apps_layout_changed(move |layout| {
                c.invoke_touch("settings.patch", json!({ "launcher": layout }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_app_opened(move |app| {
                c.invoke_touch("app.open", json!({ "app": app }));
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
                c.invoke_touch(
                    "sounds.pin",
                    json!({ "canonical_id": pack_id, "pinned": !currently_pinned }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_active_pin_toggled(move || {
                if let Some(sound) = c.runtime.ctx.sounds.active()
                    && let Some(pack) = c.runtime.ctx.sounds.get_pack(&sound.pack_id)
                {
                    c.invoke_touch("sounds.pin", json!({
                        "canonical_id": pack.id, "pinned": !pack.pinned
                    }));
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_focus_changed(move |mode| c.invoke_touch("focus.set", json!({ "mode": mode })));
        }
        {
            let c = Arc::clone(&controller);
            screen.on_calendar_glance_dismissed(move || {
                let note_id = c.active_glance_note_id.lock().unwrap().take();
                if let Some(id) = note_id {
                    match c.runtime.ctx.family_link.dismiss_note(&id) {
                        Ok(_) => c.mark_ui_dirty(),
                        Err(err) => log::warn!("quack: dismiss family note: {err}"),
                    }
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_orientation_mode_changed(move |mode| {
                c.invoke_touch("display.orientation_set", json!({ "mode": mode }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_rotation_lock_toggled(move || {
                let current_mode = c.runtime.ctx.settings.get().orientation_mode;
                let next = if current_mode == quack_agent::state::OrientationMode::Auto {
                    let stance = c.runtime.ctx.orientation_snapshot().active_stance;
                    if stance == "portrait" {
                        "portrait"
                    } else {
                        "landscape"
                    }
                } else {
                    "auto"
                };
                c.invoke_touch("display.orientation_set", json!({ "mode": next }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_again(move || {
                c.invoke_touch("sounds.replay", json!({}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_different(move || {
                c.invoke_touch("sounds.different", json!({}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_stop(move || c.invoke_touch("sounds.close", json!({"return_to_library": true})));
        }
        {
            let c = Arc::clone(&controller);
            screen.on_job_cancel_clicked(move |job_id| {
                c.invoke_touch("jobs.cancel", json!({ "job_id": job_id }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_settings_undo(move || {
                c.invoke_touch("settings.undo", json!({}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_wake_word_cycled(move || {
                c.cycle_wake_word();
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_word_toggled(move |id, enable| {
                c.toggle_wake_word(&id, enable);
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_sensitivity_selected(move |level| {
                c.invoke_touch("wake.set_sensitivity", json!({ "level": level }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_word_deleted(move |id| {
                c.invoke_touch("wake.delete", json!({ "id": id }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_record_new_clicked(move || {
                if let Some(enroll) = c.wake_enroll_controller() {
                    let langs = c.runtime.ctx.locale().spoken_languages;
                    enroll.open(langs, None, None);
                } else {
                    c.set_wake_toast("Microphone recorder unavailable in this mode", 3);
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_word_add_voice_clicked(move |id| {
                if let Some(enroll) = c.wake_enroll_controller() {
                    let target = c
                        .available_wake_models()
                        .into_iter()
                        .find(|m| m.id.eq_ignore_ascii_case(&id));
                    if let Some(model) = target {
                        let langs = c.runtime.ctx.locale().spoken_languages;
                        enroll.open_add_voice(langs, model.to_wake_meta());
                    }
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_enroll_preset_selected(move |idx| {
                if let Some(enroll) = c.wake_enroll_controller()
                    && idx >= 0
                {
                    enroll.select_preset(idx as usize);
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_enroll_custom_clicked(move || {
                if let Some(enroll) = c.wake_enroll_controller() {
                    enroll.select_custom(None, None);
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_enroll_start_clicked(move || {
                if let Some(enroll) = c.wake_enroll_controller() {
                    enroll.start_recording();
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_enroll_add_voice_clicked(move || {
                if let Some(enroll) = c.wake_enroll_controller() {
                    enroll.add_another_voice();
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_enroll_rerecord_clicked(move || {
                if let Some(enroll) = c.wake_enroll_controller() {
                    enroll.re_record();
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_enroll_save_clicked(move || {
                if let Some(enroll) = c.wake_enroll_controller() {
                    enroll.save();
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_wake_enroll_cancel_clicked(move || {
                if let Some(enroll) = c.wake_enroll_controller() {
                    enroll.cancel();
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_voice_tool_undo(move || {
                c.invoke_touch("settings.undo", json!({}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_clock_face_changed(move |face| {
                c.invoke_touch("settings.patch", json!({ "clock_face": face }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_volume_changed(move |vol| {
                c.invoke_touch("settings.patch", json!({ "volume": vol.clamp(0, 100) }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_brightness_changed(move |b| {
                c.invoke_touch("settings.patch", json!({ "brightness": b.clamp(0, 100) }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_timer_cancel(move |id| {
                c.invoke_touch("timer.cancel", json!({ "id": id }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_home_tile_toggled(move |entity_id| {
                c.invoke_touch(
                    "home.set",
                    json!({ "entity_id": entity_id, "action": "toggle" }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_home_sheet_opened(move |entity_id| {
                *c.active_home_sheet.lock().unwrap() = Some(entity_id);
                c.mark_ui_dirty();
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_home_sheet_closed(move || {
                *c.active_home_sheet.lock().unwrap() = None;
                c.mark_ui_dirty();
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_home_device_command(move |entity_id, action, arg| {
                if let Some(payload) = build_home_device_command_payload(&entity_id, &action, &arg) {
                    c.invoke_touch("home.set", payload);
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_home_scene_clicked(move |scene_id| {
                c.invoke_touch("home.scene", json!({ "scene_id": scene_id }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_stop(move || {
                c.invoke_touch("youtube.control", json!({ "action": "stop" }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_pack_opened(move |pack_id| {
                c.invoke_touch("sounds.play", json!({ "subject": pack_id }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_clicked(move || {
                c.invoke_touch("app.open", json!({ "app": "sounds" }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_back(move || {
                c.invoke_touch("sounds.close", json!({"return_to_library": true}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_video_clicked(move |video_id| {
                c.invoke_touch("youtube.play", json!({ "video_id": video_id }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_job_dismiss_clicked(move |job_id| {
                c.invoke_touch("jobs.cancel", json!({ "job_id": job_id }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_stop_clicked(move || {
                c.invoke_touch("media.stop", json!({}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_home_room_selected(move || c.mark_ui_dirty());
        }
        {
            let c = Arc::clone(&controller);
            screen.on_home_retry(move || c.runtime.ctx.home_refresh.notify_one());
        }
        {
            let c = Arc::clone(&controller);
            screen.on_home_level_changed(move |entity_id, level| {
                let pct = level.clamp(0, 100);
                if entity_id.starts_with("light.") {
                    c.invoke_touch(
                        "home.set",
                        json!({
                            "entity_id": entity_id, "action": "on",
                            "brightness_pct": pct
                        }),
                    );
                } else if entity_id.starts_with("cover.") {
                    c.invoke_touch(
                        "home.set",
                        json!({
                            "entity_id": entity_id, "action": "set_position",
                            "position": pct
                        }),
                    );
                } else if entity_id.starts_with("fan.") {
                    if pct == 0 {
                        c.invoke_touch("home.set", json!({ "entity_id": entity_id, "action": "off" }));
                    } else {
                        c.invoke_touch(
                            "home.set",
                            json!({
                                "entity_id": entity_id, "action": "set_percentage",
                                "percentage": pct
                            }),
                        );
                    }
                }
            });
        }
        if let Some(entity_id) = controller.presence_config.guest_entity.clone() {
            let c = Arc::clone(&controller);
            screen.on_home_guest_changed(move |guest| {
                c.invoke_touch("home.set", json!({
                    "entity_id": entity_id, "action": if guest { "on" } else { "off" }
                }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_camera_allow_changed(move |allow| {
                if let Some(camera) = &c.camera
                    && !camera.set_allow_camera(allow)
                {
                    eprintln!("quack: camera privacy worker stopped");
                }
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_link_clicked(move || {
                c.cancel_youtube_pairing();
                let yt = Arc::clone(&c.runtime.ctx.youtube);
                let dirty = c.ui_dirty.clone();
                let task = c.tokio_rt.spawn(async move {
                    let mut state = yt.start_pairing().await;
                    loop {
                        dirty.mark();
                        match state {
                            Ok(YouTubeLinkState::PendingCode { .. }) => {
                                tokio::time::sleep(Duration::from_secs(5)).await;
                                if !matches!(yt.link_state(), YouTubeLinkState::PendingCode { .. })
                                {
                                    break;
                                }
                                state = yt.poll_device_link().await;
                            }
                            Ok(_) => break,
                            Err(err) => {
                                eprintln!("quack: YouTube pairing: {err}");
                                break;
                            }
                        }
                    }
                });
                *c.youtube_pairing.lock().unwrap() = Some(task);
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_viewer_clicked(move || {
                // Slow WPE YouTube web viewer removed: keep focus on native playback & Cast/TV linking.
                c.cancel_youtube_pairing();
                c.mark_ui_dirty();
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_link_cancelled(move || {
                c.cancel_youtube_pairing();
                c.mark_ui_dirty();
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_back(move || {
                c.cancel_youtube_pairing();
                c.invoke_touch("youtube.control", json!({ "action": "stop" }));
                c.invoke_touch("app.open", json!({ "app": "clock" }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_toggle_play(move || {
                let action = match c.runtime.ctx.youtube.playback_state().status {
                    YouTubeStatus::Paused => "resume",
                    _ => "pause",
                };
                c.invoke_touch("youtube.control", json!({ "action": action }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_seek(move |delta| {
                let pos = c.runtime.ctx.youtube.playback_state().position_secs as i64;
                c.invoke_touch(
                    "youtube.control",
                    json!({
                        "action": "seek", "position_secs": (pos + i64::from(delta)).max(0)
                    }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_category_changed(move |category| {
                let query = if category == "All" { "" } else { &category };
                c.invoke_touch("youtube.open", json!({ "query": query }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_presence_open_setup(move || {
                c.mark_ui_dirty();
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_presence_setup_closed(move || {
                c.mark_ui_dirty();
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_presence_auto_wake_changed(move |enabled| {
                c.invoke_touch("settings.patch", json!({ "presence_auto_wake": enabled }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_presence_dark_sleep_changed(move |enabled| {
                c.invoke_touch("settings.patch", json!({ "presence_dark_sleep": enabled }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_presence_wave_gestures_changed(move |enabled| {
                c.invoke_touch("settings.patch", json!({ "presence_wave_gestures": enabled }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_presence_ultrasonic_changed(move |enabled| {
                c.invoke_touch("settings.patch", json!({ "presence_ultrasonic": enabled }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_presence_ultrasonic_pet_pause_changed(move |enabled| {
                c.invoke_touch(
                    "settings.patch",
                    json!({ "presence_ultrasonic_pet_pause": enabled }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_presence_empty_sleep_secs_changed(move |secs| {
                c.invoke_touch(
                    "settings.patch",
                    json!({ "presence_empty_sleep_secs": secs.clamp(30, 3600) }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_presence_glance_action_clicked(move || {
                if !c.runtime.ctx.timers.list().is_empty() {
                    c.invoke_touch("app.open", json!({ "app": "timers" }));
                } else {
                    c.invoke_touch("app.open", json!({ "app": "home" }));
                }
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
    sound_library_projection: Option<(u64, LocaleConfig)>,
    sound_assets_revision: Option<u64>,
    last_sync: Instant,
    last_sound_presentation_id: Option<u64>,
    sound_image: Option<(String, Image)>,
    sound_image_pending_path: Option<String>,
    sound_image_rx: Option<tokio::sync::oneshot::Receiver<Option<DecodedRgba>>>,
    sound_clip_rx: Option<tokio::sync::oneshot::Receiver<Option<Arc<Clip>>>>,
    pending_sound: Option<Arc<Clip>>,
    sound_quiet_at: Option<Instant>,
    asset_rx: Option<tokio::sync::oneshot::Receiver<LibraryAssets>>,
    last_library_page: String,
    home_projection: Option<HomeProjection>,
    camera_wall_open: bool,
    #[cfg(target_os = "linux")]
    camera_wall: Option<crate::cameras::CameraWallFeed>,
    youtube_qr: Option<(String, Image)>,
    last_youtube_viewer_url: Option<String>,
    quack_music_active: bool,
    last_music_key: Option<(String, String, String, String, bool)>,
    last_music_cover_url: Option<String>,
    music_cover: Option<Image>,
    music_cover_rx: Option<tokio::sync::oneshot::Receiver<Option<DecodedRgba>>>,
    music_cover_dirty: bool,
    last_lyrics_track: Option<(String, String)>,
    gathering_loader: Option<GatheringSpriteLoader>,
    family_sprites: Vec<crate::ui::FamilySpriteView>,
    gathering_exit: Option<Instant>,
    stage_members: Vec<presence::GatheringMember>,
    stage_pose: character::State,
    stage_mood: StageMood,
    stage_director: Option<StageDirector>,
    stage_motion_revision: Option<u64>,
    stage_visible: bool,
    active_sound_source: Option<SourceId>,
    active_sound_in_voice: bool,
    ready_events: tokio::sync::broadcast::Receiver<quack_agent::sounds_pipeline::PackReadyEvent>,
    pack_ready_pending: bool,
    projected_focus: Option<FocusMode>,
    projected_settings: Option<DeviceSettings>,
    projected_wake_key: Option<(Vec<String>, String)>,
    last_volume: Option<u8>,
    last_brightness: Option<u8>,
    last_night: bool,
    last_active_app: String,
    last_state: character::State,
    last_phase: crate::core::Phase,
    last_portrait: bool,
    initialized: bool,
    canvas: canvas_ui::CanvasUiState,
    screensaver: screensaver_ui::ScreensaverUiState,
    companion: Arc<Mutex<crate::companion_ui::CompanionUiState>>,
    auto_presence: AutoPresenceEngine,
    last_prox_seq: u32,
    last_lux_seq: u32,
    last_activity_seq: u64,
    last_ultrasonic_frames: u64,
    has_ha_presence_sources: bool,
    last_ha_presence_states: HashMap<String, bool>,
    presence_vcnl_active: Arc<AtomicBool>,
    presence_ultrasonic_set: Option<Arc<dyn Fn(bool) + Send + Sync>>,
    presence_ultrasonic_obs: Option<Arc<dyn Fn() -> Option<audio::UltrasonicObservation> + Send + Sync>>,
    presence_ultrasonic_rate: u32,
    presence_sleep_requested: AtomicBool,
    presence_wake_requested: AtomicBool,
    presence_ringing_override: Option<bool>,
    qa_distance_override: Option<f32>,
    presence_last_view: Option<QuackAutoPresenceView>,
    last_presence_zone: PresenceZone,
    weather_last_view: Option<QuackWeatherView>,
    presence_ui_wake: std::rc::Rc<std::cell::RefCell<Option<Box<dyn Fn()>>>>,
    presence_ui_sleep: std::rc::Rc<std::cell::RefCell<Option<Box<dyn Fn(&str)>>>>,
    presence_ui_ringing: std::rc::Rc<std::cell::RefCell<Option<Box<dyn Fn() -> bool>>>>,
    presence_ui_screen_off: std::rc::Rc<std::cell::RefCell<Option<Box<dyn Fn() -> bool>>>>,
    presence_ui_snooze: std::rc::Rc<std::cell::RefCell<Option<Box<dyn Fn()>>>>,
    startup_welcome: Option<StartupWelcomeState>,
    startup_dismissed: Arc<AtomicBool>,
    boot_at: Instant,
    thumb_prewarm_started: bool,
    thumb_prewarm_rx: Option<tokio::sync::oneshot::Receiver<ThumbPrewarmResult>>,
    #[cfg(feature = "qa")]
    qa: QaDriverState,
}

impl QuackUiDriver {
    pub fn new(
        controller: Arc<QuackApplianceController>,
        player: Player,
        core_tx: std::sync::mpsc::Sender<CoreEvent>,
    ) -> Self {
        let switcher = CharacterSwitcher::new_with_discovered(
            vec![controller.characters_dir().to_path_buf()],
            controller.discovered_character_packs(),
        )
        .map_err(|e| log::warn!("CharacterSwitcher init failed: {e}"))
        .ok();
        let initial_app = controller.runtime().ctx.settings.get().active_app;
        let ready_events = controller.runtime.ctx.sounds_pipeline.subscribe_ready();
        let (min, max) = controller.presence_config.heartbeat_window_secs();
        let stage_director = controller.stage_animations
            .then(|| StageDirector::new(min, max))
            .and_then(|result| result.map_err(|err| log::warn!("stage director: {err}")).ok());
        let companion = Arc::new(Mutex::new(crate::companion_ui::CompanionUiState::new(
            controller.companion_handle(),
            controller.take_companion_avahi(),
            controller.companion_mdns_hostname(),
            controller.companion_dirty_flag(),
            controller.tokio_handle(),
        )));
        let canvas = canvas_ui::CanvasUiState::new(crate::ui::webview::canvas::CanvasAssetRoots {
            sounds_dir: controller.packs_dir().to_path_buf(),
            characters_dir: controller.characters_dir().to_path_buf(),
            canvas_dir: controller.state_dir().join("canvas"),
        });
        let presence_sources = if controller.presence_config.sources.is_empty() {
            default_sources()
        } else {
            controller.presence_config.sources.clone()
        };
        let has_ha_presence_sources = presence_sources
            .iter()
            .any(|s| s.enabled && s.kind == AutoPresenceSourceKind::HaEntity);
        let hw = controller.presence_hardware.lock().unwrap().clone();
        let (presence_vcnl_active, presence_ultrasonic_set, presence_ultrasonic_obs, presence_ultrasonic_rate) =
            match hw {
                Some(hw) => (
                    hw.vcnl_active,
                    Some(hw.ultrasonic_set),
                    Some(hw.ultrasonic_obs),
                    hw.capture_rate,
                ),
                None => (Arc::new(AtomicBool::new(false)), None, None, 0),
            };
        Self {
            controller,
            switcher,
            player,
            core_tx,
            char_thumbs: HashMap::new(),
            sound_thumbs: HashMap::new(),
            sound_library_projection: None,
            sound_assets_revision: None,
            last_sync: Instant::now() - Duration::from_secs(10),
            last_sound_presentation_id: None,
            sound_image: None,
            sound_image_pending_path: None,
            sound_image_rx: None,
            sound_clip_rx: None,
            pending_sound: None,
            sound_quiet_at: None,
            asset_rx: None,
            last_library_page: String::new(),
            home_projection: None,
            camera_wall_open: false,
            #[cfg(target_os = "linux")]
            camera_wall: None,
            youtube_qr: None,
            last_youtube_viewer_url: None,
            quack_music_active: false,
            last_music_key: None,
            last_music_cover_url: None,
            music_cover: None,
            music_cover_rx: None,
            music_cover_dirty: false,
            last_lyrics_track: None,
            gathering_loader: GatheringSpriteLoader::new(presence::SPRITE_CACHE_BUDGET_BYTES)
                .map_err(|err| log::warn!("gathering sprites: {err}"))
                .ok(),
            family_sprites: Vec::new(),
            gathering_exit: None,
            stage_members: Vec::new(),
            stage_pose: character::State::Idle,
            stage_mood: StageMood::Idle,
            stage_director,
            stage_motion_revision: None,
            stage_visible: false,
            active_sound_source: None,
            active_sound_in_voice: false,
            ready_events,
            pack_ready_pending: true,
            projected_focus: None,
            projected_settings: None,
            projected_wake_key: None,
            last_volume: None,
            last_brightness: None,
            last_night: false,
            last_active_app: initial_app,
            last_state: character::State::Idle,
            last_phase: crate::core::Phase::Home,
            last_portrait: false,
            initialized: false,
            canvas,
            screensaver: screensaver_ui::ScreensaverUiState::new(),
            companion,
            auto_presence: AutoPresenceEngine::with_sources(Instant::now(), presence_sources),
            last_prox_seq: crate::ui::light::proximity_raw().map_or(0, |(seq, _)| seq),
            last_lux_seq: crate::ui::light::lux().map_or(0, |(seq, _)| seq),
            last_activity_seq: crate::ui::screen::user_activity_seq(),
            last_ultrasonic_frames: 0,
            has_ha_presence_sources,
            last_ha_presence_states: HashMap::new(),
            presence_vcnl_active,
            presence_ultrasonic_set,
            presence_ultrasonic_obs,
            presence_ultrasonic_rate,
            presence_sleep_requested: AtomicBool::new(false),
            presence_wake_requested: AtomicBool::new(false),
            presence_ringing_override: None,
            qa_distance_override: None,
            presence_last_view: None,
            last_presence_zone: PresenceZone::Away,
            weather_last_view: None,
            presence_ui_wake: std::rc::Rc::new(std::cell::RefCell::new(None)),
            presence_ui_sleep: std::rc::Rc::new(std::cell::RefCell::new(None)),
            presence_ui_ringing: std::rc::Rc::new(std::cell::RefCell::new(None)),
            presence_ui_screen_off: std::rc::Rc::new(std::cell::RefCell::new(None)),
            presence_ui_snooze: std::rc::Rc::new(std::cell::RefCell::new(None)),
            startup_welcome: None,
            startup_dismissed: Arc::new(AtomicBool::new(false)),
            boot_at: Instant::now(),
            thumb_prewarm_started: false,
            thumb_prewarm_rx: None,
            #[cfg(feature = "qa")]
            qa: QaDriverState::default(),
        }
    }

    pub(crate) fn controller(&self) -> &Arc<QuackApplianceController> {
        &self.controller
    }

    /// Attach or replace live VCNL4200 Active Force and 48 kHz ultrasonic sonar hardware handles.
    pub fn attach_presence_hardware(
        &mut self,
        vcnl_active: Arc<AtomicBool>,
        ultrasonic_set: Arc<dyn Fn(bool) + Send + Sync>,
        ultrasonic_obs: Arc<dyn Fn() -> Option<audio::UltrasonicObservation> + Send + Sync>,
        capture_rate: u32,
    ) {
        self.presence_vcnl_active = vcnl_active;
        self.presence_ultrasonic_set = Some(ultrasonic_set);
        self.presence_ultrasonic_obs = Some(ultrasonic_obs);
        self.presence_ultrasonic_rate = capture_rate;
    }

    /// Binds all Project Quack Slint callbacks AFTER `Ui::new` (`ui.wire`), chaining
    /// `on_stop_clicked` so tapping Stop halts both active direct voice and active Sounds audio.
    pub fn wire_callbacks(&self, screen: &impl Screen) {
        screen.set_quack_character_managed(true);
        QuackApplianceController::wire_screen_callbacks(screen, Arc::clone(&self.controller));
        let c = Arc::clone(&self.controller);
        screen.on_camera_action(move |action, slot, name| {
            use quack_agent::cameras::{CameraAudioMode, CameraError, CameraLayout};
            let mut state = c.runtime.ctx.cameras.lock().unwrap();
            let id = state.active_slots().nth(slot.max(0) as usize).map(|cam| cam.id.clone());
            let result = match action.as_str() {
                "back" => { state.back(); Ok(()) }
                "layout" => CameraLayout::try_from(slot as u8).and_then(|layout| state.set_layout(layout)),
                "select" => state.select_slot(slot as usize, &name),
                "focus" => id.ok_or(CameraError::NotVisible).and_then(|id| state.show(&id, None)),
                "solo" => id.ok_or(CameraError::NotVisible).and_then(|id| {
                    let mode = if state.is_unmuted(&id) { CameraAudioMode::Mute } else { CameraAudioMode::Solo };
                    state.set_audio(Some(&id), mode)
                }),
                "mix" => id.ok_or(CameraError::NotVisible).and_then(|id| state.toggle_mix(&id)),
                "retry" | "touch" => {
                    if let Some(id) = id {
                        c.camera_touch.lock().unwrap().insert(id, action == "retry");
                    }
                    Ok(())
                }
                "monitor" => { state.set_constant_monitor(slot != 0); Ok(()) }
                "preset_open" => state.open_preset(&name),
                "preset_pin" => state.pin_current_view(None).map(|_| ()),
                "preset_delete" => state.delete_preset(&name),
                "refresh" => {
                    drop(state);
                    let agg = c.runtime.ctx.camera_aggregator.read().unwrap().clone();
                    if let Some(agg) = agg {
                        let ctx = Arc::clone(&c.runtime.ctx);
                        let dirty = c.ui_dirty.clone();
                        c.tokio_rt.spawn(async move {
                            let (merged, health) = agg.refresh_all().await;
                            ctx.cameras.lock().unwrap().replace_catalog(merged, health);
                            dirty.mark();
                        });
                    }
                    return;
                }
                _ => return,
            };
            if let Err(err) = result {
                log::debug!("camera wall action: {err}");
            }
        });
        let c = Arc::clone(&self.controller);
        let tx = self.core_tx.clone();
        screen.on_stop_clicked(move || {
            let _ = tx.send(CoreEvent::Ui(UiEvent::Stop));
            c.invoke_touch("media.stop", json!({}));
        });
        screensaver_ui::wire_screensaver_callbacks(
            screen,
            Arc::clone(&self.controller),
            self.screensaver.worker_tx(),
            self.screensaver.qr_stop_flag(),
            self.screensaver.style_dirty_flag(),
            self.screensaver.manual_scrub_flag(),
            self.screensaver.undo_toast_flag(),
        );
        crate::companion_ui::CompanionUiState::wire_callbacks(&self.companion, screen);
        canvas_ui::CanvasUiState::wire_callbacks(screen, Arc::clone(&self.controller));
        {
            let dismissed = Arc::clone(&self.startup_dismissed);
            screen.on_startup_dismissed(move || {
                dismissed.store(true, Ordering::Release);
            });
        }
        {
            let c = Arc::clone(&self.controller);
            let tx = self.core_tx.clone();
            let ringing_fn = std::rc::Rc::clone(&self.presence_ui_ringing);
            screen.on_quack_presence_glance_action_clicked(move || {
                let ringing = ringing_fn.borrow().as_ref().is_some_and(|f| f());
                if ringing {
                    let _ = tx.send(CoreEvent::Ui(UiEvent::Stop));
                } else if !c.runtime.ctx.timers.list().is_empty() {
                    c.invoke_touch("app.open", json!({ "app": "timers" }));
                } else {
                    c.invoke_touch("app.open", json!({ "app": "home" }));
                }
            });
        }
        {
            let c = Arc::clone(&self.controller);
            screen.on_quack_weather_engaged(move || {
                c.runtime.ctx.events.engage_moment();
                c.mark_ui_dirty();
            });
        }
        {
            let c = Arc::clone(&self.controller);
            let s = screen.clone_handle();
            screen.on_quack_weather_back(move || {
                c.runtime.ctx.weather.clear_presented_snapshot();
                c.runtime.ctx.events.dismiss_moment();
                c.invoke_touch("app.open", json!({ "app": "clock" }));
                s.set_page("home");
                c.mark_ui_dirty();
            });
        }
    }

    /// Apply manual brightness to the backlight in the same callback as the drag.
    pub fn wire_brightness<S: Screen + 'static>(&self, ui: &std::rc::Rc<crate::ui::screen::Ui<S>>) {
        let weak = std::rc::Rc::downgrade(ui);
        let controller = Arc::clone(&self.controller);
        ui.screen.on_quack_brightness_changed(move |percent| {
            let percent = percent.clamp(5, 100) as u8;
            if let Some(ui) = weak.upgrade() {
                ui.set_brightness_immediate(percent);
            }
            controller.invoke_touch("settings.patch", json!({"brightness": percent}));
        });
        {
            let weak = std::rc::Rc::downgrade(ui);
            *self.presence_ui_wake.borrow_mut() = Some(Box::new(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.wake_presence();
                }
            }));
        }
        {
            let weak = std::rc::Rc::downgrade(ui);
            *self.presence_ui_sleep.borrow_mut() = Some(Box::new(move |reason: &str| {
                if let Some(ui) = weak.upgrade() {
                    ui.screen_off_presence(reason);
                }
            }));
        }
        {
            let weak = std::rc::Rc::downgrade(ui);
            *self.presence_ui_ringing.borrow_mut() = Some(Box::new(move || {
                weak.upgrade().is_some_and(|ui| ui.is_ringing())
            }));
        }
        {
            let weak = std::rc::Rc::downgrade(ui);
            *self.presence_ui_screen_off.borrow_mut() = Some(Box::new(move || {
                weak.upgrade()
                    .map_or_else(crate::ui::backlight::screen_off, |ui| ui.is_screen_off())
            }));
        }
        {
            let weak = std::rc::Rc::downgrade(ui);
            *self.presence_ui_snooze.borrow_mut() = Some(Box::new(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.snooze_or_stop_ringing();
                }
            }));
        }
    }

    /// Paint the initial state while image and audio workers load assets.
    pub fn sync_now(&mut self, screen: &impl Screen) {
        let size = screen.window().size();
        self.last_portrait = size.width > 0 && size.height > 0 && size.width < size.height;
        if is_sound_library_page(&screen.get_page()) {
            self.project_sound_library_if_changed(screen);
        }
        self.project(screen);
        self.canvas
            .poll(&self.controller, screen, &self.player, self.last_portrait, true);
        self.screensaver.poll(
            &self.controller,
            screen,
            crate::core::Phase::Home,
            self.last_portrait,
            true,
        );
        self.companion.lock().unwrap().poll(screen);
        self.poll_presence(screen, crate::core::Phase::Home);
        self.sync_weather_ui(screen);
        self.initialized = true;
        self.last_sync = Instant::now();
    }

    /// Starts the chime-only Pure Monolith Duck startup welcome + staggered home entrance (`DESIGN.md`).
    pub fn begin_startup_welcome(&mut self, screen: &impl Screen, allow_animation: bool) -> bool {
        let settings = self.controller.runtime.ctx.settings.get();
        if !allow_animation
            || screen.get_still()
            || settings.focus_mode.is_sleep()
            || screen.get_page() != "home"
        {
            self.startup_welcome = None;
            screen.set_startup_welcome(-1.0, 0.0);
            return false;
        }

        let (rms_bins, source) = match decode_startup_chime() {
            Some((clip, rms_bins)) => {
                let source = if settings.focus_mode == FocusMode::Off
                    && settings.volume > 0
                    && !startup_audio_silenced()
                {
                    Some(self.player.play(&clip))
                } else {
                    None
                };
                (rms_bins, source)
            }
            None => (Arc::from([]), None),
        };

        self.startup_dismissed.store(false, Ordering::Release);
        self.startup_welcome = Some(StartupWelcomeState {
            started_at: Instant::now(),
            rms_bins,
            source,
        });
        screen.set_startup_welcome(0.0, 0.0);
        true
    }

    fn poll_startup_welcome(
        &mut self,
        screen: &impl Screen,
        night: bool,
        phase: crate::core::Phase,
    ) {
        let Some(state) = self.startup_welcome.as_ref() else {
            return;
        };
        #[cfg(feature = "qa")]
        let qa_lease_active = self.qa.lease.is_some();
        #[cfg(not(feature = "qa"))]
        let qa_lease_active = false;

        let elapsed = state.started_at.elapsed().as_secs_f32();
        if self.startup_dismissed.load(Ordering::Acquire)
            || qa_lease_active
            || night
            || screen.get_still()
            || phase.in_conversation()
            || screen.get_page() != "home"
            || elapsed >= STARTUP_WELCOME_DURATION_SECS
        {
            let state = self.startup_welcome.take();
            if elapsed < STARTUP_WELCOME_DURATION_SECS
                && let Some(src) = state.and_then(|s| s.source)
            {
                self.player.stop(src);
            }
            self.startup_dismissed.store(false, Ordering::Release);
            screen.set_startup_welcome(-1.0, 0.0);
        } else {
            let idx = (elapsed * STARTUP_RMS_HZ as f32) as usize;
            let rms = state.rms_bins.get(idx).copied().unwrap_or(0.0);
            screen.set_startup_welcome(elapsed, rms);
        }
    }

    /// Current persisted display orientation policy (`Auto`, `Landscape`, `Portrait`).
    pub fn orientation_mode(&self) -> quack_agent::state::OrientationMode {
        self.controller.runtime.ctx.settings.get().orientation_mode
    }

    /// Publish live hardware orientation telemetry for `display.orientation_get`.
    pub fn set_orientation_snapshot(&self, snap: quack_agent::state::DisplayOrientationSnapshot) {
        self.controller.runtime.ctx.set_orientation_snapshot(snap);
        self.controller.mark_ui_dirty();
    }

    /// Called by the Quack frame timer in `renderer::run`.
    pub fn poll(&mut self, screen: &impl Screen, phase: crate::core::Phase) {
        #[cfg(feature = "qa")]
        let poll_started = Instant::now();
        self.last_phase = phase;
        let size = screen.window().size();
        let portrait = size.width > 0 && size.height > 0 && size.width < size.height;
        if portrait != self.last_portrait {
            self.last_portrait = portrait;
            // Re-layout pre-decoded gathering sprites for the new viewport with zero disk I/O.
            self.stage_motion_revision = None;
            if let Some(director) = self.stage_director.as_mut() {
                director.clear();
            }
            self.controller.mark_ui_dirty();
        }
        let settings = self.controller.runtime.ctx.settings.get();
        let night = settings.focus_mode.is_sleep();
        self.poll_startup_welcome(screen, night, phase);
        let state = if night && !phase.in_conversation() {
            character::State::Sleeping
        } else {
            phase_to_character_state(phase)
        };
        let visible_state_changed = state != self.last_state;
        let mut ready = false;
        let voice_rig_active = self.stage_members.is_empty()
            && settings.character_visible
            && !night
            && self.controller.stage_animations
            && matches!(
                state,
                character::State::Listening
                    | character::State::Thinking
                    | character::State::Speaking
                    | character::State::Error
            );
        let rig_still = !voice_rig_active || screen.get_still();
        let rig_rms = screen.wave_rms();
        if let Some(ref mut switcher) = self.switcher {
            ready = switcher.poll(screen, state).is_some();
            if (state != self.last_state || ready) && switcher.active_id().is_some() {
                if night != self.last_night && matches!(state, character::State::Idle | character::State::Sleeping) {
                    switcher.set_sleeping(screen, night);
                } else {
                    switcher.set_active_state_pose(screen, state);
                }
            }
            ready |= switcher.tick_voice_rig(screen, state, rig_still, rig_rms);
        }
        self.last_night = night;
        self.last_state = state;
        self.project_cameras(screen, phase);
        let page = screen.get_page();
        if page != self.last_library_page {
            if page == "character-library" {
                self.load_library_assets(&page);
            }
            if is_sound_library_page(&self.last_library_page) {
                // Retry missing thumbnail files on the next visit.
                self.sound_assets_revision = None;
            }
            self.last_library_page = page.clone();
        }
        let assets = match self.asset_rx.as_mut().map(|rx| rx.try_recv()) {
            Some(Ok(assets)) => Some(assets),
            Some(Err(tokio::sync::oneshot::error::TryRecvError::Closed)) => {
                self.asset_rx = None;
                None
            }
            _ => None,
        };
        if let Some(assets) = assets {
            self.asset_rx = None;
            ready = true;
            if let Some(packs) = assets.character_packs
                && let Some(switcher) = &mut self.switcher
            {
                switcher.replace_packs(packs);
                self.controller.runtime.ctx.home_refresh.notify_one();
            }
            if !assets.characters && !assets.thumbnails.is_empty() {
                self.sound_library_projection = None;
            }
            for (id, image) in assets.thumbnails {
                if assets.characters {
                    self.char_thumbs.insert(id, image.into_image());
                } else {
                    self.sound_thumbs.insert(id, image.into_image());
                }
            }
        }
        let prewarm = match self.thumb_prewarm_rx.as_mut().map(|rx| rx.try_recv()) {
            Some(Ok(prewarm)) => Some(prewarm),
            Some(Err(tokio::sync::oneshot::error::TryRecvError::Closed)) => {
                self.thumb_prewarm_rx = None;
                None
            }
            _ => None,
        };
        if let Some(prewarm) = prewarm {
            self.thumb_prewarm_rx = None;
            for (id, image) in prewarm.char_thumbnails {
                self.char_thumbs.entry(id).or_insert_with(|| image.into_image());
            }
            if !prewarm.sound_thumbnails.is_empty() {
                for (id, image) in prewarm.sound_thumbnails {
                    self.sound_thumbs.entry(id).or_insert_with(|| image.into_image());
                }
                self.sound_library_projection = None;
                self.sound_assets_revision = Some(prewarm.sound_revision);
            }
            ready = true;
        }
        self.maybe_start_thumb_prewarm(night, phase);
        if is_sound_library_page(&page) {
            self.project_sound_library_if_changed(screen);
        }
        if let Some(rx) = &mut self.sound_image_rx
            && let Ok(image) = rx.try_recv()
        {
            self.sound_image_rx = None;
            if let Some(path) = self.sound_image_pending_path.take()
                && let Some(decoded) = image
            {
                self.sound_image = Some((path, decoded.into_image()));
            }
            ready = true;
        }
        if let Some(rx) = &mut self.sound_clip_rx
            && let Ok(clip) = rx.try_recv()
        {
            self.sound_clip_rx = None;
            self.pending_sound = clip;
        }
        if let Some(rx) = &mut self.music_cover_rx
            && let Ok(cover) = rx.try_recv()
        {
            self.music_cover_rx = None;
            self.music_cover = cover.map(DecodedRgba::into_image);
            self.music_cover_dirty = true;
            ready = true;
        }
        ready |= self
            .gathering_loader
            .as_mut()
            .is_some_and(GatheringSpriteLoader::poll);
        let enroll_active = self
            .controller
            .wake_enroll_controller()
            .is_some_and(|e| e.snapshot().open);
        let dirty = self.controller.take_ui_dirty();
        let revision_changed =
            self.projected_settings.as_ref().map(|s| s.revision) != Some(settings.revision);
        let volume_only = revision_changed
            && self.projected_settings.as_ref()
                .is_some_and(|previous| settings_changed_only_volume(previous, &settings));
        if ready
            || dirty
            || visible_state_changed
            || enroll_active
            || self.projected_focus != Some(settings.focus_mode)
            || (revision_changed && !volume_only)
            || self.last_sync.elapsed() >= Duration::from_millis(250)
        {
            self.project(screen);
            self.last_sync = Instant::now();
        } else if volume_only {
            screen.set_volume_level(settings.volume);
            screen.set_volume_settings(
                settings.volume,
                settings.revision as i32,
                self.controller.runtime.ctx.settings.undo_depth() > 0,
            );
            self.forward_volume(settings.volume);
            self.projected_settings = Some(settings);
        }
        self.canvas
            .poll(&self.controller, screen, &self.player, portrait, dirty);
        self.screensaver
            .poll(&self.controller, screen, phase, portrait, dirty);
        self.companion.lock().unwrap().poll(screen);
        self.poll_presence(screen, phase);
        if self
            .controller
            .runtime
            .ctx
            .events
            .tick(quack_agent::QuackEventBus::now_epoch_ms())
            && screen.get_page() == "weather"
        {
            let _ = self
                .controller
                .runtime
                .ctx
                .settings
                .set_active_app("clock");
            self.last_active_app = "clock".into();
            screen.set_page("home");
        }
        self.sync_weather_ui(screen);
        self.poll_stage_motion(screen);
        self.play_sound_when_quiet();
        // The queue also holds notifications emitted before the driver subscribed.
        while !matches!(self.ready_events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty | tokio::sync::broadcast::error::TryRecvError::Closed))
        {
            self.pack_ready_pending = true;
        }
        if self.pack_ready_pending && !self.controller.is_voice_speaking() && !phase.in_conversation()
            && self.active_sound_source.is_none_or(|source| !self.player.is_active(source))
        {
            while let Some(ready) = self.controller.runtime.ctx.sounds_pipeline.pop_ready_event() {
                let announcement = ready.announcement(&ready.lang);
                let _ = self.core_tx.send(CoreEvent::QuackPackReady {
                    subject: ready.subject, title: announcement,
                });
            }
            self.pack_ready_pending = false;
        }
        #[cfg(feature = "qa")]
        {
            self.qa.last_ui_tick_ms = poll_started.elapsed().as_secs_f64() * 1000.0;
            self.poll_qa(screen);
        }
    }

    #[cfg(feature = "qa")]
    pub fn qa_snapshot(&self, screen: &impl Screen) -> Value {
        let mut value = screen.qa_snapshot();
        value["character_state"] = json!(self.switcher.as_ref()
            .and_then(CharacterSwitcher::qa_pose_state)
            .map(|state| format!("{state:?}")));
        value["character_loaded_id"] = json!(self.switcher.as_ref().and_then(CharacterSwitcher::active_id));
        let mut prepared_idle_ids = Vec::new();
        if let Some(switcher) = self.switcher.as_ref() {
            let roster = self.controller.roster.lock().unwrap();
            for pack in switcher.packs() {
                let stage_prepared = self.gathering_loader.as_ref()
                    .zip(roster.as_ref().and_then(|roster| roster.installed_member(&pack.id)))
                    .is_some_and(|(loader, member)| loader.qa_has_idle_work(member));
                if stage_prepared || switcher.qa_has_idle_work(&pack.id) {
                    prepared_idle_ids.push(pack.id.as_str());
                }
            }
        }
        value["character_prepared_idle_ids"] = json!(prepared_idle_ids);
        #[cfg(all(target_os = "linux", feature = "gpu"))]
        {
            let stats = i_slint_backend_linuxkms::quack_qa_frame_cpu::snapshot();
            value["kms_submitted_frames"] = json!(stats.submitted_frames);
            value["kms_submitted_rotation"] = json!(stats.submitted_rotation);
            if let Some(projection) = &self.qa.kms_stage_projection
                && let Some(submitted_at) = i_slint_backend_linuxkms::quack_qa_frame_cpu::first_probed_submission_at()
                && stats.submitted_frames > projection.before_frame
            {
                value["kms_stage_character_id"] = json!(projection.id);
                let decode = projection.decode;
                let millis = |elapsed: Duration| elapsed.as_secs_f64() * 1000.0;
                value["stage_character_timing"] = json!({
                    "character_stage_queue_ms": millis(decode.started_at.saturating_duration_since(decode.queued_at)),
                    "character_stage_decode_ms": millis(decode.finished_at.saturating_duration_since(decode.started_at)),
                    "character_stage_projection_ms": millis(projection.published_at.saturating_duration_since(decode.finished_at)),
                    "character_stage_to_kms_ms": millis(submitted_at.saturating_duration_since(projection.published_at)),
                });
            } else {
                value["kms_stage_character_id"] = Value::Null;
            }
        }
        value["stage_mood"] = json!(self.stage_mood.as_str());
        value["stage_pose"] = json!(format!("{:?}", self.stage_pose));
        value["stage_order"] = json!(self.stage_members.iter().map(|member| &member.slug).collect::<Vec<_>>());
        value["stage_sprites"] = json!(self.family_sprites.iter().filter(|sprite| !sprite.leaving)
            .map(|sprite| json!({"id": sprite.id, "bounds": [sprite.slot.x, sprite.slot.y, sprite.slot.width, sprite.slot.height]}))
            .collect::<Vec<_>>());
        value["stage_solo"] = json!(self.stage_director.as_ref().and_then(|director| director.active_solo())
            .map(|(id, action, _, _)| json!({"id": id, "action": action})));
        value["sound_playing"] = json!(self.active_sound_source.is_some_and(|id| self.player.is_active(id)));
        value["silent_lease_active"] = json!(self.qa.lease.as_ref().is_some_and(|l| !l.audible));
        value["audio_tap"] = serde_json::to_value(self.player.tap_snapshot()).unwrap_or_else(|_| json!({}));
        value["camera_wall_open"] = json!(self.camera_wall_open);
        {
            let cam_state = self.controller.runtime.ctx.cameras.lock().unwrap();
            value["camera_statuses"] = json!(
                cam_state
                    .cameras()
                    .map(|cam| json!({
                        "id": cam.id,
                        "name": cam.name,
                        "status": cam_state.status(&cam.id).as_str(),
                    }))
                    .collect::<Vec<_>>()
            );
        }
        value["music_active"] = json!(self.quack_music_active);
        value["sounds_take_id"] = json!(self.controller.runtime.ctx.sounds.active().map(|s| s.take_id));
        value["spoken_languages"] = json!(self.controller.runtime.ctx.locale().spoken_languages);
        value["companion_port"] = json!(self.controller.companion_port().unwrap_or(0));
        value["canvas_round_id"] = json!(self.controller.runtime.ctx.canvas.snapshot().round_id);
        value["canvas_wpe_active"] = json!(self.canvas.wpe_active());
        value["voice_inbox_pending"] = json!(self.controller.runtime.ctx.voice_inbox.pending_count());
        let p_snap = self.auto_presence.snapshot();
        value["screen_off"] = json!(self.is_presence_screen_off());
        value["presence_dim_peek"] = json!(p_snap.dim_peek_active);
        value["presence_vcnl_active"] = json!(p_snap.vcnl_active);
        value["presence_ultrasonic_active"] = json!(p_snap.ultrasonic_active);
        value["presence_dark_room"] = json!(p_snap.dark_room);
        value["presence_distance_m"] = json!(p_snap.distance_m.or(self.qa_distance_override));
        value["accent"] = json!(self.controller.runtime.ctx.settings.get().accent.as_str());
        let ev_snap = self.controller.runtime.ctx.events.snapshot();
        value["ambient_moment"] = json!(ev_snap.active_moment);
        value["events_total"] = json!(ev_snap.total_published);
        value["last_morning_weather_date"] = json!(ev_snap.last_morning_weather_date);
        value
    }

    #[cfg(feature = "qa")]
    fn ensure_silent_qa_lease(&mut self, ttl_secs: u64) {
        let ttl = Duration::from_secs(ttl_secs.clamp(10, 600));
        if let Some(lease) = &mut self.qa.lease {
            lease.expires_at = lease.expires_at.max(Instant::now() + ttl);
            return;
        }
        let saved = self.controller.runtime.ctx.settings.get();
        crate::signals::WAKE.store(true, Ordering::Relaxed);
        self.player.set_silent_tap(true, 48_000 * 30);
        let _ = self.core_tx.send(CoreEvent::QaSilence {
            mute: true,
            tap_frames: 48_000 * 30,
        });
        self.qa.lease = Some(QaLeaseState {
            audible: false,
            expires_at: Instant::now() + ttl,
            saved_settings: saved,
        });
    }

    #[cfg(feature = "qa")]
    fn invoke_qa_restore(&self, tool: &str, args: Value) {
        let res = self
            .controller
            .invoke_sync(CallerPrincipal::ExternalMcp, tool, args);
        if !res.ok {
            log::warn!("qa.lease release {tool} failed: {}", res.output);
        }
    }

    #[cfg(feature = "qa")]
    fn release_qa_lease(
        &mut self,
        screen: &impl Screen,
        reply: Option<tokio::sync::oneshot::Sender<Result<Value, String>>>,
    ) {
        let Some(lease) = self.qa.lease.take() else {
            if let Some(reply) = reply {
                let _ = reply.send(Ok(json!({ "released": false, "active": false })));
            }
            return;
        };
        #[cfg(all(target_os = "linux", feature = "gpu"))]
        i_slint_backend_linuxkms::quack_qa_frame_cpu::end_sample();
        // A disconnected client can leave a partially recorded filmstrip.
        self.qa.recording = None;
        self.qa.refs = Default::default();
        self.qa.elements = Vec::new();
        if let Some(voice) = self.qa.voice.take() {
            voice.push(VoiceEvent::TurnComplete);
        }
        if let Err(err) = self.core_tx.send(CoreEvent::Ui(UiEvent::Stop)) {
            log::warn!("qa.lease release UiEvent::Stop send failed: {err}");
        }
        let _ = self.core_tx.send(CoreEvent::QaMirror(None));
        self.invoke_qa_restore("media.stop", json!({}));
        self.invoke_qa_restore("canvas.close", json!({}));
        self.invoke_qa_restore("screensaver.stop", json!({}));
        self.controller.runtime().ctx.screensaver.stop_qr_link_session();
        screen.set_companion_open(false);
        screen.set_quack_presence_setup_open(false);
        self.startup_welcome = None;
        screen.set_startup_welcome(-1.0, 0.0);
        self.presence_ringing_override = None;
        self.qa_distance_override = None;
        {
            let settings = self.controller.runtime.ctx.settings.get();
            let policy = PresencePolicy::from_settings(&settings);
            let ctx = self.presence_context(&settings, self.last_phase);
            let mut emitted = self
                .auto_presence
                .feed(PresenceSignal::QaOverride(None), &policy, ctx);
            emitted.extend(
                self.auto_presence
                    .feed(PresenceSignal::UserActivity, &policy, ctx),
            );
            let _ = self.apply_presence_actions(screen, emitted);
            if let Some(f) = self.presence_ui_wake.borrow().as_ref() {
                f();
            } else {
                crate::ui::backlight::set_screen_off(false);
            }
            let ctx_after = self.presence_context(&settings, self.last_phase);
            self.sync_presence_ui(screen, &settings, ctx_after);
        }
        self.companion.lock().unwrap().clear_qr_pairing();
        self.prepare_sound();
        screen.clear_sounds_fullbleed();
        let s = &lease.saved_settings;
        self.invoke_qa_restore(
            "character.set",
            json!({
                "id": s.active_character_id,
                "visible": s.character_visible,
            }),
        );
        let current = self.controller.runtime.ctx.settings.get();
        let mut heights = current.character_heights_cm.keys()
            .map(|id| (id.clone(), None))
            .collect::<std::collections::BTreeMap<_, _>>();
        heights.extend(s.character_heights_cm.iter().map(|(id, &cm)| (id.clone(), Some(cm))));
        let heights = heights
            .into_iter()
            .map(|(id, height)| match height {
                Some(cm) => json!({ "id": id, "cm": cm }),
                None => json!({ "id": id }),
            })
            .collect::<Vec<_>>();
        self.invoke_qa_restore(
            "settings.patch",
            json!({
                "focus_mode": s.focus_mode.as_str(),
                "character_visible": s.character_visible,
                "clock_face": s.clock_face,
                "accent": s.accent.as_str(),
                "presence_auto_sync": s.presence_auto_sync,
                "custom_family_group": s.custom_family_group,
                "character_order": s.character_order,
                "character_heights_cm": heights,
                "launcher": s.launcher,
                "brightness": s.brightness,
                "screensaver_enabled": s.screensaver_enabled,
                "screensaver_idle_seconds": s.screensaver_idle_seconds,
                "screensaver_slide_seconds": s.screensaver_slide_seconds,
                "screensaver_style": s.screensaver_style,
                "screensaver_album_mix": s.screensaver_album_mix,
                "screensaver_show_clock": s.screensaver_show_clock,
                "screensaver_show_caption": s.screensaver_show_caption,
                "screensaver_on_this_day": s.screensaver_on_this_day,
                "presence_auto_wake": s.presence_auto_wake,
                "presence_dark_sleep": s.presence_dark_sleep,
                "presence_wave_gestures": s.presence_wave_gestures,
                "presence_ultrasonic": s.presence_ultrasonic,
                "presence_ultrasonic_pet_pause": s.presence_ultrasonic_pet_pause,
                "presence_empty_sleep_secs": s.presence_empty_sleep_secs,
            }),
        );
        self.invoke_qa_restore(
            "display.orientation_set",
            json!({ "mode": s.orientation_mode.as_str() }),
        );
        self.invoke_qa_restore("app.open", json!({ "app": s.active_app }));
        if let Err(err) = self.core_tx.send(CoreEvent::QaSilence {
            mute: false,
            tap_frames: 0,
        }) {
            log::warn!("qa.lease release QaSilence send failed: {err}");
        }
        self.controller.mark_ui_dirty();
        let player = self.player.clone();
        self.controller.tokio_handle().spawn_blocking(move || {
            // Core frees the tap before unmuting. Give it a bounded chance to
            // finish so glibc can return freed capture/audio pages together.
            let deadline = Instant::now() + Duration::from_millis(500);
            while player.is_silent_tap() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            crate::ui::screen::give_back_memory();
            if let Some(reply) = reply {
                let _ = reply.send(Ok(json!({ "released": true, "active": false })));
            }
        });
    }

    #[cfg(feature = "qa")]
    fn poll_qa(&mut self, screen: &impl Screen) {
        // 1. Lease watchdog: auto-restore & silence-purge if test client disconnected.
        if self
            .qa
            .lease
            .as_ref()
            .is_some_and(|l| Instant::now() >= l.expires_at)
        {
            log::warn!("qa.lease expired: restoring pre-QA state and releasing silence gate");
            self.release_qa_lease(screen, None);
        }

        // 2. Step active non-blocking frame-paced Slint gesture (1 step per 20 ms tick).
        if let Some(mut gesture) = self.qa.active_gesture.take() {
            let finished = gesture.step(screen.window());
            if finished {
                self.qa.last_touch = Some(crate::quack_qa::TouchMark {
                    start: gesture.start,
                    end: gesture.end,
                });
                if let Some(reply) = gesture.reply.take() {
                    let _ = reply.send(Ok(json!({
                        "ok": true,
                        "dispatch": "slint",
                        "action": gesture.action,
                        "start": gesture.start,
                        "end": gesture.end,
                        "snapshot": self.qa_snapshot(screen),
                    })));
                }
            } else {
                self.qa.active_gesture = Some(gesture);
            }
        }

        // 3. Sample active filmstrip recording without encoding on the UI thread.
        if let Some(rec) = &mut self.qa.recording
            && rec.frames.len() < rec.max_frames
            && rec.last_capture.elapsed() >= rec.interval
        {
            rec.last_capture = Instant::now();
            if let Ok(buffer) = screen.window().take_snapshot() {
                let snap = screen.qa_snapshot();
                let sounds_fullbleed = snap["sounds_fullbleed"].as_bool().unwrap_or(false);
                let home_on_states = snap["home_tiles"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|t| Some((t["id"].as_str()?.to_string(), t["on"].as_bool()?)))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                rec.frames.push(crate::quack_qa::RecordedFrame {
                    elapsed_ms: rec.started.elapsed().as_millis() as u64,
                    ui_tick_ms: self.qa.last_ui_tick_ms,
                    page: screen.get_page(),
                    state: screen.get_state(),
                    rms_dbfs: self.player.output_level().rms_dbfs,
                    sounds_fullbleed,
                    home_on_states,
                    buffer: crate::quack_qa::recording_thumbnail(buffer),
                });
            }
        }

        // 4. Evaluate non-blocking `qa.wait_for` waiters.
        if !self.qa.waiters.is_empty() {
            let snap = self.qa_snapshot(screen);
            let settled = !screen.window().has_active_animations() && self.qa.active_gesture.is_none();
            let now = Instant::now();
            let mut remaining = Vec::with_capacity(self.qa.waiters.len());
            for waiter in self.qa.waiters.drain(..) {
                if waiter.reply.is_closed() {
                    continue;
                }
                if waiter.matches(&snap, settled) {
                    let _ = waiter.reply.send(Ok(json!({
                        "matched": true,
                        "elapsed_ms": waiter.started.elapsed().as_millis() as u64,
                        "snapshot": snap,
                    })));
                } else if now >= waiter.deadline {
                    let _ = waiter.reply.send(Err(format!(
                        "qa.wait_for timed out after {} ms; last snapshot: {}",
                        waiter.started.elapsed().as_millis(),
                        snap
                    )));
                } else {
                    remaining.push(waiter);
                }
            }
            self.qa.waiters = remaining;
        }

        // 5. Drain incoming loopback QA tool requests.
        loop {
            let next_req = self.controller.qa_rx.lock().unwrap().try_recv();
            let Ok(request) = next_req else { break };
            if request.reply.is_closed() {
                continue;
            }
            self.handle_qa_request(screen, request);
        }
    }

    #[cfg(feature = "qa")]
    fn handle_qa_request(&mut self, screen: &impl Screen, request: crate::quack_qa::Request) {
        let crate::quack_qa::Request { name, args, reply } = request;
        match name.as_str() {
            "qa.snapshot" => {
                let _ = reply.send(Ok(self.qa_snapshot(screen)));
            }
            #[cfg(all(target_os = "linux", feature = "gpu"))]
            "qa.frame_cpu" => {
                use i_slint_backend_linuxkms::quack_qa_frame_cpu as sample;
                let result = if self.qa.lease.is_none() {
                    Err("qa.frame_cpu requires an active QA lease".into())
                } else {
                    match args["action"].as_str() {
                        Some("start") => {
                            sample::begin_sample();
                            Ok(json!({"sampling": true}))
                        }
                        Some("stop") => {
                            let stats = sample::end_sample();
                            let phase_ms = |ns: [u64; sample::PHASE_NAMES.len()]| {
                                sample::PHASE_NAMES.into_iter()
                                    .zip(ns.map(|value| value as f64 / 1_000_000.0))
                                    .collect::<std::collections::BTreeMap<_, _>>()
                            };
                            let result = json!({
                                "rendered_frames": stats.measured_frames,
                                "clock_failures": stats.clock_failures,
                                "max_frame_cpu_ms": stats.max_cpu_ns as f64 / 1_000_000.0,
                                "max_frame_number": stats.max_frame_number,
                                "max_frame_cpu_by_phase_ms": phase_ms(stats.max_frame_cpu_by_phase_ns),
                                "phase_maxima_ms": phase_ms(stats.max_cpu_by_phase_ns),
                                "gbm_framebuffer_hits": stats.gbm_framebuffer_hits,
                                "gbm_framebuffer_adds": stats.gbm_framebuffer_adds,
                            });
                            #[cfg(feature = "qa-render-detail")]
                            let result = {
                                let mut result = result;
                                let project = |detail: sample::RenderDetail| {
                                    let spans: std::collections::BTreeMap<_, _> = sample::RENDER_SPANS.into_iter()
                                        .zip(detail.sample.ns.map(|ns| ns as f64 / 1_000_000.0))
                                        .collect();
                                    let counts: std::collections::BTreeMap<_, _> = sample::RENDER_COUNTERS.into_iter()
                                        .zip(detail.sample.counts)
                                        .collect();
                                    let draw_cpu_by_cursor_callback_ms = detail.draw_cpu_by_cursor_callback_ns.map(|values| {
                                        sample::DRAW_CALLBACK_NAMES.into_iter()
                                            .zip(values.map(|ns| ns as f64 / 1_000_000.0))
                                            .collect::<std::collections::BTreeMap<_, _>>()
                                    });
                                    json!({
                                        "frame": detail.frame,
                                        "submitted_monotonic_ns": detail.submitted_monotonic_ns,
                                        "draw_cpu_ms": detail.draw_ns as f64 / 1_000_000.0,
                                        "draw_cpu_by_cursor_callback_ms": draw_cpu_by_cursor_callback_ms,
                                        "outside_gl_flush_cpu_ms": detail.draw_ns.saturating_sub(detail.sample.ns[0]) as f64 / 1_000_000.0,
                                        "inclusive_cpu_ms": spans,
                                        "counts": counts,
                                        "clock_failures": detail.sample.clock_failures,
                                    })
                                };
                                result["renderer_detail"] = json!({
                                    "first": stats.first_render_details.into_iter().flatten().map(project).collect::<Vec<_>>(),
                                    "peak": stats.peak_render_detail.map(project),
                                    "first_evdev_down_frame": stats.pointer_down_frame,
                                    "first_evdev_move_frame": stats.pointer_move_frame,
                                });
                                result
                            };
                            Ok(result)
                        }
                        _ => Err("qa.frame_cpu expects start or stop".into()),
                    }
                };
                let _ = reply.send(result);
            }
            "qa.lease" => {
                let action = args["action"].as_str().unwrap_or("acquire");
                let ttl = args["ttl_secs"].as_u64().unwrap_or(120).clamp(10, 600);
                let result = match action {
                    "acquire" | "renew" => {
                        let want_audible = args["audible"].as_bool().unwrap_or(false);
                        if want_audible {
                            if let Err(e) = crate::quack_qa::check_audible_permission() {
                                let _ = reply.send(Err(e));
                                return;
                            }
                            let saved = self
                                .qa
                                .lease
                                .take()
                                .map(|l| l.saved_settings)
                                .unwrap_or_else(|| self.controller.runtime.ctx.settings.get());
                            crate::signals::WAKE.store(true, Ordering::Relaxed);
                            let _ = self.core_tx.send(CoreEvent::QaSilence {
                                mute: false,
                                tap_frames: 48_000 * 30,
                            });
                            self.qa.lease = Some(QaLeaseState {
                                audible: true,
                                expires_at: Instant::now() + Duration::from_secs(ttl),
                                saved_settings: saved,
                            });
                        } else {
                            self.ensure_silent_qa_lease(ttl);
                        }
                        Ok(json!({
                            "active": true,
                            "silent_0db": !want_audible,
                            "ttl_secs": ttl,
                        }))
                    }
                    "release" => {
                        self.release_qa_lease(screen, Some(reply));
                        return;
                    }
                    "status" => Ok(json!({
                        "active": self.qa.lease.is_some(),
                        "silent_0db": self.qa.lease.as_ref().is_some_and(|l| !l.audible),
                        "audio_tap": self.player.tap_snapshot(),
                    })),
                    other => Err(format!("unknown qa.lease action '{other}'")),
                };
                let _ = reply.send(result);
            }
            "qa.ui_tree" => {
                let (mut tree, refs) = screen.qa_ui_tree();
                self.qa.refs = refs;
                self.qa.elements = tree["elements"].as_array().cloned().unwrap_or_default();
                if let Some(obj) = tree.as_object_mut() {
                    obj.insert("page".into(), json!(screen.get_page()));
                    obj.insert("state".into(), json!(screen.get_state()));
                    obj.insert(
                        "screensaver_active".into(),
                        json!(screen.get_quack_screensaver_active()),
                    );
                    obj.insert(
                        "screensaver_setup_open".into(),
                        json!(screen.get_quack_screensaver_setup_open()),
                    );
                    obj.insert(
                        "screensaver_qr_open".into(),
                        json!(screen.get_quack_screensaver_qr_open()),
                    );
                    obj.insert(
                        "companion_open".into(),
                        json!(screen.get_quack_companion_open()),
                    );
                    obj.insert(
                        "companion_port".into(),
                        json!(self.controller.companion_port().unwrap_or(0)),
                    );
                }
                let _ = reply.send(Ok(tree));
            }
            "qa.open_control" => {
                self.ensure_silent_qa_lease(120);
                screen.qa_open_control();
                let _ = reply.send(Ok(json!({})));
            }
            "qa.touch" => {
                let res = serde_json::from_value::<Vec<[f32; 2]>>(args["points"].clone())
                    .map_err(|err| err.to_string())
                    .and_then(|points| {
                        if let (Some(&s), Some(&e)) = (points.first(), points.last()) {
                            self.qa.last_touch = Some(crate::quack_qa::TouchMark { start: s, end: e });
                        }
                        crate::quack_qa::touch(screen.window(), &points)
                    })
                    .map(|()| json!({}));
                let _ = reply.send(res);
            }
            "qa.act" => {
                self.ensure_silent_qa_lease(120);
                self.handle_qa_act(screen, args, reply);
            }
            "qa.wait_for" => {
                let started = Instant::now();
                let deadline = started + qa_wait_duration(&args);
                let waiter = QaWaiter {
                    expected: args,
                    started,
                    deadline,
                    reply,
                };
                let snap = self.qa_snapshot(screen);
                let settled = !screen.window().has_active_animations() && self.qa.active_gesture.is_none();
                if waiter.matches(&snap, settled) {
                    let _ = waiter.reply.send(Ok(json!({
                        "matched": true,
                        "elapsed_ms": 0,
                        "snapshot": snap,
                    })));
                } else {
                    self.qa.waiters.push(waiter);
                }
            }
            "qa.screenshot" => {
                let buf = match screen.window().take_snapshot() {
                    Ok(b) => b,
                    Err(e) => {
                        let _ = reply.send(Err(format!("take_snapshot: {e}")));
                        return;
                    }
                };
                let snap = self.qa_snapshot(screen);
                let annotate = args["annotate"].as_bool().unwrap_or(false);
                let include_b64 = args["include_base64"].as_bool().unwrap_or(false);
                let save_path = match args["path"].as_str() {
                    Some(raw) => match validate_qa_output_path(Path::new(raw), &self.controller.state_dir) {
                        Ok(p) => Some(p),
                        Err(e) => {
                            let _ = reply.send(Err(e));
                            return;
                        }
                    },
                    None => None,
                };
                let mark = if annotate { self.qa.last_touch } else { None };
                self.controller.tokio_rt.spawn_blocking(move || {
                    let res = crate::quack_qa::encode_owned_png_with_stats(
                        buf,
                        mark,
                        save_path.as_deref(),
                    )
                    .map(|(png_bytes, stats)| {
                        let mut out = json!({
                            "stats": stats,
                            "snapshot": snap,
                        });
                        if let Some(p) = save_path {
                            out["path"] = json!(p.display().to_string());
                        }
                        if include_b64 {
                            out["png_base64"] = json!(crate::quack_qa::base64_encode(&png_bytes));
                        }
                        out
                    });
                    let _ = reply.send(res);
                });
            }
            "qa.record" => {
                let action = args["action"].as_str().unwrap_or("start");
                match action {
                    "start" => {
                        self.ensure_silent_qa_lease(120);
                        let fps = args["fps"].as_u64().unwrap_or(10).clamp(2, 30);
                        let max_frames = args["max_frames"].as_u64().unwrap_or(36).clamp(4, 90) as usize;
                        let interval = Duration::from_millis((1000 / fps).max(20));
                        let mut frames = Vec::with_capacity(max_frames);
                        if let Ok(buffer) = screen.window().take_snapshot() {
                            let snap = screen.qa_snapshot();
                            let sounds_fullbleed = snap["sounds_fullbleed"].as_bool().unwrap_or(false);
                            let home_on_states = snap["home_tiles"]
                                .as_array()
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|t| Some((t["id"].as_str()?.to_string(), t["on"].as_bool()?)))
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default();
                            frames.push(crate::quack_qa::RecordedFrame {
                                elapsed_ms: 0,
                                ui_tick_ms: self.qa.last_ui_tick_ms,
                                page: screen.get_page(),
                                state: screen.get_state(),
                                rms_dbfs: self.player.output_level().rms_dbfs,
                                sounds_fullbleed,
                                home_on_states,
                                buffer: crate::quack_qa::recording_thumbnail(buffer),
                            });
                        }
                        self.qa.recording = Some(QaRecording {
                            started: Instant::now(),
                            last_capture: Instant::now(),
                            interval,
                            max_frames,
                            frames,
                        });
                        let _ = reply.send(Ok(json!({ "recording": true, "fps": fps, "max_frames": max_frames })));
                    }
                    "stop" => {
                        let save_dir = match args["save_dir"].as_str() {
                            Some(raw) => match validate_qa_output_path(Path::new(raw), &self.controller.state_dir) {
                                Ok(p) => Some(p),
                                Err(e) => {
                                    let _ = reply.send(Err(e));
                                    return;
                                }
                            },
                            None => None,
                        };
                        let Some(rec) = self.qa.recording.take() else {
                            let _ = reply.send(Err("no active qa.record session".into()));
                            return;
                        };
                        let include_b64 = args["include_base64"].as_bool().unwrap_or(false);
                        let include_frames_b64 = args["include_frames_base64"].as_bool().unwrap_or(false);
                        let thumb_width = args["thumb_width"].as_u64().unwrap_or(320).clamp(160, 640) as u32;
                        self.controller.tokio_rt.spawn_blocking(move || {
                            let res = crate::quack_qa::encode_filmstrip_with_frames(
                                &rec.frames,
                                save_dir.as_deref(),
                                include_frames_b64,
                                thumb_width,
                            )
                            .map(|(png, mut meta)| {
                                if include_b64 {
                                    meta["filmstrip_png_base64"] = json!(crate::quack_qa::base64_encode(&png));
                                }
                                meta
                            });
                            let _ = reply.send(res);
                        });
                    }
                    other => {
                        let _ = reply.send(Err(format!("unknown qa.record action '{other}'")));
                    }
                }
            }
            "qa.audio_tap" => {
                let action = args["action"].as_str().unwrap_or("status");
                match action {
                    "status" => {
                        let _ = reply.send(Ok(serde_json::to_value(self.player.tap_snapshot()).unwrap()));
                    }
                    "clear" => {
                        self.player.clear_tap();
                        let _ = reply.send(Ok(serde_json::to_value(self.player.tap_snapshot()).unwrap()));
                    }
                    "save_wav" => {
                        let Some(path_str) = args["path"].as_str() else {
                            let _ = reply.send(Err("missing path for qa.audio_tap save_wav".into()));
                            return;
                        };
                        let path = match validate_qa_output_path(
                            Path::new(path_str),
                            &self.controller.state_dir,
                        ) {
                            Ok(p) => p,
                            Err(e) => {
                                let _ = reply.send(Err(e));
                                return;
                            }
                        };
                        let max_frames = args["max_frames"].as_u64().unwrap_or(0) as usize;
                        let include_b64 = args["include_base64"].as_bool().unwrap_or(false);
                        let player = self.player.clone();
                        self.controller.tokio_rt.spawn_blocking(move || {
                            let res = player
                                .save_tap_wav(&path, max_frames)
                                .map_err(|e| e.to_string())
                                .and_then(|stats| {
                                    let mut out = json!({
                                        "path": path.display().to_string(),
                                        "stats": stats,
                                    });
                                    if include_b64 {
                                        let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
                                        out["wav_base64"] = json!(crate::quack_qa::base64_encode(&bytes));
                                    }
                                    Ok(out)
                                });
                            let _ = reply.send(res);
                        });
                    }
                    other => {
                        let _ = reply.send(Err(format!("unknown qa.audio_tap action '{other}'")));
                    }
                }
            }
            "qa.stage_fixture" => {
                let result = (|| {
                    let fixture = self.controller.qa_home_fixture.as_ref().ok_or("requires simulator fixtures")?;
                    if !self.qa.lease.as_ref().is_some_and(|lease| !lease.audible) {
                        return Err("requires a silent QA lease".to_string());
                    }
                    if let Some(bool_value) = args["music"].as_bool() {
                        let music = bool_value.then(|| MusicView {
                            title: "Stage rehearsal".into(),
                            artist: "Simulator".into(),
                            ..Default::default()
                        });
                        screen.set_music(music.as_ref());
                        screen.set_music_cover(None, false);
                        self.controller.mark_ui_dirty();
                    } else {
                        let id = args["id"].as_str().ok_or("missing fixture ID")?;
                        let home = args["home"].as_bool().ok_or("missing home flag")?;
                        fixture.set_stage_presence(id, home)?;
                        self.controller.runtime.ctx.home_refresh.notify_one();
                    }
                    Ok(json!({"ok": true}))
                })();
                let _ = reply.send(result);
            }
            "qa.voice" => {
                self.ensure_silent_qa_lease(120);
                let _ = reply.send(self.qa_voice_step(args["step"].as_str()));
            }
            "qa.voice_turn" => {
                self.ensure_silent_qa_lease(120);
                self.handle_qa_voice_turn(args, reply);
            }
            "qa.mirror" => {
                let action = args["action"].as_str().unwrap_or("connect");
                match action {
                    "connect" => {
                        let Some(socket_path) = args["socket_path"].as_str().filter(|s| !s.is_empty()) else {
                            let _ = reply.send(Err("qa.mirror connect requires socket_path".into()));
                            return;
                        };
                        let source = args["source"].as_str().unwrap_or("QA iPhone").to_string();
                        self.ensure_silent_qa_lease(120);
                        let _ = self.core_tx.send(CoreEvent::QaMirror(Some((
                            source,
                            PathBuf::from(socket_path),
                        ))));
                        let _ = reply.send(Ok(json!({
                            "connected": true,
                            "socket_path": socket_path,
                        })));
                    }
                    "disconnect" => {
                        let _ = self.core_tx.send(CoreEvent::QaMirror(None));
                        let _ = reply.send(Ok(json!({ "connected": false })));
                    }
                    other => {
                        let _ = reply.send(Err(format!("unknown qa.mirror action '{other}'")));
                    }
                }
            }
            "qa.music_sim" => {
                let action = args["action"].as_str().unwrap_or("play");
                match action {
                    "play" => {
                        self.ensure_silent_qa_lease(120);
                        let title = args["title"].as_str().unwrap_or("Golden Hour").to_string();
                        let artist = args["artist"].as_str().unwrap_or("Quack Quartet").to_string();
                        let album = args["album"].as_str().unwrap_or("Midnight Counter").to_string();
                        let position_ms = args["position_ms"].as_u64().unwrap_or(14_000);
                        let lyrics_open = args["lyrics_open"].as_bool().unwrap_or(true);

                        let cover_dir = &self.controller.state_dir;
                        let _ = std::fs::create_dir_all(cover_dir);
                        let cover_path = cover_dir.join("quack-qa-cover.png");
                        let cover_img = {
                            let (cw, ch) = (240u32, 240u32);
                            let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(cw, ch);
                            let pixels = buf.make_mut_slice();
                            for y in 0..ch {
                                for x in 0..cw {
                                    let r = (24 + (x * 180 / cw)) as u8;
                                    let g = (38 + (y * 140 / ch)) as u8;
                                    let b = (72 + ((cw - x) * 90 / cw)) as u8;
                                    pixels[(y * cw + x) as usize] = slint::Rgba8Pixel { r, g, b, a: 255 };
                                }
                            }
                            if let Ok(file) = {
                                let mut opts = std::fs::OpenOptions::new();
                                opts.create(true).write(true).truncate(true);
                                #[cfg(unix)]
                                {
                                    use std::os::unix::fs::OpenOptionsExt;
                                    opts.mode(0o600);
                                }
                                opts.open(&cover_path)
                            } {
                                use image::ImageEncoder;
                                let _ = image::codecs::png::PngEncoder::new(file).write_image(
                                    buf.as_bytes(),
                                    cw,
                                    ch,
                                    image::ExtendedColorType::Rgba8,
                                );
                            }
                            Image::from_rgba8(buf)
                        };

                        let ctx = &self.controller.runtime.ctx;
                        ctx.music.ingest_receiver_state(
                            "spotify_qa",
                            quack_agent::music::MusicProviderKind::Spotify,
                            "Spotify",
                            &title,
                            &artist,
                            Some(album.clone()),
                            None,
                            true,
                            position_ms,
                            Some(210_000),
                            0,
                            quack_agent::music::ClockConfidence::Exact,
                            None,
                        );
                        self.last_music_cover_url = None;
                        self.music_cover_rx = None;
                        self.music_cover = Some(cover_img);
                        self.music_cover_dirty = true;
                        self.last_lyrics_track = Some((title.clone(), artist.clone()));
                        *self.controller.active_lyrics.lock().unwrap() = Some(ActiveLyricsState {
                            lyrics: SyncedLyrics {
                                synced: true,
                                lines: vec![
                                    quack_agent::lyrics::LyricLine {
                                        at_ms: 4_000,
                                        text: "Soft amber glow on midnight glass".into(),
                                    },
                                    quack_agent::lyrics::LyricLine {
                                        at_ms: 10_000,
                                        text: "Counting the stars as shadows pass".into(),
                                    },
                                    quack_agent::lyrics::LyricLine {
                                        at_ms: 18_000,
                                        text: "Echoes of rain along the bay".into(),
                                    },
                                    quack_agent::lyrics::LyricLine {
                                        at_ms: 24_000,
                                        text: "Waiting for dawn to light the way".into(),
                                    },
                                ],
                            },
                            position_ms,
                        });
                        screen.set_page("music");
                        screen.set_music_lyrics_open(lyrics_open);
                        let clip = Clip::tones(
                            &[(261.63, 450), (329.63, 450), (392.0, 450), (523.25, 500)],
                            50,
                            0.25,
                        );
                        let _ = self.player.play(&clip);
                        self.project(screen);
                        let _ = reply.send(Ok(json!({
                            "playing": true,
                            "title": title,
                            "artist": artist,
                            "album": album,
                            "position_ms": position_ms,
                            "lyrics_open": lyrics_open,
                            "cover_path": cover_path.display().to_string(),
                        })));
                    }
                    "stop" => {
                        self.controller.runtime.ctx.music.stop_local();
                        *self.controller.active_lyrics.lock().unwrap() = None;
                        self.last_lyrics_track = None;
                        self.last_music_cover_url = None;
                        self.music_cover = None;
                        self.music_cover_rx = None;
                        self.last_music_key = None;
                        self.music_cover_dirty = false;
                        self.quack_music_active = false;
                        screen.set_music_lyrics_open(false);
                        screen.set_music(None);
                        screen.set_music_cover(None, false);
                        screen.set_music_lyrics("", "", "", "");
                        let _ = reply.send(Ok(json!({ "playing": false })));
                    }
                    other => {
                        let _ = reply.send(Err(format!("unknown qa.music_sim action '{other}'")));
                    }
                }
            }
            "qa.cameras_seed" => {
                let Some(items) = args["cameras"].as_array() else {
                    let _ = reply.send(Err("qa.cameras_seed requires cameras array".into()));
                    return;
                };
                use quack_agent::cameras::{CameraDescriptor, CameraSourceKind, RtspTransport};
                let mut descriptors = Vec::with_capacity(items.len());
                let mut ids = Vec::with_capacity(items.len());
                for (idx, item) in items.iter().enumerate() {
                    let id = item["id"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .unwrap_or_else(|| format!("qa-cam-{}", idx + 1));
                    let name = item["name"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&id)
                        .to_string();
                    let main_url = item["rtsp_url"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .or_else(|| item["hls_url"].as_str().filter(|s| !s.is_empty()))
                        .unwrap_or("")
                        .to_string();
                    let snapshot_url = item["snapshot_url"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(String::from);
                    let source = if main_url.is_empty() && snapshot_url.is_some() {
                        CameraSourceKind::HttpPlugin
                    } else {
                        CameraSourceKind::Go2Rtc
                    };
                    ids.push(id.clone());
                    descriptors.push(CameraDescriptor {
                        id,
                        name,
                        aliases: Vec::new(),
                        main_url,
                        sub_url: None,
                        snapshot_url,
                        rtsp_transport: RtspTransport::default(),
                        has_audio: false,
                        always_on: true,
                        source,
                        room: item["room"].as_str().filter(|s| !s.is_empty()).map(String::from),
                        provider_id: None,
                        external_id: None,
                        source_badge: item["source_badge"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(String::from),
                        fallback_sources: Vec::new(),
                    });
                }
                self.controller
                    .runtime
                    .ctx
                    .cameras
                    .lock()
                    .unwrap()
                    .replace_catalog(descriptors, Vec::new());
                self.controller.mark_ui_dirty();
                self.project_cameras(screen, crate::core::Phase::Home);
                let _ = reply.send(Ok(json!({
                    "seeded": ids.len(),
                    "cameras": ids,
                })));
            }
            "qa.presence" => {
                self.ensure_silent_qa_lease(120);
                let action = args["action"].as_str().unwrap_or("status");
                let settings = self.controller.runtime.ctx.settings.get();
                let policy = PresencePolicy::from_settings(&settings);
                match action {
                    "inject" => {
                        if let Some(ringing) = args["ringing"].as_bool() {
                            self.presence_ringing_override = Some(ringing);
                        }
                        let mut emitted = Vec::new();
                        let ctx = self.presence_context(&settings, self.last_phase);
                        if let Some(lux) = args["lux"].as_f64() {
                            emitted.extend(self.auto_presence.feed(
                                PresenceSignal::AmbientLux(lux as f32),
                                &policy,
                                ctx,
                            ));
                        }
                        if let Some(zone_str) = args["zone"].as_str() {
                            let Some(zone) = PresenceZone::parse(zone_str) else {
                                let _ = reply.send(Err(format!("unknown presence zone '{zone_str}'")));
                                return;
                            };
                            self.qa_distance_override = match zone {
                                PresenceZone::Near | PresenceZone::Room => {
                                    args["distance_m"].as_f64().map(|d| d as f32)
                                }
                                PresenceZone::Away | PresenceZone::Wave => None,
                            };
                            let ctx_z = self.presence_context(&settings, self.last_phase);
                            emitted.extend(self.auto_presence.feed(
                                PresenceSignal::QaOverride(Some(zone)),
                                &policy,
                                ctx_z,
                            ));
                        }
                        let action_names = self.apply_presence_actions(screen, emitted);
                        let ctx_after = self.presence_context(&settings, self.last_phase);
                        self.sync_presence_ui(screen, &settings, ctx_after);
                        let snap = self.qa_snapshot(screen);
                        let _ = reply.send(Ok(json!({
                            "ok": true,
                            "actions": action_names,
                            "snapshot": snap,
                        })));
                    }
                    "reset" => {
                        self.presence_ringing_override = None;
                        self.qa_distance_override = None;
                        let ctx = self.presence_context(&settings, self.last_phase);
                        let mut emitted = self.auto_presence.feed(
                            PresenceSignal::QaOverride(None),
                            &policy,
                            ctx,
                        );
                        emitted.extend(self.auto_presence.feed(
                            PresenceSignal::UserActivity,
                            &policy,
                            ctx,
                        ));
                        let _ = self.apply_presence_actions(screen, emitted);
                        if let Some(f) = self.presence_ui_wake.borrow().as_ref() {
                            f();
                        } else {
                            crate::ui::backlight::set_screen_off(false);
                        }
                        let ctx_after = self.presence_context(&settings, self.last_phase);
                        self.sync_presence_ui(screen, &settings, ctx_after);
                        let snap = self.qa_snapshot(screen);
                        let _ = reply.send(Ok(json!({
                            "ok": true,
                            "snapshot": snap,
                        })));
                    }
                    "status" => {
                        let snap = self.qa_snapshot(screen);
                        let _ = reply.send(Ok(json!({
                            "ok": true,
                            "snapshot": snap,
                            "screen_off": self.is_presence_screen_off(),
                            "ultrasonic_capture_rate": self.presence_ultrasonic_rate,
                        })));
                    }
                    other => {
                        let _ = reply.send(Err(format!("unknown qa.presence action '{other}'")));
                    }
                }
            }
            "qa.startup_overlay" => {
                let t = args["t"].as_f64().unwrap_or(0.65) as f32;
                let rms = args["rms"].as_f64().unwrap_or(0.0) as f32;
                self.startup_welcome = None;
                screen.set_startup_welcome(t, rms);
                let _ = reply.send(Ok(json!({
                    "ok": true,
                    "t": t,
                    "rms": rms,
                    "visible": (0.0..1.24).contains(&t),
                })));
            }
            "qa.weather" => {
                let action = args["action"].as_str().unwrap_or("status");
                match action {
                    "seed" => {
                        self.ensure_silent_qa_lease(120);
                        let condition = args["condition"].as_str().unwrap_or("partlycloudy");
                        let is_day = args["is_day"].as_bool().unwrap_or(true);
                        let mut snap =
                            quack_agent::WeatherSnapshot::demo_for_condition(condition, is_day);
                        if let Some(loc) = args["location"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            snap.location = loc.to_string();
                        }
                        self.controller
                            .runtime
                            .ctx
                            .weather
                            .set_snapshot(snap.clone());
                        self.controller.runtime.ctx.events.publish(
                            quack_agent::QuackEvent::WeatherUpdated {
                                condition: snap.condition.clone(),
                                temperature_c: snap.temperature,
                                rain_soon: snap.rain_expected_soon(),
                                location: snap.location.clone(),
                            },
                        );
                        self.sync_weather_ui(screen);
                        self.controller.mark_ui_dirty();
                        let _ = reply.send(Ok(serde_json::to_value(&snap).unwrap_or_else(|_| json!({}))));
                    }
                    "status" => {
                        let snap = self.controller.runtime.ctx.weather.snapshot();
                        let _ = reply.send(Ok(serde_json::to_value(&snap).unwrap_or(Value::Null)));
                    }
                    other => {
                        let _ = reply.send(Err(format!("unknown qa.weather action '{other}'")));
                    }
                }
            }
            "qa.events" => {
                let action = args["action"].as_str().unwrap_or("status");
                match action {
                    "status" => {
                        let ev_snap = self.controller.runtime.ctx.events.snapshot();
                        let _ = reply.send(Ok(
                            serde_json::to_value(&ev_snap).unwrap_or_else(|_| json!({})),
                        ));
                    }
                    "reset_daily" => {
                        self.ensure_silent_qa_lease(120);
                        self.controller.runtime.ctx.events.reset_daily_history();
                        self.sync_weather_ui(screen);
                        self.controller.mark_ui_dirty();
                        let ev_snap = self.controller.runtime.ctx.events.snapshot();
                        let _ = reply.send(Ok(json!({
                            "ok": true,
                            "snapshot": ev_snap,
                        })));
                    }
                    "simulate_presence" => {
                        self.ensure_silent_qa_lease(120);
                        let from = args["from"].as_str().unwrap_or("away").to_string();
                        let to = args["to"].as_str().unwrap_or("room").to_string();
                        let local_hour = args["local_hour"].as_u64().unwrap_or(7).min(23) as u8;
                        let local_minute =
                            args["local_minute"].as_u64().unwrap_or(30).min(59) as u8;
                        let local_date = args["local_date"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .unwrap_or("2026-11-29")
                            .to_string();
                        let settings = self.controller.runtime.ctx.settings.get();
                        let policy = quack_agent::MomentPolicy {
                            morning_weather_enabled: settings.morning_weather_enabled,
                            morning_weather_start_hour: settings.morning_weather_start_hour,
                            morning_weather_end_hour: settings.morning_weather_end_hour,
                            morning_weather_dwell_secs: settings.morning_weather_dwell_secs,
                            focus_mode_suppresses: matches!(
                                settings.focus_mode,
                                FocusMode::Sleep | FocusMode::DoNotDisturb
                            ),
                            on_home_screen: screen.get_page() == "home",
                            weather_available: self
                                .controller
                                .runtime
                                .ctx
                                .weather
                                .snapshot()
                                .is_some(),
                        };
                        let (_env, triggered) =
                            self.controller.runtime.ctx.events.publish_with_policy(
                                quack_agent::QuackEvent::PresenceZoneChanged {
                                    from,
                                    to,
                                    source: Some("qa".to_string()),
                                    distance_m: args["distance_m"].as_f64().map(|d| d as f32),
                                    local_hour,
                                    local_minute,
                                    local_date,
                                },
                                &policy,
                                quack_agent::QuackEventBus::now_epoch_ms(),
                            );
                        if let Some(ref moment) = triggered {
                            let target_page =
                                quack_app_to_slint_page(&moment.app).unwrap_or(&moment.app);
                            let _ = self
                                .controller
                                .runtime
                                .ctx
                                .settings
                                .set_active_app(&moment.app);
                            self.last_active_app = moment.app.clone();
                            screen.set_page(target_page);
                        }
                        self.sync_weather_ui(screen);
                        self.controller.mark_ui_dirty();
                        let snap = self.qa_snapshot(screen);
                        let _ = reply.send(Ok(json!({
                            "triggered": triggered,
                            "page": screen.get_page(),
                            "snapshot": snap,
                        })));
                    }
                    "engage" => {
                        self.ensure_silent_qa_lease(120);
                        let engaged = self.controller.runtime.ctx.events.engage_moment();
                        self.sync_weather_ui(screen);
                        self.controller.mark_ui_dirty();
                        let _ = reply.send(Ok(json!({
                            "engaged": engaged.is_some(),
                            "moment": engaged,
                            "snapshot": self.qa_snapshot(screen),
                        })));
                    }
                    "dismiss" => {
                        self.ensure_silent_qa_lease(120);
                        let dismissed = self.controller.runtime.ctx.events.dismiss_moment();
                        if screen.get_page() == "weather" {
                            screen.set_page("home");
                        }
                        self.sync_weather_ui(screen);
                        self.controller.mark_ui_dirty();
                        let _ = reply.send(Ok(json!({
                            "dismissed": dismissed,
                            "page": screen.get_page(),
                            "snapshot": self.qa_snapshot(screen),
                        })));
                    }
                    other => {
                        let _ = reply.send(Err(format!("unknown qa.events action '{other}'")));
                    }
                }
            }
            _ => {
                let _ = reply.send(Err("unknown QA tool".to_string()));
            }
        }
    }

    #[cfg(feature = "qa")]
    fn resolve_qa_target(&mut self, screen: &impl Screen, args: &Value) -> Result<Vec<[f32; 2]>, String> {
        if let Some(pts) = args.get("points") {
            return serde_json::from_value::<Vec<[f32; 2]>>(pts.clone()).map_err(|e| e.to_string());
        }
        if let (Some(from), Some(to)) = (args.get("from"), args.get("to")) {
            let f: [f32; 2] = serde_json::from_value(from.clone()).map_err(|e| e.to_string())?;
            let t: [f32; 2] = serde_json::from_value(to.clone()).map_err(|e| e.to_string())?;
            return Ok(vec![f, t]);
        }
        if let (Some(x), Some(y)) = (args["x"].as_f64(), args["y"].as_f64()) {
            if let (Some(tx), Some(ty)) = (args["to_x"].as_f64(), args["to_y"].as_f64()) {
                return Ok(vec![[x as f32, y as f32], [tx as f32, ty as f32]]);
            }
            return Ok(vec![[x as f32, y as f32]]);
        }
        // Refresh UI tree when looking up semantic `@ref`, `id`, or `label`.
        if self.qa.refs.is_empty() || args.get("id").is_some() || args.get("label").is_some() {
            let (tree, refs) = screen.qa_ui_tree();
            self.qa.refs = refs;
            self.qa.elements = tree["elements"].as_array().cloned().unwrap_or_default();
        }
        let rect = if let Some(r) = args["ref"].as_str() {
            self.qa
                .refs
                .get(r)
                .copied()
                .ok_or_else(|| format!("unknown element ref '{r}'; call qa.ui_tree first"))?
        } else if let Some(want_id) = args["id"].as_str() {
            let needle = want_id.to_ascii_lowercase();
            let found = self.qa.elements.iter().find(|el| {
                el["id"]
                    .as_str()
                    .is_some_and(|id| id.to_ascii_lowercase().contains(&needle))
            });
            let r = found
                .and_then(|el| el["ref"].as_str())
                .and_then(|r| self.qa.refs.get(r).copied());
            r.ok_or_else(|| format!("no visible element matching id '{want_id}'"))?
        } else if let Some(want_label) = args["label"].as_str() {
            let needle = want_label.to_ascii_lowercase();
            let found = self.qa.elements.iter().find(|el| {
                el["label"]
                    .as_str()
                    .is_some_and(|l| l.to_ascii_lowercase().contains(&needle))
                    || el["value"]
                        .as_str()
                        .is_some_and(|v| v.to_ascii_lowercase().contains(&needle))
            });
            let r = found
                .and_then(|el| el["ref"].as_str())
                .and_then(|r| self.qa.refs.get(r).copied());
            r.ok_or_else(|| format!("no visible element matching label '{want_label}'"))?
        } else {
            return Err("qa.act requires points, from/to, x/y, ref, id, or label".into());
        };

        let center = [rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5];
        if let Some(to) = args.get("to") {
            let t: [f32; 2] = serde_json::from_value(to.clone()).map_err(|e| e.to_string())?;
            Ok(vec![center, t])
        } else {
            Ok(vec![center])
        }
    }

    #[cfg(feature = "qa")]
    fn handle_qa_act(
        &mut self,
        screen: &impl Screen,
        args: Value,
        reply: tokio::sync::oneshot::Sender<Result<Value, String>>,
    ) {
        let action = args["action"].as_str().unwrap_or("tap").to_string();
        if action == "key" {
            let key = args["key"].as_str().unwrap_or("").to_string();
            self.controller.tokio_rt.spawn_blocking(move || {
                let res = crate::quack_qa::inject_evdev_key(&key)
                    .map(|()| json!({ "ok": true, "dispatch": "evdev", "action": "key", "key": key }));
                let _ = reply.send(res);
            });
            return;
        }

        let points = match self.resolve_qa_target(screen, &args) {
            Ok(p) => p,
            Err(e) => {
                let _ = reply.send(Err(e));
                return;
            }
        };
        let (vw, vh) = crate::quack_qa::logical_viewport(screen.window());
        let duration_ms = args["duration_ms"].as_u64().unwrap_or(240).min(1_200);
        let hold_ms = args["hold_ms"].as_u64().unwrap_or(550).min(3_000);
        let settle_ms = args["settle_ms"].as_u64().unwrap_or(180).min(2_000);
        let dispatch_pref = args["dispatch"].as_str().unwrap_or("slint");
        let use_evdev = dispatch_pref == "evdev"
            || (dispatch_pref == "auto" && crate::ui::touch::find_device().is_some());

        if use_evdev {
            let orient = self.controller.runtime.ctx.orientation_snapshot();
            let rotation_deg = orient.rotation_deg as u32;
            let start = points[0];
            let end = *points.last().unwrap();
            self.qa.last_touch = Some(crate::quack_qa::TouchMark { start, end });
            self.controller.tokio_rt.spawn_blocking(move || {
                let res = crate::quack_qa::inject_evdev_gesture(
                    &action,
                    &points,
                    duration_ms,
                    hold_ms,
                    rotation_deg,
                    vw,
                    vh,
                )
                .map(|dev| {
                    if settle_ms > 0 {
                        std::thread::sleep(Duration::from_millis(settle_ms));
                    }
                    json!({
                        "ok": true,
                        "dispatch": "evdev",
                        "device": dev.display().to_string(),
                        "rotation_deg": rotation_deg,
                        "action": action,
                        "start": start,
                        "end": end,
                    })
                });
                let _ = reply.send(res);
            });
        } else {
            if self.qa.active_gesture.is_some() {
                let _ = reply.send(Err("another paced Slint gesture is still in progress".into()));
                return;
            }
            match crate::quack_qa::PacedGesture::build(
                &action,
                &points,
                duration_ms,
                hold_ms,
                settle_ms,
                vw,
                vh,
                reply,
            ) {
                Ok(gesture) => self.qa.active_gesture = Some(gesture),
                Err(err) => log::warn!("qa.act rejected: {err}"),
            }
        }
    }

    #[cfg(feature = "qa")]
    fn handle_qa_voice_turn(
        &mut self,
        args: Value,
        reply: tokio::sync::oneshot::Sender<Result<Value, String>>,
    ) {
        if self.controller.is_voice_speaking() {
            let _ = reply.send(Err("voice session already active".into()));
            return;
        }
        if args["clear_tap"].as_bool().unwrap_or(true) {
            self.player.clear_tap();
        }
        let utterance = args["utterance"]
            .as_str()
            .unwrap_or("What time is it?")
            .to_string();
        let answer_text = args["reply"]
            .as_str()
            .unwrap_or("It is 8:45 PM.")
            .to_string();
        let speech_ms = args["speech_ms"].as_u64().unwrap_or(480).clamp(120, 3_500);
        let end_conversation = args["end_conversation"].as_bool().unwrap_or(true);
        let barge_in_stop = args["barge_in_stop"].as_bool().unwrap_or(false);
        let tool_call = args.get("tool_call").cloned();

        let session = Arc::new(crate::quack_qa::ScriptedVoice::default());
        session.push(VoiceEvent::SessionReady);
        self.controller.inject_qa_voice(session.clone());
        self.qa.voice = Some(session.clone());
        if let Err(err) = self.core_tx.send(CoreEvent::Ui(UiEvent::Talk)) {
            let _ = reply.send(Err(err.to_string()));
            return;
        }

        let core_tx = self.core_tx.clone();
        let player = self.player.clone();
        self.controller.tokio_rt.spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            session.push(VoiceEvent::InputTranscriptComplete(Some(utterance.clone())));
            if let Some(tc) = tool_call
                && let Some(tool_name) = tc["name"].as_str()
            {
                session.push(VoiceEvent::ToolCall {
                    call_id: "qa-voice-tool-1".into(),
                    name: tool_name.to_string(),
                    arguments: tc.get("arguments").cloned().unwrap_or_else(|| json!({})),
                });
                tokio::time::sleep(Duration::from_millis(90)).await;
            }
            session.push(VoiceEvent::OutputTranscript(answer_text.clone()));
            session.push(VoiceEvent::AudioPcm24k(
                crate::quack_qa::synthesize_speech_pcm24k(speech_ms),
            ));

            if barge_in_stop {
                tokio::time::sleep(Duration::from_millis((speech_ms / 2).max(120))).await;
                let _ = core_tx.send(CoreEvent::Ui(UiEvent::Stop));
                tokio::time::sleep(Duration::from_millis(220)).await;
            } else {
                tokio::time::sleep(Duration::from_millis(speech_ms + 160)).await;
                session.push(VoiceEvent::TurnComplete);
                if end_conversation {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    session.push(VoiceEvent::ToolCall {
                        call_id: "qa-voice-end".into(),
                        name: "conversation_end".into(),
                        arguments: json!({}),
                    });
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }

            let tap = player.tap_snapshot();
            let _ = reply.send(Ok(json!({
                "utterance": utterance,
                "reply": answer_text,
                "closed": session.closed(),
                "tool_responses": session.responses(),
                "audio_tap": tap,
            })));
        });
    }

    #[cfg(feature = "qa")]
    fn qa_voice_step(&mut self, step: Option<&str>) -> Result<Value, String> {
        if step == Some("start") {
            if self.controller.is_voice_speaking() {
                return Err("voice session already active".into());
            }
            let session = Arc::new(crate::quack_qa::ScriptedVoice::default());
            session.push(VoiceEvent::SessionReady);
            self.controller.inject_qa_voice(session.clone());
            self.qa.voice = Some(session);
            self.core_tx.send(CoreEvent::Ui(UiEvent::Talk)).map_err(|err| err.to_string())?;
            return Ok(json!({}));
        }
        let voice = self.qa.voice.as_ref().ok_or("start the scripted session first")?;
        if voice.closed() {
            return Err("scripted voice session already closed".into());
        }
        match step {
            Some("thinking") => voice.push(VoiceEvent::InputTranscriptComplete(Some("What is the time?".into()))),
            Some("speaking") => {
                voice.push(VoiceEvent::OutputTranscript("It is 2:30 PM.".into()));
                voice.push(VoiceEvent::AudioPcm24k(vec![0; 4800]));
            }
            Some("finish") => {
                voice.push(VoiceEvent::TurnComplete);
                let _ = self.core_tx.send(CoreEvent::Ui(UiEvent::Stop));
            }
            _ => return Err("unknown QA voice step".into()),
        }
        Ok(json!({}))
    }

    fn load_library_assets(&mut self, page: &str) {
        let characters = page == "character-library";
        let catalog = Arc::clone(&self.controller.runtime().ctx.characters);
        let root = self.controller.characters_dir().to_owned();
        let packs_dir = self.controller.packs_dir().to_owned();
        let sounds = Arc::clone(&self.controller.runtime().ctx.sounds);
        let presence_cfg = self.controller.presence_config.clone();
        let ui_dirty = self.controller.ui_dirty.clone();
        let cached: std::collections::HashSet<_> = if characters {
            self.char_thumbs.keys().cloned().collect()
        } else {
            self.sound_thumbs.keys().cloned().collect()
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.asset_rx = Some(rx);
        self.controller.tokio_handle().spawn_blocking(move || {
            let (character_packs, thumbnails) = if characters {
                catalog.refresh();
                let packs = discover_character_packs(&root);
                let images = decode_character_thumbnails(&packs, &cached, &presence_cfg);
                (Some(packs), images)
            } else {
                let images =
                    decode_sound_thumbnails(sounds.list_packs(), &packs_dir, &cached);
                (None, images)
            };
            let _ = tx.send(LibraryAssets {
                characters,
                character_packs,
                thumbnails,
            });
            ui_dirty.mark();
        });
    }

    fn maybe_start_thumb_prewarm(&mut self, night: bool, phase: crate::core::Phase) {
        const PREWARM_DELAY: Duration = Duration::from_millis(1500);
        if self.thumb_prewarm_started
            || night
            || phase.in_conversation()
            || self.asset_rx.is_some()
            || self.boot_at.elapsed() < PREWARM_DELAY
        {
            return;
        }
        let need_chars = self.char_thumbs.is_empty();
        let need_sounds = self.sound_thumbs.is_empty();
        self.thumb_prewarm_started = true;
        if !need_chars && !need_sounds {
            return;
        }
        let char_packs = if need_chars {
            self.controller.discovered_character_packs()
        } else {
            Vec::new()
        };
        let cached_chars: std::collections::HashSet<_> =
            self.char_thumbs.keys().cloned().collect();
        let cached_sounds: std::collections::HashSet<_> =
            self.sound_thumbs.keys().cloned().collect();
        let packs_dir = self.controller.packs_dir().to_owned();
        let sounds = Arc::clone(&self.controller.runtime().ctx.sounds);
        let presence_cfg = self.controller.presence_config.clone();
        let ui_dirty = self.controller.ui_dirty.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.thumb_prewarm_rx = Some(rx);
        self.controller.tokio_handle().spawn_blocking(move || {
            let char_thumbnails = if need_chars && !char_packs.is_empty() {
                decode_character_thumbnails(&char_packs, &cached_chars, &presence_cfg)
            } else {
                Vec::new()
            };
            let sound_revision = sounds.packs_revision();
            let sound_thumbnails = if need_sounds {
                decode_sound_thumbnails(sounds.list_packs(), &packs_dir, &cached_sounds)
            } else {
                Vec::new()
            };
            let _ = tx.send(ThumbPrewarmResult {
                char_thumbnails,
                sound_thumbnails,
                sound_revision,
            });
            ui_dirty.mark();
        });
    }

    fn project_sound_library_if_changed(&mut self, screen: &impl Screen) {
        let ctx = &self.controller.runtime.ctx;
        // Read the revision before cloning rows so a concurrent catalog update
        // invalidates this projection at the next visible tick.
        let revision = ctx.sounds.packs_revision();
        let projection = (revision, ctx.locale());
        if self.sound_library_projection.as_ref() != Some(&projection) {
            let packs = ctx.sounds.list_packs();
            self.sound_thumbs
                .retain(|id, _| packs.binary_search_by(|pack| pack.id.cmp(id)).is_ok());
            QuackApplianceController::project_sound_library(
                screen,
                packs,
                &self.sound_thumbs,
                &projection.1,
            );
            self.sound_library_projection = Some(projection);
        }
        if self.sound_assets_revision != Some(revision) && self.asset_rx.is_none() {
            self.load_library_assets("sounds-library");
            self.sound_assets_revision = Some(revision);
        }
    }

    fn project(&mut self, screen: &impl Screen) {
        // HTTP MCP tools write the shared store directly. Project their
        // settings on the next tick, just as we do for a touchscreen edit.
        // Capture the starting revision so a write during projection gets
        // another pass on the next tick.
        self.projected_settings = Some(self.controller.runtime.ctx.settings.get());
        self.prepare_sound();
        self.project_music(screen);
        self.controller.sync_runtime_to_screen_with_thumbs(
            screen,
            self.switcher.as_mut(),
            &self.char_thumbs,
            self.sound_image
                .as_ref()
                .map(|(path, image)| (path.as_str(), image)),
            true,
        );
        self.project_gathering(screen);
        self.project_youtube(screen);
        self.project_home_if_changed(screen);
        if let Some(camera) = &self.controller.camera {
            screen.set_camera_privacy(&camera.snapshot());
        }

        let settings = self.controller.runtime().ctx.settings.get();
        let app_changed = settings.active_app != self.last_active_app;
        if app_changed {
            if let Some(page) = quack_app_to_slint_page(&settings.active_app) {
                if is_sound_library_page(page) {
                    // Populate the library before publishing its visible route.
                    self.project_sound_library_if_changed(screen);
                }
                screen.set_page(page);
            }
            self.last_active_app = settings.active_app.clone();
        }
        if self.controller.take_photos_setup_requested()
            || (app_changed
                && settings.active_app == "photos"
                && !self.screensaver.has_playable_photos())
        {
            screen.set_screensaver_setup_open(true);
        }

        self.forward_volume(settings.volume);
        if self.projected_focus != Some(settings.focus_mode) {
            let _ = self.core_tx.send(CoreEvent::QuackFocus(settings.focus_mode));
            let remote_echo = {
                let mut guard = self.controller.last_remote_focus.lock().unwrap();
                if *guard == Some(settings.focus_mode) {
                    *guard = None;
                    true
                } else {
                    false
                }
            };
            if !remote_echo
                && let Some(prev) = self.projected_focus
                && prev != settings.focus_mode
                && self.controller.runtime.ctx.family_link.linked_peer_count() > 0
            {
                let fl = Arc::clone(&self.controller.runtime.ctx.family_link);
                let next = settings.focus_mode;
                self.controller.tokio_handle().spawn(async move {
                    let _ = fl.push_focus_to_same_home_peers(next).await;
                });
            }
            self.projected_focus = Some(settings.focus_mode);
        }
        let active_wakes = self.controller.active_wake_models();
        let sensitivity = self.controller.wake_sensitivity_level();
        let wake_key = (
            active_wakes.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
            sensitivity.as_str().to_string(),
        );
        if !active_wakes.is_empty() && self.projected_wake_key.as_ref() != Some(&wake_key) {
            let first_sync = self.projected_wake_key.is_none();
            let slots_changed = self
                .projected_wake_key
                .as_ref()
                .is_none_or(|(prev_ids, _)| prev_ids != &wake_key.0);
            self.projected_wake_key = Some(wake_key);
            let summary_phrase = crate::wake_models::format_active_wake_summary(&active_wakes);
            let primary_phrase = active_wakes
                .first()
                .map(|m| m.phrase.clone())
                .unwrap_or_else(|| summary_phrase.clone());
            screen.set_phrase_idle(&format!("Say \"{}\"", wrap_rtl_isolate(&primary_phrase)));
            let slots: Vec<wakeword::WakeSlotSpec> = active_wakes
                .iter()
                .map(|m| m.to_slot_spec(&self.controller.wake_detector_cfg, sensitivity))
                .collect();
            let _ = self.core_tx.send(CoreEvent::QuackWakeSlots {
                slots,
                sensitivity,
                summary_phrase: primary_phrase,
                apply_engine: !first_sync && slots_changed,
            });
        }
        if self.last_brightness != Some(settings.brightness) {
            let _ = self.core_tx.send(CoreEvent::QuackBrightness(settings.brightness));
            self.last_brightness = Some(settings.brightness);
        }
        if self.has_ha_presence_sources {
            self.sync_ha_presence_zones(screen, &settings, self.last_phase);
        }
    }

    fn forward_volume(&mut self, volume: u8) {
        if self.initialized && self.last_volume != Some(volume) {
            let _ = self.core_tx.send(CoreEvent::Volume(VolumeRequest::Set(volume)));
        }
        self.last_volume = Some(volume);
    }

    fn is_presence_screen_off(&self) -> bool {
        self.presence_ui_screen_off
            .borrow()
            .as_ref()
            .map_or_else(crate::ui::backlight::screen_off, |f| f())
    }

    fn is_presence_ringing(&self, phase: crate::core::Phase) -> bool {
        self.presence_ringing_override.unwrap_or_else(|| {
            phase == crate::core::Phase::Ringing
                || self
                    .presence_ui_ringing
                    .borrow()
                    .as_ref()
                    .is_some_and(|f| f())
        })
    }

    fn presence_context(
        &self,
        settings: &DeviceSettings,
        phase: crate::core::Phase,
    ) -> PresenceContext {
        #[cfg(feature = "qa")]
        let qa_silent = self.qa.lease.as_ref().is_some_and(|l| !l.audible);
        #[cfg(not(feature = "qa"))]
        let qa_silent = false;
        let pet_only_home = self.controller.roster.lock().unwrap().as_ref().is_some_and(|r| {
            !r.anyone_home()
                && r.entries
                    .iter()
                    .any(|e| e.role == presence::MemberRole::Pet && e.home)
        });
        PresenceContext {
            now: Instant::now(),
            sleep_focus: settings.focus_mode.is_sleep(),
            screen_off: self.is_presence_screen_off(),
            ringing: self.is_presence_ringing(phase),
            media_playing: self.quack_music_active,
            mic_muted: settings.muted,
            qa_silent,
            pet_only_home,
        }
    }

    fn sync_ha_presence_zones(
        &mut self,
        screen: &impl Screen,
        settings: &DeviceSettings,
        phase: crate::core::Phase,
    ) {
        let entities = self.controller.runtime.ctx.cached_home_entities();
        if entities.is_empty() {
            return;
        }
        let policy = PresencePolicy::from_settings(settings);
        let ctx = self.presence_context(settings, phase);
        let mut emitted = Vec::new();
        for src in &self.controller.presence_config.sources {
            if !src.enabled || src.kind != AutoPresenceSourceKind::HaEntity {
                continue;
            }
            let (Some(entity_id), Some(role)) = (&src.entity_id, src.role) else {
                continue;
            };
            if let Some(ent) = entities.iter().find(|e| e.entity_id == *entity_id) {
                let active = matches!(
                    ent.state.trim().to_ascii_lowercase().as_str(),
                    "on" | "home" | "detected" | "true"
                );
                if self.last_ha_presence_states.get(entity_id).copied() != Some(active) {
                    self.last_ha_presence_states
                        .insert(entity_id.clone(), active);
                    emitted.extend(
                        self.auto_presence
                            .feed(PresenceSignal::HaZone { role, active }, &policy, ctx),
                    );
                }
            }
        }
        if !emitted.is_empty() {
            let _ = self.apply_presence_actions(screen, emitted);
        }
    }

    fn apply_presence_actions(
        &mut self,
        screen: &impl Screen,
        actions: Vec<PresenceAction>,
    ) -> Vec<&'static str> {
        let mut names = Vec::with_capacity(actions.len());
        for action in actions {
            match action {
                PresenceAction::WakeScreen { .. } => {
                    names.push("wake_screen");
                    if let Some(f) = self.presence_ui_wake.borrow().as_ref() {
                        f();
                    } else {
                        crate::ui::backlight::set_screen_off(false);
                    }
                    self.presence_wake_requested.store(true, Ordering::Release);
                }
                PresenceAction::SoftSleepScreen { reason } => {
                    names.push("soft_sleep_screen");
                    if let Some(f) = self.presence_ui_sleep.borrow().as_ref() {
                        f(reason);
                    } else {
                        crate::ui::backlight::set_screen_off(true);
                    }
                    self.presence_sleep_requested.store(true, Ordering::Release);
                }
                PresenceAction::SetApproachUi { .. } => {
                    names.push("set_approach_ui");
                }
                PresenceAction::PauseScreensaver(paused) => {
                    names.push("pause_screensaver");
                    if paused && screen.get_quack_screensaver_active() {
                        self.controller.runtime.ctx.screensaver.stop();
                        self.controller.mark_ui_dirty();
                    }
                }
                PresenceAction::SnoozeRinging => {
                    names.push("snooze_ringing");
                    let _ = self.core_tx.send(CoreEvent::Ui(UiEvent::Stop));
                }
                PresenceAction::ToggleMediaPause => {
                    names.push("toggle_media_pause");
                    if self.quack_music_active {
                        self.controller
                            .invoke_touch("music.control", json!({ "action": "toggle" }));
                    }
                }
                PresenceAction::SetUltrasonicActive(en) => {
                    names.push("set_ultrasonic_active");
                    if let Some(ref set_fn) = self.presence_ultrasonic_set {
                        set_fn(en);
                    }
                }
                PresenceAction::SetVcnl4200Active(en) => {
                    names.push("set_vcnl4200_active");
                    self.presence_vcnl_active.store(en, Ordering::Release);
                }
            }
        }
        names
    }

    fn sync_presence_ui(
        &mut self,
        screen: &impl Screen,
        settings: &DeviceSettings,
        ctx: PresenceContext,
    ) {
        let snap = self.auto_presence.snapshot();
        let distance_m = snap.distance_m.or(self.qa_distance_override);
        let (glance_label, glance_action) = if snap.approach_ui {
            let timers = self.controller.runtime.ctx.timers.list();
            if ctx.ringing {
                ("Timer ringing".to_string(), "Stop".to_string())
            } else if let Some(first) = timers.first() {
                let label = if timers.len() == 1 {
                    format!("{} · {}", first.label, fmt_mmss(first.remaining_secs()))
                } else {
                    format!(
                        "{} timers · {} left",
                        timers.len(),
                        fmt_mmss(first.remaining_secs())
                    )
                };
                (label, "Timers".to_string())
            } else if self.quack_music_active {
                let np = self.controller.runtime.ctx.music.now_playing();
                let label = if np.artist.is_empty() {
                    np.title
                } else {
                    format!("{} · {}", np.title, np.artist)
                };
                (label, "Home".to_string())
            } else {
                let label = match distance_m {
                    Some(d) => format!("Near · {d:.1} m"),
                    None => "Near".to_string(),
                };
                (label, "Home".to_string())
            }
        } else {
            (String::new(), String::new())
        };

        let vcnl_part = if snap.vcnl_active {
            "VCNL4200 IR · Active"
        } else if settings.presence_auto_wake || settings.presence_wave_gestures {
            "VCNL4200 IR · Ready"
        } else {
            "VCNL4200 IR · Off"
        };
        let ultra_part = if snap.ultrasonic_active {
            let khz = if self.presence_ultrasonic_rate > 0 {
                self.presence_ultrasonic_rate / 1000
            } else {
                48
            };
            format!(" · Ultrasonic {khz} kHz")
        } else if settings.presence_ultrasonic && ctx.qa_silent {
            " · Ultrasonic muted (QA 0 dB)".to_string()
        } else if settings.presence_ultrasonic && ctx.sleep_focus {
            " · Ultrasonic off in Sleep".to_string()
        } else if settings.presence_ultrasonic && ctx.mic_muted {
            " · Ultrasonic paused (Mic off)".to_string()
        } else if settings.presence_ultrasonic {
            " · Ultrasonic paused".to_string()
        } else {
            String::new()
        };

        let view = QuackAutoPresenceView {
            near: snap.approach_ui,
            zone: snap.zone.as_str().to_string(),
            glance_label,
            glance_action,
            auto_wake: settings.presence_auto_wake,
            dark_sleep: settings.presence_dark_sleep,
            wave_gestures: settings.presence_wave_gestures,
            ultrasonic: settings.presence_ultrasonic,
            ultrasonic_pet_pause: settings.presence_ultrasonic_pet_pause,
            empty_sleep_secs: settings.presence_empty_sleep_secs.clamp(30, 3600) as i32,
            sensor_status: format!("{vcnl_part}{ultra_part}"),
        };
        if self.presence_last_view.as_ref() != Some(&view) {
            screen.set_quack_auto_presence(&view);
            self.presence_last_view = Some(view);
        }
    }

    fn poll_presence(&mut self, screen: &impl Screen, phase: crate::core::Phase) {
        let settings = self.controller.runtime.ctx.settings.get();
        let policy = PresencePolicy::from_settings(&settings);
        let ctx = self.presence_context(&settings, phase);
        let mut actions = Vec::new();

        if let Some((seq, lux)) = crate::ui::light::lux()
            && seq != self.last_lux_seq
        {
            self.last_lux_seq = seq;
            actions.extend(
                self.auto_presence
                    .feed(PresenceSignal::AmbientLux(lux), &policy, ctx),
            );
        }
        if let Some((seq, raw)) = crate::ui::light::proximity_raw()
            && seq != self.last_prox_seq
        {
            self.last_prox_seq = seq;
            actions.extend(
                self.auto_presence
                    .feed(PresenceSignal::Vcnl4200Raw(raw), &policy, ctx),
            );
        }
        let act_seq = crate::ui::screen::user_activity_seq();
        if act_seq != self.last_activity_seq {
            self.last_activity_seq = act_seq;
            actions.extend(
                self.auto_presence
                    .feed(PresenceSignal::UserActivity, &policy, ctx),
            );
        }
        if let Some(obs) = self.presence_ultrasonic_obs.as_ref().and_then(|f| f())
            && obs.frames_processed > self.last_ultrasonic_frames
        {
            self.last_ultrasonic_frames = obs.frames_processed;
            actions.extend(self.auto_presence.feed(
                PresenceSignal::Ultrasonic {
                    detected: obs.detected,
                    near: obs.near,
                    distance_m: obs.distance_m,
                    snr_db: obs.peak_snr_db,
                    approaching: obs.approaching,
                },
                &policy,
                ctx,
            ));
        }
        actions.extend(self.auto_presence.tick(&policy, ctx));
        let _ = self.apply_presence_actions(screen, actions);
        let ctx_after = self.presence_context(&settings, phase);
        self.sync_presence_ui(screen, &settings, ctx_after);
        let snap = self.auto_presence.snapshot();
        if snap.zone != self.last_presence_zone {
            let from = self.last_presence_zone;
            self.last_presence_zone = snap.zone;
            let (local_hour, local_minute, local_date) = local_clock_parts();
            let moment_policy = quack_agent::MomentPolicy {
                morning_weather_enabled: settings.morning_weather_enabled,
                morning_weather_start_hour: settings.morning_weather_start_hour,
                morning_weather_end_hour: settings.morning_weather_end_hour,
                morning_weather_dwell_secs: settings.morning_weather_dwell_secs,
                focus_mode_suppresses: matches!(
                    settings.focus_mode,
                    FocusMode::Sleep | FocusMode::DoNotDisturb
                ),
                on_home_screen: screen.get_page() == "home",
                weather_available: self.controller.runtime.ctx.weather.snapshot().is_some(),
            };
            let (_env, newly_triggered) = self.controller.runtime.ctx.events.publish_with_policy(
                quack_agent::QuackEvent::PresenceZoneChanged {
                    from: from.as_str().into(),
                    to: snap.zone.as_str().into(),
                    source: snap.last_source.map(String::from),
                    distance_m: snap.distance_m,
                    local_hour,
                    local_minute,
                    local_date,
                },
                &moment_policy,
                quack_agent::QuackEventBus::now_epoch_ms(),
            );
            if let Some(moment) = newly_triggered
                && moment.app == "weather"
            {
                let _ = self
                    .controller
                    .runtime
                    .ctx
                    .settings
                    .set_active_app("weather");
                self.last_active_app = "weather".into();
                screen.set_page("weather");
                self.sync_weather_ui(screen);
            }
        }
    }

    fn sync_weather_ui(&mut self, screen: &impl Screen) {
        let home_snap = self.controller.runtime.ctx.weather.snapshot();
        let view_snap = self.controller.runtime.ctx.weather.active_view_snapshot();
        let active_moment = self.controller.runtime.ctx.events.active_moment();
        let view = match view_snap.as_ref() {
            Some(snap) => build_quack_weather_view(snap, active_moment.as_ref()),
            None => QuackWeatherView::default(),
        };
        if self.weather_last_view.as_ref() != Some(&view) {
            match home_snap.as_ref() {
                Some(home) => {
                    let rounded = format!("{}°", home.temperature.round() as i64);
                    let cond_label = weather_condition_label(&home.condition);
                    screen.set_weather(Some((&home.condition, cond_label, &rounded)));
                }
                None => {
                    if self
                        .weather_last_view
                        .as_ref()
                        .is_some_and(|prev| prev.ready)
                    {
                        screen.set_weather(None);
                    }
                }
            }
            screen.set_quack_weather(&view);
            self.weather_last_view = Some(view);
        }
    }

    fn project_music(&mut self, screen: &impl Screen) {
        use quack_agent::music::MusicProviderKind;
        let np = self.controller.runtime.ctx.music.now_playing();
        let active = (np.playing || np.paused)
            && !np.title.is_empty()
            && matches!(
                np.provider_kind,
                Some(MusicProviderKind::Spotify | MusicProviderKind::HttpPlugin)
            );
        if !active {
            if self.quack_music_active {
                self.quack_music_active = false;
                self.last_music_key = None;
                self.last_music_cover_url = None;
                self.music_cover = None;
                self.music_cover_rx = None;
                self.music_cover_dirty = false;
                self.last_lyrics_track = None;
                *self.controller.active_lyrics.lock().unwrap() = None;
                screen.set_music(None);
                screen.set_music_cover(None, false);
            }
            return;
        }

        self.quack_music_active = true;
        if let Some(ref mut lyr) = *self.controller.active_lyrics.lock().unwrap() {
            lyr.position_ms = np.position_ms;
        }

        let source = match np
            .active_account_name
            .as_deref()
            .filter(|name| !name.is_empty())
        {
            Some(account) => format!("{} · {account}", np.source_label),
            None => np.source_label.clone(),
        };
        let album = np.album.clone().unwrap_or_default();
        let key = (
            np.title.clone(),
            np.artist.clone(),
            album.clone(),
            source.clone(),
            np.paused,
        );

        let track_key = (np.title.clone(), np.artist.clone());
        if self.last_lyrics_track.as_ref() != Some(&track_key) {
            self.last_lyrics_track = Some(track_key);
            *self.controller.active_lyrics.lock().unwrap() = None;
            let artist = np.artist.clone();
            let title = np.title.clone();
            let initial_pos = np.position_ms;
            let controller = Arc::clone(&self.controller);
            self.controller.tokio_rt.spawn(async move {
                if let Ok(Some(lyrics)) =
                    quack_agent::lyrics::fetch_synced_lyrics(None, &artist, &title).await
                {
                    let cur = controller.runtime.ctx.music.now_playing();
                    if cur.title == title && cur.artist == artist {
                        *controller.active_lyrics.lock().unwrap() = Some(ActiveLyricsState {
                            lyrics,
                            position_ms: cur.position_ms.max(initial_pos),
                        });
                        controller.mark_ui_dirty();
                    }
                }
            });
        }

        if self.last_music_cover_url != np.cover_url {
            self.last_music_cover_url = np.cover_url.clone();
            self.music_cover = None;
            self.music_cover_rx = None;
            self.music_cover_dirty = true;
            if let Some(url) = np.cover_url.clone() {
                let (tx, rx) = tokio::sync::oneshot::channel();
                self.music_cover_rx = Some(rx);
                self.controller.tokio_rt.spawn(async move {
                    let bytes = quack_agent::music::fetch_cover_art_bytes(&url).await;
                    let decoded = match bytes {
                        Some(raw) => tokio::task::spawn_blocking(move || {
                            decode_image_bytes(&raw, Some((320, 320)))
                        })
                        .await
                        .ok()
                        .flatten(),
                        None => None,
                    };
                    let _ = tx.send(decoded);
                });
            }
        }

        if self.last_music_key.as_ref() != Some(&key) || self.music_cover_dirty {
            self.last_music_key = Some(key);
            self.music_cover_dirty = false;
            screen.set_music_layout(2);
            screen.set_music(Some(&MusicView {
                title: np.title,
                artist: np.artist,
                album,
                source,
            }));
            screen.set_music_cover(self.music_cover.clone(), np.paused);
        }
    }

    fn project_cameras(&mut self, screen: &impl Screen, phase: crate::core::Phase) {
        let ctx = &self.controller.runtime.ctx;
        let mut state = ctx.cameras.lock().unwrap();
        screen.set_cameras_available(state.has_cameras());
        if self.camera_wall_open && screen.get_page() != "cameras" && state.is_open() {
            state.close();
        }
        let open = state.is_open();
        if open != self.camera_wall_open {
            self.camera_wall_open = open;
            if open {
                #[cfg(target_os = "linux")]
                screen.set_camera_wall(&crate::cameras::CameraWallView {
                    tiles: Vec::new(),
                    choices: Vec::new(),
                    presets: state.presets().to_vec(),
                    layout: state.layout().slots(),
                    constant_monitor: state.constant_monitor(),
                });
                screen.set_page("cameras");
            } else if screen.get_page() == "cameras" {
                screen.set_page("apps");
            }
        }
        #[cfg(target_os = "linux")]
        {
            if !open {
                self.camera_wall = None;
                return;
            }
            let local_allowed = self.controller.camera.as_ref().is_some_and(|camera| camera.snapshot().capture_allowed());
            let agg = ctx.camera_aggregator.read().unwrap().clone();
            let feed = self.camera_wall.get_or_insert_with(|| crate::cameras::CameraWallFeed::start(
                self.player.clone(), self.controller.tokio_handle(), agg,
            ));
            feed.sync(&state, local_allowed, phase);
            for (id, retry) in self.controller.camera_touch.lock().unwrap().drain() {
                feed.touch(id, retry);
            }
            if let Some(mut view) = feed.take_view() {
                for tile in &mut view.tiles {
                    if !local_allowed && state.cameras().any(|cam| {
                        cam.id == tile.id && cam.source == quack_agent::cameras::CameraSourceKind::LocalDevice
                    }) {
                        tile.frame = None;
                        tile.status = quack_agent::cameras::CameraStatus::ShutterClosed;
                    }
                    state.set_status(&tile.id, tile.status);
                }
                screen.set_camera_wall(&view);
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = phase;
    }

    fn project_home_if_changed(&mut self, screen: &impl Screen) {
        if screen.get_page() != "home-app" {
            let mut active = self.controller.active_home_sheet.lock().unwrap();
            if active.is_some() {
                *active = None;
                drop(active);
                screen.set_home_control_sheet(&HomeControlSheetView::default());
            }
            self.home_projection = None;
            return;
        }
        let ctx = &self.controller.runtime.ctx;
        let projection = HomeProjection {
            version: ctx.home_projection_version(),
            failure: ctx.home_refresh_failed(),
            configured: ctx.home_configured(),
            filter: screen.home_room(),
            roster: self.controller.roster.lock().unwrap().clone(),
            active_sheet: self.controller.active_home_sheet.lock().unwrap().clone(),
        };
        if self.home_projection.as_ref() != Some(&projection) {
            self.controller.project_home(screen);
            self.home_projection = Some(projection);
        }
    }

    fn project_gathering(&mut self, screen: &impl Screen) {
        let settings = self.controller.runtime.ctx.settings.get();
        let config = &self.controller.presence_config;
        let roster = self.controller.roster.lock().unwrap().clone();
        let mood = match settings.focus_mode {
            FocusMode::Sleep => StageMood::Sleep,
            FocusMode::DoNotDisturb => StageMood::Dnd,
            FocusMode::Off => match self.last_state {
                character::State::Listening | character::State::Thinking | character::State::Speaking => StageMood::Voice,
                _ if screen.stage_music_playing() => StageMood::Music,
                _ => StageMood::Idle,
            },
        };
        self.stage_mood = mood;

        let Some(loader) = self.gathering_loader.as_mut() else {
            return;
        };
        let max_members = config.effective_max_members();
        let mut members = roster
            .as_ref()
            .filter(|_| settings.character_visible)
            .map(|roster| {
                let mut selected = roster.gathering_with_options(
                    settings.presence_auto_sync,
                    &settings.custom_family_group,
                    &settings.disabled_characters,
                    max_members,
                );
                // The classic single character handles live voice poses and
                // conversation animations when there is no gathering.
                if selected.is_empty() && mood != StageMood::Voice {
                    selected.extend(roster.installed_member(&settings.active_character_id).cloned());
                }
                if selected.len() == 1 && mood == StageMood::Voice {
                    selected.clear();
                }
                selected
            })
            .unwrap_or_default();
        let order = if settings.character_order.is_empty() { &config.order } else { &settings.character_order };
        let heights: HashMap<_, _> = members.iter().map(|member| {
            (member.slug.clone(), self.controller.stage_height(roster.as_ref(), &settings, &member.slug, member.role))
        }).collect();
        presence::sort_back_to_front(&mut members, order, &heights);
        let pose = mood.pose_state();
        loader.request_with_state(&members, pose, max_members);
        if !loader.all_ready_state(&members, pose, max_members) {
            return;
        }
        members.retain(|member| loader.peek_state(member, pose).is_some());
        let size = screen.window().size();
        let portrait = size.width > 0 && size.height > 0 && size.width < size.height;
        let slots = presence::layout_members_with_heights_in(
            &members,
            portrait,
            pose,
            |member| loader.peek_state(member, pose).map(|sprite| sprite.aspect()),
            |member| heights.get(&member.slug).copied(),
            |member| roster.as_ref().map_or(1.0, |roster| roster.kit_sleep_scale(&member.slug)),
        );
        let mut next = members
            .iter()
            .zip(slots)
            .filter_map(|(member, slot)| {
                let sprite = loader.peek_state(member, pose)?;
                Some(crate::ui::FamilySpriteView {
                    id: member.slug.clone(),
                    name: member.name.clone(),
                    image: sprite.image.clone(),
                    slot,
                    leaving: false,
                })
            })
            .collect::<Vec<_>>();

        if settings.character_visible && matches!(mood, StageMood::Idle | StageMood::Music) {
            let exiting_now = self
                .family_sprites
                .iter()
                .any(|prior| !prior.leaving && !next.iter().any(|sprite| sprite.id == prior.id));
            if exiting_now {
                self.gathering_exit = Some(Instant::now() + Duration::from_millis(320));
            }
            if self
                .gathering_exit
                .is_some_and(|until| Instant::now() < until)
            {
                for prior in &self.family_sprites {
                    if !next.iter().any(|sprite| sprite.id == prior.id) {
                        next.push(crate::ui::FamilySpriteView {
                            leaving: true,
                            ..prior.clone()
                        });
                    }
                }
            }
        }
        if self.stage_pose != pose || self.family_sprites
            .iter()
            .map(|sprite| (&sprite.id, sprite.slot, sprite.leaving))
            .ne(next
                .iter()
                .map(|sprite| (&sprite.id, sprite.slot, sprite.leaving)))
        {
            screen.set_family_stage(&next);
            #[cfg(all(feature = "qa", target_os = "linux", feature = "gpu"))]
            {
                // Record the KMS serial at projection time, before rendering
                // can submit a frame with the newly decoded character.
                use i_slint_backend_linuxkms::quack_qa_frame_cpu as kms;
                self.qa.kms_stage_projection = if let [member] = members.as_slice() {
                    loader.peek_state(member, pose).map(|sprite| {
                        let before_frame = kms::snapshot().submitted_frames;
                        kms::arm_submission_probe();
                        QaKmsStageProjection {
                            id: member.slug.clone(),
                            before_frame,
                            published_at: Instant::now(),
                            decode: sprite.decode_timing,
                        }
                    })
                } else {
                    None
                };
            }
            self.family_sprites = next;
            self.stage_motion_revision = None;
        }
        self.stage_pose = pose;
        self.stage_members = members;
    }

    fn poll_stage_motion(&mut self, screen: &impl Screen) {
        let tapped = screen.take_stage_tap();
        let Some(director) = self.stage_director.as_mut() else {
            return;
        };
        let settings = self.controller.runtime.ctx.settings.get();
        if screen.get_page() != "home" || screen.get_control_open() || !settings.character_visible {
            if self.stage_visible {
                self.stage_visible = false;
                director.clear();
                screen.update_family_motion(&[]);
                self.stage_motion_revision = None;
            }
            return;
        }
        self.stage_visible = true;
        let now = Instant::now();
        let speaker = if self.last_state == character::State::Speaking {
            self.stage_members.iter()
                .find(|member| member.slug == settings.active_character_id)
                .or_else(|| self.stage_members.first())
                .map(|member| member.slug.as_str())
        } else {
            None
        };
        director.set_voice_state(self.last_state);
        director.set_rig_audio_rms(screen.wave_rms());
        director.sync(now, self.stage_mood, &self.stage_members, speaker);
        if let Some(id) = tapped {
            director.tap_member_now(now, &id);
        }
        director.poll(now);
        let revision = director.motion_revision();
        if self.stage_motion_revision == Some(revision) {
            return;
        }
        let sprites = self.stage_members.iter().enumerate().map(|(index, member)| {
            let clip = director.member_motion_image(&member.slug).cloned();
            (member.slug.clone(), director.member_motion(now, member, index), clip)
        }).collect::<Vec<_>>();
        screen.update_family_motion(&sprites);
        self.stage_motion_revision = Some(revision);
    }

    fn project_youtube(&mut self, screen: &impl Screen) {
        let yt = &self.controller.runtime.ctx.youtube;
        let qr_url = screen
            .youtube_link_open()
            .then(|| yt.pairing_qr_url())
            .flatten();
        if self.youtube_qr.as_ref().map(|(url, _)| url) != qr_url.as_ref() {
            self.youtube_qr = qr_url.map(|url| {
                let image = crate::ui::screen::qr_image(&url).unwrap_or_default();
                (url, image)
            });
            match &self.youtube_qr {
                Some((url, image)) => screen.set_youtube_link(url, image.clone()),
                None => screen.set_youtube_link("", Image::default()),
            }
        }
        let playback = yt.playback_state();
        if playback.viewer_url != self.last_youtube_viewer_url {
            self.last_youtube_viewer_url = playback.viewer_url.clone();
            if playback.viewer_url.is_none()
                && let Some(server) = self.controller.dial.lock().unwrap().as_ref()
            {
                server.mark_youtube_stopped();
            }
            // WPE YouTube TV web viewer is retired in favor of native playback; ensure any stale
            // webview instance stays closed.
            crate::ui::webview::request_close_youtube();
        }
    }

    fn prepare_sound(&mut self) {
        let active = self
            .controller
            .runtime()
            .ctx
            .sounds
            .active()
            .filter(|sound| sound.playing);
        let presentation_id = active.as_ref().map(|sound| sound.presentation_id);
        if presentation_id == self.last_sound_presentation_id {
            return;
        }
        self.last_sound_presentation_id = presentation_id;
        if let Some(prev) = self.active_sound_source.take() {
            self.player.stop(prev);
        }
        self.pending_sound = None;
        self.sound_clip_rx = None;
        self.sound_quiet_at = None;

        let Some(active) = active else {
            self.sound_image = None;
            self.sound_image_pending_path = None;
            self.sound_image_rx = None;
            return;
        };
        let (clip_tx, clip_rx) = tokio::sync::oneshot::channel();
        self.sound_clip_rx = Some(clip_rx);
        let already_decoded = self
            .sound_image
            .as_ref()
            .is_some_and(|(path, img)| path == &active.visual_path && img.size().width > 0);
        let already_pending = self
            .sound_image_pending_path
            .as_deref()
            .is_some_and(|p| p == active.visual_path);
        if !already_decoded && !already_pending {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.sound_image_rx = Some(rx);
            self.sound_image_pending_path = Some(active.visual_path.clone());
            let path = active.visual_path.clone();
            self.controller.tokio_handle().spawn_blocking(move || {
                let _ = tx.send(decode_pack_image(Path::new(&path), SOUND_ARTWORK_BOUNDS));
            });
        }
        self.controller.tokio_handle().spawn_blocking(move || {
            let clip = Clip::from_file(Path::new(&active.audio_path))
                .map_err(|err| log::warn!("Sound Pack audio could not be loaded: {err}"))
                .ok();
            let _ = clip_tx.send(clip);
        });
    }

    fn play_sound_when_quiet(&mut self) {
        // A newer Stop or presentation can arrive between projected frames.
        let active = self
            .controller
            .runtime()
            .ctx
            .sounds
            .active()
            .filter(|sound| sound.playing)
            .map(|sound| sound.presentation_id);
        if active != self.last_sound_presentation_id {
            return;
        }
        let boundary = self.controller.voice_sound_boundary.load(Ordering::Acquire);
        let voice_sound = boundary != 0 && Some(boundary) == active;
        if self.controller.is_voice_speaking() && !voice_sound {
            self.sound_quiet_at = None;
            if !self.active_sound_in_voice && let Some(source) = self.active_sound_source.take() {
                self.player.stop(source);
            }
            if boundary != 0 && self.controller.voice_sound_boundary.compare_exchange(
                boundary, 0, Ordering::AcqRel, Ordering::Acquire,
            ).is_ok() {
                let _ = self.core_tx.send(CoreEvent::QuackVoiceResumeListening);
            }
            return;
        }
        if self.sound_image_rx.is_some() || self.sound_clip_rx.is_some() {
            return;
        }
        if self.pending_sound.is_none() {
            if boundary != 0 && self.controller.voice_sound_boundary.compare_exchange(
                boundary, 0, Ordering::AcqRel, Ordering::Acquire,
            ).is_ok() {
                let _ = self.core_tx.send(CoreEvent::QuackVoiceResumeListening);
            }
            return;
        }
        let quiet_at = self.sound_quiet_at.get_or_insert_with(Instant::now);
        if quiet_at.elapsed() >= Duration::from_millis(150)
            && let Some(clip) = self.pending_sound.take()
        {
            if voice_sound && self.controller.voice_sound_boundary.compare_exchange(
                boundary, 0, Ordering::AcqRel, Ordering::Acquire,
            ).is_err() {
                return;
            }
            let source = self.player.play(&clip);
            self.active_sound_source = Some(source);
            self.active_sound_in_voice = voice_sound;
            let _ = self.core_tx.send(CoreEvent::QuackSoundStarted(source));
        }
    }
}

impl Drop for QuackUiDriver {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        drop(self.camera_wall.take());
    }
}

#[derive(PartialEq)]
struct HomeProjection {
    version: (Option<Instant>, u64),
    failure: bool,
    configured: bool,
    filter: String,
    roster: Option<PresenceRoster>,
    active_sheet: Option<String>,
}

fn build_home_device_command_payload(entity_id: &str, action: &str, arg: &str) -> Option<Value> {
    match action {
        "set_hvac_mode" => Some(json!({
            "entity_id": entity_id,
            "action": "set_hvac_mode",
            "hvac_mode": arg,
        })),
        "set_temperature" => {
            let t = arg.trim().parse::<f64>().ok().filter(|v| v.is_finite())?;
            Some(json!({
                "entity_id": entity_id,
                "action": "set_temperature",
                "temperature": t,
            }))
        }
        "set_fan_mode" => Some(json!({
            "entity_id": entity_id,
            "action": "set_fan_mode",
            "fan_mode": arg,
        })),
        "set_swing_mode" => Some(json!({
            "entity_id": entity_id,
            "action": "set_swing_mode",
            "swing_mode": arg,
        })),
        "on_brightness" => {
            let pct = arg.trim().parse::<u64>().ok()?;
            if pct == 0 {
                Some(json!({ "entity_id": entity_id, "action": "off" }))
            } else {
                Some(json!({
                    "entity_id": entity_id,
                    "action": "on",
                    "brightness_pct": pct.min(100),
                }))
            }
        }
        "on_kelvin" => {
            let k = arg.trim().parse::<u64>().ok()?;
            Some(json!({
                "entity_id": entity_id,
                "action": "on",
                "color_temp_kelvin": k,
            }))
        }
        "on_rgb" => {
            let mut parts = arg.split(',').map(|s| s.trim().parse::<u8>().ok());
            let r = parts.next()??;
            let g = parts.next()??;
            let b = parts.next()??;
            if parts.next().is_some() {
                return None;
            }
            Some(json!({
                "entity_id": entity_id,
                "action": "on",
                "rgb_color": [r, g, b],
            }))
        }
        "set_percentage" => {
            let pct = arg.trim().parse::<u64>().ok()?;
            if pct == 0 {
                Some(json!({ "entity_id": entity_id, "action": "off" }))
            } else {
                Some(json!({
                    "entity_id": entity_id,
                    "action": "set_percentage",
                    "percentage": pct.min(100),
                }))
            }
        }
        "set_position" => {
            let pos = arg.trim().parse::<u64>().ok()?;
            Some(json!({
                "entity_id": entity_id,
                "action": "set_position",
                "position": pos.min(100),
            }))
        }
        "open" | "stop" | "close" | "on" | "off" | "toggle" => Some(json!({
            "entity_id": entity_id,
            "action": action,
        })),
        _ => None,
    }
}

fn string_array_attr(attrs: &Value, key: &str) -> Vec<String> {
    attrs
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn format_hvac_action_label(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => String::new(),
        "cooling" => "Cooling".into(),
        "heating" => "Heating".into(),
        "idle" => "Idle".into(),
        "off" => "Off".into(),
        "drying" => "Drying".into(),
        "fan" => "Fan".into(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        }
    }
}

fn build_home_control_sheet(ent: &quack_agent::state::HomeEntity) -> HomeControlSheetView {
    let attrs = &ent.attributes;
    let room = attrs
        .get("area_name")
        .and_then(Value::as_str)
        .or_else(|| attrs.get("room").and_then(Value::as_str))
        .unwrap_or("")
        .to_owned();
    let state_lower = ent.state.to_ascii_lowercase();
    let is_on = matches!(
        state_lower.as_str(),
        "on" | "open" | "playing" | "heat" | "cool" | "heat_cool" | "auto" | "dry" | "fan_only" | "locked"
    );
    let available = !matches!(state_lower.as_str(), "unavailable" | "unknown");

    let current_temp = attrs
        .get("current_temperature")
        .and_then(Value::as_f64)
        .filter(|t| t.is_finite())
        .map(|t| {
            let tenths = (t * 10.0).round() as i64;
            if tenths % 10 == 0 {
                format!("{}°", tenths / 10)
            } else {
                format!("{:.1}°", tenths as f64 / 10.0)
            }
        })
        .unwrap_or_default();

    let target_temp = attrs
        .get("temperature")
        .and_then(Value::as_f64)
        .or_else(|| attrs.get("current_temperature").and_then(Value::as_f64))
        .filter(|t| t.is_finite())
        .unwrap_or(22.0) as f32;
    let min_temp = attrs
        .get("min_temp")
        .and_then(Value::as_f64)
        .filter(|t| t.is_finite())
        .unwrap_or(16.0) as f32;
    let max_temp = attrs
        .get("max_temp")
        .and_then(Value::as_f64)
        .filter(|t| t.is_finite())
        .unwrap_or(30.0) as f32;
    let temp_step = attrs
        .get("target_temp_step")
        .and_then(Value::as_f64)
        .filter(|t| t.is_finite() && *t > 0.0)
        .unwrap_or(0.5) as f32;

    let hvac_action = attrs
        .get("hvac_action")
        .and_then(Value::as_str)
        .map(format_hvac_action_label)
        .unwrap_or_default();
    let fan_mode = attrs
        .get("fan_mode")
        .and_then(Value::as_str)
        .or_else(|| attrs.get("preset_mode").and_then(Value::as_str))
        .unwrap_or("")
        .to_owned();
    let swing_mode = attrs
        .get("swing_mode")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let level = match ent.domain.as_str() {
        "light" => attrs
            .get("brightness_pct")
            .and_then(Value::as_u64)
            .or_else(|| {
                attrs
                    .get("brightness")
                    .and_then(Value::as_u64)
                    .map(|b| (b.min(255) * 100 + 127) / 255)
            })
            .unwrap_or(if is_on { 100 } else { 0 })
            .min(100) as i32,
        "fan" => attrs
            .get("percentage")
            .and_then(Value::as_u64)
            .unwrap_or(if is_on { 50 } else { 0 })
            .min(100) as i32,
        "cover" => attrs
            .get("current_position")
            .and_then(Value::as_u64)
            .unwrap_or(if is_on { 100 } else { 0 })
            .min(100) as i32,
        _ => 0,
    };

    let color_modes = string_array_attr(attrs, "supported_color_modes");
    let supports_color_temp = color_modes.iter().any(|m| m == "color_temp")
        || attrs.get("color_temp_kelvin").is_some()
        || attrs.get("min_color_temp_kelvin").is_some();
    let color_temp_kelvin = attrs
        .get("color_temp_kelvin")
        .and_then(Value::as_i64)
        .unwrap_or(0) as i32;
    let min_kelvin = attrs
        .get("min_color_temp_kelvin")
        .and_then(Value::as_i64)
        .unwrap_or(2000) as i32;
    let max_kelvin = attrs
        .get("max_color_temp_kelvin")
        .and_then(Value::as_i64)
        .unwrap_or(6500) as i32;
    let supports_rgb = color_modes
        .iter()
        .any(|m| matches!(m.as_str(), "rgb" | "rgbw" | "rgbww" | "hs" | "xy"))
        || attrs.get("rgb_color").is_some();
    let supports_position = ent.domain == "cover"
        && (attrs.get("current_position").is_some()
            || attrs
                .get("supported_features")
                .and_then(Value::as_u64)
                .is_some_and(|f| (f & 4) != 0));
    let percentage_step = attrs
        .get("percentage_step")
        .and_then(Value::as_f64)
        .filter(|s| s.is_finite() && *s > 0.0)
        .map(|s| s.round() as i32)
        .unwrap_or(25);

    let hvac_modes = string_array_attr(attrs, "hvac_modes");
    let fan_modes = if ent.domain == "fan" {
        let presets = string_array_attr(attrs, "preset_modes");
        if presets.is_empty() {
            string_array_attr(attrs, "fan_modes")
        } else {
            presets
        }
    } else {
        string_array_attr(attrs, "fan_modes")
    };
    let swing_modes = string_array_attr(attrs, "swing_modes");

    HomeControlSheetView {
        open: true,
        id: ent.entity_id.clone(),
        name: ent.friendly_name.clone(),
        room,
        kind: ent.domain.clone(),
        on: is_on,
        available,
        hvac_mode: if ent.domain == "climate" { state_lower } else { String::new() },
        hvac_action,
        current_temp,
        target_temp,
        min_temp,
        max_temp,
        temp_step,
        fan_mode,
        swing_mode,
        level,
        supports_color_temp,
        color_temp_kelvin,
        min_kelvin,
        max_kelvin,
        supports_rgb,
        supports_position,
        percentage_step,
        hvac_modes,
        fan_modes,
        swing_modes,
    }
}

struct LibraryAssets {
    characters: bool,
    character_packs: Option<Vec<crate::ui::character_switch::CharacterPackMeta>>,
    thumbnails: Vec<(String, DecodedRgba)>,
}

struct ThumbPrewarmResult {
    char_thumbnails: Vec<(String, DecodedRgba)>,
    sound_thumbnails: Vec<(String, DecodedRgba)>,
    sound_revision: u64,
}

fn decode_character_thumbnails(
    packs: &[CharacterPackMeta],
    cached: &std::collections::HashSet<String>,
    presence_cfg: &PresenceConfig,
) -> Vec<(String, DecodedRgba)> {
    packs
        .iter()
        .filter(|pack| !cached.contains(&pack.id))
        .filter_map(|pack| {
            let scale = presence_cfg.role_for_kit(&pack.id).card_portrait_scale();
            crate::ui::character_switch::decode_portrait_thumbnail_scaled(pack, 220, 260, scale)
                .ok()
                .map(|image| (pack.id.clone(), image))
        })
        .collect()
}

fn decode_sound_thumbnails(
    packs: Vec<SoundPackEntry>,
    packs_dir: &Path,
    cached: &std::collections::HashSet<String>,
) -> Vec<(String, DecodedRgba)> {
    packs
        .into_iter()
        .filter(|pack| !cached.contains(&pack.id))
        .filter_map(|pack| {
            let dir = packs_dir.join(&pack.id);
            let image = [
                dir.join("thumb.webp"),
                dir.join("thumb.png"),
                dir.join("thumb.jpg"),
                PathBuf::from(pack.visual_path),
            ]
            .iter()
            .find_map(|path| decode_pack_image(path, (300, 188)))?;
            Some((pack.id, image))
        })
        .collect()
}

fn is_sound_library_page(page: &str) -> bool {
    matches!(page, "sounds-library" | "quack-sounds")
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
        "play" | "quack-play" => Some("play"),
        "photos" => Some("home"),
        "timers" => Some("timers"),
        "settings" | "quack-settings" => Some("quack-settings"),
        "wake-words" | "wake_words" | "wakewords" => Some("wake-words"),
        "weather" => Some("weather"),
        _ => None,
    }
}

fn local_clock_parts() -> (u8, u8, String) {
    // SAFETY: time(NULL) and localtime_r only write into the zeroed stack `tm`.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        let hour = tm.tm_hour.clamp(0, 23) as u8;
        let minute = tm.tm_min.clamp(0, 59) as u8;
        let date = format!(
            "{:04}-{:02}-{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday
        );
        (hour, minute, date)
    }
}

fn weather_condition_label(condition: &str) -> &'static str {
    match condition.trim() {
        "sunny" => "Sunny",
        "clear-night" => "Clear night",
        "partlycloudy" => "Partly cloudy",
        "cloudy" => "Cloudy",
        "rainy" => "Rainy",
        "pouring" => "Heavy rain",
        "snowy" => "Snowy",
        "snowy-rainy" => "Sleet",
        "fog" => "Foggy",
        "hail" => "Hail",
        "lightning" | "lightning-rainy" => "Thunderstorms",
        "windy" | "windy-variant" => "Windy",
        _ => "Fair",
    }
}

fn weather_day_label(idx: usize, date: &str) -> String {
    if idx == 0 {
        return "Today".to_string();
    }
    if idx == 1 {
        return "Tomorrow".to_string();
    }
    let Some(ymd) = date.get(..10) else {
        return date.to_string();
    };
    let mut parts = ymd.split('-');
    let (Some(y), Some(m), Some(d)) = (
        parts.next().and_then(|s| s.parse::<i64>().ok()),
        parts.next().and_then(|s| s.parse::<i64>().ok()),
        parts.next().and_then(|s| s.parse::<i64>().ok()),
    ) else {
        return date.to_string();
    };
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return date.to_string();
    }
    // Howard Hinnant civil-from-days / days-from-civil; 1970-01-01 was Thursday (4).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    WEEKDAYS[(days + 4).rem_euclid(7) as usize].to_string()
}

fn build_quack_weather_view(
    snap: &quack_agent::WeatherSnapshot,
    active_moment: Option<&quack_agent::AmbientMoment>,
) -> QuackWeatherView {
    let ambient_moment = active_moment.is_some_and(|m| m.app == "weather" && !m.engaged);
    let condition_label = weather_condition_label(&snap.condition).to_string();
    let temperature = format!("{}°", snap.temperature.round() as i64);
    let high_low = match snap.daily.first() {
        Some(today) => format!(
            "H: {}°  L: {}°",
            today.high.round() as i64,
            today.low.round() as i64
        ),
        None => String::new(),
    };
    let summary = if snap.summary.trim().is_empty() {
        snap.build_summary()
    } else {
        snap.summary.clone()
    };
    let feels_like = snap
        .feels_like
        .map_or_else(|| "—".to_string(), |f| format!("{}°", f.round() as i64));
    let humidity = snap
        .humidity
        .map_or_else(|| "—".to_string(), |h| format!("{h}%"));
    let wind = snap.wind_speed.map_or_else(
        || "—".to_string(),
        |w| format!("{} {}", w.round() as i64, snap.wind_unit),
    );
    let sun_time = if snap.is_day {
        snap.sunset.as_deref().or(snap.sunrise.as_deref())
    } else {
        snap.sunrise.as_deref().or(snap.sunset.as_deref())
    };
    let uv_sun = match (snap.uv_index, sun_time) {
        (Some(uv), Some(t)) => format!("UV {} · {t}", uv.round() as i64),
        (Some(uv), None) => format!("UV {}", uv.round() as i64),
        (None, Some(t)) => t.to_string(),
        (None, None) => "—".to_string(),
    };
    let ambient_hint = if ambient_moment {
        "Good morning · Tap to explore".to_string()
    } else {
        String::new()
    };

    let hourly = snap
        .hourly
        .iter()
        .take(12)
        .map(|h| QuackWeatherHourView {
            time: h.time_label.clone(),
            kind: h.condition.clone(),
            temp: format!("{}°", h.temperature.round() as i64),
            precip: h
                .precipitation_probability
                .filter(|&p| p >= 20)
                .map_or_else(String::new, |p| format!("{p}%")),
        })
        .collect();

    let daily_slice: Vec<&quack_agent::DailyForecast> = snap.daily.iter().take(7).collect();
    let week_min = daily_slice
        .iter()
        .map(|d| d.low)
        .fold(f64::INFINITY, f64::min);
    let week_max = daily_slice
        .iter()
        .map(|d| d.high)
        .fold(f64::NEG_INFINITY, f64::max);
    let span = if week_min.is_finite() && week_max.is_finite() {
        (week_max - week_min).max(1.0)
    } else {
        1.0
    };
    let daily = daily_slice
        .iter()
        .enumerate()
        .map(|(idx, d)| {
            let low_frac = if week_min.is_finite() {
                ((d.low - week_min) / span).clamp(0.0, 1.0) as f32
            } else {
                0.0
            };
            let high_frac = if week_min.is_finite() {
                (((d.high - week_min) / span) as f32).clamp(low_frac, 1.0)
            } else {
                1.0
            };
            let show_current_dot = idx == 0 && week_min.is_finite();
            let current_frac = if show_current_dot {
                ((snap.temperature - week_min) / span).clamp(0.0, 1.0) as f32
            } else {
                0.0
            };
            QuackWeatherDayView {
                day: weather_day_label(idx, &d.date),
                kind: d.condition.clone(),
                precip: d
                    .precipitation_probability
                    .filter(|&p| p >= 20)
                    .map_or_else(String::new, |p| format!("{p}%")),
                low: format!("{}°", d.low.round() as i64),
                high: format!("{}°", d.high.round() as i64),
                low_frac,
                high_frac,
                show_current_dot,
                current_frac,
            }
        })
        .collect();

    QuackWeatherView {
        ready: true,
        ambient_moment,
        location: snap.location.clone(),
        condition_kind: snap.condition.clone(),
        condition_label,
        is_day: snap.is_day,
        temperature,
        high_low,
        summary,
        feels_like,
        humidity,
        wind,
        uv_sun,
        ambient_hint,
        hourly,
        daily,
    }
}

/// Pluggable backend connecting `quack-agent` `wake.*` tools to `home-companion`.
struct QuackWakeBackend {
    state_dir: PathBuf,
    character_dir: PathBuf,
    configured_wake_model: String,
    wake_cfg: QuackWakeCfg,
    wake_models: Arc<Mutex<Vec<crate::wake_models::WakeWordModelInfo>>>,
    wake_enroll: Arc<Mutex<Option<Arc<WakeEnrollController>>>>,
    runtime: Arc<QuackRuntime>,
    ui_dirty: UiDirtyWake,
}

impl quack_agent::state::WakeToolBackend for QuackWakeBackend {
    fn list_models(&self, active_ids: &[String]) -> Vec<quack_agent::state::WakeModelSummary> {
        let discovered = crate::wake_models::discover_wake_models_with_config(
            &self.state_dir,
            &self.character_dir,
            &self.configured_wake_model,
            &self.wake_cfg,
        );
        let settings = self.runtime.ctx.settings.get();
        let resolved = crate::wake_models::resolve_active_wake_models(
            &discovered,
            if active_ids.is_empty() {
                settings.active_wake_words.as_slice()
            } else {
                active_ids
            },
            settings.wake_word.as_deref(),
            &self.wake_cfg.active,
            &self.configured_wake_model,
            self.wake_cfg.max_active,
        );
        let active_set: std::collections::HashSet<&str> =
            resolved.iter().map(|m| m.id.as_str()).collect();
        *self.wake_models.lock().unwrap() = discovered.clone();
        discovered
            .iter()
            .map(|m| m.to_agent_summary(active_set.contains(m.id.as_str())))
            .collect()
    }

    fn enroll_start(
        &self,
        phrase: Option<String>,
        language_hint: Option<String>,
        append_to_id: Option<String>,
    ) -> Result<quack_agent::state::WakeEnrollSnapshot, String> {
        let Some(enroll) = self.wake_enroll.lock().unwrap().clone() else {
            return Err("on-device microphone enrollment is not attached in this mode".into());
        };
        let langs = self.runtime.ctx.locale().spoken_languages;
        if let Some(target_id) = append_to_id.filter(|s| !s.trim().is_empty()) {
            let model = self
                .wake_models
                .lock()
                .unwrap()
                .iter()
                .find(|m| m.id.eq_ignore_ascii_case(&target_id))
                .cloned()
                .ok_or_else(|| format!("wake word '{target_id}' not found"))?;
            enroll.open_add_voice(langs, model.to_wake_meta());
        } else {
            enroll.open(langs, phrase, language_hint);
        }
        std::thread::sleep(Duration::from_millis(30));
        self.ui_dirty.mark();
        Ok(enroll.snapshot().to_agent_snapshot())
    }

    fn enroll_status(&self) -> quack_agent::state::WakeEnrollSnapshot {
        self.wake_enroll
            .lock()
            .unwrap()
            .as_ref()
            .map(|e| e.snapshot().to_agent_snapshot())
            .unwrap_or_default()
    }

    fn enroll_cancel(&self) -> quack_agent::state::WakeEnrollSnapshot {
        if let Some(enroll) = self.wake_enroll.lock().unwrap().as_ref() {
            enroll.cancel();
            std::thread::sleep(Duration::from_millis(30));
            self.ui_dirty.mark();
            return enroll.snapshot().to_agent_snapshot();
        }
        Default::default()
    }

    fn delete_model(&self, id: &str) -> Result<bool, String> {
        let needle = id.trim().to_ascii_lowercase();
        let existing = self
            .wake_models
            .lock()
            .unwrap()
            .iter()
            .find(|m| m.id == needle)
            .cloned();
        let Some(model) = existing else {
            return Ok(false);
        };
        if model.read_only {
            return Err(format!(
                "built-in wake word '{}' cannot be deleted; toggle it off instead",
                model.phrase
            ));
        }
        let removed = wakeword::delete_user_wakeword(&self.state_dir.join("wakewords"), &model.id)?;
        let discovered = crate::wake_models::discover_wake_models_with_config(
            &self.state_dir,
            &self.character_dir,
            &self.configured_wake_model,
            &self.wake_cfg,
        );
        *self.wake_models.lock().unwrap() = discovered;
        // Also prune deleted id from persisted active_wake_words if present.
        let cur = self.runtime.ctx.settings.get();
        if cur.active_wake_words.iter().any(|x| x == &needle) {
            let next: Vec<String> = cur
                .active_wake_words
                .into_iter()
                .filter(|x| x != &needle)
                .collect();
            let _ = self.runtime.ctx.settings.patch(SettingsPatch {
                active_wake_words: Some(next),
                ..Default::default()
            });
        }
        self.ui_dirty.mark();
        Ok(removed)
    }
}

fn resolve_packs_dir(cfg: &Config) -> PathBuf {
    if !cfg.quack.packs_dir.trim().is_empty() {
        return PathBuf::from(&cfg.quack.packs_dir);
    }
    cfg.state_dir().join("packs")
}

async fn drain_voice_audio(
    stream: &Mutex<Option<Arc<Stream>>>,
    player: &Player,
    cancel: &AtomicBool,
) {
    let taken = stream.lock().unwrap().take();
    if let Some(stream) = taken {
        stream.finish();
        let deadline = Instant::now() + stream.queued() + Duration::from_secs(2);
        while player.is_active(stream.id()) {
            if cancel.load(Ordering::Acquire) || Instant::now() >= deadline {
                stream.abort();
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

fn discover_local_sound_packs(packs_dir: &Path, runtime: &QuackRuntime) {
    if let Err(err) = runtime
        .ctx
        .pack_index
        .sync_disk_packs(packs_dir, &runtime.ctx.sounds)
    {
        log::warn!("quack: sync_disk_packs {}: {err}", packs_dir.display());
    }
}

impl Drop for QuackApplianceController {
    fn drop(&mut self) {
        self.stop_mcp_http();
        if let Some(handle) = self.family_link_sync_task.lock().unwrap().take() {
            handle.abort();
        }
        self.spotify.lock().unwrap().take();
    }
}

#[cfg(feature = "qa")]
fn qa_wait_duration(args: &Value) -> Duration {
    Duration::from_millis(args["timeout_ms"].as_u64().unwrap_or(3_500).clamp(50, 12_000))
}

#[cfg(feature = "qa")]
fn qa_reply_timeout(name: &str, args: &Value) -> Duration {
    // Allow the UI to receive work and publish a result after the command's own deadline.
    let dispatch = Duration::from_secs(2);
    match name {
        "qa.wait_for" => qa_wait_duration(args) + dispatch,
        "qa.record" if args["action"] == "stop" => Duration::from_secs(29),
        "qa.screenshot" => Duration::from_secs(10),
        "qa.audio_tap" if args["action"] == "save_wav" => Duration::from_secs(10),
        // Evdev can hold for 3 seconds and settle for 2 seconds.
        "qa.act" if args["action"] != "key" => Duration::from_secs(5) + dispatch,
        "qa.voice_turn" => Duration::from_secs(5) + dispatch,
        "qa.weather" | "qa.events" => dispatch,
        _ => dispatch,
    }
}

fn settings_changed_only_volume(previous: &DeviceSettings, next: &DeviceSettings) -> bool {
    let mut with_next_volume = previous.clone();
    with_next_volume.revision = next.revision;
    with_next_volume.volume = next.volume;
    with_next_volume == *next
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

fn discover_home_adapter(cfg: &Config) -> Result<Option<Arc<dyn HomeAdapter>>, String> {
    let auth = Arc::new(cfg.ha_auth());
    let linked = crate::ha::auth::load(auth.auth_file()).map_err(|err| err.to_string())?;
    let url = if cfg.home_assistant.url.trim().is_empty() {
        linked
            .as_ref()
            .map(|tokens| tokens.hass_url.as_str())
            .unwrap_or("")
    } else {
        cfg.home_assistant.url.trim()
    };
    if url.is_empty() {
        return Ok(None);
    }
    let env_token = std::env::var("QUACK_HA_TOKEN")
        .ok()
        .filter(|token| !token.trim().is_empty());
    if !auth.has_token() && env_token.is_none() {
        return Ok(None);
    }
    let provider_auth = Arc::clone(&auth);
    let adapter = HttpHomeAssistantAdapter::with_token_provider_and_refresher(
        url,
        Arc::new(move || {
            if !provider_auth.is_linked()
                && let Some(token) = &env_token
            {
                return Ok(token.clone());
            }
            provider_auth.access_token().map_err(|err| err.to_string())
        }),
        Some(Arc::new(move || {
            auth.force_refresh().map_err(|err| err.to_string())
        })),
        None,
    )?;
    Ok(Some(Arc::new(adapter)))
}

fn discover_ha_camera_auth(cfg: &Config) -> Option<quack_agent::cameras::HaCameraAuth> {
    let auth = Arc::new(cfg.ha_auth());
    let linked = crate::ha::auth::load(auth.auth_file()).ok().flatten();
    let url = if cfg.home_assistant.url.trim().is_empty() {
        linked
            .as_ref()
            .map(|tokens| tokens.hass_url.as_str())
            .unwrap_or("")
    } else {
        cfg.home_assistant.url.trim()
    };
    if url.is_empty() {
        return None;
    }
    let env_token = std::env::var("QUACK_HA_TOKEN")
        .ok()
        .filter(|token| !token.trim().is_empty());
    if !auth.has_token() && env_token.is_none() {
        return None;
    }
    let provider_auth = Arc::clone(&auth);
    Some(quack_agent::cameras::HaCameraAuth {
        base_url: url.to_string(),
        token_provider: Arc::new(move || {
            if !provider_auth.is_linked()
                && let Some(token) = &env_token
            {
                return Ok(token.clone());
            }
            provider_auth.access_token().map_err(|err| err.to_string())
        }),
        token_refresher: Some(Arc::new(move || {
            auth.force_refresh().map_err(|err| err.to_string())
        })),
    })
}

fn discover_ha_weather_credentials(cfg: &Config) -> (Option<String>, Option<String>) {
    let auth = cfg.ha_auth();
    let linked = crate::ha::auth::load(auth.auth_file()).ok().flatten();
    let url = if cfg.home_assistant.url.trim().is_empty() {
        linked
            .as_ref()
            .map(|tokens| tokens.hass_url.trim().to_string())
            .filter(|u| !u.is_empty())
    } else {
        Some(cfg.home_assistant.url.trim().to_string())
    };
    let Some(ha_url) = url else {
        return (None, None);
    };
    let env_token = std::env::var("QUACK_HA_TOKEN")
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    if !auth.has_token() && env_token.is_none() {
        return (Some(ha_url), None);
    }
    let token = if !auth.is_linked() {
        env_token.or_else(|| auth.access_token().ok())
    } else {
        auth.access_token().ok().or(env_token)
    };
    let ha_token = token.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
    (Some(ha_url), ha_token)
}

fn build_runtime_config(cfg: &Config, characters_dir: &Path) -> Result<QuackRuntimeConfig, String> {
    let data_dir = cfg.state_dir();
    let mut rt_cfg = QuackRuntimeConfig::new(data_dir);
    rt_cfg.characters_dir = Some(characters_dir.to_path_buf());
    rt_cfg.locale = cfg.quack.locale.to_agent_locale();
    rt_cfg.packs_dir = Some(resolve_packs_dir(cfg));
    rt_cfg.strict_disk_packs = true;
    rt_cfg.cameras_config = cfg.quack.cameras.clone();
    rt_cfg.music_config = cfg.quack.music.clone();
    rt_cfg.weather = cfg.quack.weather.clone();
    rt_cfg.screensaver_config = cfg.quack.screensaver.clone();
    rt_cfg.screensaver_cache_dir = Some(cfg.state_dir().join("photos-cache"));
    rt_cfg.screensaver_demo_fixtures = std::env::var_os("HOME_COMPANION_QA_FIXTURES").is_some();
    let decisions = quack_agent::decisions::DecisionSelector::from_config(&cfg.quack.decisions)
        .map(Arc::new);
    rt_cfg.visual_provider = Some(Arc::new(
        ChainedVisualProvider::from_env()?.with_decisions(decisions.clone()),
    ));
    rt_cfg.audio_provider = Some(Arc::new(
        ChainedAudioProvider::from_env()?.with_decisions(decisions.clone()),
    ));
    rt_cfg.decisions = decisions;
    rt_cfg.system2_config = cfg.quack.system2.clone();
    rt_cfg.canvas_dir = Some(cfg.state_dir().join("canvas"));
    rt_cfg.archive_dir =
        (!cfg.quack.archive_dir.trim().is_empty()).then(|| PathBuf::from(&cfg.quack.archive_dir));

    if !cfg.quack.ha_allowed_entities.is_empty() {
        rt_cfg.safety.allowed_ha_entities = cfg.quack.ha_allowed_entities.iter().cloned().collect();
    }
    rt_cfg.unit_name = Some(if !cfg.quack.companion_name.trim().is_empty() {
        cfg.quack.companion_name.clone()
    } else {
        "Quack".to_string()
    });
    rt_cfg.allow_loopback_link_http =
        cfg!(feature = "qa") || std::env::var_os("HOME_COMPANION_QA_FIXTURES").is_some();

    // Optional read-only iCal Calendar service (hidden cleanly when URL is empty).
    if !cfg.quack.calendar_ics_url.trim().is_empty() {
        let cal = CalendarService::from_feed_url(&cfg.quack.calendar_ics_url, None)?;
        rt_cfg.calendar_service = Some(Arc::new(cal));
    }

    // YouTube TV viewer backend (`wpe_tv` | `cattube` | `mpv_ytdlp`).
    let viewer_backend = match cfg
        .quack
        .youtube_viewer
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "cattube" => YouTubeViewerBackend::CatTube,
        "mpv_ytdlp" => YouTubeViewerBackend::MpvYtDlp,
        _ => YouTubeViewerBackend::WpeTv,
    };
    let device_flow = std::env::var("QUACK_YOUTUBE_CLIENT_ID")
        .ok()
        .filter(|id| !id.trim().is_empty())
        .map(|id| {
            YouTubeDeviceFlowConfig::google_default(
                id,
                std::env::var("QUACK_YOUTUBE_CLIENT_SECRET").ok(),
            )
        });
    let yt = YouTubeService::with_backend(
        Arc::new(FixtureYouTubeProvider::default()),
        viewer_backend,
        device_flow,
    )?;
    rt_cfg.youtube_service = Some(Arc::new(yt));

    Ok(rt_cfg)
}

fn clock_face_to_ui(face: ClockFace) -> &'static str {
    match face {
        ClockFace::Flip => "flip",
        ClockFace::MintLight => "minimal",
        ClockFace::Analog => "analog",
        ClockFace::Night => "night",
    }
}

/// Automatically choose a crisp semantic icon for a Home Assistant scene pill from its `mdi:*`
/// attribute (falling back to generic keywords in the scene's friendly name).
fn scene_icon_kind(mdi_icon: Option<&str>, name: &str) -> &'static str {
    let hay = format!(
        "{} {}",
        mdi_icon.unwrap_or("").to_ascii_lowercase(),
        name.to_ascii_lowercase()
    );
    if ["movie", "cinema", "television", "tv", "video", "watch"]
        .iter()
        .any(|k| hay.contains(k))
    {
        "tv"
    } else if ["night", "sleep", "bed", "moon", "dusk", "sunset", "evening", "goodnight"]
        .iter()
        .any(|k| hay.contains(k))
    {
        "moon"
    } else if ["morning", "wake", "sun", "day", "bright", "sunrise"]
        .iter()
        .any(|k| hay.contains(k))
    {
        "sun"
    } else if ["light", "lamp", "bulb", "dim", "reading", "dinner"]
        .iter()
        .any(|k| hay.contains(k))
    {
        "bulb"
    } else if ["ac", "air", "cool", "heat", "warm", "boiler", "climate", "temp", "fan", "thermostat", "snowflake", "fire"]
        .iter()
        .any(|k| hay.contains(k))
    {
        "climate"
    } else if ["blind", "shade", "curtain", "shutter"]
        .iter()
        .any(|k| hay.contains(k))
    {
        "blinds"
    } else if ["timer", "minute", "clock", "schedule"]
        .iter()
        .any(|k| hay.contains(k))
    {
        "clock"
    } else if ["music", "relax", "party", "audio", "jazz"]
        .iter()
        .any(|k| hay.contains(k))
    {
        "music"
    } else if ["off", "away", "leave", "power", "plug"]
        .iter()
        .any(|k| hay.contains(k))
    {
        "plug"
    } else {
        "sparkle"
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

fn remove_model_confirmation(arguments: &mut Value) {
    // A model-generated tool argument cannot attest to the user's confirmation.
    if let Some(params) = arguments.as_object_mut() {
        params.remove("confirmed");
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

// The two supported stances share a 1280px physical edge. Keep enough artwork
// for it without retaining the source-sized RGBA in Slint and the GPU.
const SOUND_ARTWORK_BOUNDS: (u32, u32) = (1280, 1280);
const MAX_DECODE_IMAGE_DIM: u32 = 12_000;
const MAX_DECODE_IMAGE_PIXELS: u64 = 64_000_000;
const MAX_PACK_IMAGE_FILE_BYTES: u64 = 32 * 1024 * 1024;

fn image_dimensions_allowed(width: u32, height: u32) -> bool {
    width > 0
        && height > 0
        && width <= MAX_DECODE_IMAGE_DIM
        && height <= MAX_DECODE_IMAGE_DIM
        && u64::from(width) * u64::from(height) <= MAX_DECODE_IMAGE_PIXELS
}

fn decode_pack_image(path: &Path, (width, height): (u32, u32)) -> Option<DecodedRgba> {
    use std::io::Read as _;

    let file = std::fs::File::open(path).ok()?;
    let capacity = match file.metadata() {
        Ok(meta) => {
            if meta.len() > MAX_PACK_IMAGE_FILE_BYTES {
                log::warn!(
                    "rejecting oversized pack image {} ({} bytes > {} bytes)",
                    path.display(),
                    meta.len(),
                    MAX_PACK_IMAGE_FILE_BYTES
                );
                return None;
            }
            meta.len() as usize
        }
        Err(_) => 0,
    };
    let mut bytes = Vec::with_capacity(capacity);
    file.take(MAX_PACK_IMAGE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_PACK_IMAGE_FILE_BYTES {
        log::warn!(
            "rejecting oversized pack image {} (> {} bytes)",
            path.display(),
            MAX_PACK_IMAGE_FILE_BYTES
        );
        return None;
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format()
        .ok()?;
    if reader.format().is_none()
        && let Ok(fmt) = image::ImageFormat::from_path(path)
    {
        reader.set_format(fmt);
    }
    let format = reader.format()?;
    let (img_w, img_h) = reader.into_dimensions().ok()?;
    if !image_dimensions_allowed(img_w, img_h) {
        log::warn!(
            "rejecting oversized or empty pack image {} ({img_w}x{img_h})",
            path.display()
        );
        return None;
    }
    let mut decoder = image::ImageReader::new(std::io::Cursor::new(&bytes));
    decoder.set_format(format);
    let image = decoder.decode().ok()?;
    let rgba = if image.width() > width || image.height() > height {
        image.thumbnail(width, height).into_rgba8()
    } else {
        image.into_rgba8()
    };
    let (width, height) = rgba.dimensions();
    Some(DecodedRgba {
        width,
        height,
        pixels: rgba.into_raw(),
    })
}

fn decode_image_bytes(bytes: &[u8], bounds: Option<(u32, u32)>) -> Option<DecodedRgba> {
    let (img_w, img_h) = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()?;
    if !image_dimensions_allowed(img_w, img_h) {
        log::warn!("rejecting oversized or empty image bytes ({img_w}x{img_h})");
        return None;
    }
    let image = image::load_from_memory(bytes).ok()?;
    let rgba = match bounds {
        Some((width, height)) => image.thumbnail(width, height).to_rgba8(),
        None => image.into_rgba8(),
    };
    let (width, height) = rgba.dimensions();
    Some(DecodedRgba {
        width,
        height,
        pixels: rgba.into_raw(),
    })
}

#[cfg(feature = "qa")]
#[derive(Default)]
struct QaDriverState {
    voice: Option<Arc<crate::quack_qa::ScriptedVoice>>,
    lease: Option<QaLeaseState>,
    refs: HashMap<String, [f32; 4]>,
    elements: Vec<Value>,
    active_gesture: Option<crate::quack_qa::PacedGesture>,
    waiters: Vec<QaWaiter>,
    recording: Option<QaRecording>,
    last_touch: Option<crate::quack_qa::TouchMark>,
    last_ui_tick_ms: f64,
    #[cfg(all(target_os = "linux", feature = "gpu"))]
    kms_stage_projection: Option<QaKmsStageProjection>,
}

#[cfg(all(feature = "qa", target_os = "linux", feature = "gpu"))]
struct QaKmsStageProjection {
    id: String,
    before_frame: u64,
    published_at: Instant,
    decode: presence::SpriteDecodeTiming,
}

#[cfg(feature = "qa")]
struct QaLeaseState {
    audible: bool,
    expires_at: Instant,
    saved_settings: quack_agent::state::DeviceSettings,
}

#[cfg(feature = "qa")]
struct QaRecording {
    started: Instant,
    last_capture: Instant,
    interval: Duration,
    max_frames: usize,
    frames: Vec<crate::quack_qa::RecordedFrame>,
}

#[cfg(feature = "qa")]
struct QaWaiter {
    expected: Value,
    started: Instant,
    deadline: Instant,
    reply: tokio::sync::oneshot::Sender<Result<Value, String>>,
}

#[cfg(feature = "qa")]
impl QaWaiter {
    fn matches(&self, snap: &Value, settled: bool) -> bool {
        let Some(obj) = self.expected.as_object() else {
            return true;
        };
        for (k, v) in obj {
            if k == "timeout_ms" {
                continue;
            }
            if k == "settled" {
                if v.as_bool() == Some(true) && !settled {
                    return false;
                }
                continue;
            }
            if snap.get(k) != Some(v) {
                return false;
            }
        }
        true
    }
}

#[cfg(all(test, feature = "fbdev"))]
mod tests {
    use super::*;
    use crate::ui::renderer::{Kind, prepare_fb};
    use quack_agent::state::HomeEntity;

    struct SlowHome(std::sync::mpsc::SyncSender<()>);

    impl HomeAdapter for SlowHome {
        fn list_entities(&self) -> Vec<HomeEntity> {
            let _ = self.0.try_send(());
            std::thread::sleep(Duration::from_secs(2));
            Vec::new()
        }

        fn get_entity(&self, _: &str) -> Option<HomeEntity> {
            None
        }

        fn set_entity(&self, _: &str, _: &str, _: &Value) -> Result<HomeEntity, String> {
            Err("read-only fixture".into())
        }

        fn activate_scene(&self, _: &str) -> Result<HomeEntity, String> {
            Err("read-only fixture".into())
        }
    }

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(tag: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("quack-wave2-{tag}-{}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn config(directory: &Path) -> Config {
        let mut config = Config::default();
        config.paths.state_dir = directory.display().to_string();
        config.audio.backend = "null".into();
        config
    }

    #[test]
    fn sounds_library_projects_only_when_visible_and_changed() {
        use quack_agent::state::{LocaleConfig, SoundPackEntry};
        use slint::Model as _;

        let temp = TestDirectory::new("sounds-library-visibility");
        let config = config(&temp.0);
        let controller = QuackApplianceController::from_config_with_override(&config, None).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &prepared.screen;
        let phase = crate::core::Phase::Home;
        let mut driver = QuackUiDriver::new(controller.clone(), audio.player(), core_tx);
        let ctx = &controller.runtime.ctx;
        let artwork = temp.0.join("owl.png");
        image::RgbaImage::from_pixel(4, 4, image::Rgba([32, 64, 96, 255]))
            .save(&artwork)
            .unwrap();
        let mut pack = SoundPackEntry {
            id: "fixture-owl".into(),
            subject: "owl".into(),
            title: "Owl".into(),
            titles: [("en".into(), "Owl".into()), ("es".into(), "Búho".into())].into(),
            qualifier: None,
            generated: false,
            pinned: false,
            visual_path: artwork.display().to_string(),
            images: Vec::new(),
            takes: Vec::new(),
        };
        ctx.sounds.register_pack(pack.clone());
        let row = || screen.get_sounds_library_packs().iter().find(|r| r.id == "fixture-owl");
        let open = |app: &str| {
            let result = controller.invoke_sync(CallerPrincipal::TouchUi, "app.open", json!({"app": app}));
            assert!(result.ok, "{}", result.output);
        };

        driver.sync_now(screen);
        driver.last_sync = Instant::now() - Duration::from_secs(1);
        driver.poll(screen, phase);
        assert!(row().is_none(), "Clock refresh projected a hidden Sounds row");

        open("sounds");
        driver.poll(screen, phase);
        assert_eq!(screen.get_page(), "sounds-library");
        assert_eq!(row().unwrap().title, "Owl", "entry must expose the catalog in the same tick");
        let deadline = Instant::now() + Duration::from_secs(3);
        while row().unwrap().thumb.size().width == 0 && Instant::now() < deadline {
            driver.poll(screen, phase);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(row().unwrap().thumb.size().width > 0, "decoded thumbnail was not published");

        // A sentinel makes an otherwise invisible rebuild of unchanged rows observable.
        let model = screen.get_sounds_library_packs();
        let index = model.iter().position(|r| r.id == "fixture-owl").unwrap();
        let mut sentinel = row().unwrap();
        sentinel.title = "Model sentinel".into();
        model.set_row_data(index, sentinel);
        driver.last_sync = Instant::now() - Duration::from_secs(1);
        driver.poll(screen, phase);
        assert_eq!(row().unwrap().title, "Model sentinel");

        ctx.set_locale(LocaleConfig {
            ui_language: "es".into(),
            spoken_languages: vec!["es".into(), "en".into()],
            follow_spoken_language: true,
        });
        pack.pinned = true;
        ctx.sounds.register_pack(pack.clone());
        driver.poll(screen, phase);
        let updated = row().unwrap();
        assert_eq!(updated.title, "Búho");
        assert!(updated.subtitle.contains("Owl"));
        assert!(updated.pinned);
        assert!(updated.thumb.size().width > 0);

        ctx.sounds.remove_pack(&pack.id);
        driver.poll(screen, phase);
        assert!(row().is_none(), "visible removal was not projected");

        open("clock");
        driver.poll(screen, phase);
        ctx.sounds.register_pack(pack);
        driver.last_sync = Instant::now() - Duration::from_secs(1);
        driver.poll(screen, phase);
        assert!(row().is_none(), "a hidden install rebuilt the native catalog");
        open("sounds");
        driver.poll(screen, phase);
        assert_eq!(screen.get_page(), "sounds-library");
        assert_eq!(row().unwrap().title, "Búho");
    }

    #[test]
    fn inbound_settings_revision_hides_the_stage_on_the_next_tick() {
        let temp = TestDirectory::new("stage-revision");
        let config = config(&temp.0);
        let controller = QuackApplianceController::from_config_with_override(&config, None).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(controller.clone(), audio.player(), core_tx);
        driver.sync_now(&prepared.screen);
        prepared.screen.set_character_visible(true);

        // The HTTP endpoint invokes the registry directly, without invoke_sync's dirty flag.
        controller.runtime.ctx.settings.patch(SettingsPatch {
            character_visible: Some(false),
            clock_scale: Some(1.1),
            ..Default::default()
        }).unwrap();
        controller.take_ui_dirty();
        driver.last_sync = Instant::now();
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert!(!prepared.screen.get_character_visible());
    }

    #[test]
    fn volume_touch_updates_value_without_reprojecting_unrelated_models() {
        let temp = TestDirectory::new("volume-projection");
        let config = config(&temp.0);
        let controller = QuackApplianceController::from_config_with_override(&config, None).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &prepared.screen;
        let mut driver = QuackUiDriver::new(controller.clone(), audio.player(), core_tx);
        driver.wire_callbacks(screen);
        driver.sync_now(screen);
        controller.take_ui_dirty();
        let jobs = screen.get_jobs();

        screen.invoke_quack_volume_changed(52);
        let deadline = Instant::now() + Duration::from_secs(1);
        let settings = loop {
            let settings = controller.runtime.ctx.settings.get();
            if settings.volume == 52 {
                break settings;
            }
            assert!(Instant::now() < deadline, "touch update never committed");
            std::thread::sleep(Duration::from_millis(5));
        };
        driver.last_sync = Instant::now();
        driver.poll(screen, crate::core::Phase::Home);
        assert_eq!(screen.get_volume(), 52);
        assert_eq!(screen.get_quack_volume(), 52);
        assert_eq!(screen.get_quack_settings_revision(), settings.revision as i32);
        assert!(screen.get_quack_settings_can_undo());
        assert!(jobs == screen.get_jobs(), "volume drag rebuilt job rows");
        assert!(core_rx.try_iter().any(|event| matches!(
            event, CoreEvent::Volume(VolumeRequest::Set(52))
        )));

        // A simultaneous non-volume update must still run the full projection.
        controller.runtime.ctx.settings.patch(SettingsPatch {
            volume: Some(53),
            character_visible: Some(true),
            ..Default::default()
        }).unwrap();
        driver.poll(screen, crate::core::Phase::Home);
        assert_eq!(screen.get_volume(), 53);
        assert!(jobs != screen.get_jobs(), "non-volume settings were skipped");
    }

    #[test]
    fn ui_tick_stays_under_16_ms_while_home_adapter_is_blocked() {
        let temp = TestDirectory::new("home");
        let config = config(&temp.0);
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let mut runtime = QuackRuntimeConfig::new(temp.0.clone());
        runtime.home_adapter = Some(Arc::new(SlowHome(started_tx)));
        let controller =
            QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(controller, audio.player(), core_tx);
        driver.sync_now(&prepared.screen);
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        driver.controller.mark_ui_dirty();
        let start = Instant::now();
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(16),
            "UI tick took {elapsed:?}"
        );
    }

    #[test]
    fn duck_visual_precedes_playback_until_voice_drains() {
        let temp = TestDirectory::new("sound");
        let config = config(&temp.0);
        let pack = temp.0.join("packs/duck");
        std::fs::create_dir_all(&pack).unwrap();
        image::RgbaImage::from_pixel(32, 20, image::Rgba([255, 221, 55, 255]))
            .save(pack.join("visual.png"))
            .unwrap();
        let speech = crate::voice::Speech {
            format: StreamFormat {
                rate: 24_000,
                width: 2,
                channels: 1,
            },
            pcm: vec![0; 24_000],
        };
        std::fs::write(
            pack.join("duck-take-1.wav"),
            crate::voice::wav_bytes(&speech),
        )
        .unwrap();

        let runtime = QuackRuntimeConfig::new(temp.0.clone());
        let controller =
            QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
        controller.voice_speaking.store(true, Ordering::Release);
        driver.sync_now(&prepared.screen);
        let result = controller.invoke_sync(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({ "subject": "duck" }),
        );
        assert!(result.ok, "{}", result.output);
        let deadline = Instant::now() + Duration::from_secs(5);
        while (driver.pending_sound.is_none() || !prepared.screen.get_sounds_fullbleed())
            && Instant::now() < deadline
        {
            driver.poll(&prepared.screen, crate::core::Phase::Speaking);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            prepared.screen.get_sounds_fullbleed(),
            "duck visual is shown during voice"
        );
        assert!(driver.pending_sound.is_some());
        assert!(driver.active_sound_source.is_none());

        controller.voice_speaking.store(false, Ordering::Release);
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert!(
            driver.active_sound_source.is_none(),
            "breath gap starts after drain"
        );
        driver.sound_quiet_at = Some(Instant::now() - Duration::from_millis(150));
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        let source = driver
            .active_sound_source
            .expect("WAV started after the gap");
        assert!(driver.player.is_active(source));
    }

    #[test]
    fn spotify_now_playing_projects_and_clears_without_blocking_ui_thread() {
        let temp = TestDirectory::new("spotify-ui");
        let config = config(&temp.0);
        let runtime = QuackRuntimeConfig::new(temp.0.clone());
        let controller =
            QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
        driver.sync_now(&prepared.screen);
        assert!(!prepared.screen.get_music_playing());

        controller.runtime.ctx.music.ingest_receiver_state(
            "spotify",
            quack_agent::music::MusicProviderKind::Spotify,
            "Spotify",
            "Instant Crush",
            "Daft Punk",
            Some("Random Access Memories".into()),
            None,
            true,
            10_000,
            Some(337_000),
            100,
            quack_agent::music::ClockConfidence::Exact,
            Some("family_user"),
        );
        controller.mark_ui_dirty();
        let start = Instant::now();
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert!(start.elapsed() < Duration::from_millis(16));
        assert!(prepared.screen.get_music_playing());
        assert_eq!(prepared.screen.get_music_title().as_str(), "Instant Crush");
        assert_eq!(prepared.screen.get_music_artist().as_str(), "Daft Punk");
        assert_eq!(
            prepared.screen.get_music_source().as_str(),
            "Spotify · family_user"
        );

        controller.runtime.ctx.music.stop_local();
        controller.mark_ui_dirty();
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert!(!prepared.screen.get_music_playing());
    }

    #[test]
    fn scene_icon_kind_maps_mdi_and_friendly_keywords() {
        assert_eq!(scene_icon_kind(Some("mdi:weather-night"), "Anything"), "moon");
        assert_eq!(scene_icon_kind(Some("mdi:television"), "Relax"), "tv");
        assert_eq!(scene_icon_kind(None, "Goodnight"), "moon");
        assert_eq!(scene_icon_kind(None, "Morning Coffee"), "sun");
        assert_eq!(scene_icon_kind(None, "Movie Night"), "tv");
        assert_eq!(scene_icon_kind(None, "Workout Lights"), "bulb");
        assert_eq!(scene_icon_kind(None, "Cool Down AC"), "climate");
        assert_eq!(scene_icon_kind(None, "Close Blinds"), "blinds");
        assert_eq!(scene_icon_kind(None, "All Off"), "plug");
        assert_eq!(scene_icon_kind(None, "Dinner"), "bulb");
        assert_eq!(scene_icon_kind(None, "Welcome Home"), "sparkle");
    }

    #[test]
    fn sound_artwork_preserves_aspect_ratio_with_bounded_pixels() {
        let temp = TestDirectory::new("sounds-artwork-bounds");
        let path = temp.0.join("art.png");
        for (width, height, expected_width, expected_height) in [
            (2560, 1600, 1280, 800),
            (1600, 2560, 800, 1280),
            (640, 400, 640, 400),
        ] {
            image::RgbaImage::from_pixel(width, height, image::Rgba([32, 64, 96, 255]))
                .save(&path)
                .unwrap();
            let artwork = decode_pack_image(&path, SOUND_ARTWORK_BOUNDS).unwrap();
            assert_eq!((artwork.width, artwork.height), (expected_width, expected_height));
            assert_eq!(artwork.pixels.len(), (expected_width * expected_height * 4) as usize);
            assert_eq!(&artwork.pixels[..4], &[32, 64, 96, 255]);
        }
    }

    #[test]
    fn sounds_different_keeps_fullbleed_active_without_exit_flash() {
        let temp = TestDirectory::new("sounds-dice-no-flash");
        let config = config(&temp.0);
        let pack = temp.0.join("packs/duck");
        std::fs::create_dir_all(&pack).unwrap();
        std::fs::write(
            pack.join("pack.toml"),
            r#"
schema_version = 2
id = "duck"
subject = "duck"
[titles]
en = "Duck"
he = "ברווז"
ru = "Утка"
[[images]]
id = "img-1"
path = "duck-1.png"
[[images]]
id = "img-2"
path = "duck-2.png"
[[takes]]
id = "take-1"
path = "duck-1.wav"
[[takes]]
id = "take-2"
path = "duck-2.wav"
"#,
        )
        .unwrap();
        let speech = crate::voice::Speech {
            format: StreamFormat {
                rate: 24_000,
                width: 2,
                channels: 1,
            },
            pcm: vec![0u8; 24_000],
        };
        let wav = crate::voice::wav_bytes(&speech);
        std::fs::write(pack.join("duck-1.wav"), &wav).unwrap();
        std::fs::write(pack.join("duck-2.wav"), &wav).unwrap();
        let make_png = |path: &Path, r: u8| {
            let file = std::fs::File::create(path).unwrap();
            let mut enc = png::Encoder::new(file, 4, 4);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            let mut px = vec![0u8; 4 * 4 * 4];
            for chunk in px.chunks_exact_mut(4) {
                chunk[0] = r;
                chunk[1] = 80;
                chunk[2] = 160;
                chunk[3] = 255;
            }
            writer.write_image_data(&px).unwrap();
        };
        make_png(&pack.join("duck-1.png"), 200);
        make_png(&pack.join("duck-2.png"), 40);

        let mut rt_cfg = QuackRuntimeConfig::new(temp.0.clone());
        rt_cfg.locale = quack_agent::state::LocaleConfig {
            ui_language: "en".into(),
            spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
            follow_spoken_language: true,
        };
        let controller =
            QuackApplianceController::from_config_with_override(&config, Some(rt_cfg)).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
        driver.sync_now(&prepared.screen);

        let play = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "sounds.play",
            json!({ "subject": "duck" }),
        );
        assert!(play.ok, "{}", play.output);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !prepared.screen.get_sounds_fullbleed() && Instant::now() < deadline {
            driver.poll(&prepared.screen, crate::core::Phase::Home);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(prepared.screen.get_sounds_fullbleed());
        let first_path = controller
            .runtime()
            .ctx
            .sounds
            .active()
            .unwrap()
            .visual_path;
        assert_eq!(
            prepared.screen.get_sounds_subtitle().as_str(),
            "ברווז · Утка"
        );

        let diff = controller.invoke_sync(CallerPrincipal::TouchUi, "sounds.different", json!({}));
        assert!(diff.ok, "{}", diff.output);
        let next_path = controller
            .runtime()
            .ctx
            .sounds
            .active()
            .unwrap()
            .visual_path;
        assert_ne!(first_path, next_path);

        // Poll immediately on every tick until the alternate image finishes decoding; full-bleed
        // MUST stay true throughout (never flashing back to Sounds Library).
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            driver.poll(&prepared.screen, crate::core::Phase::Home);
            assert!(
                prepared.screen.get_sounds_fullbleed(),
                "sounds.different cleared full-bleed overlay before alternate image decoded"
            );
            if driver
                .sound_image
                .as_ref()
                .is_some_and(|(p, img)| p == &next_path && img.size().width > 0)
            {
                break;
            }
            assert!(Instant::now() < deadline, "timed out decoding alternate take");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            prepared.screen.get_sounds_subtitle().as_str(),
            "ברווז · Утка"
        );
    }

    #[test]
    fn screensaver_decodes_off_ui_thread_sets_frame0_and_suppresses_in_sleep() {
        use slint::Model as _;
        let temp = TestDirectory::new("screensaver-ui");
        let config = config(&temp.0);
        let mut runtime = QuackRuntimeConfig::new(temp.0.clone());
        runtime.screensaver_demo_fixtures = true;
        runtime.screensaver_cache_dir = Some(temp.0.join("photos-cache"));
        let controller =
            QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
        driver.wire_callbacks(&prepared.screen);
        driver.sync_now(&prepared.screen);

        assert!(!prepared.screen.get_quack_screensaver_active());
        assert_eq!(prepared.screen.get_quack_screensaver_albums().row_count(), 2);

        // Start screensaver via tool; Frame 0 must arrive with decoded pixels under <16ms tick.
        let res = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "screensaver.start",
            json!({}),
        );
        assert!(res.ok, "{}", res.output);

        let deadline = Instant::now() + Duration::from_secs(5);
        while !prepared.screen.get_quack_screensaver_active() && Instant::now() < deadline {
            let tick_start = Instant::now();
            driver.poll(&prepared.screen, crate::core::Phase::Home);
            let elapsed = tick_start.elapsed();
            assert!(
                elapsed < Duration::from_millis(16),
                "UI poll exceeded 16 ms budget ({elapsed:?})"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(prepared.screen.get_quack_screensaver_active());
        assert!(
            prepared.screen.get_quack_screensaver_slot_a().image.size().width > 0,
            "Frame 0 must already have decoded pixels on slot_a"
        );

        // Sleep Focus immediately suppresses and stops the screensaver.
        let sleep_res = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "focus.set",
            json!({ "mode": "sleep" }),
        );
        assert!(sleep_res.ok, "{}", sleep_res.output);
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert!(!prepared.screen.get_quack_screensaver_active());

        // Verify Setup overlay and Settings Screen Saver card are reachable in qa.ui_tree.
        #[cfg(feature = "qa")]
        {
            let off_res = controller.invoke_sync(
                CallerPrincipal::TouchUi,
                "focus.set",
                json!({ "mode": "off" }),
            );
            assert!(off_res.ok, "{}", off_res.output);
            Screen::set_still(&prepared.screen, true);
            Screen::set_page(&prepared.screen, "quack-settings");
            let _ = prepared.screen.window().take_snapshot();
            let (settings_tree, _) = prepared.screen.qa_ui_tree();
            let has_card = settings_tree["elements"].as_array().unwrap().iter().any(|el| {
                el["label"].as_str() == Some("SCREEN SAVER")
                    || el["id"].as_str().is_some_and(|id| id.contains("screensaver-card-touch"))
            });
            assert!(has_card, "Settings Screen Saver card missing from qa.ui_tree: {settings_tree}");

            prepared.screen.set_screensaver_setup_open(true);
            let _ = prepared.screen.window().take_snapshot();
            let (setup_tree, _) = prepared.screen.qa_ui_tree();
            let has_preview = setup_tree["elements"].as_array().unwrap().iter().any(|el| {
                el["id"].as_str().is_some_and(|id| id.contains("preview-touch"))
            });
            let has_add_icloud = setup_tree["elements"].as_array().unwrap().iter().any(|el| {
                el["id"].as_str().is_some_and(|id| id.contains("add-touch"))
            });
            assert!(has_preview && has_add_icloud, "Setup overlay controls missing from qa.ui_tree: {setup_tree}");
        }
    }

    #[test]
    fn photos_app_open_manual_scrub_320ms_and_hide_undo_toast_work() {
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();

        // 1. With 0 photos configured, app.open("photos") opens Setup overlay cleanly.
        {
            let temp = TestDirectory::new("photos-empty");
            let config = config(&temp.0);
            let mut runtime = QuackRuntimeConfig::new(temp.0.clone());
            runtime.screensaver_demo_fixtures = false;
            runtime.screensaver_cache_dir = Some(temp.0.join("photos-cache"));
            let controller =
                QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
            let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
            let (core_tx, _) = std::sync::mpsc::channel();
            let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
            driver.wire_callbacks(&prepared.screen);
            driver.sync_now(&prepared.screen);

            Screen::set_page(&prepared.screen, "apps");
            let res = controller.invoke_sync(
                CallerPrincipal::TouchUi,
                "app.open",
                json!({ "app": "photos" }),
            );
            assert!(res.ok, "{}", res.output);
            assert_eq!(res.output["screensaver_started"], false);
            driver.poll(&prepared.screen, crate::core::Phase::Home);
            assert_eq!(prepared.screen.get_page().as_str(), "home");
            assert!(prepared.screen.get_quack_screensaver_setup_open());
            assert!(!prepared.screen.get_quack_screensaver_active());
        }

        // Reset shared Slint screen state before part 2.
        prepared.screen.set_screensaver_setup_open(false);
        prepared.screen.set_screensaver_active(false);
        Screen::set_page(&prepared.screen, "home");

        // 2. With demo photos, app.open("photos") starts screensaver, manual scrub uses 320ms,
        //    and hide/undo-hide drives hidden_count + toast state.
        let temp = TestDirectory::new("photos-active");
        let config = config(&temp.0);
        let mut runtime = QuackRuntimeConfig::new(temp.0.clone());
        runtime.screensaver_demo_fixtures = true;
        runtime.screensaver_cache_dir = Some(temp.0.join("photos-cache"));
        let controller =
            QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
        driver.wire_callbacks(&prepared.screen);
        driver.sync_now(&prepared.screen);

        Screen::set_page(&prepared.screen, "apps");
        let res = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "app.open",
            json!({ "app": "photos" }),
        );
        assert!(res.ok, "{}", res.output);
        assert_eq!(res.output["screensaver_started"], true);

        let deadline = Instant::now() + Duration::from_secs(5);
        while !prepared.screen.get_quack_screensaver_active() && Instant::now() < deadline {
            driver.poll(&prepared.screen, crate::core::Phase::Home);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(prepared.screen.get_quack_screensaver_active());
        assert_eq!(prepared.screen.get_page().as_str(), "home");

        let gen0 = prepared.screen.get_quack_screensaver_slide_gen();
        prepared.screen.invoke_quack_screensaver_next();
        let deadline = Instant::now() + Duration::from_secs(10);
        while prepared.screen.get_quack_screensaver_slide_gen() == gen0 && Instant::now() < deadline {
            driver.poll(&prepared.screen, crate::core::Phase::Home);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(prepared.screen.get_quack_screensaver_slide_gen() > gen0);
        assert_eq!(prepared.screen.get_quack_screensaver_transition_ms(), 320);

        let gen1 = prepared.screen.get_quack_screensaver_slide_gen();
        prepared.screen.invoke_quack_screensaver_hide_current();
        let deadline = Instant::now() + Duration::from_secs(10);
        while (prepared.screen.get_quack_screensaver_hidden_count() != 1
            || prepared.screen.get_quack_screensaver_slide_gen() == gen1)
            && Instant::now() < deadline
        {
            driver.poll(&prepared.screen, crate::core::Phase::Home);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(prepared.screen.get_quack_screensaver_hidden_count(), 1);
        assert_eq!(
            prepared.screen.get_quack_screensaver_toast().as_str(),
            "Photo hidden"
        );
        assert!(prepared.screen.get_quack_screensaver_toast_undoable());
        assert_eq!(prepared.screen.get_quack_screensaver_transition_ms(), 320);

        prepared.screen.invoke_quack_screensaver_undo_hide();
        let deadline = Instant::now() + Duration::from_secs(10);
        while prepared.screen.get_quack_screensaver_hidden_count() != 0 && Instant::now() < deadline
        {
            driver.poll(&prepared.screen, crate::core::Phase::Home);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(prepared.screen.get_quack_screensaver_hidden_count(), 0);
        assert_eq!(
            prepared.screen.get_quack_screensaver_toast().as_str(),
            "Photo restored"
        );
        assert!(!prepared.screen.get_quack_screensaver_toast_undoable());
    }

    #[test]
    fn decode_image_bytes_rejects_oversized_png_ihdr_without_allocating() {
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        let mut ihdr = Vec::with_capacity(17);
        ihdr.extend_from_slice(b"IHDR");
        ihdr.extend_from_slice(&20_000u32.to_be_bytes());
        ihdr.extend_from_slice(&20_000u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        let crc = crc32fast::hash(&ihdr);
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(&ihdr);
        png.extend_from_slice(&crc.to_be_bytes());
        let idat = [b'I', b'D', b'A', b'T', 0x78, 0x9C];
        let idat_crc = crc32fast::hash(&idat);
        png.extend_from_slice(&2u32.to_be_bytes());
        png.extend_from_slice(&idat);
        png.extend_from_slice(&idat_crc.to_be_bytes());
        let iend_crc = crc32fast::hash(b"IEND");
        png.extend_from_slice(&0u32.to_be_bytes());
        png.extend_from_slice(b"IEND");
        png.extend_from_slice(&iend_crc.to_be_bytes());

        assert!(super::decode_image_bytes(&png, None).is_none());
        assert!(super::decode_image_bytes(&png, Some((320, 320))).is_none());

        // Valid small PNG still decodes cleanly.
        let mut valid_png = Vec::new();
        let small = image::RgbaImage::from_pixel(2, 2, image::Rgba([10, 20, 30, 255]));
        {
            use image::ImageEncoder;
            image::codecs::png::PngEncoder::new(&mut valid_png)
                .write_image(small.as_raw(), 2, 2, image::ExtendedColorType::Rgba8)
                .unwrap();
        }
        let decoded = super::decode_image_bytes(&valid_png, None).unwrap();
        assert_eq!((decoded.width, decoded.height), (2, 2));
    }

    #[test]
    fn family_link_clock_glance_note_dismiss_linked_count_and_sleep_suppression() {
        use quack_agent::{AcceptInviteRequest, FamilyEventInput, FamilyEventKind, LinkScope};

        assert_eq!(super::utc_rfc3339_from_unix(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            super::utc_rfc3339_from_unix(1_709_251_199),
            "2024-02-29T23:59:59Z"
        );

        let temp = TestDirectory::new("family-link-glance");
        let mut cfg = config(&temp.0);
        cfg.quack.companion_name = "Kitchen".into();
        let rt_cfg = super::build_runtime_config(&cfg, Path::new("")).unwrap();
        assert_eq!(rt_cfg.unit_name.as_deref(), Some("Kitchen"));
        assert_eq!(rt_cfg.allow_loopback_link_http, cfg!(feature = "qa"));

        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &prepared.screen;
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
        driver.wire_callbacks(screen);

        let fl = &controller.runtime.ctx.family_link;
        assert_eq!(fl.unit_name(), "Kitchen");

        // Link one peer unit and receive a calm note.
        let invite = fl.create_invite(LinkScope::SameHome, Some(300), None).unwrap();
        let accepted = fl
            .accept_invite(AcceptInviteRequest {
                code: invite.code,
                peer_unit_id: "unit-living-room".into(),
                peer_name: "Living Room".into(),
                peer_url: None,
                return_token: None,
                scope: Some(LinkScope::SameHome),
            })
            .unwrap();
        let peer = fl.authenticate_peer_token(&accepted.peer_token).unwrap();
        fl.receive_peer_note(&peer, "Dinner at 7", None, Some(12))
            .unwrap();

        driver.sync_now(screen);
        assert_eq!(screen.get_quack_companion_linked_count(), 1);
        assert!(screen.get_calendar_glance_shown());
        assert_eq!(screen.get_calendar_glance_kind().as_str(), "note");
        assert_eq!(screen.get_calendar_glance_title().as_str(), "Dinner at 7");
        assert_eq!(screen.get_calendar_glance_when().as_str(), "From Living Room");

        #[cfg(feature = "qa")]
        {
            let snap = driver.qa_snapshot(screen);
            assert_eq!(snap["calendar_glance_shown"], true);
            assert_eq!(snap["calendar_glance_kind"], "note");
            assert_eq!(snap["calendar_glance_title"], "Dinner at 7");
            assert_eq!(snap["calendar_glance_when"], "From Living Room");
            assert_eq!(snap["companion_linked_count"], 1);
        }

        // Tap-to-dismiss clears the note and refreshes UI on next poll.
        screen.invoke_calendar_glance_dismissed();
        driver.poll(screen, crate::core::Phase::Home);
        assert!(!screen.get_calendar_glance_shown());

        // A celebration scheduled for today's UTC month/day renders with kind == "celebration",
        // and FocusMode::Sleep suppresses it completely.
        let rfc3339 = super::utc_rfc3339_from_unix(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64,
        );
        let month: u8 = rfc3339[5..7].parse().unwrap();
        let day: u8 = rfc3339[8..10].parse().unwrap();
        fl.add_or_update_event(FamilyEventInput {
            id: Some("family-anniversary".into()),
            title: "Family Anniversary".into(),
            kind: FamilyEventKind::Anniversary,
            month,
            day,
            year: Some(2020),
            recurring_yearly: Some(true),
            person: None,
            share_with_linked: Some(false),
        })
        .unwrap();

        controller.mark_ui_dirty();
        driver.poll(screen, crate::core::Phase::Home);
        assert!(screen.get_calendar_glance_shown());
        assert_eq!(screen.get_calendar_glance_kind().as_str(), "celebration");
        assert_eq!(screen.get_calendar_glance_when().as_str(), "Today");

        let res = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "focus.set",
            json!({ "mode": "sleep" }),
        );
        assert!(res.ok, "{}", res.output);
        driver.poll(screen, crate::core::Phase::Home);
        assert!(!screen.get_calendar_glance_shown());
    }

    #[test]
    fn canvas_ui_projects_play_library_choice_quiz_audiotap_and_sleep_suppression() {
        use slint::Model as _;

        let temp = TestDirectory::new("canvas-ui-stage");
        let config = config(&temp.0);
        let controller = QuackApplianceController::from_config_with_override(&config, None).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let player = audio.player();
        player.set_silent_tap(true, 48_000 * 10);
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &prepared.screen;
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), player.clone(), core_tx);
        driver.wire_callbacks(screen);
        driver.sync_now(screen);

        // 1. Navigate to Play Library and verify Tier-0 games are projected.
        Screen::set_page(screen, "play");
        driver.poll(screen, crate::core::Phase::Home);
        assert!(
            screen.get_quack_play_cards().row_count() >= 3,
            "expected built-in Play Library cards, got {}",
            screen.get_quack_play_cards().row_count()
        );

        // 2. Open built-in choice_quiz pack via Slint callback and verify CanvasStage projection.
        screen.invoke_quack_play_open_pack("builtin-guess-sound".into());
        let deadline = Instant::now() + Duration::from_secs(2);
        while !screen.get_quack_canvas_active() && Instant::now() < deadline {
            driver.poll(screen, crate::core::Phase::Home);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(screen.get_quack_canvas_active());
        assert_eq!(screen.get_quack_canvas_template_kind().as_str(), "choice_quiz");
        assert!(!driver.canvas.wpe_active());

        // 3. Touch-select the correct answer and verify score advance + silent AudioTap SFX.
        player.clear_tap();
        let snap0 = controller.runtime().ctx.canvas.snapshot();
        let round0_id = snap0.round_id;
        let correct_id = match snap0.payload.as_ref().unwrap() {
            quack_agent::canvas_templates::FastPackPayload::ChoiceQuiz(q) => {
                q.rounds[snap0.round_index as usize].correct_choice_id.clone()
            }
            _ => unreachable!(),
        };
        screen.invoke_quack_canvas_interact("select_answer".into(), correct_id.into());
        let deadline = Instant::now() + Duration::from_secs(2);
        while (controller.runtime().ctx.canvas.snapshot().round_id == round0_id
            || player.tap_snapshot().nonzero_frames == 0)
            && Instant::now() < deadline
        {
            driver.poll(screen, crate::core::Phase::Home);
            std::thread::sleep(Duration::from_millis(10));
        }
        driver.poll(screen, crate::core::Phase::Home);
        assert!(screen.get_quack_canvas_score() >= 1);
        let tap = player.tap_snapshot();
        assert!(tap.silent_gate_active, "AudioTap must remain 0 dB silent");
        assert!(tap.nonzero_frames > 0, "SFX must reach AudioTap: {tap:?}");

        // 4. Engaging FocusMode::Sleep immediately closes Canvas and keeps WPE inactive.
        let sleep_res = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "focus.set",
            json!({ "mode": "sleep" }),
        );
        assert!(sleep_res.ok, "{}", sleep_res.output);
        driver.poll(screen, crate::core::Phase::Home);
        assert!(!screen.get_quack_canvas_active());
        assert!(!controller.runtime().ctx.canvas.snapshot().active);
        assert!(!driver.canvas.wpe_active());
    }
}

#[cfg(any(test, feature = "qa"))]
fn validate_qa_output_path(path: &Path, state_dir: &Path) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Err("QA output path must not be empty".into());
    }
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!(
            "QA output path {} must not contain '..'",
            path.display()
        ));
    }
    if !path.is_absolute() {
        return Err(format!(
            "QA output path {} must be absolute",
            path.display()
        ));
    }
    if path.is_symlink() {
        return Err(format!(
            "QA output path {} must not be a symlink",
            path.display()
        ));
    }

    let mut allowed_roots: Vec<PathBuf> = Vec::new();
    if let Ok(canon) = std::fs::canonicalize(std::env::temp_dir()) {
        allowed_roots.push(canon);
    }
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR")
        && !runtime_dir.is_empty()
        && let Ok(canon) = std::fs::canonicalize(PathBuf::from(runtime_dir))
    {
        allowed_roots.push(canon);
    }
    if let Ok(canon) = std::fs::canonicalize(state_dir) {
        allowed_roots.push(canon);
    }
    if allowed_roots.is_empty() {
        return Err("no valid QA output root directories exist".into());
    }

    let mut existing_ancestor: Option<&Path> = None;
    for anc in path.ancestors() {
        if std::fs::symlink_metadata(anc).is_ok() {
            existing_ancestor = Some(anc);
            break;
        }
    }
    let Some(ancestor) = existing_ancestor else {
        return Err(format!(
            "QA output path {} has no existing ancestor",
            path.display()
        ));
    };
    let canon_ancestor = std::fs::canonicalize(ancestor).map_err(|e| {
        format!(
            "cannot resolve QA output path ancestor {}: {e}",
            ancestor.display()
        )
    })?;
    if !allowed_roots
        .iter()
        .any(|root| canon_ancestor.starts_with(root))
    {
        return Err(format!(
            "QA output path {} is outside allowed scratch/state directories",
            path.display()
        ));
    }

    let suffix = path.strip_prefix(ancestor).map_err(|_| {
        format!(
            "QA output path {} failed ancestor prefix check",
            path.display()
        )
    })?;
    Ok(canon_ancestor.join(suffix))
}

fn utc_rfc3339_from_unix(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    // Howard Hinnant's civil-from-days algorithm (exact proleptic Gregorian).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn utc_now_from_system_time<T: serde::de::DeserializeOwned>() -> T {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let rfc3339 = utc_rfc3339_from_unix(secs);
    serde_json::from_value(Value::String(rfc3339)).expect("valid RFC3339 UTC timestamp")
}

#[cfg(test)]
mod qa_path_tests {
    use super::*;

    struct ScratchDir(PathBuf);

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn validate_qa_output_path_accepts_trusted_roots_and_rejects_escapes() {
        let base = std::env::temp_dir().join(format!("quack-qa-path-test-{}", std::process::id()));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let _guard = ScratchDir(base.clone());

        let tap_wav = std::env::temp_dir().join("quack-qa-duck-tap.wav");
        assert!(validate_qa_output_path(&tap_wav, &state_dir).is_ok());
        if std::env::temp_dir() == Path::new("/tmp") {
            assert!(validate_qa_output_path(Path::new("/tmp/quack-qa-duck-tap.wav"), &state_dir).is_ok());
        }
        assert!(validate_qa_output_path(&state_dir.join("shot.png"), &state_dir).is_ok());

        assert!(validate_qa_output_path(Path::new("/etc/passwd"), &state_dir).is_err());
        assert!(validate_qa_output_path(Path::new("/tmp/../etc/passwd"), &state_dir).is_err());
        assert!(validate_qa_output_path(Path::new("relative.png"), &state_dir).is_err());
        assert!(validate_qa_output_path(Path::new(""), &state_dir).is_err());

        #[cfg(unix)]
        {
            let link_in_tmp = base.join("etc-link");
            std::os::unix::fs::symlink("/etc", &link_in_tmp).unwrap();
            assert!(validate_qa_output_path(&link_in_tmp, &state_dir).is_err());
            assert!(validate_qa_output_path(&link_in_tmp.join("passwd"), &state_dir).is_err());
        }
    }
}

#[cfg(test)]
mod voice_canvas_tests {
    use super::*;
    use quack_agent::state::HomeEntity;
    use tokio::sync::{Mutex as AsyncMutex, mpsc};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "quack-voice-canvas-{tag}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_config(dir: &Path) -> Config {
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.display().to_string();
        cfg.audio.backend = "null".into();
        cfg
    }

    struct RecordingMockVoiceSession {
        input: std::sync::Mutex<Option<mpsc::UnboundedSender<VoiceEvent>>>,
        events: AsyncMutex<mpsc::UnboundedReceiver<VoiceEvent>>,
        tool_responses: std::sync::Mutex<Vec<(String, String, Value)>>,
        sent_texts: std::sync::Mutex<Vec<String>>,
        sent_pcm_chunks: std::sync::Mutex<Vec<Vec<u8>>>,
        closed: AtomicBool,
    }

    impl RecordingMockVoiceSession {
        fn new() -> Self {
            let (tx, rx) = mpsc::unbounded_channel();
            Self {
                input: std::sync::Mutex::new(Some(tx)),
                events: AsyncMutex::new(rx),
                tool_responses: std::sync::Mutex::default(),
                sent_texts: std::sync::Mutex::default(),
                sent_pcm_chunks: std::sync::Mutex::default(),
                closed: AtomicBool::new(false),
            }
        }

        fn push(&self, evt: VoiceEvent) {
            if let Some(tx) = self.input.lock().unwrap().as_ref() {
                let _ = tx.send(evt);
            }
        }

        fn close_stream(&self) {
            self.input.lock().unwrap().take();
        }

        fn tool_responses(&self) -> Vec<(String, String, Value)> {
            self.tool_responses.lock().unwrap().clone()
        }

        fn sent_texts(&self) -> Vec<String> {
            self.sent_texts.lock().unwrap().clone()
        }

        fn sent_pcm_chunks(&self) -> Vec<Vec<u8>> {
            self.sent_pcm_chunks.lock().unwrap().clone()
        }

        fn is_closed(&self) -> bool {
            self.closed.load(Ordering::Acquire)
        }
    }

    #[async_trait::async_trait]
    impl VoiceSession for RecordingMockVoiceSession {
        fn backend_name(&self) -> &'static str {
            "recording-mock"
        }
        async fn send_pcm16_16k(&self, pcm: &[u8]) -> Result<(), String> {
            self.sent_pcm_chunks.lock().unwrap().push(pcm.to_vec());
            Ok(())
        }
        async fn commit_audio(&self) -> Result<(), String> {
            Ok(())
        }
        async fn send_text(&self, text: &str) -> Result<(), String> {
            self.sent_texts.lock().unwrap().push(text.to_string());
            Ok(())
        }
        async fn send_tool_response(
            &self,
            call_id: &str,
            name: &str,
            response: Value,
        ) -> Result<(), String> {
            self.tool_responses
                .lock()
                .unwrap()
                .push((call_id.to_string(), name.to_string(), response));
            Ok(())
        }
        async fn interrupt(&self) -> Result<(), String> {
            Ok(())
        }
        async fn next_event(&self, timeout: Duration) -> Result<Option<VoiceEvent>, String> {
            let mut rx = self.events.lock().await;
            Ok(tokio::time::timeout(timeout, rx.recv())
                .await
                .ok()
                .flatten())
        }
        async fn close(&self) -> Result<(), String> {
            self.closed.store(true, Ordering::Release);
            Ok(())
        }
    }

    struct DelayedHomeAdapter {
        started_tx: std::sync::mpsc::SyncSender<()>,
        delay: Duration,
    }

    impl HomeAdapter for DelayedHomeAdapter {
        fn list_entities(&self) -> Vec<HomeEntity> {
            let _ = self.started_tx.try_send(());
            std::thread::sleep(self.delay);
            vec![HomeEntity {
                entity_id: "light.kitchen".into(),
                domain: "light".into(),
                friendly_name: "Kitchen".into(),
                device_class: String::new(),
                state: "on".into(),
                attributes: json!({}),
            }]
        }
        fn get_entity(&self, _: &str) -> Option<HomeEntity> {
            None
        }
        fn set_entity(&self, _: &str, _: &str, _: &Value) -> Result<HomeEntity, String> {
            Err("unused".into())
        }
        fn activate_scene(&self, _: &str) -> Result<HomeEntity, String> {
            Err("unused".into())
        }
    }

    #[test]
    fn direct_voice_turn_executes_canvas_show_and_home_control_via_facade() {
        let dir = TestDir::new("direct-facade");
        let cfg = test_config(&dir.0);
        let mut rt_cfg = QuackRuntimeConfig::new(dir.0.clone());
        rt_cfg.home_adapter = Some(Arc::new(
            quack_agent::state::MockHomeAdapter::sample_household(),
        ));
        let controller = QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let session = RecordingMockVoiceSession::new();
        session.push(VoiceEvent::SessionReady);
        session.push(VoiceEvent::ToolCall {
            call_id: "c-canvas".into(),
            name: "canvas_show".into(),
            arguments: json!({ "pack_id": "builtin-guess-sound" }),
        });
        session.push(VoiceEvent::ToolCall {
            call_id: "c-home".into(),
            name: "home_control".into(),
            arguments: json!({
                "action": "set",
                "entity_id": "light.kitchen",
                "command": "on",
                "confirmed": true
            }),
        });
        session.push(VoiceEvent::GoAway { time_left_ms: Some(1500) });
        session.push(VoiceEvent::ToolCallCancelled(vec!["unused".into()]));
        session.push(VoiceEvent::OutputTranscript("Opening Guess the Sound!".into()));
        session.push(VoiceEvent::TurnComplete);

        let outcome = controller
            .run_direct_voice_turn(&session, "Play guess the sound", None)
            .unwrap();
        assert_eq!(outcome.tool_calls.len(), 2);
        assert!(outcome.tool_calls[0].ok);
        assert_eq!(outcome.tool_calls[0].tool, "canvas.show");
        assert!(outcome.tool_calls[1].ok);
        assert_eq!(outcome.tool_calls[1].tool, "home.set");
        assert!(controller.runtime().ctx.canvas.snapshot().active);
        assert_eq!(session.tool_responses().len(), 2);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn live_voice_turn_facade_and_tool_call_cancelled_abort_without_stale_response() {
        let dir = TestDir::new("live-cancel");
        let cfg = test_config(&dir.0);
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let mut rt_cfg = QuackRuntimeConfig::new(dir.0.clone());
        rt_cfg.home_adapter = Some(Arc::new(DelayedHomeAdapter {
            started_tx,
            delay: Duration::from_millis(350),
        }));
        let controller = QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();

        let session = Arc::new(RecordingMockVoiceSession::new());
        session.push(VoiceEvent::SessionReady);
        controller.inject_qa_voice(session.clone());
        let _handle = controller
            .start_live_voice_turn(audio.player(), core_tx, ui_tx, None)
            .unwrap();

        // Dispatch slow home_control call, wait until it enters DelayedHomeAdapter, then cancel it.
        session.push(VoiceEvent::ToolCall {
            call_id: "cancel-me".into(),
            name: "home_control".into(),
            arguments: json!({ "action": "list" }),
        });
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("slow home_control call never started");
        session.push(VoiceEvent::ToolCallCancelled(vec!["cancel-me".into()]));

        // Concurrently dispatch canvas_show via facade while the cancelled call finishes sleeping.
        session.push(VoiceEvent::ToolCall {
            call_id: "keep-canvas".into(),
            name: "canvas_show".into(),
            arguments: json!({ "pack_id": "builtin-guess-sound" }),
        });

        let deadline = Instant::now() + Duration::from_secs(3);
        while !session
            .tool_responses()
            .iter()
            .any(|(id, _, _)| id == "keep-canvas")
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        // Wait past DelayedHomeAdapter's sleep so any stale response bug would have surfaced.
        std::thread::sleep(Duration::from_millis(420));
        session.push(VoiceEvent::TurnComplete);
        session.close_stream();

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if matches!(core_rx.try_recv(), Ok(CoreEvent::QuackVoiceDone { ok: true, .. })) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        let responses = session.tool_responses();
        assert!(
            responses.iter().any(|(id, name, _)| id == "keep-canvas" && name == "canvas_show"),
            "expected keep-canvas response, got: {responses:?}"
        );
        assert!(
            !responses.iter().any(|(id, _, _)| id == "cancel-me"),
            "cancelled tool call sent a stale response: {responses:?}"
        );
        assert!(controller.runtime().ctx.canvas.snapshot().active);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn live_voice_turn_delivers_voice_inbox_when_idle_and_suppresses_in_sleep() {
        let dir = TestDir::new("live-inbox");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();

        let session = Arc::new(RecordingMockVoiceSession::new());
        session.push(VoiceEvent::SessionReady);
        session.push(VoiceEvent::ResumeToken("resume-handle-42".into()));
        controller.inject_qa_voice(session.clone());
        let _handle = controller
            .start_live_voice_turn(audio.player(), core_tx, ui_tx, None)
            .unwrap();

        let turn_id = controller.runtime().ctx.sessions.current_turn_id();

        // Wait until live turn loop has subscribed to jobs and processed SessionReady/ResumeToken.
        let deadline = Instant::now() + Duration::from_secs(2);
        while controller.runtime().ctx.sessions.resume_token().as_deref() != Some("resume-handle-42")
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }

        // Enter active thinking state so WHEN_IDLE holds both updates until TurnComplete.
        session.push(VoiceEvent::InputTranscriptComplete(Some("check".into())));
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if matches!(core_rx.try_recv(), Ok(CoreEvent::QuackVoiceThinking)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        // Emit a JobEvent::Ready -> job_inbox_task -> VoiceInbox -> held until TurnComplete.
        let _cancel = controller.runtime().ctx.jobs.register(
            "job-canvas-1",
            "canvas.generate",
            "Space Quiz",
            "Building",
            0.2,
            turn_id,
        );
        controller
            .runtime()
            .ctx
            .jobs
            .mark_ready("job-canvas-1", "Space Quiz");

        // Also queue a CanvasPrompt into VoiceInbox directly (wait >350ms debounce before TurnComplete).
        controller.runtime().ctx.voice_inbox.push_canvas_prompt(
            "sess-1",
            2,
            "Mars tapped",
            json!({ "choice": "mars" }),
        );
        std::thread::sleep(Duration::from_millis(400));
        assert!(
            session.sent_texts().is_empty(),
            "WHEN_IDLE must not interrupt an active turn: {:?}",
            session.sent_texts()
        );

        session.push(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(2);
        while session.sent_texts().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let texts = session.sent_texts();
        assert_eq!(texts.len(), 1, "expected [System Update] injection: {texts:?}");
        assert!(texts[0].contains("[System Update]"), "{texts:?}");
        assert!(texts[0].contains("Space Quiz"), "{texts:?}");
        assert!(texts[0].contains("Mars tapped"), "{texts:?}");

        // Now engage FocusMode::Sleep and verify queued updates are suppressed & cleared.
        let sleep_res = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "focus.set",
            json!({ "mode": "sleep" }),
        );
        assert!(sleep_res.ok, "{}", sleep_res.output);
        let _cancel2 = controller.runtime().ctx.jobs.register(
            "job-canvas-2",
            "canvas.generate",
            "Quiet Story",
            "Building",
            0.2,
            turn_id,
        );
        controller
            .runtime()
            .ctx
            .jobs
            .mark_ready("job-canvas-2", "Quiet Story");
        std::thread::sleep(Duration::from_millis(80));
        session.push(VoiceEvent::TurnComplete);
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(
            session.sent_texts().len(),
            1,
            "Sleep focus must suppress VoiceInbox delivery"
        );
        assert_eq!(controller.runtime().ctx.voice_inbox.pending_count(), 0);

        // Clean EOF preserves the session resume token for the next turn.
        session.close_stream();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if matches!(core_rx.try_recv(), Ok(CoreEvent::QuackVoiceDone { ok: true, .. })) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            controller.runtime().ctx.sessions.resume_token().as_deref(),
            Some("resume-handle-42"),
            "clean turn EOF must preserve resume token"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn live_voice_turn_buffers_oneshot_until_session_ready_and_coalesces_backlog() {
        let dir = TestDir::new("live-oneshot-burst");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();

        let session = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(audio.player(), core_tx, ui_tx, Some("en".into()))
            .unwrap();

        // Push 200 × 20 ms = 4.0 s of one-shot audio (well above the old 64-frame cap) BEFORE
        // `SessionReady` arrives. Zero frames must be dropped and zero sent before setupComplete.
        let frame = vec![42i16; audio::FRAME_SAMPLES];
        for _ in 0..200 {
            handle.push_pcm(&frame);
        }
        assert_eq!(handle.dropped_pcm_frames(), 0);
        std::thread::sleep(Duration::from_millis(60));
        assert!(
            session.sent_pcm_chunks().is_empty(),
            "no realtimeInput audio may be sent before SessionReady"
        );

        // Now deliver SessionReady: backlog must flush in coalesced bursts with zero byte loss.
        session.push(VoiceEvent::SessionReady);
        let expected_bytes = 200 * audio::FRAME_SAMPLES * 2;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let total: usize = session.sent_pcm_chunks().iter().map(Vec::len).sum();
            if total >= expected_bytes {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let chunks = session.sent_pcm_chunks();
        let total: usize = chunks.iter().map(Vec::len).sum();
        assert_eq!(total, expected_bytes, "every one-shot PCM byte must arrive");
        assert!(
            chunks.len() <= 20,
            "200 queued frames must coalesce into <=20 bursts, got {}",
            chunks.len()
        );
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn live_voice_turn_interrupted_flushes_audio_and_keeps_session_open_for_barge_in_reply() {
        let dir = TestDir::new("live-barge-in-duplex");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();

        let session = Arc::new(RecordingMockVoiceSession::new());
        session.push(VoiceEvent::SessionReady);
        session.push(VoiceEvent::OutputTranscript("Let me tell you a long story...".into()));
        session.push(VoiceEvent::AudioPcm24k(vec![0u8; 24_000 * 2]));
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(audio.player(), core_tx, ui_tx, None)
            .unwrap();

        let turn_before = controller.runtime().ctx.sessions.current_turn_id();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_speaking = false;
        while Instant::now() < deadline {
            if matches!(core_rx.try_recv(), Ok(CoreEvent::QuackVoiceSpeaking)) {
                saw_speaking = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_speaking, "expected QuackVoiceSpeaking");

        // User talks over Quack -> Gemini emits Interrupted. Session must stay open, advance
        // turn fencing, resume listening, and cleanly serve the next reply on the same socket.
        session.push(VoiceEvent::Interrupted);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_resume = false;
        while Instant::now() < deadline {
            if matches!(core_rx.try_recv(), Ok(CoreEvent::QuackVoiceResumeListening)) {
                saw_resume = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_resume, "Interrupted must resume listening rather than closing the session");
        assert!(!session.is_closed(), "session must stay alive after Interrupted");
        assert!(controller.runtime().ctx.sessions.current_turn_id() > turn_before);

        // Follow-up reply arrives on the same live WebSocket and finishes cleanly.
        session.push(VoiceEvent::OutputTranscript("Timer set for 5 minutes.".into()));
        session.push(VoiceEvent::TurnComplete);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_followup_resume = false;
        while Instant::now() < deadline {
            if matches!(core_rx.try_recv(), Ok(CoreEvent::QuackVoiceResumeListening)) {
                saw_followup_resume = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_followup_resume, "follow-up turn after barge-in must complete on same session");
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn live_voice_finish_idle_and_go_away_preserve_resume_token_while_cancel_clears_it() {
        let dir = TestDir::new("live-idle-resume");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();

        // 1. Quiet idle timeout (`finish_idle`) preserves resume token.
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());
        session.push(VoiceEvent::SessionReady);
        session.push(VoiceEvent::ResumeToken("keep-me-idle".into()));
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(audio.player(), core_tx, ui_tx, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while controller.runtime().ctx.sessions.resume_token().as_deref() != Some("keep-me-idle")
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        handle.finish_idle(&controller);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !session.is_closed() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            controller.runtime().ctx.sessions.resume_token().as_deref(),
            Some("keep-me-idle"),
            "finish_idle must preserve resume token for follow-up wakes"
        );

        // 2. GoAway rotates cleanly at TurnComplete while preserving resume token.
        let (core_tx2, core_rx2) = std::sync::mpsc::channel();
        let (ui_tx2, _ui_rx2) = std::sync::mpsc::channel();
        let session2 = Arc::new(RecordingMockVoiceSession::new());
        session2.push(VoiceEvent::SessionReady);
        session2.push(VoiceEvent::ResumeToken("rotate-handle-99".into()));
        session2.push(VoiceEvent::GoAway { time_left_ms: Some(15_000) });
        session2.push(VoiceEvent::TurnComplete);
        controller.inject_qa_voice(session2.clone());
        let _handle2 = controller
            .start_live_voice_turn(audio.player(), core_tx2, ui_tx2, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut done_ok = false;
        while Instant::now() < deadline {
            if matches!(core_rx2.try_recv(), Ok(CoreEvent::QuackVoiceDone { ok: true, .. })) {
                done_ok = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(done_ok, "GoAway must rotate cleanly at TurnComplete");
        assert_eq!(
            controller.runtime().ctx.sessions.resume_token().as_deref(),
            Some("rotate-handle-99")
        );

        // 3. Explicit cancel clears resume token.
        let (core_tx3, _core_rx3) = std::sync::mpsc::channel();
        let (ui_tx3, _ui_rx3) = std::sync::mpsc::channel();
        let session3 = Arc::new(RecordingMockVoiceSession::new());
        session3.push(VoiceEvent::SessionReady);
        controller.inject_qa_voice(session3.clone());
        let handle3 = controller
            .start_live_voice_turn(audio.player(), core_tx3, ui_tx3, None)
            .unwrap();
        handle3.cancel(&controller);
        assert!(controller.runtime().ctx.sessions.resume_token().is_none());
    }
}

#[cfg(test)]
mod startup_welcome_tests {
    use super::*;

    #[test]
    fn startup_chime_decodes_and_builds_normalized_60hz_rms_envelope() {
        let (clip, rms_bins) =
            decode_startup_chime().expect("embedded startup chime WAV must decode");
        let duration_secs = clip.samples.len() as f32 / audio::OUTPUT_RATE as f32;
        assert!(
            (1.0..=2.5).contains(&duration_secs),
            "unexpected chime duration: {duration_secs:.3} s"
        );
        assert!(
            rms_bins.len() >= 60,
            "expected >= 60 RMS bins at 60 Hz, got {}",
            rms_bins.len()
        );
        let peak = rms_bins.iter().copied().fold(0.0_f32, f32::max);
        assert!(
            peak > 0.7 && peak <= 1.0,
            "expected normalized RMS peak in (0.7, 1.0], got {peak:.3}"
        );
        let tail = *rms_bins.last().expect("non-empty RMS bins");
        assert!(
            tail < 0.35,
            "expected chime tail to decay below 0.35, got {tail:.3}"
        );
    }

    #[cfg(feature = "fbdev")]
    #[test]
    fn startup_welcome_honors_allow_flag_sleep_focus_and_tap_dismiss() {
        use crate::ui::renderer::{Kind, prepare_fb};

        let base = std::env::temp_dir().join(format!(
            "quack-startup-welcome-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let mut config = Config::default();
        config.paths.state_dir = base.display().to_string();
        config.audio.backend = "null".into();

        let controller = QuackApplianceController::from_config_with_override(&config, None).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &prepared.screen;
        let phase = crate::core::Phase::Home;
        let mut driver = QuackUiDriver::new(controller.clone(), audio.player(), core_tx);
        driver.wire_callbacks(screen);
        driver.sync_now(screen);

        // 1. Disallowed animation returns false and leaves state empty.
        assert!(!driver.begin_startup_welcome(screen, false));
        assert!(driver.startup_welcome.is_none());

        // 2. Allowed with FocusMode::Off starts welcome and plays chime (unless QUACK_SILENT_STARTUP is set).
        let focus_off = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "focus.set",
            json!({ "mode": "off" }),
        );
        assert!(focus_off.ok, "{}", focus_off.output);
        let vol_res = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "settings.patch",
            json!({ "volume": 60 }),
        );
        assert!(vol_res.ok, "{}", vol_res.output);
        assert!(driver.begin_startup_welcome(screen, true));
        assert!(driver.startup_welcome.is_some());
        if !startup_audio_silenced() {
            assert!(
                driver
                    .startup_welcome
                    .as_ref()
                    .and_then(|s| s.source)
                    .is_some(),
                "FocusMode::Off with volume > 0 must start chime playback"
            );
        }

        driver.poll(screen, phase);
        assert!(driver.startup_welcome.is_some());

        // Simulating tap-dismiss clears startup_welcome on next poll.
        driver.startup_dismissed.store(true, Ordering::Release);
        driver.poll(screen, phase);
        assert!(driver.startup_welcome.is_none());

        // 3. FocusMode::Sleep suppresses startup welcome entirely.
        let sleep_res = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "focus.set",
            json!({ "mode": "sleep" }),
        );
        assert!(sleep_res.ok, "{}", sleep_res.output);
        assert!(!driver.begin_startup_welcome(screen, true));
        assert!(driver.startup_welcome.is_none());

        // 4. FocusMode::DoNotDisturb runs visual welcome silently (source is None).
        let dnd_res = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "focus.set",
            json!({ "mode": "dnd" }),
        );
        assert!(dnd_res.ok, "{}", dnd_res.output);
        assert!(driver.begin_startup_welcome(screen, true));
        assert!(driver.startup_welcome.is_some());
        assert!(
            driver
                .startup_welcome
                .as_ref()
                .and_then(|s| s.source)
                .is_none(),
            "FocusMode::DoNotDisturb must keep startup chime silent"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod wave2_bridge_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn crafted_png_header(width: u32, height: u32) -> Vec<u8> {
        fn crc32(data: &[u8]) -> u32 {
            let mut crc = 0xffff_ffffu32;
            for &b in data {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    let mask = (crc & 1).wrapping_neg();
                    crc = (crc >> 1) ^ (0xedb8_8320 & mask);
                }
            }
            !crc
        }
        let mut out = vec![137, 80, 78, 71, 13, 10, 26, 10];
        let mut ihdr = Vec::with_capacity(17);
        ihdr.extend_from_slice(b"IHDR");
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        out.extend_from_slice(&13u32.to_be_bytes());
        out.extend_from_slice(&ihdr);
        out.extend_from_slice(&crc32(&ihdr).to_be_bytes());
        out
    }

    #[test]
    fn ui_dirty_wake_coalesces_until_drained() {
        let base = std::env::temp_dir().join(format!(
            "quack-ui-dirty-wake-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let mut config = Config::default();
        config.paths.state_dir = base.display().to_string();
        let runtime = QuackRuntimeConfig::new(base.clone());
        let controller =
            QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();

        assert!(controller.take_ui_dirty());
        assert!(!controller.take_ui_dirty());

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        controller.set_ui_wake_callback(Box::new(move || {
            wakes_cb.fetch_add(1, Ordering::AcqRel);
        }));
        assert_eq!(wakes.load(Ordering::Acquire), 0);

        for _ in 0..10 {
            controller.mark_ui_dirty();
        }
        assert_eq!(
            wakes.load(Ordering::Acquire),
            1,
            "rapid mark_ui_dirty calls must coalesce into a single wake until drained"
        );

        assert!(controller.take_ui_dirty());
        assert!(!controller.take_ui_dirty());

        controller.mark_ui_dirty();
        controller.mark_ui_dirty();
        assert_eq!(
            wakes.load(Ordering::Acquire),
            2,
            "take_ui_dirty must re-arm the wake coalescer"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn decode_pack_image_reads_once_and_enforces_bounds() {
        let dir = std::env::temp_dir().join(format!(
            "quack-decode-pack-image-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Valid image larger than target bounds is downscaled cleanly.
        let valid_path = dir.join("valid.png");
        image::RgbaImage::from_pixel(600, 400, image::Rgba([20, 40, 80, 255]))
            .save(&valid_path)
            .unwrap();
        let decoded = decode_pack_image(&valid_path, (300, 188)).expect("valid image decodes");
        assert!(decoded.width <= 300 && decoded.height <= 188);
        assert_eq!(
            decoded.pixels.len(),
            decoded.width as usize * decoded.height as usize * 4
        );

        // 2. Single-dimension decompression bomb (> 12,000 px) is rejected before pixel decode.
        let wide_path = dir.join("too-wide.png");
        std::fs::write(&wide_path, crafted_png_header(MAX_DECODE_IMAGE_DIM + 1, 100)).unwrap();
        assert!(decode_pack_image(&wide_path, (300, 188)).is_none());

        // 3. Total pixel decompression bomb (> 64 MP) is rejected before pixel decode.
        let mp_path = dir.join("too-many-pixels.png");
        std::fs::write(&mp_path, crafted_png_header(9_000, 9_000)).unwrap();
        assert!(decode_pack_image(&mp_path, (300, 188)).is_none());

        // 4. File exceeding the 32 MiB byte cap is rejected without reading unbounded bytes.
        let huge_path = dir.join("too-large.png");
        {
            let file = std::fs::File::create(&huge_path).unwrap();
            file.set_len(MAX_PACK_IMAGE_FILE_BYTES + 1).unwrap();
        }
        assert!(decode_pack_image(&huge_path, (300, 188)).is_none());

        // 5. Missing file returns None.
        assert!(decode_pack_image(&dir.join("missing.png"), (300, 188)).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_chime_cache_reuses_shared_clip_and_envelope() {
        let (clip_a, rms_a) = decode_startup_chime().expect("first decode succeeds");
        let (clip_b, rms_b) = decode_startup_chime().expect("cached decode succeeds");
        assert!(Arc::ptr_eq(&clip_a, &clip_b));
        assert!(Arc::ptr_eq(&rms_a, &rms_b));
    }
}
