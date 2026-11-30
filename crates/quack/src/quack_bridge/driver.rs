// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! UI-thread `QuackUiDriver` loop, lifecycle, projection dispatch, and volume forwarding.

use super::*;

/// UI-thread live Project Quack driver run inside `renderer::run`'s 20 ms tick loop.
///
/// Owns the dynamic `CharacterSwitcher`, caches compact library thumbnails so repeated syncs
/// never re-decode PNGs, synchronizes `QuackRuntime` changes (from touch, voice, `quackctl`,
/// or MCP) onto the Slint screen, drives real Sounds Pack WAV playback through `audio::Player`,
/// and forwards volume updates to the device amplifier.
pub struct QuackUiDriver {
    pub(super) controller: Arc<QuackApplianceController>,
    pub(super) switcher: Option<CharacterSwitcher>,
    pub(super) player: Player,
    pub(super) core_tx: std::sync::mpsc::Sender<CoreEvent>,
    pub(super) char_thumbs: HashMap<String, Image>,
    pub(super) sound_thumbs: HashMap<String, Image>,
    pub(super) sound_library_projection: Option<(u64, LocaleConfig)>,
    pub(super) sound_assets_revision: Option<u64>,
    pub(super) last_sync: Instant,
    pub(super) last_sound_presentation_id: Option<u64>,
    pub(super) sound_image: Option<(String, Image)>,
    pub(super) sound_image_pending_path: Option<String>,
    pub(super) sound_image_rx: Option<tokio::sync::oneshot::Receiver<Option<DecodedRgba>>>,
    pub(super) sound_clip_rx: Option<tokio::sync::oneshot::Receiver<Option<Arc<Clip>>>>,
    pub(super) pending_sound: Option<Arc<Clip>>,
    pub(super) sound_quiet_at: Option<Instant>,
    pub(super) asset_rx: Option<tokio::sync::oneshot::Receiver<LibraryAssets>>,
    pub(super) last_library_page: String,
    pub(super) home_projection: Option<HomeProjection>,
    pub(super) camera_wall_open: bool,
    #[cfg(target_os = "linux")]
    pub(super) camera_wall: Option<crate::cameras::CameraWallFeed>,
    pub(super) last_youtube_stop_revision: u64,
    pub(super) quack_music_active: bool,
    pub(super) last_music_key: Option<(MusicView, bool, String)>,
    pub(super) last_music_artwork: Option<super::media::MusicArtwork>,
    pub(super) music_cover: Option<Image>,
    pub(super) music_cover_rx: Option<tokio::sync::oneshot::Receiver<Option<DecodedRgba>>>,
    pub(super) music_cover_dirty: bool,
    pub(super) last_lyrics_track: Option<super::media::LyricsTrack>,
    pub(super) music_lyrics_rx: Option<tokio::sync::oneshot::Receiver<Option<SyncedLyrics>>>,
    pub(super) gathering_loader: Option<GatheringSpriteLoader>,
    pub(super) family_sprites: Vec<crate::ui::FamilySpriteView>,
    pub(super) gathering_exit: Option<Instant>,
    pub(super) stage_members: Vec<presence::GatheringMember>,
    pub(super) stage_pose: character::State,
    pub(super) stage_mood: StageMood,
    pub(super) stage_director: Option<StageDirector>,
    pub(super) stage_motion_revision: Option<u64>,
    pub(super) stage_visible: bool,
    pub(super) active_sound_source: Option<SourceId>,
    pub(super) active_sound_in_voice: bool,
    pub(super) ready_events: tokio::sync::broadcast::Receiver<quack_agent::sounds_pipeline::PackReadyEvent>,
    pub(super) pack_ready_pending: bool,
    pub(super) projected_focus: Option<FocusMode>,
    pub(super) projected_settings: Option<DeviceSettings>,
    pub(super) projected_wake_key: Option<(Vec<String>, String)>,
    pub(super) last_volume: Option<u8>,
    pub(super) last_brightness: Option<u8>,
    pub(super) last_night: bool,
    pub(super) last_active_app: String,
    pub(super) last_state: character::State,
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
    pub(super) boot_at: Instant,
    pub(super) thumb_prewarm_started: bool,
    pub(super) thumb_prewarm_rx: Option<tokio::sync::oneshot::Receiver<ThumbPrewarmResult>>,
    #[cfg(feature = "qa")]
    pub(super) qa: QaDriverState,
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
            last_youtube_stop_revision: 0,
            quack_music_active: false,
            last_music_key: None,
            last_music_artwork: None,
            music_cover: None,
            music_cover_rx: None,
            music_cover_dirty: false,
            last_lyrics_track: None,
            music_lyrics_rx: None,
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

    pub(super) fn project(&mut self, screen: &impl Screen) {
        // HTTP MCP tools write the shared store directly. Project their
        // settings on the next tick, just as we do for a touchscreen edit.
        // Capture the starting revision so a write during projection gets
        // another pass on the next tick.
        self.projected_settings = Some(self.controller.runtime.ctx.settings.get());
        self.prepare_sound();
        self.project_music(screen);
        self.project_youtube(screen);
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
        #[cfg(target_os = "linux")]
        drop(self.camera_wall.take());
    }
}
