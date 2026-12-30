// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Isolated RTSP receivers for the camera wall. The UI consumes the latest frame per slot.

#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use audio::{Player, Stream, StreamFormat};
use quack_agent::cameras::{
    CameraAggregator, CameraDescriptor, CameraError, CameraLayout, CameraPreset, CameraSourceKind,
    CameraStatus, CamerasState, RtspTransport, StreamTransport, fetch_snapshot,
    parse_http_url_literal, resolve_rtsp_url,
};
use slint::{Rgba8Pixel, SharedPixelBuffer};
use tokio::runtime::Handle;

use crate::ui::mirror_video::{
    CMD_CAPS, CMD_EOS, CMD_NEW_BUFFER, GST_FORMAT_NV12, Layout, parse_new_buffer, release_message,
};

const TICK: Duration = Duration::from_millis(25);
const FRAME_TIMEOUT: Duration = Duration::from_secs(14);
const BATTERY_IDLE: Duration = Duration::from_secs(120);
const MAX_AUDIO_QUEUE: Duration = Duration::from_millis(250);
const SNAPSHOT_INTERVAL: Duration = Duration::from_secs(1);
const PCM: StreamFormat = StreamFormat {
    rate: 48_000,
    channels: 1,
    width: 2,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoBackend {
    DmaBuf,
    Software,
    Snapshot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorRange {
    Limited,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorMatrix {
    Bt601,
    Bt709,
    Bt2020,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Colorimetry {
    pub range: ColorRange,
    pub matrix: ColorMatrix,
}

impl Colorimetry {
    /// GStreamer names or its range:matrix:transfer:primaries representation.
    pub fn from_caps(caps: &str) -> Self {
        let color = caps.split(',').find_map(|part| {
            part.trim().strip_prefix("colorimetry=").map(|value| {
                value
                    .trim()
                    .trim_end_matches('\0')
                    .trim_start_matches("(string)")
                    .trim_matches('"')
            })
        });
        let numeric = color.and_then(|color| color.split_once(':'));
        let range = if matches!(numeric, Some(("1", _))) || color == Some("sRGB") {
            ColorRange::Full
        } else {
            ColorRange::Limited
        };
        let matrix = match (color, numeric.and_then(|(_, rest)| rest.split(':').next())) {
            (Some("bt601"), _) | (_, Some("4")) => ColorMatrix::Bt601,
            (Some("bt2020" | "bt2020-10"), _) | (_, Some("6")) => ColorMatrix::Bt2020,
            _ => ColorMatrix::Bt709,
        };
        Self { range, matrix }
    }
}

/// Hold for the duration of GL import and conversion. Dropping returns the buffer to GStreamer.
pub struct DmaBufFrame {
    pub layout: Layout,
    pub fds: Vec<OwnedFd>,
    pub colorimetry: Colorimetry,
    release: mpsc::Sender<u64>,
}

impl Drop for DmaBufFrame {
    fn drop(&mut self) {
        let _ = self.release.send(self.layout.id);
    }
}

pub enum CameraFrame {
    DmaBuf(DmaBufFrame),
    Rgba(SharedPixelBuffer<Rgba8Pixel>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraTileStatus {
    pub id: String,
    pub status: CameraStatus,
    pub retry_in: Option<Duration>,
}

#[derive(Default)]
struct Backoff(usize);

impl Backoff {
    fn next_delay(&mut self) -> Duration {
        let delays = [2, 5, 15, 30];
        let delay = delays[self.0];
        self.0 = (self.0 + 1).min(delays.len() - 1);
        Duration::from_secs(delay)
    }

    fn reset(&mut self) {
        self.0 = 0;
    }
}

#[derive(Default)]
struct TileView {
    status: CameraStatus,
    retry_at: Option<Instant>,
    last_live: Option<Instant>,
    frame: Option<CameraFrame>,
}

impl TileView {
    fn publish(&mut self, status: CameraStatus, frame: CameraFrame) {
        if status == CameraStatus::Live {
            self.last_live = Some(Instant::now());
        }
        self.status = status;
        self.frame = Some(frame);
    }
}

#[derive(Default)]
struct TileAudio {
    gain: f32,
    preempted: bool,
    stream: Option<Stream>,
}

impl TileAudio {
    fn set_gain(&mut self, gain: f32) {
        if self.preempted && gain > 0.0 {
            self.gain = 0.0;
            self.abort();
            return;
        }
        self.gain = gain;
        if gain <= 0.0 {
            self.abort();
        } else if let Some(stream) = &self.stream {
            stream.set_gain(gain);
        }
    }

    fn clear_preempted(&mut self) {
        self.preempted = false;
    }

    fn abort(&mut self) {
        if let Some(stream) = self.stream.take() {
            stream.abort();
        }
    }
}

struct TileShared {
    view: Mutex<TileView>,
    audio: Mutex<TileAudio>,
    stop: AtomicBool,
    retry: AtomicBool,
    reject_dma: AtomicBool,
    touched: Mutex<Option<Instant>>,
}

impl Default for TileShared {
    fn default() -> Self {
        Self {
            view: Mutex::default(),
            audio: Mutex::default(),
            stop: AtomicBool::new(false),
            retry: AtomicBool::new(false),
            reject_dma: AtomicBool::new(false),
            touched: Mutex::default(),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct WorkerConfig {
    descriptor: CameraDescriptor,
    layout: CameraLayout,
    backend: VideoBackend,
    shutter_closed: bool,
}

struct TileWorker {
    config: WorkerConfig,
    shared: Arc<TileShared>,
    thread: Option<JoinHandle<()>>,
}

impl TileWorker {
    fn start(
        config: WorkerConfig,
        player: Player,
        runtime: Handle,
        aggregator: Option<Arc<CameraAggregator>>,
        gain: f32,
        touched: Option<Instant>,
    ) -> io::Result<Self> {
        let shared = Arc::new(TileShared::default());
        *shared.touched.lock().unwrap() = touched;
        shared.audio.lock().unwrap().set_gain(gain);
        shared.view.lock().unwrap().status = if config.shutter_closed {
            CameraStatus::ShutterClosed
        } else if should_sleep(&config, &shared) {
            CameraStatus::Asleep
        } else {
            CameraStatus::Connecting
        };
        let worker = if config.shutter_closed {
            None
        } else {
            let shared = Arc::clone(&shared);
            let config = config.clone();
            Some(
                thread::Builder::new()
                    .name("camera-tile".into())
                    .spawn(move || {
                        run_tile(config, &shared, &player, &runtime, aggregator.as_deref());
                    })?,
            )
        };
        Ok(Self {
            config,
            shared,
            thread: worker,
        })
    }

    fn wake(&self) {
        if let Some(thread) = &self.thread {
            thread.thread().unpark();
        }
    }

    fn stop(&self) {
        self.shared.stop.store(true, Relaxed);
        self.shared.audio.lock().unwrap().abort();
        self.wake();
    }
}

impl Drop for TileWorker {
    fn drop(&mut self) {
        self.stop();
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                log::warn!("camera receiver stopped unexpectedly");
            }
        }
    }
}

/// Call sync, close and Drop off the Slint UI thread. Frame retrieval and gain changes do no I/O.
/// Enable DMA-BUF on renderers that can import DmaBufFrame in their active GL context.
pub struct CameraWallManager {
    player: Player,
    runtime: Handle,
    aggregator: Option<Arc<CameraAggregator>>,
    prefer_hardware: bool,
    order: Vec<String>,
    workers: BTreeMap<String, TileWorker>,
    unmuted: Vec<String>,
    listening: bool,
    speaking: bool,
}

impl CameraWallManager {
    pub fn new(player: Player, runtime: Handle, prefer_hardware: bool) -> Self {
        Self::with_aggregator(player, runtime, prefer_hardware, None)
    }

    pub fn with_aggregator(
        player: Player,
        runtime: Handle,
        prefer_hardware: bool,
        aggregator: Option<Arc<CameraAggregator>>,
    ) -> Self {
        Self {
            player,
            runtime,
            aggregator,
            prefer_hardware,
            order: Vec::new(),
            workers: BTreeMap::new(),
            unmuted: Vec::new(),
            listening: false,
            speaking: false,
        }
    }

    /// Reconcile the active slots and sampled privacy state. Reordering equal stream
    /// configurations preserves their connections and PCM inputs.
    pub fn sync(&mut self, state: &CamerasState, local_capture_allowed: bool) -> io::Result<()> {
        let layout = state.layout();
        let mut main_only_hardware = false;
        let mut desired = Vec::new();
        self.unmuted.clear();
        for descriptor in state.active_slots() {
            let shutter_closed =
                descriptor.source == CameraSourceKind::LocalDevice && !local_capture_allowed;
            let has_dynamic_stream = self.aggregator.is_some()
                && (descriptor.provider_id.is_some()
                    || descriptor
                        .fallback_sources
                        .iter()
                        .any(|fb| fb.has_main_stream || fb.has_sub_stream));
            let has_sub = descriptor.sub_url.as_deref().is_some_and(|s| !s.is_empty())
                || descriptor.fallback_sources.iter().any(|fb| fb.has_sub_stream);
            let backend = if descriptor.stream_url(layout).is_none() && !has_dynamic_stream {
                VideoBackend::Snapshot
            } else if !self.prefer_hardware {
                VideoBackend::Software
            } else if layout.slots() >= 3 && !has_sub && !shutter_closed {
                // Reserve CMA for only one unknown-resolution/main-only camera in a large grid.
                if main_only_hardware {
                    if descriptor.snapshot_url.is_some() || has_dynamic_stream {
                        VideoBackend::Snapshot
                    } else {
                        VideoBackend::Software
                    }
                } else {
                    main_only_hardware = true;
                    VideoBackend::DmaBuf
                }
            } else {
                VideoBackend::DmaBuf
            };
            let id = descriptor.id.clone();
            if state.is_unmuted(&id) {
                self.unmuted.push(id.clone());
            }
            desired.push((
                id,
                WorkerConfig {
                    descriptor: descriptor.clone(),
                    layout,
                    backend,
                    shutter_closed,
                },
            ));
        }
        // Signal all retiring workers before joining any. Reap old RTSP connections before
        // starting replacements, including when a camera supports only one client.
        let keep = |id: &str, worker: &TileWorker| {
            desired.iter().any(|(key, config)| {
                key == id
                    && worker.config.descriptor == config.descriptor
                    && worker.config.backend == config.backend
                    && worker.config.shutter_closed == config.shutter_closed
                    && worker.config.descriptor.stream_url(worker.config.layout)
                        == config.descriptor.stream_url(config.layout)
                    && software_size(worker.config.layout) == software_size(config.layout)
            })
        };
        let mut touched = BTreeMap::new();
        for (id, worker) in &self.workers {
            if !keep(id, worker) {
                touched.insert(id.clone(), *worker.shared.touched.lock().unwrap());
                worker.stop();
            }
        }
        self.workers.retain(|id, worker| keep(id, worker));
        self.order = desired.iter().map(|(id, _)| id.clone()).collect();

        let mut result = Ok(());
        for (id, config) in desired {
            if !self.workers.contains_key(&id) {
                let gain = self.gain(&id);
                match TileWorker::start(
                    config,
                    self.player.clone(),
                    self.runtime.clone(),
                    self.aggregator.clone(),
                    gain,
                    touched.remove(&id).flatten(),
                ) {
                    Ok(worker) => {
                        self.workers.insert(id, worker);
                    }
                    Err(error) => result = Err(error),
                }
            }
        }
        for (id, worker) in &self.workers {
            if !state.is_unmuted(id) {
                worker.shared.audio.lock().unwrap().clear_preempted();
            }
        }
        self.apply_gains();
        result
    }

    pub fn set_voice_ducking(&mut self, listening: bool, speaking: bool) {
        self.listening = listening;
        self.speaking = speaking;
        self.apply_gains();
    }

    pub fn close(&mut self) {
        for worker in self.workers.values() {
            worker.stop();
        }
        self.workers.clear();
        self.order.clear();
        self.unmuted.clear();
    }

    pub fn tile_status(&self, slot: usize) -> Option<CameraTileStatus> {
        let id = self.order.get(slot)?;
        let view = self.workers.get(id)?.shared.view.lock().unwrap();
        Some(CameraTileStatus {
            id: id.clone(),
            status: view.status,
            retry_in: view
                .retry_at
                .map(|at| at.saturating_duration_since(Instant::now())),
        })
    }

    pub fn take_frame(&self, slot: usize) -> Option<CameraFrame> {
        self.tile(slot)?.shared.view.lock().unwrap().frame.take()
    }

    /// Call when importing a DMA-BUF fails. Only this tile will switch to software.
    pub fn reject_dma_buf(&self, slot: usize) {
        if let Some(worker) = self.tile(slot) {
            worker.shared.reject_dma.store(true, Relaxed);
            worker.wake();
        }
    }

    /// Retry an offline tile or wake a battery camera.
    pub fn retry_now(&self, slot: usize) {
        if let Some(worker) = self.tile(slot) {
            *worker.shared.touched.lock().unwrap() = Some(Instant::now());
            worker.shared.retry.store(true, Relaxed);
            worker.wake();
        }
    }

    /// A touch on a live battery camera extends its activity window.
    pub fn touch(&self, slot: usize) {
        if let Some(worker) = self.tile(slot) {
            *worker.shared.touched.lock().unwrap() = Some(Instant::now());
        }
    }

    fn tile(&self, slot: usize) -> Option<&TileWorker> {
        self.workers.get(self.order.get(slot)?)
    }

    fn gain(&self, id: &str) -> f32 {
        camera_gain(
            self.unmuted.iter().any(|item| item == id),
            self.listening,
            self.speaking,
        )
    }

    pub fn is_audio_preempted(&self, id: &str) -> bool {
        self.workers
            .get(id)
            .is_some_and(|worker| worker.shared.audio.lock().unwrap().preempted)
    }

    fn apply_gains(&self) {
        for (id, worker) in &self.workers {
            worker.shared.audio.lock().unwrap().set_gain(self.gain(id));
        }
    }
}

pub struct CameraChoiceView {
    pub id: String,
    pub name: String,
    pub room: String,
    pub show_room_header: bool,
    pub badge: String,
    pub status: CameraStatus,
    pub thumbnail: Option<SharedPixelBuffer<Rgba8Pixel>>,
}

pub struct CameraWallView {
    pub tiles: Vec<CameraWallTile>,
    pub choices: Vec<CameraChoiceView>,
    pub presets: Vec<CameraPreset>,
    pub layout: usize,
    pub constant_monitor: bool,
}

/// Group camera choices by room when rooms exist (and there are >5 cameras or >=2 distinct rooms),
/// collapsing to a clean flat list for small single-room households.
pub fn build_room_grouped_choices(
    state: &CamerasState,
    thumbnails: &BTreeMap<String, SharedPixelBuffer<Rgba8Pixel>>,
) -> Vec<CameraChoiceView> {
    let mut cams: Vec<&CameraDescriptor> = state.cameras().collect();
    let distinct_rooms: std::collections::BTreeSet<&str> = cams
        .iter()
        .filter_map(|c| c.room.as_deref().map(str::trim).filter(|r| !r.is_empty()))
        .collect();
    let use_groups = !distinct_rooms.is_empty() && (cams.len() > 5 || distinct_rooms.len() >= 2);
    if use_groups {
        cams.sort_by(|a, b| {
            let ra = a.room.as_deref().map(str::trim).filter(|r| !r.is_empty());
            let rb = b.room.as_deref().map(str::trim).filter(|r| !r.is_empty());
            match (ra, rb) {
                (Some(x), Some(y)) => x
                    .to_ascii_lowercase()
                    .cmp(&y.to_ascii_lowercase())
                    .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase())),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()),
            }
        });
    }
    let mut last_room: Option<String> = None;
    cams.into_iter()
        .map(|cam| {
            let room = if use_groups {
                cam.room
                    .as_deref()
                    .map(str::trim)
                    .filter(|r| !r.is_empty())
                    .unwrap_or("Other")
                    .to_string()
            } else {
                String::new()
            };
            let show_room_header = use_groups && last_room.as_deref() != Some(room.as_str());
            if use_groups {
                last_room = Some(room.clone());
            }
            CameraChoiceView {
                id: cam.id.clone(),
                name: cam.name.clone(),
                room,
                show_room_header,
                badge: cam.source_badge.clone().unwrap_or_default(),
                status: state.status(&cam.id),
                thumbnail: thumbnails.get(&cam.id).cloned(),
            }
        })
        .collect()
}

pub struct CameraWallTile {
    pub id: String,
    pub name: String,
    pub status: CameraStatus,
    pub frame: Option<SharedPixelBuffer<Rgba8Pixel>>,
    pub has_audio: bool,
    pub unmuted: bool,
    pub retry_seconds: i32,
}

#[derive(Clone, PartialEq, Eq)]
struct WallRequest {
    state: CamerasState,
    local_allowed: bool,
    phase: crate::core::Phase,
}

const THUMBNAIL_REFRESH: Duration = Duration::from_secs(30);
const THUMBNAIL_RETRY_BACKOFF: Duration = Duration::from_secs(15);

pub struct CameraWallFeed {
    request: tokio::sync::watch::Sender<Option<WallRequest>>,
    view: Arc<Mutex<Option<CameraWallView>>>,
    preempted_audio: Arc<Mutex<Vec<String>>>,
    touch: mpsc::SyncSender<(String, bool)>,
}

impl CameraWallFeed {
    pub fn start(
        player: Player,
        runtime: Handle,
        aggregator: Option<Arc<CameraAggregator>>,
    ) -> Self {
        let (request, mut requests) = tokio::sync::watch::channel::<Option<WallRequest>>(None);
        let view = Arc::new(Mutex::new(None));
        let output = Arc::clone(&view);
        let preempted_audio = Arc::new(Mutex::new(Vec::<String>::new()));
        let preempted_out = Arc::clone(&preempted_audio);
        let (touch, touches) = mpsc::sync_channel::<(String, bool)>(16);
        let worker_runtime = runtime.clone();
        let thumb_runtime = runtime.clone();
        let thumb_agg = aggregator.clone();
        runtime.spawn_blocking(move || {
            // Software frames are usable on both Slint renderers. DMA-BUF needs a GL importer.
            let mut wall = CameraWallManager::with_aggregator(
                player,
                worker_runtime,
                false,
                aggregator,
            );
            let mut current: Option<WallRequest> = None;
            let mut frames = BTreeMap::new();
            let thumbs: Arc<Mutex<BTreeMap<String, (Instant, SharedPixelBuffer<Rgba8Pixel>)>>> =
                Arc::new(Mutex::new(BTreeMap::new()));
            let thumb_attempts: Arc<Mutex<BTreeMap<String, Instant>>> =
                Arc::new(Mutex::new(BTreeMap::new()));
            let thumb_inflight: Arc<Mutex<std::collections::BTreeSet<String>>> =
                Arc::new(Mutex::new(std::collections::BTreeSet::new()));
            loop {
                match requests.has_changed() {
                    Err(_) => break,
                    Ok(true) => {
                        let Some(next) = requests.borrow_and_update().clone() else { continue };
                        wall.set_voice_ducking(
                            next.phase == crate::core::Phase::Listening,
                            next.phase == crate::core::Phase::Speaking,
                        );
                        if current.as_ref().is_none_or(|last| {
                            !last.state.has_same_wall_selection(&next.state)
                                || last.local_allowed != next.local_allowed
                        }) {
                            frames.clear();
                            if let Err(err) = wall.sync(&next.state, next.local_allowed) {
                                log::warn!("camera wall receivers: {err}");
                            }
                        }
                        current = Some(next);
                    }
                    Ok(false) => {}
                }
                if let Some(request) = &current {
                    let state = &request.state;
                    for (id, retry) in touches.try_iter() {
                        if let Some(slot) = state.active_slots().position(|cam| cam.id == id) {
                            if retry { wall.retry_now(slot); } else { wall.touch(slot); }
                        }
                    }
                    let tiles = state.active_slots().enumerate().map(|(slot, cam)| {
                        if let Some(CameraFrame::Rgba(frame)) = wall.take_frame(slot) {
                            frames.insert(cam.id.clone(), frame);
                        }
                        let view = wall.tile_status(slot);
                        let status = view.as_ref().map_or(CameraStatus::Connecting, |info| info.status);
                        let audio_preempted = wall.is_audio_preempted(&cam.id);
                        if audio_preempted {
                            let mut list = preempted_out.lock().unwrap();
                            if !list.iter().any(|existing| existing == &cam.id) {
                                list.push(cam.id.clone());
                            }
                        }
                        CameraWallTile {
                            id: cam.id.clone(),
                            name: cam.name.clone(),
                            status,
                            frame: matches!(status, CameraStatus::Live | CameraStatus::Snapshot)
                                .then(|| frames.get(&cam.id).cloned()).flatten(),
                            has_audio: cam.has_audio,
                            unmuted: state.is_unmuted(&cam.id) && !audio_preempted,
                            retry_seconds: view.and_then(|info| info.retry_in).map_or(0, |t| t.as_secs() as i32),
                        }
                    }).collect();

                    // Spawn off-UI-thread thumbnail fetches for picker choices (at most 1 per camera per 30 s,
                    // with a 15 s retry cooldown on failure so offline endpoints never spin the worker).
                    for cam in state.cameras() {
                        if cam.source == CameraSourceKind::LocalDevice && !request.local_allowed {
                            continue;
                        }
                        let fresh = thumbs
                            .lock()
                            .unwrap()
                            .get(&cam.id)
                            .is_some_and(|(ts, _)| ts.elapsed() < THUMBNAIL_REFRESH);
                        if fresh {
                            continue;
                        }
                        let cooling_down = thumb_attempts
                            .lock()
                            .unwrap()
                            .get(&cam.id)
                            .is_some_and(|ts| ts.elapsed() < THUMBNAIL_RETRY_BACKOFF);
                        if cooling_down {
                            continue;
                        }
                        if thumb_inflight.lock().unwrap().insert(cam.id.clone()) {
                            thumb_attempts
                                .lock()
                                .unwrap()
                                .insert(cam.id.clone(), Instant::now());
                            let cam_clone = cam.clone();
                            let agg = thumb_agg.clone();
                            let thumbs_ref = Arc::clone(&thumbs);
                            let inflight_ref = Arc::clone(&thumb_inflight);
                            thumb_runtime.spawn(async move {
                                let bytes = if let Some(agg) = agg {
                                    agg.fetch_snapshot_for(&cam_clone).await.ok()
                                } else if let Some(url) = cam_clone.snapshot_url.as_deref() {
                                    fetch_snapshot(url).await.ok()
                                } else {
                                    None
                                };
                                if let Some(bytes) = bytes
                                    && let Some(buf) = decode_rgba_thumbnail(&bytes, 192, 108)
                                {
                                    thumbs_ref
                                        .lock()
                                        .unwrap()
                                        .insert(cam_clone.id.clone(), (Instant::now(), buf));
                                }
                                inflight_ref.lock().unwrap().remove(&cam_clone.id);
                            });
                        }
                    }

                    let mut thumb_map: BTreeMap<String, SharedPixelBuffer<Rgba8Pixel>> = thumbs
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|(k, (_, v))| (k.clone(), v.clone()))
                        .collect();
                    for (id, frame) in &frames {
                        thumb_map.entry(id.clone()).or_insert_with(|| frame.clone());
                    }
                    let choices = build_room_grouped_choices(state, &thumb_map);
                    *output.lock().unwrap() = Some(CameraWallView {
                        tiles,
                        choices,
                        presets: state.presets().to_vec(),
                        layout: state.layout().slots(),
                        constant_monitor: state.constant_monitor(),
                    });
                }
                thread::sleep(TICK);
            }
        });
        Self { request, view, preempted_audio, touch }
    }

    pub fn sync(&self, state: &CamerasState, local_allowed: bool, phase: crate::core::Phase) {
        self.request.send_if_modified(|prior| {
            if prior.as_ref().is_some_and(|req| {
                req.state.has_same_wall_ui(state)
                    && req.local_allowed == local_allowed
                    && req.phase == phase
            }) {
                return false;
            }
            *prior = Some(WallRequest { state: state.clone(), local_allowed, phase });
            true
        });
    }

    pub fn touch(&self, id: String, retry: bool) {
        if self.touch.try_send((id, retry)).is_err() {
            log::debug!("camera input queue unavailable");
        }
    }

    pub fn take_view(&self) -> Option<CameraWallView> {
        self.view.try_lock().ok().and_then(|mut view| view.take())
    }

    pub fn take_preempted_audio(&self) -> Vec<String> {
        self.preempted_audio
            .try_lock()
            .map(|mut list| std::mem::take(&mut *list))
            .unwrap_or_default()
    }
}

impl Drop for CameraWallManager {
    fn drop(&mut self) {
        self.close();
    }
}

fn camera_gain(unmuted: bool, listening: bool, speaking: bool) -> f32 {
    if listening || !unmuted {
        0.0
    } else if speaking {
        0.15
    } else {
        1.0
    }
}

fn software_size(layout: CameraLayout) -> (u32, u32) {
    if layout == CameraLayout::OneUp {
        (960, 540)
    } else {
        (640, 360)
    }
}

fn has_control_chars(text: &str) -> bool {
    text.chars()
        .any(|c| matches!(c, '\r' | '\n' | '\0') || c.is_control())
}

fn gst_value(text: &str) -> Result<String, CameraError> {
    if has_control_chars(text) {
        return Err(CameraError::InvalidUrl);
    }
    Ok(format!(
        "\"{}\"",
        text.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

fn resolve_direct_transport(url: &str, protocol: RtspTransport) -> Option<StreamTransport> {
    if has_control_chars(url) {
        return None;
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        let parsed = parse_http_url_literal(url).ok()?;
        Some(StreamTransport::Hls {
            url: parsed,
            expires_at: None,
            auth_header: None,
        })
    } else {
        resolve_rtsp_url(url)
            .ok()
            .map(|u| StreamTransport::Rtsp { url: u, protocol })
    }
}

/// Build arguments for gst-launch. Keep the resulting arguments out of diagnostic output.
pub fn pipeline_args(
    descriptor: &CameraDescriptor,
    layout: CameraLayout,
    backend: VideoBackend,
    socket_path: &Path,
) -> Result<Vec<String>, CameraError> {
    if backend == VideoBackend::Snapshot {
        return Err(CameraError::InvalidUrl);
    }
    let url = resolve_rtsp_url(
        descriptor
            .stream_url(layout)
            .ok_or(CameraError::InvalidUrl)?,
    )?;
    pipeline_args_for_transport(
        &StreamTransport::Rtsp {
            url,
            protocol: descriptor.rtsp_transport,
        },
        descriptor.has_audio,
        layout,
        backend,
        socket_path,
    )
}

/// Build arguments for gst-launch from any resolved [`StreamTransport`] (RTSP or signed HLS).
pub fn pipeline_args_for_transport(
    transport: &StreamTransport,
    has_audio: bool,
    layout: CameraLayout,
    backend: VideoBackend,
    socket_path: &Path,
) -> Result<Vec<String>, CameraError> {
    if backend == VideoBackend::Snapshot {
        return Err(CameraError::InvalidUrl);
    }
    match transport {
        StreamTransport::Rtsp { url, protocol } => {
            let proto = match protocol {
                RtspTransport::Tcp => "protocols=tcp",
                RtspTransport::Udp => "protocols=udp",
            };
            let video_caps = if backend == VideoBackend::DmaBuf {
                "application/x-rtp,media=video,encoding-name=H264"
            } else {
                "application/x-rtp,media=video"
            };
            let mut args: Vec<_> = [
                "-q",
                "rtspsrc",
                "name=cam",
                proto,
                "latency=150",
                "drop-on-latency=true",
                "tcp-timeout=5000000",
                "cam.",
                "!",
                video_caps,
                "!",
                "queue",
                "!",
            ]
            .into_iter()
            .map(str::to_string)
            .collect();
            args.insert(4, format!("location={}", gst_value(url.as_str())?));
            if backend == VideoBackend::DmaBuf {
                args.extend(
                    [
                        "rtph264depay",
                        "!",
                        "h264parse",
                        "!",
                        "v4l2h264dec",
                        "capture-io-mode=dmabuf",
                        "extra-controls=c,display_delay_enable=1,display_delay=0",
                        "!",
                        "video/x-raw(memory:DMABuf)",
                        "!",
                        "unixfdsink",
                        "sync=false",
                        "async=false",
                    ]
                    .into_iter()
                    .map(str::to_string),
                );
                let path = socket_path.to_str().ok_or(CameraError::InvalidUrl)?;
                args.push(format!("socket-path={}", gst_value(path)?));
            } else {
                let (width, height) = software_size(layout);
                args.extend(
                    [
                        "decodebin",
                        "force-sw-decoders=true",
                        "!",
                        "videorate",
                        "drop-only=true",
                        "max-rate=10",
                        "!",
                        "videoscale",
                        "add-borders=true",
                        "!",
                        "videoconvert",
                        "!",
                    ]
                    .into_iter()
                    .map(str::to_string),
                );
                args.push(format!(
                    "video/x-raw,format=RGBA,width={width},height={height},pixel-aspect-ratio=1/1"
                ));
                args.extend(
                    ["!", "fdsink", "fd=1", "sync=false", "async=false"]
                        .into_iter()
                        .map(str::to_string),
                );
            }
            if has_audio {
                args.extend(
                    [
                        "cam.",
                        "!",
                        "application/x-rtp,media=audio",
                        "!",
                        "queue",
                        "!",
                        "decodebin",
                        "!",
                        "audioconvert",
                        "!",
                        "audioresample",
                        "!",
                        "audio/x-raw,format=S16LE,rate=48000,channels=1",
                        "!",
                        "fdsink",
                        "fd=3",
                        "sync=false",
                        "async=false",
                    ]
                    .into_iter()
                    .map(str::to_string),
                );
            }
            Ok(args)
        }
        StreamTransport::Hls { url, .. } => {
            if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
                return Err(CameraError::InvalidUrl);
            }
            let (width, height) = software_size(layout);
            let mut args: Vec<String> = vec![
                "-q".into(),
                "souphttpsrc".into(),
                format!("location={}", gst_value(url.as_str())?),
                "!".into(),
                "hlsdemux".into(),
                "!".into(),
                "decodebin".into(),
                "force-sw-decoders=true".into(),
                "name=hlsdec".into(),
                "hlsdec.".into(),
                "!".into(),
                "queue".into(),
                "!".into(),
                "videorate".into(),
                "drop-only=true".into(),
                "max-rate=10".into(),
                "!".into(),
                "videoscale".into(),
                "add-borders=true".into(),
                "!".into(),
                "videoconvert".into(),
                "!".into(),
                format!(
                    "video/x-raw,format=RGBA,width={width},height={height},pixel-aspect-ratio=1/1"
                ),
                "!".into(),
                "fdsink".into(),
                "fd=1".into(),
                "sync=false".into(),
                "async=false".into(),
            ];
            if has_audio {
                args.extend(
                    [
                        "hlsdec.",
                        "!",
                        "queue",
                        "!",
                        "audioconvert",
                        "!",
                        "audioresample",
                        "!",
                        "audio/x-raw,format=S16LE,rate=48000,channels=1",
                        "!",
                        "fdsink",
                        "fd=3",
                        "sync=false",
                        "async=false",
                    ]
                    .into_iter()
                    .map(str::to_string),
                );
            }
            Ok(args)
        }
    }
}

/// Unique private directory; remove the stale sink socket when the child is replaced.
struct SocketDir(PathBuf);

impl SocketDir {
    fn new() -> io::Result<Self> {
        let path = CString::new(
            std::env::temp_dir()
                .join("quack-cam-XXXXXX")
                .as_os_str()
                .as_bytes(),
        )?;
        let mut bytes = path.into_bytes_with_nul();
        // SAFETY: mkdtemp writes into the supplied, NUL-terminated template.
        if unsafe { libc::mkdtemp(bytes.as_mut_ptr().cast()) }.is_null() {
            return Err(io::Error::last_os_error());
        }
        bytes.pop();
        Ok(Self(PathBuf::from(std::ffi::OsStr::from_bytes(&bytes))))
    }

    fn socket(&self) -> PathBuf {
        self.0.join("video.sock")
    }
}

impl Drop for SocketDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct ReceiverProcess(Child);

impl Drop for ReceiverProcess {
    fn drop(&mut self) {
        let _ = self.0.kill(); // SIGKILL also wakes blocked fdsink readers.
        if let Err(error) = self.0.wait() {
            log::warn!("camera receiver could not be reaped: {error}");
        }
    }
}

fn has_gst_hlsdemux() -> bool {
    static PRESENT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *PRESENT.get_or_init(|| {
        let mut cmd = Command::new("gst-inspect-1.0");
        crate::airplay::apply_safe_subprocess_env(&mut cmd, &[]);
        cmd.arg("hlsdemux")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

/// Build arguments for `ffmpeg` HLS fallback when GStreamer's `hlsdemux` (`plugins-bad`) is absent.
pub fn ffmpeg_hls_args(
    url: &str,
    auth_header: Option<&str>,
    has_audio: bool,
    layout: CameraLayout,
) -> Result<Vec<String>, CameraError> {
    if has_control_chars(url) || !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(CameraError::InvalidUrl);
    }
    let (width, height) = software_size(layout);
    let mut args: Vec<String> = vec![
        "-nostdin".into(),
        "-loglevel".into(),
        "error".into(),
        "-reconnect".into(),
        "1".into(),
        "-reconnect_streamed".into(),
        "1".into(),
        "-reconnect_delay_max".into(),
        "2".into(),
    ];
    if let Some(auth) = auth_header.map(str::trim).filter(|s| !s.is_empty()) {
        if has_control_chars(auth) {
            return Err(CameraError::InvalidUrl);
        }
        args.push("-headers".into());
        args.push(format!("Authorization: {auth}\r\n"));
    }
    args.extend([
        "-i".into(),
        url.to_string(),
        "-map".into(),
        "0:v:0".into(),
        "-vf".into(),
        format!(
            "fps=10,scale={width}:{height}:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2"
        ),
        "-pix_fmt".into(),
        "rgba".into(),
        "-f".into(),
        "rawvideo".into(),
        "pipe:1".into(),
    ]);
    if has_audio {
        args.extend([
            "-map".into(),
            "0:a:0?".into(),
            "-ac".into(),
            "1".into(),
            "-ar".into(),
            "48000".into(),
            "-f".into(),
            "s16le".into(),
            "pipe:3".into(),
        ]);
    }
    Ok(args)
}

fn spawn_receiver(
    config: &WorkerConfig,
    transport: &StreamTransport,
    backend: VideoBackend,
    path: &Path,
) -> io::Result<(ReceiverProcess, Option<File>)> {
    let effective_backend = match transport {
        StreamTransport::Hls { .. } => VideoBackend::Software,
        StreamTransport::Rtsp { .. } => backend,
    };
    let mut cmd = match transport {
        StreamTransport::Hls {
            url, auth_header, ..
        } if !has_gst_hlsdemux() => {
            let args = ffmpeg_hls_args(
                url.as_str(),
                auth_header.as_deref(),
                config.descriptor.has_audio,
                config.layout,
            )
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
            let mut c = Command::new("ffmpeg");
            crate::airplay::apply_safe_subprocess_env(&mut c, &[]);
            c.args(&args);
            c
        }
        _ => {
            let args = pipeline_args_for_transport(
                transport,
                config.descriptor.has_audio,
                config.layout,
                effective_backend,
                path,
            )
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
            let mut c = Command::new("gst-launch-1.0");
            crate::airplay::apply_safe_subprocess_env(&mut c, &[]);
            c.args(&args)
                .env(
                    "GST_PLUGIN_FEATURE_RANK",
                    crate::airplay::UXPLAY_GST_PLUGIN_FEATURE_RANK,
                );
            c
        }
    };
    cmd.stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(if effective_backend == VideoBackend::Software {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    let pcm = if config.descriptor.has_audio {
        let mut fds = [0; 2];
        // SAFETY: both file descriptors are owned by this function after a successful pipe2.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Some(unsafe { (File::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
    } else {
        None
    };
    let write_fd = pcm.as_ref().map(|(_, write)| write.as_raw_fd());
    let parent_pid = std::process::id() as libc::pid_t;
    // SAFETY: only async-signal-safe operations in the forked child before exec.
    unsafe {
        cmd.pre_exec(move || {
            if let Some(fd) = write_fd {
                let rc = if fd == 3 {
                    libc::fcntl(3, libc::F_SETFD, 0)
                } else {
                    libc::dup2(fd, 3)
                };
                if rc < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != parent_pid {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
    let child = cmd.spawn()?;
    Ok((ReceiverProcess(child), pcm.map(|(read, _)| read)))
}

fn should_sleep(config: &WorkerConfig, shared: &TileShared) -> bool {
    !config.descriptor.always_on
        && shared
            .touched
            .lock()
            .unwrap()
            .is_none_or(|ts| ts.elapsed() >= BATTERY_IDLE)
}

fn run_tile(
    config: WorkerConfig,
    shared: &TileShared,
    player: &Player,
    runtime: &Handle,
    aggregator: Option<&CameraAggregator>,
) {
    let mut backend = config.backend;
    let mut backoff = Backoff::default();
    let mut next_snapshot = Instant::now();
    let has_snapshot = config.descriptor.snapshot_url.is_some()
        || (aggregator.is_some()
            && (config.descriptor.provider_id.is_some()
                || config
                    .descriptor
                    .fallback_sources
                    .iter()
                    .any(|fb| fb.has_snapshot)));
    while !shared.stop.load(Relaxed) {
        if should_sleep(&config, shared) {
            {
                let mut view = shared.view.lock().unwrap();
                view.status = CameraStatus::Asleep;
                view.retry_at = None;
            }
            // A snapshot endpoint can wake a battery camera too. Preserve the UI's last frame.
            thread::park();
            continue;
        }
        shared.retry.store(false, Relaxed);
        {
            let mut view = shared.view.lock().unwrap();
            if view.status != CameraStatus::Snapshot {
                view.status = CameraStatus::Connecting;
            }
            view.last_live = None;
            view.retry_at = None;
        }

        let resolved_transport = if backend == VideoBackend::Snapshot {
            None
        } else if let Some(agg) = aggregator {
            match runtime.block_on(agg.resolve_stream_for(&config.descriptor, config.layout)) {
                Ok(transport) => transport,
                Err(err) => {
                    log::warn!(
                        event = "camera_stream_resolve_failed",
                        camera_id = config.descriptor.id.as_str(),
                        error = err.to_string().as_str();
                        "camera stream resolution failed"
                    );
                    None
                }
            }
        } else {
            config
                .descriptor
                .stream_url(config.layout)
                .and_then(|u| resolve_direct_transport(u, config.descriptor.rtsp_transport))
        };

        let live_for = match resolved_transport {
            Some(transport) => receive_video(&config, &transport, backend, shared, player),
            None => Duration::ZERO,
        };
        if shared.stop.load(Relaxed) || should_sleep(&config, shared) {
            continue;
        }
        let rejected = shared.reject_dma.swap(false, Relaxed);
        if backend == VideoBackend::DmaBuf && (live_for.is_zero() || rejected) {
            backend = VideoBackend::Software;
            continue;
        }
        if live_for >= FRAME_TIMEOUT {
            backoff.reset();
        }
        if backend == VideoBackend::Snapshot && has_snapshot {
            if Instant::now() >= next_snapshot {
                let fetched = pull_snapshot(&config, shared, runtime, aggregator).is_some();
                next_snapshot = Instant::now() + SNAPSHOT_INTERVAL;
                if fetched {
                    backoff.reset();
                    thread::park_timeout(SNAPSHOT_INTERVAL);
                    continue;
                }
            }
        }

        let delay = backoff.next_delay();
        let at = Instant::now() + delay;
        log::info!(
            event = "camera_tile_offline",
            camera_id = config.descriptor.id.as_str(),
            live_ms = live_for.as_millis() as u64,
            retry_secs = delay.as_secs();
            "camera tile offline; scheduling retry"
        );
        {
            let mut view = shared.view.lock().unwrap();
            view.status = CameraStatus::Offline;
            view.retry_at = Some(at);
        }
        while !shared.stop.load(Relaxed)
            && !shared.retry.load(Relaxed)
            && !should_sleep(&config, shared)
            && Instant::now() < at
        {
            if Instant::now() >= next_snapshot && has_snapshot {
                let _ = pull_snapshot(&config, shared, runtime, aggregator);
                next_snapshot = Instant::now() + SNAPSHOT_INTERVAL;
            }
            thread::park_timeout(TICK.min(at.saturating_duration_since(Instant::now())));
        }
    }
}

fn decode_rgba_thumbnail(bytes: &[u8], max_w: u32, max_h: u32) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let mut reader = image::ImageReader::new(io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let decoded = reader.decode().ok()?.thumbnail(max_w, max_h).into_rgba8();
    Some(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        decoded.as_raw(),
        decoded.width(),
        decoded.height(),
    ))
}

fn pull_snapshot(
    config: &WorkerConfig,
    shared: &TileShared,
    runtime: &Handle,
    aggregator: Option<&CameraAggregator>,
) -> Option<()> {
    let bytes = if let Some(agg) = aggregator {
        runtime
            .block_on(agg.fetch_snapshot_for(&config.descriptor))
            .ok()?
    } else {
        let url = config.descriptor.snapshot_url.as_deref()?;
        runtime.block_on(fetch_snapshot(url)).ok()?
    };
    let pixels = decode_rgba_thumbnail(&bytes, 960, 540)?;
    if shared.stop.load(Relaxed) {
        return None;
    }
    shared
        .view
        .lock()
        .unwrap()
        .publish(CameraStatus::Snapshot, CameraFrame::Rgba(pixels));
    Some(())
}

fn receive_video(
    config: &WorkerConfig,
    transport: &StreamTransport,
    backend: VideoBackend,
    shared: &TileShared,
    player: &Player,
) -> Duration {
    let effective_backend = match transport {
        StreamTransport::Hls { .. } => VideoBackend::Software,
        StreamTransport::Rtsp { .. } => backend,
    };
    let dir = if effective_backend == VideoBackend::DmaBuf {
        match SocketDir::new() {
            Ok(dir) => Some(dir),
            Err(_) => return Duration::ZERO,
        }
    } else {
        None
    };
    let path = dir.as_ref().map(SocketDir::socket).unwrap_or_default();
    let (mut process, pcm) = match spawn_receiver(config, transport, effective_backend, &path) {
        Ok(spawned) => spawned,
        Err(err) => {
            log::warn!(
                event = "camera_receiver_spawn_failed",
                camera_id = config.descriptor.id.as_str(),
                transport = transport.kind_str(),
                error_kind = format!("{:?}", err.kind()).as_str();
                "camera receiver failed to spawn"
            );
            return Duration::ZERO;
        }
    };

    let stdout = process.0.stdout.take();
    let video_failed = AtomicBool::new(false);
    thread::scope(|scope| {
        let video_failed = &video_failed;
        let video_thread = thread::Builder::new().spawn_scoped(scope, move || {
            if effective_backend == VideoBackend::DmaBuf {
                read_dma(&path, shared, video_failed);
            } else if let Some(stdout) = stdout {
                read_rgba(stdout, shared, config.layout);
            }
            video_failed.store(true, Relaxed);
        });
        let audio_thread = pcm.map(|pcm| {
            thread::Builder::new().spawn_scoped(scope, move || {
                read_audio(pcm, shared, player);
            })
        });
        let start = Instant::now();
        let mut first_live = None;
        let mut last_live = None;
        while !shared.stop.load(Relaxed)
            && !should_sleep(config, shared)
            && !shared.retry.load(Relaxed)
            && !transport.is_expired()
            && (effective_backend != VideoBackend::DmaBuf || !shared.reject_dma.load(Relaxed))
            && !video_failed.load(Relaxed)
            && video_thread.is_ok()
            && matches!(process.0.try_wait(), Ok(None))
        {
            last_live = shared.view.lock().unwrap().last_live.or(last_live);
            if first_live.is_none() && last_live.is_some() {
                first_live = last_live;
                log::info!(
                    event = "camera_tile_live",
                    camera_id = config.descriptor.id.as_str(),
                    transport = transport.kind_str(),
                    first_frame_ms = start.elapsed().as_millis() as u64;
                    "camera tile receiving live video"
                );
            }
            if last_live.unwrap_or(start).elapsed() >= FRAME_TIMEOUT {
                break;
            }
            thread::park_timeout(TICK);
        }
        // Stop socket retry and pipe reads before the scope waits for their threads.
        video_failed.store(true, Relaxed);
        shared.audio.lock().unwrap().abort();
        drop(process);
        if let Ok(video_thread) = video_thread {
            let _ = video_thread.join();
        }
        if let Some(Ok(audio_thread)) = audio_thread {
            let _ = audio_thread.join();
        }
        shared.audio.lock().unwrap().abort();
        let mut view = shared.view.lock().unwrap();
        if matches!(view.frame, Some(CameraFrame::DmaBuf(_))) {
            view.frame = None;
        }
        first_live.map_or(Duration::ZERO, |first| {
            last_live
                .unwrap_or(first)
                .duration_since(first)
                .max(Duration::from_millis(1))
        })
    })
}

fn read_rgba(mut output: impl Read, shared: &TileShared, layout: CameraLayout) {
    let (w, h) = software_size(layout);
    loop {
        let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
        if output.read_exact(pixels.make_mut_bytes()).is_err() || shared.stop.load(Relaxed) {
            break;
        }
        shared
            .view
            .lock()
            .unwrap()
            .publish(CameraStatus::Live, CameraFrame::Rgba(pixels));
    }
}

fn read_audio(mut file: File, shared: &TileShared, player: &Player) {
    let mut buf = [0; 4096];
    while let Ok(n @ 1..) = file.read(&mut buf) {
        if n % 2 != 0 {
            // fdsink writes whole S16LE samples. An incomplete pipe read needs its trailing byte.
            if let Err(error) = file.read_exact(&mut buf[n..n + 1]) {
                if error.kind() != io::ErrorKind::UnexpectedEof {
                    log::warn!("camera audio pipe read failed");
                }
                break;
            }
        }
        let n = n + n % 2;
        let mut audio = shared.audio.lock().unwrap();
        if shared.stop.load(Relaxed) {
            return;
        }
        let gain = audio.gain;
        if gain <= 0.0 {
            audio.abort();
            continue;
        }
        let stream = audio.stream.get_or_insert_with(|| {
            let stream = player.open_stream(PCM);
            stream.set_gain(gain);
            stream
        });
        if stream.queued() <= MAX_AUDIO_QUEUE && stream.push(&buf[..n]).is_err() {
            // Auto-mute and latch preemption on the camera tile so neither subsequent pipe chunks
            // nor voice-ducking / wall-sync gain reapplication can re-open a Media stream and
            // ping-pong the MixBus until the user explicitly unmutes again.
            audio.preempted = true;
            audio.gain = 0.0;
            audio.abort();
        }
    }
}

/// QA helper: drive the production camera audio pipe reader with an initial gain and return
/// `(final_gain, had_open_stream)` after `file` hits EOF.
#[cfg(feature = "qa")]
pub fn qa_run_camera_audio_pipe(file: File, initial_gain: f32, player: &Player) -> (f32, bool) {
    let shared = TileShared::default();
    shared.audio.lock().unwrap().gain = initial_gain;
    read_audio(file, &shared, player);
    let audio = shared.audio.lock().unwrap();
    (audio.gain, audio.stream.is_some())
}

fn read_dma(path: &Path, shared: &TileShared, done: &AtomicBool) {
    let mut sock = loop {
        if done.load(Relaxed) || shared.stop.load(Relaxed) {
            return;
        }
        match UnixStream::connect(path) {
            Ok(stream) => break stream,
            Err(_) => thread::sleep(TICK),
        }
    };
    if sock.set_read_timeout(Some(TICK)).is_err() || sock.set_write_timeout(Some(TICK)).is_err() {
        return;
    }
    let (release, returned) = mpsc::channel();
    let mut color = Colorimetry::from_caps("");
    while !done.load(Relaxed) && !shared.stop.load(Relaxed) {
        for id in returned.try_iter() {
            if sock.write_all(&release_message(id)).is_err() {
                return;
            }
        }
        let (kind, payload, fds) = match read_dma_message(&mut sock) {
            Ok(Some(message)) => message,
            Ok(None) => continue,
            Err(_) => return,
        };
        match kind {
            CMD_CAPS => color = Colorimetry::from_caps(&String::from_utf8_lossy(&payload)),
            CMD_EOS => return,
            CMD_NEW_BUFFER => {
                if let Some(layout) = parse_new_buffer(&payload).filter(|layout| {
                    layout.dmabuf
                        && layout.format == GST_FORMAT_NV12
                        && !fds.is_empty()
                        && layout.memories.len() == fds.len()
                }) {
                    // Display the newest frame. Replacing the last frame releases it immediately.
                    let frame = DmaBufFrame {
                        layout,
                        fds,
                        colorimetry: color,
                        release: release.clone(),
                    };
                    shared
                        .view
                        .lock()
                        .unwrap()
                        .publish(CameraStatus::Live, CameraFrame::DmaBuf(frame));
                } else if let Some(id) = payload.get(..8) {
                    let id = u64::from_le_bytes(id.try_into().expect("buffer id has eight bytes"));
                    if sock.write_all(&release_message(id)).is_err() {
                        return;
                    }
                }
            }
            _ => {}
        }
    }
}

type DmaMessage = (u32, Vec<u8>, Vec<OwnedFd>);

fn read_dma_message(sock: &mut UnixStream) -> io::Result<Option<DmaMessage>> {
    let mut head = [0; 8];
    // Read the first byte with recvmsg because SCM_RIGHTS is attached here. Receive the
    // rest with read_exact. A timeout mid-message closes the stream to avoid desynchronizing.
    let mut iov = libc::iovec {
        iov_base: head.as_mut_ptr().cast(),
        iov_len: 1,
    };
    let mut control = [0usize; 24];
    let mut fds = Vec::new();
    // SAFETY: iov and control are live, correctly aligned buffers for recvmsg.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = std::mem::size_of_val(&control);
        match libc::recvmsg(sock.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            -1 => {
                let error = io::Error::last_os_error();
                return match error.kind() {
                    io::ErrorKind::WouldBlock
                    | io::ErrorKind::Interrupted
                    | io::ErrorKind::TimedOut => Ok(None),
                    _ => Err(error),
                };
            }
            _ => {}
        }
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(cmsg).cast::<RawFd>();
                let count =
                    ((*cmsg).cmsg_len - libc::CMSG_LEN(0) as usize) / std::mem::size_of::<RawFd>();
                for index in 0..count {
                    fds.push(OwnedFd::from_raw_fd(*data.add(index)));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
        if msg.msg_flags & libc::MSG_CTRUNC != 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    sock.read_exact(&mut head[1..])?;
    let kind = u32::from_le_bytes(head[..4].try_into().unwrap());
    let size = u32::from_le_bytes(head[4..].try_into().unwrap()) as usize;
    if size > 1 << 20 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = vec![0; size];
    sock.read_exact(&mut data)?;
    Ok(Some((kind, data, fds)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor(has_audio: bool) -> CameraDescriptor {
        CameraDescriptor {
            id: "sample".into(),
            name: "Example".into(),
            aliases: vec![],
            main_url: "rtsp://camera.example/main".into(),
            sub_url: Some("rtsp://camera.example/sub".into()),
            snapshot_url: None,
            rtsp_transport: RtspTransport::Tcp,
            has_audio,
            always_on: true,
            source: CameraSourceKind::Manual,
            room: None,
            provider_id: None,
            external_id: None,
            source_badge: None,
            fallback_sources: vec![],
        }
    }

    #[test]
    fn hls_transport_builds_souphttpsrc_hlsdemux_pipeline() {
        let url = quack_agent::cameras::resolve_rtsp_url("rtsp://camera.example/main").unwrap();
        let _ = url;
        let hls = StreamTransport::Hls {
            url: "http://ha.example:8123/api/hls/signed/master_playlist.m3u8"
                .parse()
                .unwrap(),
            expires_at: None,
            auth_header: None,
        };
        let args = pipeline_args_for_transport(
            &hls,
            true,
            CameraLayout::TwoUp,
            VideoBackend::Software,
            Path::new(""),
        )
        .unwrap();
        assert!(args.iter().any(|a| a == "souphttpsrc"));
        assert!(args.iter().any(|a| a == "hlsdemux"));
        assert!(args.iter().any(|a| a == "force-sw-decoders=true"));
        assert!(args.iter().any(|a| a == "fd=3"));
    }

    #[test]
    fn ffmpeg_hls_fallback_builds_rgba_and_optional_audio_pipes() {
        let args = ffmpeg_hls_args(
            "http://ha.example:8123/api/hls/signed/master_playlist.m3u8",
            None,
            true,
            CameraLayout::OneUp,
        )
        .unwrap();
        assert!(args.iter().any(|a| a == "pipe:1"));
        assert!(args.iter().any(|a| a == "pipe:3"));
        assert!(args.iter().any(|a| a == "0:a:0?"));
        assert!(args.iter().any(|a| a.contains("scale=960:540")));
    }

    #[test]
    fn ffmpeg_hls_args_rejects_crlf_and_control_char_injection() {
        let url = "http://ha.example:8123/api/hls/signed/master_playlist.m3u8";
        for bad_auth in [
            "Bearer abc\r\nX-Injected: 1",
            "Bearer abc\nX-Injected: 1",
            "Bearer abc\rX-Injected: 1",
            "Bearer abc\0",
        ] {
            let err = ffmpeg_hls_args(url, Some(bad_auth), false, CameraLayout::OneUp)
                .unwrap_err();
            assert!(matches!(err, CameraError::InvalidUrl), "auth={bad_auth:?}");
        }
        for bad_url in [
            "http://ha.example:8123/playlist.m3u8\r\n-f",
            "http://ha.example:8123/playlist.m3u8\0",
        ] {
            let err = ffmpeg_hls_args(bad_url, None, false, CameraLayout::OneUp).unwrap_err();
            assert!(matches!(err, CameraError::InvalidUrl), "url={bad_url:?}");
        }
        assert!(gst_value("rtsp://camera.example/main\r\nfoo").is_err());
        assert!(gst_value("rtsp://camera.example/main\0foo").is_err());
    }

    #[test]
    fn room_grouped_choices_shows_headers_for_multi_room_households() {
        let mut cam1 = descriptor(true);
        cam1.id = "nursery".into();
        cam1.name = "Nursery".into();
        cam1.room = Some("Upstairs".into());
        let mut cam2 = descriptor(true);
        cam2.id = "entrance".into();
        cam2.name = "Entrance".into();
        cam2.room = Some("Entryway".into());
        let state = CamerasState::new(vec![cam1, cam2]).unwrap();
        let choices = build_room_grouped_choices(&state, &BTreeMap::new());
        assert_eq!(choices.len(), 2);
        assert_eq!(choices[0].room, "Entryway");
        assert!(choices[0].show_room_header);
        assert_eq!(choices[1].room, "Upstairs");
        assert!(choices[1].show_room_header);
    }

    #[test]
    fn pipeline_selects_stream_audio_and_decoder() {
        let cam = descriptor(true);
        let args = pipeline_args(
            &cam,
            CameraLayout::OneUp,
            VideoBackend::DmaBuf,
            Path::new("/tmp/example.sock"),
        )
        .unwrap();
        assert!(
            args.iter()
                .any(|arg| arg == "location=\"rtsp://camera.example/main\"")
        );
        assert!(
            args.iter()
                .any(|arg| arg == "application/x-rtp,media=video,encoding-name=H264")
        );
        for arg in [
            "capture-io-mode=dmabuf",
            "protocols=tcp",
            "unixfdsink",
            "fd=3",
            "audio/x-raw,format=S16LE,rate=48000,channels=1",
        ] {
            assert!(args.iter().any(|item| item == arg), "missing {arg}");
        }

        let mut cam = descriptor(false);
        for layout in [
            CameraLayout::TwoUp,
            CameraLayout::ThreeUp,
            CameraLayout::FourUp,
        ] {
            let args = pipeline_args(&cam, layout, VideoBackend::Software, Path::new("")).unwrap();
            assert!(
                args.iter()
                    .any(|arg| arg == "location=\"rtsp://camera.example/sub\"")
            );
            assert!(
                args.iter()
                    .any(|arg| arg.contains("format=RGBA,width=640,height=360"))
            );
            assert!(args.iter().any(|arg| arg == "force-sw-decoders=true"));
            assert!(!args.iter().any(|arg| arg == "fd=3"));
        }
        cam.sub_url = None;
        let args = pipeline_args(
            &cam,
            CameraLayout::FourUp,
            VideoBackend::Software,
            Path::new(""),
        )
        .unwrap();
        assert!(
            args.iter()
                .any(|arg| arg == "location=\"rtsp://camera.example/main\"")
        );
    }

    #[test]
    fn camera_caps_default_to_limited_and_honor_explicit_range() {
        assert_eq!(
            Colorimetry::from_caps("video/x-raw(memory:DMABuf), format=(string)NV12"),
            Colorimetry {
                range: ColorRange::Limited,
                matrix: ColorMatrix::Bt709
            }
        );
        assert_eq!(
            Colorimetry::from_caps("video/x-raw, colorimetry=(string)bt601\0").matrix,
            ColorMatrix::Bt601
        );
        assert_eq!(
            Colorimetry::from_caps("video/x-raw, colorimetry=(string)1:3:5:1").range,
            ColorRange::Full
        );
        assert_eq!(
            Colorimetry::from_caps("video/x-raw, colorimetry=(string)2:6:5:7"),
            Colorimetry {
                range: ColorRange::Limited,
                matrix: ColorMatrix::Bt2020
            }
        );
    }

    #[test]
    fn listening_overrides_speaking_and_idle_restores_the_mix() {
        let audio = [true, false, true, false];
        assert_eq!(
            audio.map(|on| camera_gain(on, false, false)),
            [1.0, 0.0, 1.0, 0.0]
        );
        assert_eq!(
            audio.map(|on| camera_gain(on, false, true)),
            [0.15, 0.0, 0.15, 0.0]
        );
        assert_eq!(audio.map(|on| camera_gain(on, true, true)), [0.0; 4]);
        assert_eq!(
            audio.map(|on| camera_gain(on, false, false)),
            [1.0, 0.0, 1.0, 0.0]
        );
    }

    #[test]
    fn backoff_caps_and_resets_after_sustained_live_video() {
        let mut backoff = Backoff::default();
        assert_eq!(
            (0..6)
                .map(|_| backoff.next_delay().as_secs())
                .collect::<Vec<_>>(),
            [2, 5, 15, 30, 30, 30]
        );
        backoff.reset();
        assert_eq!(backoff.next_delay().as_secs(), 2);
    }

    #[test]
    fn preempted_tile_audio_stays_muted_across_voice_ducking_until_explicit_clear() {
        let mut audio = TileAudio::default();
        audio.set_gain(1.0);
        assert_eq!(audio.gain, 1.0);

        // Simulate Media preemption inside read_audio().
        audio.preempted = true;
        audio.gain = 0.0;
        audio.abort();

        // Voice Listening -> Idle ducking transitions must NEVER restore gain > 0 while preempted.
        audio.set_gain(0.0);
        audio.set_gain(0.15);
        assert_eq!(audio.gain, 0.0);
        audio.set_gain(1.0);
        assert_eq!(audio.gain, 0.0);
        assert!(audio.preempted);

        // Explicit mute/re-unmute sync clears the preemption latch so user unmute works again.
        audio.clear_preempted();
        audio.set_gain(1.0);
        assert_eq!(audio.gain, 1.0);
        assert!(!audio.preempted);
    }

    #[test]
    fn resolve_direct_transport_supports_rtsp_hls_and_rejects_control_chars() {
        let rtsp = resolve_direct_transport("rtsp://camera.example/main", RtspTransport::Tcp)
            .expect("rtsp should resolve");
        assert!(matches!(
            rtsp,
            StreamTransport::Rtsp {
                protocol: RtspTransport::Tcp,
                ..
            }
        ));

        let hls = resolve_direct_transport(
            "http://127.0.0.1:8080/hls/cam.m3u8",
            RtspTransport::Tcp,
        )
        .expect("hls should resolve");
        assert!(matches!(
            hls,
            StreamTransport::Hls {
                auth_header: None,
                expires_at: None,
                ..
            }
        ));

        for bad in [
            "http://127.0.0.1:8080/hls/cam.m3u8\r\nX-Injected: 1",
            "https://127.0.0.1:8080/hls/cam.m3u8\0",
            "rtsp://camera.example/main\r\nfoo",
            "rtsp://camera.example/main\0foo",
        ] {
            assert!(
                resolve_direct_transport(bad, RtspTransport::Tcp).is_none(),
                "expected rejection for {bad:?}"
            );
        }
    }
}
