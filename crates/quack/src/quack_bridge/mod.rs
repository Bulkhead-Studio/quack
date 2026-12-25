// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Project Quack pure-Rust appliance bridge: connects `quack-agent`'s unified `QuackRuntime`,
//! direct realtime `VoiceSession` loop, and inbound Streamable HTTP MCP server to the Slint
//! `Screen` (`CompanionWindow`).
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

use audio::{Clip, Player, SourceId, StreamFormat};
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
use quack_agent::trace::ActiveTurnTimer;
use quack_agent::voice::{
    VoiceConnectOptions, VoiceEvent, VoiceSession, VoiceSessionConfig, connect_voice_session,
    voice_tool_definitions,
};
use quack_agent::youtube::{
    YouTubeDeviceFlowConfig, YouTubeService, YouTubeStatus, YouTubeViewerBackend,
};
use serde_json::{Value, json};
use slint::Image;

use crate::camera_ui::CameraPrivacyMonitor;
use crate::config::{Config, FocusCfg, QuackWakeCfg};
#[path = "../canvas_ui.rs"]
mod canvas_ui;
#[path = "../screensaver_ui.rs"]
mod screensaver_ui;
use crate::core::{CoreEvent, MicControl, UiCommand, UiEvent};
use crate::presence::{self, PresenceConfig, PresenceRoster};
use crate::ui::auto_presence::{
    AutoPresenceEngine, AutoPresenceSourceKind, PresenceAction, PresenceContext, PresencePolicy,
    PresenceSignal, PresenceZone, default_sources,
};
use crate::ui::bidi::wrap_rtl_isolate;
use crate::ui::sounds_bench::DecodedRgba;
use crate::ui::{
    CardView, HomeControlSheetView, HomeSceneView, HomeTileView, JobCardView,
    MusicView, QuackAutoPresenceView, QuackSettingsView, QuackWeatherDayView,
    QuackWeatherDayReadingsView, QuackWeatherHourView, QuackWeatherView, Screen, SoundPackTileView, TimerLineView,
    WakeEnrollView, WakePresetItemView, WakeWordItemView, WakeWordsPageView, YouTubeVideoView,
};
use crate::wake_enroll::WakeEnrollController;

mod callbacks;
mod config;
mod driver;
mod home;
mod media;
pub mod prefetch;
mod presence_ui;
mod qa;
mod recording;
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
    pub(crate) fn new(initial_dirty: bool) -> Self {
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

#[derive(Debug, Clone, Copy)]
pub(super) struct HomeTileError {
    pub(super) seq: u64,
    pub(super) expires_at: Instant,
}

/// Reversible action stored alongside a committed voice tool pill for 1-tap Undo (`#47`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VoiceToolUndoAction {
    HomeRevert {
        entity_id: String,
        previous_state: String,
        previous_brightness_pct: Option<u64>,
    },
    SettingsUndo,
    TimerCancel {
        timer_id: String,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct VoiceToolPillState {
    pub(crate) text: String,
    pub(crate) ok: bool,
    pub(crate) undo_action: Option<VoiceToolUndoAction>,
    pub(crate) expires_at: Instant,
}

enum TouchCommand {
    Scene(home::SceneCommand),
    Invoke(&'static str, Value),
    YoutubeNav {
        tool: &'static str,
        args: Value,
        offline_cancel_rx: tokio::sync::watch::Receiver<u64>,
        enqueue_external_stop_rev: u64,
    },
    #[cfg_attr(not(any(test, feature = "qa")), allow(dead_code))]
    Fence(tokio::sync::oneshot::Sender<()>),
    #[cfg(test)]
    Pause(Arc<tokio::sync::Notify>, tokio::sync::oneshot::Sender<()>),
}

fn slider_patch_key(tool: &str, args: &Value) -> Option<&'static str> {
    if tool != "settings.patch" {
        return None;
    }
    let map = args.as_object()?;
    if map.len() != 1 {
        return None;
    }
    if map.contains_key("volume") {
        Some("volume")
    } else if map.contains_key("brightness") {
        Some("brightness")
    } else {
        None
    }
}

/// Top-level Project Quack controller owning the shared Tokio runtime, `QuackRuntime`,
/// optional inbound MCP HTTP server handle, and UI projection state.
pub struct QuackApplianceController {
    tokio_rt: tokio::runtime::Runtime,
    runtime: Arc<QuackRuntime>,
    model: String,
    api_key_env: String,
    voice_cfg: crate::config::QuackVoiceCfg,
    voice_provider_cooldowns: Arc<Mutex<HashMap<quack_agent::VoiceProviderKind, Instant>>>,
    grok_standby: quack_agent::GrokStandby,
    local_ai_config_fingerprint: Mutex<Option<String>>,
    language: String,
    device_room: String,
    characters_dir: PathBuf,
    packs_dir: PathBuf,
    airplay_device_name: String,
    airplay_duck: f32,
    airplay_hls_enabled: bool,
    ui_dirty: UiDirtyWake,
    mcp_server: Mutex<Option<(SocketAddr, tokio::task::JoinHandle<()>)>>,
    active_lyrics: Arc<Mutex<Option<ActiveLyricsState>>>,
    airplay_music: Arc<Mutex<Option<crate::airplay::NowPlaying>>>,
    airplay_session_seq: Arc<AtomicU64>,
    airplay_cleared_seq: Arc<AtomicU64>,
    airplay_mirror_seq: Arc<AtomicU64>,
    airplay_mirror_seen_seq: Arc<AtomicU64>,
    #[cfg(test)]
    pub(crate) before_airplay_teardown_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    music_native_player: Mutex<Option<Arc<crate::music::NativeAudioPlayer>>>,
    pub(crate) voice_speaking: Arc<AtomicBool>,
    pub(crate) voice_audio_streams: Arc<std::sync::atomic::AtomicUsize>,
    game_audio_active: AtomicBool,
    voice_in_conversation: AtomicBool,
    live_turns: Arc<Mutex<usize>>,
    voice_tool_pill: Arc<Mutex<Option<VoiceToolPillState>>>,
    camera: Option<CameraPrivacyMonitor>,
    voice_sound_boundary: Arc<AtomicU64>,
    dial: Arc<Mutex<Option<crate::dial::DialServer>>>,
    handled_youtube_stop_revision: Arc<AtomicU64>,
    youtube_player: Mutex<Option<crate::youtube_player::YouTubePlayer>>,
    youtube_lounge: Mutex<Option<Arc<crate::youtube_lounge::YouTubeLounge>>>,
    spotify: Mutex<Option<crate::music::SpotifyConnectSupervisor>>,
    camera_touch: Mutex<HashMap<String, bool>>,
    active_home_sheet: Mutex<Option<String>>,
    home_tile_errors: Arc<Mutex<HashMap<String, HomeTileError>>>,
    home_error_version: Arc<AtomicU64>,
    home_recent_order: Mutex<Vec<String>>,
    home_event_threads: Mutex<Vec<(std::thread::JoinHandle<()>, Arc<AtomicBool>)>>,
    roster: Arc<Mutex<Option<PresenceRoster>>>,
    presence_config: PresenceConfig,
    focus_config: FocusCfg,
    state_dir: PathBuf,
    character_dir: PathBuf,
    configured_wake_model: String,
    wake_cfg: QuackWakeCfg,
    wake_detector_cfg: wakeword::DetectorConfig,
    wake_models: Arc<Mutex<Vec<crate::wake_models::WakeWordModelInfo>>>,
    whisper_wake_pack: Arc<Mutex<Option<wakeword::WhisperWakePack>>>,
    wake_catalog: Mutex<Option<wake::WakeCatalog>>,
    wake_reload_generation: Arc<AtomicU64>,
    wake_mic: Mutex<Option<Arc<MicControl>>>,
    wake_enroll: Arc<Mutex<Option<Arc<WakeEnrollController>>>>,
    wake_toast: Arc<Mutex<Option<(String, Instant)>>>,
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
    qa_close_on_terminal_turn: AtomicBool,
    #[cfg(feature = "qa")]
    qa_home_fixture: Option<Arc<crate::quack_qa::QaDemoHomeAdapter>>,
    qa_silence_seq: Mutex<u64>,
    sounds_library_query: Mutex<quack_agent::pack_index::PackLibraryQuery>,
    touch_tx: tokio::sync::mpsc::UnboundedSender<TouchCommand>,
    offline_nav_cancel: Arc<tokio::sync::watch::Sender<u64>>,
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
        let mut rt_cfg = match override_rt_cfg {
            Some(c) => c,
            None => build_runtime_config(cfg, &characters_dir)?,
        };
        if rt_cfg.room.is_none() {
            let trimmed = cfg.quack.room.trim();
            if !trimmed.is_empty() {
                rt_cfg.room = Some(trimmed.to_string());
            }
        }
        let runtime = QuackRuntime::new(rt_cfg)?;
        let initial_packs_fp = media::packs_dir_fingerprint(&packs_dir);
        discover_local_sound_packs(&packs_dir, &runtime);
        #[cfg(feature = "qa")]
        let qa_fixtures_enabled = config::qa_fixtures_enabled();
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
            tokio::sync::mpsc::unbounded_channel::<TouchCommand>();
        let (offline_nav_cancel_raw, _) = tokio::sync::watch::channel(0u64);
        let offline_nav_cancel = Arc::new(offline_nav_cancel_raw);
        let touch_runtime = Arc::clone(&runtime);
        let ui_dirty = UiDirtyWake::new(true);
        let touch_dirty = ui_dirty.clone();
        let photos_setup_requested = Arc::new(AtomicBool::new(false));
        let touch_photos_setup = Arc::clone(&photos_setup_requested);
        let home_tile_errors: Arc<Mutex<HashMap<String, HomeTileError>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let home_error_version = Arc::new(AtomicU64::new(0));
        let touch_home_errors = Arc::clone(&home_tile_errors);
        let touch_home_error_version = Arc::clone(&home_error_version);
        let touch_home_error_seq = Arc::new(AtomicU64::new(0));
        tokio_rt.spawn(async move {
            let mut pending: Option<TouchCommand> = None;
            let entity_locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let in_flight_async = Arc::new(AtomicU64::new(0));
            let in_flight_notify = Arc::new(tokio::sync::Notify::new());
            // Scenes share one acknowledgement history, even when their entity IDs differ.
            let (scene_tx, mut scene_rx) = tokio::sync::mpsc::unbounded_channel();
            let scene_runtime = Arc::clone(&touch_runtime);
            let scene_dirty = touch_dirty.clone();
            let scene_count = Arc::clone(&in_flight_async);
            let scene_notify = Arc::clone(&in_flight_notify);
            tokio::spawn(async move {
                while let Some(command) = scene_rx.recv().await {
                    home::apply_scene_command(&scene_runtime, command).await;
                    scene_dirty.mark();
                    if scene_count.fetch_sub(1, Ordering::AcqRel) == 1 {
                        scene_notify.notify_one();
                    }
                }
            });
            // One FIFO worker preserves tap order across catalog calls. Offline stops cancel
            // queued/in-flight navigation from enqueue time, while superseding FIFO taps cancel
            // only earlier navigation already handed off to the nav worker.
            let (nav_tx, mut nav_rx) = tokio::sync::mpsc::unbounded_channel::<(
                &'static str,
                Value,
                tokio::sync::watch::Receiver<u64>,
                tokio::sync::watch::Receiver<u64>,
                u64,
            )>();
            let (fifo_nav_cancel, _fifo_nav_cancel_rx) = tokio::sync::watch::channel(0u64);
            let youtube_nav_lock = Arc::new(tokio::sync::Mutex::new(()));
            let nav_lock = Arc::clone(&youtube_nav_lock);
            let nav_runtime = Arc::clone(&touch_runtime);
            let nav_dirty = touch_dirty.clone();
            let nav_count = Arc::clone(&in_flight_async);
            let nav_notify = Arc::clone(&in_flight_notify);
            tokio::spawn(async move {
                while let Some((
                    tool,
                    args,
                    mut offline_cancelled,
                    mut fifo_cancelled,
                    expected_stop_rev,
                )) = nav_rx.recv().await
                {
                    let _guard = nav_lock.lock().await;
                    if !offline_cancelled.has_changed().unwrap_or(true)
                        && !fifo_cancelled.has_changed().unwrap_or(true)
                        && nav_runtime.ctx.youtube.stop_revision() == expected_stop_rev
                    {
                        tokio::select! {
                            biased;
                            _ = offline_cancelled.changed() => {}
                            _ = fifo_cancelled.changed() => {}
                            result = quack_agent::youtube::scope_play_expected_stop_rev(
                                expected_stop_rev,
                                nav_runtime.invoke(CallerPrincipal::TouchUi, tool, args),
                            ) => {
                                if !result.ok {
                                    eprintln!("quack: {tool}: {}", result.output);
                                }
                                nav_dirty.mark();
                            }
                        }
                    }
                    if nav_count.fetch_sub(1, Ordering::AcqRel) == 1 {
                        nav_notify.notify_one();
                    }
                }
            });
            loop {
                let first = match pending.take() {
                    Some(cmd) => cmd,
                    None => match touch_rx.recv().await {
                        Some(cmd) => cmd,
                        None => break,
                    },
                };
                let (tool, mut args) = match first {
                    TouchCommand::Scene(command) => {
                        in_flight_async.fetch_add(1, Ordering::AcqRel);
                        if scene_tx.send(command).is_err() {
                            in_flight_async.fetch_sub(1, Ordering::AcqRel);
                        }
                        continue;
                    }
                    TouchCommand::Fence(reply) => {
                        while in_flight_async.load(Ordering::Acquire) > 0 {
                            in_flight_notify.notified().await;
                        }
                        let _ = reply.send(());
                        continue;
                    }
                    #[cfg(test)]
                    TouchCommand::Pause(release, ack) => {
                        let _ = ack.send(());
                        release.notified().await;
                        continue;
                    }
                    TouchCommand::YoutubeNav {
                        tool,
                        args,
                        offline_cancel_rx,
                        enqueue_external_stop_rev,
                    } => {
                        if offline_cancel_rx.has_changed().unwrap_or(true) {
                            continue;
                        }
                        let fifo_cancel_rx = fifo_nav_cancel.subscribe();
                        let (expected_stop_rev, cur_ext_stop_rev) =
                            touch_runtime.ctx.youtube.stop_revisions();
                        if cur_ext_stop_rev != enqueue_external_stop_rev
                            || offline_cancel_rx.has_changed().unwrap_or(true)
                        {
                            continue;
                        }
                        in_flight_async.fetch_add(1, Ordering::AcqRel);
                        if nav_tx
                            .send((
                                tool,
                                args,
                                offline_cancel_rx,
                                fifo_cancel_rx,
                                expected_stop_rev,
                            ))
                            .is_err()
                        {
                            in_flight_async.fetch_sub(1, Ordering::AcqRel);
                            eprintln!("quack: YouTube navigation worker closed");
                        }
                        continue;
                    }
                    TouchCommand::Invoke(tool, args) => (tool, args),
                };
                let is_youtube_superseding_tap = tool == "media.stop"
                    || (tool == "youtube.control"
                        && matches!(args["action"].as_str(), Some("stop" | "browse" | "next" | "previous")))
                    || (tool == "app.open" && args["app"].as_str() != Some("youtube"))
                    || matches!(
                        tool,
                        "sounds.play"
                            | "sounds.replay"
                            | "sounds.different"
                            | "sounds.ambient"
                            | "music.play"
                    );
                if is_youtube_superseding_tap {
                    fifo_nav_cancel.send_modify(|g| *g = g.wrapping_add(1));
                    // A cancelled tool may be finishing a synchronous state commit.
                    // Wait only for that commit before applying the superseding tap.
                    drop(youtube_nav_lock.lock().await);
                }
                // Execute Home commands concurrently across distinct entities (while keeping
                // same-entity taps strictly serialized) so a slow Zigbee/cloud entity never
                // queues unrelated tile taps past their optimistic window.
                if tool == "home.set" {
                    let entity_key = args
                        .get("entity_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if !entity_key.is_empty()
                        && touch_home_errors.lock().unwrap().remove(&entity_key).is_some()
                    {
                        touch_home_error_version.fetch_add(1, Ordering::Release);
                    }
                    let entity_lock = {
                        let mut locks = entity_locks.lock().unwrap();
                        Arc::clone(
                            locks
                                .entry(entity_key.clone())
                                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
                        )
                    };
                    let rt = Arc::clone(&touch_runtime);
                    let dirty = touch_dirty.clone();
                    let errors = Arc::clone(&touch_home_errors);
                    let err_ver = Arc::clone(&touch_home_error_version);
                    let err_seq = Arc::clone(&touch_home_error_seq);
                    let in_flight = Arc::clone(&in_flight_async);
                    let notify = Arc::clone(&in_flight_notify);
                    in_flight.fetch_add(1, Ordering::AcqRel);
                    tokio::spawn(async move {
                        let _guard = entity_lock.lock().await;
                        let result = rt.invoke(CallerPrincipal::TouchUi, tool, args).await;
                        if !result.ok {
                            eprintln!("quack: {tool}: {}", result.output);
                            if !entity_key.is_empty() {
                                let seq = err_seq.fetch_add(1, Ordering::AcqRel) + 1;
                                err_ver.fetch_add(1, Ordering::Release);
                                errors.lock().unwrap().insert(
                                    entity_key,
                                    HomeTileError {
                                        seq,
                                        expires_at: Instant::now() + Duration::from_secs(4),
                                    },
                                );
                            }
                        } else if result
                            .output
                            .get("pending_confirmation")
                            .and_then(Value::as_bool)
                            == Some(true)
                        {
                            // Async device accepted command; schedule one bounded safety-net
                            // refresh in case HA WebSocket is unavailable.
                            let refresh_ctx = Arc::clone(&rt.ctx);
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(2500)).await;
                                refresh_ctx.home_refresh.notify_one();
                            });
                        }
                        dirty.mark();
                        if in_flight.fetch_sub(1, Ordering::AcqRel) == 1 {
                            notify.notify_one();
                        }
                    });
                    continue;
                }
                // Coalesce back-to-back single-slider `settings.patch` ticks (volume or
                // brightness) so rapid drags do not queue hundreds of serialized flash writes
                // that outlive the gesture and overwrite later state changes.
                if let Some(slider_key) = slider_patch_key(tool, &args) {
                    while let Ok(next) = touch_rx.try_recv() {
                        match next {
                            TouchCommand::Invoke(next_tool, next_args)
                                if slider_patch_key(next_tool, &next_args) == Some(slider_key) =>
                            {
                                args = next_args;
                            }
                            other => {
                                pending = Some(other);
                                break;
                            }
                        }
                    }
                }
                let volume_only = slider_patch_key(tool, &args) == Some("volume");
                let result = if is_youtube_superseding_tap {
                    quack_agent::youtube::scope_touch_fifo_stop(touch_runtime.invoke(
                        CallerPrincipal::TouchUi,
                        tool,
                        args,
                    ))
                    .await
                } else {
                    touch_runtime
                        .invoke(CallerPrincipal::TouchUi, tool, args)
                        .await
                };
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
        let mut effective_presence = cfg.quack.presence.clone();
        if effective_presence.guest_entity.is_none() && cfg.has_enabled_keel_provider() {
            effective_presence.guest_entity =
                Some(quack_agent::KEEL_GUEST_MODE_ENTITY_ID.to_string());
        }
        let initial_roster = PresenceRoster::from_entities(
            std::iter::empty(),
            &[],
            &effective_presence,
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
            qa_close_on_terminal_turn: AtomicBool::new(false),
            #[cfg(feature = "qa")]
            qa_home_fixture,
            qa_silence_seq: Mutex::new(0),
            sounds_library_query: Mutex::new(quack_agent::pack_index::PackLibraryQuery::default()),
            tokio_rt,
            runtime,
            model: cfg.quack.model.clone(),
            api_key_env: cfg.quack.api_key_env.clone(),
            voice_cfg: cfg.quack.voice.clone(),
            voice_provider_cooldowns: Arc::new(Mutex::new(HashMap::new())),
            grok_standby: Default::default(),
            local_ai_config_fingerprint: Mutex::new(None),
            language,
            device_room: cfg.quack.room.trim().to_string(),
            characters_dir,
            packs_dir,
            airplay_device_name: cfg.satellite.name.clone(),
            airplay_duck: cfg.airplay.duck,
            airplay_hls_enabled: cfg.airplay.enabled
                && cfg.airplay.hls != crate::airplay::HlsMode::Off,
            ui_dirty,
            touch_tx,
            offline_nav_cancel,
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
            active_lyrics: Arc::new(Mutex::new(None)),
            airplay_music: Arc::new(Mutex::new(None)),
            airplay_session_seq: Arc::new(AtomicU64::new(0)),
            airplay_cleared_seq: Arc::new(AtomicU64::new(0)),
            airplay_mirror_seq: Arc::new(AtomicU64::new(0)),
            airplay_mirror_seen_seq: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            before_airplay_teardown_hook: Mutex::new(None),
            music_native_player: Mutex::new(None),
            roster: Arc::new(Mutex::new(Some(initial_roster))),
            presence_config: effective_presence,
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
            whisper_wake_pack: Arc::new(Mutex::new(wakeword::find_whisper_wake_pack(
                Some(&cfg.state_dir()),
                Some(Path::new(&cfg.character.dir)),
            ))),
            wake_catalog: Mutex::new(None),
            wake_reload_generation: Arc::new(AtomicU64::new(0)),
            wake_mic: Mutex::new(None),
            wake_enroll: Arc::new(Mutex::new(None)),
            wake_toast: Arc::new(Mutex::new(None)),
            voice_speaking: Arc::new(AtomicBool::new(false)),
            voice_audio_streams: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            game_audio_active: AtomicBool::new(false),
            voice_in_conversation: AtomicBool::new(false),
            live_turns: Arc::new(Mutex::new(0)),
            voice_tool_pill: Arc::new(Mutex::new(None)),
            voice_sound_boundary: Arc::new(AtomicU64::new(0)),
            dial: Arc::new(Mutex::new(None)),
            handled_youtube_stop_revision: Arc::new(AtomicU64::new(0)),
            youtube_player: Mutex::new(None),
            youtube_lounge: Mutex::new(None),
            spotify: Mutex::new(None),
            camera_touch: Mutex::new(HashMap::new()),
            active_home_sheet: Mutex::new(None),
            home_tile_errors,
            home_error_version,
            home_recent_order: Mutex::new(Vec::new()),
            home_event_threads: Mutex::new(Vec::new()),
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
        // Hot-discover packs synced asynchronously after boot (e.g., `quack-sound-packs.service`
        // or `SameHome` peer sync) without blocking the Slint UI thread or requiring a restart.
        {
            let watch_dir = controller.packs_dir.clone();
            let watch_rt = Arc::downgrade(&controller.runtime);
            let watch_dirty = controller.ui_dirty.clone();
            controller.tokio_rt.spawn(async move {
                let mut last_fp = initial_packs_fp;
                let mut tick = tokio::time::interval(Duration::from_secs(10));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                tick.tick().await;
                loop {
                    tick.tick().await;
                    let Some(rt) = watch_rt.upgrade() else {
                        break;
                    };
                    let dir = watch_dir.clone();
                    let prev_fp = last_fp;
                    if let Ok((changed, next_fp)) = tokio::task::spawn_blocking(move || {
                        let mut fp = prev_fp;
                        let changed = media::resync_local_sound_packs_if_changed(&dir, &rt, &mut fp);
                        (changed, fp)
                    })
                    .await
                    {
                        last_fp = next_fp;
                        if changed {
                            watch_dirty.mark();
                        }
                    }
                }
            });
        }
        controller.start_home_refresh(production.then(|| cfg.clone()));
        controller.start_camera_discovery(cfg, production);
        if (config::qa_fixtures_enabled() || cfg!(feature = "simulator"))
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
            if production && !controller.runtime.ctx.weather.has_configured_sources() {
                let (ha_url, ha_token) = discover_ha_weather_credentials(cfg);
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
            wake_reload_generation: Arc::clone(&controller.wake_reload_generation),
            wake_enroll: Arc::clone(&controller.wake_enroll),
            runtime: Arc::clone(&controller.runtime),
            ui_dirty: controller.ui_dirty.clone(),
        }));
        if production {
            let weak_rt = Arc::downgrade(&controller.runtime);
            crate::airplay::set_default_kids_mode_blocker(Some(Arc::new(move || {
                weak_rt
                    .upgrade()
                    .is_some_and(|rt| rt.ctx.youtube_policy.should_block_external_receivers())
            })));
        }
        Ok(controller)
    }

    pub(crate) fn qa_silence_lock(&self) -> std::sync::MutexGuard<'_, u64> {
        self.qa_silence_seq
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(any(test, feature = "qa"))]
    pub(crate) fn bump_qa_silence_seq(&self) -> u64 {
        let mut guard = self.qa_silence_lock();
        *guard += 1;
        *guard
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

    pub(crate) fn ensure_youtube_player(&self, audio: Option<Player>) -> crate::youtube_player::YouTubePlayer {
        let mut slot = self.youtube_player.lock().unwrap();
        if let Some(ref player) = *slot {
            if let Some(a) = audio {
                player.set_audio_player(a);
            }
            return player.clone();
        }
        let dirty = self.ui_dirty.clone();
        let player = crate::youtube_player::YouTubePlayer::new(
            self.state_dir.clone(),
            Arc::clone(&self.runtime.ctx.youtube),
            audio,
            self.tokio_rt.handle().clone(),
            self.airplay_duck,
            Arc::new(move || dirty.mark()),
        )
        .with_policy_and_history(
            Arc::clone(&self.runtime.ctx.youtube_policy),
            Arc::clone(&self.runtime.ctx.youtube_history),
        );
        *slot = Some(player.clone());
        player
    }

    /// Bind an `airplay::Music` receiver directly to this controller's Kids Mode external-receiver gate.
    pub fn bind_airplay_kids_gate(&self, airplay: &crate::airplay::Music) {
        let policy = Arc::clone(&self.runtime.ctx.youtube_policy);
        airplay.set_kids_mode_blocker(Some(Arc::new(move || {
            policy.should_block_external_receivers()
        })));
    }

    fn stop_competing_media_callback(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
        // Capture only `alive.strong_count()` plus pure leaf handles so firing this callback under
        // `YouTubeService::playback` or `DialServer::state` can never upgrade & drop the last
        // `Arc<QuackApplianceController>` (whose `Drop` acquires `spawn_mu` in `shutdown()`).
        let alive = Arc::downgrade(self);
        let sounds = Arc::clone(&self.runtime.ctx.sounds);
        let ambient = Arc::clone(&self.runtime.ctx.ambient);
        let music = Arc::clone(&self.runtime.ctx.music);
        let airplay_music = Arc::clone(&self.airplay_music);
        let airplay_session_seq = Arc::clone(&self.airplay_session_seq);
        let airplay_cleared_seq = Arc::clone(&self.airplay_cleared_seq);
        let active_lyrics = Arc::clone(&self.active_lyrics);
        let settings = Arc::clone(&self.runtime.ctx.settings);
        let dirty_flag = self.ui_dirty.dirty_flag();
        Arc::new(move || {
            if alive.strong_count() == 0 {
                return;
            }
            sounds.close();
            let _ = ambient.stop();
            music.stop_local();
            music.set_external_session(None);
            {
                let mut ap = airplay_music.lock().unwrap();
                let live_seq = airplay_session_seq.load(Ordering::Acquire);
                if live_seq != 0 && ap.as_ref().is_some_and(|s| s.is_audio_session()) {
                    airplay_cleared_seq.fetch_max(live_seq, Ordering::AcqRel);
                }
                *ap = None;
            }
            *active_lyrics.lock().unwrap() = None;
            let _ = settings.set_active_app("youtube");
            dirty_flag.store(true, Ordering::Release);
        })
    }

    pub(crate) fn ensure_youtube_lounge(self: &Arc<Self>) -> Arc<crate::youtube_lounge::YouTubeLounge> {
        let mut slot = self.youtube_lounge.lock().unwrap();
        if let Some(ref lounge) = *slot {
            return Arc::clone(lounge);
        }
        let yt_player = self.ensure_youtube_player(None);
        let device_id = std::fs::read_to_string(self.state_dir.join("dial-device-id"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "quack-lounge-device".to_string());
        let dirty = self.ui_dirty.clone();
        let dirty_for_vol = self.ui_dirty.clone();
        let settings_for_vol = Arc::clone(&self.runtime.ctx.settings);
        let lounge_policy = Arc::clone(&self.runtime.ctx.youtube_policy);
        let volume_handler: crate::youtube_lounge::LoungeVolumeHandler =
            Arc::new(move |volume, delta, muted| {
                let (vol, is_muted, changed) =
                    apply_lounge_volume_patch(&settings_for_vol, volume, delta, muted);
                if changed {
                    dirty_for_vol.mark();
                }
                (vol, is_muted)
            });
        let lounge = crate::youtube_lounge::YouTubeLounge::start_with_volume(
            self.state_dir.clone(),
            device_id,
            self.airplay_device_name.clone(),
            self.tokio_rt.handle(),
            Arc::clone(&self.runtime.ctx.youtube),
            yt_player,
            Arc::clone(&self.dial),
            self.stop_competing_media_callback(),
            Arc::new(move || dirty.mark()),
            Some(Arc::new(move || {
                lounge_policy.should_block_external_receivers()
            })),
            Some(volume_handler),
        );
        *slot = Some(Arc::clone(&lounge));
        lounge
    }

    /// Start DIAL + YouTube Lounge discovery unconditionally whenever `dial_port != 0`,
    /// retrying LAN IP detection cleanly if Wi-Fi comes up after boot.
    pub fn start_dial(self: &Arc<Self>, cfg: &Config) {
        let port = cfg.quack.dial_port;
        if port == 0 {
            return;
        }
        let lounge = self.ensure_youtube_lounge();
        let yt_player = self.ensure_youtube_player(None);
        let stop_competing = self.stop_competing_media_callback();
        let youtube = Arc::clone(&self.runtime.ctx.youtube);
        let youtube_policy = Arc::clone(&self.runtime.ctx.youtube_policy);
        let name = self.airplay_device_name.clone();
        let state_dir = cfg.state_dir();
        let dirty = self.ui_dirty.clone();
        let dial = Arc::downgrade(&self.dial);
        let handled_yt_stop_rev = Arc::clone(&self.handled_youtube_stop_revision);
        let tokio_rt = self.tokio_rt.handle().clone();
        self.tokio_rt.spawn(async move {
            let mut retry_delay = Duration::from_secs(2);
            let config = loop {
                if dial.upgrade().is_none() {
                    return;
                }
                let n = name.clone();
                let d = state_dir.clone();
                match tokio::task::spawn_blocking(move || crate::dial::device_config(n, port, &d)).await {
                    Ok(Ok(cfg)) => break cfg,
                    Ok(Err(err)) => {
                        log::debug!("DIAL waiting for LAN IPv4 interface: {err}");
                    }
                    Err(err) => {
                        log::warn!("DIAL startup worker failed: {err}");
                        return;
                    }
                }
                tokio::time::sleep(retry_delay).await;
                retry_delay = (retry_delay * 2).min(Duration::from_secs(10));
            };

            let (_avail_tx, avail_rx) = tokio::sync::watch::channel(true);
            let rev_src: crate::dial::DialRevisionSource = Arc::new({
                let yt = Arc::clone(&youtube);
                move || (yt.launch_revision(), yt.stop_revision())
            });
            let (server, mut events) = match crate::dial::DialServer::start_with_revisions(
                config,
                avail_rx,
                Some(rev_src),
            )
            .await
            {
                Ok(started) => started,
                Err(err) => {
                    log::warn!("DIAL unavailable: {err}");
                    return;
                }
            };
            lounge.sync_to_dial(&server);
            if let Some(owner) = dial.upgrade() {
                *owner.lock().unwrap() = Some(server);
            } else {
                return;
            }
            while let Some(event) = events.recv().await {
                let Some(owner) = dial.upgrade() else { break };
                match event {
                    crate::dial::DialEvent::LaunchYouTube {
                        url,
                        seq,
                        expected_revs,
                    } => {
                        let dial_event = crate::dial::DialEvent::LaunchYouTube {
                            url: url.clone(),
                            seq,
                            expected_revs,
                        };
                        let is_current = {
                            let guard = owner.lock().unwrap();
                            let Some(server) = guard.as_ref() else { break };
                            server.event_is_current(&dial_event)
                        };
                        if !is_current {
                            continue;
                        }
                        if youtube_policy.should_block_external_receivers() {
                            log::info!(
                                event = "kids_external_receiver_blocked",
                                receiver = "dial";
                                "blocked DIAL /apps/YouTube launch due to Kids Mode"
                            );
                            if let Some(server) = owner.lock().unwrap().as_ref() {
                                let _ = server.cancel_launch_if_event_current(&dial_event);
                            }
                            continue;
                        }
                        let expected_revs = expected_revs
                            .unwrap_or_else(|| (youtube.launch_revision(), youtube.stop_revision()));
                        let params = crate::dial::parse_launch_params(&url);
                        let ui_wake_dirty = dirty.clone();
                        let dial_policy = Arc::clone(&youtube_policy);
                        let _ = crate::youtube_lounge::YouTubeLounge::dispatch_dial_launch_with_blocker(
                            dial_event,
                            params,
                            expected_revs,
                            &tokio_rt,
                            &youtube,
                            &yt_player,
                            &owner,
                            Arc::clone(&stop_competing),
                            Arc::new(move || ui_wake_dirty.mark()),
                            Some(Arc::new(move || {
                                dial_policy.should_block_external_receivers()
                            })),
                        );
                    }
                    stop_ev @ crate::dial::DialEvent::StopYouTube { .. } => {
                        if !Self::handle_dial_stop_event(
                            &yt_player,
                            &youtube,
                            &owner,
                            &handled_yt_stop_rev,
                            &stop_ev,
                        ) {
                            continue;
                        }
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
        let _ = self.ensure_youtube_player(Some(player.clone()));
        let Some(source) = cfg
            .quack
            .music
            .effective_sources()
            .into_iter()
            .find(|s| s.enabled && s.kind == quack_agent::music::MusicProviderKind::Spotify)
        else {
            return;
        };
        let spotify_policy = Arc::clone(&self.runtime.ctx.youtube_policy);
        match crate::music::SpotifyConnectSupervisor::start_if_available(
            &source,
            &self.airplay_device_name,
            &cfg.state_dir(),
            player,
            Arc::clone(&self.runtime.ctx.music),
            Some(self.ui_dirty.dirty_flag()),
            Some(Arc::new(move || {
                spotify_policy.should_block_external_receivers()
            })),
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
                self.runtime.ctx.music.set_spotify_receiver_active(true);
            }
            Ok(None) => {
                self.runtime.ctx.music.set_spotify_receiver_active(false);
            }
            Err(err) => {
                self.runtime.ctx.music.set_spotify_receiver_active(false);
                log::warn!("Spotify Connect unavailable: {err}");
            }
        }
    }

    /// Attach a live Home Assistant WebSocket `state_changed` listener for Home app entities.
    /// Updates `home_cache` immediately on physical/remote changes while REST polling stays a
    /// reconnect/resync safety net.
    pub fn attach_audio_backends(&self, player: Player) {
        let mut slot = self.music_native_player.lock().unwrap();
        if slot.is_some() {
            return;
        }
        struct PlayerAmbientBackend {
            player: Player,
        }
        impl quack_agent::ambient::AmbientPlaybackBackend for PlayerAmbientBackend {
            fn start_ambient(&self, preset_id: &str) -> Result<u64, String> {
                let kind = audio::ambient::AmbientKind::from_str_fuzzy(preset_id)
                    .ok_or_else(|| format!("unknown ambient preset '{preset_id}'"))?;
                Ok(self.player.play_ambient(kind).0)
            }

            fn stop_ambient(&self, source_id: Option<u64>) {
                if let Some(id) = source_id {
                    self.player.stop(audio::SourceId(id));
                }
            }

            fn fade_out_ambient(&self, source_id: Option<u64>, duration: Duration) {
                if let Some(id) = source_id {
                    self.player.fade_out(audio::SourceId(id), duration);
                }
            }
        }
        self.runtime
            .ctx
            .ambient
            .attach_backend(Arc::new(PlayerAmbientBackend {
                player: player.clone(),
            }));
        let native = Arc::new(
            crate::music::NativeAudioPlayer::new(player)
                .with_pinned_root(self.runtime.ctx.pinned_music.root_dir().to_path_buf()),
        );
        self.runtime
            .ctx
            .music
            .attach_local_control_hook(native.control_hook());
        let play_native = Arc::clone(&native);
        self.runtime
            .ctx
            .music
            .attach_local_play_request_hook(Arc::new(
                move |req: &quack_agent::music::LocalPlayRequest| play_native.play_request(req),
            ));
        self.runtime
            .ctx
            .music
            .attach_local_seek_hook(native.seek_hook());
        let ev_rt = self.tokio_rt.handle().clone();
        let ev_music = Arc::clone(&self.runtime.ctx.music);
        let ev_dirty = self.ui_dirty.clone();
        native.set_event_callback(Arc::new(
            move |ev: quack_agent::music::LocalPlaybackEvent| {
                let eof_guard = ev_music.mark_local_playback_event_pending(&ev);
                let music = Arc::clone(&ev_music);
                let dirty = ev_dirty.clone();
                ev_rt.spawn(async move {
                    let _eof_guard = eof_guard;
                    if music.handle_local_playback_event(ev).await {
                        dirty.mark();
                    }
                });
            },
        ));
        *slot = Some(native);
    }

    pub fn attach_home_state_ws(
        &self,
        url: String,
        token_provider: Arc<dyn Fn() -> Result<String, String> + Send + Sync>,
    ) -> std::io::Result<()> {
        self.attach_home_state_ws_scoped(None, url, token_provider)
    }

    fn attach_home_state_ws_scoped(
        &self,
        owner: Option<(String, Arc<quack_agent::CompositeHomeAdapter>)>,
        url: String,
        token_provider: Arc<dyn Fn() -> Result<String, String> + Send + Sync>,
    ) -> std::io::Result<()> {
        let mut slot = self.home_event_threads.lock().unwrap();
        let allowlist = self
            .runtime
            .ctx
            .safety
            .lock()
            .unwrap()
            .allowed_ha_entities
            .clone();
        let ws_ctx = Arc::clone(&self.runtime.ctx);
        let ws_dirty = self.ui_dirty.clone();
        let stream_gen = ws_ctx.home_config_generation();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_cb = Arc::clone(&stop);
        let handle = crate::ha::hub::spawn_home_state_listener(
            crate::ha::hub::HomeStateStreamConfig {
                url,
                token_provider,
                allowlist,
            },
            Arc::new(move |entity| {
                if stop_cb.load(Ordering::Acquire)
                    || ws_ctx.home_config_generation() != stream_gen
                {
                    return;
                }
                if let Some((provider_id, composite)) = &owner
                    && !composite.accepts_external_event(provider_id, &entity)
                {
                    return;
                }
                if ws_ctx.apply_external_home_state(&entity) {
                    ws_dirty.mark();
                }
            }),
            Arc::clone(&stop),
        )?;
        slot.push((handle, stop));
        Ok(())
    }

    pub fn attach_keel_event_stream(
        &self,
        provider_id: String,
        composite: Arc<quack_agent::CompositeHomeAdapter>,
        keel: &quack_agent::KeelHomeAdapter,
    ) -> std::io::Result<()> {
        let mut slot = self.home_event_threads.lock().unwrap();
        let ws_ctx = Arc::clone(&self.runtime.ctx);
        let ws_dirty = self.ui_dirty.clone();
        let ws_roster = Arc::clone(&self.roster);
        let presence_cfg = self.presence_config.clone();
        let stream_gen = ws_ctx.home_config_generation();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_cb = Arc::clone(&stop);
        let handle = keel.spawn_event_listener(
            Arc::new(move |ev| {
                if stop_cb.load(Ordering::Acquire)
                    || ws_ctx.home_config_generation() != stream_gen
                {
                    return;
                }
                match ev {
                    quack_agent::KeelStreamEvent::EntityUpdated(entity) => {
                        if !composite.accepts_external_event(&provider_id, &entity) {
                            return;
                        }
                        if ws_ctx.apply_external_home_state(&entity) {
                            ws_dirty.mark();
                        }
                    }
                    quack_agent::KeelStreamEvent::PresenceUpdated(entities) => {
                        let accepted: Vec<_> = entities
                            .into_iter()
                            .filter(|ent| composite.accepts_external_event(&provider_id, ent))
                            .collect();
                        if accepted.is_empty() {
                            return;
                        }
                        let mut changed = false;
                        for ent in &accepted {
                            changed |= ws_ctx.apply_external_home_state(ent);
                        }
                        let all = ws_ctx.cached_home_entities();
                        let source_entities = if all.is_empty() { &accepted } else { &all };
                        let next_roster = PresenceRoster::from_entities(
                            source_entities.iter().map(|entity| presence::HaEntity {
                                entity_id: &entity.entity_id,
                                state: &entity.state,
                                friendly_name: Some(&entity.friendly_name),
                            }),
                            &[],
                            &presence_cfg,
                        );
                        *ws_roster.lock().unwrap() = Some(next_roster);
                        if changed || !accepted.is_empty() {
                            ws_dirty.mark();
                        }
                    }
                    quack_agent::KeelStreamEvent::ResyncRequired { reason } => {
                        log::info!(
                            event = "keel_home_sse_resync",
                            reason = reason.as_str();
                            "keel SSE requested full map resync"
                        );
                        ws_ctx.home_refresh.notify_one();
                    }
                }
            }),
            Arc::clone(&stop),
        )?;
        slot.push((handle, stop));
        Ok(())
    }

    pub fn detach_home_state_ws(&self) {
        let mut slot = self.home_event_threads.lock().unwrap();
        for (_handle, stop) in slot.drain(..) {
            stop.store(true, Ordering::Release);
        }
    }

    fn start_home_refresh(self: &Arc<Self>, config: Option<Config>) {
        let controller_weak = Arc::downgrade(self);
        let ctx = Arc::clone(&self.runtime.ctx);
        let dirty = self.ui_dirty.clone();
        let roster = Arc::clone(&self.roster);
        let presence_config = Arc::new(self.presence_config.clone());
        let focus_config = Arc::new(self.focus_config.clone());
        let last_observed_ha_focus_state = Arc::new(Mutex::new(None));
        let last_home_generation = Arc::new(AtomicU64::new(ctx.home_config_generation()));
        let last_auth_fingerprint = Arc::new(Mutex::new(config.as_ref().map(home_auth_fingerprint)));
        let ha_refresh_backoff = Arc::new(Mutex::new(HaRefreshBackoff::default()));
        let active_composite: Arc<Mutex<Option<Arc<quack_agent::CompositeHomeAdapter>>>> =
            Arc::new(Mutex::new(None));
        let active_keel_streams: Arc<Mutex<Vec<(String, Arc<quack_agent::KeelHomeAdapter>)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let active_ha_ws: Arc<
            Mutex<Option<(String, String, quack_agent::home_ha::HaTokenProvider)>>,
        > = Arc::new(Mutex::new(None));
        let state_dir = self.state_dir.clone();
        let character_dir = self.character_dir.clone();
        let configured_wake_model = self.configured_wake_model.clone();
        let wake_cfg = self.wake_cfg.clone();
        let wake_models = Arc::clone(&self.wake_models);
        self.tokio_rt.spawn(async move {
            loop {
                let worker_ctx = Arc::clone(&ctx);
                let config = config.clone();
                let controller_weak_step = controller_weak.clone();
                let roster = Arc::clone(&roster);
                let presence_config = Arc::clone(&presence_config);
                let focus_config = Arc::clone(&focus_config);
                let last_observed_ha_focus_state = Arc::clone(&last_observed_ha_focus_state);
                let last_home_generation = Arc::clone(&last_home_generation);
                let last_auth_fingerprint_step = Arc::clone(&last_auth_fingerprint);
                let ha_refresh_backoff_step = Arc::clone(&ha_refresh_backoff);
                let active_composite_step = Arc::clone(&active_composite);
                let active_keel_streams_step = Arc::clone(&active_keel_streams);
                let active_ha_ws_step = Arc::clone(&active_ha_ws);
                let state_dir = state_dir.clone();
                let character_dir = character_dir.clone();
                let configured_wake_model = configured_wake_model.clone();
                let wake_cfg = wake_cfg.clone();
                let wake_models = Arc::clone(&wake_models);
                if let Err(err) = tokio::task::spawn_blocking(move || {
                    let mut home_config_changed = false;
                    if let Some(config) = config {
                        let current_fp = home_auth_fingerprint(&config);
                        let auth_files_changed = {
                            let mut prev = last_auth_fingerprint_step.lock().unwrap();
                            let changed = prev.as_ref() != Some(&current_fp);
                            if changed {
                                *prev = Some(current_fp);
                            }
                            changed
                        };
                        if auth_files_changed {
                            worker_ctx.advance_home_config_generation();
                        }
                        let target_gen = worker_ctx.home_config_generation();
                        let prev_gen = last_home_generation.load(Ordering::Acquire);
                        let config_changed = target_gen != prev_gen;
                        home_config_changed = config_changed;
                        if config_changed {
                            ha_refresh_backoff_step.lock().unwrap().reset();
                            let applied = match discover_home_stack(&config) {
                                Ok(Some(stack)) => {
                                    if let Some(controller) = controller_weak_step.upgrade() {
                                        controller.detach_home_state_ws();
                                    }
                                    let ok = worker_ctx
                                        .replace_home_if_generation(target_gen, stack.adapter);
                                    if ok {
                                        *active_composite_step.lock().unwrap() =
                                            Some(stack.composite);
                                        *active_keel_streams_step.lock().unwrap() =
                                            stack.keel_adapters;
                                        *active_ha_ws_step.lock().unwrap() = stack.ha_ws;
                                    }
                                    ok
                                }
                                Ok(None) => {
                                    if let Some(controller) = controller_weak_step.upgrade() {
                                        controller.detach_home_state_ws();
                                    }
                                    let ok = worker_ctx.detach_home_if_generation(target_gen);
                                    if ok {
                                        *active_composite_step.lock().unwrap() = None;
                                        active_keel_streams_step.lock().unwrap().clear();
                                        *active_ha_ws_step.lock().unwrap() = None;
                                    }
                                    ok
                                }
                                Err(err) => {
                                    log::warn!("quack: Home provider reload: {err}");
                                    false
                                }
                            };
                            if applied {
                                last_home_generation.store(target_gen, Ordering::Release);
                            }
                        } else if !worker_ctx.home_configured() {
                            ha_refresh_backoff_step.lock().unwrap().reset();
                            match discover_home_stack(&config) {
                                Ok(Some(stack)) => {
                                    if worker_ctx
                                        .replace_home_if_generation(target_gen, stack.adapter)
                                    {
                                        *active_composite_step.lock().unwrap() =
                                            Some(stack.composite);
                                        *active_keel_streams_step.lock().unwrap() =
                                            stack.keel_adapters;
                                        *active_ha_ws_step.lock().unwrap() = stack.ha_ws;
                                    }
                                }
                                Ok(None) => {}
                                Err(err) => log::warn!("quack: Home provider setup: {err}"),
                            }
                        }
                        if worker_ctx.home_configured()
                            && worker_ctx.home_config_generation() == target_gen
                            && let Some(controller) = controller_weak_step.upgrade()
                            && controller.home_event_threads.lock().unwrap().is_empty()
                        {
                            let composite_opt = active_composite_step.lock().unwrap().clone();
                            let keels = active_keel_streams_step.lock().unwrap().clone();
                            if let Some(composite) = &composite_opt {
                                for (provider_id, keel) in &keels {
                                    if let Err(err) = controller.attach_keel_event_stream(
                                        provider_id.clone(),
                                        Arc::clone(composite),
                                        keel,
                                    ) {
                                        log::warn!("quack: start Keel home SSE listener: {err}");
                                    }
                                }
                            }
                            let ha_ws_creds = active_ha_ws_step.lock().unwrap().clone().or_else(|| {
                                discover_ha_ws_credentials(&config)
                                    .map(|(url, tok)| ("home_assistant".to_string(), url, tok))
                            });
                            if let Some((provider_id, ws_url, token_provider)) = ha_ws_creds
                                && !ws_url.trim().to_ascii_lowercase().starts_with("https://")
                                && !ws_url.trim().to_ascii_lowercase().starts_with("wss://")
                            {
                                let owner = composite_opt
                                    .as_ref()
                                    .map(|c| (provider_id, Arc::clone(c)));
                                if let Err(err) = controller.attach_home_state_ws_scoped(
                                    owner,
                                    ws_url,
                                    token_provider,
                                ) {
                                    log::warn!("quack: start HA home WS listener: {err}");
                                }
                            }
                        }
                    }
                    let now = Instant::now();
                    let skip_ha_poll = !home_config_changed
                        && worker_ctx.home_configured()
                        && ha_refresh_backoff_step.lock().unwrap().should_skip(now);
                    if !skip_ha_poll {
                        let entities = if worker_ctx.home_configured() {
                            let fetched = worker_ctx.home_entities_cached(Duration::ZERO);
                            ha_refresh_backoff_step
                                .lock()
                                .unwrap()
                                .record_result(!worker_ctx.home_refresh_failed(), Instant::now());
                            fetched
                        } else {
                            ha_refresh_backoff_step.lock().unwrap().reset();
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
                        let roster_next = PresenceRoster::from_entities(
                            entities
                                .iter()
                                .map(|entity| presence::HaEntity {
                                    entity_id: &entity.entity_id,
                                    state: &entity.state,
                                    friendly_name: Some(&entity.friendly_name),
                                }),
                            &[],
                            &presence_config,
                        );
                        *roster.lock().unwrap() = Some(roster_next);
                    }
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

    pub(crate) fn set_game_audio_active(&self, active: bool) {
        self.game_audio_active.store(active, Ordering::Release);
    }

    pub(crate) fn game_audio_active(&self) -> bool {
        self.game_audio_active.load(Ordering::Acquire)
    }

    pub fn is_voice_speaking(&self) -> bool {
        self.voice_speaking.load(Ordering::Acquire)
    }

    /// True ONLY while at least one voice assistant spoken TTS audio stream is actively
    /// playing/draining to the speaker (false during `Phase::Listening` and idle).
    pub fn is_voice_audio_playing(&self) -> bool {
        self.voice_audio_streams.load(Ordering::Acquire) > 0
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

    /// Snapshot of the active voice tool confirmation pill (`(text, ok, can_undo)`),
    /// automatically clearing expired entries.
    pub(super) fn voice_tool_pill_snapshot(&self) -> (String, bool, bool) {
        let mut guard = self.voice_tool_pill.lock().unwrap();
        let Some(ref pill) = *guard else {
            return (String::new(), true, false);
        };
        if Instant::now() >= pill.expires_at {
            *guard = None;
            return (String::new(), true, false);
        }
        (pill.text.clone(), pill.ok, pill.undo_action.is_some())
    }

    fn spawn_voice_tool_pill_expiry(&self, delay: Duration) {
        let pill = Arc::clone(&self.voice_tool_pill);
        let dirty = self.ui_dirty.clone();
        self.tokio_rt.spawn(async move {
            tokio::time::sleep(delay + Duration::from_millis(20)).await;
            let cleared = {
                let mut guard = pill.lock().unwrap();
                if guard
                    .as_ref()
                    .is_some_and(|p| Instant::now() >= p.expires_at)
                {
                    *guard = None;
                    true
                } else {
                    false
                }
            };
            if cleared {
                dirty.mark();
            }
        });
    }

    /// Give a live confirmation the full Home receipt window after the voice surface closes.
    pub(super) fn start_home_receipt(&self) {
        const RECEIPT_TTL: Duration = Duration::from_secs(6);
        let now = Instant::now();
        {
            let mut guard = self.voice_tool_pill.lock().unwrap();
            let Some(pill) = guard.as_mut().filter(|pill| pill.expires_at > now) else {
                return;
            };
            pill.expires_at = now + RECEIPT_TTL;
        }
        self.spawn_voice_tool_pill_expiry(RECEIPT_TTL);
    }

    pub(crate) fn clear_voice_tool_pill(&self) {
        let had = self.voice_tool_pill.lock().unwrap().take().is_some();
        if had {
            self.mark_ui_dirty();
        }
    }

    pub(super) fn trigger_voice_tool_undo(&self) {
        let action = {
            let mut guard = self.voice_tool_pill.lock().unwrap();
            let Some(ref mut pill) = *guard else {
                return;
            };
            let action = pill.undo_action.take();
            if action.is_some() {
                pill.text = "Undone".to_string();
                pill.ok = true;
                pill.expires_at = Instant::now() + Duration::from_millis(1800);
            } else {
                *guard = None;
            }
            action
        };
        if let Some(action) = action {
            match action {
                VoiceToolUndoAction::HomeRevert {
                    entity_id,
                    previous_state,
                    previous_brightness_pct,
                } => {
                    let norm = previous_state.trim().to_ascii_lowercase();
                    let payload = match norm.as_str() {
                        "off" => json!({ "entity_id": entity_id, "action": "off" }),
                        "on" => {
                            if entity_id.starts_with("light.")
                                && let Some(pct) = previous_brightness_pct
                            {
                                json!({
                                    "entity_id": entity_id,
                                    "action": "on",
                                    "brightness_pct": pct.clamp(1, 100),
                                })
                            } else {
                                json!({ "entity_id": entity_id, "action": "on" })
                            }
                        }
                        "open" => json!({ "entity_id": entity_id, "action": "open" }),
                        "closed" => json!({ "entity_id": entity_id, "action": "close" }),
                        _ => json!({ "entity_id": entity_id, "action": "toggle" }),
                    };
                    self.invoke_touch("home.set", payload);
                }
                VoiceToolUndoAction::SettingsUndo => {
                    self.invoke_touch("settings.undo", json!({}));
                }
                VoiceToolUndoAction::TimerCancel { timer_id } => {
                    self.invoke_touch("timer.cancel", json!({ "id": timer_id }));
                }
            }
            self.spawn_voice_tool_pill_expiry(Duration::from_millis(1800));
        }
        self.mark_ui_dirty();
    }

    /// Stop all active local/external media synchronously from the offline stop-word path
    /// without queuing an asynchronous second `media.stop` (`c.youtube.stop()`) onto `touch_tx`.
    pub(crate) fn stop_media_offline(&self) {
        self.offline_nav_cancel.send_modify(|g| *g = g.wrapping_add(1));
        self.stop_local_music();
        let _ = self.runtime.ctx.sounds.stop();
        let _ = self.runtime.ctx.ambient.stop();
        let _ = self.runtime.ctx.canvas.close();
        self.runtime.ctx.request_media_stop();
        let _ = self.runtime.ctx.sessions.barge_in();
        let _ = self.stop_youtube_receiver();
        self.mark_ui_dirty();
    }

    pub(crate) fn handle_dial_stop_event(
        yt_player: &crate::youtube_player::YouTubePlayer,
        youtube: &quack_agent::youtube::YouTubeService,
        dial: &Arc<Mutex<Option<crate::dial::DialServer>>>,
        handled_yt_stop_rev: &Arc<AtomicU64>,
        stop_ev: &crate::dial::DialEvent,
    ) -> bool {
        let crate::dial::DialEvent::StopYouTube { expected_revs, .. } = stop_ev else {
            return false;
        };
        yt_player.stop_if_revisions_and_current(*expected_revs, |revs_match, commit_stop| {
            let guard = dial.lock().unwrap();
            if let Some(server) = guard.as_ref() {
                let _ = server.consume_if_event_current(stop_ev, || {
                    if revs_match {
                        commit_stop();
                        handled_yt_stop_rev
                            .fetch_max(youtube.stop_revision(), Ordering::AcqRel);
                    }
                });
            }
        })
    }

    #[cfg(test)]
    pub(crate) fn handle_dial_stop_event_for_test(&self, stop_ev: &crate::dial::DialEvent) -> bool {
        let yt_player = self.ensure_youtube_player(None);
        Self::handle_dial_stop_event(
            &yt_player,
            &self.runtime.ctx.youtube,
            &self.dial,
            &self.handled_youtube_stop_revision,
            stop_ev,
        )
    }

    pub(crate) fn build_snooze_manager(&self) -> Option<wakeword::WakeManager> {
        let locale = self.runtime.ctx.locale();
        crate::wake_models::build_snooze_manager(
            &self.state_dir,
            &self.character_dir,
            &self.characters_dir,
            &locale.spoken_languages,
            &locale.ui_language,
            &self.language,
            &self.wake_detector_cfg,
        )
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

    pub(crate) fn ui_dirty_wake(&self) -> UiDirtyWake {
        self.ui_dirty.clone()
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
        let cmd = if tool == "home.scene" {
            let Some(id) = args["scene_id"].as_str() else { return };
            TouchCommand::Scene(home::SceneCommand::Activate(id.into()))
        } else if matches!(tool, "youtube.open" | "youtube.search" | "youtube.play") {
            TouchCommand::YoutubeNav {
                tool,
                args,
                offline_cancel_rx: self.offline_nav_cancel.subscribe(),
                enqueue_external_stop_rev: self.runtime.ctx.youtube.external_stop_revision(),
            }
        } else {
            TouchCommand::Invoke(tool, args)
        };
        if let Err(err) = self.touch_tx.send(cmd) {
            eprintln!("quack: queue {tool}: {err}");
        }
    }

    #[cfg(test)]
    pub(super) fn pause_touch_worker_for_test(&self) -> Arc<tokio::sync::Notify> {
        let release = Arc::new(tokio::sync::Notify::new());
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        self.touch_tx
            .send(TouchCommand::Pause(Arc::clone(&release), ack_tx))
            .expect("touch worker closed");
        self.tokio_rt
            .block_on(async move { tokio::time::timeout(Duration::from_secs(2), ack_rx).await })
            .expect("pause touch worker timeout")
            .expect("pause touch ack dropped");
        release
    }

    #[cfg(any(test, feature = "qa"))]
    pub(super) fn flush_touch_queue(&self) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let sent = self.touch_tx.send(TouchCommand::Fence(tx));
        #[cfg(test)]
        {
            sent.expect("touch worker closed before flush fence");
            self.tokio_rt
                .block_on(async move { tokio::time::timeout(Duration::from_secs(2), rx).await })
                .expect("flush_touch_queue fence timed out")
                .expect("flush_touch_queue fence dropped");
        }
        #[cfg(not(test))]
        if sent.is_ok() {
            let _ = self.tokio_rt.block_on(async move {
                tokio::time::timeout(Duration::from_secs(2), rx).await
            });
        }
    }

    pub(crate) fn airplay_mirror_seq(&self) -> u64 {
        self.airplay_mirror_seq.load(Ordering::Acquire)
    }

    pub(crate) fn airplay_mirror_managed_by_core(&self) -> bool {
        self.airplay_mirror_seen_seq.load(Ordering::Acquire) != 0
    }

    pub(crate) fn set_airplay_mirror_seq(&self, seq: u64) {
        if seq == 0 {
            self.airplay_mirror_seq.store(0, Ordering::Release);
            // Synchronously update RuntimeContext mirror flag from Core's authoritative owner
            // (zero Slint-tick lag for Screen Eyes privacy authorization).
            self.runtime.ctx.set_mirror_surface(false, None);
            self.mark_ui_dirty();
            return;
        }
        if self.runtime.ctx.youtube_policy.should_block_external_receivers() {
            log::info!(
                event = "kids_external_receiver_blocked",
                receiver = "airplay";
                "blocked AirPlay mirror session due to Kids Mode"
            );
            return;
        }
        self.airplay_mirror_seen_seq.fetch_max(seq, Ordering::AcqRel);
        if seq > self.airplay_mirror_seq.load(Ordering::Acquire) {
            // Publish sequence and lock Screen Eyes fail-closed BEFORE stopping media/UI.
            self.airplay_mirror_seq.store(seq, Ordering::Release);
            self.runtime.ctx.set_mirror_surface(true, None);
            self.stop_local_music();
            self.runtime.ctx.sounds.close();
            self.runtime.ctx.ambient.stop();
            self.runtime.ctx.screensaver.stop();
            let _ = self.stop_youtube_receiver();
        } else {
            self.runtime.ctx.set_mirror_surface(true, None);
        }
        self.mark_ui_dirty();
    }

    pub(crate) fn stop_youtube_receiver(&self) -> u64 {
        self.stop_youtube_receiver_with_guard(|commit_stop| Some((commit_stop(), ())))
            .map(|(rev, ())| rev)
            .unwrap_or_else(|| self.runtime.ctx.youtube.stop_revision())
    }

    pub(crate) fn stop_youtube_receiver_if_music_current(
        &self,
        expected_music_epoch: u64,
        expected_stop_fence: u64,
    ) -> Option<(u64, bool)> {
        let music = &self.runtime.ctx.music;
        let sounds = &self.runtime.ctx.sounds;
        let ambient = &self.runtime.ctx.ambient;
        let from_touch_fifo = music.is_touch_fifo_session_epoch(expected_music_epoch);
        let run_stop = || {
            self.stop_youtube_receiver_with_guard(|commit_stop| {
                music.with_session_locked_if_current(
                    expected_music_epoch,
                    expected_stop_fence,
                    || {
                        let new_stop_rev = commit_stop();
                        let (closed_sound, _) = sounds.close();
                        if ambient.state().active {
                            ambient.stop();
                        }
                        (new_stop_rev, closed_sound)
                    },
                )
            })
        };
        if from_touch_fifo {
            quack_agent::youtube::with_sync_touch_fifo_stop(run_stop)
        } else {
            run_stop()
        }
    }

    pub(crate) fn close_sounds_and_ambient_if_music_current(
        &self,
        expected_music_epoch: u64,
        expected_stop_fence: u64,
    ) -> (bool, bool) {
        let music = &self.runtime.ctx.music;
        let sounds = &self.runtime.ctx.sounds;
        let ambient = &self.runtime.ctx.ambient;
        self.runtime.ctx.youtube.with_playback_locked(|_, _, _| {
            music
                .with_session_locked_if_current(expected_music_epoch, expected_stop_fence, || {
                    let (closed_sound, _) = sounds.close();
                    if ambient.state().active {
                        ambient.stop();
                    }
                    (true, closed_sound)
                })
                .unwrap_or((false, false))
        })
    }

    fn stop_youtube_receiver_with_guard<R>(
        &self,
        commit_guarded: impl FnOnce(&mut dyn FnMut() -> u64) -> Option<(u64, R)>,
    ) -> Option<(u64, R)> {
        let youtube = &self.runtime.ctx.youtube;
        let finish_commit = |commit_stop: &mut dyn FnMut(),
                             guard: &mut dyn FnMut(&mut dyn FnMut() -> u64) -> Option<(u64, R)>|
         -> Option<(u64, R)> {
            let mut run_with_clear = |clear_dial: &mut dyn FnMut(u64)| -> Option<(u64, R)> {
                let mut apply_commit = || -> u64 {
                    commit_stop();
                    let new_stop_rev = youtube.stop_revision();
                    #[cfg(feature = "qa")]
                    crate::ui::webview::qa_set_youtube_active(false);
                    self.handled_youtube_stop_revision
                        .fetch_max(new_stop_rev, Ordering::AcqRel);
                    clear_dial(new_stop_rev);
                    new_stop_rev
                };
                guard(&mut apply_commit)
            };
            let dial = self.dial.lock().unwrap();
            if let Some(server) = dial.as_ref() {
                server.commit_stop_and_clear_if(run_with_clear)
            } else {
                let mut noop_clear = |_rev: u64| {};
                run_with_clear(&mut noop_clear)
            }
        };
        let mut guard_slot = Some(commit_guarded);
        let mut run_guard = |apply_commit: &mut dyn FnMut() -> u64| {
            guard_slot.take().and_then(|f| f(apply_commit))
        };
        let mut outcome = None;
        let yt_player = self.youtube_player.lock().unwrap().clone();
        if let Some(yt_player) = yt_player {
            let _ = yt_player.stop_if_current(|commit_stop| {
                outcome = finish_commit(commit_stop, &mut run_guard);
            });
        } else {
            let _ = youtube.stop_if_current(|commit_stop| {
                outcome = finish_commit(commit_stop, &mut run_guard);
            });
        }
        outcome
    }

    pub(crate) fn stop_youtube_receiver_for_idle_revision(
        &self,
        launch_rev: u64,
        stop_rev: u64,
    ) {
        if self.handled_youtube_stop_revision.load(Ordering::Acquire) >= stop_rev {
            self.runtime.ctx.youtube.with_playback_locked(|pb, cur_l, cur_s| {
                if cur_l == launch_rev
                    && cur_s == stop_rev
                    && matches!(pb.status, YouTubeStatus::Idle | YouTubeStatus::Browsing)
                {
                    #[cfg(feature = "qa")]
                    crate::ui::webview::qa_set_youtube_active(false);
                }
            });
            return;
        }
        let yt_player = self.youtube_player.lock().unwrap().clone();
        if let Some(yt_player) = yt_player {
            let _ = yt_player.stop_player_if_service_idle(launch_rev, stop_rev, || {
                #[cfg(feature = "qa")]
                crate::ui::webview::qa_set_youtube_active(false);
                let dial = self.dial.lock().unwrap();
                if let Some(server) = dial.as_ref() {
                    server.mark_youtube_stopped_for_stop_rev(stop_rev);
                }
            });
        } else {
            self.runtime.ctx.youtube.with_playback_locked(|pb, cur_l, cur_s| {
                if cur_l != launch_rev
                    || cur_s != stop_rev
                    || !matches!(pb.status, YouTubeStatus::Idle | YouTubeStatus::Browsing)
                {
                    return;
                }
                #[cfg(feature = "qa")]
                crate::ui::webview::qa_set_youtube_active(false);
                let dial = self.dial.lock().unwrap();
                if let Some(server) = dial.as_ref() {
                    server.mark_youtube_stopped_for_stop_rev(stop_rev);
                }
            });
        }
    }

    pub(crate) fn stop_youtube_receiver_if_inactive_for_revisions(
        &self,
        launch_rev: u64,
        stop_rev: u64,
    ) -> Option<u64> {
        let try_commit = |commit: &mut dyn FnMut() -> u64| {
            let mut apply = || -> Option<u64> {
                if crate::ui::webview::youtube_active() {
                    return None;
                }
                let new_stop_rev = commit();
                #[cfg(feature = "qa")]
                crate::ui::webview::qa_set_youtube_active(false);
                self.handled_youtube_stop_revision
                    .fetch_max(new_stop_rev, Ordering::AcqRel);
                Some(new_stop_rev)
            };
            let dial = self.dial.lock().unwrap();
            if let Some(server) = dial.as_ref() {
                let _ = server.commit_stop_if_no_pending_launch(apply);
            } else {
                let _ = apply();
            }
        };
        let yt_player = self.youtube_player.lock().unwrap().clone();
        if let Some(yt_player) = yt_player {
            yt_player.stop_if_revisions_when_inactive(launch_rev, stop_rev, try_commit)
        } else {
            self.runtime
                .ctx
                .youtube
                .stop_if_revisions_when_inactive(launch_rev, stop_rev, try_commit)
        }
    }

    pub fn set_voice_in_conversation(&self, active: bool) {
        self.voice_in_conversation.store(active, Ordering::Release);
    }

    pub fn is_voice_in_conversation(&self) -> bool {
        self.voice_in_conversation.load(Ordering::Acquire)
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
        let principal = mcp_http_principal(local_addr);
        let handle = self.tokio_rt.spawn(async move {
            if let Err(e) = mcp_server::serve_http_with_options(
                runtime,
                principal,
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
            let unit_id = self.runtime.ctx.family_link.unit_id();
            Some(crate::companion_ui::AvahiPublisher::spawn(
                &friendly_name,
                local_addr.port(),
                &mdns_hostname,
                &unit_id,
            ))
        } else {
            None
        };
        *self.companion_mdns_hostname.lock().unwrap() = mdns_hostname;
        *self.companion_avahi.lock().unwrap() = avahi;
        let ha_sync_handle = handle.clone();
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
                    let ((), reports) = tokio::join!(
                        ha_sync_handle.sync_home_assistant_flock(),
                        sync_ctx.family_link.sync_all_peers(&sync_ctx.screensaver),
                    );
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
        self.detach_home_state_ws();
        self.stop_mcp_http();
        if let Some(lounge) = self.youtube_lounge.lock().unwrap().take() {
            lounge.shutdown();
        }
        if let Some(player) = self.youtube_player.lock().unwrap().take() {
            player.shutdown();
        }
        if let Some(handle) = self.family_link_sync_task.lock().unwrap().take() {
            handle.abort();
        }
        self.spotify.lock().unwrap().take();
    }
}

fn discover_ha_ws_credentials(
    cfg: &Config,
) -> Option<(String, Arc<dyn Fn() -> Result<String, String> + Send + Sync>)> {
    let ha_provider = cfg.enabled_ha_provider()?;
    let disabled_path = cfg.state_dir().join(quack_agent::home_ha::HA_DISABLED_FILE);
    if disabled_path.exists() {
        return None;
    }
    let auth = Arc::new(cfg.ha_auth());
    let linked = crate::ha::auth::load(auth.auth_file()).ok().flatten();
    let url = linked
        .as_ref()
        .map(|tokens| tokens.hass_url.trim().to_string())
        .filter(|u| !u.is_empty())
        .or_else(|| {
            let u = ha_provider.url.trim();
            (!u.is_empty()).then(|| u.to_string())
        })
        .or_else(|| {
            let static_url = cfg.home_assistant.url.trim();
            (!static_url.is_empty()).then(|| static_url.to_string())
        })?;
    let token_env_name = if ha_provider.token_env.trim().is_empty() {
        "QUACK_HA_TOKEN"
    } else {
        ha_provider.token_env.trim()
    };
    let env_token = if linked.is_none() {
        std::env::var(token_env_name)
            .ok()
            .filter(|token| !token.trim().is_empty())
    } else {
        None
    };
    if !auth.has_token() && env_token.is_none() {
        return None;
    }
    let expected_origin = url.trim_end_matches('/').to_string();
    let provider: Arc<dyn Fn() -> Result<String, String> + Send + Sync> = Arc::new(move || {
        if disabled_path.exists() {
            return Err("Home Assistant was disconnected".into());
        }
        if !auth.is_linked()
            && let Some(token) = &env_token
        {
            return Ok(token.clone());
        }
        auth.access_token_for_origin(&expected_origin)
            .map_err(|err| err.to_string())
    });
    Some((url, provider))
}

/// Consecutive empty/failed HA entity polls before entering bounded refresh backoff.
const HA_REFRESH_FAILURE_THRESHOLD: u32 = 2;
/// Backoff window skipping background `HA /api/states` polls after repeated failures.
const HA_REFRESH_BACKOFF: Duration = Duration::from_secs(60);

#[derive(Debug, Default)]
struct HaRefreshBackoff {
    consecutive_failures: u32,
    backoff_until: Option<Instant>,
}

impl HaRefreshBackoff {
    fn reset(&mut self) {
        self.consecutive_failures = 0;
        self.backoff_until = None;
    }

    fn should_skip(&self, now: Instant) -> bool {
        self.backoff_until.is_some_and(|until| now < until)
    }

    fn record_result(&mut self, got_entities: bool, now: Instant) {
        if got_entities {
            self.reset();
        } else {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            if self.consecutive_failures >= HA_REFRESH_FAILURE_THRESHOLD {
                self.backoff_until = Some(now + HA_REFRESH_BACKOFF);
            }
        }
    }
}

/// Applies a YouTube Lounge `setVolume` command to [`quack_agent::state::SettingsStore`] without
/// ever persisting `volume = 0` as the saved boot volume: when `volume == Some(0)`, a negative
/// `delta` reaches `0`, or `muted == Some(true)`, patches `{ volume: None, muted: Some(true) }`
/// so the previous non-zero volume survives mute/unmute and reboot.
pub fn apply_lounge_volume_patch(
    settings: &quack_agent::state::SettingsStore,
    volume: Option<u8>,
    delta: Option<i8>,
    muted: Option<bool>,
) -> (u8, bool, bool) {
    let cur = settings.get();
    let keep_muted_on_nonpositive_delta = cur.muted
        && muted != Some(false)
        && delta.is_some_and(|d| d < 0 || (d == 0 && volume.is_none()));
    let next_vol = if let Some(v) = volume {
        Some(v.min(100))
    } else {
        delta.map(|d| (cur.volume as i16 + d as i16).clamp(0, 100) as u8)
    };
    let patch = if keep_muted_on_nonpositive_delta {
        Some(quack_agent::state::SettingsPatch {
            volume: None,
            muted: Some(true),
            ..Default::default()
        })
    } else {
        match (next_vol, muted) {
            (Some(0), _) | (_, Some(true)) => Some(quack_agent::state::SettingsPatch {
                volume: None,
                muted: Some(true),
                ..Default::default()
            }),
            (Some(v), _) => Some(quack_agent::state::SettingsPatch {
                volume: Some(v),
                muted: Some(false),
                ..Default::default()
            }),
            (None, Some(false)) => Some(quack_agent::state::SettingsPatch {
                volume: None,
                muted: Some(false),
                ..Default::default()
            }),
            (None, None) => None,
        }
    };
    let changed = patch.is_some_and(|p| settings.patch(p).is_ok());
    let updated = settings.get();
    (updated.volume, updated.muted, changed)
}

fn mcp_http_principal(local_addr: SocketAddr) -> CallerPrincipal {
    #[cfg(feature = "qa")]
    if local_addr.ip().is_loopback() {
        // WHY: QA builds (`--features qa`) already bind loopback `/mcp` with `LoopbackTool`
        // (`qa.*` UI/touch/voice injection) for `quack-e2e.py` and in-process integration suites.
        // Non-loopback binds and all production (`!feature(qa)`) builds strictly keep `ExternalMcp`.
        return CallerPrincipal::MaintainerCli;
    }
    #[cfg(not(feature = "qa"))]
    let _ = local_addr;
    CallerPrincipal::ExternalMcp
}

#[cfg(test)]
mod ha_refresh_backoff_tests {
    use super::*;

    #[test]
    fn mcp_http_principal_is_loopback_qa_only_and_external_mcp_otherwise() {
        let lo4: SocketAddr = "127.0.0.1:8765".parse().unwrap();
        let lo6: SocketAddr = "[::1]:8765".parse().unwrap();
        let lan: SocketAddr = "192.0.2.10:8765".parse().unwrap();
        assert_eq!(mcp_http_principal(lan), CallerPrincipal::ExternalMcp);
        #[cfg(feature = "qa")]
        {
            assert_eq!(mcp_http_principal(lo4), CallerPrincipal::MaintainerCli);
            assert_eq!(mcp_http_principal(lo6), CallerPrincipal::MaintainerCli);
        }
        #[cfg(not(feature = "qa"))]
        {
            assert_eq!(mcp_http_principal(lo4), CallerPrincipal::ExternalMcp);
            assert_eq!(mcp_http_principal(lo6), CallerPrincipal::ExternalMcp);
        }
    }

    #[test]
    fn ha_refresh_backoff_skips_60s_after_repeated_failures_and_resets_on_recovery_or_reconfig() {
        let mut backoff = HaRefreshBackoff::default();
        let t0 = Instant::now();
        assert!(!backoff.should_skip(t0));

        // First failure allows one immediate retry.
        backoff.record_result(false, t0);
        assert!(!backoff.should_skip(t0));

        // Second consecutive failure arms 60 s bounded backoff.
        let t1 = t0 + Duration::from_secs(2);
        backoff.record_result(false, t1);
        assert!(backoff.should_skip(t1));
        assert!(backoff.should_skip(t1 + Duration::from_secs(59)));
        assert!(!backoff.should_skip(t1 + HA_REFRESH_BACKOFF));

        // Recovery resets failure count and clears backoff immediately.
        backoff.record_result(true, t1 + HA_REFRESH_BACKOFF);
        assert!(!backoff.should_skip(t1 + HA_REFRESH_BACKOFF));
        backoff.record_result(false, t1 + HA_REFRESH_BACKOFF);
        assert!(
            !backoff.should_skip(t1 + HA_REFRESH_BACKOFF),
            "single failure after recovery must not immediately re-arm backoff"
        );

        // Explicit reset (e.g. HA config change) clears an active backoff immediately.
        backoff.record_result(false, t1 + HA_REFRESH_BACKOFF);
        assert!(backoff.should_skip(t1 + HA_REFRESH_BACKOFF));
        backoff.reset();
        assert!(!backoff.should_skip(t1 + HA_REFRESH_BACKOFF));
    }
}
