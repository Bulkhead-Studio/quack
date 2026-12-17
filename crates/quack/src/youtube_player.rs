// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Native 30 fps libmpv2 YouTube video/audio player supervisor (`quack-video-player`).
//!
//! Design invariants:
//! - Resolves direct CDN streams via `YouTubeService::resolve_media_streams` off the UI thread.
//! - Spawns `quack-video-player` with `env_clear()` + safe allowlist (never leaking API keys).
//! - Streams S16LE 44.1 kHz stereo PCM over fd 3 into `audio::Player::open_stream` so `qa.lease` (`0 dB`),
//!   volume, and voice ducking work uniformly with AirPlay and Sounds.
//! - Streams XBGR8888 DMA-BUF / RGBA SHM video frames over `youtube-video.sock` decoded on the Slint UI thread
//!   through `crate::ui::mirror_video::Mirror`.

use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use audio::{Player, Stream, StreamFormat};
use quack_agent::youtube::{
    EosAutoplayAdvance, EosCountdownTick, ResolvedYouTubeStreams, YouTubeService, YouTubeStatus,
};
use quack_agent::youtube_policy::{YouTubeHistoryEntry, YouTubeHistoryStore, YouTubePolicyStore};
use serde_json::{json, Value};

use crate::airplay::apply_safe_subprocess_env;
use crate::ui::mirror_video::Mirror;

const YOUTUBE_PCM: StreamFormat = StreamFormat {
    rate: 48_000,
    width: 2,
    channels: 2,
};
const SEEK_HOLD: Duration = Duration::from_secs(3);
const PCM_SEEK_FENCE: Duration = Duration::from_millis(800);
const MAX_AUDIO_QUEUE: Duration = Duration::from_millis(800);
const STALL_DISCONNECT_AFTER: Duration = Duration::from_secs(6);
const MAX_RECOVERIES_PER_WINDOW: usize = 2;
const RECOVERY_WINDOW: Duration = Duration::from_secs(60);
const PREWARM_MIN_DURATION_SECS: u64 = 20;
const PREWARM_LEAD_SECS: u64 = 15;
const MAX_STDERR_LOG_LINES: usize = 20;
const MAX_STDERR_LINE_BYTES: usize = 4096;
/// Cap any single monotonic budget tick delta (e.g. after suspend/resume) cleanly.
const MAX_MONOTONIC_BUDGET_STEP_SECS: u64 = 10;
/// Minimum playback position delta (seconds) between periodic local watch-history saves.
const HISTORY_SAVE_DELTA_SECS: u64 = 15;

fn track_gain_from_milli(loudness_gain_milli: u16) -> f32 {
    (loudness_gain_milli.clamp(100, 1000) as f32) / 1000.0
}

fn effective_stream_gain(ducked: bool, duck: f32, track_gain: f32) -> f32 {
    if ducked {
        duck * track_gain
    } else {
        track_gain
    }
}

static NATIVE_YT_ACTIVE: AtomicBool = AtomicBool::new(false);
static NATIVE_YT_ACTIVE_GEN: AtomicU64 = AtomicU64::new(0);
static NATIVE_YT_VISIBLE: AtomicBool = AtomicBool::new(false);
static NATIVE_YT_STOP_REQUESTED_GEN: AtomicU64 = AtomicU64::new(0);
const STOP_REQUEST_UNSCOPED_SENTINEL: u64 = u64::MAX;
#[cfg(test)]
pub(crate) static NATIVE_YT_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn set_native_active(generation: u64) {
    NATIVE_YT_ACTIVE_GEN.store(generation, Ordering::Release);
    NATIVE_YT_ACTIVE.store(true, Ordering::Release);
}

fn clear_native_active() {
    NATIVE_YT_ACTIVE_GEN.store(0, Ordering::Release);
    NATIVE_YT_ACTIVE.store(false, Ordering::Release);
}

/// True when native GStreamer YouTube playback is active (playing or paused).
pub fn is_active() -> bool {
    NATIVE_YT_ACTIVE.load(Ordering::Acquire)
}

/// Generation of the currently active native GStreamer YouTube session, if any.
pub fn active_generation() -> Option<u64> {
    let active_gen = NATIVE_YT_ACTIVE_GEN.load(Ordering::Acquire);
    (active_gen != 0 && NATIVE_YT_ACTIVE.load(Ordering::Acquire)).then_some(active_gen)
}

/// True when native GStreamer YouTube video is actively visible on screen (blocks screensaver).
pub fn is_visible() -> bool {
    NATIVE_YT_VISIBLE.load(Ordering::Acquire)
}

/// Signal the active native YouTube supervisor to stop playback cleanly.
pub fn request_stop() {
    let active_gen = active_generation().unwrap_or(STOP_REQUEST_UNSCOPED_SENTINEL);
    NATIVE_YT_STOP_REQUESTED_GEN.store(active_gen, Ordering::Release);
}

/// Signal the currently active native YouTube generation to stop, if one is active.
/// Returns `false` and leaves any stop request cleared if no session is active.
pub fn request_stop_for_active() -> bool {
    let Some(active_gen) = active_generation() else {
        return false;
    };
    NATIVE_YT_STOP_REQUESTED_GEN.store(active_gen, Ordering::Release);
    true
}

/// Consume any pending stop request raised via `webview::request_close_youtube` shims.
pub fn take_stop_requested() -> bool {
    NATIVE_YT_STOP_REQUESTED_GEN.swap(0, Ordering::AcqRel) != 0
}

/// Consume any generation-scoped pending stop request raised by `request_stop_for_active`.
pub fn take_stop_requested_generation() -> Option<u64> {
    let target_gen = NATIVE_YT_STOP_REQUESTED_GEN.swap(0, Ordering::AcqRel);
    (target_gen != 0 && target_gen != STOP_REQUEST_UNSCOPED_SENTINEL).then_some(target_gen)
}

/// One per child process. Count bytes only after the mixer callback returns.
#[derive(Default)]
struct PcmDrain {
    state: Mutex<PcmProgress>,
    changed: std::sync::Condvar,
    #[cfg(test)]
    wait_started: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

#[derive(Default)]
struct PcmProgress {
    consumed: u64,
    closed: bool,
}

impl PcmDrain {
    fn consumed(&self, n: usize) {
        lock(&self.state).consumed += n as u64;
        self.changed.notify_one();
    }

    fn close(&self) {
        lock(&self.state).closed = true;
        self.changed.notify_one();
    }

    fn before_dispatch(&self, event: &YouTubePlayerEvent) {
        let YouTubePlayerEvent::Eos { pcm_bytes: target } = event else {
            return;
        };
        let (progress, _) = self.changed.wait_timeout_while(
            lock(&self.state),
            Duration::from_secs(1),
            |progress| {
                let pending = !progress.closed && target.is_none_or(|bytes| progress.consumed < bytes);
                #[cfg(test)]
                if pending && let Some(signal) = lock(&self.wait_started).take() {
                    let _ = signal.send(());
                }
                pending
            },
        ).unwrap();
        if let Some(target) = target.filter(|bytes| progress.consumed < *bytes) {
            log::warn!(event = "yt_pcm_drain_incomplete", expected = target, consumed = progress.consumed;
                "YouTube PCM pipe did not reach its EOS byte count");
        }
    }
}

/// Structured telemetry/lifecycle events emitted by `quack-video-player` on stdout as `@yt <json>`.
#[derive(Debug, Clone, PartialEq)]
pub enum YouTubePlayerEvent {
    Ready,
    Caps {
        width: u32,
        height: u32,
        fps_num: u32,
        fps_den: u32,
    },
    FirstFrame {
        width: u32,
        height: u32,
        latency_ms: i64,
    },
    Stats {
        frames: u64,
        fps: f64,
        seeking: bool,
    },
    SeekDone {
        position_secs: f64,
    },
    Position {
        position_secs: u64,
        duration_secs: u64,
    },
    State {
        state: String,
    },
    Eos { pcm_bytes: Option<u64> },
    Error {
        message: String,
    },
}

/// Parse one stdout line from `quack-video-player`. Lines not starting with `@yt ` are ignored.
pub fn parse_yt_event(line: &str) -> Option<YouTubePlayerEvent> {
    let payload = line.trim().strip_prefix("@yt ")?;
    let val: Value = serde_json::from_str(payload).ok()?;
    let ev = val.get("event")?.as_str()?;
    match ev {
        "ready" => Some(YouTubePlayerEvent::Ready),
        "caps" => Some(YouTubePlayerEvent::Caps {
            width: val.get("width").and_then(Value::as_u64).unwrap_or(0) as u32,
            height: val.get("height").and_then(Value::as_u64).unwrap_or(0) as u32,
            fps_num: val.get("fps_num").and_then(Value::as_u64).unwrap_or(0) as u32,
            fps_den: val
                .get("fps_den")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .max(1) as u32,
        }),
        "first_frame" => Some(YouTubePlayerEvent::FirstFrame {
            width: val.get("width").and_then(Value::as_u64).unwrap_or(0) as u32,
            height: val.get("height").and_then(Value::as_u64).unwrap_or(0) as u32,
            latency_ms: val.get("latency_ms").and_then(Value::as_i64).unwrap_or(0),
        }),
        "stats" => Some(YouTubePlayerEvent::Stats {
            frames: val.get("frames").and_then(Value::as_u64).unwrap_or(0),
            fps: val.get("fps").and_then(Value::as_f64).unwrap_or(0.0),
            seeking: val.get("seeking").and_then(Value::as_bool).unwrap_or(false),
        }),
        "seek_done" => Some(YouTubePlayerEvent::SeekDone {
            position_secs: val
                .get("position")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or(0.0),
        }),
        "position" => Some(YouTubePlayerEvent::Position {
            position_secs: val.get("position").and_then(Value::as_u64).unwrap_or(0),
            duration_secs: val.get("duration").and_then(Value::as_u64).unwrap_or(0),
        }),
        "state" => val
            .get("state")
            .and_then(Value::as_str)
            .map(|s| YouTubePlayerEvent::State {
                state: s.to_string(),
            }),
        "eos" => Some(YouTubePlayerEvent::Eos { pcm_bytes: val["pcm_bytes"].as_u64() }),
        "error" => Some(YouTubePlayerEvent::Error {
            message: val
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error")
                .to_string(),
        }),
        _ => None,
    }
}

/// Live telemetry snapshot exposed for diagnostics and QA verification.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct YouTubePlayerStats {
    pub frames: u64,
    pub fps: f64,
    pub width: u32,
    pub height: u32,
    pub first_frame_latency_ms: Option<i64>,
    pub last_error: Option<String>,
    pub stall_count: u64,
}

/// Deterministic 1 Hz video frame-progression watchdog for active unpaused playback.
///
/// Exempts genuine pause, pre-first-frame startup, and explicitly measured seeking.
/// Flags a stall once three consecutive active samples fail to advance frames (`delta <= 1`
/// or `fps < 2.0`), catching sequences like `218 -> 218 -> 218 -> 219 -> 219 -> 226`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlaybackFrameWatchdog {
    last_frames: Option<u64>,
    stalled_ticks: u32,
    stall_reported: bool,
    stall_count: u64,
}

impl PlaybackFrameWatchdog {
    pub const STALL_TICKS_THRESHOLD: u32 = 3;
    pub const MIN_ACTIVE_FPS: f64 = 2.0;

    pub fn reset(&mut self) {
        self.last_frames = None;
        self.stalled_ticks = 0;
        self.stall_reported = false;
    }

    pub fn on_seek_done(&mut self) {
        self.stalled_ticks = 0;
        self.stall_reported = false;
    }

    /// Record one periodic stats sample; returns `true` on the tick a new stall is declared.
    pub fn observe(
        &mut self,
        frames: u64,
        fps: f64,
        had_first_frame: bool,
        paused: bool,
        seeking: bool,
    ) -> bool {
        let prev = self.last_frames.replace(frames);
        if !had_first_frame || paused || seeking {
            self.stalled_ticks = 0;
            self.stall_reported = false;
            return false;
        }
        let Some(prev_frames) = prev else {
            return false;
        };
        let delta = frames.saturating_sub(prev_frames);
        let healthy = delta >= 2 && fps.is_finite() && fps >= Self::MIN_ACTIVE_FPS;
        if healthy {
            self.stalled_ticks = 0;
            self.stall_reported = false;
            return false;
        }
        self.stalled_ticks = self.stalled_ticks.saturating_add(1);
        if self.stalled_ticks >= Self::STALL_TICKS_THRESHOLD && !self.stall_reported {
            self.stall_reported = true;
            self.stall_count = self.stall_count.saturating_add(1);
            return true;
        }
        false
    }

    pub fn stall_count(&self) -> u64 {
        self.stall_count
    }

    pub fn stalled_ticks(&self) -> u32 {
        self.stalled_ticks
    }
}

struct ChildProcess {
    child: Child,
    commands: SyncSender<String>,
    seq: u64,
}

struct GainTarget {
    stream: std::sync::Weak<Stream>,
    track_gain: f32,
}

struct RecoveryJob {
    generation: u64,
    video_id: String,
    active_client: Option<String>,
    resume_pos_secs: u64,
    expected_revs: (u64, u64),
    attempt: usize,
}

struct InnerState {
    child: Option<ChildProcess>,
    child_cli_audio_only: bool,
    spawning: bool,
    reaping: Option<std::thread::JoinHandle<()>>,
    audio_stream: Option<Arc<Stream>>,
    active_video_id: Option<String>,
    active_channel_id: Option<String>,
    active_client: Option<String>,
    active_streams: Option<ResolvedYouTubeStreams>,
    active_launch_revision: Option<u64>,
    active_stop_revision: Option<u64>,
    eos_revisions: Option<(u64, u64)>,
    applied_control_rev: Option<u64>,
    applied_seek_rev: Option<u64>,
    audio_only: bool,
    paused: bool,
    track_gain: f32,
    had_first_frame: bool,
    recovering: bool,
    recovery_attempts: VecDeque<Instant>,
    prewarmed_video_id: Option<String>,
    skipped_sponsor_segments: HashSet<(String, u64, u64)>,
    stats: YouTubePlayerStats,
    frame_watchdog: PlaybackFrameWatchdog,
    last_audio_drop_log: Option<Instant>,
    seek_hold: Option<(u64, Instant)>,
    audio_seek_fence_until: Option<Instant>,
    requested_start_pos_secs: u64,
    last_reported_pos_secs: Option<u64>,
    last_duration_secs: u64,
    last_budget_tick: Option<Instant>,
    last_history_save_pos: u64,
    seek_allow_pos_release: bool,
    seek_min_fence_until: Option<Instant>,
}

impl InnerState {
    fn owns_revisions(&self, expected_launch_rev: u64, expected_stop_rev: u64) -> bool {
        self.active_launch_revision == Some(expected_launch_rev)
            && self.active_stop_revision == Some(expected_stop_rev)
    }
}

struct Inner {
    dir: PathBuf,
    youtube: Arc<YouTubeService>,
    youtube_policy: Mutex<Option<Arc<YouTubePolicyStore>>>,
    youtube_history: Mutex<Option<Arc<YouTubeHistoryStore>>>,
    audio: Mutex<Option<Player>>,
    tokio_rt: tokio::runtime::Handle,
    duck: f32,
    ducked: AtomicBool,
    gain_stream: Mutex<GainTarget>,
    ui_wake: Arc<dyn Fn() + Send + Sync>,
    generation: AtomicU64,
    next_child_seq: AtomicU64,
    /// Outer lifecycle mutex serializing helper spawn + pending reaper drains.
    /// Strict lock order: `spawn_mu` -> `state` -> `YouTubeService::playback`.
    spawn_mu: Mutex<()>,
    state: Mutex<InnerState>,
    #[cfg(test)]
    video_player_bin_override: Mutex<Option<PathBuf>>,
    #[cfg(test)]
    spawn_before_install_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    launch_before_send_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    eos_before_tick_hook: Mutex<Option<Box<dyn FnMut(u8) + Send>>>,
    #[cfg(test)]
    eos_after_tick_hook: Mutex<Option<Box<dyn FnMut(u8) + Send>>>,
    #[cfg(test)]
    eos_after_advance_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    event_before_playback_lock_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    event_in_playback_lock_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    stop_before_bump_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    test_sponsor_segments: Mutex<Vec<(String, u64, u64)>>,
}

struct SpawningReset<'a>(&'a Inner);

impl Drop for SpawningReset<'_> {
    fn drop(&mut self) {
        lock(&self.0.state).spawning = false;
    }
}

/// Thread-safe supervisor for native GStreamer YouTube playback.
#[derive(Clone)]
pub struct YouTubePlayer(Arc<Inner>);

impl YouTubePlayer {
    pub fn new(
        dir: PathBuf,
        youtube: Arc<YouTubeService>,
        audio: Option<Player>,
        tokio_rt: tokio::runtime::Handle,
        duck: f32,
        ui_wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let _ = fs::create_dir_all(&dir);
        Self(Arc::new(Inner {
            dir,
            youtube,
            youtube_policy: Mutex::new(None),
            youtube_history: Mutex::new(None),
            audio: Mutex::new(audio),
            tokio_rt,
            duck,
            ducked: AtomicBool::new(false),
            gain_stream: Mutex::new(GainTarget {
                stream: std::sync::Weak::new(),
                track_gain: 1.0,
            }),
            ui_wake,
            generation: AtomicU64::new(0),
            next_child_seq: AtomicU64::new(1),
            spawn_mu: Mutex::new(()),
            state: Mutex::new(InnerState {
                child: None,
                child_cli_audio_only: false,
                spawning: false,
                reaping: None,
                audio_stream: None,
                active_video_id: None,
                active_channel_id: None,
                active_client: None,
                active_streams: None,
                active_launch_revision: None,
                active_stop_revision: None,
                eos_revisions: None,
                applied_control_rev: None,
                applied_seek_rev: None,
                audio_only: false,
                paused: false,
                track_gain: 1.0,
                had_first_frame: false,
                recovering: false,
                recovery_attempts: VecDeque::new(),
                prewarmed_video_id: None,
                skipped_sponsor_segments: HashSet::new(),
                stats: YouTubePlayerStats::default(),
                frame_watchdog: PlaybackFrameWatchdog::default(),
                last_audio_drop_log: None,
                seek_hold: None,
                audio_seek_fence_until: None,
                requested_start_pos_secs: 0,
                last_reported_pos_secs: None,
                last_duration_secs: 0,
                last_budget_tick: None,
                last_history_save_pos: 0,
                seek_allow_pos_release: false,
                seek_min_fence_until: None,
            }),
            #[cfg(test)]
            video_player_bin_override: Mutex::new(None),
            #[cfg(test)]
            spawn_before_install_hook: Mutex::new(None),
            #[cfg(test)]
            launch_before_send_hook: Mutex::new(None),
            #[cfg(test)]
            eos_before_tick_hook: Mutex::new(None),
            #[cfg(test)]
            eos_after_tick_hook: Mutex::new(None),
            #[cfg(test)]
            eos_after_advance_hook: Mutex::new(None),
            #[cfg(test)]
            event_before_playback_lock_hook: Mutex::new(None),
            #[cfg(test)]
            event_in_playback_lock_hook: Mutex::new(None),
            #[cfg(test)]
            stop_before_bump_hook: Mutex::new(None),
            #[cfg(test)]
            test_sponsor_segments: Mutex::new(Vec::new()),
        }))
    }

    #[cfg(test)]
    pub(crate) fn set_stop_before_bump_hook_for_test(
        &self,
        hook: impl FnOnce() + Send + 'static,
    ) {
        *self.0.stop_before_bump_hook.lock().unwrap() = Some(Box::new(hook));
    }

    /// Attach the Kids/Calm policy store and local watch-history store for monotonic budget
    /// enforcement and resume persistence.
    pub fn with_policy_and_history(
        self,
        policy: Arc<YouTubePolicyStore>,
        history: Arc<YouTubeHistoryStore>,
    ) -> Self {
        *lock(&self.0.youtube_policy) = Some(policy);
        *lock(&self.0.youtube_history) = Some(history);
        self
    }

    /// Returns `true` once the active playback session for `video_id` has rendered its first frame
    /// (or started audio-only playback) so external receivers like YouTube Lounge can transition
    /// from Buffering (`3`) to Playing (`1`) without leaking a prior video's first-frame latch.
    pub fn has_first_frame(&self, video_id: Option<&str>) -> bool {
        let Some(video_id) = video_id else {
            return false;
        };
        let st = lock(&self.0.state);
        st.active_video_id.as_deref() == Some(video_id)
            && (st.had_first_frame || (st.audio_only && st.last_reported_pos_secs.is_some()))
    }

    /// QA helper: activate a synthetic video playback session and return its generation.
    #[cfg(feature = "qa")]
    pub fn qa_activate_video(&self, video_id: &str, audio_only: bool) -> u64 {
        let mut st = lock(&self.0.state);
        let generation = self.0.generation.fetch_add(1, Ordering::AcqRel) + 1;
        st.active_video_id = Some(video_id.to_string());
        st.active_launch_revision = None;
        st.active_stop_revision = None;
        st.paused = false;
        st.audio_only = audio_only;
        st.had_first_frame = false;
        st.last_reported_pos_secs = None;
        st.audio_stream = None;
        st.audio_seek_fence_until = None;
        generation
    }

    /// QA helper: inject a parsed `quack-video-player` event for `generation`.
    #[cfg(feature = "qa")]
    pub fn qa_inject_event(&self, generation: u64, event: YouTubePlayerEvent) {
        self.on_event_for_child(event, generation, None, None, None);
    }

    /// QA helper: inject raw 48 kHz stereo PCM bytes for `generation`.
    #[cfg(feature = "qa")]
    pub fn qa_inject_pcm(&self, generation: u64, data: &[u8]) {
        self.on_pcm_for_child(generation, None, data);
    }

    /// QA helper: whether `YouTubePlayer` currently holds an active MixBus audio stream.
    #[cfg(feature = "qa")]
    pub fn qa_has_audio_stream(&self) -> bool {
        lock(&self.0.state).audio_stream.is_some()
    }

    fn build_history_entry_from_pb(
        st: &InnerState,
        pb: &quack_agent::youtube::YouTubePlaybackState,
        pos_override: Option<u64>,
        dur_override: Option<u64>,
    ) -> Option<YouTubeHistoryEntry> {
        let video_id = st.active_video_id.clone()?;
        let position_secs = pos_override
            .or(st.last_reported_pos_secs)
            .unwrap_or(pb.position_secs);
        let duration_secs = dur_override
            .filter(|&d| d > 0)
            .or((st.last_duration_secs > 0).then_some(st.last_duration_secs))
            .unwrap_or(pb.duration_secs);
        let title = pb
            .title
            .clone()
            .or_else(|| st.active_streams.as_ref().and_then(|s| s.title.clone()))
            .unwrap_or_default();
        let channel = pb.channel.clone().unwrap_or_default();
        let channel_id = st
            .active_channel_id
            .clone()
            .or_else(|| st.active_streams.as_ref().and_then(|s| s.channel_id.clone()));
        Some(YouTubeHistoryEntry {
            video_id,
            title,
            channel,
            channel_id,
            position_secs,
            duration_secs,
            audio_only: st.audio_only,
            updated_at_epoch: 0,
        })
    }

    fn build_history_snapshot_locked(
        &self,
        st: &InnerState,
        pos_override: Option<u64>,
        dur_override: Option<u64>,
    ) -> Option<YouTubeHistoryEntry> {
        if st.active_video_id.is_none() {
            return None;
        }
        self.0.youtube.with_playback_locked(|pb, _, _| {
            Self::build_history_entry_from_pb(st, pb, pos_override, dur_override)
        })
    }

    fn save_history_entry(&self, entry: Option<YouTubeHistoryEntry>) {
        if let (Some(entry), Some(history)) = (entry, lock(&self.0.youtube_history).clone()) {
            history.record_position(entry);
        }
    }

    /// Attach or update the shared `audio::Player` once the audio subsystem is bound.
    pub fn set_audio_player(&self, player: Player) {
        let mut slot = lock(&self.0.audio);
        if slot.is_none() {
            *slot = Some(player);
        }
    }

    /// UNIX socket path bound by `quack-video-player`'s `unixfdsink`.
    pub fn video_sock(&self) -> PathBuf {
        self.0.dir.join("youtube-video.sock")
    }

    /// True if `quack-video-player` executable can be located on this host.
    pub fn binary_available(&self) -> bool {
        find_video_player_bin().is_some()
    }

    pub fn stats(&self) -> YouTubePlayerStats {
        lock(&self.0.state).stats.clone()
    }

    /// Duck or restore YouTube audio output (e.g., while microphone wake/listening is active).
    pub fn set_duck(&self, on: bool) {
        if self.0.ducked.swap(on, Ordering::AcqRel) != on {
            let gt = lock(&self.0.gain_stream);
            let ducked = self.0.ducked.load(Ordering::Acquire);
            if let Some(stream) = gt.stream.upgrade() {
                stream.set_gain(effective_stream_gain(ducked, self.0.duck, gt.track_gain));
            }
        }
    }

    fn apply_track_gain_locked(&self, st: &mut InnerState, track_gain: f32) {
        st.track_gain = track_gain;
        let mut gt = lock(&self.0.gain_stream);
        gt.track_gain = track_gain;
        let ducked = self.0.ducked.load(Ordering::Acquire);
        let eff = effective_stream_gain(ducked, self.0.duck, track_gain);
        if let Some(stream) = st.audio_stream.as_ref() {
            stream.set_gain(eff);
        } else if let Some(stream) = gt.stream.upgrade() {
            stream.set_gain(eff);
        }
    }

    fn revs_still_owned(&self, video_id: &str, expected_revs: (u64, u64)) -> bool {
        self.0
            .youtube
            .matches_playback_revisions(Some(video_id), expected_revs.0, expected_revs.1)
    }

    fn commit_play_locked(
        &self,
        st: &mut InnerState,
        video_id: &str,
        audio_only: bool,
        expected_revs: (u64, u64),
    ) -> Option<u64> {
        self.commit_play_locked_with_on_commit(st, video_id, audio_only, expected_revs, || ())
    }

    fn commit_play_locked_with_on_commit(
        &self,
        st: &mut InnerState,
        video_id: &str,
        audio_only: bool,
        expected_revs: (u64, u64),
        on_commit: impl FnOnce(),
    ) -> Option<u64> {
        let (launch_rev, stop_rev) = expected_revs;
        self.0.youtube.clear_eos_countdown_and_run_with_state_if_revisions(
            Some(video_id),
            launch_rev,
            stop_rev,
            |pb| {
                let generation = self.0.generation.fetch_add(1, Ordering::AcqRel) + 1;
                st.active_video_id = Some(video_id.to_owned());
                st.active_channel_id = None;
                st.active_client = None;
                st.active_streams = None;
                st.active_launch_revision = Some(launch_rev);
                st.active_stop_revision = Some(stop_rev);
                st.eos_revisions = None;
                st.applied_control_rev = None;
                st.applied_seek_rev = None;
                st.audio_only = audio_only || pb.audio_only;
                st.paused = pb.status == YouTubeStatus::Paused;
                st.had_first_frame = false;
                st.recovering = false;
                st.prewarmed_video_id = None;
                st.skipped_sponsor_segments.clear();
                st.stats = YouTubePlayerStats::default();
                st.frame_watchdog = PlaybackFrameWatchdog::default();
                st.seek_hold = None;
                st.audio_seek_fence_until = None;
                st.requested_start_pos_secs = pb.position_secs;
                st.last_reported_pos_secs = None;
                st.last_duration_secs = pb.duration_secs;
                st.last_budget_tick = (!st.paused).then(Instant::now);
                st.last_history_save_pos = pb.position_secs;
                st.seek_allow_pos_release = false;
                st.seek_min_fence_until = None;
                if let Some(stream) = st.audio_stream.take() {
                    stream.abort();
                }
                self.apply_track_gain_locked(st, 1.0);
                self.schedule_reap_locked(st);
                set_native_active(generation);
                NATIVE_YT_VISIBLE.store(false, Ordering::Release);
                on_commit();
                generation
            },
        )
    }

    #[cfg(test)]
    pub(crate) fn activate_for_test(&self, video_id: &str, launch_rev: u64, stop_rev: u64) -> bool {
        let mut st = lock(&self.0.state);
        self.commit_play_locked(&mut st, video_id, false, (launch_rev, stop_rev))
            .is_some()
    }

    #[cfg(test)]
    pub(crate) fn is_paused_for_test(&self) -> bool {
        lock(&self.0.state).paused
    }

    #[cfg(test)]
    pub(crate) fn active_generation_for_test(&self) -> u64 {
        self.0.generation.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn inject_helper_state_for_test(&self, state: &str) {
        let (generation, child_seq, active_vid, active_revs) = {
            let st = lock(&self.0.state);
            (
                self.0.generation.load(Ordering::Acquire),
                st.child.as_ref().map(|c| c.seq),
                st.active_video_id.clone(),
                st.active_launch_revision.zip(st.active_stop_revision),
            )
        };
        self.on_event_for_child(
            YouTubePlayerEvent::State {
                state: state.to_string(),
            },
            generation,
            child_seq,
            active_vid.as_deref(),
            active_revs,
        );
    }

    #[cfg(test)]
    pub(crate) fn install_mock_child_for_test(
        &self,
    ) -> std::sync::mpsc::Receiver<String> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<String>(16);
        let child_seq = self.0.next_child_seq.fetch_add(1, Ordering::Relaxed);
        let child = std::process::Command::new("sleep")
            .arg("60")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleep mock helper");
        let mut st = lock(&self.0.state);
        self.schedule_reap_locked(&mut st);
        st.child = Some(ChildProcess {
            child,
            commands: tx,
            seq: child_seq,
        });
        rx
    }

    fn spawn_play_tasks(
        &self,
        generation: u64,
        video_id: String,
        start_pos_secs: u64,
        audio_only: bool,
        expected_revs: (u64, u64),
    ) {
        let up_next_this = self.clone();
        let up_next_vid = video_id.clone();
        self.0.tokio_rt.spawn(async move {
            let up_next = up_next_this.0.youtube.fetch_up_next(&up_next_vid).await;
            if up_next_this.0.generation.load(Ordering::Acquire) == generation
                && up_next_this.0.youtube.set_up_next_if_revisions(
                    Some(&up_next_vid),
                    expected_revs.0,
                    expected_revs.1,
                    up_next,
                )
            {
                (up_next_this.0.ui_wake)();
            }
        });

        let this = self.clone();
        self.0.tokio_rt.spawn(async move {
            let resolved = this.0.youtube.resolve_media_streams(&video_id).await;
            if this.0.generation.load(Ordering::Acquire) != generation
                || !this.revs_still_owned(&video_id, expected_revs)
            {
                return;
            }
            match resolved {
                Ok(streams) => {
                    if !this.0.youtube.update_playback_progress_if_revisions(
                        Some(&video_id),
                        expected_revs.0,
                        expected_revs.1,
                        None,
                        streams.duration_secs,
                        None,
                        streams.title.as_deref(),
                    ) {
                        return;
                    }
                    let _ = audio_only;
                    let effective_audio_only = {
                        let st = lock(&this.0.state);
                        if this.0.generation.load(Ordering::Acquire) != generation
                            || st.active_video_id.as_deref() != Some(video_id.as_str())
                        {
                            return;
                        }
                        st.audio_only
                    };
                    if let Err(err) = this.launch_streams(
                        generation,
                        &video_id,
                        &streams,
                        start_pos_secs,
                        effective_audio_only,
                        expected_revs,
                    ) {
                        log::warn!(
                            event = "youtube_player_start_failed",
                            video_id = video_id.as_str();
                            "quack-video-player launch failed: {err}"
                        );
                        this.record_error_with_revs(generation, &video_id, &err, expected_revs);
                    }
                }
                Err(err) => {
                    log::warn!(
                        event = "youtube_stream_resolve_failed",
                        video_id = video_id.as_str();
                        "YouTube stream resolution failed: {err}"
                    );
                    this.record_error_with_revs(generation, &video_id, &err, expected_revs);
                }
            }
        });
    }

    /// Resolve streams for `video_id` asynchronously ONLY when service state currently owns
    /// `video_id`, pinning `play_for_revisions` to the observed `(launch_revision, stop_revision)`.
    pub fn play(&self, video_id: impl Into<String>, start_pos_secs: u64, audio_only: bool) {
        let video_id = video_id.into();
        let Some((launch_rev, stop_rev)) = self
            .0
            .youtube
            .clear_eos_countdown_for_video_and_revisions(&video_id)
        else {
            return;
        };
        let _ = self.play_for_revisions(video_id, start_pos_secs, audio_only, launch_rev, stop_rev);
    }

    /// Resolve streams and launch `quack-video-player` ONLY while service ownership matches
    /// `(launch_rev, stop_rev)` for `video_id`, invoking `on_commit` under `state -> playback`.
    pub fn play_for_revisions_with_on_commit(
        &self,
        video_id: impl Into<String>,
        start_pos_secs: u64,
        audio_only: bool,
        launch_rev: u64,
        stop_rev: u64,
        on_commit: impl FnOnce(),
    ) -> bool {
        let video_id = video_id.into();
        let expected_revs = (launch_rev, stop_rev);
        let Some((generation, effective_audio_only)) = ({
            let mut st = lock(&self.0.state);
            self.commit_play_locked_with_on_commit(
                &mut st,
                &video_id,
                audio_only,
                expected_revs,
                on_commit,
            )
            .map(|generation| (generation, st.audio_only))
        }) else {
            return false;
        };
        (self.0.ui_wake)();
        self.spawn_play_tasks(
            generation,
            video_id,
            start_pos_secs,
            effective_audio_only,
            expected_revs,
        );
        true
    }

    /// Resolve streams and launch `quack-video-player` ONLY while service ownership matches
    /// `(launch_rev, stop_rev)` for `video_id`.
    pub fn play_for_revisions(
        &self,
        video_id: impl Into<String>,
        start_pos_secs: u64,
        audio_only: bool,
        launch_rev: u64,
        stop_rev: u64,
    ) -> bool {
        self.play_for_revisions_with_on_commit(
            video_id,
            start_pos_secs,
            audio_only,
            launch_rev,
            stop_rev,
            || (),
        )
    }

    fn schedule_reap_locked(&self, st: &mut InnerState) {
        if let Some(child) = st.child.take() {
            st.child_cli_audio_only = false;
            st.reaping = Some(reap_child_async(
                st.reaping.take(),
                child,
                self.video_sock(),
                Some(Arc::downgrade(&self.0)),
                true,
            ));
        }
    }

    fn child_matches_locked(
        &self,
        st: &InnerState,
        generation: u64,
        child_seq: Option<u64>,
    ) -> bool {
        self.0.generation.load(Ordering::Acquire) == generation
            && child_seq.is_none_or(|seq| st.child.as_ref().is_some_and(|c| c.seq == seq))
    }

    fn update_progress_for_session_locked(
        &self,
        vid: &str,
        revs: Option<(u64, u64)>,
        position_secs: Option<u64>,
        duration_secs: Option<u64>,
        status: Option<YouTubeStatus>,
        title: Option<&str>,
    ) -> bool {
        match revs {
            Some((launch_rev, stop_rev)) => self.0.youtube.update_playback_progress_if_revisions(
                Some(vid),
                launch_rev,
                stop_rev,
                position_secs,
                duration_secs,
                status,
                title,
            ),
            None => {
                self.0.youtube.update_playback_progress(
                    Some(vid),
                    position_secs,
                    duration_secs,
                    status,
                    title,
                );
                true
            }
        }
    }

    fn reset_player_session_state_locked(
        &self,
        st: &mut InnerState,
        error: Option<String>,
        abort_audio: bool,
        clear_flags: bool,
    ) {
        if let Some(err) = error {
            st.stats.last_error = Some(err);
        }
        if let Some(stream) = st.audio_stream.take() {
            if abort_audio {
                stream.abort();
            } else {
                stream.finish();
            }
        }
        st.paused = false;
        st.had_first_frame = false;
        st.recovering = false;
        st.prewarmed_video_id = None;
        st.skipped_sponsor_segments.clear();
        st.seek_hold = None;
        st.audio_seek_fence_until = None;
        st.last_reported_pos_secs = None;
        st.last_duration_secs = 0;
        st.last_budget_tick = None;
        st.last_history_save_pos = 0;
        st.seek_allow_pos_release = false;
        st.seek_min_fence_until = None;
        st.active_video_id = None;
        st.active_channel_id = None;
        st.active_client = None;
        st.active_streams = None;
        st.active_launch_revision = None;
        st.active_stop_revision = None;
        st.eos_revisions = None;
        st.applied_control_rev = None;
        st.applied_seek_rev = None;
        self.apply_track_gain_locked(st, 1.0);
        if clear_flags {
            clear_native_active();
            NATIVE_YT_VISIBLE.store(false, Ordering::Release);
        }
    }

    fn clear_active_session_locked(
        &self,
        st: &mut InnerState,
        error: Option<String>,
        fallback_vid: Option<&str>,
        fallback_revs: Option<(u64, u64)>,
        abort_audio: bool,
        only_if_owned: bool,
    ) -> bool {
        let vid = st.active_video_id.clone();
        let revs = st
            .active_launch_revision
            .zip(st.active_stop_revision)
            .or(fallback_revs);
        if let Some(vid) = vid {
            if let Some((launch_rev, stop_rev)) = revs {
                return self.0.youtube.update_playback_progress_and_run_if_revisions(
                    Some(&vid),
                    launch_rev,
                    stop_rev,
                    None,
                    None,
                    Some(YouTubeStatus::Idle),
                    None,
                    |owned, pb| {
                        if owned
                            || (!only_if_owned
                                && pb.eos_countdown_secs.is_none()
                                && matches!(pb.status, YouTubeStatus::Idle | YouTubeStatus::Browsing))
                        {
                            self.reset_player_session_state_locked(st, error, abort_audio, true);
                            true
                        } else {
                            false
                        }
                    },
                );
            }
            self.0.youtube.update_playback_progress(
                Some(&vid),
                None,
                None,
                Some(YouTubeStatus::Idle),
                None,
            );
            self.reset_player_session_state_locked(st, error, abort_audio, true);
            return true;
        }
        self.0.youtube.with_playback_locked(|pb, cur_launch, cur_stop| {
            let revs_match = fallback_vid.is_some_and(|v| {
                fallback_revs.is_some_and(|(l, s)| {
                    l == cur_launch && s == cur_stop && pb.video_id.as_deref() == Some(v)
                })
            });
            let service_idle = !only_if_owned
                && matches!(pb.status, YouTubeStatus::Idle | YouTubeStatus::Browsing);
            let owned_idle = pb.eos_countdown_secs.is_none() && (revs_match || service_idle);
            if owned_idle {
                self.reset_player_session_state_locked(st, error, abort_audio, true);
                true
            } else {
                false
            }
        })
    }

    #[cfg(test)]
    fn record_error(&self, generation: u64, video_id: &str, err: &str) {
        let launch_rev = self.0.youtube.launch_revision();
        let stop_rev = self.0.youtube.stop_revision();
        self.record_error_with_revs(generation, video_id, err, (launch_rev, stop_rev));
    }

    fn record_error_with_revs(
        &self,
        generation: u64,
        video_id: &str,
        err: &str,
        expected_revs: (u64, u64),
    ) {
        if self.0.generation.load(Ordering::Acquire) != generation {
            return;
        }
        let should_wake = {
            let mut st = lock(&self.0.state);
            if self.0.generation.load(Ordering::Acquire) != generation {
                return;
            }
            self.clear_active_session_locked(
                &mut st,
                Some(err.to_string()),
                Some(video_id),
                Some(expected_revs),
                true,
                true,
            )
        };
        if should_wake {
            (self.0.ui_wake)();
        }
    }

    fn launch_streams(
        &self,
        generation: u64,
        video_id: &str,
        streams: &ResolvedYouTubeStreams,
        start_pos_secs: u64,
        audio_only: bool,
        expected_revs: (u64, u64),
    ) -> Result<(), String> {
        if self.0.generation.load(Ordering::Acquire) != generation
            || !self.revs_still_owned(video_id, expected_revs)
        {
            return Ok(());
        }
        self.ensure_child_running(generation, video_id, audio_only, expected_revs)?;
        #[cfg(test)]
        {
            let hook = self.0.launch_before_send_hook.lock().unwrap().take();
            if let Some(cb) = hook {
                cb();
            }
        }
        let mut st = lock(&self.0.state);
        if self.0.generation.load(Ordering::Acquire) != generation
            || st.active_video_id.as_deref() != Some(video_id)
        {
            return Ok(());
        }
        let mut effective_audio_only = st.audio_only;
        if !effective_audio_only && st.child_cli_audio_only {
            drop(st);
            self.ensure_child_running(generation, video_id, false, expected_revs)?;
            st = lock(&self.0.state);
            if self.0.generation.load(Ordering::Acquire) != generation
                || st.active_video_id.as_deref() != Some(video_id)
            {
                return Ok(());
            }
            effective_audio_only = st.audio_only;
        }
        let position = st.seek_hold.map_or(start_pos_secs, |(target, _)| target);
        let mut cmd = build_load_command_line(streams, position, effective_audio_only);
        if st.paused {
            cmd.push_str("pause\n");
        }
        let send_result = self.0.youtube.run_if_revisions(
            Some(video_id),
            expected_revs.0,
            expected_revs.1,
            || {
                let Some(child) = st.child.as_ref() else {
                    return Err("quack-video-player exited unexpectedly");
                };
                if child.commands.try_send(cmd).is_err() {
                    return Err("quack-video-player command queue unavailable");
                }
                st.active_client = streams.client_name.clone();
                st.active_channel_id = streams.channel_id.clone();
                if let Some(d) = streams.duration_secs
                    && d > 0
                {
                    st.last_duration_secs = d;
                }
                st.active_streams = Some(streams.clone());
                let track_gain = track_gain_from_milli(streams.loudness_gain_milli);
                self.apply_track_gain_locked(&mut st, track_gain);
                NATIVE_YT_VISIBLE.store(!effective_audio_only, Ordering::Release);
                Ok(())
            },
        );
        match send_result {
            None => return Ok(()),
            Some(Err("quack-video-player command queue unavailable")) => {
                self.schedule_reap_locked(&mut st);
                return Err("quack-video-player command queue unavailable".into());
            }
            Some(Err(msg)) => return Err(msg.into()),
            Some(Ok(())) => {}
        }
        drop(st);
        let duration_secs = streams
            .duration_secs
            .unwrap_or_else(|| self.0.youtube.playback_state().duration_secs);
        {
            let _rt_guard = self.0.tokio_rt.enter();
            self.0.youtube.spawn_background_enrichment(
                video_id.to_owned(),
                duration_secs,
                streams.short_description.clone(),
                streams.caption_tracks.clone(),
            );
        }
        (self.0.ui_wake)();
        Ok(())
    }

    /// Toggle YouTube audio-only (`vid=no`) mode mid-stream, reloading the active stream at the
    /// current playback position so video HTTP download & decoding cleanly stop or resume.
    pub fn set_audio_only(&self, enabled: bool) {
        if !enabled
            && let Some(policy) = lock(&self.0.youtube_policy).clone()
            && policy.is_kids_mode_active()
        {
            let active_ch = lock(&self.0.state)
                .active_channel_id
                .clone()
                .or_else(|| self.0.youtube.playback_state().channel_id);
            let blocked = policy.blocked_reason(false, false).or_else(|| {
                (!policy.is_channel_allowed(active_ch.as_deref()))
                    .then(|| "channel_not_allowlisted".to_string())
            });
            if let Some(reason) = blocked {
                log::info!(
                    event = "yt_audio_only_video_blocked",
                    reason = reason.as_str();
                    "blocked restoring youtube video due to kids policy"
                );
                if reason == "bedtime" || reason == "channel_not_allowlisted" {
                    self.stop();
                    let _ = self.0.youtube.stop();
                } else if !self.0.youtube.playback_state().audio_only {
                    let _ = self.0.youtube.set_audio_only(true);
                }
                (self.0.ui_wake)();
                return;
            }
        }
        let mut async_reload: Option<(
            u64,
            String,
            u64,
            Option<ResolvedYouTubeStreams>,
            Option<(u64, u64)>,
        )> = None;
        let mut wake_ui = false;
        {
            let mut st = lock(&self.0.state);
            if st.audio_only == enabled {
                return;
            }
            let Some(vid) = st.active_video_id.clone() else {
                st.audio_only = enabled;
                return;
            };
            st.audio_only = enabled;
            if enabled {
                NATIVE_YT_VISIBLE.store(false, Ordering::Release);
            }
            let resume_pos_secs = st.seek_hold.map_or_else(
                || {
                    st.last_reported_pos_secs
                        .unwrap_or_else(|| self.0.youtube.playback_state().position_secs)
                },
                |(target, _)| target,
            );
            let generation = self.0.generation.load(Ordering::Acquire);
            let revs = st.active_launch_revision.zip(st.active_stop_revision);
            if st.recovering {
                // Mid-stream recovery is already resolving streams and will honor updated `st.audio_only`.
                wake_ui = true;
            } else if !enabled && st.child.is_some() && st.child_cli_audio_only {
                if let Some(stream) = st.audio_stream.take() {
                    stream.abort();
                }
                self.schedule_reap_locked(&mut st);
                async_reload = Some((
                    generation,
                    vid,
                    resume_pos_secs,
                    st.active_streams.clone(),
                    revs,
                ));
                wake_ui = true;
            } else if let (Some(streams), Some(_)) = (st.active_streams.clone(), st.child.as_ref()) {
                if let Some(stream) = st.audio_stream.take() {
                    stream.abort();
                }
                let mut cmd = build_load_command_line(&streams, resume_pos_secs, enabled);
                if st.paused {
                    cmd.push_str("pause\n");
                }
                let send_outcome = if let Some((l, s)) = revs {
                    self.0.youtube.run_if_revisions(Some(&vid), l, s, || {
                        st.child
                            .as_ref()
                            .is_some_and(|child| child.commands.try_send(cmd).is_ok())
                    })
                } else {
                    Some(
                        st.child
                            .as_ref()
                            .is_some_and(|child| child.commands.try_send(cmd).is_ok()),
                    )
                };
                match send_outcome {
                    Some(true) => {
                        NATIVE_YT_VISIBLE.store(!enabled, Ordering::Release);
                        wake_ui = true;
                    }
                    Some(false) => {
                        self.schedule_reap_locked(&mut st);
                        async_reload = Some((generation, vid, resume_pos_secs, Some(streams), revs));
                        wake_ui = true;
                    }
                    None => {}
                }
            } else if st.child.is_some() {
                if let Some(stream) = st.audio_stream.take() {
                    stream.abort();
                }
                async_reload = Some((generation, vid, resume_pos_secs, None, revs));
                wake_ui = true;
            } else {
                // Initial launch still resolving or spawning; `launch_streams` will honor `st.audio_only`.
                wake_ui = true;
            }
        }
        if self.0.youtube.playback_state().audio_only != enabled {
            let _ = self.0.youtube.set_audio_only(enabled);
        }
        log::info!(
            event = "yt_audio_only_toggle",
            audio_only = enabled;
            "switched youtube audio-only mode"
        );
        if let Some((generation, vid, resume_pos_secs, cached_streams, revs)) = async_reload {
            self.spawn_audio_only_reload(generation, vid, resume_pos_secs, cached_streams, revs);
        }
        if wake_ui {
            (self.0.ui_wake)();
        }
    }

    /// Reconcile native player `audio_only` state with `YouTubeService` when changed via voice or touch.
    pub fn sync_audio_only(&self, enabled: bool) {
        let needs_toggle = {
            let st = lock(&self.0.state);
            st.active_video_id.is_some() && st.audio_only != enabled
        };
        if needs_toggle {
            self.set_audio_only(enabled);
        }
    }

    /// Reconcile native player state from `YouTubeService` while playback is active (`Playing | Paused`).
    pub fn sync_from_service(&self) {
        let pb = self.0.youtube.playback_state();
        if matches!(pb.status, YouTubeStatus::Playing | YouTubeStatus::Paused) {
            self.sync_audio_only(pb.audio_only);
        }
    }

    fn spawn_audio_only_reload(
        &self,
        generation: u64,
        video_id: String,
        resume_pos_secs: u64,
        cached_streams: Option<ResolvedYouTubeStreams>,
        expected_revs: Option<(u64, u64)>,
    ) {
        let this = self.clone();
        self.0.tokio_rt.spawn(async move {
            let streams = match cached_streams {
                Some(s) => s,
                None => match this.0.youtube.resolve_media_streams(&video_id).await {
                    Ok(s) => s,
                    Err(_) => {
                        log::warn!(
                            event = "yt_audio_only_reload_failed";
                            "audio-only reload stream resolve failed"
                        );
                        return;
                    }
                },
            };
            let target_audio_only = {
                let st = lock(&this.0.state);
                if this.0.generation.load(Ordering::Acquire) != generation
                    || st.active_video_id.as_deref() != Some(video_id.as_str())
                {
                    return;
                }
                st.audio_only
            };
            if let Some(revs) = expected_revs
                && this
                    .ensure_child_running(generation, &video_id, target_audio_only, revs)
                    .is_err()
            {
                log::warn!(
                    event = "yt_audio_only_reload_failed";
                    "audio-only reload helper start failed"
                );
                return;
            }
            let mut st = lock(&this.0.state);
            if this.0.generation.load(Ordering::Acquire) != generation
                || st.active_video_id.as_deref() != Some(video_id.as_str())
            {
                return;
            }
            let effective_audio_only = st.audio_only;
            let position = st.seek_hold.map_or(
                st.last_reported_pos_secs.unwrap_or(resume_pos_secs),
                |(target, _)| target,
            );
            let mut cmd = build_load_command_line(&streams, position, effective_audio_only);
            if st.paused {
                cmd.push_str("pause\n");
            }
            let sent = if let Some((l, s)) = expected_revs {
                this.0
                    .youtube
                    .run_if_revisions(Some(&video_id), l, s, || {
                        let Some(child) = st.child.as_ref() else {
                            return false;
                        };
                        if child.commands.try_send(cmd).is_err() {
                            return false;
                        }
                        st.active_streams = Some(streams.clone());
                        st.active_client = streams.client_name.clone();
                        st.active_channel_id = streams.channel_id.clone();
                        let track_gain = track_gain_from_milli(streams.loudness_gain_milli);
                        this.apply_track_gain_locked(&mut st, track_gain);
                        NATIVE_YT_VISIBLE.store(!effective_audio_only, Ordering::Release);
                        true
                    })
                    .unwrap_or(false)
            } else if let Some(child) = st.child.as_ref() {
                if child.commands.try_send(cmd).is_ok() {
                    st.active_streams = Some(streams.clone());
                    st.active_client = streams.client_name.clone();
                    st.active_channel_id = streams.channel_id.clone();
                    let track_gain = track_gain_from_milli(streams.loudness_gain_milli);
                    this.apply_track_gain_locked(&mut st, track_gain);
                    NATIVE_YT_VISIBLE.store(!effective_audio_only, Ordering::Release);
                    true
                } else {
                    false
                }
            } else {
                false
            };
            drop(st);
            if sent {
                (this.0.ui_wake)();
            }
        });
    }

    fn apply_pause_locked(&self, st: &mut InnerState) {
        st.paused = true;
        st.frame_watchdog.reset();
        st.last_budget_tick = None;
        st.seek_hold = None;
        st.seek_allow_pos_release = false;
        st.seek_min_fence_until = None;
        if let Some(stream) = st.audio_stream.take() {
            stream.abort();
        }
        self.send_command_locked(st, "pause\n".into());
    }

    fn apply_resume_locked(&self, st: &mut InnerState) {
        st.paused = false;
        st.last_budget_tick = Some(Instant::now());
        self.send_command_locked(st, "resume\n".into());
    }

    fn apply_seek_locked(&self, st: &mut InnerState, position_secs: u64) -> Instant {
        let armed_at = Instant::now();
        if let Some(stream) = st.audio_stream.take() {
            stream.abort();
        }
        st.seek_allow_pos_release =
            st.last_reported_pos_secs.is_none_or(|p| p.abs_diff(position_secs) > 2);
        st.seek_hold = Some((position_secs, armed_at));
        st.seek_min_fence_until = Some(armed_at + Duration::from_millis(250));
        st.audio_seek_fence_until = Some(armed_at + PCM_SEEK_FENCE);
        self.send_command_locked(st, format!("seek {position_secs}\n"));
        armed_at
    }

    fn spawn_seek_hold_clear(&self, position_secs: u64, armed_at: Instant) {
        let inner = Arc::downgrade(&self.0);
        self.0.tokio_rt.spawn(async move {
            tokio::time::sleep_until((armed_at + SEEK_HOLD).into()).await;
            if let Some(inner) = inner.upgrade() {
                let mut st = lock(&inner.state);
                if st.seek_hold == Some((position_secs, armed_at)) {
                    st.seek_hold = None;
                    st.seek_allow_pos_release = false;
                    st.seek_min_fence_until = None;
                    st.audio_seek_fence_until = None;
                }
            }
        });
    }

    pub fn pause(&self) {
        let history_entry = {
            let mut st = lock(&self.0.state);
            let entry = self.build_history_snapshot_locked(&st, None, None);
            if let Some(ref e) = entry {
                st.last_history_save_pos = e.position_secs;
            }
            self.apply_pause_locked(&mut st);
            entry
        };
        self.save_history_entry(history_entry);
    }

    fn apply_transport_for_revisions(
        &self,
        expected_launch_rev: u64,
        expected_stop_rev: u64,
        expected_control_rev: u64,
        expected_status: YouTubeStatus,
        apply: impl FnOnce(&mut InnerState),
    ) -> bool {
        let (applied, history_entry) = {
            let mut st = lock(&self.0.state);
            if !st.owns_revisions(expected_launch_rev, expected_stop_rev) {
                return false;
            }
            self.0
                .youtube
                .with_playback_all_revisions_locked(|pb, cur_l, cur_s, cur_c, _cur_seek| {
                    if cur_l != expected_launch_rev
                        || cur_s != expected_stop_rev
                        || cur_c != expected_control_rev
                        || pb.status != expected_status
                    {
                        return (false, None);
                    }
                    if st.applied_control_rev == Some(expected_control_rev)
                        || st.paused == (expected_status == YouTubeStatus::Paused)
                    {
                        st.applied_control_rev = Some(expected_control_rev);
                        return (true, None);
                    }
                    let entry = if expected_status == YouTubeStatus::Paused {
                        let e = Self::build_history_entry_from_pb(&st, pb, None, None);
                        if let Some(ref saved) = e {
                            st.last_history_save_pos = saved.position_secs;
                        }
                        e
                    } else {
                        None
                    };
                    st.applied_control_rev = Some(expected_control_rev);
                    apply(&mut st);
                    (true, entry)
                })
        };
        self.save_history_entry(history_entry);
        applied
    }

    pub fn pause_for_revisions(
        &self,
        expected_launch_rev: u64,
        expected_stop_rev: u64,
        expected_control_rev: u64,
    ) -> bool {
        self.apply_transport_for_revisions(
            expected_launch_rev,
            expected_stop_rev,
            expected_control_rev,
            YouTubeStatus::Paused,
            |st| self.apply_pause_locked(st),
        )
    }

    pub fn resume(&self) {
        let mut st = lock(&self.0.state);
        self.apply_resume_locked(&mut st);
    }

    pub fn resume_for_revisions(
        &self,
        expected_launch_rev: u64,
        expected_stop_rev: u64,
        expected_control_rev: u64,
    ) -> bool {
        self.apply_transport_for_revisions(
            expected_launch_rev,
            expected_stop_rev,
            expected_control_rev,
            YouTubeStatus::Playing,
            |st| self.apply_resume_locked(st),
        )
    }

    pub fn seek(&self, position_secs: u64) {
        let armed_at = {
            let mut st = lock(&self.0.state);
            self.apply_seek_locked(&mut st, position_secs)
        };
        self.spawn_seek_hold_clear(position_secs, armed_at);
    }

    pub fn seek_for_revisions(
        &self,
        position_secs: u64,
        expected_launch_rev: u64,
        expected_stop_rev: u64,
        expected_seek_rev: u64,
    ) -> bool {
        let seek_result = {
            let mut st = lock(&self.0.state);
            if !st.owns_revisions(expected_launch_rev, expected_stop_rev) {
                return false;
            }
            self.0.youtube.with_playback_all_revisions_locked(
                |pb, cur_l, cur_s, _cur_c, cur_seek| {
                    if cur_l != expected_launch_rev
                        || cur_s != expected_stop_rev
                        || cur_seek != expected_seek_rev
                        || !matches!(pb.status, YouTubeStatus::Playing | YouTubeStatus::Paused)
                    {
                        return None;
                    }
                    if st.applied_seek_rev == Some(expected_seek_rev) {
                        return Some(None);
                    }
                    st.applied_seek_rev = Some(expected_seek_rev);
                    Some(Some(self.apply_seek_locked(&mut st, position_secs)))
                },
            )
        };
        match seek_result {
            Some(Some(armed_at)) => {
                self.spawn_seek_hold_clear(position_secs, armed_at);
                true
            }
            Some(None) => true,
            None => false,
        }
    }

    fn stop_player_locked(&self, st: &mut InnerState, clear_service_eos: bool) {
        self.0.generation.fetch_add(1, Ordering::AcqRel);
        st.active_video_id = None;
        st.active_channel_id = None;
        st.active_client = None;
        st.active_streams = None;
        st.active_launch_revision = None;
        st.active_stop_revision = None;
        st.eos_revisions = None;
        st.applied_control_rev = None;
        st.applied_seek_rev = None;
        st.paused = false;
        st.had_first_frame = false;
        st.recovering = false;
        st.prewarmed_video_id = None;
        st.skipped_sponsor_segments.clear();
        st.seek_hold = None;
        st.audio_seek_fence_until = None;
        st.last_reported_pos_secs = None;
        st.last_duration_secs = 0;
        st.last_budget_tick = None;
        st.last_history_save_pos = 0;
        st.seek_allow_pos_release = false;
        st.seek_min_fence_until = None;
        if let Some(stream) = st.audio_stream.take() {
            stream.abort();
        }
        self.apply_track_gain_locked(st, 1.0);
        clear_native_active();
        NATIVE_YT_VISIBLE.store(false, Ordering::Release);
        if clear_service_eos {
            self.0.youtube.set_eos_countdown(None);
        }
        self.schedule_reap_locked(st);
    }

    pub fn stop(&self) {
        let history_entry = {
            let mut st = lock(&self.0.state);
            let entry = self.build_history_snapshot_locked(&st, None, None);
            self.stop_player_locked(&mut st, true);
            entry
        };
        self.save_history_entry(history_entry);
        (self.0.ui_wake)();
    }

    /// Atomically stop both `YouTubeService` and `YouTubePlayer` ONLY if `run_if_current`
    /// invokes the commit callback under `YouTubePlayer::state -> YouTubeService::playback`.
    pub fn stop_if_current(&self, run_if_current: impl FnOnce(&mut dyn FnMut())) -> bool {
        self.stop_if_revisions_and_current(None, |_, commit| run_if_current(commit))
    }

    /// Atomically stop both `YouTubeService` and `YouTubePlayer` ONLY when `expected_revs`
    /// still matches and `run(revs_match, &mut commit)` invokes `commit()` under
    /// `YouTubePlayer::state -> YouTubeService::playback`.
    pub fn stop_if_revisions_and_current(
        &self,
        expected_revs: Option<(u64, u64)>,
        run: impl FnOnce(bool, &mut dyn FnMut()),
    ) -> bool {
        let (stopped, history_entry) = {
            let mut st = lock(&self.0.state);
            let pre_entry = self.build_history_snapshot_locked(&st, None, None);
            let stopped = self.0
                .youtube
                .stop_if_revisions_and_current(expected_revs, |revs_match, commit_service_stop| {
                    let mut committed = false;
                    let mut commit_all = || {
                        if !revs_match || committed {
                            return;
                        }
                        committed = true;
                        #[cfg(test)]
                        if let Some(hook) = self.0.stop_before_bump_hook.lock().unwrap().take() {
                            hook();
                        }
                        commit_service_stop();
                        self.stop_player_locked(&mut st, false);
                    };
                    run(revs_match, &mut commit_all);
                })
                .is_some();
            (stopped, stopped.then_some(pre_entry).flatten())
        };
        self.save_history_entry(history_entry);
        if stopped {
            (self.0.ui_wake)();
        }
        stopped
    }

    /// Atomically stop both `YouTubeService` and `YouTubePlayer` ONLY when service revisions
    /// still match `(expected_launch_rev, expected_stop_rev)`, the service is active and not in
    /// EOS countdown, and `try_commit` invokes its commit callback under `state -> playback`.
    pub fn stop_if_revisions_when_inactive(
        &self,
        expected_launch_rev: u64,
        expected_stop_rev: u64,
        try_commit: impl FnOnce(&mut dyn FnMut() -> u64),
    ) -> Option<u64> {
        let (stopped, history_entry) = {
            let mut st = lock(&self.0.state);
            let pre_entry = self.build_history_snapshot_locked(&st, None, None);
            let stopped = self.0.youtube.stop_if_revisions_when_inactive(
                expected_launch_rev,
                expected_stop_rev,
                |commit_service_stop| {
                    let mut committed: Option<u64> = None;
                    let mut commit_all = || -> u64 {
                        if let Some(rev) = committed {
                            return rev;
                        }
                        #[cfg(test)]
                        if let Some(hook) = self.0.stop_before_bump_hook.lock().unwrap().take() {
                            hook();
                        }
                        let new_stop_rev = commit_service_stop();
                        self.stop_player_locked(&mut st, false);
                        committed = Some(new_stop_rev);
                        new_stop_rev
                    };
                    try_commit(&mut commit_all);
                },
            );
            (stopped, stopped.is_some().then_some(pre_entry).flatten())
        };
        self.save_history_entry(history_entry);
        if stopped.is_some() {
            (self.0.ui_wake)();
        }
        stopped
    }

    /// Atomically stop both `YouTubeService` and `YouTubePlayer` ONLY when `target_gen` is still
    /// the live active generation and service revisions still match what `target_gen` owns.
    pub fn stop_for_generation(
        &self,
        target_gen: u64,
        try_commit: impl FnOnce(&mut dyn FnMut() -> u64),
    ) -> Option<u64> {
        let (stopped, history_entry) = {
            let mut st = lock(&self.0.state);
            if self.0.generation.load(Ordering::Acquire) != target_gen
                || NATIVE_YT_ACTIVE_GEN.load(Ordering::Acquire) != target_gen
                || !NATIVE_YT_ACTIVE.load(Ordering::Acquire)
            {
                return None;
            }
            let Some((expected_l, expected_s)) = st
                .active_launch_revision
                .zip(st.active_stop_revision)
                .or(st.eos_revisions)
            else {
                return None;
            };
            let pre_entry = self.build_history_snapshot_locked(&st, None, None);
            let stopped = self.0.youtube.stop_if_active_for_revisions(
                expected_l,
                expected_s,
                |commit_service_stop| {
                    let mut committed: Option<u64> = None;
                    let mut commit_all = || -> u64 {
                        if let Some(rev) = committed {
                            return rev;
                        }
                        #[cfg(test)]
                        if let Some(hook) = self.0.stop_before_bump_hook.lock().unwrap().take() {
                            hook();
                        }
                        let new_stop_rev = commit_service_stop();
                        self.stop_player_locked(&mut st, false);
                        committed = Some(new_stop_rev);
                        new_stop_rev
                    };
                    try_commit(&mut commit_all);
                },
            );
            (stopped, stopped.is_some().then_some(pre_entry).flatten())
        };
        self.save_history_entry(history_entry);
        if stopped.is_some() {
            (self.0.ui_wake)();
        }
        stopped
    }

    /// Atomically stop the player and run `on_stopped` ONLY while `YouTubePlayer::state ->
    /// YouTubeService::playback` matches `(expected_launch_rev, expected_stop_rev)` and the
    /// service is `Idle` or `Browsing` (never cancelling a newer launch/play).
    pub fn stop_player_if_service_idle(
        &self,
        expected_launch_rev: u64,
        expected_stop_rev: u64,
        on_stopped: impl FnOnce(),
    ) -> bool {
        let (stopped, history_entry) = {
            let mut st = lock(&self.0.state);
            self.0.youtube.with_playback_locked(|pb, cur_l, cur_s| {
                if cur_l != expected_launch_rev
                    || cur_s != expected_stop_rev
                    || !matches!(pb.status, YouTubeStatus::Idle | YouTubeStatus::Browsing)
                {
                    return (false, None);
                }
                let entry = Self::build_history_entry_from_pb(&st, pb, None, None);
                self.stop_player_locked(&mut st, false);
                on_stopped();
                (true, entry)
            })
        };
        self.save_history_entry(history_entry);
        if stopped {
            (self.0.ui_wake)();
        }
        stopped
    }

    pub fn shutdown(&self) {
        self.0.generation.fetch_add(1, Ordering::AcqRel);
        let _spawn_guard = lock(&self.0.spawn_mu);
        let (child, reaper, history_entry) = {
            let mut st = lock(&self.0.state);
            let entry = self.build_history_snapshot_locked(&st, None, None);
            self.0.generation.fetch_add(1, Ordering::AcqRel);
            clear_native_active();
            NATIVE_YT_VISIBLE.store(false, Ordering::Release);
            st.active_video_id = None;
            st.active_channel_id = None;
            st.active_client = None;
            st.active_streams = None;
            st.active_launch_revision = None;
            st.active_stop_revision = None;
            st.eos_revisions = None;
            st.applied_control_rev = None;
            st.applied_seek_rev = None;
            st.had_first_frame = false;
            st.recovering = false;
            st.prewarmed_video_id = None;
            st.skipped_sponsor_segments.clear();
            st.last_duration_secs = 0;
            st.last_budget_tick = None;
            st.last_history_save_pos = 0;
            st.child_cli_audio_only = false;
            if let Some(stream) = st.audio_stream.take() {
                stream.abort();
            }
            self.apply_track_gain_locked(&mut st, 1.0);
            (st.child.take(), st.reaping.take(), entry)
        };
        self.save_history_entry(history_entry);
        if let Some(mut c) = child {
            drop(c.commands);
            let _ = c.child.kill();
            let _ = c.child.wait();
        }
        if let Some(r) = reaper {
            let _ = r.join();
        }
        let _ = fs::remove_file(self.video_sock());
    }

    fn send_command_locked(&self, st: &mut InnerState, cmd: String) {
        if let Some(child) = &st.child
            && child.commands.try_send(cmd).is_err()
        {
            log::warn!("quack-video-player command queue unavailable; reaping helper");
            self.schedule_reap_locked(st);
        }
    }

    fn ensure_child_running(
        &self,
        generation: u64,
        video_id: &str,
        audio_only: bool,
        expected_revs: (u64, u64),
    ) -> Result<(), String> {
        if self.0.generation.load(Ordering::Acquire) != generation
            || !self.revs_still_owned(video_id, expected_revs)
        {
            return Ok(());
        }
        let _spawn_guard = lock(&self.0.spawn_mu);
        loop {
            let reaper = lock(&self.0.state).reaping.take();
            let Some(r) = reaper else {
                break;
            };
            let _ = r.join();
        }
        let needs_spawn = {
            let mut st = lock(&self.0.state);
            if self.0.generation.load(Ordering::Acquire) != generation
                || !self.revs_still_owned(video_id, expected_revs)
            {
                return Ok(());
            }
            let alive = if st.child.is_some() && st.child_cli_audio_only && !audio_only {
                self.schedule_reap_locked(&mut st);
                false
            } else if let Some(ref mut proc_handle) = st.child {
                match proc_handle.child.try_wait() {
                    Ok(None) => true,
                    _ => {
                        st.child = None;
                        st.child_cli_audio_only = false;
                        false
                    }
                }
            } else {
                false
            };
            if alive {
                false
            } else {
                st.spawning = true;
                true
            }
        };
        if !needs_spawn {
            return Ok(());
        }
        let _spawning_reset = SpawningReset(&self.0);
        loop {
            let reaper = lock(&self.0.state).reaping.take();
            let Some(r) = reaper else {
                break;
            };
            let _ = r.join();
        }

        #[cfg(test)]
        let bin_override = self.0.video_player_bin_override.lock().unwrap().clone();
        #[cfg(not(test))]
        let bin_override: Option<PathBuf> = None;
        let bin = match bin_override {
            Some(p) => p,
            None => find_video_player_bin().ok_or_else(|| {
                "quack-video-player binary not found (install to /usr/local/bin/quack-video-player)"
                    .to_string()
            })?,
        };
        if self.0.generation.load(Ordering::Acquire) != generation
            || !self.revs_still_owned(video_id, expected_revs)
        {
            return Ok(());
        }
        let (mut child, audio_rd) = spawn_player_process(&bin, &self.video_sock(), audio_only)?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "missing quack-video-player stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "missing quack-video-player stdout".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "missing quack-video-player stderr".to_string())?;

        #[cfg(test)]
        {
            let hook = self.0.spawn_before_install_hook.lock().unwrap().take();
            if let Some(cb) = hook {
                cb();
            }
        }

        let (commands, receiver) = sync_channel::<String>(64);
        let child_seq = self.0.next_child_seq.fetch_add(1, Ordering::Relaxed);
        let orphan_rejected = {
            let mut st = lock(&self.0.state);
            let mut installed = Some(ChildProcess {
                child,
                commands,
                seq: child_seq,
            });
            if self.0.generation.load(Ordering::Acquire) == generation {
                let _ = self.0.youtube.run_if_revisions(
                    Some(video_id),
                    expected_revs.0,
                    expected_revs.1,
                    || {
                        st.spawning = false;
                        st.child = installed.take();
                        st.child_cli_audio_only = audio_only;
                    },
                );
            }
            if let Some(orphan) = installed {
                st.spawning = false;
                st.reaping = Some(reap_child_async(
                    st.reaping.take(),
                    orphan,
                    self.video_sock(),
                    Some(Arc::downgrade(&self.0)),
                    true,
                ));
                true
            } else {
                false
            }
        };
        if orphan_rejected {
            drop((stdin, stdout, stderr, audio_rd, receiver));
            return Ok(());
        }

        let owner = Arc::downgrade(&self.0);
        if let Err(err) = std::thread::Builder::new().name("yt-player-stdin".into()).spawn(move || {
            while let Ok(command) = receiver.recv() {
                if let Err(err) = stdin.write_all(command.as_bytes()) {
                    log::warn!("quack-video-player command write failed: {err}");
                    if let Some(inner) = owner.upgrade() {
                        let player = YouTubePlayer(inner);
                        let mut st = lock(&player.0.state);
                        if st.child.as_ref().is_some_and(|c| c.seq == child_seq)
                            && player.0.generation.load(Ordering::Acquire) == generation
                        {
                            player.schedule_reap_locked(&mut st);
                        }
                    }
                    break;
                }
            }
        }) {
            let mut st = lock(&self.0.state);
            if st.child.as_ref().is_some_and(|c| c.seq == child_seq) {
                self.schedule_reap_locked(&mut st);
            }
            drop((stdout, stderr, audio_rd));
            return Err(format!("start quack-video-player command writer: {err}"));
        }

        let pcm_drain = Arc::new(PcmDrain::default());
        let stdout_drain = Arc::clone(&pcm_drain);
        let expected_vid = video_id.to_owned();
        let this_out = self.clone();
        let _ = std::thread::Builder::new()
            .name("yt-player-stdout".into())
            .spawn(move || {
                this_out.read_stdout(stdout, generation, child_seq, expected_vid, expected_revs, &stdout_drain)
            });

        let _ = std::thread::Builder::new()
            .name("yt-player-stderr".into())
            .spawn(move || read_stderr(stderr));

        let this_pcm = self.clone();
        let _ = std::thread::Builder::new()
            .name("yt-player-pcm".into())
            .spawn(move || {
                this_pcm.read_pcm(audio_rd, generation, child_seq, &pcm_drain);
                pcm_drain.close();
            });

        Ok(())
    }

    fn read_stdout(
        &self,
        stdout: std::process::ChildStdout,
        generation: u64,
        child_seq: u64,
        expected_vid: String,
        expected_revs: (u64, u64),
        pcm_drain: &PcmDrain,
    ) {
        let reader = BufReader::new(stdout);
        let mut reader = reader;
        let mut raw_line = Vec::with_capacity(256);
        loop {
            raw_line.clear();
            let Ok(n) = reader.read_until(b'\n', &mut raw_line) else {
                break;
            };
            if n == 0 {
                break;
            }
            let still_active = {
                let st = lock(&self.0.state);
                self.child_matches_locked(&st, generation, Some(child_seq))
            };
            if !still_active {
                return;
            }
            let line = String::from_utf8_lossy(&raw_line);
            if let Some(ev) = parse_yt_event(&line) {
                pcm_drain.before_dispatch(&ev);
                self.on_event_for_child(
                    ev,
                    generation,
                    Some(child_seq),
                    Some(&expected_vid),
                    Some(expected_revs),
                );
            } else if !line.trim().is_empty() {
                log::debug!(event = "yt_player_stdout"; "quack-video-player: {line}");
            }
        }
        self.handle_stdout_eof(generation, child_seq, &expected_vid, expected_revs);
    }

    fn handle_stdout_eof(
        &self,
        generation: u64,
        child_seq: u64,
        expected_vid: &str,
        expected_revs: (u64, u64),
    ) {
        let should_wake = {
            let mut st = lock(&self.0.state);
            if !self.child_matches_locked(&st, generation, Some(child_seq)) {
                return;
            }
            self.schedule_reap_locked(&mut st);
            self.clear_active_session_locked(
                &mut st,
                None,
                Some(expected_vid),
                Some(expected_revs),
                true,
                false,
            )
        };
        if should_wake {
            (self.0.ui_wake)();
        }
    }

    #[cfg(test)]
    fn on_event(&self, ev: YouTubePlayerEvent, generation: u64) {
        self.on_event_for_child(ev, generation, None, None, None);
    }

    fn on_event_for_child(
        &self,
        ev: YouTubePlayerEvent,
        generation: u64,
        child_seq: Option<u64>,
        expected_vid: Option<&str>,
        expected_revs: Option<(u64, u64)>,
    ) {
        {
            let st = lock(&self.0.state);
            if !self.child_matches_locked(&st, generation, child_seq) {
                return;
            }
        }
        match ev {
            YouTubePlayerEvent::Ready => {
                log::info!(event = "yt_player_ready"; "quack-video-player helper ready");
            }
            YouTubePlayerEvent::Caps {
                width,
                height,
                fps_num,
                fps_den,
            } => {
                {
                    let mut st = lock(&self.0.state);
                    if !self.child_matches_locked(&st, generation, child_seq) {
                        return;
                    }
                    st.stats.width = width;
                    st.stats.height = height;
                }
                log::info!(
                    event = "yt_player_caps",
                    width = width,
                    height = height,
                    fps = (fps_num as f64) / (fps_den.max(1) as f64);
                    "YouTube negotiated video caps"
                );
            }
            YouTubePlayerEvent::FirstFrame {
                width,
                height,
                latency_ms,
            } => {
                {
                    let mut st = lock(&self.0.state);
                    if !self.child_matches_locked(&st, generation, child_seq) {
                        return;
                    }
                    let Some(vid) = st.active_video_id.clone() else {
                        return;
                    };
                    let revs = st
                        .active_launch_revision
                        .zip(st.active_stop_revision)
                        .or(expected_revs);
                    let applied = self.0.youtube.with_playback_locked(|pb, cur_launch, cur_stop| {
                        let revs_match = revs.is_none_or(|(l, s)| l == cur_launch && s == cur_stop);
                        if !revs_match
                            || pb.video_id.as_deref() != Some(vid.as_str())
                            || pb.eos_countdown_secs.is_some()
                            || !matches!(pb.status, YouTubeStatus::Playing | YouTubeStatus::Paused)
                        {
                            return false;
                        }
                        st.had_first_frame = true;
                        st.stats.width = width;
                        st.stats.height = height;
                        st.stats.first_frame_latency_ms = Some(latency_ms);
                        NATIVE_YT_VISIBLE.store(!st.audio_only, Ordering::Release);
                        true
                    });
                    if !applied {
                        return;
                    }
                }
                log::info!(
                    event = "yt_player_first_frame",
                    width = width,
                    height = height,
                    latency_ms = latency_ms;
                    "YouTube first video frame rendered"
                );
                (self.0.ui_wake)();
            }
            YouTubePlayerEvent::Stats {
                frames,
                fps,
                seeking,
            } => {
                let (stalled_now, stalled_ticks, stall_count) = {
                    let mut st = lock(&self.0.state);
                    if !self.child_matches_locked(&st, generation, child_seq) {
                        return;
                    }
                    let had_first = st.had_first_frame;
                    if frames > 0 {
                        st.had_first_frame = true;
                    }
                    st.stats.frames = frames;
                    st.stats.fps = fps;
                    let is_seeking = seeking || st.seek_hold.is_some();
                    let paused = st.paused;
                    let triggered =
                        st.frame_watchdog
                            .observe(frames, fps, had_first, paused, is_seeking);
                    st.stats.stall_count = st.frame_watchdog.stall_count();
                    (
                        triggered,
                        st.frame_watchdog.stalled_ticks(),
                        st.stats.stall_count,
                    )
                };
                log::info!(
                    event = "yt_player_stats",
                    frames = frames,
                    fps = fps,
                    seeking = seeking;
                    "YouTube native player stats"
                );
                if stalled_now {
                    log::warn!(
                        event = "yt_player_frame_stall",
                        frames = frames,
                        fps = fps,
                        stalled_ticks = stalled_ticks as u64,
                        stall_count = stall_count;
                        "YouTube native player frame progression stalled during active playback"
                    );
                }
            }
            YouTubePlayerEvent::SeekDone { position_secs } => {
                {
                    let mut st = lock(&self.0.state);
                    if !self.child_matches_locked(&st, generation, child_seq) {
                        return;
                    }
                    st.frame_watchdog.on_seek_done();
                }
                log::info!(
                    event = "yt_player_seek_done",
                    position_secs = position_secs;
                    "YouTube native player seek completed"
                );
            }
            YouTubePlayerEvent::Position {
                position_secs,
                duration_secs,
            } => {
                let mut prewarm_vid: Option<String> = None;
                let mut sponsor_skip: Option<(u64, u64, Instant)> = None;
                let mut periodic_history: Option<YouTubeHistoryEntry> = None;
                let mut budget_tick: Option<(
                    bool,
                    u64,
                    Option<String>,
                    Option<(u64, u64)>,
                    Option<YouTubeHistoryEntry>,
                )> = None;
                {
                    let mut st = lock(&self.0.state);
                    if !self.child_matches_locked(&st, generation, child_seq) {
                        return;
                    }
                    st.last_reported_pos_secs = Some(position_secs);
                    if duration_secs > 0 {
                        st.last_duration_secs = duration_secs;
                    }
                    let pos = match st.seek_hold {
                        Some((target, armed_at)) => {
                            if position_secs.abs_diff(target) <= 2 || armed_at.elapsed() >= SEEK_HOLD {
                                let can_unfence = armed_at.elapsed() >= SEEK_HOLD
                                    || (st.seek_allow_pos_release
                                        && st
                                            .seek_min_fence_until
                                            .is_none_or(|t| Instant::now() >= t));
                                st.seek_hold = None;
                                st.seek_allow_pos_release = false;
                                st.seek_min_fence_until = None;
                                if can_unfence {
                                    st.audio_seek_fence_until = None;
                                }
                                Some(position_secs)
                            } else {
                                None
                            }
                        }
                        None => Some(position_secs),
                    };
                    if let Some(vid) = st.active_video_id.clone() {
                        let revs = st
                            .active_launch_revision
                            .zip(st.active_stop_revision)
                            .or(expected_revs);
                        let updated = self.update_progress_for_session_locked(
                            &vid,
                            revs,
                            pos,
                            (duration_secs > 0).then_some(duration_secs),
                            None,
                            None,
                        );
                        if updated && !st.recovering {
                            let elapsed_secs = if !st.paused {
                                let now = Instant::now();
                                match st.last_budget_tick {
                                    Some(last) => {
                                        let whole_secs =
                                            now.saturating_duration_since(last).as_secs();
                                        if whole_secs >= MAX_MONOTONIC_BUDGET_STEP_SECS {
                                            st.last_budget_tick = Some(now);
                                            MAX_MONOTONIC_BUDGET_STEP_SECS
                                        } else if whole_secs > 0 {
                                            st.last_budget_tick =
                                                Some(last + Duration::from_secs(whole_secs));
                                            whole_secs
                                        } else {
                                            0
                                        }
                                    }
                                    None => {
                                        st.last_budget_tick = Some(now);
                                        0
                                    }
                                }
                            } else {
                                st.last_budget_tick = None;
                                0
                            };
                            let eff_pos = pos.unwrap_or(position_secs);
                            let save_now = !st.paused
                                && eff_pos.abs_diff(st.last_history_save_pos)
                                    >= HISTORY_SAVE_DELTA_SECS;
                            let snapshot = self.build_history_snapshot_locked(
                                &st,
                                Some(eff_pos),
                                (duration_secs > 0).then_some(duration_secs),
                            );
                            if save_now {
                                st.last_history_save_pos = eff_pos;
                                periodic_history = snapshot.clone();
                            }
                            budget_tick = Some((
                                st.audio_only,
                                elapsed_secs,
                                st.active_channel_id.clone(),
                                revs,
                                snapshot,
                            ));
                        }
                        if updated
                            && !st.recovering
                            && !st.paused
                            && let Some(effective_pos) = pos
                        {
                            let matched_segment = self.0.youtube.with_playback_locked(|pb, _, _| {
                                if pb.video_id.as_deref() != Some(vid.as_str()) {
                                    return None;
                                }
                                let found = pb.sponsor_segments.iter().find_map(|seg| {
                                    sponsor_segment_skip_target(
                                        &seg.category,
                                        seg.start_secs,
                                        seg.end_secs,
                                        effective_pos,
                                        &vid,
                                        &st.skipped_sponsor_segments,
                                    )
                                });
                                #[cfg(test)]
                                let found = found.or_else(|| {
                                    self.0
                                        .test_sponsor_segments
                                        .lock()
                                        .unwrap()
                                        .iter()
                                        .find_map(|(cat, start_secs, end_secs)| {
                                            sponsor_segment_skip_target(
                                                cat,
                                                *start_secs,
                                                *end_secs,
                                                effective_pos,
                                                &vid,
                                                &st.skipped_sponsor_segments,
                                            )
                                        })
                                });
                                found
                            });
                            if let Some((start_secs, end_secs)) = matched_segment
                                && st
                                    .skipped_sponsor_segments
                                    .insert((vid.clone(), start_secs, end_secs))
                            {
                                let armed_at = self.apply_seek_locked(&mut st, end_secs);
                                let _ = self.update_progress_for_session_locked(
                                    &vid,
                                    revs,
                                    Some(end_secs),
                                    (duration_secs > 0).then_some(duration_secs),
                                    None,
                                    None,
                                );
                                sponsor_skip = Some((
                                    end_secs,
                                    end_secs.saturating_sub(effective_pos),
                                    armed_at,
                                ));
                            }
                        }
                        if updated
                            && !st.recovering
                            && let Some(effective_pos) = pos
                        {
                            let post_pos = sponsor_skip.map_or(effective_pos, |(end, _, _)| end);
                            if duration_secs >= PREWARM_MIN_DURATION_SECS
                                && post_pos >= duration_secs.saturating_sub(PREWARM_LEAD_SECS)
                                && self.0.youtube.prewarm_up_next_allowed()
                            {
                                let next_vid = self.0.youtube.with_playback_locked(|pb, _, _| {
                                    if !pb.autoplay_next {
                                        return None;
                                    }
                                    pb.up_next
                                        .first()
                                        .map(|v| v.video_id.clone())
                                        .filter(|id| !id.is_empty() && id != &vid)
                                });
                                if let Some(next_id) = next_vid
                                    && st.prewarmed_video_id.as_deref() != Some(next_id.as_str())
                                {
                                    st.prewarmed_video_id = Some(next_id.clone());
                                    prewarm_vid = Some(next_id);
                                }
                            }
                        }
                    }
                }
                if let Some((audio_only, elapsed_secs, active_ch, revs, cap_history)) = budget_tick
                    && let Some(policy) = lock(&self.0.youtube_policy).clone()
                {
                    let channel_id =
                        active_ch.or_else(|| self.0.youtube.playback_state().channel_id);
                    let reason = if elapsed_secs > 0 {
                        policy
                            .record_monotonic_watch_secs(elapsed_secs, audio_only)
                            .or_else(|| policy.blocked_reason(audio_only, false))
                    } else {
                        policy.blocked_reason(audio_only, false)
                    }
                    .or_else(|| {
                        (policy.is_kids_mode_active()
                            && !policy.is_channel_allowed(channel_id.as_deref()))
                        .then(|| "channel_not_allowlisted".to_string())
                    });
                    if let Some(reason) = reason {
                        self.save_history_entry(periodic_history.or(cap_history));
                        let stopped = self.stop_if_revisions_and_current(revs, |revs_match, commit_stop| {
                            if revs_match {
                                commit_stop();
                            }
                        });
                        if !stopped && revs.is_none() {
                            self.stop();
                            let _ = self.0.youtube.stop();
                        }
                        log::info!(
                            event = "kids_budget_cap",
                            reason = reason.as_str();
                            "stopped youtube playback due to kids policy"
                        );
                        (self.0.ui_wake)();
                        return;
                    }
                }
                self.save_history_entry(periodic_history);
                if let Some((end_secs, skipped_secs, armed_at)) = sponsor_skip {
                    self.spawn_seek_hold_clear(end_secs, armed_at);
                    log::info!(
                        event = "sponsorblock_skip",
                        category = "sponsor",
                        skipped_secs = skipped_secs;
                        "auto-skipped sponsor segment"
                    );
                    (self.0.ui_wake)();
                }
                if let Some(next_vid) = prewarm_vid {
                    let yt = Arc::clone(&self.0.youtube);
                    self.0.tokio_rt.spawn(async move {
                        let _ = yt.resolve_media_streams(&next_vid).await;
                    });
                }
            }
            YouTubePlayerEvent::State { state } => {
                match state.as_str() {
                    "playing" => {
                        {
                            let st = lock(&self.0.state);
                            // Ignore helper `playing` once Pause/stop has already updated `st.paused`:
                            // `st.paused` is owned exclusively by commit and `apply_*_locked`, so a
                            // late `playing` event arriving during `Pause(sent) -> Pause/Resume`
                            // cannot clear `st.paused` or confuse later transport reconciliation.
                            if !self.child_matches_locked(&st, generation, child_seq) || st.paused {
                                return;
                            }
                            let Some(vid) = st.active_video_id.clone() else {
                                return;
                            };
                            let revs = st
                                .active_launch_revision
                                .zip(st.active_stop_revision)
                                .or(expected_revs);
                            let apply_playing = || {
                                let visible = !st.audio_only;
                                set_native_active(generation);
                                NATIVE_YT_VISIBLE.store(visible, Ordering::Release);
                            };
                            if !self.0.youtube.update_transport_state_if_active(
                                &vid,
                                revs,
                                YouTubeStatus::Playing,
                                apply_playing,
                            ) {
                                return;
                            }
                        }
                        (self.0.ui_wake)();
                    }
                    "paused" => {
                        {
                            let mut st = lock(&self.0.state);
                            // Symmetrically ignore helper `paused` once Resume/commit has cleared
                            // `st.paused` so a late `paused` arriving during `Pause(sent) ->
                            // Resume(pending)` cannot set `st.paused = true` and suppress `resume\n`.
                            if !self.child_matches_locked(&st, generation, child_seq) || !st.paused {
                                return;
                            }
                            let Some(vid) = st.active_video_id.clone() else {
                                return;
                            };
                            let revs = st
                                .active_launch_revision
                                .zip(st.active_stop_revision)
                                .or(expected_revs);
                            let apply_paused = || {
                                if let Some(stream) = st.audio_stream.take() {
                                    stream.abort();
                                }
                            };
                            if !self.0.youtube.update_transport_state_if_active(
                                &vid,
                                revs,
                                YouTubeStatus::Paused,
                                apply_paused,
                            ) {
                                return;
                            }
                        }
                        (self.0.ui_wake)();
                    }
                    "stopped" => {
                        {
                            let mut st = lock(&self.0.state);
                            if !self.child_matches_locked(&st, generation, child_seq) || st.recovering
                            {
                                return;
                            }
                            #[cfg(test)]
                            {
                                let hook = self.0.event_before_playback_lock_hook.lock().unwrap().take();
                                if let Some(cb) = hook {
                                    cb();
                                }
                            }
                            let eff_vid = st.active_video_id.clone();
                            let eff_vid_ref = eff_vid.as_deref().or(expected_vid);
                            let eff_revs = st
                                .active_launch_revision
                                .zip(st.active_stop_revision)
                                .or(expected_revs);
                            let updated = self.0.youtube.with_playback_locked(|pb, cur_launch, cur_stop| {
                                let session_owned = eff_revs.is_none_or(|(l, s)| {
                                    l == cur_launch
                                        && s == cur_stop
                                        && eff_vid_ref.is_none_or(|v| pb.video_id.as_deref() == Some(v))
                                });
                                let keep_eos_active = pb.eos_countdown_secs.is_some();
                                let service_idle = matches!(
                                    pb.status,
                                    YouTubeStatus::Idle | YouTubeStatus::Browsing
                                );
                                if !session_owned && !service_idle {
                                    return false;
                                }
                                #[cfg(test)]
                                {
                                    let hook = self.0.event_in_playback_lock_hook.lock().unwrap().take();
                                    if let Some(cb) = hook {
                                        cb();
                                    }
                                }
                                if let Some(stream) = st.audio_stream.take() {
                                    stream.finish();
                                }
                                st.paused = false;
                                if !keep_eos_active {
                                    clear_native_active();
                                }
                                NATIVE_YT_VISIBLE.store(false, Ordering::Release);
                                true
                            });
                            if !updated {
                                return;
                            }
                        }
                        (self.0.ui_wake)();
                    }
                    _ => {}
                }
            }
            YouTubePlayerEvent::Eos { .. } => {
                let Some((vid, launch_rev, stop_rev, audio_only)) = ({
                    let mut st = lock(&self.0.state);
                    if !self.child_matches_locked(&st, generation, child_seq) {
                        return;
                    }
                    #[cfg(test)]
                    {
                        let hook = self.0.event_before_playback_lock_hook.lock().unwrap().take();
                        if let Some(cb) = hook {
                            cb();
                        }
                    }
                    let eff_vid = st.active_video_id.clone();
                    let eff_vid_ref = eff_vid.as_deref().or(expected_vid);
                    let eff_revs = st
                        .active_launch_revision
                        .zip(st.active_stop_revision)
                        .or(expected_revs);
                    let mut apply_eos = || {
                        #[cfg(test)]
                        {
                            let hook = self.0.event_in_playback_lock_hook.lock().unwrap().take();
                            if let Some(cb) = hook {
                                cb();
                            }
                        }
                        if let Some(stream) = st.audio_stream.take() {
                            stream.finish();
                        }
                        st.paused = false;
                        st.had_first_frame = false;
                        st.recovering = false;
                        st.active_client = None;
                        st.active_streams = None;
                        st.skipped_sponsor_segments.clear();
                        st.seek_hold = None;
                        NATIVE_YT_VISIBLE.store(false, Ordering::Release);
                        let eos_l = st
                            .active_launch_revision
                            .take()
                            .or(expected_revs.map(|r| r.0));
                        let eos_s = st
                            .active_stop_revision
                            .take()
                            .or(expected_revs.map(|r| r.1));
                        st.eos_revisions = eos_l.zip(eos_s);
                        (
                            st.active_video_id.take(),
                            eos_l,
                            eos_s,
                            st.audio_only,
                        )
                    };
                    if let Some((l, s)) = eff_revs {
                        self.0.youtube.run_if_revisions(eff_vid_ref, l, s, apply_eos)
                    } else {
                        Some(self.0.youtube.with_playback_locked(|_pb, _l, _s| apply_eos()))
                    }
                }) else {
                    return;
                };
                let _ = self.handle_eos_with_step_with_revs(
                    generation,
                    vid,
                    launch_rev,
                    stop_rev,
                    audio_only,
                    Duration::from_secs(1),
                );
            }
            YouTubePlayerEvent::Error { message } => {
                let safe_msg = scrub_helper_stderr(&message);
                log::warn!(event = "yt_player_error"; "quack-video-player error: {safe_msg}");
                let mut recovery_job: Option<RecoveryJob> = None;
                let should_wake = {
                    let mut st = lock(&self.0.state);
                    if !self.child_matches_locked(&st, generation, child_seq) {
                        return;
                    }
                    if st.recovering {
                        return;
                    }
                    let now = Instant::now();
                    while st
                        .recovery_attempts
                        .front()
                        .is_some_and(|t| now.saturating_duration_since(*t) >= RECOVERY_WINDOW)
                    {
                        st.recovery_attempts.pop_front();
                    }
                    let mid_playback =
                        st.had_first_frame || st.last_reported_pos_secs.unwrap_or(0) > 0;
                    let active_revs = st
                        .active_launch_revision
                        .zip(st.active_stop_revision)
                        .or(expected_revs);
                    let eligible = if mid_playback
                        && st.recovery_attempts.len() < MAX_RECOVERIES_PER_WINDOW
                        && let Some(vid) = st.active_video_id.as_deref()
                    {
                        self.0.youtube.with_playback_locked(|pb, cur_l, cur_s| {
                            let revs_match =
                                active_revs.is_none_or(|(l, s)| l == cur_l && s == cur_s);
                            if revs_match
                                && pb.video_id.as_deref() == Some(vid)
                                && pb.eos_countdown_secs.is_none()
                                && matches!(pb.status, YouTubeStatus::Playing | YouTubeStatus::Paused)
                            {
                                Some((vid.to_owned(), (cur_l, cur_s)))
                            } else {
                                None
                            }
                        })
                    } else {
                        None
                    };
                    if let Some((vid, revs)) = eligible {
                        st.recovery_attempts.push_back(now);
                        let attempt = st.recovery_attempts.len();
                        st.recovering = true;
                        if let Some(stream) = st.audio_stream.take() {
                            stream.abort();
                        }
                        let resume_pos_secs = st.seek_hold.map_or(
                            st.last_reported_pos_secs
                                .unwrap_or(st.requested_start_pos_secs),
                            |(target, _)| target,
                        );
                        recovery_job = Some(RecoveryJob {
                            generation,
                            video_id: vid,
                            active_client: st.active_client.clone(),
                            resume_pos_secs,
                            expected_revs: revs,
                            attempt,
                        });
                        false
                    } else {
                        st.recovering = false;
                        self.clear_active_session_locked(
                            &mut st,
                            Some(message),
                            expected_vid,
                            expected_revs,
                            true,
                            false,
                        )
                    }
                };
                if let Some(job) = recovery_job {
                    self.spawn_mid_stream_recovery(job);
                } else if should_wake {
                    (self.0.ui_wake)();
                }
            }
        }
    }

    fn spawn_mid_stream_recovery(&self, job: RecoveryJob) {
        let this = self.clone();
        self.0.tokio_rt.spawn(async move {
            this.0
                .youtube
                .invalidate_stream_cache(&job.video_id, job.active_client.as_deref());
            let resolved = this.0.youtube.resolve_media_streams(&job.video_id).await;
            match resolved {
                Ok(new_streams) => {
                    let mut st = lock(&this.0.state);
                    if this.0.generation.load(Ordering::Acquire) != job.generation
                        || !st.recovering
                        || st.active_video_id.as_deref() != Some(job.video_id.as_str())
                        || !st
                            .active_launch_revision
                            .is_none_or(|l| l == job.expected_revs.0)
                        || !st
                            .active_stop_revision
                            .is_none_or(|s| s == job.expected_revs.1)
                    {
                        return;
                    }
                    let position = st
                        .seek_hold
                        .map_or(job.resume_pos_secs, |(target, _)| target);
                    let effective_audio_only = st.audio_only;
                    if st.child.is_some() && !effective_audio_only && st.child_cli_audio_only {
                        let revs_match = this
                            .0
                            .youtube
                            .run_if_revisions(
                                Some(&job.video_id),
                                job.expected_revs.0,
                                job.expected_revs.1,
                                || (),
                            )
                            .is_some();
                        st.recovering = false;
                        if !revs_match {
                            return;
                        }
                        if let Some(stream) = st.audio_stream.take() {
                            stream.abort();
                        }
                        this.schedule_reap_locked(&mut st);
                        st.active_client = new_streams.client_name.clone();
                        st.active_streams = Some(new_streams.clone());
                        drop(st);
                        this.spawn_audio_only_reload(
                            job.generation,
                            job.video_id,
                            position,
                            Some(new_streams),
                            Some(job.expected_revs),
                        );
                        (this.0.ui_wake)();
                        return;
                    }
                    let mut cmd =
                        build_load_command_line(&new_streams, position, effective_audio_only);
                    if st.paused {
                        cmd.push_str("pause\n");
                    }
                    let send_result = this.0.youtube.run_if_revisions(
                        Some(&job.video_id),
                        job.expected_revs.0,
                        job.expected_revs.1,
                        || {
                            let Some(child) = st.child.as_ref() else {
                                return Err("quack-video-player exited unexpectedly");
                            };
                            if child.commands.try_send(cmd).is_err() {
                                return Err("quack-video-player command queue unavailable");
                            }
                            st.recovering = false;
                            st.active_client = new_streams.client_name.clone();
                            st.active_streams = Some(new_streams.clone());
                            let track_gain =
                                track_gain_from_milli(new_streams.loudness_gain_milli);
                            this.apply_track_gain_locked(&mut st, track_gain);
                            NATIVE_YT_VISIBLE.store(!effective_audio_only, Ordering::Release);
                            Ok(())
                        },
                    );
                    match send_result {
                        None => {
                            st.recovering = false;
                        }
                        Some(Ok(())) => {
                            let client_label =
                                new_streams.client_name.as_deref().unwrap_or("unknown");
                            drop(st);
                            log::info!(
                                event = "yt_stream_recover",
                                attempt = job.attempt,
                                position_secs = position,
                                client = client_label;
                                "recovered youtube playback after mid-stream error"
                            );
                            (this.0.ui_wake)();
                        }
                        Some(Err(err_msg)) => {
                            if err_msg == "quack-video-player command queue unavailable" {
                                this.schedule_reap_locked(&mut st);
                            }
                            st.recovering = false;
                            let should_wake = this.clear_active_session_locked(
                                &mut st,
                                Some(err_msg.to_string()),
                                Some(&job.video_id),
                                Some(job.expected_revs),
                                true,
                                true,
                            );
                            drop(st);
                            log::warn!(
                                event = "yt_stream_recover_failed",
                                attempt = job.attempt;
                                "youtube mid-stream recovery failed"
                            );
                            if should_wake {
                                (this.0.ui_wake)();
                            }
                        }
                    }
                }
                Err(err) => {
                    let should_wake = {
                        let mut st = lock(&this.0.state);
                        if this.0.generation.load(Ordering::Acquire) != job.generation
                            || !st.recovering
                            || st.active_video_id.as_deref() != Some(job.video_id.as_str())
                            || !st
                                .active_launch_revision
                                .is_none_or(|l| l == job.expected_revs.0)
                            || !st
                                .active_stop_revision
                                .is_none_or(|s| s == job.expected_revs.1)
                        {
                            return;
                        }
                        st.recovering = false;
                        this.clear_active_session_locked(
                            &mut st,
                            Some(err),
                            Some(&job.video_id),
                            Some(job.expected_revs),
                            true,
                            true,
                        )
                    };
                    log::warn!(
                        event = "yt_stream_recover_failed",
                        attempt = job.attempt;
                        "youtube mid-stream recovery failed"
                    );
                    if should_wake {
                        (this.0.ui_wake)();
                    }
                }
            }
        });
    }

    fn clear_native_eos_flags() {
        clear_native_active();
        NATIVE_YT_VISIBLE.store(false, Ordering::Release);
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn handle_eos_with_step(
        &self,
        generation: u64,
        vid: Option<String>,
        audio_only: bool,
        step_delay: Duration,
    ) {
        let _ = self.handle_eos_with_step_with_revs(
            generation,
            vid,
            None,
            None,
            audio_only,
            step_delay,
        );
    }

    #[cfg(test)]
    fn handle_eos_with_step_for_test(
        &self,
        generation: u64,
        vid: Option<String>,
        launch_rev: Option<u64>,
        stop_rev: Option<u64>,
        audio_only: bool,
        step_delay: Duration,
    ) -> Option<tokio::task::JoinHandle<()>> {
        self.handle_eos_with_step_with_revs(
            generation,
            vid,
            launch_rev,
            stop_rev,
            audio_only,
            step_delay,
        )
    }

    fn handle_eos_with_step_with_revs(
        &self,
        generation: u64,
        vid: Option<String>,
        launch_rev: Option<u64>,
        stop_rev: Option<u64>,
        audio_only: bool,
        step_delay: Duration,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let expected_launch_rev;
        let expected_stop_rev;
        let should_countdown = {
            let mut st = lock(&self.0.state);
            if self.0.generation.load(Ordering::Acquire) != generation {
                return None;
            }
            expected_launch_rev = launch_rev.or_else(|| Some(self.0.youtube.launch_revision()));
            expected_stop_rev = stop_rev.or_else(|| Some(self.0.youtube.stop_revision()));
            match self.0.youtube.start_eos_countdown_if_active_with_on_finish(
                vid.as_deref(),
                expected_launch_rev,
                expected_stop_rev,
                5,
                Self::clear_native_eos_flags,
            ) {
                EosCountdownTick::Updated => true,
                EosCountdownTick::FinishWithoutAutoplay => {
                    st.eos_revisions = None;
                    false
                }
                EosCountdownTick::Superseded => {
                    st.eos_revisions = None;
                    return None;
                }
            }
        };
        (self.0.ui_wake)();
        if !should_countdown {
            return None;
        }
        let this = self.clone();
        Some(self.0.tokio_rt.spawn(async move {
            for s in [5u8, 4, 3, 2, 1] {
                #[cfg(test)]
                {
                    let hook = this.0.eos_before_tick_hook.lock().unwrap().take();
                    if let Some(mut cb) = hook {
                        cb(s);
                        let mut slot = this.0.eos_before_tick_hook.lock().unwrap();
                        if slot.is_none() {
                            *slot = Some(cb);
                        }
                    }
                }
                {
                    let mut st = lock(&this.0.state);
                    if this.0.generation.load(Ordering::Acquire) != generation {
                        return;
                    }
                    match this.0.youtube.tick_eos_countdown_if_active_with_on_finish(
                        vid.as_deref(),
                        expected_launch_rev,
                        expected_stop_rev,
                        s,
                        Self::clear_native_eos_flags,
                    ) {
                        EosCountdownTick::Updated => {}
                        EosCountdownTick::FinishWithoutAutoplay => {
                            st.eos_revisions = None;
                            drop(st);
                            (this.0.ui_wake)();
                            return;
                        }
                        EosCountdownTick::Superseded => {
                            st.eos_revisions = None;
                            return;
                        }
                    }
                }
                (this.0.ui_wake)();
                #[cfg(test)]
                {
                    let hook = this.0.eos_after_tick_hook.lock().unwrap().take();
                    if let Some(mut cb) = hook {
                        cb(s);
                        let mut slot = this.0.eos_after_tick_hook.lock().unwrap();
                        if slot.is_none() {
                            *slot = Some(cb);
                        }
                    }
                }
                tokio::time::sleep(step_delay).await;
            }
            let advanced = {
                let _st = lock(&this.0.state);
                if this.0.generation.load(Ordering::Acquire) != generation {
                    return;
                }
                this.0.youtube.advance_eos_autoplay_if_active_with_on_finish(
                    vid.as_deref(),
                    expected_launch_rev,
                    expected_stop_rev,
                    Self::clear_native_eos_flags,
                )
            };
            #[cfg(test)]
            if matches!(advanced, EosAutoplayAdvance::Advanced { .. }) {
                let hook = this.0.eos_after_advance_hook.lock().unwrap().take();
                if let Some(cb) = hook {
                    cb();
                }
            }
            let next_launch = {
                let mut st = lock(&this.0.state);
                if this.0.generation.load(Ordering::Acquire) != generation {
                    return;
                }
                match &advanced {
                    EosAutoplayAdvance::Advanced {
                        playback: next_pb,
                        launch_revision,
                        stop_revision,
                    } => {
                        if let Some(next_vid) = next_pb.video_id.as_deref() {
                            let _ = audio_only;
                            let next_audio_only = next_pb.audio_only;
                            this.commit_play_locked(
                                &mut st,
                                next_vid,
                                next_audio_only,
                                (*launch_revision, *stop_revision),
                            )
                            .map(|next_gen| {
                                (
                                    next_gen,
                                    next_vid.to_owned(),
                                    st.audio_only,
                                    (*launch_revision, *stop_revision),
                                )
                            })
                        } else {
                            st.eos_revisions = None;
                            Self::clear_native_eos_flags();
                            None
                        }
                    }
                    EosAutoplayAdvance::FinishWithoutAutoplay => {
                        st.eos_revisions = None;
                        None
                    }
                    EosAutoplayAdvance::Superseded => {
                        st.eos_revisions = None;
                        return;
                    }
                }
            };
            let Some((next_gen, next_vid, next_audio_only, next_revs)) = next_launch else {
                if matches!(advanced, EosAutoplayAdvance::FinishWithoutAutoplay)
                    || matches!(
                        advanced,
                        EosAutoplayAdvance::Advanced { ref playback, .. } if playback.video_id.is_none()
                    )
                {
                    (this.0.ui_wake)();
                }
                return;
            };
            (this.0.ui_wake)();
            this.spawn_play_tasks(next_gen, next_vid, 0, next_audio_only, next_revs);
        }))
    }

    fn read_pcm(&self, audio_rd: OwnedFd, generation: u64, child_seq: u64, drain: &PcmDrain) {
        let mut file = std::fs::File::from(audio_rd);
        let mut buf = vec![0u8; 8192];
        loop {
            {
                let st = lock(&self.0.state);
                if !self.child_matches_locked(&st, generation, Some(child_seq)) {
                    return;
                }
            }
            match file.read(&mut buf) {
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    self.on_pcm_for_child(generation, Some(child_seq), &buf[..n]);
                    drain.consumed(n);
                }
            }
        }
    }

    #[cfg(test)]
    fn on_pcm(&self, generation: u64, data: &[u8]) {
        self.on_pcm_for_child(generation, None, data);
    }

    fn on_pcm_for_child(&self, generation: u64, child_seq: Option<u64>, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let mut st = lock(&self.0.state);
        if !self.child_matches_locked(&st, generation, child_seq) {
            return;
        }
        let active_revs = st.active_launch_revision.zip(st.active_stop_revision);
        if let Some((l, s)) = active_revs
            && (self.0.youtube.launch_revision() != l || self.0.youtube.stop_revision() != s)
        {
            return;
        }
        if st.paused {
            return;
        }
        let Some(vid) = st.active_video_id.clone() else {
            return;
        };
        if let Some(until) = st.audio_seek_fence_until {
            if Instant::now() < until {
                return;
            }
            st.audio_seek_fence_until = None;
        }
        let mut preempted = false;
        let mut push_pcm = || {
            if st.audio_stream.is_none() {
                let player = lock(&self.0.audio).clone();
                let Some(player) = player else {
                    return;
                };
                let stream = Arc::new(player.open_stream(YOUTUBE_PCM));
                {
                    let mut gt = lock(&self.0.gain_stream);
                    gt.stream = Arc::downgrade(&stream);
                    gt.track_gain = st.track_gain;
                    let ducked = self.0.ducked.load(Ordering::Acquire);
                    stream.set_gain(effective_stream_gain(ducked, self.0.duck, st.track_gain));
                }
                st.audio_stream = Some(stream);
            }
            let Some(ref stream) = st.audio_stream else {
                return;
            };
            if stream.queued() > MAX_AUDIO_QUEUE {
                let should_log = st
                    .last_audio_drop_log
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
                if should_log {
                    st.last_audio_drop_log = Some(Instant::now());
                    log::warn!(
                        event = "yt_audio_drop_sync";
                        "YouTube audio queue exceeded {MAX_AUDIO_QUEUE:?}; dropping chunk to stay in lip-sync"
                    );
                }
                return;
            }
            if let Err(err) = stream.push(data) {
                log::warn!(event = "yt_audio_push_failed"; "audio push error: {err}");
                st.audio_stream = None;
                if matches!(err, audio::Error::StreamPreempted) {
                    preempted = true;
                }
            }
        };
        if let Some((l, s)) = active_revs {
            let _ = self.0.youtube.run_if_revisions(Some(&vid), l, s, push_pcm);
        } else {
            push_pcm();
        }
        if preempted {
            log::info!(
                event = "yt_audio_preempted",
                video_id = vid.as_str();
                "YouTube audio stream preempted by another Media source; stopping playback cleanly"
            );
            let history_entry = self.build_history_snapshot_locked(&st, None, None);
            self.stop_player_locked(&mut st, true);
            if let Some((l, s)) = active_revs {
                let _ = self.0.youtube.stop_if_revisions_and_current(
                    Some((l, s)),
                    |revs_match, commit| {
                        if revs_match {
                            commit();
                        }
                    },
                );
            }
            drop(st);
            self.save_history_entry(history_entry);
            (self.0.ui_wake)();
        }
    }

    #[allow(dead_code)]
    fn finish_eos_without_autoplay_locked(&self, st: &mut InnerState, vid: Option<&str>) {
        st.eos_revisions = None;
        clear_native_active();
        NATIVE_YT_VISIBLE.store(false, Ordering::Release);
        self.0.youtube.set_eos_countdown(None);
        let target = if self.0.youtube.last_results().is_empty() {
            YouTubeStatus::Idle
        } else {
            YouTubeStatus::Browsing
        };
        self.0
            .youtube
            .update_playback_progress(vid, None, None, Some(target), None);
    }

    #[allow(dead_code)]
    fn finish_eos_without_autoplay(&self, generation: u64, vid: Option<&str>) {
        {
            let mut st = lock(&self.0.state);
            if self.0.generation.load(Ordering::Acquire) != generation {
                return;
            }
            self.finish_eos_without_autoplay_locked(&mut st, vid);
        }
        (self.0.ui_wake)();
    }
}

/// UI-thread helper polling NV12 frames from `youtube-video.sock` through `Mirror`.
pub struct UiYouTubeVideo {
    video_sock: PathBuf,
    mirror: Option<Mirror>,
    last_frame: Option<(slint::Image, u32, u32)>,
}

impl UiYouTubeVideo {
    pub fn new(video_sock: PathBuf) -> Self {
        Self {
            video_sock,
            mirror: None,
            last_frame: None,
        }
    }

    /// Poll next decoded video frame while YouTube video is active/visible; tears down `Mirror` when inactive.
    pub fn poll_frame(&mut self, active: bool, paused: bool) -> Option<(slint::Image, u32, u32)> {
        if !active {
            if self.mirror.is_some() {
                self.mirror = None;
            }
            self.last_frame = None;
            #[cfg(feature = "qa")]
            crate::quack_qa::reset_youtube_frames();
            return None;
        }
        if self.mirror.is_none() && self.video_sock.exists() {
            #[cfg(feature = "qa")]
            crate::quack_qa::reset_youtube_frames();
            self.mirror = Some(Mirror::new(self.video_sock.clone()));
        }
        if let Some(ref mut mirror) = self.mirror {
            mirror.set_paused(paused);
            if let Some(frame) = mirror.poll() {
                #[cfg(feature = "qa")]
                crate::quack_qa::inc_youtube_frames();
                self.last_frame = Some(frame.clone());
                return Some(frame);
            }
            if mirror.stuck(STALL_DISCONNECT_AFTER) || mirror.frames_stalled(STALL_DISCONNECT_AFTER) {
                mirror.disconnect("youtube video socket stalled");
            }
        }
        self.last_frame.clone()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn reap_child_async(
    prev_reaper: Option<std::thread::JoinHandle<()>>,
    mut proc_handle: ChildProcess,
    video_sock: PathBuf,
    owner: Option<std::sync::Weak<Inner>>,
    unlink_sock_if_idle: bool,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        if let Some(prev) = prev_reaper {
            let _ = prev.join();
        }
        let _ = proc_handle.commands.try_send("quit\n".into());
        drop(proc_handle.commands);
        for _ in 0..15 {
            match proc_handle.child.try_wait() {
                Ok(Some(_)) => break,
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        if matches!(proc_handle.child.try_wait(), Ok(None)) {
            let _ = proc_handle.child.kill();
            let _ = proc_handle.child.wait();
        }
        if unlink_sock_if_idle {
            match owner {
                Some(weak) => {
                    if let Some(inner) = weak.upgrade() {
                        let st = lock(&inner.state);
                        if st.child.is_none() && !st.spawning {
                            let _ = fs::remove_file(&video_sock);
                        }
                    }
                }
                None => {
                    let _ = fs::remove_file(&video_sock);
                }
            }
        }
    })
}

fn find_video_player_bin() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("QUACK_VIDEO_PLAYER_BIN") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("quack-video-player");
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    for candidate in [
        "/opt/quack/quack-video-player",
        "/usr/local/bin/quack-video-player",
        "/usr/bin/quack-video-player",
        "out/quack-video-player",
    ] {
        let p = Path::new(candidate);
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    None
}

fn spawn_player_process(
    bin: &Path,
    video_sock: &Path,
    audio_only: bool,
) -> Result<(Child, OwnedFd), String> {
    let mut fds = [0; 2];
    #[cfg(target_os = "linux")]
    let pipe_rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    #[cfg(not(target_os = "linux"))]
    let pipe_rc = unsafe {
        let r = libc::pipe(fds.as_mut_ptr());
        if r == 0 {
            let _ = libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
            let _ = libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
        }
        r
    };
    if pipe_rc != 0 {
        return Err(format!("pipe failed: {}", std::io::Error::last_os_error()));
    }
    let (rd, wr) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };

    let _ = fs::remove_file(video_sock);

    let mut cmd = Command::new(bin);
    apply_safe_subprocess_env(&mut cmd, &[]);
    if let Some(ld) = std::env::var_os("LD_LIBRARY_PATH") {
        cmd.env("LD_LIBRARY_PATH", ld);
    }
    cmd.arg("--video-sock")
        .arg(video_sock)
        .arg("--audio-fd")
        .arg("3");
    if audio_only {
        cmd.arg("--audio-only");
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let w = wr.as_raw_fd();
    use std::os::unix::process::CommandExt;
    unsafe {
        cmd.pre_exec(move || {
            if w == 3 {
                libc::fcntl(3, libc::F_SETFD, 0);
            } else if libc::dup2(w, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            #[cfg(target_os = "linux")]
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("spawn {}: {e}", bin.display()))?;
    drop(wr);
    Ok((child, rd))
}

fn strip_http_urls(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    let mut out = String::with_capacity(raw.len());
    let mut cursor = 0usize;
    while cursor < raw.len() {
        let slice_low = &lower[cursor..];
        let next_https = slice_low.find("https://");
        let next_http = slice_low.find("http://");
        let rel = match (next_https, next_http) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let Some(rel_pos) = rel else {
            out.push_str(&raw[cursor..]);
            break;
        };
        let start = cursor + rel_pos;
        out.push_str(&raw[cursor..start]);
        out.push_str("[url]");
        let after = &raw[start..];
        let end_rel = after
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '\x22' | '\'' | ')' | ']' | '>' | ',' | ';')
            })
            .unwrap_or(after.len());
        cursor = start + end_rel;
    }
    out
}

/// Strip raw HTTP(S) URLs (which may include signed tokens or `&ip=<PUBLIC_IP>`) and run
/// `quack_agent::policy::redact_live_context_text` before logging helper stderr.
fn scrub_helper_stderr(raw: &str) -> String {
    let stripped = strip_http_urls(raw);
    quack_agent::policy::redact_live_context_text(&stripped, 240)
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<bool> {
    buf.clear();
    loop {
        let avail = match reader.fill_buf() {
            Ok([]) => return Ok(false),
            Ok(b) => b,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if let Some(nl) = avail.iter().position(|&b| b == b'\n') {
            let take = nl.min(max_bytes.saturating_sub(buf.len()));
            buf.extend_from_slice(&avail[..take]);
            reader.consume(nl + 1);
            return Ok(true);
        }
        let len = avail.len();
        let take = len.min(max_bytes.saturating_sub(buf.len()));
        buf.extend_from_slice(&avail[..take]);
        reader.consume(len);
    }
}

fn drain_helper_stderr<R: Read>(stderr: R, mut emit: impl FnMut(&str)) -> usize {
    let mut reader = BufReader::new(stderr);
    let mut logged = 0usize;
    let mut line_buf = Vec::with_capacity(MAX_STDERR_LINE_BYTES);
    let mut discard = [0u8; 1024];
    loop {
        if logged >= MAX_STDERR_LOG_LINES {
            match reader.read(&mut discard) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let saw_newline =
            match read_bounded_line(&mut reader, &mut line_buf, MAX_STDERR_LINE_BYTES) {
                Ok(v) => v,
                Err(_) => break,
            };
        if !line_buf.is_empty() {
            let raw = String::from_utf8_lossy(&line_buf);
            let cleaned = scrub_helper_stderr(raw.trim());
            if !cleaned.is_empty() {
                emit(&cleaned);
                logged += 1;
            }
        }
        if !saw_newline {
            break;
        }
    }
    logged
}

/// Expected `quack-video-player` stderr on the reference hardware: FFmpeg's NVIDIA loader probes
/// `libcuda.so.1`/`libnvcuvid.so.1` on every launch and the ARM64 ThinkSmart has no NVIDIA stack.
pub(crate) fn is_expected_helper_stderr_noise(line: &str) -> bool {
    line.contains("Cannot load libcuda.so") || line.contains("Cannot load libnvcuvid.so")
}

fn read_stderr(stderr: std::process::ChildStderr) {
    let _ = drain_helper_stderr(stderr, |cleaned| {
        if is_expected_helper_stderr_noise(cleaned) {
            log::debug!(event = "yt_player_stderr", expected = true; "quack-video-player: {cleaned}");
        } else {
            log::warn!(
                event = "yt_player_stderr";
                "quack-video-player: {cleaned}"
            );
        }
    });
}

fn sponsor_segment_skip_target(
    category: &str,
    start_secs: u64,
    end_secs: u64,
    position_secs: u64,
    video_id: &str,
    skipped: &HashSet<(String, u64, u64)>,
) -> Option<(u64, u64)> {
    if category == "sponsor"
        && end_secs > start_secs.saturating_add(1)
        && position_secs >= start_secs
        && position_secs < end_secs.saturating_sub(1)
        && !skipped
            .iter()
            .any(|(v, s, e)| v == video_id && *s == start_secs && *e == end_secs)
    {
        Some((start_secs, end_secs))
    } else {
        None
    }
}

/// Build single-line `load <json>\n` command string for `quack-video-player` stdin.
pub fn build_load_command_line(
    streams: &ResolvedYouTubeStreams,
    start_pos_secs: u64,
    audio_only: bool,
) -> String {
    let use_split = !audio_only && streams.video_url.is_some() && streams.audio_url.is_some();
    let payload = json!({
        "video_url": if use_split { streams.video_url.as_deref() } else { None },
        "audio_url": if use_split || audio_only { streams.audio_url.as_deref() } else { None },
        "muxed_url": if use_split { None } else { streams.muxed_url.as_deref() },
        "user_agent": streams.user_agent,
        "audio_only": audio_only,
        "start_pos": start_pos_secs,
    });
    format!("load {payload}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "qa")]
    #[tokio::test]
    async fn eos_waits_for_last_pcm_callback_before_finishing_mixer_stream() {
        let _guard = NATIVE_YT_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let yt = Arc::new(YouTubeService::with_fixture());
        yt.play(Some("qkDuckSng01"), None).await.unwrap();
        yt.control("autoplay_off", None).unwrap();
        let audio = Player::headless(48_000);
        audio.set_silent_tap(true, 2048);
        let player = YouTubePlayer::new(dir.path().into(), yt, Some(audio.clone()),
            tokio::runtime::Handle::current(), 1.0, Arc::new(|| {}));
        let generation = player.0.generation.load(Ordering::Acquire);
        lock(&player.0.state).active_video_id = Some("qkDuckSng01".into());
        let drain = PcmDrain::default();
        let (waiting, eos_read) = std::sync::mpsc::channel();
        *lock(&drain.wait_started) = Some(waiting);
        let event = parse_yt_event(r#"@yt {"event":"eos","pcm_bytes":2048}"#).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                drain.before_dispatch(&event);
                player.on_event(event, generation);
            });
            eos_read.recv_timeout(Duration::from_secs(1)).expect("stdout must wait for fd 3");
            player.on_pcm(generation, &[0; 1024]);
            drain.consumed(1024);
            let marker = 8000i16.to_le_bytes().repeat(512);
            player.on_pcm(generation, &marker);
            drain.consumed(marker.len());
        });
        assert!(lock(&player.0.state).active_video_id.is_none());
        let (hardware, _) = audio.render_frames_with_events(1024, 1);
        assert!(hardware.iter().all(|s| *s == 0));
        assert!(audio.tap_samples(0).iter().any(|s| *s > 1000), "last PCM lost at EOS");
    }

    #[test]
    fn parses_yt_telemetry_events_safely() {
        assert_eq!(
            parse_yt_event("@yt {\"event\":\"ready\"}"),
            Some(YouTubePlayerEvent::Ready)
        );
        assert_eq!(
            parse_yt_event(
                "@yt {\"event\":\"caps\",\"width\":1280,\"height\":720,\"fps_num\":30,\"fps_den\":1}"
            ),
            Some(YouTubePlayerEvent::Caps {
                width: 1280,
                height: 720,
                fps_num: 30,
                fps_den: 1
            })
        );
        assert_eq!(
            parse_yt_event(
                "@yt {\"event\":\"first_frame\",\"width\":1280,\"height\":720,\"latency_ms\":412}"
            ),
            Some(YouTubePlayerEvent::FirstFrame {
                width: 1280,
                height: 720,
                latency_ms: 412
            })
        );
        assert_eq!(
            parse_yt_event("@yt {\"event\":\"stats\",\"frames\":900,\"fps\":29.9}"),
            Some(YouTubePlayerEvent::Stats {
                frames: 900,
                fps: 29.9,
                seeking: false,
            })
        );
        assert_eq!(
            parse_yt_event("@yt {\"event\":\"stats\",\"frames\":218,\"fps\":0.0,\"seeking\":true}"),
            Some(YouTubePlayerEvent::Stats {
                frames: 218,
                fps: 0.0,
                seeking: true,
            })
        );
        assert_eq!(
            parse_yt_event("@yt {\"event\":\"seek_done\",\"position\":42.5}"),
            Some(YouTubePlayerEvent::SeekDone {
                position_secs: 42.5,
            })
        );
        assert_eq!(
            parse_yt_event("@yt {\"event\":\"position\",\"position\":45,\"duration\":212}"),
            Some(YouTubePlayerEvent::Position {
                position_secs: 45,
                duration_secs: 212
            })
        );
        assert_eq!(
            parse_yt_event("@yt {\"event\":\"state\",\"state\":\"paused\"}"),
            Some(YouTubePlayerEvent::State {
                state: "paused".into()
            })
        );
        assert_eq!(
            parse_yt_event("@yt {\"event\":\"eos\"}"),
            Some(YouTubePlayerEvent::Eos { pcm_bytes: None })
        );
        assert_eq!(
            parse_yt_event("@yt {\"event\":\"error\",\"message\":\"HTTP 403\"}"),
            Some(YouTubePlayerEvent::Error {
                message: "HTTP 403".into()
            })
        );
        assert_eq!(parse_yt_event("random log line"), None);
        assert_eq!(parse_yt_event("@yt not-json"), None);
    }

    #[test]
    fn builds_valid_single_line_load_json() {
        let streams = ResolvedYouTubeStreams {
            video_url: Some("https://rr1.googlevideo.com/v?a=1&b=2".into()),
            audio_url: Some("https://rr1.googlevideo.com/a".into()),
            opus_audio_url: None,
            muxed_url: None,
            duration_secs: Some(180),
            title: Some("Ducks".into()),
            user_agent: Some("QuestUA".into()),
            client_name: None,
            loudness_gain_milli: 1000,
            short_description: None,
            caption_tracks: Vec::new(),
            channel_id: None,
        };
        let line = build_load_command_line(&streams, 42, false);
        assert!(line.starts_with("load "));
        assert!(line.ends_with('\n'));
        assert_eq!(line.matches('\n').count(), 1);
        let json_part: Value = serde_json::from_str(line.strip_prefix("load ").unwrap().trim()).unwrap();
        assert_eq!(json_part["start_pos"], 42);
        assert_eq!(json_part["audio_only"], false);
        assert_eq!(json_part["user_agent"], "QuestUA");
        assert_eq!(json_part["video_url"], "https://rr1.googlevideo.com/v?a=1&b=2");

        // Prefer split 720p video+audio over a 360p muxed fallback during normal video playback.
        let both = ResolvedYouTubeStreams {
            video_url: Some("https://rr1.googlevideo.com/v720".into()),
            audio_url: Some("https://rr1.googlevideo.com/a140".into()),
            opus_audio_url: None,
            muxed_url: Some("https://rr1.googlevideo.com/muxed18".into()),
            duration_secs: Some(180),
            title: Some("Ducks".into()),
            user_agent: Some("AndroidUA".into()),
            client_name: None,
            loudness_gain_milli: 1000,
            short_description: None,
            caption_tracks: Vec::new(),
            channel_id: None,
        };
        let split_line = build_load_command_line(&both, 0, false);
        let split_json: Value = serde_json::from_str(split_line.strip_prefix("load ").unwrap().trim()).unwrap();
        assert_eq!(split_json["video_url"], "https://rr1.googlevideo.com/v720");
        assert_eq!(split_json["audio_url"], "https://rr1.googlevideo.com/a140");
        assert!(split_json["muxed_url"].is_null());

        // Audio-only mode keeps audio/muxed fallback without passing video_url.
        let audio_line = build_load_command_line(&both, 0, true);
        let audio_json: Value = serde_json::from_str(audio_line.strip_prefix("load ").unwrap().trim()).unwrap();
        assert!(audio_json["video_url"].is_null());
        assert_eq!(audio_json["audio_url"], "https://rr1.googlevideo.com/a140");
        assert_eq!(audio_json["muxed_url"], "https://rr1.googlevideo.com/muxed18");

        let muxed_only = ResolvedYouTubeStreams {
            video_url: None,
            audio_url: None,
            opus_audio_url: None,
            muxed_url: Some("https://rr1.googlevideo.com/muxed18".into()),
            duration_secs: Some(180),
            title: Some("Ducks".into()),
            user_agent: Some("AndroidUA".into()),
            client_name: None,
            loudness_gain_milli: 1000,
            short_description: None,
            caption_tracks: Vec::new(),
            channel_id: None,
        };
        let mux_line = build_load_command_line(&muxed_only, 0, false);
        let mux_json: Value = serde_json::from_str(mux_line.strip_prefix("load ").unwrap().trim()).unwrap();
        assert!(mux_json["video_url"].is_null());
        assert!(mux_json["audio_url"].is_null());
        assert_eq!(mux_json["muxed_url"], "https://rr1.googlevideo.com/muxed18");
    }

    #[test]
    fn stop_request_flag_toggles_cleanly() {
        let _ = take_stop_requested();
        assert!(!take_stop_requested());
        request_stop();
        assert!(take_stop_requested());
        assert!(!take_stop_requested());
    }

    #[test]
    fn stop_reaps_stubborn_child_and_removes_socket() {
        let dir = std::env::temp_dir().join(format!(
            "quack-yt-reap-test-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let sock = dir.join("youtube-video.sock");
        fs::write(&sock, b"stale").unwrap();

        let child = Command::new("/bin/sh")
            .args(["-c", "trap '' TERM; sleep 30"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let (commands, _rx) = sync_channel(1);

        let started = Instant::now();
        let handle = reap_child_async(
            None,
            ChildProcess {
                child,
                commands,
                seq: 1,
            },
            sock.clone(),
            None,
            true,
        );
        // Spawn itself returns promptly; the reaper must force-kill after ~150 ms and remove sock.
        assert!(started.elapsed() < Duration::from_millis(100));
        handle.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!sock.exists(), "stale socket should be removed after reap");
        // Verify process is actually gone (signal 0 fails with ESRCH).
        let alive = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0;
        assert!(!alive, "stubborn helper pid {pid} should be reaped");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn eos_countdown_progresses_and_triggers_next_or_respects_cancel_and_disabled() {
        use quack_agent::youtube::{FixtureYouTubeProvider, YouTubeVideo, YouTubeViewerBackend};

        let _guard = NATIVE_YT_TEST_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!("quack-yt-eos-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);

        // Bind a closed port so any background resolve_media_streams call fails fast locally.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = listener.local_addr().unwrap().port();
        drop(listener);

        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap()
            .with_innertube_base_url(format!("http://127.0.0.1:{closed_port}"))
            .unwrap(),
        );

        let seen_counts = Arc::new(Mutex::new(Vec::<Option<u8>>::new()));
        let seen_ref = Arc::clone(&seen_counts);
        let yt_wake = Arc::clone(&yt);
        let ui_wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            seen_ref
                .lock()
                .unwrap()
                .push(yt_wake.playback_state().eos_countdown_secs);
        });

        let player = YouTubePlayer::new(
            dir.clone(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.25,
            ui_wake,
        );

        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        yt.set_up_next(vec![YouTubeVideo {
            category: String::new(),
            video_id: "qkLullaby02".into(),
            title: "Lullaby".into(),
            channel: "Quiet".into(),
            channel_id: None,
            duration_secs: 1800,
            thumb_url: "https://i.ytimg.com/vi/qkLullaby02/hqdefault.jpg".into(),
        }]);
        let rev_before = yt.launch_revision();
        let generation = player.0.generation.load(Ordering::Acquire);
        player.handle_eos_with_step(
            generation,
            Some("qkDuckSng01".into()),
            false,
            Duration::from_millis(10),
        );

        // Wait until the countdown triggers `next` -> `play()` (which bumps launch_revision).
        for _ in 0..50 {
            if yt.launch_revision() > rev_before {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(yt.launch_revision() > rev_before);
        let vals = seen_counts.lock().unwrap().clone();
        for expected in [Some(5), Some(4), Some(3), Some(2), Some(1)] {
            assert!(
                vals.contains(&expected),
                "expected countdown step {expected:?} in {vals:?}"
            );
        }

        // Now verify cancel_autoplay stops countdown and transitions to Browsing/Idle.
        let _ = yt.search("duck", 3).await.unwrap();
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        yt.set_up_next(vec![YouTubeVideo {
            category: String::new(),
            video_id: "qkPasta0003".into(),
            title: "Pasta".into(),
            channel: "Kitchen".into(),
            channel_id: None,
            duration_secs: 612,
            thumb_url: "https://i.ytimg.com/vi/qkPasta0003/hqdefault.jpg".into(),
        }]);
        let rev_cancel = yt.launch_revision();
        let gen2 = player.0.generation.load(Ordering::Acquire);
        player.handle_eos_with_step(
            gen2,
            Some("qkDuckSng01".into()),
            false,
            Duration::from_millis(25),
        );
        let _ = yt.control("cancel_autoplay", None).unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(yt.launch_revision(), rev_cancel);
        assert_eq!(yt.playback_state().eos_countdown_secs, None);
        assert_eq!(yt.playback_state().status, YouTubeStatus::Browsing);

        // Verify autoplay_next = false skips countdown and goes straight to Browsing (since last_results non-empty).
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let _ = yt.control("autoplay_off", None).unwrap();
        let rev_off = yt.launch_revision();
        let gen3 = player.0.generation.load(Ordering::Acquire);
        player.handle_eos_with_step(
            gen3,
            Some("qkDuckSng01".into()),
            false,
            Duration::from_millis(10),
        );
        assert_eq!(yt.launch_revision(), rev_off);
        assert_eq!(yt.playback_state().eos_countdown_secs, None);
        assert_eq!(yt.playback_state().status, YouTubeStatus::Browsing);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn eos_followed_by_stopped_keeps_active_until_countdown_clears() {
        use quack_agent::youtube::YouTubeVideo;

        let _guard = NATIVE_YT_TEST_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!(
            "quack-yt-eos-stopped-test-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);

        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(quack_agent::youtube::FixtureYouTubeProvider::default()),
                quack_agent::youtube::YouTubeViewerBackend::MpvYtDlp,
                None,
            )
            .unwrap(),
        );
        let _ = yt.search("duck", 3).await.unwrap();
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        yt.set_up_next(vec![YouTubeVideo {
            category: String::new(),
            video_id: "qkLullaby02".into(),
            title: "Lullaby".into(),
            channel: "Quiet Night".into(),
            channel_id: None,
            duration_secs: 180,
            thumb_url: "https://i.ytimg.com/vi/qkLullaby02/hqdefault.jpg".into(),
        }]);

        let player = YouTubePlayer::new(
            dir.clone(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );

        let gen1 = player.0.generation.load(Ordering::Acquire);
        NATIVE_YT_ACTIVE.store(true, Ordering::Release);
        player.on_event(YouTubePlayerEvent::Eos { pcm_bytes: None }, gen1);
        player.on_event(
            YouTubePlayerEvent::State {
                state: "stopped".into(),
            },
            gen1,
        );
        assert!(is_active(), "EOS countdown must keep NATIVE_YT_ACTIVE true across following stopped event");
        assert_eq!(yt.playback_state().eos_countdown_secs, Some(5));

        // Cancelling autoplay must let finish_eos_without_autoplay clear is_active().
        let _ = yt.control("cancel_autoplay", None).unwrap();
        for _ in 0..40 {
            if !is_active() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!is_active(), "cancelled EOS countdown must clear NATIVE_YT_ACTIVE");
        assert_eq!(yt.playback_state().eos_countdown_secs, None);

        // When autoplay_next is disabled, Eos + stopped clears NATIVE_YT_ACTIVE immediately.
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let _ = yt.control("autoplay_off", None).unwrap();
        let gen2 = player.0.generation.load(Ordering::Acquire);
        NATIVE_YT_ACTIVE.store(true, Ordering::Release);
        player.on_event(YouTubePlayerEvent::Eos { pcm_bytes: None }, gen2);
        player.on_event(
            YouTubePlayerEvent::State {
                state: "stopped".into(),
            },
            gen2,
        );
        assert!(!is_active(), "EOS with autoplay off must clear NATIVE_YT_ACTIVE");
        assert_eq!(yt.playback_state().eos_countdown_secs, None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn youtube_seek_aborts_audio_stream_and_holds_position_against_stale_reports() {
        let _guard = NATIVE_YT_TEST_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!(
            "quack-yt-seek-hold-test-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);

        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(quack_agent::youtube::FixtureYouTubeProvider::default()),
                quack_agent::youtube::YouTubeViewerBackend::MpvYtDlp,
                None,
            )
            .unwrap(),
        );
        let _ = yt.search("duck", 3).await.unwrap();
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        yt.update_playback_progress(Some("qkDuckSng01"), Some(20), Some(180), None, None);

        let audio = audio::Player::headless(48_000);
        let player = YouTubePlayer::new(
            dir.clone(),
            Arc::clone(&yt),
            Some(audio.clone()),
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );
        let gen1 = player.0.generation.load(Ordering::Acquire);
        let stream = Arc::new(audio.open_stream(YOUTUBE_PCM));
        {
            let mut st = lock(&player.0.state);
            st.active_video_id = Some("qkDuckSng01".into());
            st.audio_stream = Some(stream);
        }

        player.on_event(
            YouTubePlayerEvent::Position {
                position_secs: 20,
                duration_secs: 180,
            },
            gen1,
        );

        // Seeking to 75s must abort the queued PCM audio stream immediately and arm seek_hold
        // plus the 800ms PCM seek fence.
        let _ = yt.control("seek", Some(75)).unwrap();
        player.seek(75);
        {
            let st = lock(&player.0.state);
            assert!(
                st.audio_stream.is_none(),
                "seek must abort old YouTube audio stream immediately to prevent yt_audio_drop_sync"
            );
            assert!(
                st.seek_hold.is_some_and(|(target, _)| target == 75),
                "seek must hold target position against stale pre-seek mpv time-pos"
            );
            assert!(st.audio_seek_fence_until.is_some(), "seek must arm PCM seek fence");
        }

        player.on_pcm(gen1, &[1; 1024]);
        assert!(lock(&player.0.state).audio_stream.is_none());

        // A stale pre-seek mpv report (`position_secs=20`) must NOT snap playback back to 20s
        // and must NOT lift the PCM seek fence early!
        player.on_event(
            YouTubePlayerEvent::Position {
                position_secs: 20,
                duration_secs: 180,
            },
            gen1,
        );
        assert_eq!(
            yt.playback_state().position_secs,
            75,
            "stale pre-seek position report (20s) must be ignored while seeking to 75s"
        );
        player.on_pcm(gen1, &[1; 1024]);
        assert!(lock(&player.0.state).audio_stream.is_none(), "stale pre-seek report must keep PCM fenced");
        assert!(lock(&player.0.state).seek_hold.is_some());

        // An immediate (< 250ms) near-target report releases seek_hold yet MUST keep
        // `audio_seek_fence_until` armed until the 250ms minimum floor elapses.
        player.on_event(
            YouTubePlayerEvent::Position {
                position_secs: 76,
                duration_secs: 180,
            },
            gen1,
        );
        assert!(lock(&player.0.state).seek_hold.is_none());
        assert!(
            lock(&player.0.state).audio_seek_fence_until.is_some(),
            "immediate (< 250ms) near-target Position report must not lift PCM fence before floor"
        );
        player.on_pcm(gen1, &[1; 1024]);
        assert!(lock(&player.0.state).audio_stream.is_none());

        // After the minimum 250ms seek fence elapses, an mpv report within 2s of a large jump
        // (76s -> 120s -> report 121s) releases both seek_hold and audio_seek_fence_until early.
        player.seek(120);
        tokio::time::sleep(Duration::from_millis(260)).await;
        player.on_event(
            YouTubePlayerEvent::Position {
                position_secs: 121,
                duration_secs: 180,
            },
            gen1,
        );
        assert!(lock(&player.0.state).seek_hold.is_none());
        assert!(lock(&player.0.state).audio_seek_fence_until.is_none());
        assert_eq!(yt.playback_state().position_secs, 121);
        player.on_pcm(gen1, &[1; 1024]);
        assert!(
            lock(&player.0.state).audio_stream.is_some(),
            "reaching seek target after 250ms floor must un-fence PCM stream immediately"
        );

        // Short <= 2s seek (121s -> 122s): a buffered pre-seek Position report (121s) clears seek_hold
        // yet MUST NOT lift the PCM seek fence early!
        player.seek(122);
        player.on_event(
            YouTubePlayerEvent::Position {
                position_secs: 121,
                duration_secs: 180,
            },
            gen1,
        );
        assert!(lock(&player.0.state).seek_hold.is_none());
        assert!(
            lock(&player.0.state).audio_seek_fence_until.is_some(),
            "<= 2s seek must not release PCM fence early on un-keyed Position report"
        );
        player.on_pcm(gen1, &[1; 1024]);
        assert!(lock(&player.0.state).audio_stream.is_none());

        // Switching to a new video bumps generation while holding state lock; stale gen1 PCM
        // and stale gen1 lifecycle events must be dropped cleanly without clearing replacement.
        let _ = yt.play(Some("qkLullaby02"), None).await.unwrap();
        player.play("qkLullaby02", 0, false);
        assert_ne!(player.0.generation.load(Ordering::Acquire), gen1);
        player.on_pcm(gen1, &[1; 1024]);
        assert!(
            lock(&player.0.state).audio_stream.is_none(),
            "stale gen1 reader must not open audio_stream for replacement video"
        );
        player.on_event(
            YouTubePlayerEvent::Error {
                message: "stale".into(),
            },
            gen1,
        );
        player.on_event(YouTubePlayerEvent::Eos { pcm_bytes: None }, gen1);
        player.on_event(
            YouTubePlayerEvent::State {
                state: "stopped".into(),
            },
            gen1,
        );
        player.record_error(gen1, "qkDuckSng01", "stale");
        assert!(is_active(), "stale gen1 events must not clear NATIVE_YT_ACTIVE");
        assert_eq!(
            lock(&player.0.state).active_video_id.as_deref(),
            Some("qkLullaby02")
        );

        player.seek(81);
        player.pause();
        assert!(lock(&player.0.state).seek_hold.is_none());
        player.seek(86);
        tokio::time::timeout(SEEK_HOLD + Duration::from_secs(1), async {
            while lock(&player.0.state).seek_hold.is_some() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("seek hold expires without another mpv report");

        player.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn eos_countdown_lost_race_to_replacement_play_never_advances_queue_or_clobbers_replacement() {
        use quack_agent::youtube::{FixtureYouTubeProvider, YouTubeVideo, YouTubeViewerBackend};

        let _guard = NATIVE_YT_TEST_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!(
            "quack-yt-eos-race-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Keep in-flight stream resolution pending locally so replacement play stays active
        // without hitting external networks or triggering an early helper binary error.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (_stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            let mut held = Vec::new();
            let mut rx = stop_rx;
            loop {
                tokio::select! {
                    res = listener.accept() => {
                        if let Ok((sock, _)) = res {
                            held.push(sock);
                        }
                    }
                    _ = rx.changed() => break,
                }
            }
        });

        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap()
            .with_innertube_base_url(format!("http://{addr}"))
            .unwrap(),
        );
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        yt.set_up_next(vec![YouTubeVideo {
            category: String::new(),
            video_id: "qkLullaby02".into(),
            title: "Lullaby".into(),
            channel: "Quiet Night".into(),
            channel_id: None,
            duration_secs: 180,
            thumb_url: "https://i.ytimg.com/vi/qkLullaby02/hqdefault.jpg".into(),
        }]);

        let player = YouTubePlayer::new(
            dir.clone(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );

        let gen1 = player.0.generation.load(Ordering::Acquire);
        NATIVE_YT_ACTIVE.store(true, Ordering::Release);
        player.handle_eos_with_step(
            gen1,
            Some("qkDuckSng01".into()),
            false,
            Duration::from_millis(25),
        );
        tokio::time::sleep(Duration::from_millis(35)).await;

        let _ = yt.play(Some("qkPasta0003"), None).await.unwrap();
        let rev_after_replacement = yt.launch_revision();
        player.play("qkPasta0003", 0, false);

        // Wait longer than the full 5 * 25ms countdown so any unraced EOS completion would fire.
        tokio::time::sleep(Duration::from_millis(220)).await;
        assert!(is_active(), "replacement play must keep NATIVE_YT_ACTIVE true");
        assert_eq!(
            lock(&player.0.state).active_video_id.as_deref(),
            Some("qkPasta0003"),
            "lost EOS countdown must never overwrite replacement video"
        );
        assert_eq!(
            yt.playback_state().video_id.as_deref(),
            Some("qkPasta0003"),
            "lost EOS countdown must never call youtube.control(\"next\") over replacement"
        );
        assert_eq!(yt.launch_revision(), rev_after_replacement);

        player.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn eos_countdown_lost_race_to_service_replacement_without_player_play_never_clobbers() {
        use quack_agent::youtube::{FixtureYouTubeProvider, YouTubeVideo, YouTubeViewerBackend};

        let _guard = NATIVE_YT_TEST_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!(
            "quack-yt-eos-service-race-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = listener.local_addr().unwrap().port();
        drop(listener);

        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap()
            .with_innertube_base_url(format!("http://127.0.0.1:{closed_port}"))
            .unwrap(),
        );
        let _ = yt.search("duck", 3).await.unwrap();
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let rev_first = yt.launch_revision();
        let stop_first = yt.stop_revision();
        yt.set_up_next(vec![YouTubeVideo {
            category: String::new(),
            video_id: "qkLullaby02".into(),
            title: "Lullaby".into(),
            channel: "Quiet Night".into(),
            channel_id: None,
            duration_secs: 180,
            thumb_url: "https://i.ytimg.com/vi/qkLullaby02/hqdefault.jpg".into(),
        }]);

        let player = YouTubePlayer::new(
            dir.clone(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );

        // 1. Same-video replay at service level without touching `player` (same video_id and generation)
        // must supersede the paused EOS countdown deterministically after tick 5.
        let (t5_tx, t5_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (rel5_tx, rel5_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let t5_tx_opt = Arc::new(Mutex::new(Some(t5_tx)));
        let rel5_rx = Arc::new(Mutex::new(Some(rel5_rx)));
        *player.0.eos_after_tick_hook.lock().unwrap() = Some(Box::new(move |s| {
            if s == 5
                && let Some(tx) = t5_tx_opt.lock().unwrap().take()
                && let Some(rx) = rel5_rx.lock().unwrap().take()
            {
                tx.send(()).unwrap();
                rx.recv().unwrap();
            }
        }));

        let gen1 = player.0.generation.load(Ordering::Acquire);
        NATIVE_YT_ACTIVE.store(true, Ordering::Release);
        let eos_handle = player
            .handle_eos_with_step_for_test(
                gen1,
                Some("qkDuckSng01".into()),
                Some(rev_first),
                Some(stop_first),
                false,
                Duration::from_millis(2),
            )
            .expect("EOS task should spawn");
        t5_rx.recv().unwrap();

        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let rev_after_replay = yt.launch_revision();
        assert!(rev_after_replay > rev_first);
        rel5_tx.send(()).unwrap();
        eos_handle.await.unwrap();

        assert!(
            is_active(),
            "same-video replay with unchanged player generation must not clear NATIVE_YT_ACTIVE"
        );
        let pb_after_replay = yt.playback_state();
        assert_eq!(pb_after_replay.video_id.as_deref(), Some("qkDuckSng01"));
        assert_eq!(pb_after_replay.status, YouTubeStatus::Playing);
        assert_eq!(pb_after_replay.eos_countdown_secs, None);
        assert_eq!(yt.launch_revision(), rev_after_replay);

        // 2. Deterministic check-to-write `cancel_autoplay` race immediately before tick 4
        // must finish without autoplay and never restore `eos_countdown_secs`.
        let rev_cancel_session = yt.launch_revision();
        let stop_cancel_session = yt.stop_revision();
        let (c_tx, c_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (crel_tx, crel_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let c_tx_opt = Arc::new(Mutex::new(Some(c_tx)));
        let crel_rx = Arc::new(Mutex::new(Some(crel_rx)));
        *player.0.eos_before_tick_hook.lock().unwrap() = Some(Box::new(move |s| {
            if s == 4
                && let Some(tx) = c_tx_opt.lock().unwrap().take()
                && let Some(rx) = crel_rx.lock().unwrap().take()
            {
                tx.send(()).unwrap();
                rx.recv().unwrap();
            }
        }));
        let eos_cancel_handle = player
            .handle_eos_with_step_for_test(
                gen1,
                Some("qkDuckSng01".into()),
                Some(rev_cancel_session),
                Some(stop_cancel_session),
                false,
                Duration::from_millis(2),
            )
            .expect("cancel EOS task should spawn");
        c_rx.recv().unwrap();

        let _ = yt.control("cancel_autoplay", None).unwrap();
        assert_eq!(yt.playback_state().eos_countdown_secs, None);
        crel_tx.send(()).unwrap();
        eos_cancel_handle.await.unwrap();

        assert!(
            !is_active(),
            "cancelled EOS countdown must clear NATIVE_YT_ACTIVE cleanly"
        );
        let pb_after_cancel = yt.playback_state();
        assert_eq!(pb_after_cancel.eos_countdown_secs, None);
        assert_eq!(pb_after_cancel.status, YouTubeStatus::Browsing);
        assert_eq!(yt.launch_revision(), rev_cancel_session);

        player.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn eos_advance_handoff_superseded_by_service_stop_or_replay_never_starts_native_work() {
        use quack_agent::youtube::{FixtureYouTubeProvider, YouTubeVideo, YouTubeViewerBackend};

        let _guard = NATIVE_YT_TEST_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!(
            "quack-yt-eos-advance-handoff-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = listener.local_addr().unwrap().port();
        drop(listener);

        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap()
            .with_innertube_base_url(format!("http://127.0.0.1:{closed_port}"))
            .unwrap(),
        );
        let player = YouTubePlayer::new(
            dir.clone(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );

        // Part A: service stop in the gap between advance_eos_autoplay_if_active and commit_play_locked.
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let rev_a = yt.launch_revision();
        let stop_a = yt.stop_revision();
        yt.set_up_next(vec![YouTubeVideo {
            category: String::new(),
            video_id: "qkLullaby02".into(),
            title: "Lullaby".into(),
            channel: "Quiet Night".into(),
            channel_id: None,
            duration_secs: 180,
            thumb_url: "https://i.ytimg.com/vi/qkLullaby02/hqdefault.jpg".into(),
        }]);
        let (adv_tx, adv_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (rel_tx, rel_rx) = std::sync::mpsc::sync_channel::<()>(1);
        *player.0.eos_after_advance_hook.lock().unwrap() = Some(Box::new(move || {
            adv_tx.send(()).unwrap();
            rel_rx.recv().unwrap();
        }));
        let gen_a = player.0.generation.load(Ordering::Acquire);
        NATIVE_YT_ACTIVE.store(true, Ordering::Release);
        let h_a = player
            .handle_eos_with_step_for_test(
                gen_a,
                Some("qkDuckSng01".into()),
                Some(rev_a),
                Some(stop_a),
                false,
                Duration::from_millis(1),
            )
            .expect("EOS task should spawn");
        adv_rx.recv().unwrap();

        assert!(yt.stop());
        NATIVE_YT_ACTIVE.store(false, Ordering::Release);
        rel_tx.send(()).unwrap();
        h_a.await.unwrap();

        assert_eq!(player.0.generation.load(Ordering::Acquire), gen_a);
        assert!(lock(&player.0.state).active_video_id.is_none());
        assert!(!is_active());
        assert_eq!(yt.playback_state().status, YouTubeStatus::Idle);

        // Part B: service replay in the gap between advance_eos_autoplay_if_active and commit_play_locked
        // must NOT adopt newer revisions, clear replacement countdown, or bump generation.
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let rev_b = yt.launch_revision();
        let stop_b = yt.stop_revision();
        yt.set_up_next(vec![YouTubeVideo {
            category: String::new(),
            video_id: "qkLullaby02".into(),
            title: "Lullaby".into(),
            channel: "Quiet Night".into(),
            channel_id: None,
            duration_secs: 180,
            thumb_url: "https://i.ytimg.com/vi/qkLullaby02/hqdefault.jpg".into(),
        }]);
        let (adv_b_tx, adv_b_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (rel_b_tx, rel_b_rx) = std::sync::mpsc::sync_channel::<()>(1);
        *player.0.eos_after_advance_hook.lock().unwrap() = Some(Box::new(move || {
            adv_b_tx.send(()).unwrap();
            rel_b_rx.recv().unwrap();
        }));
        NATIVE_YT_ACTIVE.store(true, Ordering::Release);
        let h_b = player
            .handle_eos_with_step_for_test(
                gen_a,
                Some("qkDuckSng01".into()),
                Some(rev_b),
                Some(stop_b),
                false,
                Duration::from_millis(1),
            )
            .expect("EOS task should spawn");
        adv_b_rx.recv().unwrap();

        let _ = yt.play(Some("qkLullaby02"), None).await.unwrap();
        let rev_after_same_video_replay = yt.launch_revision();
        yt.set_eos_countdown(Some(3));
        rel_b_tx.send(()).unwrap();
        h_b.await.unwrap();

        assert_eq!(player.0.generation.load(Ordering::Acquire), gen_a);
        let pb_b = yt.playback_state();
        assert_eq!(
            pb_b.video_id.as_deref(),
            Some("qkLullaby02"),
            "superseded handoff must preserve service replay of the same advanced video"
        );
        assert_eq!(yt.launch_revision(), rev_after_same_video_replay);
        assert_eq!(
            pb_b.eos_countdown_secs,
            Some(3),
            "superseded handoff must not clear newer replacement countdown"
        );

        player.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stale_direct_play_and_launch_streams_after_service_replay_or_stop_never_enqueue_load() {
        use quack_agent::youtube::{
            FixtureYouTubeProvider, ResolvedYouTubeStreams, YouTubeViewerBackend,
        };

        let _guard = NATIVE_YT_TEST_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!(
            "quack-yt-direct-launch-fence-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = listener.local_addr().unwrap().port();
        drop(listener);

        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap()
            .with_innertube_base_url(format!("http://127.0.0.1:{closed_port}"))
            .unwrap(),
        );
        let player = YouTubePlayer::new(
            dir.clone(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );

        // 1. Stale UI/cast direct launch pinned to (rev1, stop1) is rejected once same video
        // replays (`rev2 > rev1`), and untracked `play()` fails closed after `stop()`.
        let _ = yt.play(Some("qkLullaby02"), None).await.unwrap();
        let (_pb1, rev1, stop1) = yt.playback_with_revisions();
        let _ = yt.play(Some("qkLullaby02"), None).await.unwrap();
        let (_pb2, rev2, stop2) = yt.playback_with_revisions();
        assert!(rev2 > rev1);
        let gen0 = player.0.generation.load(Ordering::Acquire);
        assert!(
            !player.play_for_revisions("qkLullaby02", 0, false, rev1, stop1),
            "stale direct launch must be rejected after same-video service replay"
        );
        assert_eq!(player.0.generation.load(Ordering::Acquire), gen0);

        assert!(yt.stop());
        NATIVE_YT_ACTIVE.store(false, Ordering::Release);
        player.play("qkLullaby02", 0, false);
        assert_eq!(player.0.generation.load(Ordering::Acquire), gen0);
        assert!(
            !is_active(),
            "direct play() must fail closed when service no longer owns video_id"
        );

        // 2. Active native player whose service session is then replayed with the SAME video
        // must not enqueue `load` or mark NATIVE_YT_VISIBLE in `launch_streams`.
        let _ = yt.play(Some("qkLullaby02"), None).await.unwrap();
        let (_pb_live, rev_live, stop_live) = yt.playback_with_revisions();
        let gen_live = {
            let mut st = lock(&player.0.state);
            player
                .commit_play_locked(&mut st, "qkLullaby02", false, (rev_live, stop_live))
                .expect("commit_play_locked should accept live revisions")
        };
        let child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep dummy child");
        let (tx, rx) = sync_channel::<String>(4);
        {
            let mut st = lock(&player.0.state);
            st.child = Some(ChildProcess {
                child,
                commands: tx,
                seq: 1,
            });
        }
        NATIVE_YT_VISIBLE.store(false, Ordering::Release);

        // Service-level same-video replay inside `launch_before_send_hook` runs AFTER
        // `ensure_child_running` returns Ok and right BEFORE `launch_streams`'s final
        // `run_if_revisions` send gate, leaving `player.0.generation == gen_live`.
        let yt_hook = Arc::clone(&yt);
        let rt_hook = tokio::runtime::Handle::current();
        *player.0.launch_before_send_hook.lock().unwrap() = Some(Box::new(move || {
            std::thread::spawn(move || {
                let _ = rt_hook.block_on(yt_hook.play(Some("qkLullaby02"), None)).unwrap();
            })
            .join()
            .unwrap();
        }));
        let dummy_streams = ResolvedYouTubeStreams {
            video_url: Some("https://192.0.2.50/v.mp4".into()),
            audio_url: Some("https://192.0.2.50/a.m4a".into()),
            opus_audio_url: None,
            muxed_url: None,
            duration_secs: Some(180),
            title: Some("Lullaby".into()),
            user_agent: None,
            client_name: None,
            loudness_gain_milli: 1000,
            short_description: None,
            caption_tracks: Vec::new(),
            channel_id: None,
        };
        let p_launch = player.clone();
        let streams_clone = dummy_streams.clone();
        tokio::task::spawn_blocking(move || {
            p_launch.launch_streams(
                gen_live,
                "qkLullaby02",
                &streams_clone,
                0,
                false,
                (rev_live, stop_live),
            )
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(player.0.generation.load(Ordering::Acquire), gen_live);
        assert!(
            matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)),
            "superseded launch_streams must keep command channel empty without enqueueing load"
        );
        assert!(
            !NATIVE_YT_VISIBLE.load(Ordering::Acquire),
            "superseded launch_streams must never mark NATIVE_YT_VISIBLE"
        );
        let _ = rev2;
        let _ = stop2;

        player.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rejected_helper_and_stale_stdout_eof_never_clear_same_video_replay() {
        use quack_agent::youtube::{FixtureYouTubeProvider, YouTubeViewerBackend};
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        let _guard = NATIVE_YT_TEST_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!(
            "quack-yt-rejected-helper-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let fake_bin = dir.join("fake-video-player.sh");
        fs::write(&fake_bin, "#!/bin/sh\nwhile read -r _; do :; done\n").unwrap();
        #[cfg(unix)]
        fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755)).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = listener.local_addr().unwrap().port();
        drop(listener);

        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap()
            .with_innertube_base_url(format!("http://127.0.0.1:{closed_port}"))
            .unwrap(),
        );
        let player = YouTubePlayer::new(
            dir.clone(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );
        *player.0.video_player_bin_override.lock().unwrap() = Some(fake_bin);

        // Part A: Same-video replay during spawn causes `ensure_child_running` to reject and
        // reap the orphan BEFORE spawning any stdout/stderr/pcm reader threads.
        let _ = yt.play(Some("qkLullaby02"), None).await.unwrap();
        let (_pb1, rev1, stop1) = yt.playback_with_revisions();
        let gen1 = {
            let mut st = lock(&player.0.state);
            player
                .commit_play_locked(&mut st, "qkLullaby02", false, (rev1, stop1))
                .expect("commit_play_locked should accept live (rev1, stop1)")
        };

        let yt_hook = Arc::clone(&yt);
        let rt_hook = tokio::runtime::Handle::current();
        *player.0.spawn_before_install_hook.lock().unwrap() = Some(Box::new(move || {
            std::thread::spawn(move || {
                let _ = rt_hook.block_on(yt_hook.play(Some("qkLullaby02"), None)).unwrap();
            })
            .join()
            .unwrap();
        }));

        let p_spawn = player.clone();
        tokio::task::spawn_blocking(move || {
            p_spawn.ensure_child_running(gen1, "qkLullaby02", false, (rev1, stop1))
        })
        .await
        .unwrap()
        .unwrap();

        {
            let reaper = lock(&player.0.state).reaping.take();
            if let Some(r) = reaper {
                tokio::task::spawn_blocking(move || {
                    let _ = r.join();
                })
                .await
                .unwrap();
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            lock(&player.0.state).child.is_none(),
            "rejected helper must never remain installed in st.child"
        );
        assert!(!lock(&player.0.state).spawning);
        assert!(
            is_active(),
            "rejected helper orphan must not clear NATIVE_YT_ACTIVE while replacement is active"
        );
        let pb2 = yt.playback_state();
        let rev2 = yt.launch_revision();
        let stop2 = yt.stop_revision();
        assert_eq!(pb2.status, YouTubeStatus::Playing);
        assert_eq!(pb2.video_id.as_deref(), Some("qkLullaby02"));
        assert!(rev2 > rev1);

        // Part B: Even an ALREADY-installed helper emitting stale EOS -> State("stopped"), stale PCM,
        // or hitting stdout EOF after a same-video replay (while player.0.generation has not yet
        // been re-committed) must not clear the replay, clear visibility/activity, push stale PCM,
        // or leak the live child handle without reaping.
        let headless_audio = audio::Player::headless(48_000);
        player.set_audio_player(headless_audio);
        let gen2 = {
            let mut st = lock(&player.0.state);
            player
                .commit_play_locked(&mut st, "qkLullaby02", false, (rev2, stop2))
                .expect("commit_play_locked should accept live (rev2, stop2)")
        };
        let installed_child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let installed_pid = installed_child.id();
        let (tx, _rx) = sync_channel::<String>(2);
        {
            let mut st = lock(&player.0.state);
            st.child = Some(ChildProcess {
                child: installed_child,
                commands: tx,
                seq: 99,
            });
        }
        NATIVE_YT_VISIBLE.store(true, Ordering::Release);
        let _ = yt.play(Some("qkLullaby02"), None).await.unwrap();
        let rev3 = yt.launch_revision();
        assert!(rev3 > rev2);
        assert_eq!(player.0.generation.load(Ordering::Acquire), gen2);

        // Stale EOS followed by State("stopped") for superseded (rev2, stop2) must keep active,
        // visible, and active_video_id untouched.
        player.on_event_for_child(
            YouTubePlayerEvent::Eos { pcm_bytes: None },
            gen2,
            Some(99),
            Some("qkLullaby02"),
            Some((rev2, stop2)),
        );
        player.on_event_for_child(
            YouTubePlayerEvent::State {
                state: "stopped".into(),
            },
            gen2,
            Some(99),
            Some("qkLullaby02"),
            Some((rev2, stop2)),
        );
        assert!(
            is_active() && is_visible(),
            "stale EOS -> stopped must not clear NATIVE_YT_ACTIVE or NATIVE_YT_VISIBLE"
        );
        assert_eq!(
            lock(&player.0.state).active_video_id.as_deref(),
            Some("qkLullaby02"),
            "stale EOS -> stopped must preserve active_video_id before replacement commits"
        );
        assert_eq!(yt.playback_state().status, YouTubeStatus::Playing);

        // Stale PCM arriving for superseded (rev2, stop2) must not open or push to audio_stream.
        player.on_pcm_for_child(gen2, Some(99), &[1; 1024]);
        assert!(
            lock(&player.0.state).audio_stream.is_none(),
            "stale PCM after service replay must be dropped"
        );

        // Wrong child_seq must be ignored even if generation matches.
        player.handle_stdout_eof(gen2, 98, "qkLullaby02", (rev2, stop2));
        assert!(
            lock(&player.0.state).child.as_ref().is_some_and(|c| c.seq == 99),
            "EOF from wrong child_seq must be ignored"
        );

        // Matching child_seq schedules reaping of the live handle (preventing helper leak / sock
        // race), while preserving service replay at rev3 and active/visible flags.
        player.handle_stdout_eof(gen2, 99, "qkLullaby02", (rev2, stop2));
        let reaper_eof = {
            let mut st = lock(&player.0.state);
            assert!(st.child.is_none());
            st.reaping.take().expect("handle_stdout_eof must schedule reaper")
        };
        tokio::task::spawn_blocking(move || reaper_eof.join().unwrap())
            .await
            .unwrap();
        let still_alive = unsafe { libc::kill(installed_pid as libc::pid_t, 0) } == 0;
        assert!(
            !still_alive,
            "handle_stdout_eof must reap live helper pid {installed_pid}"
        );
        let pb3 = yt.playback_state();
        assert_eq!(pb3.status, YouTubeStatus::Playing);
        assert_eq!(pb3.video_id.as_deref(), Some("qkLullaby02"));
        assert_eq!(yt.launch_revision(), rev3);
        assert!(
            is_active() && is_visible(),
            "stale stdout EOF must not clear NATIVE_YT_ACTIVE or NATIVE_YT_VISIBLE while rev3 is Playing"
        );

        player.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reap_child_async_never_unlinks_socket_while_replacement_active_or_spawning() {
        use quack_agent::youtube::{FixtureYouTubeProvider, YouTubeViewerBackend};

        let _guard = NATIVE_YT_TEST_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!(
            "quack-yt-sock-guard-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = listener.local_addr().unwrap().port();
        drop(listener);
        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap()
            .with_innertube_base_url(format!("http://127.0.0.1:{closed_port}"))
            .unwrap(),
        );
        let player = YouTubePlayer::new(
            dir.clone(),
            yt,
            None,
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );
        let sock = player.video_sock();
        let spawn_dummy = || {
            let child = Command::new("sleep")
                .arg("30")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let (commands, rx) = sync_channel(1);
            (child, commands, rx)
        };

        // 1. Replacement child active -> reaper must preserve `video_sock`.
        fs::write(&sock, b"active-sock").unwrap();
        let (rep_child, rep_tx, _rep_rx) = spawn_dummy();
        {
            let mut st = lock(&player.0.state);
            st.child = Some(ChildProcess {
                child: rep_child,
                commands: rep_tx,
                seq: 10,
            });
        }
        let (old_c1, old_tx1, _old_rx1) = spawn_dummy();
        let r1 = reap_child_async(
            None,
            ChildProcess {
                child: old_c1,
                commands: old_tx1,
                seq: 9,
            },
            sock.clone(),
            Some(Arc::downgrade(&player.0)),
            true,
        );
        tokio::task::spawn_blocking(move || r1.join().unwrap())
            .await
            .unwrap();
        assert!(sock.exists(), "reaper must not unlink active child's video_sock");

        // 2. Replacement spawn in flight (`spawning = true`) -> reaper must preserve `video_sock`.
        if let Some(mut c) = lock(&player.0.state).child.take() {
            let _ = c.child.kill();
            let _ = c.child.wait();
        }
        lock(&player.0.state).spawning = true;
        let (old_c2, old_tx2, _old_rx2) = spawn_dummy();
        let r2 = reap_child_async(
            None,
            ChildProcess {
                child: old_c2,
                commands: old_tx2,
                seq: 11,
            },
            sock.clone(),
            Some(Arc::downgrade(&player.0)),
            true,
        );
        tokio::task::spawn_blocking(move || r2.join().unwrap())
            .await
            .unwrap();
        assert!(sock.exists(), "reaper must not unlink video_sock while spawning is true");

        // 3. Idle (`child = None && spawning = false`) -> reaper cleans up `video_sock`.
        lock(&player.0.state).spawning = false;
        let (old_c3, old_tx3, _old_rx3) = spawn_dummy();
        let r3 = reap_child_async(
            None,
            ChildProcess {
                child: old_c3,
                commands: old_tx3,
                seq: 12,
            },
            sock.clone(),
            Some(Arc::downgrade(&player.0)),
            true,
        );
        tokio::task::spawn_blocking(move || r3.join().unwrap())
            .await
            .unwrap();
        assert!(!sock.exists(), "idle reaper should remove stale video_sock");

        // 4. Dropped Weak<Inner> owner -> reaper must NOT unlink video_sock without lock check.
        fs::write(&sock, b"dropped-owner-sock").unwrap();
        let dropped_player = YouTubePlayer::new(
            dir.clone(),
            Arc::new(
                YouTubeService::with_backend(
                    Arc::new(FixtureYouTubeProvider::default()),
                    YouTubeViewerBackend::NativeGStreamer,
                    None,
                )
                .unwrap()
                .with_innertube_base_url(format!("http://127.0.0.1:{closed_port}"))
                .unwrap(),
            ),
            None,
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );
        let dead_weak = Arc::downgrade(&dropped_player.0);
        drop(dropped_player);
        let (old_c4, old_tx4, _old_rx4) = spawn_dummy();
        let r4 = reap_child_async(
            None,
            ChildProcess {
                child: old_c4,
                commands: old_tx4,
                seq: 13,
            },
            sock.clone(),
            Some(dead_weak),
            true,
        );
        tokio::task::spawn_blocking(move || r4.join().unwrap())
            .await
            .unwrap();
        assert!(
            sock.exists(),
            "reaper with dropped Weak<Inner> owner must not unlink video_sock unlocked"
        );

        player.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn youtube_events_fenced_atomically_across_mid_handler_same_video_replay() {
        use quack_agent::youtube::FixtureYouTubeProvider;

        let _guard = NATIVE_YT_TEST_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!(
            "quack-yt-event-fence-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = listener.local_addr().unwrap().port();
        drop(listener);
        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(FixtureYouTubeProvider::default()),
                quack_agent::youtube::YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap()
            .with_innertube_base_url(format!("http://127.0.0.1:{closed_port}"))
            .unwrap(),
        );
        yt.set_viewer_ready(true);
        let audio = audio::Player::headless(48_000);
        let player = YouTubePlayer::new(
            dir.clone(),
            Arc::clone(&yt),
            Some(audio.clone()),
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );

        let _ = yt.search("lullaby", 3).await.unwrap();
        let _ = yt.play(Some("qkLullaby02"), None).await.unwrap();
        let (rev1, stop1) = (yt.launch_revision(), yt.stop_revision());
        let gen1 = {
            let mut st = lock(&player.0.state);
            player
                .commit_play_locked(&mut st, "qkLullaby02", false, (rev1, stop1))
                .expect("commit_play_locked should accept rev1")
        };
        {
            let mut st = lock(&player.0.state);
            st.audio_stream = Some(Arc::new(audio.open_stream(YOUTUBE_PCM)));
        }
        NATIVE_YT_VISIBLE.store(true, Ordering::Release);

        // 1. Mid-handler gap BEFORE acquiring playback lock (`event_before_playback_lock_hook`):
        // A same-video service replay committed while `Eos` holds `st` before acquiring `playback`
        // must cause `Eos` to abort without clearing visibility or active_video_id.
        let yt_eos = Arc::clone(&yt);
        let rt = tokio::runtime::Handle::current();
        *player.0.event_before_playback_lock_hook.lock().unwrap() = Some(Box::new(move || {
            std::thread::spawn(move || {
                let _ = rt.block_on(yt_eos.play(Some("qkLullaby02"), None)).unwrap();
            })
            .join()
            .unwrap();
        }));
        player.on_event_for_child(
            YouTubePlayerEvent::Eos { pcm_bytes: None },
            gen1,
            None,
            Some("qkLullaby02"),
            Some((rev1, stop1)),
        );
        let rev2 = yt.launch_revision();
        assert!(rev2 > rev1);
        assert!(is_active() && is_visible(), "pre-lock replay must keep active/visible true across Eos");
        assert_eq!(
            lock(&player.0.state).active_video_id.as_deref(),
            Some("qkLullaby02"),
            "Eos fenced after pre-lock replay must keep active_video_id intact"
        );
        assert!(
            lock(&player.0.state).audio_stream.is_some(),
            "Eos fenced after pre-lock replay must preserve audio_stream"
        );

        // 2. Same pre-lock replay window before `State("stopped")` acquires `playback`:
        let yt_stop = Arc::clone(&yt);
        let rt2 = tokio::runtime::Handle::current();
        *player.0.event_before_playback_lock_hook.lock().unwrap() = Some(Box::new(move || {
            std::thread::spawn(move || {
                let _ = rt2.block_on(yt_stop.play(Some("qkLullaby02"), None)).unwrap();
            })
            .join()
            .unwrap();
        }));
        player.on_event_for_child(
            YouTubePlayerEvent::State {
                state: "stopped".into(),
            },
            gen1,
            None,
            Some("qkLullaby02"),
            Some((rev2, stop1)),
        );
        let rev3 = yt.launch_revision();
        assert!(rev3 > rev2);
        assert!(is_active() && is_visible(), "pre-lock replay must keep active/visible true across stopped");
        assert!(
            lock(&player.0.state).audio_stream.is_some(),
            "stopped fenced after pre-lock replay must preserve audio_stream"
        );

        // 3. In-lock guarantee (`event_in_playback_lock_hook`): while `Eos` and `State("stopped")`
        // mutate player flags, `YouTubeService::playback` stays held so a concurrent `yt.play()`
        // blocks and cannot advance `launch_revision` until after the handler finishes.
        let gen3 = {
            let mut st = lock(&player.0.state);
            player
                .commit_play_locked(&mut st, "qkLullaby02", false, (rev3, stop1))
                .expect("commit_play_locked should accept rev3")
        };
        NATIVE_YT_VISIBLE.store(true, Ordering::Release);
        let replay_completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let replay_completed_hook = Arc::clone(&replay_completed);
        let (spawned_tx, spawned_rx) = std::sync::mpsc::sync_channel(1);
        let yt_hold = Arc::clone(&yt);
        let rt3 = tokio::runtime::Handle::current();
        let replay_handle = Arc::new(Mutex::new(None));
        let replay_handle_hook = Arc::clone(&replay_handle);
        *player.0.event_in_playback_lock_hook.lock().unwrap() = Some(Box::new(move || {
            assert!(
                yt_hold.is_playback_locked(),
                "playback lock must be held deterministically inside Eos flag mutation"
            );
            let h = std::thread::spawn(move || {
                spawned_tx.send(()).unwrap();
                let _ = rt3.block_on(yt_hold.play(Some("qkLullaby02"), None)).unwrap();
                replay_completed_hook.store(true, Ordering::Release);
            });
            spawned_rx.recv().unwrap();
            std::thread::sleep(Duration::from_millis(30));
            assert!(
                !replay_completed.load(Ordering::Acquire),
                "playback lock must stay held continuously inside Eos flag writes"
            );
            *replay_handle_hook.lock().unwrap() = Some(h);
        }));
        player.on_event_for_child(
            YouTubePlayerEvent::Eos { pcm_bytes: None },
            gen3,
            None,
            Some("qkLullaby02"),
            Some((rev3, stop1)),
        );
        if let Some(h) = replay_handle.lock().unwrap().take() {
            tokio::task::spawn_blocking(move || h.join().unwrap())
                .await
                .unwrap();
        }
        let rev4 = yt.launch_revision();
        assert!(rev4 > rev3, "concurrent replay should proceed once Eos releases playback");

        // Same in-lock guarantee for `State("stopped")`:
        let gen4 = {
            let mut st = lock(&player.0.state);
            player
                .commit_play_locked(&mut st, "qkLullaby02", false, (rev4, stop1))
                .expect("commit_play_locked should accept rev4")
        };
        NATIVE_YT_VISIBLE.store(true, Ordering::Release);
        let stop_replay_completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_replay_completed_hook = Arc::clone(&stop_replay_completed);
        let (stop_spawned_tx, stop_spawned_rx) = std::sync::mpsc::sync_channel(1);
        let yt_hold_stop = Arc::clone(&yt);
        let rt4 = tokio::runtime::Handle::current();
        let stop_replay_handle = Arc::new(Mutex::new(None));
        let stop_replay_handle_hook = Arc::clone(&stop_replay_handle);
        *player.0.event_in_playback_lock_hook.lock().unwrap() = Some(Box::new(move || {
            assert!(
                yt_hold_stop.is_playback_locked(),
                "playback lock must be held deterministically inside State(\"stopped\") flag mutation"
            );
            let h = std::thread::spawn(move || {
                stop_spawned_tx.send(()).unwrap();
                let _ = rt4.block_on(yt_hold_stop.play(Some("qkLullaby02"), None)).unwrap();
                stop_replay_completed_hook.store(true, Ordering::Release);
            });
            stop_spawned_rx.recv().unwrap();
            std::thread::sleep(Duration::from_millis(30));
            assert!(
                !stop_replay_completed.load(Ordering::Acquire),
                "playback lock must stay held continuously inside State(\"stopped\") flag writes"
            );
            *stop_replay_handle_hook.lock().unwrap() = Some(h);
        }));
        player.on_event_for_child(
            YouTubePlayerEvent::State {
                state: "stopped".into(),
            },
            gen4,
            None,
            Some("qkLullaby02"),
            Some((rev4, stop1)),
        );
        if let Some(h) = stop_replay_handle.lock().unwrap().take() {
            tokio::task::spawn_blocking(move || h.join().unwrap())
                .await
                .unwrap();
        }
        assert!(yt.launch_revision() > rev4, "concurrent replay should proceed once State(\"stopped\") releases playback");

        player.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn late_first_frame_and_playing_during_eos_countdown_never_restore_visibility() {
        use quack_agent::youtube::FixtureYouTubeProvider;

        let _guard = NATIVE_YT_TEST_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!(
            "quack-yt-eos-firstframe-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = listener.local_addr().unwrap().port();
        drop(listener);
        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(FixtureYouTubeProvider::default()),
                quack_agent::youtube::YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap()
            .with_innertube_base_url(format!("http://127.0.0.1:{closed_port}"))
            .unwrap(),
        );
        yt.set_up_next(vec![quack_agent::youtube::YouTubeVideo {
            category: String::new(),
            video_id: "qkDuckSng01".into(),
            title: "Next".into(),
            channel: "Quack".into(),
            channel_id: None,
            duration_secs: 180,
            thumb_url: "https://i.ytimg.com/vi/qkDuckSng01/hqdefault.jpg".into(),
        }]);
        let _ = yt.play(Some("qkLullaby02"), None).await.unwrap();
        let (rev, stop) = (yt.launch_revision(), yt.stop_revision());

        let player = YouTubePlayer::new(
            dir.clone(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );
        let gen1 = {
            let mut st = lock(&player.0.state);
            player
                .commit_play_locked(&mut st, "qkLullaby02", false, (rev, stop))
                .expect("commit_play_locked should accept live revisions")
        };
        let child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let (tx, _rx) = sync_channel::<String>(2);
        {
            let mut st = lock(&player.0.state);
            st.child = Some(ChildProcess {
                child,
                commands: tx,
                seq: 77,
            });
        }
        NATIVE_YT_VISIBLE.store(true, Ordering::Release);

        // While st.active_video_id is still set BEFORE Eos, active EOS countdown or mismatched
        // service status/video ID must fence both revisioned and true unrevisioned (revs == None)
        // FirstFrame / State events cleanly.
        let _ = yt.control("pause", None).unwrap();
        yt.set_eos_countdown(Some(5));
        NATIVE_YT_VISIBLE.store(false, Ordering::Release);
        for (revs_label, set_unrevisioned) in [("revisioned", false), ("unrevisioned", true)] {
            {
                let mut st = lock(&player.0.state);
                if set_unrevisioned {
                    st.active_launch_revision = None;
                    st.active_stop_revision = None;
                } else {
                    st.active_launch_revision = Some(rev);
                    st.active_stop_revision = Some(stop);
                }
            }
            if set_unrevisioned {
                player.on_event(
                    YouTubePlayerEvent::FirstFrame {
                        width: 1280,
                        height: 720,
                        latency_ms: 40,
                    },
                    gen1,
                );
                player.on_event(
                    YouTubePlayerEvent::State {
                        state: "playing".into(),
                    },
                    gen1,
                );
            } else {
                player.on_event_for_child(
                    YouTubePlayerEvent::FirstFrame {
                        width: 1280,
                        height: 720,
                        latency_ms: 40,
                    },
                    gen1,
                    Some(77),
                    Some("qkLullaby02"),
                    Some((rev, stop)),
                );
                player.on_event_for_child(
                    YouTubePlayerEvent::State {
                        state: "playing".into(),
                    },
                    gen1,
                    Some(77),
                    Some("qkLullaby02"),
                    Some((rev, stop)),
                );
            }
            assert_eq!(yt.playback_state().status, YouTubeStatus::Paused, "{revs_label} playing while paused+EOS");
            assert_eq!(yt.playback_state().eos_countdown_secs, Some(5));
            assert!(!is_visible(), "{revs_label} FirstFrame/playing must stay invisible under EOS countdown");
        }

        let _ = yt.control("resume", None).unwrap();
        for (revs_label, set_unrevisioned) in [("revisioned", false), ("unrevisioned", true)] {
            {
                let mut st = lock(&player.0.state);
                st.paused = false;
                if set_unrevisioned {
                    st.active_launch_revision = None;
                    st.active_stop_revision = None;
                } else {
                    st.active_launch_revision = Some(rev);
                    st.active_stop_revision = Some(stop);
                }
            }
            if set_unrevisioned {
                player.on_event(
                    YouTubePlayerEvent::State {
                        state: "paused".into(),
                    },
                    gen1,
                );
            } else {
                player.on_event_for_child(
                    YouTubePlayerEvent::State {
                        state: "paused".into(),
                    },
                    gen1,
                    Some(77),
                    Some("qkLullaby02"),
                    Some((rev, stop)),
                );
            }
            assert_eq!(yt.playback_state().status, YouTubeStatus::Playing, "{revs_label} paused while playing+EOS");
            assert!(!lock(&player.0.state).paused);
            assert_eq!(yt.playback_state().eos_countdown_secs, Some(5));
        }

        // Unrevisioned mismatched-video check (`qkDuckSng01` in service, player holds `qkLullaby02`, revs == None).
        yt.set_eos_countdown(None);
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        NATIVE_YT_VISIBLE.store(false, Ordering::Release);
        {
            let mut st = lock(&player.0.state);
            st.active_video_id = Some("qkLullaby02".into());
            st.active_launch_revision = None;
            st.active_stop_revision = None;
            st.paused = false;
        }
        player.on_event(
            YouTubePlayerEvent::FirstFrame {
                width: 1280,
                height: 720,
                latency_ms: 40,
            },
            gen1,
        );
        player.on_event(
            YouTubePlayerEvent::State {
                state: "playing".into(),
            },
            gen1,
        );
        player.on_event(
            YouTubePlayerEvent::State {
                state: "paused".into(),
            },
            gen1,
        );
        assert_eq!(yt.playback_state().video_id.as_deref(), Some("qkDuckSng01"));
        assert_eq!(yt.playback_state().status, YouTubeStatus::Playing);
        assert!(!lock(&player.0.state).paused);
        assert!(!is_visible(), "unrevisioned events must reject mismatched active video_id");

        // Service Idle (`yt.stop()`) must reject FirstFrame/playing/paused for both revs == None
        // and matching Some((idle_rev, idle_stop)).
        assert!(yt.stop());
        let (idle_rev, idle_stop) = (yt.launch_revision(), yt.stop_revision());
        NATIVE_YT_VISIBLE.store(false, Ordering::Release);
        for use_matching_revs in [false, true] {
            {
                let mut st = lock(&player.0.state);
                st.active_video_id = Some("qkLullaby02".into());
                st.paused = false;
                if use_matching_revs {
                    st.active_launch_revision = Some(idle_rev);
                    st.active_stop_revision = Some(idle_stop);
                } else {
                    st.active_launch_revision = None;
                    st.active_stop_revision = None;
                }
            }
            let expected = use_matching_revs.then_some((idle_rev, idle_stop));
            player.on_event_for_child(
                YouTubePlayerEvent::FirstFrame {
                    width: 1280,
                    height: 720,
                    latency_ms: 40,
                },
                gen1,
                Some(77),
                Some("qkLullaby02"),
                expected,
            );
            player.on_event_for_child(
                YouTubePlayerEvent::State {
                    state: "playing".into(),
                },
                gen1,
                Some(77),
                Some("qkLullaby02"),
                expected,
            );
            player.on_event_for_child(
                YouTubePlayerEvent::State {
                    state: "paused".into(),
                },
                gen1,
                Some(77),
                Some("qkLullaby02"),
                expected,
            );
            let pb = yt.playback_state();
            assert_eq!(pb.status, YouTubeStatus::Idle);
            assert!(pb.video_id.is_none());
            assert!(!lock(&player.0.state).paused);
            assert!(!is_visible());
        }

        // Restore live playback + up_next + player revisions before exercising EOS countdown.
        let _ = yt.play(Some("qkLullaby02"), None).await.unwrap();
        yt.set_up_next(vec![quack_agent::youtube::YouTubeVideo {
            category: String::new(),
            video_id: "qkDuckSng01".into(),
            title: "Next".into(),
            channel: "Quack".into(),
            channel_id: None,
            duration_secs: 180,
            thumb_url: "https://i.ytimg.com/vi/qkDuckSng01/hqdefault.jpg".into(),
        }]);
        let (rev, stop) = (yt.launch_revision(), yt.stop_revision());
        {
            let mut st = lock(&player.0.state);
            st.active_video_id = Some("qkLullaby02".into());
            st.active_launch_revision = Some(rev);
            st.active_stop_revision = Some(stop);
            st.paused = false;
        }
        NATIVE_YT_ACTIVE.store(true, Ordering::Release);
        NATIVE_YT_VISIBLE.store(true, Ordering::Release);

        // Eos clears visibility and starts 5s EOS countdown on service.
        player.on_event_for_child(
            YouTubePlayerEvent::Eos { pcm_bytes: None },
            gen1,
            Some(77),
            Some("qkLullaby02"),
            Some((rev, stop)),
        );
        assert!(is_active());
        assert!(!is_visible());
        assert_eq!(yt.playback_state().eos_countdown_secs, Some(5));

        // Late render-thread FirstFrame / State("playing") during EOS countdown must NOT restore
        // NATIVE_YT_VISIBLE or clear countdown.
        player.on_event_for_child(
            YouTubePlayerEvent::FirstFrame {
                width: 1280,
                height: 720,
                latency_ms: 40,
            },
            gen1,
            Some(77),
            Some("qkLullaby02"),
            Some((rev, stop)),
        );
        player.on_event_for_child(
            YouTubePlayerEvent::State {
                state: "playing".into(),
            },
            gen1,
            Some(77),
            Some("qkLullaby02"),
            Some((rev, stop)),
        );
        player.on_event(
            YouTubePlayerEvent::FirstFrame {
                width: 1280,
                height: 720,
                latency_ms: 40,
            },
            gen1,
        );
        player.on_event(
            YouTubePlayerEvent::State {
                state: "playing".into(),
            },
            gen1,
        );
        assert!(!is_visible(), "late FirstFrame/playing must never restore visibility during EOS countdown");
        assert_eq!(yt.playback_state().eos_countdown_secs, Some(5));

        player.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn deferred_close_request_is_generation_and_revision_scoped() {
        use quack_agent::youtube::{FixtureYouTubeProvider, YouTubeViewerBackend};

        let _guard = NATIVE_YT_TEST_LOCK.lock().await;
        let _ = take_stop_requested();
        let dir = std::env::temp_dir().join(format!(
            "quack-yt-deferred-close-scope-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap(),
        );
        let player = YouTubePlayer::new(
            dir.clone(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );

        // (a) Replacement generation on player rejects deferred close captured on generation A.
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let (l_a, s_a) = (yt.launch_revision(), yt.stop_revision());
        assert!(player.activate_for_test("qkDuckSng01", l_a, s_a));
        let gen_a = player.active_generation_for_test();
        crate::ui::webview::request_close_youtube();
        let target_a = take_stop_requested_generation().expect("active close must capture gen_a");
        assert_eq!(target_a, gen_a);

        let _ = yt.play(Some("qkLullaby02"), None).await.unwrap();
        let (l_b, s_b) = (yt.launch_revision(), yt.stop_revision());
        assert!(player.activate_for_test("qkLullaby02", l_b, s_b));
        assert!(
            player.stop_for_generation(target_a, |commit| {
                let _ = commit();
            }).is_none(),
            "stale deferred close for gen_a must not stop replacement gen_b"
        );
        assert_eq!(yt.stop_revision(), s_b);
        assert_eq!(yt.playback_state().video_id.as_deref(), Some("qkLullaby02"));
        assert!(is_active());

        // (b) Replacement service revision before player commit also rejects deferred close for gen_b.
        crate::ui::webview::request_close_youtube();
        let target_b = take_stop_requested_generation().expect("active close must capture gen_b");
        let _ = yt.play(Some("qkPasta0003"), None).await.unwrap();
        let (l_c, s_c) = (yt.launch_revision(), yt.stop_revision());
        assert!(
            player.stop_for_generation(target_b, |commit| {
                let _ = commit();
            }).is_none(),
            "deferred close for gen_b must not stop newer service revision l_c"
        );
        assert_eq!(yt.launch_revision(), l_c);
        assert_eq!(yt.stop_revision(), s_c);
        assert_eq!(yt.playback_state().video_id.as_deref(), Some("qkPasta0003"));

        // (c) Voice stop before deferred close runs leaves service Idle without bumping stop_revision again.
        assert!(player.activate_for_test("qkPasta0003", l_c, s_c));
        crate::ui::webview::request_close_youtube();
        let target_c = take_stop_requested_generation().expect("active close must capture gen_c");
        assert!(yt.stop());
        let s_after_voice = yt.stop_revision();
        assert_eq!(s_after_voice, s_c + 1);
        assert!(
            player.stop_for_generation(target_c, |commit| {
                let _ = commit();
            }).is_none(),
            "deferred close after service stop must not bump stop_revision again while Idle"
        );
        assert_eq!(yt.stop_revision(), s_after_voice);

        // (d) Matching live generation + service revisions stop cleanly and advance stop_revision.
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let (l_d, s_d) = (yt.launch_revision(), yt.stop_revision());
        assert!(player.activate_for_test("qkDuckSng01", l_d, s_d));
        crate::ui::webview::request_close_youtube();
        let target_d = take_stop_requested_generation().expect("active close must capture gen_d");
        let stopped_rev = player
            .stop_for_generation(target_d, |commit| {
                let _ = commit();
            })
            .expect("matching generation and service revisions must stop");
        assert_eq!(stopped_rev, s_d + 1);
        assert_eq!(yt.playback_state().status, YouTubeStatus::Idle);
        assert!(!is_active());
        assert!(!request_stop_for_active());
        assert!(take_stop_requested_generation().is_none());

        player.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn revision_transport_controls_require_player_ownership_and_commit_inherits_paused() {
        use quack_agent::youtube::{FixtureYouTubeProvider, YouTubeViewerBackend};

        let _guard = NATIVE_YT_TEST_LOCK.lock().await;
        let _ = take_stop_requested();
        let dir = std::env::temp_dir().join(format!(
            "quack-yt-transport-ownership-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap(),
        );
        let player = YouTubePlayer::new(
            dir.clone(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );

        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let (l_a, s_a) = (yt.launch_revision(), yt.stop_revision());
        assert!(player.activate_for_test("qkDuckSng01", l_a, s_a));
        let cmd_rx = player.install_mock_child_for_test();

        // Advance service to B and pause B before YouTubePlayer commits B.
        let _ = yt.play(Some("qkLullaby02"), None).await.unwrap();
        let (l_b, s_b) = (yt.launch_revision(), yt.stop_revision());
        let _ = yt.control("pause", None).unwrap();
        let c_pause = yt.control_revision();
        assert_eq!(yt.playback_state().status, YouTubeStatus::Paused);

        assert!(!player.pause_for_revisions(l_b, s_b, c_pause));
        assert!(!player.seek_for_revisions(42, l_b, s_b, yt.seek_revision()));
        assert!(
            cmd_rx.try_recv().is_err(),
            "service pause/seek for B must never forward commands to previous helper A"
        );
        assert!(!player.is_paused_for_test());

        let _ = yt.control("play", None).unwrap();
        assert!(!player.resume_for_revisions(l_b, s_b, yt.control_revision()));
        assert!(
            cmd_rx.try_recv().is_err(),
            "service resume for B must never forward commands to previous helper A"
        );

        let _ = yt.control("pause", None).unwrap();
        let c_pause_2 = yt.control_revision();
        assert_eq!(yt.playback_state().status, YouTubeStatus::Paused);

        // Committing B on YouTubePlayer while service is Paused must initialize st.paused = true.
        assert!(player.activate_for_test("qkLullaby02", l_b, s_b));
        assert!(
            player.is_paused_for_test(),
            "committing B while YouTubeService is Paused must initialize player paused=true"
        );
        assert!(player.pause_for_revisions(l_b, s_b, c_pause_2));
        assert!(!player.resume_for_revisions(l_b, s_b, c_pause_2));
        assert!(player.seek_for_revisions(42, l_b, s_b, yt.seek_revision()));

        player.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn in_session_stale_helper_state_and_stale_seek_never_override_newer_controls() {
        use quack_agent::youtube::{FixtureYouTubeProvider, YouTubeViewerBackend};

        let _guard = NATIVE_YT_TEST_LOCK.lock().await;
        let _ = take_stop_requested();
        let dir = std::env::temp_dir().join(format!(
            "quack-yt-in-session-transport-fence-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap(),
        );
        let player = YouTubePlayer::new(
            dir.clone(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );

        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let (l, s) = (yt.launch_revision(), yt.stop_revision());
        assert!(player.activate_for_test("qkDuckSng01", l, s));
        let cmd_rx = player.install_mock_child_for_test();

        // 4A. Pause -> Resume -> late helper State("paused") AND late State("playing") during
        // opposite pending controls must NOT flip service status or `st.paused`.
        let _ = yt.control("pause", None).unwrap();
        let c_pause = yt.control_revision();
        assert!(player.pause_for_revisions(l, s, c_pause));
        assert_eq!(cmd_rx.try_recv().as_deref(), Ok("pause\n"));
        assert!(player.is_paused_for_test());
        let _ = yt.control("resume", None).unwrap();
        let c_resume = yt.control_revision();
        player.inject_helper_state_for_test("playing");
        assert!(
            player.is_paused_for_test(),
            "stale helper playing event before resume_for_revisions must not clear st.paused"
        );
        player.inject_helper_state_for_test("paused");
        assert_eq!(
            yt.playback_state().status,
            YouTubeStatus::Playing,
            "stale helper paused event must never overwrite newer Resume intent"
        );
        assert!(player.resume_for_revisions(l, s, c_resume));
        assert_eq!(cmd_rx.try_recv().as_deref(), Ok("resume\n"));
        assert!(!player.is_paused_for_test());
        assert!(!player.pause_for_revisions(l, s, c_pause));

        // Symmetric check: Resume(sent) -> Pause(pending) -> late State("paused") & State("playing")
        // must preserve service Paused intent and keep `!st.paused` so `pause_for_revisions` sends `pause\n`.
        let _ = yt.control("pause", None).unwrap();
        let c_pause_2 = yt.control_revision();
        player.inject_helper_state_for_test("paused");
        assert!(
            !player.is_paused_for_test(),
            "stale helper paused event before pause_for_revisions must not mark st.paused=true early"
        );
        player.inject_helper_state_for_test("playing");
        assert_eq!(
            yt.playback_state().status,
            YouTubeStatus::Paused,
            "stale helper playing event must never overwrite newer Pause intent"
        );
        assert!(player.pause_for_revisions(l, s, c_pause_2));
        assert_eq!(cmd_rx.try_recv().as_deref(), Ok("pause\n"));
        assert!(player.is_paused_for_test());

        // Same-status stale control_rev checks that fail if `cur_c != expected_control_rev` were removed:
        // (1) Paused (st.paused == true): Resume(c_resume) -> Pause -> Resume(c_r2_same): service is Playing and st.paused == true.
        let _ = yt.control("pause", None).unwrap();
        let _ = yt.control("resume", None).unwrap();
        let c_r2_same = yt.control_revision();
        assert_eq!(yt.playback_state().status, YouTubeStatus::Playing);
        assert!(player.is_paused_for_test());
        assert!(
            !player.resume_for_revisions(l, s, c_resume),
            "stale c_resume must be rejected even when pb.status is Playing and st.paused"
        );
        assert!(cmd_rx.try_recv().is_err());
        assert!(player.is_paused_for_test());
        assert!(player.resume_for_revisions(l, s, c_r2_same));
        assert_eq!(cmd_rx.try_recv().as_deref(), Ok("resume\n"));
        assert!(!player.is_paused_for_test());

        // (2) Playing (!st.paused): Pause(c_pause_2) -> Resume -> Pause(c_p2_same): service is Paused and !st.paused.
        let _ = yt.control("resume", None).unwrap();
        let _ = yt.control("pause", None).unwrap();
        let c_p2_same = yt.control_revision();
        assert_eq!(yt.playback_state().status, YouTubeStatus::Paused);
        assert!(!player.is_paused_for_test());
        assert!(
            !player.pause_for_revisions(l, s, c_pause_2),
            "stale c_pause_2 must be rejected even when pb.status is Paused and !st.paused"
        );
        assert!(cmd_rx.try_recv().is_err());
        assert!(!player.is_paused_for_test());
        assert!(player.pause_for_revisions(l, s, c_p2_same));
        assert_eq!(cmd_rx.try_recv().as_deref(), Ok("pause\n"));
        assert!(player.is_paused_for_test());

        // 4B. Stale seek A (k_a, 10s) must be rejected after newer Lounge seek B (k_b, 90s).
        let _ = yt.control("seek", Some(10)).unwrap();
        let k_a = yt.seek_revision();
        let (_, l2, s2, _, k_b) = yt.control_with_all_revisions("seek", Some(90)).unwrap();
        assert_eq!((l2, s2), (l, s));
        assert!(player.seek_for_revisions(90, l, s, k_b));
        assert_eq!(cmd_rx.try_recv().as_deref(), Ok("seek 90\n"));
        assert!(
            !player.seek_for_revisions(10, l, s, k_a),
            "stale seek snapshot must be rejected once seek_revision advances"
        );
        assert!(
            cmd_rx.try_recv().is_err(),
            "rejected stale seek must send zero commands to helper"
        );
        // Repeated seek check at current k_b succeeds idempotently without duplicate command.
        assert!(player.seek_for_revisions(90, l, s, k_b));
        assert!(cmd_rx.try_recv().is_err());

        player.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn effective_stream_gain_and_loudness_milli_clamp() {
        assert!((track_gain_from_milli(0) - 0.1).abs() < 1e-6);
        assert!((track_gain_from_milli(500) - 0.5).abs() < 1e-6);
        assert!((track_gain_from_milli(1000) - 1.0).abs() < 1e-6);
        assert!((track_gain_from_milli(2500) - 1.0).abs() < 1e-6);

        assert!((effective_stream_gain(false, 0.25, 0.5) - 0.5).abs() < 1e-6);
        assert!((effective_stream_gain(true, 0.25, 0.5) - 0.125).abs() < 1e-6);
    }

    #[cfg(feature = "qa")]
    #[tokio::test]
    async fn track_gain_applied_and_preserved_across_duck_and_unduck() {
        let _guard = NATIVE_YT_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let yt = Arc::new(YouTubeService::with_fixture());
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let (l, s) = (yt.launch_revision(), yt.stop_revision());

        let audio = Player::headless(48_000);
        audio.set_silent_tap(true, 16_384);
        let player = YouTubePlayer::new(
            dir.path().to_path_buf(),
            Arc::clone(&yt),
            Some(audio.clone()),
            tokio::runtime::Handle::current(),
            0.25,
            Arc::new(|| {}),
        );
        assert!(player.activate_for_test("qkDuckSng01", l, s));
        let cmd_rx = player.install_mock_child_for_test();
        let gen1 = player.active_generation_for_test();

        let streams = ResolvedYouTubeStreams {
            video_url: Some("https://rr1.googlevideo.com/v720".into()),
            audio_url: Some("https://rr1.googlevideo.com/a140".into()),
            opus_audio_url: None,
            muxed_url: None,
            duration_secs: Some(185),
            title: Some("Ducks".into()),
            user_agent: Some("QuackTestUA".into()),
            client_name: Some("ANDROID_VR".into()),
            loudness_gain_milli: 500,
            short_description: None,
            caption_tracks: Vec::new(),
            channel_id: None,
        };
        player
            .launch_streams(gen1, "qkDuckSng01", &streams, 0, false, (l, s))
            .unwrap();
        assert!(cmd_rx.try_recv().is_ok());
        assert!((lock(&player.0.state).track_gain - 0.5).abs() < 1e-6);
        assert_eq!(
            lock(&player.0.state).active_client.as_deref(),
            Some("ANDROID_VR")
        );

        // Push 200 ms of constant 16_000 stereo PCM (exceeds 50 ms prebuffer, under 800 ms cap).
        let frame_bytes = [16_000i16.to_le_bytes(), 16_000i16.to_le_bytes()].concat();
        let pcm = frame_bytes.repeat(9_600);
        player.on_pcm(gen1, &pcm);

        // First period ramps 1.0 -> 0.5; second period renders steady at track_gain = 0.5 (~8_000).
        let (hw1, _) = audio.render_frames_with_events(512, 1);
        assert!(hw1.iter().all(|&sample| sample == 0));
        audio.clear_tap();
        let (hw2, _) = audio.render_frames_with_events(512, 1);
        assert!(hw2.iter().all(|&sample| sample == 0));
        let samples_before = audio.tap_samples(0);
        let avg_before =
            samples_before.iter().map(|&v| i64::from(v)).sum::<i64>() / samples_before.len() as i64;
        assert!(
            (7_600..=8_400).contains(&avg_before),
            "expected ~8000 steady PCM at track_gain=0.5, got {avg_before}"
        );

        // Duck -> 0.25 * 0.5 = 0.125 (~2_000).
        player.set_duck(true);
        let (hw3, _) = audio.render_frames_with_events(512, 1);
        assert!(hw3.iter().all(|&sample| sample == 0));
        audio.clear_tap();
        let (hw4, _) = audio.render_frames_with_events(512, 1);
        assert!(hw4.iter().all(|&sample| sample == 0));
        let samples_ducked = audio.tap_samples(0);
        let avg_ducked =
            samples_ducked.iter().map(|&v| i64::from(v)).sum::<i64>() / samples_ducked.len() as i64;
        assert!(
            (1_700..=2_300).contains(&avg_ducked),
            "expected ~2000 steady PCM at duck*track_gain=0.125, got {avg_ducked}"
        );

        // Unduck -> MUST restore track_gain = 0.5 (~8_000), never clobber back to 1.0 (~16_000).
        player.set_duck(false);
        let (hw5, _) = audio.render_frames_with_events(512, 1);
        assert!(hw5.iter().all(|&sample| sample == 0));
        audio.clear_tap();
        let (hw6, _) = audio.render_frames_with_events(512, 1);
        assert!(hw6.iter().all(|&sample| sample == 0));
        let samples_after = audio.tap_samples(0);
        let avg_after =
            samples_after.iter().map(|&v| i64::from(v)).sum::<i64>() / samples_after.len() as i64;
        assert!(
            (7_600..=8_400).contains(&avg_after),
            "unduck must preserve track_gain=0.5 (~8000) instead of resetting to 1.0 (~16000); got {avg_after}"
        );

        player.shutdown();
    }

    #[test]
    fn helper_stderr_scrubs_googlevideo_urls_and_caps_lines() {
        let raw = "ffmpeg: HTTP 403 for https://rr1---sn.googlevideo.com/videoplayback?ip=192.0.2.55&sig=secret while streaming";
        let scrubbed = scrub_helper_stderr(raw);
        assert!(
            scrubbed.contains("HTTP 403"),
            "diagnostic reason must remain: {scrubbed}"
        );
        assert!(
            scrubbed.contains("[url]"),
            "URL must be replaced with [url] placeholder: {scrubbed}"
        );
        assert!(
            !scrubbed.contains("googlevideo.com")
                && !scrubbed.contains("192.0.2.55")
                && !scrubbed.contains("sig=secret")
                && !scrubbed.contains("secret"),
            "stderr scrubber leaked URL host, IP, or signature: {scrubbed}"
        );

        let mut flood = String::new();
        for idx in 0..35 {
            flood.push_str(&format!(
                "warn {idx}: https://rr1---sn.googlevideo.com/videoplayback?ip=192.0.2.55&sig=secret\n"
            ));
        }
        let mut cursor = std::io::Cursor::new(flood.as_bytes());
        let mut emitted = Vec::new();
        let count = drain_helper_stderr(&mut cursor, |line| emitted.push(line.to_string()));
        assert_eq!(count, MAX_STDERR_LOG_LINES);
        assert_eq!(emitted.len(), MAX_STDERR_LOG_LINES);
        assert_eq!(
            cursor.position() as usize,
            flood.len(),
            "stderr drain must read to EOF after hitting the 20-line cap"
        );
        assert!(
            emitted
                .iter()
                .all(|line| !line.contains("192.0.2.55") && !line.contains("secret")),
            "all emitted stderr lines must remain free of IPs and secrets"
        );
    }

    #[test]
    fn libcuda_probe_noise_survives_scrubbing_and_is_classified_expected() {
        for raw in ["[ffmpeg] Cannot load libcuda.so.1", "Cannot load libnvcuvid.so.1"] {
            let cleaned = scrub_helper_stderr(raw);
            assert!(is_expected_helper_stderr_noise(&cleaned), "{raw:?} -> {cleaned:?}");
        }
        for real in [
            "[ffmpeg] tls: Error in the pull function.",
            "Failed to open https://rr1---sn.googlevideo.com/videoplayback",
            "libcuda probe failed with unexpected status",
        ] {
            assert!(!is_expected_helper_stderr_noise(&scrub_helper_stderr(real)), "{real}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mid_stream_error_recovers_with_guard_and_exhausts_budget_on_third_error() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let _guard = NATIVE_YT_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_task = Arc::clone(&hits);
        let gate_armed = Arc::new(AtomicBool::new(false));
        let gate_armed_task = Arc::clone(&gate_armed);
        let gate_release = Arc::new(tokio::sync::Notify::new());
        let gate_release_task = Arc::clone(&gate_release);
        let (hit_tx, mut hit_rx) = tokio::sync::mpsc::unbounded_channel::<usize>();
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    res = listener.accept() => {
                        let Ok((mut sock, _)) = res else { break; };
                        let hits = Arc::clone(&hits_task);
                        let gate_armed = Arc::clone(&gate_armed_task);
                        let gate_release = Arc::clone(&gate_release_task);
                        let hit_tx = hit_tx.clone();
                        tokio::spawn(async move {
                            let mut buf = [0u8; 8192];
                            let n = sock.read(&mut buf).await.unwrap_or(0);
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let body_json = if req.contains("/youtubei/v1/player") {
                                let hit = hits.fetch_add(1, Ordering::AcqRel) + 1;
                                let _ = hit_tx.send(hit);
                                if gate_armed.load(Ordering::Acquire) {
                                    gate_release.notified().await;
                                }
                                serde_json::json!({
                                    "playabilityStatus": { "status": "OK" },
                                    "videoDetails": {
                                        "title": "Duck Song",
                                        "lengthSeconds": "185"
                                    },
                                    "streamingData": {
                                        "adaptiveFormats": [
                                            {
                                                "itag": 136,
                                                "mimeType": "video/mp4; codecs=\"avc1.4d401f\"",
                                                "height": 720,
                                                "fps": 30,
                                                "bitrate": 1_200_000,
                                                "url": format!("https://rr1.googlevideo.com/v-attempt-{hit}")
                                            },
                                            {
                                                "itag": 140,
                                                "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                                                "bitrate": 128_000,
                                                "url": format!("https://rr1.googlevideo.com/a-attempt-{hit}")
                                            }
                                        ]
                                    }
                                })
                            } else {
                                serde_json::json!({})
                            };
                            let bytes = serde_json::to_vec(&body_json).unwrap();
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                bytes.len()
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                            let _ = sock.write_all(&bytes).await;
                        });
                    }
                    _ = &mut shutdown_rx => break,
                }
            }
        });

        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(quack_agent::youtube::FixtureYouTubeProvider::default()),
                quack_agent::youtube::YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap()
            .with_innertube_base_url(format!("http://{addr}"))
            .unwrap(),
        );
        let player = YouTubePlayer::new(
            dir.path().to_path_buf(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );

        // Pre-playback error (before first frame / position > 0) must tear down immediately
        // without consuming recovery budget.
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let (l0, s0) = (yt.launch_revision(), yt.stop_revision());
        assert!(player.activate_for_test("qkDuckSng01", l0, s0));
        let _cmd_rx0 = player.install_mock_child_for_test();
        let seq0 = lock(&player.0.state).child.as_ref().unwrap().seq;
        let gen0 = player.active_generation_for_test();
        player.on_event_for_child(
            YouTubePlayerEvent::Error {
                message: "initial open failed".into(),
            },
            gen0,
            Some(seq0),
            Some("qkDuckSng01"),
            Some((l0, s0)),
        );
        assert!(!lock(&player.0.state).recovering);
        assert!(lock(&player.0.state).recovery_attempts.is_empty());
        assert!(!is_active());

        // Start a real session, populate stream_cache via resolve_media_streams (hit #1),
        // load into mock helper, and advance mid-playback to 47 s.
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let (l, s) = (yt.launch_revision(), yt.stop_revision());
        assert!(player.activate_for_test("qkDuckSng01", l, s));
        let cmd_rx = player.install_mock_child_for_test();
        let child_seq = lock(&player.0.state).child.as_ref().unwrap().seq;
        let gen1 = player.active_generation_for_test();

        let initial_streams = yt.resolve_media_streams("qkDuckSng01").await.unwrap();
        assert_eq!(hit_rx.recv().await, Some(1));
        player
            .launch_streams(gen1, "qkDuckSng01", &initial_streams, 0, false, (l, s))
            .unwrap();
        let initial_cmd = cmd_rx.try_recv().expect("initial load command");
        assert!(initial_cmd.contains("v-attempt-1"));

        player.on_event_for_child(
            YouTubePlayerEvent::FirstFrame {
                width: 1280,
                height: 720,
                latency_ms: 120,
            },
            gen1,
            Some(child_seq),
            Some("qkDuckSng01"),
            Some((l, s)),
        );
        player.on_event_for_child(
            YouTubePlayerEvent::Position {
                position_secs: 47,
                duration_secs: 185,
            },
            gen1,
            Some(child_seq),
            Some("qkDuckSng01"),
            Some((l, s)),
        );
        assert!(is_active() && is_visible());

        // 1st mid-stream Error: hold server response behind gate to deterministically verify
        // recovering guard and trailing State("stopped") suppression.
        gate_armed.store(true, Ordering::Release);
        player.on_event_for_child(
            YouTubePlayerEvent::Error {
                message: "HTTP 403 mid-stream".into(),
            },
            gen1,
            Some(child_seq),
            Some("qkDuckSng01"),
            Some((l, s)),
        );
        assert!(
            lock(&player.0.state).recovering,
            "mid-stream error must enter recovering state"
        );
        assert!(
            is_active() && is_visible(),
            "mid-stream error must keep NATIVE_YT_ACTIVE and NATIVE_YT_VISIBLE intact"
        );

        // Trailing State("stopped") emitted right after error by quack-video-player.c MUST NOT
        // tear down the active session while recovering == true.
        player.on_event_for_child(
            YouTubePlayerEvent::State {
                state: "stopped".into(),
            },
            gen1,
            Some(child_seq),
            Some("qkDuckSng01"),
            Some((l, s)),
        );
        assert!(lock(&player.0.state).recovering);
        assert!(
            is_active() && is_visible(),
            "trailing stopped during recovery must not clear NATIVE_YT_ACTIVE or NATIVE_YT_VISIBLE"
        );
        assert_eq!(
            lock(&player.0.state).active_video_id.as_deref(),
            Some("qkDuckSng01")
        );

        // Wait until recovery hits the fake server (proving invalidate_stream_cache evicted hit #1).
        let second_hit = tokio::time::timeout(Duration::from_secs(5), hit_rx.recv())
            .await
            .expect("recovery must re-resolve stream after cache invalidation");
        assert_eq!(second_hit, Some(2));

        gate_armed.store(false, Ordering::Release);
        gate_release.notify_one();

        let rec1_cmd = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(cmd) = cmd_rx.try_recv() {
                    return cmd;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("1st recovery must send load command");
        let rec1_json: Value =
            serde_json::from_str(rec1_cmd.strip_prefix("load ").unwrap().trim()).unwrap();
        assert_eq!(rec1_json["start_pos"], 47);
        assert_eq!(
            rec1_json["video_url"],
            "https://rr1.googlevideo.com/v-attempt-2"
        );
        assert!(!lock(&player.0.state).recovering);
        assert!(is_active() && is_visible());

        // 2nd mid-stream Error within 60 s also recovers cleanly at 47 s.
        player.on_event_for_child(
            YouTubePlayerEvent::Error {
                message: "HTTP 403 second drop".into(),
            },
            gen1,
            Some(child_seq),
            Some("qkDuckSng01"),
            Some((l, s)),
        );
        let third_hit = tokio::time::timeout(Duration::from_secs(5), hit_rx.recv())
            .await
            .expect("2nd recovery must re-resolve stream");
        assert_eq!(third_hit, Some(3));
        let rec2_cmd = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(cmd) = cmd_rx.try_recv() {
                    return cmd;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("2nd recovery must send load command");
        let rec2_json: Value =
            serde_json::from_str(rec2_cmd.strip_prefix("load ").unwrap().trim()).unwrap();
        assert_eq!(rec2_json["start_pos"], 47);
        assert_eq!(
            rec2_json["video_url"],
            "https://rr1.googlevideo.com/v-attempt-3"
        );
        assert!(!lock(&player.0.state).recovering);
        assert_eq!(
            lock(&player.0.state).recovery_attempts.len(),
            MAX_RECOVERIES_PER_WINDOW
        );

        // 3rd mid-stream Error within 60 s exhausts recovery budget and tears down cleanly.
        player.on_event_for_child(
            YouTubePlayerEvent::Error {
                message: "HTTP 403 third drop".into(),
            },
            gen1,
            Some(child_seq),
            Some("qkDuckSng01"),
            Some((l, s)),
        );
        assert!(!lock(&player.0.state).recovering);
        assert!(!is_active(), "3rd error within 60 s must clear NATIVE_YT_ACTIVE");
        assert!(!is_visible(), "3rd error within 60 s must clear NATIVE_YT_VISIBLE");
        assert!(lock(&player.0.state).active_video_id.is_none());
        assert_eq!(yt.playback_state().status, YouTubeStatus::Idle);
        assert!(cmd_rx.try_recv().is_err());
        assert_eq!(hits.load(Ordering::Acquire), 3);

        let _ = shutdown_tx.send(());
        player.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn position_near_eos_prewarms_up_next_stream_once_and_stop_resets_guards() {
        use quack_agent::youtube::{FixtureYouTubeProvider, YouTubeVideo, YouTubeViewerBackend};
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let _guard = NATIVE_YT_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let prewarm_hits = Arc::new(AtomicUsize::new(0));
        let prewarm_hits_task = Arc::clone(&prewarm_hits);
        let (prewarm_tx, mut prewarm_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    res = listener.accept() => {
                        let Ok((mut sock, _)) = res else { break; };
                        let hits = Arc::clone(&prewarm_hits_task);
                        let tx = prewarm_tx.clone();
                        tokio::spawn(async move {
                            let mut buf = [0u8; 8192];
                            let n = sock.read(&mut buf).await.unwrap_or(0);
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let body_json = if req.contains("/youtubei/v1/player") {
                                if req.contains("\"qkLullaby02\"") {
                                    hits.fetch_add(1, Ordering::AcqRel);
                                    let _ = tx.send(());
                                }
                                serde_json::json!({
                                    "playabilityStatus": { "status": "OK" },
                                    "videoDetails": {
                                        "title": "Lullaby",
                                        "lengthSeconds": "180"
                                    },
                                    "streamingData": {
                                        "adaptiveFormats": [
                                            {
                                                "itag": 136,
                                                "mimeType": "video/mp4; codecs=\"avc1.4d401f\"",
                                                "height": 720,
                                                "fps": 30,
                                                "bitrate": 1_200_000,
                                                "url": "https://rr1.googlevideo.com/lullaby-v"
                                            },
                                            {
                                                "itag": 140,
                                                "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                                                "bitrate": 128_000,
                                                "url": "https://rr1.googlevideo.com/lullaby-a"
                                            }
                                        ]
                                    }
                                })
                            } else {
                                serde_json::json!({})
                            };
                            let bytes = serde_json::to_vec(&body_json).unwrap();
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                bytes.len()
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                            let _ = sock.write_all(&bytes).await;
                        });
                    }
                    _ = &mut shutdown_rx => break,
                }
            }
        });

        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap()
            .with_innertube_base_url(format!("http://{addr}"))
            .unwrap(),
        );
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        yt.set_up_next(vec![YouTubeVideo {
            category: String::new(),
            video_id: "qkLullaby02".into(),
            title: "Lullaby".into(),
            channel: "Quiet Night".into(),
            channel_id: None,
            duration_secs: 180,
            thumb_url: "https://i.ytimg.com/vi/qkLullaby02/hqdefault.jpg".into(),
        }]);
        let (l, s) = (yt.launch_revision(), yt.stop_revision());

        let player = YouTubePlayer::new(
            dir.path().to_path_buf(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );
        assert!(player.activate_for_test("qkDuckSng01", l, s));
        let gen1 = player.active_generation_for_test();

        // Position earlier than duration - 15s must NOT trigger pre-warming.
        player.on_event_for_child(
            YouTubePlayerEvent::Position {
                position_secs: 100,
                duration_secs: 185,
            },
            gen1,
            None,
            Some("qkDuckSng01"),
            Some((l, s)),
        );
        assert!(lock(&player.0.state).prewarmed_video_id.is_none());
        assert_eq!(prewarm_hits.load(Ordering::Acquire), 0);

        // Position within 15s of EOS (duration >= 20s) pre-warms up_next.first() once.
        player.on_event_for_child(
            YouTubePlayerEvent::Position {
                position_secs: 170,
                duration_secs: 185,
            },
            gen1,
            None,
            Some("qkDuckSng01"),
            Some((l, s)),
        );
        assert_eq!(
            lock(&player.0.state).prewarmed_video_id.as_deref(),
            Some("qkLullaby02")
        );
        tokio::time::timeout(Duration::from_secs(5), prewarm_rx.recv())
            .await
            .expect("up_next stream must be pre-warmed near EOS")
            .unwrap();
        assert_eq!(prewarm_hits.load(Ordering::Acquire), 1);

        // Subsequent Position ticks for the same up_next head must not re-trigger pre-warming.
        player.on_event_for_child(
            YouTubePlayerEvent::Position {
                position_secs: 175,
                duration_secs: 185,
            },
            gen1,
            None,
            Some("qkDuckSng01"),
            Some((l, s)),
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(prewarm_hits.load(Ordering::Acquire), 1);

        // Explicit stop() must clear recovering, had_first_frame, and prewarmed_video_id.
        player.stop();
        {
            let st = lock(&player.0.state);
            assert!(!st.recovering);
            assert!(!st.had_first_frame);
            assert!(st.prewarmed_video_id.is_none());
        }

        let _ = shutdown_tx.send(());
        player.shutdown();
    }

    #[tokio::test]
    async fn sponsorblock_auto_skip_fires_once_and_never_loops_on_manual_seek_back() {
        let _guard = NATIVE_YT_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let yt = Arc::new(YouTubeService::with_fixture());
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let (l, s) = (yt.launch_revision(), yt.stop_revision());

        let player = YouTubePlayer::new(
            dir.path().to_path_buf(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );
        assert!(player.activate_for_test("qkDuckSng01", l, s));
        let cmd_rx = player.install_mock_child_for_test();
        let child_seq = lock(&player.0.state).child.as_ref().unwrap().seq;
        let gen1 = player.active_generation_for_test();

        *player.0.test_sponsor_segments.lock().unwrap() = vec![
            ("intro".into(), 0, 10),
            ("sponsor".into(), 15, 16), // degenerate <= 1 s segment must be ignored
            ("sponsor".into(), 30, 65),
        ];

        // Non-sponsor category ("intro") must NOT auto-skip.
        player.on_event_for_child(
            YouTubePlayerEvent::Position {
                position_secs: 5,
                duration_secs: 185,
            },
            gen1,
            Some(child_seq),
            Some("qkDuckSng01"),
            Some((l, s)),
        );
        assert!(cmd_rx.try_recv().is_err());

        // Degenerate 1 s sponsor segment must NOT auto-skip.
        player.on_event_for_child(
            YouTubePlayerEvent::Position {
                position_secs: 15,
                duration_secs: 185,
            },
            gen1,
            Some(child_seq),
            Some("qkDuckSng01"),
            Some((l, s)),
        );
        assert!(cmd_rx.try_recv().is_err());

        // Entering the real "sponsor" segment [30, 65) issues `seek 65\n` and updates service position.
        player.on_event_for_child(
            YouTubePlayerEvent::Position {
                position_secs: 32,
                duration_secs: 185,
            },
            gen1,
            Some(child_seq),
            Some("qkDuckSng01"),
            Some((l, s)),
        );
        assert_eq!(cmd_rx.try_recv().ok().as_deref(), Some("seek 65\n"));
        assert_eq!(yt.playback_state().position_secs, 65);
        assert!(lock(&player.0.state)
            .skipped_sponsor_segments
            .contains(&("qkDuckSng01".to_string(), 30, 65)));

        // Helper reports landing at 65 (clears seek_hold).
        player.on_event_for_child(
            YouTubePlayerEvent::Position {
                position_secs: 65,
                duration_secs: 185,
            },
            gen1,
            Some(child_seq),
            Some("qkDuckSng01"),
            Some((l, s)),
        );
        assert!(cmd_rx.try_recv().is_err());

        // User manually seeks back inside [30, 65) to inspect the sponsor: MUST NOT re-skip!
        player.seek(35);
        assert_eq!(cmd_rx.try_recv().ok().as_deref(), Some("seek 35\n"));
        player.on_event_for_child(
            YouTubePlayerEvent::Position {
                position_secs: 35,
                duration_secs: 185,
            },
            gen1,
            Some(child_seq),
            Some("qkDuckSng01"),
            Some((l, s)),
        );
        player.on_event_for_child(
            YouTubePlayerEvent::Position {
                position_secs: 42,
                duration_secs: 185,
            },
            gen1,
            Some(child_seq),
            Some("qkDuckSng01"),
            Some((l, s)),
        );
        assert!(
            cmd_rx.try_recv().is_err(),
            "manual seek back into an already-skipped sponsor segment must not loop"
        );
        assert_eq!(yt.playback_state().position_secs, 42);

        // Stopping clears skipped_sponsor_segments cleanly.
        player.stop();
        assert!(lock(&player.0.state).skipped_sponsor_segments.is_empty());
        player.shutdown();
    }

    #[tokio::test]
    async fn audio_only_toggle_reloads_at_last_position_and_keeps_playback_alive() {
        let _guard = NATIVE_YT_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let yt = Arc::new(YouTubeService::with_fixture());
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let (l, s) = (yt.launch_revision(), yt.stop_revision());

        let player = YouTubePlayer::new(
            dir.path().to_path_buf(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );
        assert!(player.activate_for_test("qkDuckSng01", l, s));
        let cmd_rx = player.install_mock_child_for_test();
        let child_seq = lock(&player.0.state).child.as_ref().unwrap().seq;
        let gen1 = player.active_generation_for_test();

        let streams = ResolvedYouTubeStreams {
            video_url: Some("https://rr1.googlevideo.com/v720".into()),
            audio_url: Some("https://rr1.googlevideo.com/a140".into()),
            opus_audio_url: None,
            muxed_url: Some("https://rr1.googlevideo.com/muxed18".into()),
            duration_secs: Some(185),
            title: Some("Ducks".into()),
            user_agent: Some("QuackTestUA".into()),
            client_name: Some("IOS_PRODUCER".into()),
            loudness_gain_milli: 1000,
            short_description: None,
            caption_tracks: Vec::new(),
            channel_id: None,
        };
        player
            .launch_streams(gen1, "qkDuckSng01", &streams, 0, false, (l, s))
            .unwrap();
        let initial_load = cmd_rx.try_recv().expect("initial load command");
        let initial_json: Value =
            serde_json::from_str(initial_load.strip_prefix("load ").unwrap().trim()).unwrap();
        assert_eq!(initial_json["audio_only"], false);
        assert_eq!(initial_json["video_url"], "https://rr1.googlevideo.com/v720");

        player.on_event_for_child(
            YouTubePlayerEvent::FirstFrame {
                width: 1280,
                height: 720,
                latency_ms: 95,
            },
            gen1,
            Some(child_seq),
            Some("qkDuckSng01"),
            Some((l, s)),
        );
        player.on_event_for_child(
            YouTubePlayerEvent::Position {
                position_secs: 47,
                duration_secs: 185,
            },
            gen1,
            Some(child_seq),
            Some("qkDuckSng01"),
            Some((l, s)),
        );
        assert!(is_active() && is_visible());

        // Toggle into audio-only mid-stream: reloads at 47 s with audio_only: true and drops video_url.
        player.set_audio_only(true);
        let reload_cmd = cmd_rx.try_recv().expect("audio-only reload command");
        let reload_json: Value =
            serde_json::from_str(reload_cmd.strip_prefix("load ").unwrap().trim()).unwrap();
        assert_eq!(reload_json["audio_only"], true);
        assert_eq!(reload_json["start_pos"], 47);
        assert!(reload_json["video_url"].is_null());
        assert_eq!(reload_json["audio_url"], "https://rr1.googlevideo.com/a140");
        assert!(is_active(), "audio-only toggle must keep playback alive");
        assert!(!is_visible(), "audio-only toggle must clear video visibility");
        assert!(lock(&player.0.state).had_first_frame, "had_first_frame preserved for recovery");
        assert!(yt.playback_state().audio_only);

        // Toggle back to video via service + sync_from_service reconciliation.
        let _ = yt.set_audio_only(false);
        player.sync_from_service();
        let video_reload_cmd = cmd_rx.try_recv().expect("video resume reload command");
        let video_json: Value =
            serde_json::from_str(video_reload_cmd.strip_prefix("load ").unwrap().trim()).unwrap();
        assert_eq!(video_json["audio_only"], false);
        assert_eq!(video_json["start_pos"], 47);
        assert_eq!(video_json["video_url"], "https://rr1.googlevideo.com/v720");
        assert_eq!(video_json["audio_url"], "https://rr1.googlevideo.com/a140");
        assert!(is_active() && is_visible());

        player.shutdown();
    }

    #[tokio::test]
    async fn kids_monotonic_budget_cap_and_bedtime_stop_playback_and_record_watch_history() {
        use quack_agent::youtube::FixtureYouTubeProvider;
        use quack_agent::youtube_policy::{
            AllowedYouTubeChannel, RoomYouTubePolicy, YouTubePolicyUpdate,
        };
        use std::sync::atomic::{AtomicU8, AtomicUsize};

        let _yt_lock = NATIVE_YT_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(FixtureYouTubeProvider::default()),
                quack_agent::youtube::YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap(),
        );
        let hour = Arc::new(AtomicU8::new(14));
        let hour_c = Arc::clone(&hour);
        let policy = Arc::new(
            YouTubePolicyStore::in_memory("kids-room".into()).with_clock(Arc::new(move || {
                (2026, 20261208, hour_c.load(Ordering::Acquire))
            })),
        );
        let channel_id = "UC1234567890123456789012";
        policy
            .apply_owner_update(YouTubePolicyUpdate {
                household_allowlist: Some(vec![
                    AllowedYouTubeChannel::validated(channel_id, "Duck Kids").unwrap(),
                ]),
                room: Some(RoomYouTubePolicy {
                    kids_mode_enabled: true,
                    daily_limit_mins: 1, // 60 seconds
                    bedtime_start_hour: 20,
                    bedtime_end_hour: 7,
                    count_audio_only_towards_limit: false,
                    ..Default::default()
                }),
                unlock_today: Some(false),
                reset_used_today: Some(true),
            })
            .unwrap();
        // Pre-seed 52 s watched today (8 s remaining before the 60 s daily cap).
        assert_eq!(policy.record_monotonic_watch_secs(52, false), None);

        let history = Arc::new(YouTubeHistoryStore::in_memory());
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_c = Arc::clone(&wakes);
        let player = YouTubePlayer::new(
            dir.path().to_path_buf(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(move || {
                wakes_c.fetch_add(1, Ordering::AcqRel);
            }),
        )
        .with_policy_and_history(Arc::clone(&policy), Arc::clone(&history));

        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let (l, s) = (yt.launch_revision(), yt.stop_revision());
        assert!(player.activate_for_test("qkDuckSng01", l, s));
        let _cmd_rx = player.install_mock_child_for_test();
        let (gen1, child_seq) = {
            let mut st = lock(&player.0.state);
            st.active_channel_id = Some(channel_id.to_string());
            st.last_budget_tick = Some(Instant::now() - Duration::from_secs(4));
            (
                player.0.generation.load(Ordering::Acquire),
                st.child.as_ref().unwrap().seq,
            )
        };

        // 1. Sub-15s progress tick adds 4 monotonic seconds (56/60s) and does not save history yet.
        player.on_event_for_child(
            YouTubePlayerEvent::Position {
                position_secs: 10,
                duration_secs: 240,
            },
            gen1,
            Some(child_seq),
            Some("qkDuckSng01"),
            Some((l, s)),
        );
        assert!(is_active());
        assert_eq!(yt.playback_state().status, YouTubeStatus::Playing);
        assert!(
            history.latest().is_none(),
            "position delta < 15s should not trigger periodic history save"
        );
        assert_eq!(policy.snapshot().status.used_secs_today, 56);

        // 2. >= 15s delta records watch history while still within budget (58/60s).
        {
            let mut st = lock(&player.0.state);
            st.last_budget_tick = Some(Instant::now() - Duration::from_secs(2));
        }
        player.on_event_for_child(
            YouTubePlayerEvent::Position {
                position_secs: 18,
                duration_secs: 240,
            },
            gen1,
            Some(child_seq),
            Some("qkDuckSng01"),
            Some((l, s)),
        );
        let saved = history
            .latest()
            .expect("delta >= 15s must persist watch history");
        assert_eq!(saved.video_id, "qkDuckSng01");
        assert_eq!(saved.position_secs, 18);
        assert_eq!(saved.duration_secs, 240);
        assert_eq!(saved.channel_id.as_deref(), Some(channel_id));
        assert!(!saved.audio_only);
        assert_eq!(policy.snapshot().status.used_secs_today, 58);

        // 3. Paused playback records history on pause and consumes zero daily budget.
        {
            let mut st = lock(&player.0.state);
            st.last_reported_pos_secs = Some(22);
        }
        player.pause();
        assert_eq!(history.latest().unwrap().position_secs, 22);
        player.on_event_for_child(
            YouTubePlayerEvent::Position {
                position_secs: 22,
                duration_secs: 240,
            },
            gen1,
            Some(child_seq),
            Some("qkDuckSng01"),
            Some((l, s)),
        );
        assert_eq!(
            policy.snapshot().status.used_secs_today,
            58,
            "paused playback must not consume daily watch budget"
        );

        // 4. Resume and tick 3 more monotonic seconds (61 >= 60s): stops player + service cleanly.
        player.resume();
        {
            let mut st = lock(&player.0.state);
            st.last_budget_tick = Some(Instant::now() - Duration::from_secs(3));
        }
        let wakes_before = wakes.load(Ordering::Acquire);
        player.on_event_for_child(
            YouTubePlayerEvent::Position {
                position_secs: 25,
                duration_secs: 240,
            },
            gen1,
            Some(child_seq),
            Some("qkDuckSng01"),
            Some((l, s)),
        );
        assert!(
            !is_active(),
            "daily budget cap must stop native YouTube playback immediately"
        );
        assert_eq!(
            yt.playback_state().status,
            YouTubeStatus::Idle,
            "daily budget cap must transition YouTubeService to Idle"
        );
        assert!(
            lock(&player.0.state).child.is_none(),
            "daily budget cap must reap quack-video-player child"
        );
        assert!(wakes.load(Ordering::Acquire) > wakes_before);
        assert_eq!(
            policy.blocked_reason(false, false).as_deref(),
            Some("daily_limit")
        );
        assert_eq!(
            history.latest().unwrap().position_secs,
            25,
            "budget-cap stop must persist final playback position to watch history"
        );

        // 5. Bedtime enforcement also stops active playback even with remaining daily budget.
        policy
            .apply_owner_update(YouTubePolicyUpdate {
                reset_used_today: Some(true),
                ..Default::default()
            })
            .unwrap();
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let (l2, s2) = (yt.launch_revision(), yt.stop_revision());
        assert!(player.activate_for_test("qkDuckSng01", l2, s2));
        let _cmd_rx2 = player.install_mock_child_for_test();
        let (gen2, child_seq2) = {
            let st = lock(&player.0.state);
            (
                player.0.generation.load(Ordering::Acquire),
                st.child.as_ref().unwrap().seq,
            )
        };
        hour.store(21, Ordering::Release); // inside 20..7 bedtime window
        player.on_event_for_child(
            YouTubePlayerEvent::Position {
                position_secs: 4,
                duration_secs: 240,
            },
            gen2,
            Some(child_seq2),
            Some("qkDuckSng01"),
            Some((l2, s2)),
        );
        assert!(!is_active(), "bedtime window must stop playback immediately");
        assert_eq!(yt.playback_state().status, YouTubeStatus::Idle);
        assert_eq!(
            policy.blocked_reason(false, false).as_deref(),
            Some("bedtime")
        );

        player.shutdown();
    }
}
