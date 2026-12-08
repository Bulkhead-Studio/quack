// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! UI-thread `QuackUiDriver` loop, lifecycle, projection dispatch, and volume forwarding.

use super::*;

/// Return to the clock once a Sound Card has been unattended for this long.
pub const SOUND_OVERLAY_IDLE_RETURN: Duration = Duration::from_secs(45);

impl QuackApplianceController {
    pub(crate) fn return_from_expired_canvas(&self, screen: &impl Screen) {
        use crate::core::ActiveMediaView;

        let ctx = &self.runtime.ctx;
        let youtube = ctx.youtube.playback_state().status;
        let music = ctx.music.now_playing();
        let media = if youtube == YouTubeStatus::Playing
            || (youtube != YouTubeStatus::Paused && crate::ui::webview::youtube_active())
        {
            Some(ActiveMediaView::YouTube)
        } else if music.playing && !music.paused {
            Some(ActiveMediaView::Music)
        } else if self
            .airplay_music
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|np| np.playing)
        {
            Some(ActiveMediaView::AirPlay)
        } else if ctx
            .sounds
            .active()
            .is_some_and(|sound| sound.playing && !sound.audio_stopped)
        {
            Some(ActiveMediaView::SoundPack)
        } else {
            None
        };
        let app = media.map_or("clock", ActiveMediaView::app_id);
        if let Err(err) = ctx.settings.set_active_app(app) {
            log::warn!(event = "canvas_idle_return_failed", app; "Canvas idle return failed: {err}");
            return;
        }
        if let Some(page) = quack_app_to_slint_page(app)
            && !is_sound_library_page(page)
        {
            screen.set_page(page);
        }
        self.mark_ui_dirty();
        log::info!(event = "canvas_idle_return", app; "Canvas expired and returned to {app}");
    }

    pub(super) fn overlay_has_activity(
        &self,
        phase: crate::core::Phase,
        previous_activity: &mut u64,
        presentation_busy: bool,
        job_kind: &str,
    ) -> bool {
        let activity = crate::ui::screen::user_activity_seq();
        let touched = std::mem::replace(previous_activity, activity) != activity;
        touched
            || presentation_busy
            || phase.in_conversation()
            || self.is_voice_speaking()
            || self.runtime.ctx.jobs.list(None, Some(job_kind)).jobs
                .iter().any(|job| job.status.is_active())
    }
}

/// UI-thread live Project Quack driver run inside `renderer::run`'s 20 ms tick loop.
///
/// Synchronizes runtime changes onto the Slint screen, drives Sounds playback,
/// and forwards volume updates to the device amplifier.
pub struct QuackUiDriver {
    pub(super) player: Player,
    pub(super) core_tx: std::sync::mpsc::Sender<CoreEvent>,
    pub(super) sound_thumbs: SoundThumbCache,
    pub(super) sound_library_projection:
        Option<(u64, Option<u64>, LocaleConfig, quack_agent::pack_index::PackLibraryQuery)>,
    pub(super) sound_asset_request: Option<(u64, quack_agent::pack_index::PackLibraryQuery, usize)>,
    pub(super) sound_library_rows: Vec<SoundPackEntry>,
    pub(super) sound_thumbs_changed: bool,
    pub(super) last_sync: Instant,
    pub(super) sound: super::media::SoundPresentationState,
    pub(super) sound_ducked_media_rail: bool,
    pub(super) asset_rx: Option<tokio::sync::mpsc::Receiver<Vec<(String, DecodedRgba)>>>,
    pub(super) last_library_page: String,
    pub(super) home_projection: Option<HomeProjection>,
    pub(super) camera_wall_open: bool,
    #[cfg(target_os = "linux")]
    pub(super) camera_wall: Option<crate::cameras::CameraWallFeed>,
    pub(super) last_youtube_launch_revision: u64,
    pub(super) last_youtube_stop_revision: u64,
    pub(super) last_youtube_webview_active: bool,
    pub(super) last_external_media_playing: bool,
    pub(super) last_mirror_active: bool,
    pub(super) last_mirror_stop_sent_seq: u64,
    pub(super) mirror_youtube_stopped_by_close: bool,
    pub(super) last_airplay_audio_active: bool,
    pub(super) last_local_music_active: bool,
    pub(super) last_local_music_playing: bool,
    pub(super) last_music_revision: u64,
    pub(super) last_enroll_active: bool,
    pub(super) quack_music_active: bool,
    pub(super) last_music_key: Option<(MusicView, bool, String)>,
    pub(super) last_music_artwork: Option<super::media::MusicArtwork>,
    pub(super) music_cover: Option<Image>,
    pub(super) last_airplay_extended: Option<(i32, i32, String, i32, Vec<String>)>,
    pub(super) last_airplay_extended_at: Instant,
    pub(super) music_cover_rx: Option<tokio::sync::oneshot::Receiver<Option<DecodedRgba>>>,
    pub(super) music_cover_dirty: bool,
    pub(super) last_lyrics_track: Option<super::media::LyricsTrack>,
    pub(super) last_lyrics_duration_secs: Option<u64>,
    pub(super) music_lyrics_rx: Option<tokio::sync::oneshot::Receiver<Option<SyncedLyrics>>>,
    pub(super) ready_events: tokio::sync::broadcast::Receiver<quack_agent::sounds_pipeline::PackReadyEvent>,
    pub(super) pack_ready_pending: bool,
    pub(super) projected_focus: Option<FocusMode>,
    pub(super) projected_settings: Option<DeviceSettings>,
    pub(super) projected_wake_key: Option<(Vec<String>, String, u64)>,
    pub(super) last_volume: Option<u8>,
    pub(super) last_brightness: Option<u8>,
    pub(super) last_active_app: String,
    pub(super) last_observed_screensaver_active: bool,
    pub(super) last_app_open_seq: u64,
    pub(super) last_phase: crate::core::Phase,
    pub(super) last_portrait: bool,
    pub(super) initialized: bool,
    pub(super) canvas: canvas_ui::CanvasUiState,
    pub(super) screensaver: screensaver_ui::ScreensaverUiState,
    pub(super) companion: Arc<Mutex<crate::companion_ui::CompanionUiState>>,
    pub(super) auto_presence: AutoPresenceEngine,
    pub(super) last_prox_seq: u32,
    pub(super) last_lux_seq: u32,
    pub(super) last_activity_seq: u64,
    pub(super) last_motion_seq: u32,
    pub(super) last_ultrasonic_frames: u64,
    pub(super) has_ha_presence_sources: bool,
    pub(super) last_ha_presence_states: HashMap<String, bool>,
    pub(super) presence_vcnl_active: Arc<AtomicBool>,
    pub(super) presence_ultrasonic_set: Option<Arc<dyn Fn(bool) + Send + Sync>>,
    pub(super) presence_ultrasonic_obs: Option<Arc<dyn Fn() -> Option<audio::UltrasonicObservation> + Send + Sync>>,
    pub(super) presence_ultrasonic_rate: u32,
    pub(super) presence_sleep_requested: AtomicBool,
    pub(super) presence_wake_requested: AtomicBool,
    pub(super) presence_ringing_override: Option<bool>,
    #[cfg(feature = "qa")]
    pub(super) qa_distance_override: Option<f32>,
    pub(super) presence_last_view: Option<QuackAutoPresenceView>,
    pub(super) last_presence_zone: PresenceZone,
    pub(super) weather_last_view: Option<QuackWeatherView>,
    pub(super) presence_ui_wake: std::rc::Rc<std::cell::RefCell<Option<Box<dyn Fn()>>>>,
    pub(super) presence_ui_sleep: std::rc::Rc<std::cell::RefCell<Option<Box<dyn Fn(&str)>>>>,
    pub(super) presence_ui_ringing: std::rc::Rc<std::cell::RefCell<Option<Box<dyn Fn() -> bool>>>>,
    pub(super) presence_ui_screen_off: std::rc::Rc<std::cell::RefCell<Option<Box<dyn Fn() -> bool>>>>,
    pub(super) presence_ui_snooze: std::rc::Rc<std::cell::RefCell<Option<Box<dyn Fn()>>>>,
    pub(super) startup_welcome: Option<StartupWelcomeState>,
    pub(super) startup_dismissed: Arc<AtomicBool>,
    pub(super) voice_configured: Arc<AtomicBool>,
    pub(super) voice_configured_refreshing: Arc<AtomicBool>,
    pub(super) voice_configured_projected: Option<bool>,
    #[cfg(test)]
    pub(super) before_music_reconcile_stop_hook: Option<Box<dyn FnOnce()>>,
    #[cfg(test)]
    pub(super) before_youtube_launch_teardown_hook: Option<Box<dyn FnOnce()>>,
    #[cfg(feature = "qa")]
    pub(super) qa: QaDriverState,
    /// Dropped LAST so Rust's declaration-order drop rules close all background channels
    /// (`asset_rx`, `camera_wall`, `music_*_rx`, `ready_events`) before `controller`'s Tokio
    /// runtime waits on `spawn_blocking` workers during teardown.
    pub(super) controller: Arc<QuackApplianceController>,
}

impl QuackUiDriver {
    pub fn new(
        controller: Arc<QuackApplianceController>,
        player: Player,
        core_tx: std::sync::mpsc::Sender<CoreEvent>,
    ) -> Self {
        controller.attach_audio_backends(player.clone());
        let initial_app = controller.runtime().ctx.settings.get().active_app;
        let initial_app_open_seq = controller.runtime().ctx.settings.app_open_seq();
        let ready_events = controller.runtime.ctx.sounds_pipeline.subscribe_ready();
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
        let initial_voice_configured = controller.has_voice_api_key();
        Self {
            controller,
            player,
            core_tx,
            sound_thumbs: SoundThumbCache::default(),
            sound_library_projection: None,
            sound_asset_request: None,
            sound_library_rows: Vec::new(),
            sound_thumbs_changed: false,
            last_sync: Instant::now() - Duration::from_secs(10),
            sound: super::media::SoundPresentationState::new(),
            sound_ducked_media_rail: false,
            asset_rx: None,
            last_library_page: String::new(),
            home_projection: None,
            camera_wall_open: false,
            #[cfg(target_os = "linux")]
            camera_wall: None,
            last_youtube_launch_revision: 0,
            last_youtube_stop_revision: 0,
            last_youtube_webview_active: false,
            last_external_media_playing: false,
            last_mirror_active: false,
            last_mirror_stop_sent_seq: 0,
            mirror_youtube_stopped_by_close: false,
            last_airplay_audio_active: false,
            last_local_music_active: false,
            last_local_music_playing: false,
            last_music_revision: 0,
            last_enroll_active: false,
            quack_music_active: false,
            last_music_key: None,
            last_music_artwork: None,
            music_cover: None,
            last_airplay_extended: None,
            last_airplay_extended_at: Instant::now() - Duration::from_secs(10),
            music_cover_rx: None,
            music_cover_dirty: false,
            last_lyrics_track: None,
            last_lyrics_duration_secs: None,
            music_lyrics_rx: None,
            ready_events,
            pack_ready_pending: true,
            projected_focus: None,
            projected_settings: None,
            projected_wake_key: None,
            last_volume: None,
            last_brightness: None,
            last_active_app: initial_app,
            last_observed_screensaver_active: false,
            last_app_open_seq: initial_app_open_seq,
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
            last_motion_seq: crate::ui::light::motion_activity_seq(),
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
            #[cfg(feature = "qa")]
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
            voice_configured: Arc::new(AtomicBool::new(initial_voice_configured)),
            voice_configured_refreshing: Arc::new(AtomicBool::new(false)),
            voice_configured_projected: None,
            #[cfg(test)]
            before_music_reconcile_stop_hook: None,
            #[cfg(test)]
            before_youtube_launch_teardown_hook: None,
            #[cfg(feature = "qa")]
            qa: QaDriverState::default(),
        }
    }

    pub(crate) fn controller(&self) -> &Arc<QuackApplianceController> {
        &self.controller
    }

    pub(super) fn is_sound_playing(&self) -> bool {
        self.sound.is_playing(&self.player)
    }

    #[cfg(test)]
    pub(super) fn set_before_music_reconcile_stop_hook_for_test(
        &mut self,
        hook: impl FnOnce() + 'static,
    ) {
        self.before_music_reconcile_stop_hook = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(super) fn set_before_youtube_launch_teardown_hook_for_test(
        &mut self,
        hook: impl FnOnce() + 'static,
    ) {
        self.before_youtube_launch_teardown_hook = Some(Box::new(hook));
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

    /// Paint the initial state while image and audio workers load assets.
    pub fn sync_now(&mut self, screen: &impl Screen) {
        let size = screen.window().size();
        self.last_portrait = size.width > 0 && size.height > 0 && size.width < size.height;
        if is_sound_library_page(&screen.get_page()) {
            self.project_sound_library_if_changed(screen);
        }
        self.project(screen);
        self.canvas.poll(
            &self.controller,
            screen,
            &self.player,
            self.last_portrait,
            true,
            self.last_phase,
            Instant::now(),
        );
        self.screensaver.poll(
            &self.controller,
            screen,
            crate::core::Phase::Home,
            self.last_portrait,
            true,
        );
        let companion_dirty = self.companion.lock().unwrap().poll(screen);
        self.sync_voice_configured(screen, companion_dirty);
        self.poll_presence(screen, crate::core::Phase::Home);
        self.sync_weather_ui(screen);
        self.initialized = true;
        self.last_sync = Instant::now();
    }

    /// Current persisted display orientation policy (`Auto`, `Landscape`, `Portrait`).
    pub fn orientation_mode(&self) -> quack_agent::state::OrientationMode {
        self.controller.runtime.ctx.settings.get().orientation_mode
    }

    /// True only while the `qa` feature is enabled and an unexpired `qa.lease` is active,
    /// allowing `display.orientation_set` to override live appliance orientation during QA.
    pub fn qa_orientation_override_active(&self) -> bool {
        #[cfg(feature = "qa")]
        {
            self.qa
                .lease
                .as_ref()
                .is_some_and(|lease| Instant::now() < lease.expires_at)
        }
        #[cfg(not(feature = "qa"))]
        {
            false
        }
    }

    /// Publish live hardware orientation telemetry for `display.orientation_get`.
    pub fn set_orientation_snapshot(&self, snap: quack_agent::state::DisplayOrientationSnapshot) {
        self.controller.runtime.ctx.set_orientation_snapshot(snap);
        self.controller.mark_ui_dirty();
    }

    /// Called by the Quack frame timer in `renderer::run`.
    pub fn poll(&mut self, screen: &impl Screen, phase: crate::core::Phase) {
        self.poll_at(screen, phase, Instant::now());
    }

    /// Poll a frame with an explicit timestamp for the overlay inactivity deadlines.
    pub fn poll_at(&mut self, screen: &impl Screen, phase: crate::core::Phase, now: Instant) {
        #[cfg(feature = "qa")]
        let poll_started = Instant::now();
        let visible_state_changed = phase != self.last_phase;
        if phase == crate::core::Phase::Home
            && self.last_phase.in_conversation()
            && screen.get_home_receipt_surface()
        {
            self.controller.start_home_receipt();
        }
        self.last_phase = phase;
        let size = screen.window().size();
        let portrait = size.width > 0 && size.height > 0 && size.width < size.height;
        if portrait != self.last_portrait {
            self.last_portrait = portrait;
            self.controller.mark_ui_dirty();
        }
        let settings = self.controller.runtime.ctx.settings.get();
        let duck_media = self.controller.is_voice_in_conversation()
            || self.controller.is_voice_speaking();
        self.player.set_voice_media_duck_gain(if duck_media {
            crate::core::VOICE_MEDIA_DUCK_GAIN
        } else {
            1.0
        });
        let night = settings.focus_mode.is_sleep();
        self.poll_startup_welcome(screen, night, phase);
        let mut ready = false;
        self.project_cameras(screen, phase);
        let page = screen.get_page();
        let on_sounds_library = is_sound_library_page(&page);
        let page_changed = page != self.last_library_page;
        if page_changed {
            if is_sound_library_page(&self.last_library_page) && !on_sounds_library {
                self.pause_sound_library_assets(screen);
            }
            self.last_library_page = page.clone();
        }
        let mut streamed_thumbs = false;
        let mut asset_closed = false;
        if let Some(rx) = self.asset_rx.as_mut() {
            loop {
                match rx.try_recv() {
                    Ok(batch) => {
                        if on_sounds_library {
                            if !batch.is_empty() {
                                streamed_thumbs = true;
                                for (id, image) in batch {
                                    self.sound_thumbs.insert(id, image.into_image());
                                }
                            }
                        } else {
                            drop(batch);
                        }
                    }
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                        asset_closed = true;
                        break;
                    }
                }
            }
        }
        if asset_closed {
            self.asset_rx = None;
        }
        if streamed_thumbs {
            ready = true;
            self.sound_thumbs_changed = true;
        }
        if on_sounds_library {
            self.project_sound_library_if_changed(screen);
        }
        // A disconnected decode worker has no pending asset and must release the idle hold.
        if self.sound.poll_pending_assets() {
            ready = true;
        }
        if let Some(rx) = &mut self.music_cover_rx
            && let Ok(cover) = rx.try_recv()
        {
            self.music_cover_rx = None;
            self.music_cover = cover.map(DecodedRgba::into_image);
            self.music_cover_dirty = true;
            ready = true;
        }
        let enroll_snap = self
            .controller
            .wake_enroll_controller()
            .map(|e| e.snapshot());
        let enroll_active = enroll_snap.as_ref().is_some_and(|s| s.open);
        let enroll_mic_active = enroll_snap
            .as_ref()
            .is_some_and(|s| s.open && s.phase != "error" && s.phase != "idle");
        if enroll_mic_active != self.last_enroll_active {
            self.last_enroll_active = enroll_mic_active;
            let _ = self
                .core_tx
                .send(CoreEvent::QuackEnrollActive(enroll_mic_active));
        }
        let dirty = self.controller.take_ui_dirty();
        let app_open_changed =
            self.controller.runtime.ctx.settings.app_open_seq() != self.last_app_open_seq
                || settings.active_app != self.last_active_app;
        let screensaver_active_now = screen.get_quack_screensaver_active();
        if screensaver_active_now != self.last_observed_screensaver_active {
            self.last_observed_screensaver_active = screensaver_active_now;
            // Record both rising AND falling edges cleanly WITHOUT mutating `settings.active_app`,
            // so ScreensaverUiState's app-switch guard never self-dismisses Photo Frame while Live
            // voice still receives immediate updates when Photo Frame starts OR auto-dismisses.
            if screensaver_active_now {
                self.controller
                    .runtime
                    .ctx
                    .events
                    .record_screen_moment("photos", "Photo Frame active");
            } else {
                self.controller
                    .runtime
                    .ctx
                    .events
                    .record_screen_moment(&settings.active_app, "Photo Frame dismissed");
            }
        }
        if !app_open_changed {
            let observed_app = if page_changed && page != "home" {
                Some(slint_page_to_quack_app(&page))
            } else if page == "home"
                && !screensaver_active_now
                && quack_app_to_slint_page(&self.last_active_app)
                    .is_some_and(|route| route != "home")
            {
                Some("clock")
            } else {
                None
            };
            if let Some(observed_app) = observed_app
                && observed_app != self.last_active_app
            {
                if observed_app == "clock" {
                    self.sync_clock_app();
                } else {
                    self.controller
                        .runtime
                        .ctx
                        .settings
                        .sync_observed_active_app(observed_app);
                    self.last_active_app = observed_app.to_string();
                }
                if observed_app == "sounds" {
                    self.controller.sync_sounds_library_surface_context(None);
                }
                let moment_label = match observed_app {
                    "photos" => "Photo Frame active".to_string(),
                    "sounds" => "Browsing Sounds Library".to_string(),
                    "clock" => "On Clock screen".to_string(),
                    other => format!("Viewing {other}"),
                };
                self.controller
                    .runtime
                    .ctx
                    .events
                    .record_screen_moment(observed_app, moment_label);
            }
        }
        if self.last_active_app == "sounds" {
            self.controller
                .sync_sounds_library_surface_context_if_stale();
        }
        let revision_changed =
            self.projected_settings.as_ref().map(|s| s.revision) != Some(settings.revision);
        let volume_only = revision_changed
            && self.projected_settings.as_ref()
                .is_some_and(|previous| settings_changed_only_volume(previous, &settings));
        let wake_gen_changed = self
            .projected_wake_key
            .as_ref()
            .is_some_and(|(_, _, prev_gen)| *prev_gen != self.controller.wake_reload_generation());
        let sync_interval = if self.quack_music_active && screen.get_music_lyrics_open() {
            Duration::from_millis(100)
        } else {
            Duration::from_millis(250)
        };
        let mirror_active_ui = screen.get_mirror_active();
        let mirror_changed = mirror_active_ui != self.last_mirror_active;
        if mirror_changed {
            let src = screen.get_mirror_source();
            let src_opt = (!src.trim().is_empty()).then_some(src.as_str());
            // Single-writer invariant: when Core owns AirPlay mirroring, ONLY Core
            // (`set_airplay_mirror_seq`) writes `mirror_active`; Slint updates only the
            // display source label so a delayed UI stop can NEVER clear Core's mirror block.
            if self.controller.airplay_mirror_managed_by_core() {
                if mirror_active_ui {
                    self.controller.runtime.ctx.set_mirror_source(src_opt);
                }
            } else {
                self.controller
                    .runtime
                    .ctx
                    .set_mirror_surface(mirror_active_ui, src_opt);
            }
            if mirror_active_ui {
                let label = match src_opt {
                    Some(s) => format!("AirPlay mirroring from {s}"),
                    None => "AirPlay mirroring active".to_string(),
                };
                self.controller
                    .runtime
                    .ctx
                    .events
                    .record_screen_moment("mirror", label);
            } else {
                self.controller
                    .runtime
                    .ctx
                    .events
                    .record_screen_moment(&settings.active_app, "AirPlay mirroring stopped");
            }
        }
        let music_changed =
            self.controller.runtime.ctx.music.state_revision() != self.last_music_revision;
        if music_changed {
            let np = self.controller.runtime.ctx.music.now_playing();
            if !np.title.trim().is_empty() && (np.playing || np.paused) {
                let st = if np.paused { "Paused" } else { "Playing" };
                let artist = if np.artist.trim().is_empty() {
                    String::new()
                } else {
                    format!(" by {}", np.artist)
                };
                self.controller.runtime.ctx.events.record_screen_moment(
                    "music",
                    format!("Music ({st}): {}{artist}", np.title),
                );
            }
        }
        let youtube_changed = self.controller.runtime.ctx.youtube.launch_revision()
            != self.last_youtube_launch_revision
            || self.controller.runtime.ctx.youtube.stop_revision() != self.last_youtube_stop_revision
            || crate::ui::webview::youtube_active() != self.last_youtube_webview_active;
        if ready
            || dirty
            || wake_gen_changed
            || app_open_changed
            || visible_state_changed
            || enroll_active
            || mirror_changed
            || music_changed
            || youtube_changed
            || self.projected_focus != Some(settings.focus_mode)
            || (revision_changed && !volume_only)
            || self.last_sync.elapsed() >= sync_interval
        {
            self.project(screen);
            self.last_sync = Instant::now();
            let post_page = screen.get_page();
            if !is_sound_library_page(&post_page)
                && is_sound_library_page(&self.last_library_page)
            {
                self.pause_sound_library_assets(screen);
                self.last_library_page = post_page;
            }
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
            .poll(&self.controller, screen, &self.player, portrait, dirty, phase, now);
        self.screensaver
            .poll(&self.controller, screen, phase, portrait, dirty);
        let companion_dirty = self.companion.lock().unwrap().poll(screen);
        self.sync_voice_configured(screen, companion_dirty);
        self.poll_presence(screen, phase);
        if self
            .controller
            .runtime
            .ctx
            .events
            .tick(quack_agent::QuackEventBus::now_epoch_ms())
            && screen.get_page() == "weather"
        {
            self.sync_clock_app();
            screen.set_page("home");
        }
        self.sync_weather_ui(screen);
        self.poll_sound(screen, phase, now);
        // The queue also holds notifications emitted before the driver subscribed.
        while !matches!(self.ready_events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty | tokio::sync::broadcast::error::TryRecvError::Closed))
        {
            self.pack_ready_pending = true;
        }
        if self.pack_ready_pending && !self.controller.is_voice_speaking() && !phase.in_conversation()
            && !self.is_sound_playing()
        {
            let mut seen_subjects = std::collections::HashSet::new();
            while let Some(ready) = self.controller.runtime.ctx.sounds_pipeline.pop_ready_event() {
                let key = quack_agent::state::normalize_subject(&ready.pack_id);
                let subj_key = quack_agent::state::normalize_subject(&ready.subject);
                let dedupe_key = if !key.is_empty() { key } else { subj_key };
                if !dedupe_key.is_empty() && !seen_subjects.insert(dedupe_key) {
                    continue;
                }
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

    pub(super) fn sync_voice_configured(&mut self, screen: &impl Screen, companion_dirty: bool) {
        if companion_dirty
            && self
                .voice_configured_refreshing
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            let controller = Arc::clone(&self.controller);
            let flag = Arc::clone(&self.voice_configured);
            let refreshing = Arc::clone(&self.voice_configured_refreshing);
            controller.tokio_handle().spawn_blocking(move || {
                let configured = controller.has_voice_api_key();
                flag.store(configured, Ordering::Release);
                refreshing.store(false, Ordering::Release);
            });
        }
        let configured = self.voice_configured.load(Ordering::Acquire);
        if self.voice_configured_projected != Some(configured) {
            screen.set_quack_voice_configured(configured);
            self.voice_configured_projected = Some(configured);
        }
    }

    pub(super) fn sync_clock_app(&mut self) {
        let settings = &self.controller.runtime.ctx.settings;
        let _ = settings.set_active_app("clock");
        self.last_active_app = "clock".into();
        self.last_app_open_seq = settings.app_open_seq();
    }

    pub(super) fn project(&mut self, screen: &impl Screen) {
        // HTTP MCP tools write the shared store directly. Project their
        // settings on the next tick, just as we do for a touchscreen edit.
        // Capture the starting revision so a write during projection gets
        // another pass on the next tick.
        self.projected_settings = Some(self.controller.runtime.ctx.settings.get());
        self.prepare_sound();
        let mirror_entered = screen.get_mirror_active() && !self.last_mirror_active;
        self.project_music(screen);
        self.last_music_revision = self.controller.runtime.ctx.music.state_revision();
        self.project_youtube(screen);
        let external_media_playing = (self.quack_music_active && !screen.get_music_paused())
            || crate::ui::webview::youtube_active()
            || screen.get_mirror_active();
        if external_media_playing != self.last_external_media_playing || mirror_entered {
            self.last_external_media_playing = external_media_playing;
            let _ = self
                .core_tx
                .send(CoreEvent::QuackMediaPlaying(external_media_playing));
        }
        self.controller.project_runtime_to_screen(
            screen,
            self.sound.image_ref(),
            true,
        );
        self.project_home_if_changed(screen);
        if let Some(camera) = &self.controller.camera {
            screen.set_camera_privacy(&camera.snapshot());
        }

        let settings = self.controller.runtime().ctx.settings.get();
        let app_open_seq = self.controller.runtime().ctx.settings.app_open_seq();
        let seq_changed = app_open_seq != self.last_app_open_seq;
        // Stopping an ambient screensaver restores the active app synchronously on `settings`,
        // without incrementing `app_open_seq`; avoid hijacking non-home views back to `home`.
        let passive_photos_exit =
            !seq_changed && self.last_active_app == "photos" && settings.active_app == "clock";
        let app_changed = seq_changed || settings.active_app != self.last_active_app;
        if app_changed {
            if !passive_photos_exit
                && let Some(page) = quack_app_to_slint_page(&settings.active_app)
            {
                if is_sound_library_page(page) {
                    // Populate the library before publishing its visible route.
                    self.project_sound_library_if_changed(screen);
                }
                screen.set_page(page);
            }
            self.last_active_app = settings.active_app.clone();
            self.last_app_open_seq = app_open_seq;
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
        self.sync_wake_slots(|phrase| screen.set_phrase_idle(phrase));
        if self.last_brightness != Some(settings.brightness) {
            let _ = self.core_tx.send(CoreEvent::QuackBrightness(settings.brightness));
            self.last_brightness = Some(settings.brightness);
        }
        if self.has_ha_presence_sources {
            self.sync_ha_presence_zones(screen, &settings, self.last_phase);
        }
    }

    pub(super) fn sync_wake_slots(&mut self, set_phrase_idle: impl FnOnce(&str)) {
        // Load generation (Acquire) before reading `wake_models` so observing a bumped
        // generation guarantees seeing the newly discovered cluster paths on disk.
        let wake_gen = self.controller.wake_reload_generation();
        let active_wakes = self.controller.active_wake_models();
        let sensitivity = self.controller.wake_sensitivity_level();
        let wake_key = (
            active_wakes
                .iter()
                .map(|m| format!("{}:{}:{}", m.id, m.engine.as_str(), m.phrase))
                .collect::<Vec<_>>(),
            sensitivity.as_str().to_string(),
            wake_gen,
        );
        if !active_wakes.is_empty() && self.projected_wake_key.as_ref() != Some(&wake_key) {
            let first_sync = self.projected_wake_key.is_none();
            let slots_changed = self
                .projected_wake_key
                .as_ref()
                .is_none_or(|(prev_ids, _, prev_gen)| {
                    prev_ids != &wake_key.0 || *prev_gen != wake_key.2
                });
            self.projected_wake_key = Some(wake_key);
            let summary_phrase = crate::wake_models::format_active_wake_summary(&active_wakes);
            let primary_phrase = active_wakes
                .first()
                .map(|m| m.phrase.clone())
                .unwrap_or_else(|| summary_phrase.clone());
            set_phrase_idle(&format!("Say \"{}\"", wrap_rtl_isolate(&primary_phrase)));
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
    }

    pub(super) fn forward_volume(&mut self, volume: u8) {
        if self.initialized && self.last_volume != Some(volume) {
            // The core reads the latest settings so a delayed projection cannot undo a voice action.
            let _ = self.core_tx.send(CoreEvent::QuackVolume);
        }
        self.last_volume = Some(volume);
    }
}

impl Drop for QuackUiDriver {
    fn drop(&mut self) {
        // Close bounded/oneshot receivers before `controller` (and its Tokio runtime) drops,
        // otherwise `spawn_blocking(stream_sound_thumbnails)` can block forever in `blocking_send`.
        self.asset_rx = None;
        self.music_cover_rx = None;
        self.music_lyrics_rx = None;
        #[cfg(target_os = "linux")]
        drop(self.camera_wall.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::MicMode;
    use audio::{CaptureFrame, FRAME_SAMPLES, Level};

    fn make_take(freq0: f32, freq1: f32, ms: usize) -> Vec<i16> {
        let n = ms * 16;
        (0..n)
            .map(|i| {
                let t = i as f32 / 16_000.0;
                let env = (std::f32::consts::PI * (i as f32 / n as f32)).sin().powf(0.4);
                let f = freq0 + (freq1 - freq0) * (i as f32 / n as f32);
                (0.28 * env * (std::f32::consts::TAU * f * t).sin() * 32767.0) as i16
            })
            .collect()
    }

    fn send_pcm(tx: &std::sync::mpsc::Sender<CaptureFrame>, pcm: &[i16], idx: &mut u64) {
        for chunk in pcm.chunks(FRAME_SAMPLES) {
            let mut padded = chunk.to_vec();
            padded.resize(FRAME_SAMPLES, 0);
            let level = Level::of(&padded);
            tx.send(CaptureFrame {
                samples: padded.into(),
                index: *idx,
                level,
            })
            .unwrap();
            *idx += 1;
        }
    }

    #[test]
    fn same_id_wake_reenroll_and_add_voice_hot_reload_live_engine() {
        let dir = std::env::temp_dir().join(format!(
            "quack-wake-hot-reload-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let wake_dir = dir.join("wakewords");
        std::fs::create_dir_all(&wake_dir).unwrap();

        // Seed two custom enrolled wake words so hey_quack is active on boot.
        let t1 = make_take(280.0, 900.0, 820);
        let t2 = make_take(284.0, 908.0, 825);
        let t3 = make_take(278.0, 896.0, 815);
        let t4 = make_take(282.0, 904.0, 820);
        let (rpw, _, _, _) =
            wakeword::build_calibrated_cluster("hey_quack", &[&t1, &t2, &t3, &t4]).unwrap();
        wakeword::save_enrolled_wakeword(
            &wake_dir,
            "hey_quack",
            "Hey Quack",
            Some("en".into()),
            &rpw,
            false,
            1_700_000_000,
        )
        .unwrap();
        wakeword::save_enrolled_wakeword(
            &wake_dir,
            "hello_quack",
            "Hello Quack",
            Some("en".into()),
            &rpw,
            false,
            1_700_000_001,
        )
        .unwrap();

        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.display().to_string();
        cfg.audio.backend = "null".into();
        cfg.quack.wake.active = vec!["hey_quack".into()];

        let rt_cfg = QuackRuntimeConfig::new(dir.clone());
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);

        // Initial projection sends QuackWakeSlots with apply_engine = false.
        driver.sync_wake_slots(|_| {});
        match core_rx.try_recv().expect("initial QuackWakeSlots") {
            CoreEvent::QuackWakeSlots {
                slots,
                apply_engine,
                ..
            } => {
                assert!(!apply_engine);
                assert_eq!(slots.len(), 1);
                assert_eq!(slots[0].meta.id, "hey_quack");
                assert_eq!(slots[0].meta.voice_clusters, 1);
            }
            _ => panic!("unexpected CoreEvent"),
        }

        // Attach live enrollment and append a 2nd voice (+ Voice) to the ALREADY-ACTIVE `hey_quack`.
        let mic = Arc::new(MicControl::default());
        mic.set(MicMode::Wake);
        let (frame_tx, frame_rx) = std::sync::mpsc::channel();
        controller.attach_wake_enrollment(Arc::clone(&mic), frame_rx);
        let enroll = controller.wake_enroll_controller().unwrap();
        let existing_meta = controller
            .available_wake_models()
            .into_iter()
            .find(|m| m.id == "hey_quack")
            .unwrap()
            .to_wake_meta();
        enroll.open_add_voice(vec!["en".into()], existing_meta);

        let deadline = Instant::now() + Duration::from_secs(10);
        while enroll.snapshot().phase != "calibrating" {
            assert!(Instant::now() < deadline, "timed out waiting for calibrating");
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut idx = 0u64;
        send_pcm(&frame_tx, &vec![4i16; 9_600], &mut idx);
        while enroll.snapshot().phase != "waiting" {
            assert!(Instant::now() < deadline, "timed out waiting for waiting");
            std::thread::sleep(Duration::from_millis(10));
        }
        let gap = vec![4i16; 9_600];
        for k in 0..4 {
            let take = make_take(280.0 + k as f32 * 4.0, 900.0 + k as f32 * 6.0, 820);
            send_pcm(&frame_tx, &take, &mut idx);
            send_pcm(&frame_tx, &gap, &mut idx);
            if k < 3 {
                while enroll.snapshot().takes_done != (k + 1) as i32 {
                    assert!(Instant::now() < deadline, "timed out waiting for take {}", k + 1);
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        while enroll.snapshot().phase != "testing" {
            assert!(Instant::now() < deadline, "timed out waiting for testing");
            std::thread::sleep(Duration::from_millis(10));
        }
        enroll.save();
        while enroll.snapshot().phase != "idle" {
            assert!(Instant::now() < deadline, "timed out waiting for idle");
            std::thread::sleep(Duration::from_millis(10));
        }
        controller.flush_touch_queue();

        // Active ID (`hey_quack`) and sensitivity (`normal`) are UNCHANGED, yet QuackUiDriver MUST
        // emit CoreEvent::QuackWakeSlots with apply_engine = true and voice_clusters == 2!
        let gen_after_add_voice = controller.wake_reload_generation();
        assert!(gen_after_add_voice >= 1);
        driver.sync_wake_slots(|_| {});
        match core_rx
            .try_recv()
            .expect("same-ID + Voice save MUST trigger hot-reload CoreEvent::QuackWakeSlots")
        {
            CoreEvent::QuackWakeSlots {
                slots,
                apply_engine,
                ..
            } => {
                assert!(apply_engine, "same-ID + Voice must set apply_engine=true");
                assert_eq!(slots.len(), 1);
                assert_eq!(slots[0].meta.id, "hey_quack");
                assert_eq!(slots[0].meta.voice_clusters, 2);
                assert_eq!(slots[0].meta.cluster_paths.len(), 2);
            }
            _ => panic!("unexpected CoreEvent"),
        }

        // Fresh same-ID re-enrollment of the already-active `hey_quack` (overwriting clusters
        // from 2 -> 1) MUST also bump generation and emit apply_engine = true.
        let deadline = Instant::now() + Duration::from_secs(10);
        enroll.open(vec!["en".into()], Some("Hey Quack".into()), Some("en".into()));
        while enroll.snapshot().phase != "calibrating" {
            assert!(Instant::now() < deadline, "timed out waiting for re-enroll calibrating");
            std::thread::sleep(Duration::from_millis(10));
        }
        send_pcm(&frame_tx, &vec![4i16; 9_600], &mut idx);
        while enroll.snapshot().phase != "waiting" {
            assert!(Instant::now() < deadline, "timed out waiting for re-enroll waiting");
            std::thread::sleep(Duration::from_millis(10));
        }
        for k in 0..4 {
            let take = make_take(282.0 + k as f32 * 4.0, 902.0 + k as f32 * 6.0, 820);
            send_pcm(&frame_tx, &take, &mut idx);
            send_pcm(&frame_tx, &gap, &mut idx);
            if k < 3 {
                while enroll.snapshot().takes_done != (k + 1) as i32 {
                    assert!(Instant::now() < deadline, "timed out waiting for re-enroll take {}", k + 1);
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        while enroll.snapshot().phase != "testing" {
            assert!(Instant::now() < deadline, "timed out waiting for re-enroll testing");
            std::thread::sleep(Duration::from_millis(10));
        }
        enroll.save();
        while enroll.snapshot().phase != "idle" {
            assert!(Instant::now() < deadline, "timed out waiting for re-enroll idle");
            std::thread::sleep(Duration::from_millis(10));
        }
        controller.flush_touch_queue();
        assert!(controller.wake_reload_generation() > gen_after_add_voice);
        driver.sync_wake_slots(|_| {});
        match core_rx
            .try_recv()
            .expect("same-ID fresh re-enroll MUST trigger hot-reload CoreEvent::QuackWakeSlots")
        {
            CoreEvent::QuackWakeSlots {
                slots,
                apply_engine,
                ..
            } => {
                assert!(apply_engine, "same-ID re-enroll must set apply_engine=true");
                assert_eq!(slots.len(), 1);
                assert_eq!(slots[0].meta.id, "hey_quack");
                assert_eq!(slots[0].meta.voice_clusters, 1);
            }
            _ => panic!("unexpected CoreEvent"),
        }

        // Changing sensitivity alone must NOT reload the engine (apply_engine = false).
        let sens_res = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "settings.patch",
            json!({ "wake_sensitivity": "more" }),
        );
        assert!(sens_res.ok, "{}", sens_res.output);
        driver.sync_wake_slots(|_| {});
        match core_rx.try_recv().expect("sensitivity QuackWakeSlots") {
            CoreEvent::QuackWakeSlots {
                sensitivity,
                apply_engine,
                ..
            } => {
                assert!(!apply_engine, "sensitivity-only update must keep apply_engine=false");
                assert_eq!(sensitivity, wakeword::WakeSensitivityLevel::More);
            }
            _ => panic!("unexpected CoreEvent"),
        }

        // Explicit refresh_wake_models() also bumps generation and hot-reloads the engine.
        controller.refresh_wake_models();
        driver.sync_wake_slots(|_| {});
        match core_rx
            .try_recv()
            .expect("refresh_wake_models must trigger hot-reload")
        {
            CoreEvent::QuackWakeSlots { apply_engine, .. } => {
                assert!(apply_engine, "refresh_wake_models must set apply_engine=true");
            }
            _ => panic!("unexpected CoreEvent"),
        }

        // Deleting a custom wake word via QuackWakeBackend::delete_model bumps generation & reloads.
        let del_res = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "wake.delete",
            json!({ "id": "hey_quack" }),
        );
        assert!(del_res.ok, "{}", del_res.output);
        driver.sync_wake_slots(|_| {});
        match core_rx
            .try_recv()
            .expect("wake.delete must trigger hot-reload")
        {
            CoreEvent::QuackWakeSlots {
                slots,
                apply_engine,
                ..
            } => {
                assert!(apply_engine, "wake.delete must set apply_engine=true");
                assert_eq!(slots[0].meta.id, "hello_quack");
            }
            _ => panic!("unexpected CoreEvent"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
