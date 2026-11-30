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
#[path = "../canvas_ui.rs"]
mod canvas_ui;
#[path = "../screensaver_ui.rs"]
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

mod callbacks;
mod config;
mod driver;
mod home;
mod media;
mod presence_ui;
mod qa;
mod startup;
#[cfg(test)]
mod tests;
mod ui_sync;
mod voice;
mod wake;
mod weather;

pub use self::driver::QuackUiDriver;
pub use self::startup::STARTUP_WELCOME_DURATION_SECS;
pub use self::voice::{
    DirectVoiceTurnOutcome, LIVE_VOICE_MAX_BURST_BYTES, LIVE_VOICE_PCM_CHANNEL_CAPACITY,
    LiveVoiceTurnHandle,
};

use self::config::*;
use self::home::*;
use self::media::*;
use self::qa::*;
use self::startup::*;
use self::ui_sync::*;
use self::voice::*;
use self::wake::*;
use self::weather::*;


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
        let qa_fixtures_enabled = std::env::var_os("QUACK_QA_FIXTURES").is_some()
            || std::env::var_os("HOME_COMPANION_QA_FIXTURES").is_some();
        #[cfg(feature = "qa")]
        let qa_home_fixture = (qa_fixtures_enabled
            && !runtime.home_configured())
            .then(|| Arc::new(crate::quack_qa::QaDemoHomeAdapter::new()));
        #[cfg(feature = "qa")]
        if qa_fixtures_enabled {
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
            camera: if production {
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
        if (std::env::var_os("QUACK_QA_FIXTURES").is_some()
            || std::env::var_os("HOME_COMPANION_QA_FIXTURES").is_some()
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
