// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Off-UI-thread Photo Screen Saver decoding, Ken Burns slot swapping, idle entry,
//! Sleep suppression, periodic background album sync, and zero-typing QR phone link.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::companion_ui::{QR_IMAGE_SIZE, detect_lan_ipv4, encode_qr_rgba};

use image::imageops::FilterType;
use quack_agent::screensaver::{
    AlbumSummary, DEFAULT_POLL_MINUTES, ScreensaverService, ScreensaverSourceConfig, SlidePhoto,
    SlidePresentation, format_slide_subtitle,
};
use quack_agent::state::FocusMode;
use serde_json::json;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use tokio::sync::mpsc;

use crate::core::Phase;
use crate::quack_bridge::QuackApplianceController;
use crate::ui::{NeighborDir, Screen, ScreensaverAlbumView, ScreensaverSlideSlotView};

const SINGLE_MAX_EDGE: u32 = 1440;
const DIPTYCH_MAX_EDGE: u32 = 960;
const EXIT_CLEANUP_DELAY: Duration = Duration::from_millis(450);
const SERVICE_POLL_INTERVAL: Duration = Duration::from_millis(200);
const DECODED_PHOTO_CACHE_CAPACITY: usize = 12;
const DECODED_PHOTO_CACHE_MAX_BYTES: usize = 24 * 1024 * 1024;
const INACTIVE_PHOTO_CACHE_CAPACITY: usize = 4;
const UNATTENDED_KEN_BURNS_HOLD: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlideKey {
    layout: String,
    primary_guid: String,
    primary_location: String,
    primary_preset: usize,
    primary_focal_q: (u16, u16),
    secondary_guid: Option<String>,
    secondary_location: Option<String>,
    secondary_preset: Option<usize>,
    secondary_focal_q: Option<(u16, u16)>,
}

fn quantize_focal(x: f32, y: f32) -> (u16, u16) {
    let q = |v: f32| {
        if v.is_finite() {
            (v.clamp(0.0, 1.0) * 1000.0).round() as u16
        } else {
            500
        }
    };
    (q(x), q(y))
}

impl SlideKey {
    fn from_presentation(pres: &SlidePresentation) -> Self {
        Self {
            layout: pres.layout.clone(),
            primary_guid: pres.primary.guid.clone(),
            primary_location: pres.primary.location_label.clone(),
            primary_preset: pres.primary.motion.preset_index,
            primary_focal_q: quantize_focal(pres.primary.focal_x, pres.primary.focal_y),
            secondary_guid: pres.secondary.as_ref().map(|s| s.guid.clone()),
            secondary_location: pres.secondary.as_ref().map(|s| s.location_label.clone()),
            secondary_preset: pres.secondary.as_ref().map(|s| s.motion.preset_index),
            secondary_focal_q: pres
                .secondary
                .as_ref()
                .map(|s| quantize_focal(s.focal_x, s.focal_y)),
        }
    }
}

#[derive(Clone)]
pub struct DecodedSlide {
    pub key: SlideKey,
    pub manual: bool,
    pub presentation: SlidePresentation,
    pub primary: Option<SharedPixelBuffer<Rgba8Pixel>>,
    pub secondary: Option<SharedPixelBuffer<Rgba8Pixel>>,
    /// Every photo required by this presentation was already decoded.
    pub cache_hit: bool,
}

/// WHY: a new partner, slot, focal point or motion preset can use the same decoded pixels.
#[derive(PartialEq, Eq)]
struct PhotoAssetKey {
    guid: String,
    asset_path: PathBuf,
    max_edge: u32,
}

impl PhotoAssetKey {
    fn new(photo: &SlidePhoto, max_edge: u32) -> Self {
        Self {
            guid: photo.guid.clone(),
            asset_path: photo.asset_path.clone(),
            max_edge,
        }
    }
}

fn decode_max_edge(pres: &SlidePresentation) -> u32 {
    if pres.layout == "diptych" {
        DIPTYCH_MAX_EDGE
    } else {
        SINGLE_MAX_EDGE
    }
}

type PhotoPixels = SharedPixelBuffer<Rgba8Pixel>;

/// INVARIANT: workers read shared buffers. Only published photos enter the LRU.
#[derive(Default)]
struct DecodedPixelCache {
    entries: VecDeque<(PhotoAssetKey, PhotoPixels)>,
}

impl DecodedPixelCache {
    fn get(&mut self, key: &PhotoAssetKey) -> Option<PhotoPixels> {
        let pos = self.entries.iter().position(|(k, _)| k == key)?;
        let entry = self.entries.remove(pos)?;
        let pixels = entry.1.clone();
        self.entries.push_back(entry);
        Some(pixels)
    }

    fn lookup(&mut self, pres: &SlidePresentation) -> (Option<PhotoPixels>, Option<PhotoPixels>) {
        let max_edge = decode_max_edge(pres);
        let primary = self.get(&PhotoAssetKey::new(&pres.primary, max_edge));
        let secondary = pres
            .secondary
            .as_ref()
            .and_then(|photo| self.get(&PhotoAssetKey::new(photo, max_edge)));
        (primary, secondary)
    }

    fn bytes(&self) -> usize {
        self.entries
            .iter()
            .map(|(_, pixels)| std::mem::size_of_val(pixels.as_slice()))
            .sum()
    }

    fn put(&mut self, key: PhotoAssetKey, pixels: PhotoPixels) {
        let bytes = std::mem::size_of_val(pixels.as_slice());
        self.entries.retain(|(k, _)| k != &key);
        if bytes > DECODED_PHOTO_CACHE_MAX_BYTES {
            return;
        }
        while self.entries.len() >= DECODED_PHOTO_CACHE_CAPACITY
            || self.bytes() > DECODED_PHOTO_CACHE_MAX_BYTES - bytes
        {
            self.entries.pop_front();
        }
        self.entries.push_back((key, pixels));
    }

    fn trim_inactive(&mut self) {
        let discard = self
            .entries
            .len()
            .saturating_sub(INACTIVE_PHOTO_CACHE_CAPACITY);
        self.entries.drain(..discard);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

type SharedPixelCache = Arc<std::sync::Mutex<DecodedPixelCache>>;

fn lock_cache(cache: &SharedPixelCache) -> std::sync::MutexGuard<'_, DecodedPixelCache> {
    cache.lock().unwrap_or_else(|e| e.into_inner())
}

pub enum ScreensaverWorkerMsg {
    SlideReady(DecodedSlide),
    NeighborReady { dir: NeighborDir, slide: DecodedSlide },
    PrefetchFinished,
    SlideEmpty {
        activate: bool,
    },
    QrReady {
        session_id: String,
        qr: SharedPixelBuffer<Rgba8Pixel>,
    },
    QrFailed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectedScreensaverSettings {
    revision: u64,
    enabled: bool,
    summary: String,
    show_clock: bool,
    show_caption: bool,
    style: String,
    slide_seconds: u32,
    idle_seconds: u32,
    album_mix: String,
    on_this_day: bool,
}

pub struct ScreensaverUiState {
    tx: mpsc::UnboundedSender<ScreensaverWorkerMsg>,
    rx: mpsc::UnboundedReceiver<ScreensaverWorkerMsg>,
    decode_in_flight: bool,
    prefetch_in_flight: bool,
    prefetch_pending: bool,
    neighbors: Option<[Option<SlidePresentation>; 2]>,
    last_requested_slide_key: Option<SlideKey>,
    active: bool,
    paused: bool,
    motion_paused: bool,
    active_slot: i32,
    slide_gen: i32,
    slide_started_at: Instant,
    exited_at: Option<Instant>,
    slots_cleared: bool,
    started_on_page: Option<String>,
    started_active_app: Option<String>,
    last_activity_seq: u64,
    last_activity_at: Instant,
    motion_activity_at: Instant,
    last_focus_mode: Option<FocusMode>,
    last_projected_settings: Option<ProjectedScreensaverSettings>,
    last_projected_albums: Option<Vec<ScreensaverAlbumView>>,
    last_projected_syncing: Option<bool>,
    last_service_poll: Instant,
    active_qr_session_id: Option<String>,
    qr_stop_requested: Arc<AtomicBool>,
    style_changed_since_preview: Arc<AtomicBool>,
    manual_scrub_flag: Arc<AtomicBool>,
    undo_toast_flag: Arc<AtomicBool>,
    has_playable_photos: bool,
    last_hidden_count: usize,
    toast_until: Option<Instant>,
    decoded_cache: SharedPixelCache,
}

impl ScreensaverUiState {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let now = Instant::now();
        Self {
            tx,
            rx,
            decode_in_flight: false,
            prefetch_in_flight: false,
            prefetch_pending: false,
            neighbors: None,
            last_requested_slide_key: None,
            active: false,
            paused: false,
            motion_paused: false,
            active_slot: 0,
            slide_gen: 0,
            slide_started_at: now,
            exited_at: None,
            slots_cleared: true,
            started_on_page: None,
            started_active_app: None,
            last_activity_seq: crate::ui::screen::user_activity_seq(),
            last_activity_at: now,
            motion_activity_at: now,
            last_focus_mode: None,
            last_projected_settings: None,
            last_projected_albums: None,
            last_projected_syncing: None,
            last_service_poll: now - SERVICE_POLL_INTERVAL,
            active_qr_session_id: None,
            qr_stop_requested: Arc::new(AtomicBool::new(false)),
            style_changed_since_preview: Arc::new(AtomicBool::new(false)),
            manual_scrub_flag: Arc::new(AtomicBool::new(false)),
            undo_toast_flag: Arc::new(AtomicBool::new(false)),
            has_playable_photos: false,
            last_hidden_count: 0,
            toast_until: None,
            decoded_cache: SharedPixelCache::default(),
        }
    }

    pub fn worker_tx(&self) -> mpsc::UnboundedSender<ScreensaverWorkerMsg> {
        self.tx.clone()
    }

    pub fn qr_stop_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.qr_stop_requested)
    }

    pub fn style_dirty_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.style_changed_since_preview)
    }

    pub fn manual_scrub_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.manual_scrub_flag)
    }

    pub fn undo_toast_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.undo_toast_flag)
    }

    pub fn has_playable_photos(&self) -> bool {
        self.has_playable_photos
    }

    fn deactivate(&mut self, screen: &impl Screen) {
        if self.active {
            self.active = false;
            self.paused = false;
            self.motion_paused = false;
            self.exited_at = Some(Instant::now());
            self.slots_cleared = false;
            self.last_requested_slide_key = None;
            self.clear_neighbors(screen);
            self.started_on_page = None;
            self.started_active_app = None;
            self.toast_until = None;
            lock_cache(&self.decoded_cache).trim_inactive();
            self.manual_scrub_flag.store(false, Ordering::Release);
            self.undo_toast_flag.store(false, Ordering::Release);
            screen.set_screensaver_toast("", false);
            screen.set_screensaver_active(false);
            screen.set_screensaver_paused(false);
            screen.set_screensaver_motion_paused(false);
        }
    }

    fn cache_decoded_slide(&self, slide: &DecodedSlide) {
        if slide.cache_hit {
            return;
        }
        let pres = &slide.presentation;
        let max_edge = decode_max_edge(pres);
        let mut cache = lock_cache(&self.decoded_cache);
        if let Some(primary) = &slide.primary {
            cache.put(PhotoAssetKey::new(&pres.primary, max_edge), primary.clone());
        }
        if let (Some(photo), Some(pixels)) = (&pres.secondary, &slide.secondary) {
            cache.put(PhotoAssetKey::new(photo, max_edge), pixels.clone());
        }
    }

    /// Synchronous full hit for manual scrub and focal refresh.
    fn lookup_cached_slide(&self, pres: &SlidePresentation) -> Option<DecodedSlide> {
        let (primary, secondary) = lock_cache(&self.decoded_cache).lookup(pres);
        if pres.secondary.is_some() && secondary.is_none() {
            return None;
        }
        Some(DecodedSlide {
            key: SlideKey::from_presentation(pres),
            manual: false,
            presentation: pres.clone(),
            primary: Some(primary?),
            secondary,
            cache_hit: true,
        })
    }

    fn clear_neighbors(&mut self, screen: &impl Screen) {
        self.prefetch_pending = false;
        if self.neighbors.take().is_some() {
            for dir in [NeighborDir::Prev, NeighborDir::Next] {
                screen.set_screensaver_neighbor_slot(dir, &ScreensaverSlideSlotView::default());
            }
        }
    }

    fn publish_neighbor(&self, screen: &impl Screen, dir: NeighborDir, slide: DecodedSlide) {
        self.cache_decoded_slide(&slide);
        log::debug!(
            event = "screensaver_neighbor_ready",
            next = (dir == NeighborDir::Next),
            cache_hit = slide.cache_hit;
            "screensaver neighbor published"
        );
        let slot = slide_slot_from_decoded(slide.presentation, slide.primary, slide.secondary);
        screen.set_screensaver_neighbor_slot(dir, &slot);
    }

    fn refresh_neighbors(
        &mut self,
        controller: &Arc<QuackApplianceController>,
        screen: &impl Screen,
        portrait: bool,
        style: &str,
    ) {
        let svc = &controller.runtime().ctx.screensaver;
        let (prev, next) = svc.peek_neighbors(portrait, style);
        let plan = [prev, next];
        if self.neighbors.as_ref() == Some(&plan)
            && (!self.prefetch_pending || self.prefetch_in_flight)
        {
            return;
        }
        let mut cold = Vec::new();
        for (dir, pres) in [NeighborDir::Prev, NeighborDir::Next].into_iter().zip(&plan) {
            if let Some(slide) = pres.as_ref().and_then(|p| self.lookup_cached_slide(p)) {
                self.publish_neighbor(screen, dir, slide);
            } else {
                screen.set_screensaver_neighbor_slot(dir, &ScreensaverSlideSlotView::default());
                if let Some(pres) = pres {
                    cold.push((dir, pres.clone()));
                }
            }
        }
        self.neighbors = Some(plan);
        // Bound speculative work to a single batch. A newer slide can publish cached
        // neighbors now and queue its misses without blocking foreground navigation.
        self.prefetch_pending = !cold.is_empty() && self.prefetch_in_flight;
        if cold.is_empty() || self.prefetch_in_flight {
            return;
        }
        self.prefetch_in_flight = true;
        let svc = Arc::clone(svc);
        let cache = Arc::clone(&self.decoded_cache);
        let tx = self.tx.clone();
        let dirty = controller.ui_dirty_flag();
        controller.tokio_handle().spawn(async move {
            for (dir, pres) in cold {
                let Some(hydrated) = svc.hydrate_neighbor_slide(pres).await else {
                    continue;
                };
                let pixels = Arc::clone(&cache);
                if let Ok(slide) = tokio::task::spawn_blocking(move || {
                    decode_slide(&pixels, hydrated, false)
                }).await
                    && slide.primary.is_some()
                    && (slide.presentation.secondary.is_none() || slide.secondary.is_some())
                {
                    let _ = tx.send(ScreensaverWorkerMsg::NeighborReady { dir, slide });
                    dirty.store(true, Ordering::Release);
                }
            }
            let _ = tx.send(ScreensaverWorkerMsg::PrefetchFinished);
            dirty.store(true, Ordering::Release);
        });
    }

    fn publish_decoded_slide(
        &mut self,
        screen: &impl Screen,
        settings: &quack_agent::state::DeviceSettings,
        decoded: DecodedSlide,
    ) {
        self.cache_decoded_slide(&decoded);
        let cache_hit = decoded.cache_hit;
        let target_slot = if !self.active {
            0
        } else {
            1 - self.active_slot
        };
        let layout = decoded.presentation.layout.clone();
        let primary_focal_source = decoded.presentation.primary.focal_source.clone();
        let secondary_focal_source = decoded
            .presentation
            .secondary
            .as_ref()
            .map(|s| s.focal_source.clone())
            .unwrap_or_else(|| "none".to_string());
        let slot_view =
            slide_slot_from_decoded(decoded.presentation, decoded.primary, decoded.secondary);
        screen.set_screensaver_slot(target_slot, &slot_view);
        self.active_slot = target_slot;
        self.slide_gen = self.slide_gen.wrapping_add(1);
        // Edge taps, Hide and setup changes have no glide and retain the manual fade.
        let instant_cut = decoded.manual && screen.screensaver_committing();
        screen.set_screensaver_transition_ms(if instant_cut {
            0
        } else if decoded.manual {
            320
        } else {
            650
        });
        if decoded.manual {
            let now = Instant::now();
            self.last_activity_at = now;
            self.motion_activity_at = now;
        }
        screen.set_screensaver_active_slot(self.active_slot);
        screen.set_screensaver_slide_gen(self.slide_gen);
        self.last_requested_slide_key = Some(decoded.key);
        self.slide_started_at = Instant::now();
        if !self.active {
            self.active = true;
            self.motion_activity_at = Instant::now();
            self.exited_at = None;
            self.slots_cleared = false;
            self.started_on_page = Some(screen.get_page());
            self.started_active_app = Some(settings.active_app.clone());
            screen.set_screensaver_active(true);
        }
        log::info!(
            event = "screensaver_slide_ready",
            instant_cut = instant_cut,
            manual = decoded.manual,
            cache_hit = cache_hit,
            layout = layout.as_str(),
            slot = self.active_slot,
            slide_gen = self.slide_gen,
            primary_focal_source = primary_focal_source.as_str(),
            secondary_focal_source = secondary_focal_source.as_str();
            "screensaver slide published (manual={}, cache_hit={}, layout={}, focal={}/{})",
            decoded.manual,
            cache_hit,
            layout,
            primary_focal_source,
            secondary_focal_source
        );
    }

    pub fn poll(
        &mut self,
        controller: &Arc<QuackApplianceController>,
        screen: &impl Screen,
        phase: Phase,
        portrait: bool,
        dirty: bool,
    ) {
        let settings = controller.runtime().ctx.settings.get();
        let page = screen.get_page();
        let setup_open = screen.get_quack_screensaver_setup_open();
        let control_open = screen.get_control_open() || screen.get_control_dragging();
        let jobs_open = screen.get_jobs_sheet_open();
        let dialog_open = !screen.get_dialog().is_empty();
        let clock_editor_open = screen.get_clock_editor_open();
        let companion_open = screen.get_quack_companion_open();
        let presence_setup_open = screen.get_quack_presence_setup_open();
        let home_sheet_open = controller
            .active_home_sheet
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        let wake_enroll_open = controller
            .wake_enroll_controller()
            .is_some_and(|e| e.snapshot().open);
        let modal_overlay_open = setup_open
            || control_open
            || jobs_open
            || dialog_open
            || clock_editor_open
            || companion_open
            || presence_setup_open
            || home_sheet_open
            || wake_enroll_open;
        let voice_active = controller.is_voice_speaking();
        let video_keeps_awake = screen.get_mirror_active()
            || crate::ui::webview::visible()
            || crate::ui::webview::youtube_visible()
            || matches!(page.as_str(), "cameras" | "youtube" | "quack-youtube");
        let sound_playing = controller
            .runtime()
            .ctx
            .sounds
            .active()
            .is_some_and(|s| s.playing);
        let canvas_active = controller.runtime().ctx.canvas.is_active();

        let activity_seq = crate::ui::screen::user_activity_seq();
        let activity_changed = activity_seq != self.last_activity_seq;
        if activity_changed {
            self.last_activity_seq = activity_seq;
        }
        let focus_changed = self.last_focus_mode != Some(settings.focus_mode);
        if focus_changed {
            self.last_focus_mode = Some(settings.focus_mode);
        }

        let manual_scrub = self.active && self.manual_scrub_flag.load(Ordering::Acquire);
        if activity_changed
            || manual_scrub
            || focus_changed
            || phase != Phase::Home
            || page != "home"
            || modal_overlay_open
            || voice_active
            || video_keeps_awake
            || sound_playing
            || canvas_active
        {
            let now = Instant::now();
            self.last_activity_at = now;
            self.motion_activity_at = now;
        }

        let page_switched = self
            .started_on_page
            .as_deref()
            .is_some_and(|start_page| start_page != page);
        let app_switched = settings.active_app != "photos"
            && self
                .started_active_app
                .as_deref()
                .is_some_and(|start_app| start_app != settings.active_app);
        // Active voice conversations dock cleanly in the top Nest Hub bar and push the screensaver
        // down instead of closing it; urgent alarms/offline and modal overlays still suppress it.
        let suppressed_now = settings.focus_mode == FocusMode::Sleep
            || matches!(phase, Phase::Ringing | Phase::Offline)
            || modal_overlay_open
            || video_keeps_awake
            || sound_playing
            || canvas_active;

        if self.active && (suppressed_now || page_switched || app_switched) {
            controller.runtime().ctx.screensaver.stop();
            self.deactivate(screen);
            self.last_activity_at = Instant::now();
        }

        // 1. Drain completed off-UI-thread slide decodes and QR code renders.
        let previous_gen = self.slide_gen;
        let mut drained_prefetch = false;
        let mut cached_status: Option<serde_json::Value> = None;
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                ScreensaverWorkerMsg::PrefetchFinished => {
                    self.prefetch_in_flight = false;
                    drained_prefetch = true;
                }
                ScreensaverWorkerMsg::NeighborReady { dir, slide } => {
                    drained_prefetch = true;
                    if !self.active || self.neighbors.is_none() || screen.screensaver_night() {
                        continue;
                    }
                    // Active navigation or a catalog refresh may have overtaken this worker.
                    let (prev, next) = controller.runtime().ctx.screensaver
                        .peek_neighbors(portrait, &settings.screensaver_style);
                    let expected = match dir {
                        NeighborDir::Prev => prev,
                        NeighborDir::Next => next,
                    };
                    if expected.as_ref() == Some(&slide.presentation) {
                        self.publish_neighbor(screen, dir, slide);
                    }
                }
                ScreensaverWorkerMsg::SlideReady(decoded) => {
                    self.decode_in_flight = false;
                    if self.active && screen.screensaver_night() && !decoded.manual {
                        continue;
                    }
                    let still_suppressed = settings.focus_mode == FocusMode::Sleep
                        || matches!(phase, Phase::Ringing | Phase::Offline)
                        || screen.get_quack_screensaver_setup_open()
                        || screen.get_control_open()
                        || screen.get_control_dragging()
                        || screen.get_jobs_sheet_open()
                        || !screen.get_dialog().is_empty()
                        || screen.get_clock_editor_open()
                        || screen.get_quack_companion_open()
                        || screen.get_quack_presence_setup_open()
                        || controller
                            .active_home_sheet
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .is_some()
                        || controller
                            .wake_enroll_controller()
                            .is_some_and(|e| e.snapshot().open)
                        || controller.runtime().ctx.canvas.is_active();
                    if still_suppressed {
                        continue;
                    }
                    let status = cached_status.get_or_insert_with(|| {
                        controller.runtime().ctx.screensaver.status_json(&settings)
                    });
                    if status["active"].as_bool() != Some(true) {
                        continue;
                    }
                    self.publish_decoded_slide(screen, &settings, decoded);
                }
                ScreensaverWorkerMsg::SlideEmpty { activate } => {
                    self.decode_in_flight = false;
                    if activate && !self.active && !suppressed_now {
                        self.active = true;
                        self.motion_activity_at = Instant::now();
                        self.exited_at = None;
                        self.slots_cleared = false;
                        self.started_on_page = Some(screen.get_page());
                        self.started_active_app = Some(settings.active_app.clone());
                        self.slide_started_at = Instant::now();
                        screen.set_screensaver_active(true);
                    }
                }
                ScreensaverWorkerMsg::QrReady { session_id, qr } => {
                    if !screen.get_quack_screensaver_qr_open()
                        || controller.runtime().ctx.screensaver.qr_link_result(&session_id) != Some(false)
                    {
                        continue;
                    }
                    self.qr_stop_requested.store(false, Ordering::Release);
                    self.active_qr_session_id = Some(session_id);
                    screen.set_screensaver_qr(
                        true,
                        Some(Image::from_rgba8(qr)),
                        "Waiting for link from phone…",
                    );
                }
                ScreensaverWorkerMsg::QrFailed(err) => {
                    if screen.get_quack_screensaver_qr_open() {
                        screen.set_screensaver_qr(true, None, &err);
                    }
                }
            }
        }

        // 2. Keep SQLite album counts and focal scans off the tray gesture. Suppression,
        // worker draining and cleanup still run. Leave a refresh due on dismissal.
        let sync_due = dirty || self.last_service_poll.elapsed() >= SERVICE_POLL_INTERVAL;
        if control_open && self.active_qr_session_id.is_none() {
            self.last_service_poll = Instant::now() - SERVICE_POLL_INTERVAL;
        } else if sync_due {
            self.last_service_poll = Instant::now();
            self.sync_from_service(
                controller,
                screen,
                &settings,
                portrait,
                suppressed_now,
                drained_prefetch,
                cached_status,
            );
        }

        if screen.screensaver_night() {
            // Night freezes the active photo but must drop speculative image references.
            self.clear_neighbors(screen);
        } else if self.active && !self.decode_in_flight && self.last_requested_slide_key.is_some()
            && (self.slide_gen != previous_gen || sync_due || self.neighbors.is_none()
                || (self.prefetch_pending && !self.prefetch_in_flight))
        {
            self.refresh_neighbors(controller, screen, portrait, &settings.screensaver_style);
        }

        // 2b. Pause ambient Ken Burns motion once unattended after activation (without pausing
        // the slideshow), and resume immediately on touch, manual slide nav, voice, or presence.
        let presence_near = screen.get_quack_presence_near();
        let want_motion_paused = self.active
            && !presence_near
            && self.motion_activity_at.elapsed() >= UNATTENDED_KEN_BURNS_HOLD;
        if want_motion_paused != self.motion_paused {
            self.motion_paused = want_motion_paused;
            screen.set_screensaver_motion_paused(want_motion_paused);
            log::info!(
                event = "screensaver_motion_state",
                motion_paused = want_motion_paused,
                presence_near = presence_near,
                idle_secs = self.motion_activity_at.elapsed().as_secs();
                "screensaver Ken Burns motion {}",
                if want_motion_paused {
                    "paused (unattended)"
                } else {
                    "resumed"
                }
            );
        }

        // 3. Automatic slide cadence while active & unpaused.
        let slide_secs = settings.screensaver_slide_seconds.max(5);
        if self.active
            && !self.paused
            && !screen.screensaver_browsing()
            && !screen.screensaver_night()
            && !self.decode_in_flight
            && self.slide_started_at.elapsed() >= Duration::from_secs(u64::from(slide_secs))
        {
            self.dispatch_next_slide(
                controller,
                screen,
                portrait,
                settings.screensaver_style.clone(),
            );
        }

        // 4. Expire Hide / Undo toast once its timeout elapses.
        if self.toast_until.is_some_and(|until| Instant::now() >= until) {
            self.toast_until = None;
            screen.set_screensaver_toast("", false);
        }

        // 5. Automatic idle entry on the Clock page (never in Sleep focus).
        let on_clock_page = page == "home" && !modal_overlay_open;
        if !self.active
            && !self.decode_in_flight
            && settings.screensaver_enabled
            && settings.screensaver_idle_seconds > 0
            && phase == Phase::Home
            && on_clock_page
            && settings.focus_mode != FocusMode::Sleep
            && !voice_active
            && !video_keeps_awake
            && !sound_playing
            && !canvas_active
            && self.last_activity_at.elapsed()
                >= Duration::from_secs(u64::from(settings.screensaver_idle_seconds))
        {
            self.dispatch_start(
                controller,
                screen,
                portrait,
                settings.screensaver_style.clone(),
                settings.screensaver_album_mix.clone(),
                settings.screensaver_on_this_day,
            );
        }

        // 6. Release the active crossfade textures after the exit transition.
        if !self.active
            && !self.slots_cleared
            && self
                .exited_at
                .is_some_and(|at| at.elapsed() >= EXIT_CLEANUP_DELAY)
        {
            screen.clear_screensaver_slots();
            self.slots_cleared = true;
        }
    }

    fn sync_from_service(
        &mut self,
        controller: &Arc<QuackApplianceController>,
        screen: &impl Screen,
        settings: &quack_agent::state::DeviceSettings,
        portrait: bool,
        suppressed_now: bool,
        drained_prefetch: bool,
        cached_status: Option<serde_json::Value>,
    ) {
        let svc = &controller.runtime().ctx.screensaver;
        let status = cached_status.unwrap_or_else(|| svc.status_json(settings));
        let svc_active = status["active"].as_bool().unwrap_or(false);
        let svc_paused = status["paused"].as_bool().unwrap_or(false);
        let hidden_count = status["hidden_count"].as_u64().unwrap_or(0) as usize;
        let hidden_changed = svc_active && hidden_count != self.last_hidden_count;
        screen.set_screensaver_hidden_count(hidden_count as i32);
        if svc_active {
            if hidden_count > self.last_hidden_count {
                self.undo_toast_flag.store(false, Ordering::Release);
                screen.set_screensaver_toast("Photo hidden", true);
                self.toast_until = Some(Instant::now() + Duration::from_secs(5));
            } else if hidden_count < self.last_hidden_count
                || self.undo_toast_flag.swap(false, Ordering::AcqRel)
            {
                self.undo_toast_flag.store(false, Ordering::Release);
                screen.set_screensaver_toast("Photo restored", false);
                self.toast_until = Some(Instant::now() + Duration::from_secs(2));
            }
        } else {
            self.undo_toast_flag.store(false, Ordering::Release);
            if self.toast_until.take().is_some() {
                screen.set_screensaver_toast("", false);
            }
        }
        self.last_hidden_count = hidden_count;

        let effective_style = status["style"]
            .as_str()
            .unwrap_or(&settings.screensaver_style)
            .to_string();
        let selected_ids: Vec<String> = serde_json::from_value(status["selected_albums"].clone())
            .unwrap_or_default();
        let albums: Vec<AlbumSummary> =
            serde_json::from_value(status["albums"].clone()).unwrap_or_default();
        self.has_playable_photos = albums.iter().any(|a| a.enabled && a.photo_count > 0);
        let current_slide: Option<SlidePresentation> =
            serde_json::from_value(status["current_slide"].clone()).ok();

        let syncing = controller.screensaver_syncing();
        if self.last_projected_syncing != Some(syncing) {
            self.last_projected_syncing = Some(syncing);
            screen.set_screensaver_syncing(syncing);
        }

        let static_ids: HashSet<&str> = svc.config().sources.iter().map(|s| s.id()).collect();
        let album_views: Vec<ScreensaverAlbumView> = albums
            .iter()
            .map(|a| {
                let selected = a.enabled
                    && (selected_ids.is_empty() || selected_ids.iter().any(|id| id == &a.id));
                let row_status = if syncing && a.enabled {
                    "Syncing".to_string()
                } else if a.last_error.is_some() {
                    "Sync issue".to_string()
                } else if a.last_sync_epoch.is_none() && a.photo_count == 0 {
                    "Waiting to sync".to_string()
                } else if a.cached_count < a.photo_count {
                    format!("{} ready", a.cached_count)
                } else {
                    "Ready".to_string()
                };
                let removable = !static_ids.contains(a.id.as_str())
                    && a.id != "demo-landscapes"
                    && a.id != "demo-portraits";
                ScreensaverAlbumView {
                    id: a.id.clone(),
                    label: a.label.clone(),
                    photo_count: a.photo_count as i32,
                    selected,
                    status: row_status,
                    removable,
                }
            })
            .collect();
        if self.last_projected_albums.as_ref() != Some(&album_views) {
            self.last_projected_albums = Some(album_views.clone());
            screen.set_screensaver_albums(&album_views);
        }

        let summary = format_screensaver_summary(
            settings.screensaver_enabled,
            settings.screensaver_slide_seconds,
            &settings.screensaver_album_mix,
            &albums,
            &selected_ids,
        );
        let projected = ProjectedScreensaverSettings {
            revision: settings.revision,
            enabled: settings.screensaver_enabled,
            summary: summary.clone(),
            show_clock: settings.screensaver_show_clock,
            show_caption: settings.screensaver_show_caption,
            style: effective_style.clone(),
            slide_seconds: settings.screensaver_slide_seconds,
            idle_seconds: settings.screensaver_idle_seconds,
            album_mix: settings.screensaver_album_mix.clone(),
            on_this_day: settings.screensaver_on_this_day,
        };
        let style_changed = self
            .last_projected_settings
            .as_ref()
            .is_some_and(|p| p.style != effective_style);
        if self.last_projected_settings.as_ref() != Some(&projected) {
            if self
                .last_projected_settings
                .as_ref()
                .is_none_or(|p| p.on_this_day != settings.screensaver_on_this_day)
                && svc.on_this_day_priority() != settings.screensaver_on_this_day
            {
                let svc_bg = Arc::clone(svc);
                let dirty_bg = controller.ui_dirty_flag();
                let otd = settings.screensaver_on_this_day;
                let mix = settings.screensaver_album_mix.clone();
                controller.tokio_handle().spawn(async move {
                    let _ = tokio::task::spawn_blocking(move || {
                        svc_bg.set_on_this_day_priority(otd, &mix)
                    })
                    .await;
                    dirty_bg.store(true, Ordering::Release);
                });
            }
            self.last_projected_settings = Some(projected);
            let slide_ms = (settings.screensaver_slide_seconds.max(5) as i32) * 1000;
            screen.set_screensaver_settings(
                settings.screensaver_enabled,
                &summary,
                settings.screensaver_show_clock,
                settings.screensaver_show_caption,
                &effective_style,
                settings.screensaver_slide_seconds as i32,
                settings.screensaver_idle_seconds as i32,
                &settings.screensaver_album_mix,
                settings.screensaver_on_this_day,
                slide_ms,
            );
        }

        if let Some(id) = self.active_qr_session_id.as_deref() {
            let result = controller.runtime().ctx.screensaver.qr_link_result(id);
            if result != Some(false) {
                self.active_qr_session_id = None;
                if result == Some(true) {
                    screen.set_screensaver_qr(false, None, "Album linked");
                    controller.trigger_screensaver_sync();
                } else if !self.qr_stop_requested.swap(false, Ordering::AcqRel) {
                    screen.set_screensaver_qr(
                        screen.get_quack_screensaver_qr_open(),
                        None,
                        "Link expired · Close and tap + Add Album again",
                    );
                }
            }
        }

        if !svc_active && self.active {
            self.deactivate(screen);
            return;
        }

        if svc_active && !suppressed_now {
            if svc_paused != self.paused {
                self.paused = svc_paused;
                screen.set_screensaver_paused(svc_paused);
                if !svc_paused {
                    self.slide_started_at = Instant::now();
                }
            }
            if let Some(pres) = current_slide {
                let key = SlideKey::from_presentation(&pres);
                let manual_pending = self.manual_scrub_flag.load(Ordering::Acquire) || style_changed;
                let frozen = self.active && screen.screensaver_night() && !manual_pending;
                if !frozen && Some(&key) != self.last_requested_slide_key.as_ref() && !self.decode_in_flight {
                    let manual = self.manual_scrub_flag.swap(false, Ordering::AcqRel)
                        || style_changed
                        || hidden_changed
                        || screen.screensaver_browsing();
                    if let Some(mut cached) = self.lookup_cached_slide(&pres) {
                        cached.manual = manual;
                        self.publish_decoded_slide(screen, settings, cached);
                    } else {
                        self.decode_in_flight = true;
                        self.last_requested_slide_key = Some(key);
                        let svc = Arc::clone(&controller.runtime().ctx.screensaver);
                        let tx = self.tx.clone();
                        let c_wake = Arc::clone(controller);
                        let cache = Arc::clone(&self.decoded_cache);
                        controller.tokio_handle().spawn(async move {
                            let msg = hydrate_and_decode_slide(
                                svc,
                                cache,
                                pres,
                                portrait,
                                effective_style,
                                false,
                                manual,
                            )
                            .await;
                            let _ = tx.send(msg);
                            c_wake.mark_ui_dirty();
                        });
                    }
                } else if !screen.screensaver_night()
                    && !self.decode_in_flight
                    && !drained_prefetch
                    && Some(&key) == self.last_requested_slide_key.as_ref()
                    && self.manual_scrub_flag.swap(false, Ordering::AcqRel)
                {
                    // Boundary scrub (e.g., Previous on the first photo) returns the same slide;
                    // clear the one-shot flag so it cannot keep last_activity_at pinned forever.
                    let now = Instant::now();
                    self.last_activity_at = now;
                    self.motion_activity_at = now;
                }
            } else if !self.active && !self.decode_in_flight {
                self.active = true;
                self.motion_activity_at = Instant::now();
                self.exited_at = None;
                self.slots_cleared = false;
                self.started_on_page = Some(screen.get_page());
                self.started_active_app = Some(settings.active_app.clone());
                self.slide_started_at = Instant::now();
                screen.set_screensaver_active(true);
            }
        }
    }

    fn dispatch_start(
        &mut self,
        controller: &Arc<QuackApplianceController>,
        screen: &impl Screen,
        portrait: bool,
        style: String,
        album_mix: String,
        on_this_day: bool,
    ) {
        if !self.manual_scrub_flag.load(Ordering::Acquire) {
            screen.set_screensaver_transition_ms(650);
        }
        self.decode_in_flight = true;
        let svc = Arc::clone(&controller.runtime().ctx.screensaver);
        let tx = self.tx.clone();
        let c_wake = Arc::clone(controller);
        let cache = Arc::clone(&self.decoded_cache);
        controller.tokio_handle().spawn(async move {
            let start_svc = Arc::clone(&svc);
            let style_for_start = style.clone();
            let start_res = tokio::task::spawn_blocking(move || {
                start_svc.start_with_on_this_day(
                    None,
                    None,
                    portrait,
                    &style_for_start,
                    &album_mix,
                    on_this_day,
                )
            })
            .await;
            let msg = match start_res {
                Ok(Ok(Some(pres))) => {
                    hydrate_and_decode_slide(svc, cache, pres, portrait, style, true, false).await
                }
                Ok(Ok(None)) => ScreensaverWorkerMsg::SlideEmpty { activate: true },
                Ok(Err(err)) => {
                    log::warn!("screensaver auto-start failed: {err}");
                    ScreensaverWorkerMsg::SlideEmpty { activate: false }
                }
                Err(err) => {
                    log::warn!("screensaver auto-start task failed: {err}");
                    ScreensaverWorkerMsg::SlideEmpty { activate: false }
                }
            };
            let _ = tx.send(msg);
            c_wake.mark_ui_dirty();
        });
    }

    fn dispatch_next_slide(
        &mut self,
        controller: &Arc<QuackApplianceController>,
        screen: &impl Screen,
        portrait: bool,
        default_style: String,
    ) {
        self.manual_scrub_flag.store(false, Ordering::Release);
        screen.set_screensaver_transition_ms(650);
        self.decode_in_flight = true;
        let svc = Arc::clone(&controller.runtime().ctx.screensaver);
        let tx = self.tx.clone();
        let c_wake = Arc::clone(controller);
        let cache = Arc::clone(&self.decoded_cache);
        controller.tokio_handle().spawn(async move {
            let next_svc = Arc::clone(&svc);
            let style_for_next = default_style.clone();
            let next_res = tokio::task::spawn_blocking(move || {
                next_svc.next_slide(portrait, &style_for_next)
            })
            .await;
            let msg = match next_res {
                Ok(Some(pres)) => {
                    hydrate_and_decode_slide(svc, cache, pres, portrait, default_style, false, false).await
                }
                Ok(None) | Err(_) => ScreensaverWorkerMsg::SlideEmpty { activate: false },
            };
            let _ = tx.send(msg);
            c_wake.mark_ui_dirty();
        });
    }
}

/// A cold diptych decodes in parallel. A partial hit decodes only the missing photo.
fn decode_or_reuse(
    cache: &SharedPixelCache,
    pres: &SlidePresentation,
) -> (Option<PhotoPixels>, Option<PhotoPixels>, bool) {
    let (primary, secondary) = lock_cache(cache).lookup(pres);
    if primary.is_some() && (pres.secondary.is_none() || secondary.is_some()) {
        return (primary, secondary, true);
    }
    if primary.is_none() && secondary.is_none() {
        let (primary, secondary) = decode_slide_off_thread(pres);
        return (primary, secondary, false);
    }

    log::info!(
        event = "screensaver_partial_cache_hit",
        primary_hit = primary.is_some(),
        secondary_hit = secondary.is_some();
        "reusing one decoded photo"
    );
    let max_edge = decode_max_edge(pres);
    let primary = primary.or_else(|| decode_photo_path(&pres.primary.asset_path, max_edge));
    let secondary = secondary.or_else(|| {
        pres.secondary
            .as_ref()
            .and_then(|photo| decode_photo_path(&photo.asset_path, max_edge))
    });
    (primary, secondary, false)
}

fn decode_slide(
    cache: &SharedPixelCache,
    presentation: SlidePresentation,
    manual: bool,
) -> DecodedSlide {
    let (primary, secondary, cache_hit) = decode_or_reuse(cache, &presentation);
    DecodedSlide {
        key: SlideKey::from_presentation(&presentation),
        manual,
        presentation,
        primary,
        secondary,
        cache_hit,
    }
}

async fn hydrate_and_decode_slide(
    svc: Arc<ScreensaverService>,
    cache: SharedPixelCache,
    pres: SlidePresentation,
    portrait: bool,
    style: String,
    activate_on_empty: bool,
    manual: bool,
) -> ScreensaverWorkerMsg {
    let t0 = Instant::now();
    let Some(hydrated) = svc.hydrate_slide(pres, portrait, &style).await else {
        return ScreensaverWorkerMsg::SlideEmpty {
            activate: activate_on_empty,
        };
    };
    let hydrate_ms = t0.elapsed().as_millis() as u64;
    let t_decode = Instant::now();
    match tokio::task::spawn_blocking(move || decode_slide(&cache, hydrated, manual)).await {
        Ok(decoded) => {
            let decode_ms = t_decode.elapsed().as_millis() as u64;
            log::info!(
                event = "screensaver_slide_decoded",
                manual = manual,
                cache_hit = decoded.cache_hit,
                layout = decoded.presentation.layout.as_str(),
                hydrate_ms = hydrate_ms,
                decode_ms = decode_ms,
                total_ms = t0.elapsed().as_millis() as u64;
                "screensaver slide decoded in {}ms (hydrate={}ms, decode={}ms, cache_hit={}, manual={})",
                t0.elapsed().as_millis(),
                hydrate_ms,
                decode_ms,
                decoded.cache_hit,
                manual
            );
            ScreensaverWorkerMsg::SlideReady(decoded)
        }
        Err(_) => ScreensaverWorkerMsg::SlideEmpty {
            activate: activate_on_empty,
        },
    }
}

pub fn wire_screensaver_callbacks(
    screen: &impl Screen,
    controller: Arc<QuackApplianceController>,
    worker_tx: mpsc::UnboundedSender<ScreensaverWorkerMsg>,
    qr_stop_flag: Arc<AtomicBool>,
    style_dirty_flag: Arc<AtomicBool>,
    manual_scrub_flag: Arc<AtomicBool>,
    undo_toast_flag: Arc<AtomicBool>,
) {
    {
        let c = Arc::clone(&controller);
        screen.on_quack_screensaver_exit(move || {
            c.invoke_touch("screensaver.stop", json!({}));
        });
    }
    {
        let c = Arc::clone(&controller);
        let scrub = Arc::clone(&manual_scrub_flag);
        screen.on_quack_screensaver_next(move || {
            scrub.store(true, Ordering::Release);
            c.invoke_touch("screensaver.next", json!({}));
        });
    }
    {
        let c = Arc::clone(&controller);
        let scrub = Arc::clone(&manual_scrub_flag);
        screen.on_quack_screensaver_prev(move || {
            scrub.store(true, Ordering::Release);
            c.invoke_touch("screensaver.prev", json!({}));
        });
    }
    {
        let c = Arc::clone(&controller);
        let scrub = Arc::clone(&manual_scrub_flag);
        screen.on_quack_screensaver_hide_current(move || {
            scrub.store(true, Ordering::Release);
            c.invoke_touch("screensaver.hide_current", json!({}));
        });
    }
    {
        let c = Arc::clone(&controller);
        let scrub = Arc::clone(&manual_scrub_flag);
        let undo_toast = Arc::clone(&undo_toast_flag);
        screen.on_quack_screensaver_undo_hide(move || {
            scrub.store(true, Ordering::Release);
            undo_toast.store(true, Ordering::Release);
            c.invoke_touch("screensaver.unhide_last", json!({}));
        });
    }
    {
        let c = Arc::clone(&controller);
        screen.on_quack_screensaver_restore_hidden(move || {
            c.invoke_touch("screensaver.restore_hidden", json!({}));
        });
    }
    {
        let c = Arc::clone(&controller);
        screen.on_quack_screensaver_enabled_changed(move |enabled| {
            c.invoke_touch("settings.patch", json!({ "screensaver_enabled": enabled }));
        });
    }
    {
        let c = Arc::clone(&controller);
        screen.on_quack_screensaver_show_clock_changed(move |enabled| {
            c.invoke_touch("settings.patch", json!({ "screensaver_show_clock": enabled }));
        });
    }
    {
        let c = Arc::clone(&controller);
        screen.on_quack_screensaver_show_caption_changed(move |enabled| {
            c.invoke_touch("settings.patch", json!({ "screensaver_show_caption": enabled }));
        });
    }
    {
        let c = Arc::clone(&controller);
        screen.on_quack_screensaver_open_setup(move || {
            c.invoke_touch("screensaver.stop", json!({}));
            c.mark_ui_dirty();
        });
    }
    {
        let c = Arc::clone(&controller);
        screen.on_quack_screensaver_slide_seconds_changed(move |secs| {
            c.invoke_touch(
                "settings.patch",
                json!({ "screensaver_slide_seconds": secs.clamp(5, 300) }),
            );
        });
    }
    {
        let c = Arc::clone(&controller);
        screen.on_quack_screensaver_idle_seconds_changed(move |secs| {
            c.invoke_touch(
                "settings.patch",
                json!({ "screensaver_idle_seconds": secs.clamp(0, 3600) }),
            );
        });
    }
    {
        let c = Arc::clone(&controller);
        let style_dirty = Arc::clone(&style_dirty_flag);
        screen.on_quack_screensaver_style_changed(move |style| {
            style_dirty.store(true, Ordering::Release);
            c.invoke_touch("settings.patch", json!({ "screensaver_style": style }));
        });
    }
    {
        let c = Arc::clone(&controller);
        screen.on_quack_screensaver_mix_mode_changed(move |mix| {
            c.invoke_touch("settings.patch", json!({ "screensaver_album_mix": mix }));
        });
    }
    {
        let c = Arc::clone(&controller);
        let style_dirty = Arc::clone(&style_dirty_flag);
        screen.on_quack_screensaver_on_this_day_changed(move |enabled| {
            style_dirty.store(true, Ordering::Release);
            c.invoke_touch("settings.patch", json!({ "screensaver_on_this_day": enabled }));
        });
    }
    {
        let c = Arc::clone(&controller);
        screen.on_quack_screensaver_album_toggled(move |album_id| {
            let svc = &c.runtime().ctx.screensaver;
            let settings = c.runtime().ctx.settings.get();
            let status = svc.status_json(&settings);
            let albums: Vec<AlbumSummary> =
                serde_json::from_value(status["albums"].clone()).unwrap_or_default();
            let enabled_ids: Vec<String> = albums
                .iter()
                .filter(|a| a.enabled)
                .map(|a| a.id.clone())
                .collect();
            let current: Vec<String> =
                serde_json::from_value(status["selected_albums"].clone()).unwrap_or_default();
            let mut next_ids: Vec<String> = if current.is_empty() {
                enabled_ids.clone()
            } else {
                current
            };
            if let Some(pos) = next_ids.iter().position(|id| id == &album_id) {
                if next_ids.len() > 1 {
                    next_ids.remove(pos);
                }
            } else if enabled_ids.iter().any(|id| id == &album_id) {
                next_ids.push(album_id);
            }
            c.invoke_touch("screensaver.set_albums", json!({ "album_ids": next_ids }));
        });
    }
    {
        let c = Arc::clone(&controller);
        screen.on_quack_screensaver_album_removed(move |album_id| {
            c.invoke_touch("screensaver.remove_album", json!({ "album_id": album_id }));
        });
    }
    {
        let c = Arc::clone(&controller);
        let tx = worker_tx;
        screen.on_quack_screensaver_start_qr_link(move || {
            let svc = Arc::clone(&c.runtime().ctx.screensaver);
            let tx = tx.clone();
            let dirty = c.ui_dirty_flag();
            // Reuse the listener already reachable from the household network.
            let session = c.companion_handle().and_then(|handle| {
                let addr = handle.local_addr();
                let ip = if addr.ip().is_unspecified() {
                    detect_lan_ipv4().parse::<std::net::IpAddr>().ok()?
                } else {
                    addr.ip()
                };
                if ip.is_loopback() && std::env::var_os("QUACK_QA_FIXTURES").is_none() {
                    return None;
                }
                Some(svc.start_qr_link_session(ip, addr.port()))
            });
            c.tokio_handle().spawn_blocking(move || {
                let message = match session {
                    Some(session) => match encode_qr_rgba(&session.url, QR_IMAGE_SIZE) {
                        Some(qr) => ScreensaverWorkerMsg::QrReady {
                            session_id: session.session_id,
                            qr,
                        },
                        None => ScreensaverWorkerMsg::QrFailed(
                            "Could not create the QR. Close and try again.".into(),
                        ),
                    },
                    None => ScreensaverWorkerMsg::QrFailed(
                        "Phone Companion must be reachable on Wi-Fi.".into(),
                    ),
                };
                let _ = tx.send(message);
                dirty.store(true, Ordering::Release);
            });
        });
    }
    {
        let c = Arc::clone(&controller);
        let stop_flag = Arc::clone(&qr_stop_flag);
        screen.on_quack_screensaver_stop_qr_link(move || {
            stop_flag.store(true, Ordering::Release);
            c.runtime().ctx.screensaver.stop_qr_link_session();
            c.mark_ui_dirty();
        });
    }
    {
        let c = Arc::clone(&controller);
        screen.on_quack_screensaver_sync_now(move || {
            c.trigger_screensaver_sync_via_tool();
        });
    }
    {
        let c = Arc::clone(&controller);
        let style_dirty = Arc::clone(&style_dirty_flag);
        screen.on_quack_screensaver_preview(move || {
            let need_next = style_dirty.swap(false, Ordering::AcqRel);
            c.invoke_touch("screensaver.start", json!({}));
            if need_next {
                c.invoke_touch("screensaver.next", json!({}));
            }
        });
    }
    {
        let c = Arc::clone(&controller);
        let stop_flag = Arc::clone(&qr_stop_flag);
        screen.on_quack_screensaver_setup_closed(move || {
            stop_flag.store(true, Ordering::Release);
            c.runtime().ctx.screensaver.stop_qr_link_session();
            c.mark_ui_dirty();
        });
    }
}

pub fn spawn_periodic_sync(
    tokio_rt: &tokio::runtime::Runtime,
    svc: Arc<ScreensaverService>,
    syncing: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
    ui_dirty: Arc<AtomicBool>,
) {
    tokio_rt.spawn(async move {
        // Defer initial sync briefly so startup stays snappy.
        tokio::select! {
            _ = notify.notified() => {}
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
        loop {
            if !svc.all_sources().is_empty() {
                syncing.store(true, Ordering::Release);
                ui_dirty.store(true, Ordering::Release);
                if let Err(err) = svc.sync_all().await {
                    log::warn!("screensaver periodic sync failed: {err}");
                }
                syncing.store(false, Ordering::Release);
                ui_dirty.store(true, Ordering::Release);
            }
            let poll_mins = min_poll_minutes(&svc.all_sources());
            tokio::select! {
                _ = notify.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(u64::from(poll_mins) * 60)) => {}
            }
        }
    });
}

fn min_poll_minutes(sources: &[ScreensaverSourceConfig]) -> u32 {
    sources
        .iter()
        .filter(|s| s.enabled())
        .filter_map(|s| match s {
            ScreensaverSourceConfig::IcloudSharedAlbum { poll_minutes, .. }
            | ScreensaverSourceConfig::GooglePhotosSharedAlbum { poll_minutes, .. }
            | ScreensaverSourceConfig::HttpPlugin { poll_minutes, .. } => {
                Some((*poll_minutes).max(1))
            }
            ScreensaverSourceConfig::LocalFolder { .. } => None,
        })
        .min()
        .unwrap_or(DEFAULT_POLL_MINUTES)
}

pub fn format_screensaver_summary(
    enabled: bool,
    slide_seconds: u32,
    album_mix: &str,
    albums: &[AlbumSummary],
    selected_ids: &[String],
) -> String {
    if !enabled {
        return match albums.len() {
            0 => "Off".to_string(),
            1 => "Off · 1 album".to_string(),
            n => format!("Off · {n} albums"),
        };
    }
    if albums.is_empty() {
        return "Add a photo album".to_string();
    }
    let active: Vec<&AlbumSummary> = albums
        .iter()
        .filter(|a| a.enabled && (selected_ids.is_empty() || selected_ids.iter().any(|s| s == &a.id)))
        .collect();
    if active.is_empty() {
        return "Add a photo album".to_string();
    }
    if active.len() == 1 {
        return format!("{} · {}s", active[0].label, slide_seconds);
    }
    let mix_label = if album_mix.eq_ignore_ascii_case("shuffle") {
        "Shuffle"
    } else {
        "Alternate"
    };
    format!("{} albums · {}s · {mix_label}", active.len(), slide_seconds)
}

fn clamp_focal(v: f32, fallback: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        fallback
    }
}

fn slide_slot_from_decoded(
    pres: SlidePresentation,
    primary: Option<SharedPixelBuffer<Rgba8Pixel>>,
    secondary: Option<SharedPixelBuffer<Rgba8Pixel>>,
) -> ScreensaverSlideSlotView {
    let m = &pres.primary.motion;
    let map_pan = |v: f32| ((0.5 - v) * 2.0).clamp(-1.0, 1.0);
    let subtitle = format_slide_subtitle(
        &pres.primary.location_label,
        pres.primary.taken_at_epoch,
        &pres.primary.album_label,
    );
    let diptych = pres.layout == "diptych" && secondary.is_some();
    let focal_x = clamp_focal(pres.primary.focal_x, 0.5);
    let focal_y = clamp_focal(
        pres.primary.focal_y,
        if pres.primary.height > pres.primary.width {
            0.30
        } else {
            0.38
        },
    );
    let (focal_x_secondary, focal_y_secondary) = match pres.secondary.as_ref().filter(|_| diptych) {
        Some(sec) => (
            clamp_focal(sec.focal_x, 0.5),
            clamp_focal(
                sec.focal_y,
                if sec.height > sec.width { 0.30 } else { 0.38 },
            ),
        ),
        None => (0.5, 0.35),
    };
    ScreensaverSlideSlotView {
        image: primary.map(Image::from_rgba8).unwrap_or_default(),
        image_secondary: secondary.map(Image::from_rgba8).unwrap_or_default(),
        diptych,
        caption: match pres.secondary.as_ref().filter(|_| diptych) {
            Some(photo) if !photo.caption.is_empty() && !pres.primary.caption.is_empty() => {
                format!("{} · {}", pres.primary.caption, photo.caption)
            }
            Some(photo) if pres.primary.caption.is_empty() => photo.caption.clone(),
            _ => pres.primary.caption,
        },
        album_label: subtitle,
        memory_badge: pres.primary.memory_badge,
        focal_x,
        focal_y,
        focal_x_secondary,
        focal_y_secondary,
        start_scale: m.start_scale,
        end_scale: m.end_scale,
        start_x: map_pan(m.start_x),
        end_x: map_pan(m.end_x),
        start_y: map_pan(m.start_y),
        end_y: map_pan(m.end_y),
    }
}

pub fn decode_slide_off_thread(
    pres: &SlidePresentation,
) -> (
    Option<SharedPixelBuffer<Rgba8Pixel>>,
    Option<SharedPixelBuffer<Rgba8Pixel>>,
) {
    let max_edge = decode_max_edge(pres);
    match pres.secondary.as_ref() {
        Some(sec) => std::thread::scope(|s| {
            let p_handle = s.spawn(|| decode_photo_path(&pres.primary.asset_path, max_edge));
            let secondary = decode_photo_path(&sec.asset_path, max_edge);
            let primary = p_handle.join().ok().flatten();
            (primary, secondary)
        }),
        None => (decode_photo_path(&pres.primary.asset_path, max_edge), None),
    }
}

fn decode_photo_path(path: &Path, max_edge: u32) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let img = crate::ui::camera::decode_bounded_image(path).ok()?;
    let resized = if img.width() > max_edge || img.height() > max_edge {
        img.resize(max_edge, max_edge, FilterType::Triangle)
    } else {
        img
    };
    let rgba = resized.to_rgba8();
    let (width, height) = rgba.dimensions();
    Some(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        rgba.as_raw(),
        width,
        height,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "fbdev")]
    #[test]
    fn night_discards_pending_day_slide_but_accepts_a_manual_scrub() {
        use crate::config::Config;
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::QuackRuntimeConfig;

        let temp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.paths.state_dir = temp.path().display().to_string();
        config.audio.backend = "null".into();
        let mut runtime = QuackRuntimeConfig::new(temp.path());
        runtime.screensaver_demo_fixtures = true;
        runtime.screensaver_cache_dir = Some(temp.path().join("photos"));
        let controller = QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
        let display = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &display.screen;
        let mut saver = ScreensaverUiState::new();
        let svc = &controller.runtime().ctx.screensaver;
        let presentation = svc.start(None, None, false, "memories", "shuffle").unwrap().unwrap();
        Screen::set_screensaver_active(screen, true);
        Screen::set_night(screen, true, "", false);
        saver.active = true;
        saver.last_requested_slide_key = Some(SlideKey::from_presentation(&presentation));
        // In-flight automatic Day decode must be dropped in Night WITHOUT clearing manual_scrub_flag.
        saver.decode_in_flight = true;
        saver.manual_scrub_flag.store(true, Ordering::Release);
        saver.tx.send(ScreensaverWorkerMsg::SlideReady(DecodedSlide {
            key: SlideKey::from_presentation(&presentation), manual: false,
            presentation: presentation.clone(), primary: None, secondary: None, cache_hit: false,
        })).unwrap();
        saver.poll(&controller, screen, Phase::Home, false, true);
        assert!(!saver.decode_in_flight);
        assert!(saver.manual_scrub_flag.load(Ordering::Acquire), "auto SlideReady must preserve pending Night swipe flag");
        assert_eq!(screen.get_quack_screensaver_active_slot(), 0);
        assert_eq!(screen.get_quack_screensaver_slide_gen(), 0);

        // Explicit manual decode then publishes cleanly in Night.
        saver.manual_scrub_flag.store(false, Ordering::Release);
        saver.decode_in_flight = true;
        saver.tx.send(ScreensaverWorkerMsg::SlideReady(DecodedSlide {
            key: SlideKey::from_presentation(&presentation), manual: true,
            presentation: presentation.clone(), primary: None, secondary: None, cache_hit: false,
        })).unwrap();
        saver.poll(&controller, screen, Phase::Home, false, true);
        assert!(!saver.decode_in_flight);
        assert_eq!(screen.get_quack_screensaver_active_slot(), 1);
        assert_eq!(screen.get_quack_screensaver_slide_gen(), 1);
    }

    #[test]
    fn qr_bitmap_is_220x220_white_bordered_and_contains_black_modules() {
        let qr = encode_qr_rgba("http://192.0.2.50:43210/screensaver/link?s=0123456789abcdef", 220)
            .expect("qr bitmap");
        assert_eq!(qr.width(), 220);
        assert_eq!(qr.height(), 220);
        // Top-left corner must be pure white border.
        assert_eq!(
            qr.as_slice()[0],
            Rgba8Pixel {
                r: 255,
                g: 255,
                b: 255,
                a: 255
            }
        );
        // Must contain dark modules.
        assert!(qr.as_slice().iter().any(|&px| {
            px == Rgba8Pixel {
                r: 0,
                g: 0,
                b: 0,
                a: 255
            }
        }));
    }

    #[test]
    fn summary_formatting_is_concise_and_secret_free() {
        assert_eq!(
            format_screensaver_summary(false, 18, "alternate", &[], &[]),
            "Off"
        );
        let one = vec![AlbumSummary {
            id: "fam".into(),
            label: "Family Favorites".into(),
            kind: "icloud_shared_album".into(),
            enabled: true,
            priority: 10,
            photo_count: 12,
            cached_count: 12,
            last_sync_epoch: Some(1),
            last_error: None,
        }];
        assert_eq!(
            format_screensaver_summary(false, 18, "alternate", &one, &[]),
            "Off · 1 album"
        );
        assert_eq!(
            format_screensaver_summary(true, 18, "alternate", &one, &[]),
            "Family Favorites · 18s"
        );
        assert_eq!(
            format_screensaver_summary(true, 18, "alternate", &[], &[]),
            "Add a photo album"
        );
        let two = vec![
            one[0].clone(),
            AlbumSummary {
                id: "trips".into(),
                label: "Trips".into(),
                kind: "local_folder".into(),
                enabled: true,
                priority: 20,
                photo_count: 8,
                cached_count: 8,
                last_sync_epoch: Some(1),
                last_error: None,
            },
        ];
        assert_eq!(
            format_screensaver_summary(true, 30, "shuffle", &two, &[]),
            "2 albums · 30s · Shuffle"
        );
    }

    #[test]
    fn slide_slot_handles_empty_caption_with_and_without_location_cleanly() {
        use quack_agent::screensaver::{KenBurnsMotion, SlidePhoto};
        use std::path::PathBuf;

        let mk_photo = |caption: &str, location: &str, taken_at: i64, album: &str| SlidePhoto {
            album_id: "companion-iphone".into(),
            album_label: album.into(),
            guid: "g1".into(),
            caption: caption.into(),
            taken_at_epoch: taken_at,
            width: 1280,
            height: 800,
            focal_x: 0.5,
            focal_y: 0.5,
            focal_source: "default".into(),
            asset_path: PathBuf::new(),
            motion: KenBurnsMotion {
                start_scale: 1.01,
                end_scale: 1.08,
                start_x: 0.5,
                end_x: 0.5,
                start_y: 0.5,
                end_y: 0.5,
                preset_index: 0,
            },
            memory_badge: String::new(),
            location_label: location.into(),
            people: Vec::new(),
        };

        // Empty caption + location present (no date/album) -> clean location with zero stray `·`.
        let with_loc = slide_slot_from_decoded(
            SlidePresentation {
                layout: "single".into(),
                primary: mk_photo("", "Haifa, Israel", 0, ""),
                secondary: None,
            },
            None,
            None,
        );
        assert_eq!(with_loc.caption, "");
        assert_eq!(with_loc.album_label, "Haifa, Israel");
        assert!(!with_loc.album_label.contains('·'));

        // Empty caption + no location/date/album -> both caption and subtitle empty.
        let empty = slide_slot_from_decoded(
            SlidePresentation {
                layout: "single".into(),
                primary: mk_photo("", "", 0, ""),
                secondary: None,
            },
            None,
            None,
        );
        assert_eq!(empty.caption, "");
        assert_eq!(empty.album_label, "");

        // Diptych where both captions are empty -> empty caption (no stray `·`).
        let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(2, 2);
        buf.make_mut_slice().fill(Rgba8Pixel { r: 10, g: 20, b: 30, a: 255 });
        let diptych_empty = slide_slot_from_decoded(
            SlidePresentation {
                layout: "diptych".into(),
                primary: mk_photo("", "Tel Aviv", 0, ""),
                secondary: Some(mk_photo("", "", 0, "")),
            },
            Some(buf.clone()),
            Some(buf.clone()),
        );
        assert_eq!(diptych_empty.caption, "");
        assert_eq!(diptych_empty.album_label, "Tel Aviv");

        // Diptych where only secondary has a caption -> no leading `·`.
        let diptych_one = slide_slot_from_decoded(
            SlidePresentation {
                layout: "diptych".into(),
                primary: mk_photo("", "Tel Aviv", 0, ""),
                secondary: Some(mk_photo("Gordon Beach", "", 0, "")),
            },
            Some(buf.clone()),
            Some(buf),
        );
        assert_eq!(diptych_one.caption, "Gordon Beach");
    }

    #[cfg(feature = "fbdev")]
    #[test]
    fn control_tray_defers_photo_inventory_until_dismissal() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = temp.path().display().to_string();
        config.audio.backend = "null".into();
        let mut runtime = quack_agent::QuackRuntimeConfig::new(temp.path());
        runtime.screensaver_demo_fixtures = true;
        runtime.screensaver_cache_dir = Some(temp.path().join("photos"));
        let controller =
            QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
        let display = crate::ui::renderer::prepare_fb(
            crate::ui::renderer::Kind::Headless, Path::new(""), 0,
        ).unwrap();
        let screen = &display.screen;
        let mut saver = ScreensaverUiState::new();
        screen.set_control_open(true);
        saver.poll(&controller, screen, Phase::Home, false, true);
        assert!(saver.last_projected_albums.is_none());
        assert!(!screen.get_quack_screensaver_active());
        screen.set_control_open(false);
        saver.poll(&controller, screen, Phase::Home, false, false);
        assert!(saver.has_playable_photos());
        assert!(!screen.get_quack_screensaver_active());
    }

    #[cfg(feature = "fbdev")]
    #[test]
    fn app_open_photos_keeps_active_screensaver_and_prev_hits_decoded_lru_synchronously() {
        use crate::config::Config;
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::QuackRuntimeConfig;

        let temp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.paths.state_dir = temp.path().display().to_string();
        config.audio.backend = "null".into();
        let mut runtime = QuackRuntimeConfig::new(temp.path());
        runtime.screensaver_demo_fixtures = true;
        runtime.screensaver_cache_dir = Some(temp.path().join("photos"));
        let controller =
            QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
        let display = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &display.screen;
        let mut saver = ScreensaverUiState::new();
        let svc = &controller.runtime().ctx.screensaver;

        let first = svc
            .start(None, None, false, "classic", "alternate")
            .unwrap()
            .expect("first slide");
        let mut px1 = SharedPixelBuffer::<Rgba8Pixel>::new(4, 4);
        px1.make_mut_slice()
            .fill(Rgba8Pixel { r: 20, g: 40, b: 80, a: 255 });
        let settings_clock = controller.runtime().ctx.settings.get();
        saver.publish_decoded_slide(
            screen,
            &settings_clock,
            DecodedSlide {
                key: SlideKey::from_presentation(&first),
                manual: false,
                presentation: first.clone(),
                primary: Some(px1),
                secondary: None,
                cache_hit: false,
            },
        );
        assert!(saver.active);
        assert_eq!(saver.started_active_app.as_deref(), Some("clock"));
        assert_eq!(lock_cache(&saver.decoded_cache).len(), 1);

        // Switching `active_app` to `"photos"` while screensaver is already active must NOT stop it.
        controller
            .runtime()
            .ctx
            .settings
            .set_active_app("photos")
            .unwrap();
        saver.poll(&controller, screen, Phase::Home, false, true);
        assert!(
            saver.active && screen.get_quack_screensaver_active(),
            "app.open(photos) must keep already-active screensaver running"
        );

        // Advance to second slide, cache it, then step back to first -> synchronous 0 ms LRU hit.
        let second = svc.next_slide(false, "classic").expect("second slide");
        assert_ne!(first.primary.guid, second.primary.guid);
        let mut px2 = SharedPixelBuffer::<Rgba8Pixel>::new(4, 4);
        px2.make_mut_slice()
            .fill(Rgba8Pixel { r: 90, g: 30, b: 50, a: 255 });
        let settings_now = controller.runtime().ctx.settings.get();
        saver.publish_decoded_slide(
            screen,
            &settings_now,
            DecodedSlide {
                key: SlideKey::from_presentation(&second),
                manual: true,
                presentation: second.clone(),
                primary: Some(px2),
                secondary: None,
                cache_hit: false,
            },
        );
        let gen_before_prev = screen.get_quack_screensaver_slide_gen();
        let back = svc.prev_slide().expect("prev returns first slide");
        assert_eq!(back.primary.guid, first.primary.guid);
        saver.manual_scrub_flag.store(true, Ordering::Release);
        saver.poll(&controller, screen, Phase::Home, false, true);
        assert!(
            !saver.decode_in_flight,
            "returning to a cached slide must publish synchronously without spawning decode"
        );
        assert_eq!(
            screen.get_quack_screensaver_slide_gen(),
            gen_before_prev + 1,
            "LRU hit must advance slide_gen immediately"
        );

        saver.deactivate(screen);
        assert!(!saver.active);
        assert!(saver.lookup_cached_slide(&back).is_some());
    }

    #[cfg(feature = "fbdev")]
    #[test]
    fn prefetch_warms_both_neighbors_and_manual_next_cuts_without_waiting_for_workers() {
        use crate::config::Config;
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::QuackRuntimeConfig;

        let temp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.paths.state_dir = temp.path().display().to_string();
        config.audio.backend = "null".into();
        let mut runtime = QuackRuntimeConfig::new(temp.path());
        runtime.screensaver_demo_fixtures = true;
        runtime.screensaver_cache_dir = Some(temp.path().join("photos"));
        let controller =
            QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
        let display = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &display.screen;
        let mut saver = ScreensaverUiState::new();
        let svc = &controller.runtime().ctx.screensaver;
        Screen::set_state(screen, "home");
        Screen::set_page(screen, "home");
        Screen::set_still(screen, true);
        Screen::set_night(screen, false, "", false);
        let first = svc.start(None, Some("classic"), false, "classic", "alternate")
            .unwrap().unwrap();
        let active = svc.next_slide(false, "classic").unwrap();
        let next = svc.peek_neighbors(false, "classic").1.unwrap();
        let settings = controller.runtime().ctx.settings.get();
        let decoded = decode_slide(&saver.decoded_cache, active.clone(), false);
        saver.publish_decoded_slide(screen, &settings, decoded);
        saver.poll(&controller, screen, Phase::Home, false, true);
        assert!(saver.prefetch_in_flight && !saver.decode_in_flight);
        let deadline = Instant::now() + Duration::from_secs(10);
        while saver.prefetch_in_flight && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            saver.poll(&controller, screen, Phase::Home, false, false);
        }
        assert!(!saver.prefetch_in_flight);
        assert_eq!(svc.current_presentation(), Some(active.clone()));
        assert_eq!(screen.get_quack_screensaver_slide_gen(), 1);
        assert!(screen.get_quack_screensaver_slot_prev().image.size().width > 0);
        assert!(screen.get_quack_screensaver_slot_next().image.size().width > 0);
        let stale = saver.lookup_cached_slide(&first).expect("previous preloaded");
        assert!(saver.lookup_cached_slide(&next).unwrap().cache_hit);
        {
            let cache = lock_cache(&saver.decoded_cache);
            assert!(cache.bytes() <= DECODED_PHOTO_CACHE_MAX_BYTES);
            assert!(cache.len() <= DECODED_PHOTO_CACHE_CAPACITY);
        }

        // A second speculative job and its stale completion cannot gate or publish over Next.
        saver.prefetch_in_flight = true;
        let navigation = Arc::clone(svc);
        let scrub = saver.manual_scrub_flag();
        Screen::on_quack_screensaver_next(screen, move || {
            scrub.store(true, Ordering::Release);
            navigation.next_slide(false, "classic").unwrap();
        });
        use slint::LogicalPosition;
        use slint::platform::{PointerEventButton, WindowEvent};
        slint::platform::update_timers_and_animations();
        let window = screen.window();
        let _ = window.take_snapshot().unwrap();
        let button = PointerEventButton::Left;
        let position = LogicalPosition::new(960.0, 400.0);
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        let position = LogicalPosition::new(320.0, 400.0);
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
        assert!(screen.screensaver_browsing());
        assert_eq!(svc.current_presentation().as_ref(), Some(&next));
        saver.poll(&controller, screen, Phase::Home, false, true);
        assert!(!saver.decode_in_flight);
        assert_eq!(screen.get_quack_screensaver_slide_gen(), 2);
        assert_eq!(screen.get_quack_screensaver_transition_ms(), 0);
        assert_eq!(saver.last_requested_slide_key, Some(SlideKey::from_presentation(&next)));
        let previous_image = screen.get_quack_screensaver_slot_prev().image;
        saver.tx.send(ScreensaverWorkerMsg::NeighborReady {
            dir: NeighborDir::Prev, slide: stale,
        }).unwrap();
        saver.poll(&controller, screen, Phase::Home, false, false);
        assert_eq!(screen.get_quack_screensaver_slot_prev().image, previous_image);
        assert_eq!(screen.get_quack_screensaver_slide_gen(), 2);
        assert_eq!(svc.current_presentation(), Some(next));
        Screen::set_night(screen, true, "", false);
        saver.poll(&controller, screen, Phase::Home, false, true);
        assert_eq!(screen.get_quack_screensaver_slot_prev().image.size().width, 0);
        assert_eq!(screen.get_quack_screensaver_slot_next().image.size().width, 0);
        assert_eq!(screen.get_quack_screensaver_slide_gen(), 2);
    }

    fn fixture_photo(dir: &Path, guid: &str, preset: usize, focal_y: f32) -> SlidePhoto {
        SlidePhoto {
            album_id: "fixture".into(),
            album_label: "Fixture".into(),
            guid: guid.into(),
            caption: String::new(),
            taken_at_epoch: 0,
            width: 16,
            height: 10,
            focal_x: 0.5,
            focal_y,
            focal_source: "default".into(),
            asset_path: dir.join(format!("{guid}.png")),
            motion: quack_agent::screensaver::KenBurnsMotion {
                start_scale: 1.01,
                end_scale: 1.08,
                start_x: 0.5,
                end_x: 0.5,
                start_y: 0.5,
                end_y: 0.5,
                preset_index: preset,
            },
            memory_badge: String::new(),
            location_label: String::new(),
            people: Vec::new(),
        }
    }

    fn diptych(primary: &SlidePhoto, secondary: &SlidePhoto) -> SlidePresentation {
        SlidePresentation {
            layout: "diptych".into(),
            primary: primary.clone(),
            secondary: Some(secondary.clone()),
        }
    }

    fn colored_photo(dir: &Path, id: u8) -> SlidePhoto {
        let photo = fixture_photo(dir, &id.to_string(), 0, 0.38);
        image::RgbImage::from_pixel(16, 10, image::Rgb([id, 80, 120]))
            .save(&photo.asset_path)
            .unwrap();
        photo
    }

    #[test]
    fn revisited_slide_hits_decoded_lru_despite_new_preset_and_hydrated_focal() {
        let temp = tempfile::tempdir().unwrap();
        let mk = |guid: &str, preset, focal_y| fixture_photo(temp.path(), guid, preset, focal_y);
        let single = |photo: SlidePhoto| SlidePresentation {
            layout: "single".into(),
            primary: photo,
            secondary: None,
        };
        image::RgbImage::from_pixel(16, 10, image::Rgb([40, 80, 120]))
            .save(temp.path().join("g1.png"))
            .unwrap();

        let saver = ScreensaverUiState::new();
        let first = single(mk("g1", 0, 0.38));
        let (primary, secondary, hit) = decode_or_reuse(&saver.decoded_cache, &first);
        assert!(!hit, "first visit decodes");
        let primary = primary.expect("fixture decodes");
        saver.cache_decoded_slide(&DecodedSlide {
            key: SlideKey::from_presentation(&first),
            manual: false,
            presentation: first.clone(),
            primary: Some(primary.clone()),
            secondary,
            cache_hit: false,
        });

        // Same photo again: rotated Ken Burns preset + focal refined by hydration/vision.
        let revisit = single(mk("g1", 3, 0.81));
        assert_ne!(SlideKey::from_presentation(&first), SlideKey::from_presentation(&revisit));
        std::fs::remove_file(temp.path().join("g1.png")).unwrap(); // a decode now would fail
        for _ in 0..3 {
            let (p, _, hit) = decode_or_reuse(&saver.decoded_cache, &revisit);
            assert!(hit, "repeated lookups of a published photo must hit the LRU");
            assert_eq!(p.unwrap().as_slice(), primary.as_slice());
        }
        let sync = saver
            .lookup_cached_slide(&revisit)
            .expect("UI-thread scrub path hits the same LRU");
        assert!(sync.cache_hit);
        assert_eq!(sync.key, SlideKey::from_presentation(&revisit));
        assert_eq!(sync.presentation.primary.motion.preset_index, 3);

        // A different layout decodes at another max edge: never reuse those pixels.
        let mut diptych = revisit.clone();
        diptych.layout = "diptych".into();
        assert!(!decode_or_reuse(&saver.decoded_cache, &diptych).2);

        // Insert enough distinct photo keys to exercise the entry cap even for tiny images.
        for i in 0..DECODED_PHOTO_CACHE_CAPACITY {
            let photo = mk(&format!("new-{i}"), 0, 0.38);
            lock_cache(&saver.decoded_cache)
                .put(PhotoAssetKey::new(&photo, SINGLE_MAX_EDGE), primary.clone());
        }
        assert_eq!(
            lock_cache(&saver.decoded_cache).len(),
            DECODED_PHOTO_CACHE_CAPACITY
        );
        assert!(
            saver.lookup_cached_slide(&revisit).is_none(),
            "LRU evicts beyond capacity"
        );
    }

    #[test]
    fn diptychs_reuse_photos_with_new_partners_and_in_reverse_order() {
        let dir = tempfile::tempdir().unwrap();
        let [a, b, c] = [1, 2, 3].map(|id| colored_photo(dir.path(), id));
        let saver = ScreensaverUiState::new();
        let first = decode_slide(&saver.decoded_cache, diptych(&a, &b), false);
        assert!(!first.cache_hit);
        saver.cache_decoded_slide(&first);
        std::fs::remove_file(&a.asset_path).unwrap();
        std::fs::remove_file(&b.asset_path).unwrap();

        let partial = decode_slide(&saver.decoded_cache, diptych(&a, &c), false);
        assert!(!partial.cache_hit);
        assert_eq!(partial.primary.as_ref().unwrap().as_slice()[0].r, 1);
        assert_eq!(partial.secondary.as_ref().unwrap().as_slice()[0].r, 3);
        saver.cache_decoded_slide(&partial);

        let reversed = decode_slide(&saver.decoded_cache, diptych(&b, &a), false);
        assert!(reversed.cache_hit);
        assert_eq!(reversed.primary.unwrap().as_slice()[0].r, 2);
        assert_eq!(reversed.secondary.unwrap().as_slice()[0].r, 1);

        // A new asset path for the same GUID must decode the replacement. Its partner still hits.
        let mut changed = a.clone();
        changed.asset_path = c.asset_path;
        let replacement = decode_slide(&saver.decoded_cache, diptych(&changed, &b), false);
        assert!(!replacement.cache_hit);
        assert_eq!(replacement.primary.unwrap().as_slice()[0].r, 3);
        assert_eq!(replacement.secondary.unwrap().as_slice()[0].r, 2);
    }

    #[test]
    fn decoded_photo_lru_evicts_by_rgba_bytes_and_recency() {
        let mut cache = DecodedPixelCache::default();
        let key = |id: u8| PhotoAssetKey {
            guid: id.to_string(),
            asset_path: PathBuf::from(id.to_string()),
            max_edge: SINGLE_MAX_EDGE,
        };
        let pixels = PhotoPixels::new(1024, 1024);
        for id in 0..6 {
            cache.put(key(id), pixels.clone());
        }
        assert_eq!(cache.bytes(), DECODED_PHOTO_CACHE_MAX_BYTES);
        assert!(cache.get(&key(0)).is_some());
        cache.put(key(6), pixels.clone());
        assert_eq!(cache.bytes(), DECODED_PHOTO_CACHE_MAX_BYTES);
        assert!(cache.get(&key(1)).is_none());
        assert!(cache.get(&key(0)).is_some());
        cache.put(key(6), PhotoPixels::new(1, 1));
        assert_eq!(cache.bytes(), 5 * 1024 * 1024 * 4 + 4);
        cache.put(key(7), PhotoPixels::new(3072, 2049));
        assert!(cache.get(&key(7)).is_none());
        assert!(cache.bytes() <= DECODED_PHOTO_CACHE_MAX_BYTES);
    }

    #[cfg(feature = "fbdev")]
    #[test]
    fn shuffled_diptychs_reuse_photos_across_deactivation_in_requested_order() {
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::state::DeviceSettings;

        let dir = tempfile::tempdir().unwrap();
        let photos: Vec<_> = (0..8).map(|id| colored_photo(dir.path(), id)).collect();
        let pairs = [
            (0, 1),
            (2, 3),
            (4, 5),
            (6, 7),
            (3, 0),
            (7, 2),
            (1, 4),
            (5, 6),
            (6, 4),
            (1, 5),
            (0, 3),
            (2, 7),
            (5, 2),
            (4, 0),
            (3, 6),
            (7, 1),
        ];
        let display = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &display.screen;
        let settings = DeviceSettings::default();
        let mut saver = ScreensaverUiState::new();
        let mut hits = 0;
        for (index, (a, b)) in pairs.into_iter().enumerate() {
            if index == 8 {
                saver.deactivate(screen);
                assert!(!saver.active);
                assert_eq!(
                    lock_cache(&saver.decoded_cache).len(),
                    INACTIVE_PHOTO_CACHE_CAPACITY
                );
            }
            let pres = diptych(&photos[a], &photos[b]);
            let expected_key = SlideKey::from_presentation(&pres);
            let decoded = decode_slide(&saver.decoded_cache, pres, false);
            assert_eq!(decoded.primary.as_ref().unwrap().as_slice()[0].r, a as u8);
            assert_eq!(decoded.secondary.as_ref().unwrap().as_slice()[0].r, b as u8);
            if index == 8 {
                assert!(decoded.cache_hit, "recent photos survive the exit");
            }
            hits += usize::from(decoded.cache_hit);
            saver.publish_decoded_slide(screen, &settings, decoded);
            assert!(saver.active);
            assert_eq!(saver.last_requested_slide_key.as_ref(), Some(&expected_key));
            assert_eq!(screen.get_quack_screensaver_slide_gen(), index as i32 + 1);
        }
        assert!(
            hits * 2 >= pairs.len(),
            "only {hits} full hits in {} slides",
            pairs.len()
        );
    }

    #[test]
    fn slide_slot_forwards_clamped_primary_and_secondary_focal_points_and_invalidates_key() {
        use quack_agent::screensaver::{KenBurnsMotion, SlidePhoto};
        use std::path::PathBuf;

        let mk_photo = |guid: &str, fx: f32, fy: f32, w: u32, h: u32| SlidePhoto {
            album_id: "companion_family".into(),
            album_label: "Family".into(),
            guid: guid.into(),
            caption: String::new(),
            taken_at_epoch: 0,
            width: w,
            height: h,
            focal_x: fx,
            focal_y: fy,
            focal_source: "vision_face".into(),
            asset_path: PathBuf::new(),
            motion: KenBurnsMotion {
                start_scale: 1.01,
                end_scale: 1.08,
                start_x: 0.5,
                end_x: 0.5,
                start_y: 0.5,
                end_y: 0.5,
                preset_index: 0,
            },
            memory_badge: String::new(),
            location_label: String::new(),
            people: Vec::new(),
        };

        let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(4, 4);
        buf.make_mut_slice()
            .fill(Rgba8Pixel { r: 20, g: 30, b: 40, a: 255 });

        let pres_a = SlidePresentation {
            layout: "diptych".into(),
            primary: mk_photo("p1", 0.14, 0.18, 900, 1200),
            secondary: Some(mk_photo("p2", 1.4, f32::NAN, 900, 1200)),
        };
        let key_a = SlideKey::from_presentation(&pres_a);
        let slot = slide_slot_from_decoded(pres_a.clone(), Some(buf.clone()), Some(buf));
        assert!(slot.diptych);
        assert!((slot.focal_x - 0.14).abs() < 1e-4);
        assert!((slot.focal_y - 0.18).abs() < 1e-4);
        assert!((slot.focal_x_secondary - 1.0).abs() < 1e-4, "out-of-range focal_x must clamp to 1.0");
        assert!((slot.focal_y_secondary - 0.30).abs() < 1e-4, "NaN portrait focal_y must fall back to 0.30");

        let mut pres_b = pres_a;
        pres_b.primary.focal_y = 0.82;
        assert_ne!(
            key_a,
            SlideKey::from_presentation(&pres_b),
            "SlideKey must invalidate cached slide when focal coordinates update"
        );
    }

    #[test]
    fn quack_screensaver_slint_uses_100ms_slide_ms_cadence_and_motion_paused() {
        let slint_src = include_str!("../../spike-ui/ui/design/quack-screensaver.slint");
        let start = slint_src
            .find("ken-burns-timer := Timer")
            .expect("ken-burns-timer block must exist in quack-screensaver.slint");
        let rest = &slint_src[start..];
        let end = rest
            .find("hud-timer := Timer")
            .expect("hud-timer must follow ken-burns-timer");
        let timer_block = &rest[..end];

        assert!(
            timer_block.contains("interval: 100ms;"),
            "ken-burns-timer must step at calm 100ms cadence, got:\n{timer_block}"
        );
        assert!(
            !timer_block.contains("16ms"),
            "ken-burns-timer must not use 16ms 60fps polling, got:\n{timer_block}"
        );
        assert!(
            timer_block.contains("!root.motion-paused"),
            "ken-burns-timer must stop when motion-paused is true, got:\n{timer_block}"
        );
        assert!(
            timer_block.contains("root.slide-ms"),
            "ken-burns-timer step must use root.slide-ms, got:\n{timer_block}"
        );
        assert!(
            !timer_block.contains("18000.0"),
            "ken-burns-timer step must not hardcode 18000.0, got:\n{timer_block}"
        );
    }

    #[cfg(feature = "fbdev")]
    #[test]
    fn unattended_screensaver_pauses_ken_burns_while_advancing_slides_and_resumes_on_activity_or_presence() {
        use crate::config::Config;
        use crate::ui::QuackAutoPresenceView;
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::QuackRuntimeConfig;

        let temp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.paths.state_dir = temp.path().display().to_string();
        config.audio.backend = "null".into();
        let mut runtime = QuackRuntimeConfig::new(temp.path());
        runtime.screensaver_demo_fixtures = true;
        runtime.screensaver_cache_dir = Some(temp.path().join("photos"));
        let controller =
            QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
        let display = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &display.screen;
        let mut saver = ScreensaverUiState::new();
        let svc = &controller.runtime().ctx.screensaver;

        let first = svc
            .start(None, None, false, "memories", "alternate")
            .unwrap()
            .expect("first slide");
        let mut px1 = SharedPixelBuffer::<Rgba8Pixel>::new(4, 4);
        px1.make_mut_slice()
            .fill(Rgba8Pixel { r: 30, g: 60, b: 90, a: 255 });
        let settings = controller.runtime().ctx.settings.get();
        saver.publish_decoded_slide(
            screen,
            &settings,
            DecodedSlide {
                key: SlideKey::from_presentation(&first),
                manual: false,
                presentation: first.clone(),
                primary: Some(px1),
                secondary: None,
                cache_hit: false,
            },
        );

        // (a) Recently active / attended screensaver keeps Ken Burns motion running.
        saver.poll(&controller, screen, Phase::Home, false, true);
        assert!(saver.active && screen.get_quack_screensaver_active());
        assert!(!saver.motion_paused);
        assert!(!screen.get_quack_screensaver_motion_paused());
        assert!(!screen.get_quack_screensaver_paused());

        // (b) After the unattended hold window with no presence, Ken Burns pauses while the
        // slideshow remains active/unpaused and continues scheduling slide advances.
        let stale_at = Instant::now() - UNATTENDED_KEN_BURNS_HOLD - Duration::from_secs(5);
        saver.motion_activity_at = stale_at;
        saver.poll(&controller, screen, Phase::Home, false, false);
        assert!(saver.active && screen.get_quack_screensaver_active());
        assert!(
            saver.motion_paused && screen.get_quack_screensaver_motion_paused(),
            "unattended screensaver must pause Ken Burns motion"
        );
        assert!(
            !screen.get_quack_screensaver_paused(),
            "unattended motion pause must NOT pause the slideshow itself"
        );

        // Slide cadence still advances on schedule while motion_paused is true.
        let slide_secs = u64::from(settings.screensaver_slide_seconds.max(5));
        saver.slide_started_at = Instant::now() - Duration::from_secs(slide_secs + 1);
        saver.poll(&controller, screen, Phase::Home, false, false);
        assert!(
            saver.decode_in_flight,
            "automatic slide advance must still dispatch while motion_paused is true"
        );
        assert!(
            saver.motion_paused && screen.get_quack_screensaver_motion_paused(),
            "automatic slide dispatch must keep unattended motion paused"
        );

        // Publishing an automatic slide advances slide_gen without unpausing unattended motion.
        let second = svc.next_slide(false, "memories").expect("second slide");
        let gen_before = screen.get_quack_screensaver_slide_gen();
        let mut px2 = SharedPixelBuffer::<Rgba8Pixel>::new(4, 4);
        px2.make_mut_slice()
            .fill(Rgba8Pixel { r: 80, g: 40, b: 20, a: 255 });
        saver
            .tx
            .send(ScreensaverWorkerMsg::SlideReady(DecodedSlide {
                key: SlideKey::from_presentation(&second),
                manual: false,
                presentation: second,
                primary: Some(px2),
                secondary: None,
                cache_hit: false,
            }))
            .unwrap();
        saver.poll(&controller, screen, Phase::Home, false, false);
        assert_eq!(screen.get_quack_screensaver_slide_gen(), gen_before + 1);
        assert!(
            saver.motion_paused && screen.get_quack_screensaver_motion_paused(),
            "automatic slide transition must preserve unattended motion pause"
        );

        // (c) Presence approach resumes Ken Burns immediately; departing pauses it again.
        Screen::set_quack_auto_presence(
            screen,
            &QuackAutoPresenceView {
                near: true,
                zone: "Near".into(),
                ..Default::default()
            },
        );
        saver.poll(&controller, screen, Phase::Home, false, false);
        assert!(
            !saver.motion_paused && !screen.get_quack_screensaver_motion_paused(),
            "presence approach must immediately resume Ken Burns motion"
        );
        Screen::set_quack_auto_presence(
            screen,
            &QuackAutoPresenceView {
                near: false,
                zone: "Empty".into(),
                ..Default::default()
            },
        );
        saver.poll(&controller, screen, Phase::Home, false, false);
        assert!(
            saver.motion_paused && screen.get_quack_screensaver_motion_paused(),
            "leaving presence range while still unattended must pause Ken Burns again"
        );

        // (d) User touch activity resumes Ken Burns immediately.
        crate::ui::screen::record_user_activity();
        saver.poll(&controller, screen, Phase::Home, false, false);
        assert!(
            !saver.motion_paused && !screen.get_quack_screensaver_motion_paused(),
            "touch activity must immediately resume Ken Burns motion"
        );

        // (e) Manual slide navigation resumes Ken Burns immediately.
        saver.motion_activity_at = stale_at;
        saver.poll(&controller, screen, Phase::Home, false, false);
        assert!(saver.motion_paused && screen.get_quack_screensaver_motion_paused());
        saver.manual_scrub_flag.store(true, Ordering::Release);
        saver.poll(&controller, screen, Phase::Home, false, false);
        assert!(
            !saver.motion_paused && !screen.get_quack_screensaver_motion_paused(),
            "manual slide nav must immediately resume Ken Burns motion"
        );
        saver.manual_scrub_flag.store(false, Ordering::Release);

        // (f) Voice activity (non-Home phase) resumes Ken Burns immediately.
        saver.motion_activity_at = stale_at;
        saver.poll(&controller, screen, Phase::Home, false, false);
        assert!(saver.motion_paused && screen.get_quack_screensaver_motion_paused());
        saver.poll(&controller, screen, Phase::Listening, false, false);
        assert!(
            !saver.motion_paused && !screen.get_quack_screensaver_motion_paused(),
            "voice activity must immediately resume Ken Burns motion"
        );

        // (g) Deactivating clears motion_paused and any sticky manual_scrub_flag cleanly.
        saver.motion_activity_at = stale_at;
        saver.poll(&controller, screen, Phase::Home, false, false);
        assert!(saver.motion_paused && screen.get_quack_screensaver_motion_paused());
        saver.manual_scrub_flag.store(true, Ordering::Release);
        saver.deactivate(screen);
        assert!(!saver.motion_paused && !screen.get_quack_screensaver_motion_paused());
        assert!(
            !saver.manual_scrub_flag.load(Ordering::Acquire),
            "deactivate must clear manual_scrub_flag so future idle auto-entry is never blocked"
        );

        // (h) Boundary scrub (Previous on the first photo returns the same SlideKey) must clear
        // manual_scrub_flag and must NOT disable automatic screensaver entry after exit.
        let _ = controller.runtime().ctx.settings.patch(
            quack_agent::state::SettingsPatch {
                screensaver_enabled: Some(true),
                screensaver_idle_seconds: Some(60),
                ..Default::default()
            },
        );
        let first_again = svc
            .start(None, None, false, "memories", "alternate")
            .unwrap()
            .expect("first slide");
        let mut px3 = SharedPixelBuffer::<Rgba8Pixel>::new(4, 4);
        px3.make_mut_slice()
            .fill(Rgba8Pixel { r: 20, g: 30, b: 40, a: 255 });
        let settings_after = controller.runtime().ctx.settings.get();
        // Pre-activation inactivity > 120s must NOT enter already motion-paused.
        saver.last_activity_at = Instant::now() - Duration::from_secs(300);
        saver.motion_activity_at = Instant::now() - Duration::from_secs(300);
        saver.publish_decoded_slide(
            screen,
            &settings_after,
            DecodedSlide {
                key: SlideKey::from_presentation(&first_again),
                manual: false,
                presentation: first_again,
                primary: Some(px3),
                secondary: None,
                cache_hit: false,
            },
        );
        saver.poll(&controller, screen, Phase::Home, false, true);
        assert!(
            !saver.motion_paused && !screen.get_quack_screensaver_motion_paused(),
            "screensaver activation after long idle must start with Ken Burns moving"
        );

        // Tap Previous on the first photo (same slide returned) then exit.
        let _ = svc.prev_slide();
        saver.manual_scrub_flag.store(true, Ordering::Release);
        saver.poll(&controller, screen, Phase::Home, false, true);
        assert!(
            !saver.manual_scrub_flag.load(Ordering::Acquire),
            "unchanged-slide manual scrub (Prev on first photo) must clear manual_scrub_flag"
        );
        svc.stop();
        saver.deactivate(screen);
        saver.last_activity_at = Instant::now() - Duration::from_secs(65);
        saver.poll(&controller, screen, Phase::Home, false, false);
        assert!(
            saver.decode_in_flight || saver.active,
            "automatic idle screensaver entry must still fire after Prev on first photo + exit"
        );
    }
}
