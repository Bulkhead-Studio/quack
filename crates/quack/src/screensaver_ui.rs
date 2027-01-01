// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Off-UI-thread Photo Screen Saver decoding, Ken Burns slot swapping, idle entry,
//! Sleep suppression, periodic background album sync, and zero-typing QR phone link.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::companion_ui::{QR_IMAGE_SIZE, detect_lan_ipv4, encode_qr_rgba};

use quack_agent::screensaver::{
    AlbumSummary, DEFAULT_POLL_MINUTES, FOCAL_SOURCE_DEFAULT, FOCAL_SOURCE_SALIENCY,
    FOCAL_SOURCE_VISION_DEFAULT, ScreensaverService, ScreensaverSourceConfig, SlidePhoto,
    SlidePresentation, format_slide_subtitle,
};
use quack_agent::state::FocusMode;
use serde_json::json;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use tokio::sync::mpsc;

use crate::core::Phase;
use crate::quack_bridge::QuackApplianceController;
use crate::ui::{NeighborDir, Screen, ScreensaverAlbumView, ScreensaverSlideSlotView};

#[path = "screensaver_ui/decode.rs"]
mod decode;
pub use decode::decode_slide_off_thread;
use decode::{decode_max_edge, decode_photo_path};

const EXIT_CLEANUP_DELAY: Duration = Duration::from_millis(450);
const SERVICE_POLL_INTERVAL: Duration = Duration::from_millis(200);
const DECODED_PHOTO_CACHE_CAPACITY: usize = 16;
const DECODED_PHOTO_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
const INACTIVE_PHOTO_CACHE_CAPACITY: usize = 4;
const INACTIVE_PHOTO_CACHE_MAX_BYTES: usize = 24 * 1024 * 1024;
const MAX_CONCURRENT_PREFETCH_WORKERS: usize = 2;
const UNATTENDED_KEN_BURNS_HOLD: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SlideKey {
    layout: String,
    primary_guid: String,
    primary_location: String,
    primary_preset: usize,
    primary_focal_q: (u16, u16, bool),
    secondary_guid: Option<String>,
    secondary_preset: Option<usize>,
    secondary_focal_q: Option<(u16, u16, bool)>,
}

fn default_focal_y(photo: &SlidePhoto) -> f32 {
    if photo.height > photo.width { 0.30 } else { 0.38 }
}

fn may_refine_focal(photo: &SlidePhoto) -> bool {
    match photo.focal_source.as_str() {
        FOCAL_SOURCE_DEFAULT | FOCAL_SOURCE_SALIENCY => true,
        // PhotoFocalPoint.defaultFor supplies an upper-center placeholder if Vision found nothing.
        FOCAL_SOURCE_VISION_DEFAULT => {
            photo.focal_x == 0.5 && photo.focal_y == default_focal_y(photo)
        }
        _ => false,
    }
}

fn quantize_focal(photo: &SlidePhoto) -> (u16, u16, bool) {
    let q = |v: f32| {
        if v.is_finite() {
            (v.clamp(0.0, 1.0) * 1000.0).round() as u16
        } else {
            500
        }
    };
    // A manual point can replace a placeholder at exactly the same coordinates.
    (q(photo.focal_x), q(photo.focal_y), may_refine_focal(photo))
}

impl SlideKey {
    fn from_presentation(pres: &SlidePresentation) -> Self {
        Self {
            layout: pres.layout.clone(),
            primary_guid: pres.primary.guid.clone(),
            primary_location: pres.primary.location_label.clone(),
            primary_preset: pres.primary.motion.preset_index,
            primary_focal_q: quantize_focal(&pres.primary),
            secondary_guid: pres.secondary.as_ref().map(|s| s.guid.clone()),
            secondary_preset: pres.secondary.as_ref().map(|s| s.motion.preset_index),
            secondary_focal_q: pres.secondary.as_ref().map(quantize_focal),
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
        while self.entries.len() > 1 && self.bytes() > INACTIVE_PHOTO_CACHE_MAX_BYTES {
            self.entries.pop_front();
        }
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
    AlbumCovers { generation: u64, images: Vec<(String, PhotoPixels)> },
    SlideReady(DecodedSlide),
    NeighborReady { dir: NeighborDir, slide: DecodedSlide },
    PrefetchFinished { batch_gen: u64, keys: Vec<SlideKey>, cancelled: bool },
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
    prefetch_workers_active: usize,
    prefetch_gen: Arc<AtomicU64>,
    prefetch_in_flight_keys: HashMap<SlideKey, u64>,
    staged_commit: Option<DecodedSlide>,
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
    album_cover_paths: Vec<(String, PathBuf)>,
    album_cover_generation: Arc<AtomicU64>,
    album_covers: HashMap<String, Image>,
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
            prefetch_workers_active: 0,
            prefetch_gen: Arc::new(AtomicU64::new(0)),
            prefetch_in_flight_keys: HashMap::new(),
            staged_commit: None,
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
            album_cover_paths: Vec::new(),
            album_cover_generation: Arc::default(),
            album_covers: HashMap::new(),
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
            self.staged_commit = None;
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
        self.prefetch_gen.fetch_add(1, Ordering::AcqRel);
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

    fn active_prefetch_workers(&self) -> usize {
        self.prefetch_workers_active
            .max(usize::from(self.prefetch_in_flight))
    }

    fn spawn_neighbor_prefetch(
        &mut self,
        controller: &Arc<QuackApplianceController>,
        cold: Vec<(NeighborDir, SlidePresentation)>,
    ) {
        let current_gen = self.prefetch_gen.load(Ordering::Acquire);
        let mut deferred_cancelled_reservation = false;
        let cold: Vec<(NeighborDir, SlidePresentation, SlideKey)> = cold
            .into_iter()
            .filter_map(|(dir, pres)| {
                let key = SlideKey::from_presentation(&pres);
                if let Some(&reserved_gen) = self.prefetch_in_flight_keys.get(&key) {
                    if reserved_gen != current_gen {
                        // A cancelled worker still owns this key and may skip it before exiting;
                        // mark pending so completion retries any still-missing neighbor.
                        deferred_cancelled_reservation = true;
                    }
                    None
                } else {
                    Some((dir, pres, key))
                }
            })
            .collect();
        if cold.is_empty() {
            if deferred_cancelled_reservation {
                self.prefetch_pending = true;
            }
            return;
        }
        // Bound speculative concurrency while allowing a newer slide's prefetch to run alongside
        // a superseded batch instead of serializing behind stale decodes.
        if self.active_prefetch_workers() >= MAX_CONCURRENT_PREFETCH_WORKERS {
            self.prefetch_pending = true;
            return;
        }
        let batch_gen = self.prefetch_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let mut batch_keys = Vec::with_capacity(cold.len());
        let mut work = Vec::with_capacity(cold.len());
        for (dir, pres, key) in cold {
            self.prefetch_in_flight_keys.insert(key.clone(), batch_gen);
            batch_keys.push(key);
            work.push((dir, pres));
        }
        self.prefetch_workers_active += 1;
        self.prefetch_in_flight = true;
        self.prefetch_pending = deferred_cancelled_reservation;

        let svc = Arc::clone(&controller.runtime().ctx.screensaver);
        let cache = Arc::clone(&self.decoded_cache);
        let tx = self.tx.clone();
        let dirty = controller.ui_dirty_flag();
        let gen_counter = Arc::clone(&self.prefetch_gen);
        controller.tokio_handle().spawn(async move {
            let mut cancelled = false;
            for (dir, pres) in work {
                if gen_counter.load(Ordering::Acquire) != batch_gen {
                    cancelled = true;
                    break;
                }
                let Some(hydrated) = svc.hydrate_neighbor_slide(pres).await else {
                    continue;
                };
                let pixels = Arc::clone(&cache);
                if let Ok(slide) = tokio::task::spawn_blocking(move || {
                    decode_slide(&pixels, hydrated, false)
                })
                .await
                    && slide.primary.is_some()
                    && (slide.presentation.secondary.is_none() || slide.secondary.is_some())
                {
                    let _ = tx.send(ScreensaverWorkerMsg::NeighborReady { dir, slide });
                    dirty.store(true, Ordering::Release);
                }
            }
            let _ = tx.send(ScreensaverWorkerMsg::PrefetchFinished {
                batch_gen,
                keys: batch_keys,
                cancelled,
            });
            dirty.store(true, Ordering::Release);
        });
    }

    /// Warm N+2 (and Prev) into `decoded_cache` during a swipe glide without mutating the
    /// live `slot-prev`/`slot-next` textures currently animating on screen.
    fn prefetch_neighbors_cache_only(
        &mut self,
        controller: &Arc<QuackApplianceController>,
        portrait: bool,
        style: &str,
    ) {
        let svc = &controller.runtime().ctx.screensaver;
        let (prev, next) = svc.peek_neighbors(portrait, style);
        let mut cold = Vec::new();
        for (dir, pres) in [(NeighborDir::Next, next), (NeighborDir::Prev, prev)] {
            if let Some(pres) = pres
                && self.lookup_cached_slide(&pres).is_none()
            {
                cold.push((dir, pres));
            }
        }
        self.spawn_neighbor_prefetch(controller, cold);
    }

    fn refresh_neighbors(
        &mut self,
        controller: &Arc<QuackApplianceController>,
        screen: &impl Screen,
        portrait: bool,
        style: &str,
    ) {
        if self.staged_commit.is_some() || screen.screensaver_gliding() {
            self.prefetch_neighbors_cache_only(controller, portrait, style);
            return;
        }
        let svc = &controller.runtime().ctx.screensaver;
        let (prev, next) = svc.peek_neighbors(portrait, style);
        let plan = [prev, next];
        if self.neighbors.as_ref() == Some(&plan)
            && (!self.prefetch_pending
                || self.active_prefetch_workers() >= MAX_CONCURRENT_PREFETCH_WORKERS)
        {
            return;
        }
        let mut cold = Vec::new();
        // Decode Next before Prev so rapid forward swipes never wait behind backward lookahead.
        for (dir, pres) in [
            (NeighborDir::Next, &plan[1]),
            (NeighborDir::Prev, &plan[0]),
        ] {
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
        self.spawn_neighbor_prefetch(controller, cold);
    }

    fn stage_or_publish_slide(
        &mut self,
        controller: &Arc<QuackApplianceController>,
        screen: &impl Screen,
        settings: &quack_agent::state::DeviceSettings,
        portrait: bool,
        effective_style: &str,
        decoded: DecodedSlide,
    ) {
        self.cache_decoded_slide(&decoded);
        if self.active && decoded.manual && screen.screensaver_gliding() {
            // Hold publication until the swipe glide completes (or is interrupted by a rapid next
            // touch), while immediately prefetching N+2 into the LRU in parallel with the glide.
            log::debug!(
                event = "screensaver_slide_staged",
                cache_hit = decoded.cache_hit,
                layout = decoded.presentation.layout.as_str();
                "staging manual slide during active glide and starting lookahead prefetch"
            );
            self.last_requested_slide_key = Some(decoded.key.clone());
            self.staged_commit = Some(decoded);
            if !screen.screensaver_night() {
                self.prefetch_neighbors_cache_only(controller, portrait, effective_style);
            }
            return;
        }
        self.staged_commit = None;
        self.publish_decoded_slide(screen, settings, decoded, false);
    }

    fn publish_decoded_slide(
        &mut self,
        screen: &impl Screen,
        settings: &quack_agent::state::DeviceSettings,
        decoded: DecodedSlide,
        force_instant_cut: bool,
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
        // Gesture swipes and edge taps cut instantly (0 ms); Hide, setup/style changes and
        // programmatic manual calls without an active gesture retain the 320 ms manual fade.
        let instant_cut = force_instant_cut
            || (decoded.manual
                && (screen.screensaver_committing() || screen.screensaver_swipe_pending()));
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
            staged_glide = force_instant_cut,
            manual = decoded.manual,
            cache_hit = cache_hit,
            layout = layout.as_str(),
            slot = self.active_slot,
            slide_gen = self.slide_gen,
            primary_focal_source = primary_focal_source.as_str(),
            secondary_focal_source = secondary_focal_source.as_str();
            "screensaver slide published (manual={}, instant_cut={}, cache_hit={}, layout={}, focal={}/{})",
            decoded.manual,
            instant_cut,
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
        let sound_pending = screen.get_sounds_pending_handoff();
        let app_switched = settings.active_app != "photos"
            && !(settings.active_app == "sounds" && sound_pending)
            && self.started_active_app.as_deref().is_some_and(|start_app| start_app != settings.active_app);
        // Active voice conversations dock cleanly in the top bar; alarms, modals, and live media suppress saver.
        let suppressed_now = settings.focus_mode == FocusMode::Sleep
            || matches!(phase, Phase::Ringing | Phase::Offline)
            || modal_overlay_open
            || video_keeps_awake
            || (sound_playing && !sound_pending)
            || canvas_active;

        if self.active && (suppressed_now || page_switched || app_switched) {
            controller.runtime().ctx.screensaver.stop();
            self.deactivate(screen);
            self.last_activity_at = Instant::now();
        }

        // 1. Drain completed off-UI-thread slide decodes and QR code renders.
        let previous_gen = self.slide_gen;
        let mut drained_prefetch = false;
        let mut force_service_sync = false;
        let mut cached_status: Option<serde_json::Value> = None;
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                ScreensaverWorkerMsg::AlbumCovers { generation, images } => {
                    if setup_open && generation == self.album_cover_generation.load(Ordering::Acquire) {
                        self.album_covers = images.into_iter()
                            .map(|(id, pixels)| (id, Image::from_rgba8(pixels)))
                            .collect();
                        force_service_sync = true;
                    }
                }
                ScreensaverWorkerMsg::PrefetchFinished {
                    batch_gen,
                    keys,
                    cancelled,
                } => {
                    for key in keys {
                        if self.prefetch_in_flight_keys.get(&key) == Some(&batch_gen) {
                            self.prefetch_in_flight_keys.remove(&key);
                        }
                    }
                    self.prefetch_workers_active = self.prefetch_workers_active.saturating_sub(1);
                    self.prefetch_in_flight = self.prefetch_workers_active > 0;
                    // Only retry uncached neighbors when this worker was actually cancelled or
                    // superseded; a non-cancelled decode failure (corrupt/missing file) must NOT
                    // spin in an unbounded retry loop.
                    let superseded =
                        cancelled || batch_gen != self.prefetch_gen.load(Ordering::Acquire);
                    if superseded
                        && let Some(plan) = &self.neighbors
                        && plan
                            .iter()
                            .flatten()
                            .any(|p| self.lookup_cached_slide(p).is_none())
                    {
                        self.prefetch_pending = true;
                    }
                    drained_prefetch = true;
                }
                ScreensaverWorkerMsg::NeighborReady { dir, slide } => {
                    drained_prefetch = true;
                    // Never allow late speculative completions to violate inactive cache limits.
                    if !self.active {
                        continue;
                    }
                    self.cache_decoded_slide(&slide);
                    if self.neighbors.is_none()
                        || screen.screensaver_night()
                        || self.staged_commit.is_some()
                        || screen.screensaver_gliding()
                    {
                        continue;
                    }
                    // Active navigation or a catalog refresh may have overtaken this worker.
                    let (prev, next) = controller
                        .runtime()
                        .ctx
                        .screensaver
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
                    let current_key = serde_json::from_value::<SlidePresentation>(
                        status["current_slide"].clone(),
                    )
                    .ok()
                    .map(|p| SlideKey::from_presentation(&p));
                    let manual_nav_active = decoded.manual
                        || self.manual_scrub_flag.load(Ordering::Acquire)
                        || screen.screensaver_browsing()
                        || screen.screensaver_swipe_pending();
                    if manual_nav_active
                        && current_key.as_ref().is_some_and(|cur| cur != &decoded.key)
                    {
                        // A newer navigation (e.g. rapid cold A->B->C) already overtook this decode.
                        // Keep pixels in the active LRU, do not flash the stale frame or clear
                        // Slint's `swipe-pending` flag, and immediately sync the current slide.
                        if self.active {
                            self.cache_decoded_slide(&decoded);
                        }
                        self.last_requested_slide_key = None;
                        force_service_sync = true;
                        continue;
                    }
                    let effective_style = status["style"]
                        .as_str()
                        .unwrap_or(&settings.screensaver_style)
                        .to_string();
                    self.stage_or_publish_slide(
                        controller,
                        screen,
                        &settings,
                        portrait,
                        &effective_style,
                        decoded,
                    );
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

        // Promote any staged glide slide as soon as the glide finishes or is interrupted.
        if self.active && !screen.screensaver_gliding() {
            if let Some(staged) = self.staged_commit.take() {
                self.publish_decoded_slide(screen, &settings, staged, true);
            }
        }

        // 2. Keep SQLite album counts and focal scans off the tray gesture. Suppression,
        // worker draining and cleanup still run. Leave a refresh due on dismissal.
        let release_covers = !setup_open && !self.album_cover_paths.is_empty();
        let sync_due =
            release_covers || dirty || force_service_sync || self.last_service_poll.elapsed() >= SERVICE_POLL_INTERVAL;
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
        } else if self.active
            && !self.decode_in_flight
            && self.staged_commit.is_none()
            && !screen.screensaver_gliding()
            && self.last_requested_slide_key.is_some()
            && (self.slide_gen != previous_gen
                || sync_due
                || self.neighbors.is_none()
                || (self.prefetch_pending
                    && self.active_prefetch_workers() < MAX_CONCURRENT_PREFETCH_WORKERS))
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
            && !screen.screensaver_swipe_pending()
            && !self.manual_scrub_flag.load(Ordering::Acquire)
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

    // Thumbnails have a separate, short lifetime from the slideshow. Cap decoded storage at
    // 12 × 320² RGBA pixels, cancel obsolete batches, and drop all covers on dismissal.
    fn update_album_covers(&mut self, controller: &Arc<QuackApplianceController>, open: bool) {
        let paths = if open {
            controller.runtime().ctx.screensaver.album_cover_paths(12)
        } else {
            Vec::new()
        };
        if paths == self.album_cover_paths {
            return;
        }
        let generation = self.album_cover_generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.album_covers.clear();
        self.album_cover_paths.clone_from(&paths);
        if paths.is_empty() {
            return;
        }
        let tx = self.tx.clone();
        let dirty = controller.ui_dirty_flag();
        let active = Arc::clone(&self.album_cover_generation);
        controller.tokio_handle().spawn_blocking(move || {
            let mut images = Vec::new();
            for (id, path) in paths {
                if active.load(Ordering::Acquire) != generation {
                    return;
                }
                if let Some(pixels) = decode_photo_path(&path, 320) {
                    images.push((id, pixels));
                }
            }
            let _ = tx.send(ScreensaverWorkerMsg::AlbumCovers { generation, images });
            dirty.store(true, Ordering::Release);
        });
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
                screen.set_screensaver_toast("Hidden from screen saver", true);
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

        self.update_album_covers(controller, screen.get_quack_screensaver_setup_open());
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
                    cover: if selected {
                        self.album_covers.get(&a.id).cloned().unwrap_or_default()
                    } else { Image::default() },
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
                        || screen.screensaver_browsing()
                        || screen.screensaver_swipe_pending();
                    if let Some(mut cached) = self.lookup_cached_slide(&pres) {
                        cached.manual = manual;
                        self.stage_or_publish_slide(
                            controller,
                            screen,
                            settings,
                            portrait,
                            &effective_style,
                            cached,
                        );
                    } else {
                        self.staged_commit = None;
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
        screen.on_quack_screensaver_commit_settled(move || {
            c.mark_ui_dirty();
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

/// Cached albums and direct reads can carry old whole-image averages or just a placeholder.
/// Look for a compact subject in the decoded pixels once when publishing a slot. Sample the
/// same bounded grid on a cache hit, without resizing the image or changing its metadata.
fn display_focal(photo: &SlidePhoto, pixels: Option<&PhotoPixels>) -> (f32, f32) {
    const N: usize = 32;
    const MAX_CONTRAST: u8 = 96;
    let stored = (
        clamp_focal(photo.focal_x, 0.5),
        clamp_focal(photo.focal_y, default_focal_y(photo)),
    );
    let Some(pixels) = pixels.filter(|_| may_refine_focal(photo)) else {
        return stored;
    };
    let (w, h) = (pixels.width() as usize, pixels.height() as usize);
    if w < N || h < N {
        return stored;
    }
    let data = pixels.as_slice();
    let sample = |x: usize, y: usize| {
        let col = (2 * x + 1) * w / (2 * N);
        let row = (2 * y + 1) * h / (2 * N);
        data[row * w + col]
    };
    // Suppress low-contrast texture and cap individual edges so a speck cannot win.
    let contrast = |a: Rgba8Pixel, b: Rgba8Pixel| {
        let d = a.r.abs_diff(b.r).max(a.g.abs_diff(b.g)).max(a.b.abs_diff(b.b));
        u32::from(d.saturating_sub(16).min(MAX_CONTRAST)).pow(2)
    };
    // Remove contrast common to a whole line. A horizon or door frame can
    // otherwise outweigh the subject and pull the crop back to the middle.
    fn accumulate(
        along: &mut [u32; N],
        across: &mut [u32; N],
        edge: impl Fn(usize, usize) -> u32,
    ) {
        for i in 1..N - 1 {
            let mut line = [0; N];
            for j in 1..N - 1 {
                line[j] = edge(i, j);
            }
            let mean = line.iter().sum::<u32>() / (N - 2) as u32;
            for j in 1..N - 1 {
                let weight = line[j].saturating_sub(mean);
                along[i] += weight;
                across[j] += weight;
            }
        }
    }
    let mut columns = [0; N];
    let mut rows = [0; N];
    accumulate(&mut columns, &mut rows, |x, y| contrast(sample(x - 1, y), sample(x + 1, y)));
    accumulate(&mut rows, &mut columns, |y, x| contrast(sample(x, y - 1), sample(x, y + 1)));

    // Center the middle 80% of above-average detail on each axis. Preserve
    // the stored point for weak signals or widely separated subjects.
    let center = |weights: &[u32; N], fallback: f32| {
        let mean = weights.iter().sum::<u32>() / (N - 2) as u32;
        let weights = weights.map(|v| v.saturating_sub(mean));
        let total = weights.iter().sum::<u32>();
        if total < 8 * u32::from(MAX_CONTRAST).pow(2) {
            return fallback;
        }
        let mut sum = 0;
        let mut first = 0;
        for (i, &weight) in weights.iter().enumerate() {
            sum += weight;
            if sum < total / 10 {
                first = i + 1;
            }
            if sum >= 9 * total / 10 {
                if i - first < N / 2 {
                    return (first + i + 1) as f32 / (2 * N) as f32;
                }
                break;
            }
        }
        fallback
    };
    let focal = (center(&columns, stored.0), center(&rows, stored.1));
    if focal != stored {
        log::debug!(
            event = "screensaver_focal_refined",
            source = photo.focal_source.as_str();
            "refined automatic photo framing"
        );
    }
    focal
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
    let (focal_x, focal_y) = display_focal(&pres.primary, primary.as_ref());
    let (focal_x_secondary, focal_y_secondary) = match pres.secondary.as_ref().filter(|_| diptych) {
        Some(sec) => display_focal(sec, secondary.as_ref()),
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

#[cfg(test)]
#[path = "screensaver_ui/tests.rs"]
mod tests;
