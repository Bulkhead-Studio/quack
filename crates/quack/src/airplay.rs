// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! AirPlay receiver: the companion runs UxPlay as a child and stays the
//! only owner of the speaker. UxPlay never opens ALSA (the q6asm DSP refuses writes that do not
//! start with whole periods): its GStreamer audio sink is `fdsink fd=3`, raw PCM (S16LE,
//! 44.1 kHz, stereo) on a pipe read here into a mixer stream with its own gain, ducked while the
//! character listens, thinks, speaks or rings.
//!
//! Our patch (tools/airplay/uxplay-1.73.7-home-companion.patch, option `-hc <dir>`) adds `@hc …` lines
//! to UxPlay's stdout: the sender's name, its volume slider, the DACP identity for the remote,
//! title/artist/album, the cover art (a file in `<dir>`) and the end of the session. With it
//! UxPlay leaves the samples alone: the slider becomes the companion's own volume, the one of
//! the Vol± keys and the screen's bar.
//!
//! The sender's transport (pause, next, previous, volume steps) is DACP: the sender announces
//! `iTunes_Ctrl_<DACP-ID>._dacp._tcp` over mDNS (resolved through the system's avahi-daemon
//! with `busctl`), and takes `GET /ctrl-int/1/<command>` with the `Active-Remote` header.
//!
//! A stream exists only while audio flows: it opens on the first data and is finished after
//! `IDLE_CLOSE` without any (pause, end of the session), so the pcm can close again; the same
//! two moments are "playing" and "paused" for the screen. Stop (the screen's button) mutes
//! AirPlay until the sender plays again after a pause.

use audio::{Player, Stream, StreamFormat};
use serde::{Deserialize, Serialize};
use std::io::{BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The PCM of UxPlay's audio sink (see `audio_sink`): 44.1 kHz, 16 bit, two channels.
pub const AIRPLAY_PCM: StreamFormat = StreamFormat {
    rate: 44100,
    width: 2,
    channels: 2,
};
const PCM: StreamFormat = AIRPLAY_PCM;
/// The music page's spectrum (crate::spectrum), measured from the audio: off, the page shows a
/// larger picture instead (its `music-spectrum-shown`). Both switch on together.
const SPECTRUM: bool = false;
/// No audio for this long: the stream is finished (a pause or the end of the session).
const IDLE_CLOSE: Duration = Duration::from_millis(1500);
/// Audio after a gap this long is "playing again": a Stop is forgotten.
const RESUME_GAP: Duration = Duration::from_secs(2);
/// A cover this recent belongs to the title that follows it (see `apply`).
const COVER_BEFORE_TITLE: Duration = Duration::from_secs(3);
/// More than this queued in the mixer: data is dropped to stay in time with the sender. With
/// `-async` UxPlay hands the audio on at its own time, so this is only a safety net.
const MAX_QUEUED: Duration = Duration::from_millis(300);
/// A DACP request: the sender answers at once or not at all.
const DACP_TIMEOUT: Duration = Duration::from_secs(3);

/// AirPlay HLS video streaming mode (e.g. direct iPhone YouTube AirPlay).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HlsMode {
    /// Disabled: no `-hls` flag passed to UxPlay.
    #[default]
    Off,
    /// Enabled with `-hls 2` (`playbin` v2 + `hlsdemux`, avoiding `playbin3` VP9/MPEG-TS freezes).
    Default,
    /// Enabled with an explicit numeric mode (`-hls <n>`, e.g. `-hls 2` or `-hls 3`).
    Level(u8),
}

impl HlsMode {
    /// Returns the CLI tokens to append to UxPlay's argument list.
    pub fn args(self) -> Vec<String> {
        match self {
            HlsMode::Off => Vec::new(),
            HlsMode::Default => vec!["-hls".into(), "2".into()],
            HlsMode::Level(n) => vec!["-hls".into(), n.to_string()],
        }
    }
}

impl Serialize for HlsMode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match *self {
            HlsMode::Off => serializer.serialize_bool(false),
            HlsMode::Default => serializer.serialize_bool(true),
            HlsMode::Level(n) => serializer.serialize_u8(n),
        }
    }
}

impl<'de> Deserialize<'de> for HlsMode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = HlsMode;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("false, true, an integer HLS mode (e.g. 2), or \"off\"/\"on\"/\"2\"")
            }

            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<HlsMode, E> {
                Ok(if v { HlsMode::Default } else { HlsMode::Off })
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<HlsMode, E> {
                match v {
                    0 => Ok(HlsMode::Off),
                    1..=255 => Ok(HlsMode::Level(v as u8)),
                    _ => Err(E::custom(format!("hls mode {v} out of range 0..=255"))),
                }
            }

            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<HlsMode, E> {
                if v < 0 {
                    return Err(E::custom(format!("hls mode {v} must be non-negative")));
                }
                self.visit_u64(v as u64)
            }

            fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<HlsMode, E> {
                let s = s.trim();
                match s.to_ascii_lowercase().as_str() {
                    "" | "off" | "false" | "no" | "0" => Ok(HlsMode::Off),
                    "on" | "true" | "yes" | "default" => Ok(HlsMode::Default),
                    _ => s
                        .parse::<u8>()
                        .map(|n| {
                            if n == 0 {
                                HlsMode::Off
                            } else {
                                HlsMode::Level(n)
                            }
                        })
                        .map_err(|_| E::custom(format!("invalid hls mode {s:?}"))),
                }
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AirplayCfg {
    /// Off: no AirPlay daemon runs at all.
    pub enabled: bool,
    /// The name in the AirPlay menu ("" = the satellite's name).
    pub name: String,
    /// UxPlay with our patch (tools/airplay/uxplay-1.73.7-home-companion.patch).
    pub uxplay: String,
    /// UxPlay's ports: TCP this one and the next, UDP this one and the next two (packaging/home-companion.nft).
    pub port: u16,
    /// Music level while the character listens, thinks, speaks or rings (0..1).
    pub duck: f32,
    /// UxPlay `-hls` / `-hls <n>` for direct video from the YouTube iOS app (on by default).
    pub hls: HlsMode,
    /// Optional AirPlay model identifier advertised in mDNS & RTSP `/info` (defaults to `AppleTV3,2`).
    pub model: Option<String>,
}

impl Default for AirplayCfg {
    fn default() -> Self {
        AirplayCfg {
            enabled: false,
            name: String::new(),
            uxplay: "/opt/quack/airplay/uxplay".into(),
            port: 6010,
            duck: 0.15,
            hls: HlsMode::Default,
            model: None,
        }
    }
}

/// What the core hears about the music.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NowPlaying {
    pub title: String,
    pub artist: String,
    pub album: String,
    /// The sender ("iPhone di Andrea").
    pub source: String,
    /// The last cover art, written in the state directory.
    pub cover: Option<PathBuf>,
    /// When the cover arrived: a sender may send it just before the new track's title.
    pub cover_at: Option<Instant>,
    pub playing: bool,
    /// Monotonic session generation assigned by [`Music`] so stale DACP workers and delayed
    /// stops cannot hit a replacement AirPlay sender.
    pub session_gen: u64,
    audio_started: bool,
    audio_latency_ms: u64,
    timeline: Option<TrackTimeline>,
    progress_track: Option<u32>,
    metadata_progress_track: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
struct TrackTimeline {
    position_ms: u64,
    duration_ms: u64,
    anchored_at: Instant,
}

impl NowPlaying {
    pub fn is_audio_session(&self) -> bool {
        self.audio_started || !self.title.is_empty()
    }

    pub fn position_ms(&self) -> Option<u64> {
        self.position_at(Instant::now())
    }

    pub fn duration_ms(&self) -> Option<u64> {
        let timeline = self.timeline.as_ref()?;
        if self.metadata_progress_track != self.progress_track {
            return None;
        }
        Some(timeline.duration_ms)
    }

    fn position_at(&self, now: Instant) -> Option<u64> {
        let timeline = self.timeline.as_ref()?;
        if self.metadata_progress_track != self.progress_track {
            return None;
        }
        let elapsed_ms = if self.playing {
            now.saturating_duration_since(timeline.anchored_at).as_millis() as u64
        } else {
            0
        };
        let raw = (timeline.position_ms + elapsed_ms).min(timeline.duration_ms);
        Some(raw.saturating_sub(self.audio_latency_ms))
    }

    pub fn set_playing(&mut self, playing: bool) {
        if self.playing == playing {
            return;
        }
        let now = Instant::now();
        if let Some(position_ms) = self.position_at(now)
            && let Some(timeline) = self.timeline.as_mut()
        {
            timeline.position_ms = position_ms;
            timeline.anchored_at = now;
        }
        self.playing = playing;
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum MusicEvent {
    /// Something changed (track, cover, playing or paused).
    Now(NowPlaying),
    /// The session ended: nothing to show any more.
    Gone,
    /// The sender did not take a remote command (no DACP, session gone), tagged with
    /// `(session_gen, uxplay_epoch)`.
    RemoteFailed(Remote, u64, u64),
    /// Screen mirroring: the sender's name, the frames' socket (`None` = over), and `session_gen`.
    Mirror(Option<(String, PathBuf)>, u64),
    /// The mirrored picture's aspect ratio (the frames may be padded to whole macroblocks).
    MirrorAspect(f32),
    MirrorTransport(Option<VideoTransport>),
    /// The sender moved its volume slider: the companion's volume, in percent (0 = the bottom
    /// or muted; the volume's own lowest step applies).
    Volume(u8),
    /// The music page's spectrum (crate::spectrum): band levels and peaks, 0..1.
    Spectrum([f32; crate::spectrum::BANDS], [f32; crate::spectrum::BANDS]),
}

/// The current direct-video renderer timeline, in seconds. Pixel mirroring has no timeline.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoTransport {
    pub session: u64,
    pub position: f32,
    pub duration: f32,
    pub seekable: bool,
    pub playing: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoAction {
    Toggle,
    BackTen,
    ForwardTen,
    /// Fraction of the timeline in ten-thousandths.
    Seek(u16),
}

impl VideoTransport {
    pub fn parse(input: &str) -> Option<Self> {
        let [session, position, duration, start, span, playing] =
            input.split_whitespace().collect::<Vec<_>>().try_into().ok()?;
        let session = session.parse().ok()?;
        let position: f32 = position.parse().ok()?;
        let duration: f32 = duration.parse().ok()?;
        let start: f32 = start.parse().ok()?;
        let span: f32 = span.parse().ok()?;
        let playing = match playing {
            "0" => false,
            "1" => true,
            _ => return None,
        };
        if session == 0 || ![position, duration, start, span].iter().all(|v| v.is_finite())
            || position < 0.0 || duration <= 0.0 || start < 0.0 || span < 0.0
        {
            return None;
        }
        Some(Self {
            session,
            position: position.min(duration),
            duration,
            seekable: span > 0.0 && start < duration,
            playing,
        })
    }

    fn command(self, session: u64, action: VideoAction) -> Option<String> {
        if session != self.session {
            return None;
        }
        let (action, fraction) = match action {
            VideoAction::Toggle => (0, 0),
            VideoAction::BackTen if self.seekable => (-10, 0),
            VideoAction::ForwardTen if self.seekable => (10, 0),
            VideoAction::Seek(f) if self.seekable && f <= 10_000 => (1, f),
            _ => return None,
        };
        Some(format!("{session} {action} {fraction}\n"))
    }

    /// Compute the optimistic timeline target after a local seek action, accumulating against an
    /// active pending target so rapid +/-10s taps move smoothly without snapping backwards.
    fn optimistic_seek_target(
        self,
        action: VideoAction,
        pending: Option<(u64, f32, Instant)>,
        now: Instant,
    ) -> Option<f32> {
        if !self.seekable || self.duration <= 0.0 {
            return None;
        }
        let base = pending
            .filter(|(s, _, until)| *s == self.session && now < *until)
            .map_or(self.position, |(_, target, _)| target);
        let target = match action {
            VideoAction::BackTen => base - 10.0,
            VideoAction::ForwardTen => base + 10.0,
            VideoAction::Seek(f) if f <= 10_000 => self.duration * (f as f32) / 10_000.0,
            _ => return None,
        };
        Some(target.clamp(0.0, self.duration))
    }

    /// Reconcile a newly polled renderer timeline against an active optimistic local seek.
    fn reconcile_poll(
        mut self,
        pending: &mut Option<(u64, f32, Instant)>,
        now: Instant,
    ) -> Self {
        if let Some((session, target, until)) = *pending {
            if session != self.session || now >= until {
                *pending = None;
            } else if (self.position - target).abs() <= 2.5 {
                *pending = None;
            } else {
                self.position = target.clamp(0.0, self.duration);
            }
        }
        self
    }
}

/// What the screen's buttons and the Vol± keys ask the sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Remote {
    PlayPause,
    Pause,
    Play,
    Next,
    Previous,
    VolumeUp,
    VolumeDown,
}

impl Remote {
    /// The DACP command (`/ctrl-int/1/<command>`).
    pub fn command(self) -> &'static str {
        match self {
            Remote::PlayPause => "playpause",
            Remote::Pause => "pause",
            Remote::Play => "play",
            Remote::Next => "nextitem",
            Remote::Previous => "previtem",
            Remote::VolumeUp => "volumeup",
            Remote::VolumeDown => "volumedown",
        }
    }
}

/// The sender's remote control, from `@hc dacp <id> <active-remote>`.
#[derive(Debug, Clone, PartialEq)]
struct Dacp {
    id: String,
    active_remote: String,
    /// Resolved once per session.
    addr: Option<SocketAddr>,
    /// UxPlay session epoch observed when these DACP credentials were reported.
    uxplay_epoch: u64,
}

struct State {
    stream: Option<Stream>,
    last_data: Option<Instant>,
    ducked: bool,
    muted: bool,
    dropped: u64,
    /// When the stream opened, until its queue was logged (latency check).
    opened: Option<Instant>,
    now: NowPlaying,
    /// Monotonic generation incremented on every new audio session or sender change.
    session_gen: u64,
    /// Monotonic generation incremented exclusively on screen-mirror start (`Event::Mirror(true)`).
    mirror_gen: u64,
    /// Latest authenticated connection epoch reported by UxPlay (`@hc session <key> <epoch>`).
    latest_uxplay_epoch: u64,
    /// Connection epoch bound to the active audio session (`session_gen`).
    session_uxplay_epoch: u64,
    /// Connection epoch bound to the active mirror session (`mirror_gen`).
    mirror_uxplay_epoch: u64,
    /// Blocks buffered PCM / trailing stdout updates after an explicit drop until a new session starts.
    drop_fence_active: bool,
    /// Latest UxPlay epoch seen when the drop fence was armed (0 when unversioned/headless).
    drop_fence_epoch: u64,
    /// Set by `@hc stop` until `@hc audio-start` (or a new session) drains fd 3 and resumes PCM.
    pcm_stopped: bool,
    /// Monotonic counter bumped alongside `clear_active_connection_locked` so in-flight `read_pcm`
    /// reads started before a drop cannot reopen the stream after a replacement session releases the fence.
    pcm_drop_seq: u64,
    /// A sender is connected (from its first sign of life to the end of the session).
    session: bool,
    /// The sender mirrors its screen.
    mirroring: bool,
    video_transport: Option<VideoTransport>,
    pending_video_seek: Option<(u64, f32, Instant)>,
    dacp: Option<Dacp>,
    /// The levels of the audio on its way to the mixer, for the music page.
    spectrum: crate::spectrum::Spectrum,
}

type KidsModeBlocker = Arc<dyn Fn() -> bool + Send + Sync>;

static DEFAULT_KIDS_MODE_BLOCKER: Mutex<Option<KidsModeBlocker>> = Mutex::new(None);

/// Register a default Kids Mode external-receiver blocker inherited by future `Music::start`
/// instances (used in production where `QuackApplianceController` initializes before `Music::start`).
pub fn set_default_kids_mode_blocker(blocker: Option<KidsModeBlocker>) {
    *lock(&DEFAULT_KIDS_MODE_BLOCKER) = blocker;
}

struct Inner {
    player: Player,
    cfg: AirplayCfg,
    name: String,
    dir: PathBuf,
    state: Mutex<State>,
    child: Mutex<Option<Child>>,
    transport_key: Mutex<Option<String>>,
    drop_ack: AtomicU64,
    pcm_drop_seq: AtomicU64,
    pcm_io_lock: Mutex<()>,
    pcm_pipe_fd: AtomicI32,
    stop: AtomicBool,
    /// The child was stopped on purpose (drop_session): start it again without waiting.
    quick: AtomicBool,
    /// The control center's switch: off, no daemon runs (the device leaves the AirPlay menu).
    enabled: AtomicBool,
    kids_mode_blocker: Arc<Mutex<Option<KidsModeBlocker>>>,
    kids_block_logged: AtomicBool,
    events: Arc<dyn Fn(MusicEvent) + Send + Sync>,
    #[cfg(test)]
    before_dacp_send_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    dacp_test_addr_map:
        Mutex<Option<Arc<dyn Fn(SocketAddr) -> SocketAddr + Send + Sync>>>,
    #[cfg(test)]
    before_drop_pipe_write_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    in_dacp_write_lock_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    dacp_worker_done_count: AtomicU64,
    #[cfg(test)]
    dacp_worker_err_count: AtomicU64,
    #[cfg(test)]
    dacp_worker_done_tx: Mutex<Option<std::sync::mpsc::Sender<u64>>>,
    #[cfg(test)]
    after_pcm_read_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    pcm_chunk_done_tx: Mutex<Option<std::sync::mpsc::Sender<u64>>>,
}

/// Handle kept by the core: duck, Stop, shutdown. Cheap to clone.
#[derive(Clone)]
pub struct Music(Arc<Inner>);

impl Music {
    /// Starts UxPlay and the reader threads. `events` gets what to show.
    pub fn start(
        cfg: &AirplayCfg,
        name: &str,
        state_dir: &Path,
        player: Player,
        events: impl Fn(MusicEvent) + Send + Sync + 'static,
    ) -> Result<Music, String> {
        if !Path::new(&cfg.uxplay).is_file() {
            return Err(format!("{}: not found", cfg.uxplay));
        }
        let dir = state_dir.join("airplay");
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let name = if cfg.name.is_empty() { name } else { &cfg.name }.to_string();
        let m = Music(Arc::new(Inner {
            player,
            cfg: cfg.clone(),
            name: name.clone(),
            dir,
            state: Mutex::new(State {
                stream: None,
                last_data: None,
                ducked: false,
                muted: false,
                dropped: 0,
                opened: None,
                now: NowPlaying::default(),
                session_gen: 0,
                mirror_gen: 0,
                latest_uxplay_epoch: 0,
                session_uxplay_epoch: 0,
                mirror_uxplay_epoch: 0,
                drop_fence_active: false,
                drop_fence_epoch: 0,
                pcm_stopped: false,
                pcm_drop_seq: 0,
                session: false,
                mirroring: false,
                video_transport: None,
                pending_video_seek: None,
                dacp: None,
                spectrum: crate::spectrum::Spectrum::new(PCM.rate),
            }),
            child: Mutex::new(None),
            transport_key: Mutex::new(None),
            drop_ack: AtomicU64::new(0),
            pcm_drop_seq: AtomicU64::new(0),
            pcm_io_lock: Mutex::new(()),
            pcm_pipe_fd: AtomicI32::new(-1),
            stop: AtomicBool::new(false),
            quick: AtomicBool::new(false),
            enabled: AtomicBool::new(true),
            kids_mode_blocker: Arc::new(Mutex::new(lock(&DEFAULT_KIDS_MODE_BLOCKER).clone())),
            kids_block_logged: AtomicBool::new(false),
            events: Arc::new(events),
            #[cfg(test)]
            before_dacp_send_hook: Mutex::new(None),
            #[cfg(test)]
            dacp_test_addr_map: Mutex::new(None),
            #[cfg(test)]
            before_drop_pipe_write_hook: Mutex::new(None),
            #[cfg(test)]
            in_dacp_write_lock_hook: Mutex::new(None),
            #[cfg(test)]
            dacp_worker_done_count: AtomicU64::new(0),
            #[cfg(test)]
            dacp_worker_err_count: AtomicU64::new(0),
            #[cfg(test)]
            dacp_worker_done_tx: Mutex::new(None),
            #[cfg(test)]
            after_pcm_read_hook: Mutex::new(None),
            #[cfg(test)]
            pcm_chunk_done_tx: Mutex::new(None),
        }));
        {
            let m = m.clone();
            std::thread::Builder::new()
                .name("airplay".into())
                .spawn(move || m.supervise())
                .map_err(|e| e.to_string())?;
        }
        {
            let m = m.clone();
            std::thread::Builder::new()
                .name("airplay-idle".into())
                .spawn(move || m.watch_idle())
                .map_err(|e| e.to_string())?;
        }
        open_debug_log();
        log::info!(event = "airplay", name = name.as_str(); "AirPlay: \"{name}\"");
        Ok(m)
    }

    /// Headless QA constructor bound directly to a `Player` / `MixBus` without spawning `uxplay`.
    #[cfg(feature = "qa")]
    pub fn new_headless_qa(
        name: &str,
        state_dir: &Path,
        player: Player,
        events: impl Fn(MusicEvent) + Send + Sync + 'static,
    ) -> Result<(Music, String), String> {
        let dir = state_dir.join("airplay");
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let transport_key = "qa-airplay-key".to_string();
        let mut cfg = AirplayCfg::default();
        cfg.enabled = true;
        let m = Music(Arc::new(Inner {
            player,
            cfg,
            name: name.to_string(),
            dir,
            state: Mutex::new(State {
                stream: None,
                last_data: None,
                ducked: false,
                muted: false,
                dropped: 0,
                opened: None,
                now: NowPlaying::default(),
                session_gen: 0,
                mirror_gen: 0,
                latest_uxplay_epoch: 0,
                session_uxplay_epoch: 0,
                mirror_uxplay_epoch: 0,
                drop_fence_active: false,
                drop_fence_epoch: 0,
                pcm_stopped: false,
                pcm_drop_seq: 0,
                session: false,
                mirroring: false,
                video_transport: None,
                pending_video_seek: None,
                dacp: None,
                spectrum: crate::spectrum::Spectrum::new(PCM.rate),
            }),
            child: Mutex::new(None),
            transport_key: Mutex::new(Some(transport_key.clone())),
            drop_ack: AtomicU64::new(0),
            pcm_drop_seq: AtomicU64::new(0),
            pcm_io_lock: Mutex::new(()),
            pcm_pipe_fd: AtomicI32::new(-1),
            stop: AtomicBool::new(false),
            quick: AtomicBool::new(false),
            enabled: AtomicBool::new(true),
            kids_mode_blocker: Arc::new(Mutex::new(None)),
            kids_block_logged: AtomicBool::new(false),
            events: Arc::new(events),
            #[cfg(test)]
            before_dacp_send_hook: Mutex::new(None),
            #[cfg(test)]
            dacp_test_addr_map: Mutex::new(None),
            #[cfg(test)]
            before_drop_pipe_write_hook: Mutex::new(None),
            #[cfg(test)]
            in_dacp_write_lock_hook: Mutex::new(None),
            #[cfg(test)]
            dacp_worker_done_count: AtomicU64::new(0),
            #[cfg(test)]
            dacp_worker_err_count: AtomicU64::new(0),
            #[cfg(test)]
            dacp_worker_done_tx: Mutex::new(None),
            #[cfg(test)]
            after_pcm_read_hook: Mutex::new(None),
            #[cfg(test)]
            pcm_chunk_done_tx: Mutex::new(None),
        }));
        Ok((m, transport_key))
    }

    /// Feed raw 44.1 kHz S16LE stereo PCM directly into `MixBus` in QA tests.
    #[cfg(feature = "qa")]
    pub fn qa_push_pcm(&self, data: &[u8]) {
        self.on_pcm(data);
    }

    /// Feed one `@hc` stdout line directly in QA tests.
    #[cfg(feature = "qa")]
    pub fn qa_push_line(&self, line: &str, transport_key: &str) {
        self.on_line(line, transport_key);
    }

    /// Current `pcm_drop_seq` stamped before `read_pcm` reads in QA cross-reader tests.
    #[cfg(test)]
    pub(crate) fn qa_pcm_drop_seq(&self) -> u64 {
        self.0.pcm_drop_seq.load(Ordering::Acquire)
    }

    /// Inject PCM as if `read_pcm` had loaded `seq_before_read` prior to reading the chunk.
    #[cfg(test)]
    pub(crate) fn qa_push_pcm_from_seq(&self, data: &[u8], seq_before_read: u64) {
        self.on_pcm_with_seq(data, Some(seq_before_read));
    }

    /// Close the active QA PCM stream cleanly.
    #[cfg(feature = "qa")]
    pub fn qa_close_stream(&self) {
        self.close_stream();
    }

    /// Lower the music under the character (or bring it back).
    pub fn duck(&self, on: bool) {
        let mut st = lock(&self.0.state);
        if st.ducked != on {
            st.ducked = on;
            if let Some(s) = &st.stream {
                s.set_gain(if on { self.0.cfg.duck } else { 1.0 });
            }
        }
    }

    /// Music is coming out of the speaker now.
    pub fn playing(&self) -> bool {
        let st = lock(&self.0.state);
        st.stream.is_some() && !st.muted
    }

    /// The control center's switch: off stops the daemon now, on starts it again.
    pub fn set_enabled(&self, on: bool) {
        if self.0.enabled.swap(on, Ordering::Relaxed) != on {
            log::info!(event = "airplay_switch", on = on; "AirPlay {}", if on { "on" } else { "off" });
            if !on {
                self.kill_child();
            }
        }
    }

    /// Install or clear an optional Kids Mode external-receiver blocker on this AirPlay instance.
    /// When the blocker returns `true`, AirPlay audio and HLS mirror playback are dropped cleanly.
    pub fn set_kids_mode_blocker(&self, blocker: Option<KidsModeBlocker>) {
        *lock(&self.0.kids_mode_blocker) = blocker;
        self.0.kids_block_logged.store(false, Ordering::Release);
        if self.is_kids_blocked() {
            self.enforce_kids_mode_block("active_session");
        }
    }

    fn is_kids_blocked(&self) -> bool {
        let blocked = lock(&self.0.kids_mode_blocker)
            .as_ref()
            .is_some_and(|f| f());
        if !blocked {
            self.0.kids_block_logged.store(false, Ordering::Release);
        }
        blocked
    }

    fn enforce_kids_mode_block(&self, detail: &str) {
        if !self.0.kids_block_logged.swap(true, Ordering::AcqRel) {
            log::info!(
                event = "kids_external_receiver_blocked",
                receiver = "airplay";
                "blocked AirPlay {detail} due to Kids Mode"
            );
        }
        let needs_drop = {
            let st = lock(&self.0.state);
            st.stream.is_some() || st.session || st.mirroring
        };
        if needs_drop {
            self.drop_session();
        }
    }

    pub fn muted(&self) -> bool {
        lock(&self.0.state).muted
    }

    fn advance_session_gen_locked(st: &mut State) -> u64 {
        st.session_gen = st.session_gen.wrapping_add(1).max(1);
        st.session_uxplay_epoch = st.latest_uxplay_epoch;
        st.now.session_gen = st.session_gen;
        st.session_gen
    }

    pub fn session_gen(&self) -> u64 {
        lock(&self.0.state).session_gen
    }

    #[cfg(test)]
    pub(crate) fn set_before_dacp_send_hook(&self, hook: impl FnOnce() + Send + 'static) {
        *lock(&self.0.before_dacp_send_hook) = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn set_dacp_test_addr_map(
        &self,
        mapper: Arc<dyn Fn(SocketAddr) -> SocketAddr + Send + Sync>,
    ) {
        *lock(&self.0.dacp_test_addr_map) = Some(mapper);
    }

    #[cfg(test)]
    pub(crate) fn set_before_drop_pipe_write_hook(
        &self,
        hook: impl FnOnce() + Send + 'static,
    ) {
        *lock(&self.0.before_drop_pipe_write_hook) = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn set_in_dacp_write_lock_hook(&self, hook: impl FnOnce() + Send + 'static) {
        *lock(&self.0.in_dacp_write_lock_hook) = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn dacp_worker_done_count(&self) -> u64 {
        self.0.dacp_worker_done_count.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn subscribe_dacp_worker_done_for_test(&self) -> std::sync::mpsc::Receiver<u64> {
        let (tx, rx) = std::sync::mpsc::channel();
        *lock(&self.0.dacp_worker_done_tx) = Some(tx);
        rx
    }

    #[cfg(test)]
    pub(crate) fn subscribe_pcm_chunk_done_for_test(&self) -> std::sync::mpsc::Receiver<u64> {
        let (tx, rx) = std::sync::mpsc::channel();
        *lock(&self.0.pcm_chunk_done_tx) = Some(tx);
        rx
    }

    #[cfg(test)]
    fn set_after_pcm_read_hook<F: FnOnce() + Send + 'static>(&self, f: F) {
        *lock(&self.0.after_pcm_read_hook) = Some(Box::new(f));
    }

    #[cfg(test)]
    pub(crate) fn state_is_locked_for_test(&self) -> bool {
        self.0.state.try_lock().is_err()
    }

    #[cfg(test)]
    pub(crate) fn attach_test_child(&self, child: Child, key: String) {
        *lock(&self.0.transport_key) = Some(key);
        *lock(&self.0.child) = Some(child);
    }

    #[cfg(test)]
    pub(crate) fn set_test_session_dacp(
        &self,
        source: &str,
        title: &str,
        playing: bool,
        dacp_id: &str,
        active_remote: &str,
        addr: SocketAddr,
    ) -> u64 {
        self.set_test_session_dacp_notifying(
            source,
            title,
            playing,
            dacp_id,
            active_remote,
            addr,
            None,
        )
    }

    #[cfg(test)]
    pub(crate) fn set_test_session_dacp_notifying(
        &self,
        source: &str,
        title: &str,
        playing: bool,
        dacp_id: &str,
        active_remote: &str,
        addr: SocketAddr,
        before_lock_tx: Option<std::sync::mpsc::SyncSender<bool>>,
    ) -> u64 {
        let mut st = if let Some(tx) = before_lock_tx {
            match self.0.state.try_lock() {
                Ok(guard) => {
                    let _ = tx.send(false);
                    guard
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    let _ = tx.send(true);
                    lock(&self.0.state)
                }
                Err(std::sync::TryLockError::Poisoned(e)) => {
                    let _ = tx.send(false);
                    e.into_inner()
                }
            }
        } else {
            lock(&self.0.state)
        };
        st.drop_fence_active = false;
        st.pcm_stopped = false;
        st.session = true;
        let gen_id = Self::advance_session_gen_locked(&mut st);
        st.now.source = source.to_string();
        st.now.title = title.to_string();
        st.now.audio_started = true;
        st.now.set_playing(playing);
        st.now.session_gen = gen_id;
        st.dacp = Some(Dacp {
            id: dacp_id.to_string(),
            active_remote: active_remote.to_string(),
            addr: Some(addr),
            uxplay_epoch: st.latest_uxplay_epoch,
        });
        (self.0.events)(MusicEvent::Now(st.now.clone()));
        gen_id
    }

    /// Asks the sender to pause/play, change track or step its volume (in the background:
    /// resolving and asking take a moment). A refusal comes back as `RemoteFailed`.
    pub fn remote(&self, cmd: Remote) {
        self.remote_for_gen(0, cmd);
    }

    /// Versioned `remote` fenced to `expected_gen` (`0` = current active session).
    pub fn remote_for_gen(&self, expected_gen: u64, cmd: Remote) {
        // Pause/play shows at once: the sound follows about 2 s later (each packet at its
        // time), the sender's own answer is the end of the stream or new audio.
        let (target_gen, target_epoch, flipped, prior_playing) = {
            let mut st = lock(&self.0.state);
            if !st.session
                || (expected_gen != 0 && st.session_gen != expected_gen)
                || (st.latest_uxplay_epoch != 0
                    && st.session_uxplay_epoch != st.latest_uxplay_epoch)
            {
                return;
            }
            let target_gen = st.session_gen;
            let target_epoch = st.session_uxplay_epoch;
            let prior_playing = st.now.playing;
            let flipped = match cmd {
                Remote::PlayPause => {
                    let playing = !st.now.playing;
                    st.now.set_playing(playing);
                    (self.0.events)(MusicEvent::Now(st.now.clone()));
                    true
                }
                Remote::Pause => {
                    if st.now.playing {
                        st.now.set_playing(false);
                        (self.0.events)(MusicEvent::Now(st.now.clone()));
                        true
                    } else {
                        false
                    }
                }
                Remote::Play => {
                    if !st.now.playing {
                        st.now.set_playing(true);
                        (self.0.events)(MusicEvent::Now(st.now.clone()));
                        true
                    } else {
                        false
                    }
                }
                _ => false,
            };
            (target_gen, target_epoch, flipped, prior_playing)
        };
        let m = self.clone();
        let _ = std::thread::Builder::new()
            .name("airplay-remote".into())
            .spawn(move || {
                #[cfg(test)]
                struct WorkerDone<'a>(&'a Music, u64);
                #[cfg(test)]
                impl Drop for WorkerDone<'_> {
                    fn drop(&mut self) {
                        self.0
                            .0
                            .dacp_worker_done_count
                            .fetch_add(1, Ordering::AcqRel);
                        if let Some(tx) = lock(&self.0.0.dacp_worker_done_tx).as_ref() {
                            let _ = tx.send(self.1);
                        }
                    }
                }
                #[cfg(test)]
                let _done = WorkerDone(&m, target_gen);
                let res = m.send_remote_for_gen(target_gen, cmd);
                match &res {
                    Ok(true) => log::info!(event = "airplay_remote", cmd = cmd.command(); "AirPlay: {} sent to the sender", cmd.command()),
                    Ok(false) => log::info!(event = "airplay_remote", cmd = cmd.command(); "AirPlay: {} dropped for stale session", cmd.command()),
                    Err(e) => log::warn!(event = "airplay_remote", cmd = cmd.command(); "AirPlay: {} refused: {e}", cmd.command()),
                }
                if res.is_err() {
                    #[cfg(test)]
                    m.0.dacp_worker_err_count.fetch_add(1, Ordering::AcqRel);
                    let mut still_current = false;
                    {
                        let mut st = lock(&m.0.state);
                        if st.session
                            && st.session_gen == target_gen
                            && st.session_uxplay_epoch == target_epoch
                            && (st.latest_uxplay_epoch == 0
                                || st.latest_uxplay_epoch == target_epoch)
                        {
                            still_current = true;
                            if flipped {
                                st.now.set_playing(prior_playing);
                                (m.0.events)(MusicEvent::Now(st.now.clone()));
                            }
                        }
                    }
                    if still_current {
                        (m.0.events)(MusicEvent::RemoteFailed(cmd, target_gen, target_epoch));
                    }
                }
            });
    }

    /// Applies the local mute fallback for a failed DACP command only while `expected_gen`
    /// and `expected_epoch` remain current under `self.0.state`. Returns the new muted state.
    pub fn apply_remote_failed_mute(
        &self,
        cmd: Remote,
        expected_gen: u64,
        expected_epoch: u64,
    ) -> Option<bool> {
        let mut st = lock(&self.0.state);
        if !st.session
            || (expected_gen != 0 && st.session_gen != expected_gen)
            || st.session_uxplay_epoch != expected_epoch
            || (st.latest_uxplay_epoch != 0 && st.latest_uxplay_epoch != expected_epoch)
        {
            return None;
        }
        let target_muted = match cmd {
            Remote::PlayPause => !st.muted,
            Remote::Pause => {
                if st.muted {
                    return None;
                }
                true
            }
            Remote::Play => {
                if !st.muted {
                    return None;
                }
                false
            }
            _ => return None,
        };
        if target_muted {
            if let Some(s) = st.stream.take() {
                s.abort();
            }
            st.muted = true;
            log::info!(event = "airplay_stop"; "AirPlay: muted until the sender plays again");
        } else {
            st.muted = false;
            log::info!(event = "airplay_stop", muted = false; "AirPlay: back on");
        }
        Some(target_muted)
    }

    /// A sender is connected (music or a mirrored screen).
    pub fn session(&self) -> bool {
        lock(&self.0.state).session
    }

    pub fn is_mirroring(&self) -> bool {
        lock(&self.0.state).mirroring
    }

    /// The control center's pause/play: a local mute (the sender keeps playing), or back.
    /// Returns muted.
    pub fn toggle_mute(&self) -> bool {
        if self.muted() {
            lock(&self.0.state).muted = false;
            log::info!(event = "airplay_stop", muted = false; "AirPlay: back on");
            false
        } else {
            self.mute();
            true
        }
    }

    /// Stop: silence until the sender plays again after a pause.
    pub fn mute(&self) {
        let mut st = lock(&self.0.state);
        if let Some(s) = st.stream.take() {
            s.abort();
        }
        st.muted = true;
        log::info!(event = "airplay_stop"; "AirPlay: muted until the sender plays again");
    }

    pub fn shutdown(&self) {
        self.0.stop.store(true, Ordering::Relaxed);
        if let Some(c) = lock(&self.0.child).as_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(s) = lock(&self.0.state).stream.take() {
            s.abort();
        }
    }

    /// Commands go only to the opted-in child that reported the current direct-video timeline.
    pub fn video_action(&self, session: u64, action: VideoAction) {
        let now = Instant::now();
        let (command, optimistic) = {
            let mut st = lock(&self.0.state);
            let Some(mut vt) = st.video_transport else {
                return;
            };
            let Some(command) = vt.command(session, action) else {
                return;
            };
            let optimistic = if let Some(target) =
                vt.optimistic_seek_target(action, st.pending_video_seek, now)
            {
                st.pending_video_seek = Some((session, target, now + Duration::from_millis(1600)));
                vt.position = target;
                st.video_transport = Some(vt);
                Some(vt)
            } else {
                None
            };
            (command, optimistic)
        };
        if let Some(vt) = optimistic {
            (self.0.events)(MusicEvent::MirrorTransport(Some(vt)));
        }
        if let Some(stdin) = lock(&self.0.child).as_mut().and_then(|child| child.stdin.as_mut()) {
            // The pipe is nonblocking and the entire line is below PIPE_BUF.
            if let Err(error) = stdin.write_all(command.as_bytes()) {
                log::debug!("AirPlay video control pipe: {error}");
            }
        }
    }

    /// Closes the sender's session (screen mirroring or music) from here. Sends an in-process
    /// drop over UxPlay's control pipe so Avahi mDNS stays registered and GStreamer stays warm;
    /// falls back to restarting UxPlay only if the pipe is unavailable or fails to acknowledge.
    pub fn drop_session(&self) {
        let _ = self.drop_session_for_gen(0);
    }

    /// Write `drop <key> [<epoch>]\n` to the UxPlay child pipe while caller holds `self.0.state`
    /// (canonical order `state -> transport_key -> child`) so no replacement session can arrive
    /// between clearing Rust receiver state and writing the receiver drop command.
    fn write_uxplay_drop_locked(&self, uxplay_epoch: u64, versioned: bool) -> Option<u64> {
        log::info!(event = "airplay_session", state = "dropped"; "AirPlay: session closed from the device");
        #[cfg(test)]
        {
            let hook = lock(&self.0.before_drop_pipe_write_hook).take();
            if let Some(cb) = hook {
                cb();
            }
        }
        if versioned && uxplay_epoch == 0 {
            return None;
        }
        let key = lock(&self.0.transport_key).clone();
        let sent = key.and_then(|key| {
            let ack_before = self.0.drop_ack.load(Ordering::Acquire);
            let mut child = lock(&self.0.child);
            let stdin = child.as_mut()?.stdin.as_mut()?;
            let cmd = if versioned {
                format!("drop {key} {uxplay_epoch}\n")
            } else {
                format!("drop {key}\n")
            };
            if let Err(err) = stdin.write_all(cmd.as_bytes()) {
                let msg = err.to_string();
                log::warn!(event = "airplay_drop_pipe_failed", error = msg.as_str(); "AirPlay: drop pipe write failed: {msg}");
                return None;
            }
            Some(ack_before)
        });
        if sent.is_none() && !versioned {
            self.0.quick.store(true, Ordering::Relaxed);
            self.kill_child();
        }
        sent
    }

    fn spawn_uxplay_drop_watchdog(&self, sent: Option<u64>, target_epoch: u64) {
        if let Some(ack_before) = sent {
            let m = self.clone();
            let _ = std::thread::Builder::new()
                .name("airplay-drop-watchdog".into())
                .spawn(move || {
                    let timeout = if target_epoch == 0 {
                        Duration::from_millis(1500)
                    } else {
                        Duration::from_millis(2000)
                    };
                    let deadline = Instant::now() + timeout;
                    while Instant::now() < deadline {
                        if m.0.stop.load(Ordering::Relaxed)
                            || m.0.drop_ack.load(Ordering::Acquire) != ack_before
                        {
                            return;
                        }
                        if target_epoch != 0
                            && lock(&m.0.state).latest_uxplay_epoch > target_epoch
                        {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    if target_epoch != 0 && lock(&m.0.state).latest_uxplay_epoch > target_epoch {
                        return;
                    }
                    log::warn!(
                        event = "airplay_drop_timeout",
                        versioned = target_epoch != 0;
                        "AirPlay: clean drop timed out, restarting uxplay"
                    );
                    m.0.quick.store(true, Ordering::Relaxed);
                    m.kill_child();
                });
        }
    }

    fn clear_active_connection_locked(&self, st: &mut State) {
        st.session_gen = st.session_gen.wrapping_add(1).max(1);
        st.mirror_gen = st.mirror_gen.wrapping_add(1).max(1);
        st.session_uxplay_epoch = 0;
        st.mirror_uxplay_epoch = 0;
        st.drop_fence_active = true;
        st.drop_fence_epoch = st.latest_uxplay_epoch;
        st.pcm_stopped = false;
        st.pcm_drop_seq = st.pcm_drop_seq.wrapping_add(1);
        self.0.pcm_drop_seq.store(st.pcm_drop_seq, Ordering::Release);
        if st.mirroring {
            st.mirroring = false;
            st.pending_video_seek = None;
            if st.video_transport.take().is_some() {
                (self.0.events)(MusicEvent::MirrorTransport(None));
            }
            log::info!(event = "airplay_mirror", on = false; "AirPlay: screen mirroring off");
            (self.0.events)(MusicEvent::Mirror(None, 0));
        }
        if let Some(s) = st.stream.take() {
            s.abort();
            st.now.audio_latency_ms = 0;
            log::info!(event = "airplay_audio", state = "flush"; "AirPlay: flushed (pause or jump)");
        }
        st.dacp = None;
        if std::mem::take(&mut st.session) {
            st.now = NowPlaying::default();
            (self.0.events)(MusicEvent::Gone);
        }
    }

    /// Versioned `drop_session` fenced to `expected_gen` (`0` = unconditional).
    /// Returns `true` if the target session was dropped (or was already inactive), or `false` if a
    /// newer audio session generation, a newer UxPlay epoch, or an active mirror session owns the receiver.
    pub fn drop_session_for_gen(&self, expected_gen: u64) -> bool {
        let versioned = expected_gen != 0;
        let _io = lock(&self.0.pcm_io_lock);
        let (sent, target_epoch) = {
            let mut st = lock(&self.0.state);
            if versioned {
                if st.mirroring {
                    return false;
                }
                if !st.session {
                    return true;
                }
                if st.session_gen != expected_gen || st.latest_uxplay_epoch > st.session_uxplay_epoch
                {
                    return false;
                }
            }
            self.drain_pcm_pipe_locked(&_io);
            let target_epoch = if versioned { st.session_uxplay_epoch } else { 0 };
            self.clear_active_connection_locked(&mut st);
            (
                self.write_uxplay_drop_locked(target_epoch, versioned),
                target_epoch,
            )
        };
        drop(_io);
        self.spawn_uxplay_drop_watchdog(sent, target_epoch);
        true
    }

    /// Versioned mirror stop fenced to `expected_mirror_gen` (`0` = unconditional).
    /// Returns `true` if the matching mirror session was dropped (or no mirror is active), or
    /// `false` if a newer `mirror_gen` or newer UxPlay epoch is currently active.
    pub fn drop_mirror_for_gen(&self, expected_mirror_gen: u64) -> bool {
        self.drop_mirror_for_gen_inner(expected_mirror_gen, None)
    }

    /// Versioned stall recovery for a stuck HLS mirror stream, bound to the exact observed
    /// `mirror_gen` and `video_transport.session` so a newer sender cannot be dropped.
    pub(crate) fn drop_stalled_mirror(
        &self,
        expected_mirror_gen: u64,
        expected_video_session: u64,
    ) -> bool {
        if expected_mirror_gen == 0 || expected_video_session == 0 {
            return false;
        }
        self.drop_mirror_for_gen_inner(expected_mirror_gen, Some(expected_video_session))
    }

    fn drop_mirror_for_gen_inner(
        &self,
        expected_mirror_gen: u64,
        expected_video_session: Option<u64>,
    ) -> bool {
        let versioned = expected_mirror_gen != 0;
        let _io = lock(&self.0.pcm_io_lock);
        let (sent, target_epoch) = {
            let mut st = lock(&self.0.state);
            if versioned {
                if !st.mirroring {
                    return expected_video_session.is_none();
                }
                if st.mirror_gen != expected_mirror_gen
                    || st.latest_uxplay_epoch > st.mirror_uxplay_epoch
                    || expected_video_session.is_some_and(|sess| {
                        st.video_transport.is_none_or(|vt| vt.session != sess)
                    })
                {
                    return false;
                }
            }
            self.drain_pcm_pipe_locked(&_io);
            let target_epoch = if versioned { st.mirror_uxplay_epoch } else { 0 };
            self.clear_active_connection_locked(&mut st);
            (
                self.write_uxplay_drop_locked(target_epoch, versioned),
                target_epoch,
            )
        };
        drop(_io);
        self.spawn_uxplay_drop_watchdog(sent, target_epoch);
        true
    }

    fn kill_child(&self) {
        if let Some(c) = lock(&self.0.child).as_mut() {
            let _ = c.kill();
        }
    }

    // ---- remote ------------------------------------------------------------------------

    fn active_dacp_matches(st: &State, target_gen: u64, dacp: &Dacp) -> bool {
        if !st.session || st.session_gen != target_gen {
            return false;
        }
        if st.latest_uxplay_epoch != 0
            && (dacp.uxplay_epoch != st.latest_uxplay_epoch
                || st.session_uxplay_epoch != st.latest_uxplay_epoch)
        {
            return false;
        }
        st.dacp.as_ref().is_some_and(|d| {
            d.id == dacp.id
                && d.active_remote == dacp.active_remote
                && d.uxplay_epoch == dacp.uxplay_epoch
        })
    }

    fn send_remote_for_gen(&self, target_gen: u64, cmd: Remote) -> Result<bool, String> {
        let dacp = {
            let st = lock(&self.0.state);
            if !st.session
                || st.session_gen != target_gen
                || (st.latest_uxplay_epoch != 0
                    && st.session_uxplay_epoch != st.latest_uxplay_epoch)
            {
                return Ok(false);
            }
            let d = st.dacp.clone().ok_or("no remote from this sender")?;
            if !Self::active_dacp_matches(&st, target_gen, &d) {
                return Ok(false);
            }
            d
        };
        let addr = match dacp.addr {
            Some(a) => a,
            None => {
                let a = resolve_dacp(&dacp.id)?;
                let mut st = lock(&self.0.state);
                if !Self::active_dacp_matches(&st, target_gen, &dacp) {
                    return Ok(false);
                }
                if let Some(d) = st.dacp.as_mut() {
                    d.addr = Some(a);
                }
                a
            }
        };
        let validated = validate_dacp_addr(addr)?;
        #[cfg(test)]
        let connect_addr = {
            let map = lock(&self.0.dacp_test_addr_map).clone();
            map.map_or(validated, |f| f(validated))
        };
        #[cfg(not(test))]
        let connect_addr = validated;

        let mut s = match TcpStream::connect_timeout(&connect_addr, DACP_TIMEOUT) {
            Ok(s) => s,
            Err(e) => {
                let mut st = lock(&self.0.state);
                if !Self::active_dacp_matches(&st, target_gen, &dacp) {
                    return Ok(false);
                }
                if let Some(d) = st.dacp.as_mut() {
                    d.addr = None;
                }
                return Err(format!("{validated}: {e}"));
            }
        };
        let _ = s.set_nodelay(true);
        let _ = s.set_read_timeout(Some(DACP_TIMEOUT));
        let _ = s.set_write_timeout(Some(DACP_TIMEOUT));
        #[cfg(test)]
        {
            let hook = lock(&self.0.before_dacp_send_hook).take();
            if let Some(cb) = hook {
                cb();
            }
        }
        let req = dacp_request(validated, cmd.command(), &dacp.active_remote);
        // Perform the final generation + sender check and transmit the HTTP request atomically
        // under `self.0.state` so no replacement sender can land between validation and write.
        let write_res = {
            let st = lock(&self.0.state);
            if !Self::active_dacp_matches(&st, target_gen, &dacp) {
                return Ok(false);
            }
            #[cfg(test)]
            {
                let hook = lock(&self.0.in_dacp_write_lock_hook).take();
                if let Some(cb) = hook {
                    cb();
                }
            }
            let _ = s.set_nonblocking(true);
            let res = s.write(req.as_bytes()).and_then(|n| {
                if n == req.len() {
                    Ok(())
                } else {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "partial nonblocking DACP request write",
                    ))
                }
            });
            let _ = s.set_nonblocking(false);
            res
        };
        let status: Result<u16, String> = match write_res {
            Ok(()) => {
                let mut head = [0u8; 64];
                s.read(&mut head)
                    .map_err(|e| format!("{validated}: {e}"))
                    .and_then(|n| {
                        http_status(&head[..n])
                            .ok_or_else(|| format!("{validated}: not an HTTP answer"))
                    })
            }
            Err(e) => Err(format!("{validated}: {e}")),
        };
        if status.is_err() {
            // The sender may have moved to another port: resolve again next time.
            let mut st = lock(&self.0.state);
            if Self::active_dacp_matches(&st, target_gen, &dacp)
                && let Some(d) = st.dacp.as_mut()
            {
                d.addr = None;
            }
        }
        match status? {
            200..=299 => Ok(true),
            s => Err(format!("HTTP {s}")),
        }
    }

    // ---- threads ----------------------------------------------------------------------

    fn finish_child_exit(&self, reader: Option<std::thread::JoinHandle<()>>) -> String {
        self.end_session_all(true, true);
        *lock(&self.0.transport_key) = None;
        let code = lock(&self.0.child)
            .take()
            .map(|mut c| {
                let _ = c.kill();
                c.wait().map(|s| s.to_string()).unwrap_or_default()
            })
            .unwrap_or_default();
        if let Some(r) = reader {
            let _ = r.join();
        }
        code
    }

    /// Runs UxPlay, again after a crash, waiting longer each time it fails quickly.
    fn supervise(&self) {
        let mut backoff = Duration::from_secs(2);
        while !self.0.stop.load(Ordering::Relaxed) {
            if !self.0.enabled.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
            let started = Instant::now();
            let reader_handle = match self.spawn_uxplay() {
                Ok((mut c, pcm, transport_key)) => {
                    let out = c.stdout.take();
                    let err = c.stderr.take();
                    *lock(&self.0.transport_key) = Some(transport_key.clone());
                    *lock(&self.0.child) = Some(c);
                    if let Some(err) = err {
                        std::thread::spawn(move || {
                            for_each_lossy_line(BufReader::new(err), |line| log_uxplay(&line));
                        });
                    }
                    let reader = match self.start_pcm_reader(pcm) {
                        Ok(handle) => Some(handle),
                        Err(e) => {
                            log::warn!(event = "airplay_error"; "AirPlay: pcm reader thread: {e}");
                            None
                        }
                    };
                    if reader.is_some()
                        && let Some(out) = out
                    {
                        for_each_lossy_line(BufReader::new(out), |line| {
                            self.on_line(&line, &transport_key);
                        });
                    }
                    reader
                }
                Err(e) => {
                    log::warn!(event = "airplay_error"; "AirPlay: uxplay: {e}");
                    None
                }
            };
            // UxPlay's stdout closed: it died (or we are stopping).
            let code = self.finish_child_exit(reader_handle);
            if self.0.stop.load(Ordering::Relaxed) {
                break;
            }
            if !self.0.enabled.load(Ordering::Relaxed) {
                log::info!(event = "airplay_switch", on = false; "AirPlay: daemon stopped");
                continue;
            }
            if self.0.quick.swap(false, Ordering::Relaxed) {
                continue;
            }
            if started.elapsed() > Duration::from_secs(60) {
                backoff = Duration::from_secs(2);
            }
            log::warn!(event = "airplay_restart", exit = code.as_str(); "AirPlay: uxplay ended ({code}), again in {} s", backoff.as_secs());
            std::thread::sleep(backoff);
            backoff = (backoff * 2).min(Duration::from_secs(60));
        }
    }

    /// UxPlay with audio on fd 3 and a per-child key for timeline records.
    fn spawn_uxplay(&self) -> std::io::Result<(Child, OwnedFd, String)> {
        let mut random = [0u8; 16];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
        let transport_key = format!("{:032x}", u128::from_ne_bytes(random));
        let mut fds = [0; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let (rd, wr) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let flags = unsafe { libc::fcntl(fds[0], libc::F_GETFL) };
        if flags == -1 || unsafe { libc::fcntl(fds[0], libc::F_SETFL, flags | libc::O_NONBLOCK) } != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        // unixfdsink binds the video socket when UxPlay starts and never removes it: one left
        // by the previous run makes the bind (and UxPlay) fail.
        let _ = std::fs::remove_file(video_socket(&self.0.dir));
        let mut args = uxplay_args_with_hw_h264(
            &self.0.name,
            self.0.cfg.port,
            &self.0.dir,
            self.0.cfg.hls,
            has_hw_h264_decoder(),
        );
        if std::env::var_os("QUACK_UXPLAY_DEBUG").is_some_and(|v| v == "1") {
            args.push("-d".into());
            args.push("1".into());
        }
        let mut c = Command::new(&self.0.cfg.uxplay);
        apply_safe_subprocess_env(&mut c, &["UXPLAY_"]);
        let pi_uuid = ensure_airplay_pi_uuid(&self.0.dir);
        let feature_rank = uxplay_gst_plugin_feature_rank(self.0.cfg.hls);
        c.args(&args)
            // GStreamer's warnings and errors on stderr (the RAM debug log), without colours,
            // silencing noisy HLS demux/packetizer WARN floods while preserving ERRORs.
            .env("GST_DEBUG", "2,adaptivedemux:1,hlsdemux:1,mpegtspacketizer:1")
            .env("GST_DEBUG_NO_COLOR", "1")
            // WHY: Qualcomm Venus `v4l2h264dec` deadlocks inside GStreamer `playbin` on HLS
            // flushing seeks (`hls_requested_start_position` / scrub) on 1080p streams (`itag/270`),
            // so HLS autoplugging must use `avdec_h264` while explicit `-vd` mirroring / cameras
            // keep their configured decoder rank.
            .env("GST_PLUGIN_FEATURE_RANK", feature_rank)
            .env("QUACK_UXPLAY_PI", &pi_uuid)
            .env("QUACK_UXPLAY_HLS_KEY", &transport_key)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(model) = sanitize_airplay_model(self.0.cfg.model.as_deref())
            .or_else(|| sanitize_airplay_model(std::env::var("QUACK_UXPLAY_MODEL").ok().as_deref()))
        {
            c.env("QUACK_UXPLAY_MODEL", model);
        }
        let w = wr.as_raw_fd();
        use std::os::unix::process::CommandExt;
        unsafe {
            c.pre_exec(move || {
                // The audio sink's fd; dup2 leaves the copy without O_CLOEXEC.
                if w == 3 {
                    libc::fcntl(3, libc::F_SETFD, 0);
                } else if libc::dup2(w, 3) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // The child goes with us, even if we are killed.
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        let mut child = c.spawn()?;
        let stdin = child.stdin.as_ref().expect("piped UxPlay stdin").as_raw_fd();
        if unsafe { libc::fcntl(stdin, libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
            let error = std::io::Error::last_os_error();
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        drop(wr); // only the child writes: its end closing ends our reads
        Ok((child, rd, transport_key))
    }

    fn drain_pcm_pipe_locked(&self, _io_guard: &std::sync::MutexGuard<'_, ()>) {
        const MAX_DRAIN_BYTES: usize = 256 * 1024;
        let fd = self.0.pcm_pipe_fd.load(Ordering::Acquire);
        if fd < 0 {
            return;
        }
        let mut discard = [0u8; 8192];
        let mut drained = 0usize;
        while drained < MAX_DRAIN_BYTES {
            let n = unsafe { libc::read(fd, discard.as_mut_ptr().cast(), discard.len()) };
            if n > 0 {
                drained += n as usize;
                continue;
            }
            if n == 0 {
                break;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
    }

    fn drain_pcm_pipe_and_bump_seq_if_fenced(&self) {
        let _io = lock(&self.0.pcm_io_lock);
        let mut st = lock(&self.0.state);
        if st.drop_fence_active {
            self.drain_pcm_pipe_locked(&_io);
            st.pcm_drop_seq = st.pcm_drop_seq.wrapping_add(1);
            self.0.pcm_drop_seq.store(st.pcm_drop_seq, Ordering::Release);
        }
    }

    /// Acquires `pcm_io_lock -> state` when `drop_fence_active` or `pcm_stopped` may be cleared so
    /// buffered stale bytes in fd 3 are drained atomically with clearing the fence and advancing
    /// `pcm_drop_seq`.
    fn lock_state_for_fence_check(
        &self,
    ) -> (
        Option<std::sync::MutexGuard<'_, ()>>,
        std::sync::MutexGuard<'_, State>,
    ) {
        loop {
            let need_io = {
                let st = lock(&self.0.state);
                st.drop_fence_active || st.pcm_stopped
            };
            let io = need_io.then(|| lock(&self.0.pcm_io_lock));
            let st = lock(&self.0.state);
            if (st.drop_fence_active || st.pcm_stopped) && io.is_none() {
                continue;
            }
            return (io, st);
        }
    }

    fn clear_drop_fence_locked(
        &self,
        io_guard: Option<&std::sync::MutexGuard<'_, ()>>,
        st: &mut State,
    ) {
        if let Some(io) = io_guard {
            self.drain_pcm_pipe_locked(io);
        }
        st.drop_fence_active = false;
        st.pcm_stopped = false;
        st.pcm_drop_seq = st.pcm_drop_seq.wrapping_add(1);
        self.0.pcm_drop_seq.store(st.pcm_drop_seq, Ordering::Release);
    }

    fn clear_pcm_stop_locked(
        &self,
        io_guard: Option<&std::sync::MutexGuard<'_, ()>>,
        st: &mut State,
    ) {
        if st.pcm_stopped {
            self.clear_drop_fence_locked(io_guard, st);
        }
    }

    #[cfg(test)]
    fn read_pcm_fd(&self, fd: OwnedFd) {
        self.read_pcm_fd_with_ready(fd, None);
    }

    fn start_pcm_reader(&self, fd: OwnedFd) -> std::io::Result<std::thread::JoinHandle<()>> {
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let m = self.clone();
        let handle = std::thread::Builder::new()
            .name("airplay-pcm".into())
            .spawn(move || m.read_pcm_fd_with_ready(fd, Some(ready_tx)))?;
        match ready_rx.recv() {
            Ok(()) => Ok(handle),
            Err(_) => {
                let _ = handle.join();
                Err(std::io::Error::other(
                    "airplay PCM reader failed to register nonblocking fd",
                ))
            }
        }
    }

    fn read_pcm_fd_with_ready(
        &self,
        fd: OwnedFd,
        ready: Option<std::sync::mpsc::SyncSender<()>>,
    ) {
        let raw = fd.as_raw_fd();
        let nonblocking = unsafe {
            let flags = libc::fcntl(raw, libc::F_GETFL);
            flags != -1 && libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) == 0
        };
        if !nonblocking {
            log::warn!(
                event = "airplay_error";
                "AirPlay: failed to set O_NONBLOCK on PCM pipe: {}",
                std::io::Error::last_os_error()
            );
            return;
        }
        struct FdGuard<'a> {
            inner: &'a Inner,
            _fd: OwnedFd,
        }
        impl Drop for FdGuard<'_> {
            fn drop(&mut self) {
                let _io = lock(&self.inner.pcm_io_lock);
                self.inner.pcm_pipe_fd.store(-1, Ordering::Release);
            }
        }
        {
            let _io = lock(&self.0.pcm_io_lock);
            self.0.pcm_pipe_fd.store(raw, Ordering::Release);
        }
        let _guard = FdGuard {
            inner: &self.0,
            _fd: fd,
        };
        if let Some(tx) = ready {
            let _ = tx.send(());
        }
        let mut buf = vec![0u8; 8192];
        loop {
            let mut pfd = libc::pollfd {
                fd: raw,
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, 50) };
            if rc < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return;
            }
            if rc == 0 {
                continue;
            }
            if (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) == 0 {
                if (pfd.revents & libc::POLLNVAL) != 0 {
                    return;
                }
                continue;
            }
            let (n, seq_before_read) = {
                let _io = lock(&self.0.pcm_io_lock);
                let seq = self.0.pcm_drop_seq.load(Ordering::Acquire);
                let n = unsafe { libc::read(raw, buf.as_mut_ptr().cast(), buf.len()) };
                if n < 0 {
                    let err = std::io::Error::last_os_error();
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) {
                        continue;
                    }
                    return;
                }
                (n, seq)
            };
            if n == 0 {
                return;
            }
            #[cfg(test)]
            struct ChunkDone<'a>(&'a Inner, u64);
            #[cfg(test)]
            impl Drop for ChunkDone<'_> {
                fn drop(&mut self) {
                    if let Some(tx) = lock(&self.0.pcm_chunk_done_tx).as_ref() {
                        let _ = tx.send(self.1);
                    }
                }
            }
            #[cfg(test)]
            let _chunk_done = ChunkDone(&self.0, seq_before_read);
            #[cfg(test)]
            {
                let hook = lock(&self.0.after_pcm_read_hook).take();
                if let Some(cb) = hook {
                    cb();
                }
            }
            self.on_pcm_with_seq(&buf[..n as usize], Some(seq_before_read));
        }
    }

    #[cfg(test)]
    fn read_pcm(&self, out: &mut impl Read) {
        let mut buf = vec![0u8; 8192];
        loop {
            let seq_before_read = self.0.pcm_drop_seq.load(Ordering::Acquire);
            match out.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    #[cfg(test)]
                    {
                        let hook = lock(&self.0.after_pcm_read_hook).take();
                        if let Some(cb) = hook {
                            cb();
                        }
                    }
                    self.on_pcm_with_seq(&buf[..n], Some(seq_before_read));
                }
            }
        }
    }

    fn on_pcm(&self, data: &[u8]) {
        self.on_pcm_with_seq(data, None);
    }

    fn on_pcm_with_seq(&self, data: &[u8], expected_drop_seq: Option<u64>) {
        if data.is_empty() {
            return;
        }
        if self.is_kids_blocked() {
            self.enforce_kids_mode_block("audio");
            return;
        }
        let now = Instant::now();
        let mut st = lock(&self.0.state);
        if expected_drop_seq.is_some_and(|seq| seq != st.pcm_drop_seq) {
            return;
        }
        if st.drop_fence_active || st.pcm_stopped || (!st.session && !st.mirroring) {
            return;
        }
        let gap = st.last_data.map(|t| now.duration_since(t));
        st.last_data = Some(now);
        if st.muted {
            if gap.is_some_and(|g| g >= RESUME_GAP) {
                st.muted = false;
            } else {
                return;
            }
        }
        if st.stream.is_none() {
            let s = self.0.player.open_stream(PCM);
            s.set_gain(if st.ducked { self.0.cfg.duck } else { 1.0 });
            log::info!(event = "airplay_audio", state = "start"; "AirPlay: audio");
            st.now.audio_latency_ms = s.queued().as_millis() as u64;
            st.stream = Some(s);
            st.opened = Some(now);
            if !st.session {
                st.session = true;
                Self::advance_session_gen_locked(&mut st);
            }
            st.now.session_gen = st.session_gen;
            st.now.audio_started = true;
            st.now.set_playing(true);
            (self.0.events)(MusicEvent::Now(st.now.clone()));
        }
        let queued = st.stream.as_ref().expect("opened above").queued();
        if st
            .opened
            .is_some_and(|t| now.duration_since(t) > Duration::from_secs(5))
        {
            st.opened = None;
            log::info!(event = "airplay_latency", queued_ms = queued.as_millis() as u64; "AirPlay: {} ms queued in the mixer", queued.as_millis());
        }
        if queued > MAX_QUEUED {
            st.dropped += 1;
            if st.dropped.is_power_of_two() {
                log::info!(event = "airplay_drop", chunks = st.dropped; "AirPlay: {} chunks dropped to stay in time (a burst from the sender)", st.dropped);
            }
            return;
        }
        if let Some(s) = &st.stream {
            if let Err(err) = s.push(data) {
                log::info!(
                    event = "airplay_audio_preempted",
                    preempted = matches!(err, audio::Error::StreamPreempted);
                    "AirPlay PCM stream closed/preempted; releasing playback cleanly"
                );
                if let Some(old) = st.stream.take() {
                    old.abort();
                }
                st.pcm_stopped = true;
                st.opened = None;
                st.now.audio_latency_ms = 0;
                if SPECTRUM {
                    let (b, p) = st.spectrum.silence();
                    (self.0.events)(MusicEvent::Spectrum(b, p));
                }
                if st.now.playing {
                    st.now.set_playing(false);
                    (self.0.events)(MusicEvent::Now(st.now.clone()));
                }
                return;
            }
            let queued_ms = s.queued().as_millis() as u64;
            if queued_ms.abs_diff(st.now.audio_latency_ms) >= 50 {
                st.now.audio_latency_ms = queued_ms;
                (self.0.events)(MusicEvent::Now(st.now.clone()));
            }
        }
        // The spectrum is off on the music page: not measured.
        if SPECTRUM && let Some((b, p)) = st.spectrum.feed(data, now) {
            (self.0.events)(MusicEvent::Spectrum(b, p));
        }
    }

    /// No more audio: the stream goes, the screen shows the track paused.
    fn close_stream(&self) {
        let mut st = lock(&self.0.state);
        if let Some(s) = st.stream.take() {
            s.finish();
            st.now.audio_latency_ms = 0;
            if SPECTRUM {
                let (b, p) = st.spectrum.silence();
                (self.0.events)(MusicEvent::Spectrum(b, p));
            }
            log::info!(event = "airplay_audio", state = "stop"; "AirPlay: no audio");
            if st.session && st.now.playing {
                st.now.set_playing(false);
                (self.0.events)(MusicEvent::Now(st.now.clone()));
            }
        }
    }

    /// Discard buffered audio after a seek or when the sender ends playback.
    /// Both RAOP audio and direct HLS use the same fd 3 and MixBus stream.
    fn flush_stream_inner(&self, set_pcm_stopped: bool) {
        let _io = lock(&self.0.pcm_io_lock);
        let mut st = lock(&self.0.state);
        self.drain_pcm_pipe_locked(&_io);
        st.pcm_drop_seq = st.pcm_drop_seq.wrapping_add(1);
        self.0.pcm_drop_seq.store(st.pcm_drop_seq, Ordering::Release);
        if set_pcm_stopped {
            st.pcm_stopped = true;
        }
        if let Some(s) = st.stream.take() {
            s.abort();
            st.now.audio_latency_ms = 0;
            log::info!(event = "airplay_audio", state = "flush"; "AirPlay: flushed (pause or jump)");
            if st.session && st.now.playing {
                st.now.set_playing(false);
                (self.0.events)(MusicEvent::Now(st.now.clone()));
            }
        }
    }

    fn flush_stream(&self) {
        self.flush_stream_inner(false);
    }

    fn stop_stream(&self) {
        self.flush_stream_inner(true);
    }

    fn set_mirroring(&self, on: bool) {
        if on {
            if self.is_kids_blocked() {
                self.enforce_kids_mode_block("hls_mirror");
                return;
            }
            let (_io, mut st) = self.lock_state_for_fence_check();
            if st.drop_fence_active {
                if st.drop_fence_epoch != 0 && st.latest_uxplay_epoch <= st.drop_fence_epoch {
                    return;
                }
                self.clear_drop_fence_locked(_io.as_ref(), &mut st);
            } else {
                self.clear_pcm_stop_locked(_io.as_ref(), &mut st);
            }
            if st.mirroring {
                if st.latest_uxplay_epoch == 0 || st.mirror_uxplay_epoch == st.latest_uxplay_epoch {
                    return;
                }
            }
            st.mirroring = true;
            st.mirror_gen = st.mirror_gen.wrapping_add(1).max(1);
            st.mirror_uxplay_epoch = st.latest_uxplay_epoch;
            st.pending_video_seek = None;
            if st.video_transport.take().is_some() {
                (self.0.events)(MusicEvent::MirrorTransport(None));
            }
            let mirror_gen = st.mirror_gen;
            log::info!(event = "airplay_mirror", on = true; "AirPlay: screen mirroring on");
            let ev = Some((st.now.source.clone(), video_socket(&self.0.dir)));
            (self.0.events)(MusicEvent::Mirror(ev, mirror_gen));
        } else {
            let mut st = lock(&self.0.state);
            if !st.mirroring {
                return;
            }
            let ended_mirror_epoch = st.mirror_uxplay_epoch;
            st.mirroring = false;
            st.mirror_uxplay_epoch = 0;
            let mut emit_resynced_audio = None;
            if st.session
                && ended_mirror_epoch != 0
                && ended_mirror_epoch == st.latest_uxplay_epoch
                && st.session_uxplay_epoch < st.latest_uxplay_epoch
            {
                let prior_session_epoch = st.session_uxplay_epoch;
                let latest_epoch = st.latest_uxplay_epoch;
                Self::advance_session_gen_locked(&mut st);
                let mut clear_dacp = false;
                if let Some(d) = st.dacp.as_mut() {
                    if d.uxplay_epoch == prior_session_epoch {
                        d.uxplay_epoch = latest_epoch;
                    } else if d.uxplay_epoch < latest_epoch {
                        clear_dacp = true;
                    }
                }
                if clear_dacp {
                    st.dacp = None;
                }
                if st.now.is_audio_session() {
                    emit_resynced_audio = Some(st.now.clone());
                }
            }
            st.pending_video_seek = None;
            if st.video_transport.take().is_some() {
                (self.0.events)(MusicEvent::MirrorTransport(None));
            }
            log::info!(event = "airplay_mirror", on = false; "AirPlay: screen mirroring off");
            (self.0.events)(MusicEvent::Mirror(None, 0));
            if let Some(now) = emit_resynced_audio {
                (self.0.events)(MusicEvent::Now(now));
            }
        }
    }

    /// Atomically tears down active mirror, audio stream (without emitting transient `Now`),
    /// DACP credentials, session state, and stale pipe bytes under `pcm_io_lock -> state`.
    fn end_session_all(&self, abort_stream: bool, reset_epochs: bool) {
        let _io = lock(&self.0.pcm_io_lock);
        let mut st = lock(&self.0.state);
        self.drain_pcm_pipe_locked(&_io);
        st.pcm_drop_seq = st.pcm_drop_seq.wrapping_add(1);
        self.0.pcm_drop_seq.store(st.pcm_drop_seq, Ordering::Release);
        st.pcm_stopped = false;
        if st.mirroring {
            st.mirroring = false;
            st.mirror_uxplay_epoch = 0;
            st.pending_video_seek = None;
            if st.video_transport.take().is_some() {
                (self.0.events)(MusicEvent::MirrorTransport(None));
            }
            log::info!(event = "airplay_mirror", on = false; "AirPlay: screen mirroring off");
            (self.0.events)(MusicEvent::Mirror(None, 0));
        }
        if let Some(s) = st.stream.take() {
            if abort_stream {
                s.abort();
                log::info!(event = "airplay_audio", state = "flush"; "AirPlay: flushed (pause or jump)");
            } else {
                s.finish();
                log::info!(event = "airplay_audio", state = "stop"; "AirPlay: no audio");
            }
            st.now.audio_latency_ms = 0;
            if SPECTRUM {
                let (b, p) = st.spectrum.silence();
                (self.0.events)(MusicEvent::Spectrum(b, p));
            }
        }
        st.dacp = None;
        st.session_uxplay_epoch = 0;
        if std::mem::take(&mut st.session) {
            st.session_gen = st.session_gen.wrapping_add(1).max(1);
            st.now = NowPlaying::default();
            (self.0.events)(MusicEvent::Gone);
        }
        if reset_epochs {
            st.latest_uxplay_epoch = 0;
            st.session_uxplay_epoch = 0;
            st.mirror_uxplay_epoch = 0;
            st.drop_fence_active = false;
            st.drop_fence_epoch = 0;
        } else {
            st.drop_fence_active = true;
            st.drop_fence_epoch = st.latest_uxplay_epoch;
        }
    }

    fn poll_hls_stall(
        &self,
        last_hls_pos: &mut Option<(u64, u64, i64, Instant)>,
        now: Instant,
    ) -> Option<(u64, u64)> {
        let st = lock(&self.0.state);
        match (st.mirroring, st.video_transport) {
            (true, Some(vt)) if vt.playing && vt.session > 0 => {
                let quantized_tenths = (vt.position * 10.0).round() as i64;
                match *last_hls_pos {
                    Some((mirror_gen, sess, pos, since))
                        if mirror_gen == st.mirror_gen
                            && sess == vt.session
                            && pos == quantized_tenths =>
                    {
                        (now.saturating_duration_since(since) >= Duration::from_secs(12))
                            .then_some((st.mirror_gen, vt.session))
                    }
                    _ => {
                        *last_hls_pos = Some((st.mirror_gen, vt.session, quantized_tenths, now));
                        None
                    }
                }
            }
            _ => {
                *last_hls_pos = None;
                None
            }
        }
    }

    fn watch_idle(&self) {
        let mut last_hls_pos: Option<(u64, u64, i64, Instant)> = None;
        while !self.0.stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(250));
            if self.is_kids_blocked() {
                self.enforce_kids_mode_block("active_session");
                last_hls_pos = None;
                continue;
            }
            let idle = {
                let st = lock(&self.0.state);
                st.stream.is_some() && st.last_data.is_none_or(|t| t.elapsed() >= IDLE_CLOSE)
            };
            if idle {
                self.close_stream();
            }
            let hls_stalled = self.poll_hls_stall(&mut last_hls_pos, Instant::now());
            if let Some((mirror_gen, video_session)) = hls_stalled {
                last_hls_pos = None;
                if self.drop_stalled_mirror(mirror_gen, video_session) {
                    log::warn!(
                        event = "airplay_hls_stall";
                        "AirPlay HLS playback stalled mid-stream for >12s; dropping session to recover"
                    );
                }
            }
        }
    }

    /// One line of UxPlay's stdout: an `@hc` event, or its own log.
    fn on_line(&self, line: &str, transport_key: &str) {
        if let Some(dropped) = line.strip_prefix("@hc dropped ") {
            if is_drop_ack(dropped, transport_key) {
                self.0.drop_ack.fetch_add(1, Ordering::Release);
                self.drain_pcm_pipe_and_bump_seq_if_fenced();
            }
            return;
        }
        if let Some(session) = line.strip_prefix("@hc session ") {
            if let Some(epoch) = parse_session_epoch(session, transport_key) {
                let mut st = lock(&self.0.state);
                if epoch > st.latest_uxplay_epoch {
                    st.latest_uxplay_epoch = epoch;
                }
            }
            return;
        }
        let transport = line.strip_prefix("@hc video-state ");
        let ev = if let Some(transport) = transport {
            // UxPlay debug logs share this pipe and can include strings supplied by a sender.
            // Only records from this child's HLS bridge can grant transport capability.
            parse_video_record(transport, transport_key)
        } else {
            parse_event(line)
        };
        let Some(ev) = ev else {
            if transport.is_some() {
                return;
            }
            log_uxplay(line);
            return;
        };
        match ev {
            Event::Cover(Some(ref path)) if path != &self.0.dir.join("cover.jpg")
                && path != &self.0.dir.join("cover.png") => {}
            Event::End => {
                log::info!(event = "airplay_session", state = "end"; "AirPlay: session over");
                self.end_session_all(true, false);
            }
            Event::Mirror(false) => self.set_mirroring(false),
            Event::Flush => self.flush_stream(),
            Event::Stop => self.stop_stream(),
            _ if self.is_kids_blocked() => {
                self.enforce_kids_mode_block("receiver");
            }
            Event::Dacp { id, active_remote } => {
                log::info!(event = "airplay_dacp"; "AirPlay: the sender has a remote");
                let resolve_id = id.clone();
                let dacp_gen = {
                    let (_io, mut st) = self.lock_state_for_fence_check();
                    if st.drop_fence_active {
                        if st.drop_fence_epoch != 0 && st.latest_uxplay_epoch > st.drop_fence_epoch
                        {
                            self.clear_drop_fence_locked(_io.as_ref(), &mut st);
                        } else {
                            return;
                        }
                    }
                    let changed_sender = st.dacp.as_ref().is_some_and(|d| {
                        d.id != id
                            || d.active_remote != active_remote
                            || (st.latest_uxplay_epoch != 0
                                && d.uxplay_epoch != st.latest_uxplay_epoch)
                    });
                    if !st.session || changed_sender {
                        st.session = true;
                        Self::advance_session_gen_locked(&mut st);
                    }
                    st.dacp = Some(Dacp {
                        id,
                        active_remote,
                        addr: None,
                        uxplay_epoch: st.latest_uxplay_epoch,
                    });
                    if changed_sender && st.now.is_audio_session() {
                        (self.0.events)(MusicEvent::Now(st.now.clone()));
                    }
                    st.session_gen
                };
                let m = self.clone();
                let _ = std::thread::Builder::new()
                    .name("airplay-dacp-resolve".into())
                    .spawn(move || {
                        if let Ok(addr) = resolve_dacp(&resolve_id) {
                            let mut st = lock(&m.0.state);
                            if st.session_gen == dacp_gen
                                && let Some(d) = st.dacp.as_mut().filter(|d| d.id == resolve_id)
                            {
                                d.addr = Some(addr);
                            }
                        }
                    });
            }
            Event::Mirror(true) => self.set_mirroring(true),
            Event::MirrorTransport(v) => {
                let mut st = lock(&self.0.state);
                let now = Instant::now();
                let v = match v {
                    Some(vt) => Some(vt.reconcile_poll(&mut st.pending_video_seek, now)),
                    None => {
                        st.pending_video_seek = None;
                        None
                    }
                };
                if st.mirroring && st.video_transport != v {
                    st.video_transport = v;
                    (self.0.events)(MusicEvent::MirrorTransport(v));
                }
            }
            Event::AudioStart => {
                let (_io, mut st) = self.lock_state_for_fence_check();
                if st.drop_fence_active {
                    if st.drop_fence_epoch != 0 && st.latest_uxplay_epoch > st.drop_fence_epoch {
                        self.clear_drop_fence_locked(_io.as_ref(), &mut st);
                    } else {
                        return;
                    }
                } else if st.pcm_stopped {
                    self.clear_pcm_stop_locked(_io.as_ref(), &mut st);
                }
            }
            ev => {
                let (_io, mut st) = self.lock_state_for_fence_check();
                if st.drop_fence_active {
                    let allows_reopen = if st.drop_fence_epoch != 0 {
                        st.latest_uxplay_epoch > st.drop_fence_epoch
                            && matches!(
                                ev,
                                Event::Client(_)
                                    | Event::Title(_)
                                    | Event::Artist(_)
                                    | Event::Album(_)
                                    | Event::MetaEnd
                            )
                    } else {
                        matches!(ev, Event::Client(_))
                    };
                    if !allows_reopen {
                        return;
                    }
                    self.clear_drop_fence_locked(_io.as_ref(), &mut st);
                } else if matches!(ev, Event::Client(_)) && st.pcm_stopped {
                    self.clear_pcm_stop_locked(_io.as_ref(), &mut st);
                }
                let was_session = st.session;
                let prev_source = st.now.source.clone();
                st.session = true;
                if matches!(ev, Event::Progress { .. }) {
                    st.now.audio_latency_ms = st
                        .stream
                        .as_ref()
                        .map_or(0, |s| s.queued().as_millis() as u64);
                }
                let mut out = apply(&mut st.now, &ev);
                let new_epoch = matches!(ev, Event::Client(_))
                    && st.latest_uxplay_epoch != 0
                    && st.session_uxplay_epoch != st.latest_uxplay_epoch;
                let source_changed = !prev_source.is_empty() && st.now.source != prev_source;
                if !was_session || source_changed || new_epoch {
                    if new_epoch
                        || source_changed
                        || (matches!(ev, Event::Client(_)) && !was_session)
                    {
                        if st.dacp.as_ref().is_some_and(|d| {
                            d.uxplay_epoch != st.latest_uxplay_epoch || st.latest_uxplay_epoch == 0
                        }) {
                            st.dacp = None;
                        }
                    }
                    Self::advance_session_gen_locked(&mut st);
                    if let Some(MusicEvent::Now(ref mut n)) = out {
                        n.session_gen = st.session_gen;
                    } else if st.now.is_audio_session() {
                        out = Some(MusicEvent::Now(st.now.clone()));
                    }
                }
                st.now.session_gen = st.session_gen;
                if let Some(mut out) = out {
                    if let MusicEvent::Now(ref mut n) = out {
                        n.session_gen = st.session_gen;
                    }
                    (self.0.events)(out);
                }
            }
        }
    }
}

/// UxPlay's debug log (`-d 1`) and GStreamer's warnings, always on during development, kept in RAM
/// (the runtime directory is a tmpfs: no wear on the eMMC) in two files of `DEBUG_LOG_MAX` bytes.
/// The journal gets only the errors.
const DEBUG_LOG_MAX: u64 = 4 << 20;

struct DebugLog {
    path: PathBuf,
    file: Option<std::fs::File>,
    size: u64,
}

static DEBUG_LOG: Mutex<Option<DebugLog>> = Mutex::new(None);

/// Where UxPlay's debug log goes: the service's runtime directory, if it has one.
fn open_debug_log() {
    let dir = Path::new("/run/quack");
    if !dir.is_dir() {
        return;
    }
    let path = dir.join("uxplay.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok();
    let size = file
        .as_ref()
        .and_then(|f| f.metadata().ok())
        .map_or(0, |m| m.len());
    *lock(&DEBUG_LOG) = Some(DebugLog { path, file, size });
}

fn debug_log_line(line: &str) {
    let mut guard = lock(&DEBUG_LOG);
    let Some(d) = guard.as_mut() else { return };
    if d.size > DEBUG_LOG_MAX {
        let _ = std::fs::rename(&d.path, d.path.with_extension("log.1"));
        d.file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&d.path)
            .ok();
        d.size = 0;
    }
    if let Some(f) = d.file.as_mut() {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |t| t.as_secs_f64());
        let text = format!("{t:.3} {line}\n");
        if f.write_all(text.as_bytes()).is_ok() {
            d.size += text.len() as u64;
        }
    }
}

/// Maximum buffered length for a single `uxplay` stdout/stderr line before draining to `\n`.
pub const MAX_UXPLAY_LINE_BYTES: usize = 16 * 1024;

/// Reads `\n`-delimited lines, replacing invalid UTF-8 sequences instead of aborting on decode
/// errors and capping per-line memory at [`MAX_UXPLAY_LINE_BYTES`] (draining excess bytes until
/// the next `\n` or EOF so malformed streams cannot OOM the appliance).
pub fn for_each_lossy_line<R: std::io::BufRead>(mut reader: R, mut on_line: impl FnMut(String)) {
    let mut buf = Vec::new();
    let mut truncated = false;
    loop {
        let chunk = match reader.fill_buf() {
            Ok(&[]) => {
                if !buf.is_empty() || truncated {
                    while matches!(buf.last(), Some(b'\n' | b'\r')) {
                        buf.pop();
                    }
                    on_line(String::from_utf8_lossy(&buf).into_owned());
                    buf.clear();
                }
                break;
            }
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let (consume_len, saw_newline) = match chunk.iter().position(|&b| b == b'\n') {
            Some(pos) => (pos + 1, true),
            None => (chunk.len(), false),
        };
        if !truncated {
            let data = if saw_newline {
                &chunk[..consume_len - 1]
            } else {
                &chunk[..consume_len]
            };
            let room = MAX_UXPLAY_LINE_BYTES.saturating_sub(buf.len());
            let take = data.len().min(room);
            buf.extend_from_slice(&data[..take]);
            if take < data.len() {
                truncated = true;
            }
        }
        reader.consume(consume_len);
        if saw_newline {
            while matches!(buf.last(), Some(b'\n' | b'\r')) {
                buf.pop();
            }
            on_line(String::from_utf8_lossy(&buf).into_owned());
            buf.clear();
            truncated = false;
        }
    }
}

/// UxPlay's and GStreamer's own lines: all of them in the RAM debug log, the problems (redacted,
/// rate-limited) in the journal as `airplay_uxplay_stderr` so HLS/RAOP/GStreamer failures are
/// never silent.
fn log_uxplay(line: &str) {
    static LIMITER: Mutex<LogLineLimiter> = Mutex::new(LogLineLimiter::new(
        SUBPROCESS_LOG_LINES_PER_WINDOW,
        SUBPROCESS_LOG_WINDOW,
    ));
    let line = line.trim();
    if line.is_empty() {
        return;
    }
    debug_log_line(line);
    if is_problem(line) {
        warn_subprocess_line(&LIMITER, "airplay_uxplay_stderr", "uxplay", line);
    }
}

/// Returns `true` for known harmless GStreamer HLS `WARN` lines that flood stderr during normal
/// AirPlay HLS playback while still keeping real `ERROR`/`CRITICAL`/`not-negotiated`/`*** ERROR`
/// lines flagged as problems.
pub fn is_benign_uxplay_warning(line: &str) -> bool {
    if line.starts_with("*** ERROR")
        || [" ERROR ", "CRITICAL", "not-negotiated"]
            .iter()
            .any(|w| line.contains(w))
    {
        return false;
    }
    [
        "Bitrate for fragment not available",
        "section discontinuity",
        "mpegts_packetizer_push_section",
    ]
    .iter()
    .any(|w| line.contains(w))
}

/// A line worth the journal: UxPlay's `*** ERROR`/`*** WARNING` lines, GStreamer's ERROR, WARN
/// and CRITICAL ones (`GST_DEBUG=2`), and failure words from the HLS/RAOP code paths.
pub fn is_problem(line: &str) -> bool {
    if is_benign_uxplay_warning(line) {
        return false;
    }
    if line.starts_with("*** ERROR") || line.starts_with("*** WARNING") {
        return true;
    }
    if [" ERROR ", " WARN ", "CRITICAL", "not-negotiated"]
        .iter()
        .any(|w| line.contains(w))
    {
        return true;
    }
    let lower = line.to_ascii_lowercase();
    ["error", "failed", "failure", "cannot ", "unable to"]
        .iter()
        .any(|w| lower.contains(w))
}

/// Journal budget for one subprocess's stderr: lines per window before suppression.
pub(crate) const SUBPROCESS_LOG_LINES_PER_WINDOW: u32 = 20;
/// Journal budget window for subprocess stderr lines.
pub(crate) const SUBPROCESS_LOG_WINDOW: Duration = Duration::from_secs(60);
/// Longest redacted subprocess line written to the journal.
pub(crate) const SUBPROCESS_LOG_MAX_CHARS: usize = 240;

/// Fixed-window journal budget for chatty subprocess stderr (UxPlay, the WPE canvas helper).
#[derive(Debug)]
pub(crate) struct LogLineLimiter {
    max_per_window: u32,
    window: Duration,
    window_start: Option<Instant>,
    logged: u32,
    suppressed: u32,
}

impl LogLineLimiter {
    pub(crate) const fn new(max_per_window: u32, window: Duration) -> Self {
        Self {
            max_per_window,
            window,
            window_start: None,
            logged: 0,
            suppressed: 0,
        }
    }

    /// `Some(n)` when a line may be logged now, `n` being the lines suppressed since the last
    /// admitted one; `None` while this window's budget is spent.
    pub(crate) fn admit(&mut self, now: Instant) -> Option<u32> {
        if self
            .window_start
            .is_none_or(|start| now.saturating_duration_since(start) >= self.window)
        {
            self.window_start = Some(now);
            self.logged = 0;
        }
        if self.logged >= self.max_per_window {
            self.suppressed = self.suppressed.saturating_add(1);
            return None;
        }
        self.logged += 1;
        Some(std::mem::take(&mut self.suppressed))
    }
}

/// Masks IP addresses (with or without a port) and MAC addresses in a subprocess log line.
fn mask_network_identifiers(line: &str) -> String {
    fn is_candidate(c: char) -> bool {
        c.is_ascii_hexdigit() || matches!(c, ':' | '.' | '[' | ']' | '%')
    }
    fn is_mac(s: &str) -> bool {
        let parts: Vec<&str> = s.split(':').collect();
        parts.len() == 6
            && parts
                .iter()
                .all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_hexdigit()))
    }
    fn is_network_identifier(run: &str) -> bool {
        let looks_like = |s: &str| {
            s.parse::<std::net::IpAddr>().is_ok()
                || s.parse::<std::net::SocketAddr>().is_ok()
                || is_mac(s)
                || s.trim_start_matches('[')
                    .split(['%', ']'])
                    .next()
                    .is_some_and(|ip| ip.contains(':') && ip.parse::<std::net::Ipv6Addr>().is_ok())
        };
        let trimmed = run.trim_end_matches(['.', ':']);
        !trimmed.is_empty()
            && (looks_like(trimmed) || looks_like(trimmed.trim_start_matches(['.', ':'])))
    }
    let mut out = String::with_capacity(line.len());
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        if is_network_identifier(run) {
            out.push_str("[addr]");
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for c in line.chars() {
        if is_candidate(c) {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    out
}

/// Zero-PII form of one subprocess log line: network identifiers masked, then URLs, paths,
/// emails, and secrets dropped by the shared policy redactor, truncated for the journal.
pub(crate) fn redact_subprocess_line(line: &str) -> String {
    let masked = mask_network_identifiers(line.trim());
    quack_agent::policy::redact_live_context_text(&masked, SUBPROCESS_LOG_MAX_CHARS)
}

/// Journals one redacted subprocess line as `event`, within `limiter`'s budget.
pub(crate) fn warn_subprocess_line(
    limiter: &Mutex<LogLineLimiter>,
    event: &'static str,
    source: &'static str,
    line: &str,
) {
    let Some(suppressed) = lock(limiter).admit(Instant::now()) else {
        return;
    };
    let safe = redact_subprocess_line(line);
    if safe.is_empty() {
        return;
    }
    if suppressed > 0 {
        log::warn!(event = event, source = source, suppressed = suppressed; "{source}: {safe} ({suppressed} earlier lines suppressed)");
    } else {
        log::warn!(event = event, source = source; "{source}: {safe}");
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// GStreamer feature rank overrides for UxPlay's subprocess: prefer hardware H.264 decode
/// (`v4l2h264dec`, e.g. Qualcomm Venus `/dev/video6`) while blocking flaky V4L2 M2M decoders
/// (such as `v4l2vp9dec`, which wedges Venus with `-110` timeout). When no V4L2 H.264 device
/// exists (desktop/simulator), GStreamer cleanly autoplugs `avdec_h264`.
pub const UXPLAY_GST_PLUGIN_FEATURE_RANK: &str = "v4l2h264dec:MAX,v4l2vp9dec:NONE,v4l2h265dec:NONE,v4l2vp8dec:NONE,v4l2mpeg4dec:NONE,v4l2mpeg2dec:NONE,v4l2h263dec:NONE,v4l2vc1dec:NONE";

/// GStreamer feature rank override when UxPlay HLS video (`-hls 2`/`3`) is enabled: disables
/// `v4l2h264dec` for `playbin` autoplugging so 1080p H.264 HLS flushing seeks use `avdec_h264`
/// instead of deadlocking Qualcomm Venus V4L2 M2M buffer pools.
pub const UXPLAY_HLS_GST_PLUGIN_FEATURE_RANK: &str = "v4l2h264dec:NONE,v4l2vp9dec:NONE,v4l2h265dec:NONE,v4l2vp8dec:NONE,v4l2mpeg4dec:NONE,v4l2mpeg2dec:NONE,v4l2h263dec:NONE,v4l2vc1dec:NONE";

/// Select the GStreamer feature rank string for UxPlay based on whether HLS video is enabled.
pub fn uxplay_gst_plugin_feature_rank(hls: HlsMode) -> &'static str {
    if matches!(hls, HlsMode::Off) {
        UXPLAY_GST_PLUGIN_FEATURE_RANK
    } else {
        UXPLAY_HLS_GST_PLUGIN_FEATURE_RANK
    }
}

/// UxPlay's GStreamer audio sink: raw PCM on fd 3 (UxPlay adds `sync=…` after it).
pub const AUDIO_SINK: &str = "audio/x-raw,format=S16LE,rate=44100,channels=2 ! fdsink fd=3";

/// The mirrored screen's frames: UxPlay's video sink (crates/quack/src/ui/mirror_video.rs reads it).
pub fn video_socket(dir: &Path) -> PathBuf {
    dir.join("video.sock")
}

/// Detect whether a known hardware V4L2 M2M H.264 decoder (e.g. Qualcomm Venus `/dev/video6`)
/// is exposed under `sysfs_v4l2_dir` (normally `/sys/class/video4linux`).
pub fn detect_hw_h264_decoder_in(sysfs_v4l2_dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(sysfs_v4l2_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let name_path = entry.path().join("name");
        let Ok(name) = std::fs::read_to_string(name_path) else {
            continue;
        };
        let lower = name.trim().to_ascii_lowercase();
        // Match stateful V4L2 M2M H.264 decoders exposed as `v4l2h264dec` (not stateless
        // `rkvdec`/`hantro` decoders which require `v4l2slh264dec`).
        let is_hw_dec = (lower.contains("venus") && lower.contains("dec"))
            || lower.contains("qcom-venus-decoder")
            || lower.contains("bcm2835-codec-decode")
            || lower.contains("s5p-mfc-dec");
        if is_hw_dec {
            return true;
        }
    }
    false
}

/// Runtime check for hardware V4L2 H.264 decoder availability on this Linux host.
pub fn has_hw_h264_decoder() -> bool {
    detect_hw_h264_decoder_in(Path::new("/sys/class/video4linux"))
}

/// UxPlay's command line (software fallback default for deterministic callers).
pub fn uxplay_args(name: &str, port: u16, dir: &Path, hls: HlsMode) -> Vec<String> {
    uxplay_args_with_hw_h264(name, port, dir, hls, false)
}

/// UxPlay's command line: music and screen mirroring, a new sender takes over from the
/// current one, a stable pairing key, our events.
///
/// Uses `v4l2h264dec` when hardware H.264 decode is available (e.g. Qualcomm Venus on ThinkSmart
/// View) and falls back cleanly to `avdec_h264 max-threads=4` in software/simulator environments.
pub fn uxplay_args_with_hw_h264(
    name: &str,
    port: u16,
    dir: &Path,
    hls: HlsMode,
    hw_h264: bool,
) -> Vec<String> {
    let d = dir.to_string_lossy().into_owned();
    let decoder = if hw_h264 {
        "v4l2h264dec"
    } else {
        "avdec_h264 max-threads=4"
    };
    let mut args = vec![
        "-n".into(),
        name.into(),
        "-nh".into(),
        "-p".into(),
        port.to_string(),
        "-s".into(),
        "1280x800".into(),
        "-fps".into(),
        "30".into(),
        "-srgb".into(),
        "no".into(),
        "-vp".into(),
        "h264parse".into(),
        "-vd".into(),
        decoder.into(),
        "-vc".into(),
        "videoconvert ! video/x-raw,format=NV12".into(),
        "-vs".into(),
        format!("unixfdsink socket-path={}", video_socket(dir).display()),
        "-as".into(),
        AUDIO_SINK.into(),
        // Each packet at the time it carries: the sender sends about 2 s ahead of its own
        // playback (its video, its lyrics); on arrival the sound would run ahead of the phone.
        "-async".into(),
        "-nohold".into(),
        "-key".into(),
        format!("{d}/uxplay.pem"),
        "-hc".into(),
        d,
    ];
    args.extend(hls.args());
    args
}

/// One `@hc` line of our UxPlay patch.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The sender's name, when it connects.
    Client(String),
    /// The sender's slider in AirPlay dB: -30 (bottom) to 0 (top), -144 muted.
    Volume(f32),
    Dacp {
        id: String,
        active_remote: String,
    },
    Title(String),
    Artist(String),
    Album(String),
    /// The end of a metadata bundle.
    MetaEnd,
    /// Sender timeline in 44.1 kHz RTP samples, relative to the track start.
    Progress { start: u32, position: u32, duration: u32 },
    /// The cover art's file, or none.
    Cover(Option<PathBuf>),
    /// Audio pipeline started or resumed for a sender.
    AudioStart,
    /// The sender paused or jumped: what is queued must not be heard.
    Flush,
    /// The audio stream was torn down: a pause on iOS (the connection stays).
    Stop,
    /// The screen mirroring or direct HLS video surface started (true) or stopped.
    Mirror(bool),
    /// The sender's real picture's aspect ratio (width / height): the frames may be padded.
    MirrorAspect(f32),
    MirrorTransport(Option<VideoTransport>),
    /// The last connection closed.
    End,
}

fn is_drop_ack(line: &str, key: &str) -> bool {
    !key.is_empty() && line.trim() == key
}

fn parse_session_epoch(rest: &str, key: &str) -> Option<u64> {
    let mut parts = rest.split_ascii_whitespace();
    let k = parts.next()?;
    let ep = parts.next()?.parse::<u64>().ok()?;
    if !k.is_empty() && k == key && ep > 0 && parts.next().is_none() {
        Some(ep)
    } else {
        None
    }
}

fn parse_video_record(line: &str, key: &str) -> Option<Event> {
    let (actual_key, record) = line.split_once(' ')?;
    if actual_key != key {
        return None;
    }
    parse_video_state(record)
}

pub fn parse_video_state(record: &str) -> Option<Event> {
    let trimmed = record.trim();
    if trimmed == "off" {
        Some(Event::MirrorTransport(None))
    } else {
        Some(Event::MirrorTransport(Some(VideoTransport::parse(trimmed)?)))
    }
}

pub fn parse_event(line: &str) -> Option<Event> {
    let rest = line.strip_prefix("@hc ")?.trim_end_matches(['\r', '\n']);
    let (word, arg) = rest.split_once(' ').unwrap_or((rest, ""));
    Some(match word {
        "client" => Event::Client(arg.trim().into()),
        "volume" => Event::Volume(arg.trim().parse().ok()?),
        "dacp" => {
            let (id, ar) = arg.trim().split_once(' ')?;
            Event::Dacp {
                id: id.into(),
                active_remote: ar.trim().into(),
            }
        }
        "meta" => {
            let (tag, text) = arg.split_once(' ').unwrap_or((arg, ""));
            let text = text.trim().to_string();
            match tag {
                "minm" => Event::Title(text),
                "asar" => Event::Artist(text),
                "asal" => Event::Album(text),
                _ => return None,
            }
        }
        "meta-end" => Event::MetaEnd,
        "progress" => {
            let mut values = arg.split_whitespace();
            let start = values.next()?.parse().ok()?;
            let position = values.next()?.parse().ok()?;
            let duration = values.next()?.parse().ok()?;
            if duration == 0 || position > duration || values.next().is_some() {
                return None;
            }
            Event::Progress { start, position, duration }
        }
        "cover" if arg.trim().is_empty() => Event::Cover(None),
        "cover" => Event::Cover(Some(PathBuf::from(arg.trim()))),
        "audio-start" => Event::AudioStart,
        "flush" => Event::Flush,
        "stop" => Event::Stop,
        "mirror" if arg.trim() == "start" => Event::Mirror(true),
        "mirror" if arg.trim() == "stop" => Event::Mirror(false),
        // Direct video has no sender-reported mirroring aspect. Use the decoded size.
        "mirror-size" if arg.trim() == "reset" => Event::MirrorAspect(0.0),
        "mirror-size" => {
            let v: Vec<f32> = arg
                .split_whitespace()
                .filter_map(|x| x.parse().ok())
                .collect();
            let a = match v.as_slice() {
                [ws, hs, ..] if *ws > 0.0 && *hs > 0.0 => ws / hs,
                [_, _, w, h] if *w > 0.0 && *h > 0.0 => w / h,
                _ => return None,
            };
            Event::MirrorAspect(a)
        }
        "end" => Event::End,
        _ => return None,
    })
}

/// Applies one event to what is playing; an event for the core when something worth showing
/// changed.
pub fn apply(now: &mut NowPlaying, ev: &Event) -> Option<MusicEvent> {
    match ev {
        Event::Title(title) => {
            // Another track: its own cover or none, never the previous one's. The iPhone may
            // send the new cover a moment before the new title: that one stays.
            let fresh = now
                .cover_at
                .is_some_and(|t| t.elapsed() < COVER_BEFORE_TITLE);
            if *title != now.title && !fresh {
                now.cover = None;
            }
            if *title != now.title {
                if !now.title.is_empty() && now.metadata_progress_track == now.progress_track {
                    now.timeline = None;
                }
                now.metadata_progress_track = now.progress_track;
            }
            now.title = title.clone();
        }
        Event::Artist(a) => now.artist = a.clone(),
        Event::Album(a) => now.album = a.clone(),
        Event::Client(name) => {
            now.source = name.clone();
            return Some(MusicEvent::Now(now.clone()));
        }
        Event::MetaEnd => return Some(MusicEvent::Now(now.clone())),
        Event::Progress { start, position, duration } => {
            if now.timeline.is_none() && now.progress_track == Some(*start) {
                return None;
            }
            now.progress_track = Some(*start);
            if now.timeline.is_none() && !now.title.is_empty() {
                now.metadata_progress_track = Some(*start);
            }
            now.timeline = Some(TrackTimeline {
                position_ms: u64::from(*position) * 1000 / 44_100,
                duration_ms: u64::from(*duration) * 1000 / 44_100,
                anchored_at: Instant::now(),
            });
            return Some(MusicEvent::Now(now.clone()));
        }
        Event::Cover(path) => {
            now.cover = path.clone();
            now.cover_at = Some(Instant::now());
            return Some(MusicEvent::Now(now.clone()));
        }
        Event::Volume(db) => return Some(MusicEvent::Volume(volume_percent(*db))),
        Event::MirrorAspect(a) => return Some(MusicEvent::MirrorAspect(*a)),
        Event::Dacp { .. }
        | Event::AudioStart
        | Event::Flush
        | Event::Stop
        | Event::End
        | Event::Mirror(_)
        | Event::MirrorTransport(_) => {}
    }
    None
}

/// The slider, -30 (bottom) to 0 (top) dB, -144 when muted, as a percentage of its length.
pub fn volume_percent(db: f32) -> u8 {
    if db <= -100.0 {
        return 0;
    }
    ((db.clamp(-30.0, 0.0) + 30.0) / 30.0 * 100.0).round() as u8
}

#[cfg(test)]
use quack_agent::security::is_safe_subprocess_env_key;

/// Clears `cmd`'s environment and copies only explicitly allowlisted keys (and optional
/// prefix-matched keys such as `"UXPLAY_"` for UxPlay) from the parent process environment.
pub(crate) fn apply_safe_subprocess_env(cmd: &mut Command, extra_prefixes: &[&str]) {
    quack_agent::security::apply_safe_subprocess_env(cmd, extra_prefixes);
}

/// Rejects loopback, unspecified, link-local, multicast, broadcast, or port-0 DACP endpoints
/// so mDNS answers cannot redirect TCP requests to localhost or cloud/host metadata services.
fn validate_dacp_addr(addr: SocketAddr) -> Result<SocketAddr, String> {
    use quack_agent::security::{HttpSchemePolicy, SsrfPolicy, is_blocked_ip};

    if addr.port() == 0 {
        return Err(format!("{addr}: DACP port 0 is not allowed"));
    }
    let policy = SsrfPolicy {
        scheme: HttpSchemePolicy::HttpAndHttps,
        allow_loopback: false,
        allow_private_lan: true,
        allow_cgnat: false,
        allow_query_or_fragment: true,
        block_local_tld: false,
        block_internal_tld: false,
        block_env_placeholders: false,
    };
    if is_blocked_ip(addr.ip(), policy) {
        return Err(format!("{addr}: DACP target IP blocked by SSRF guard"));
    }
    Ok(addr)
}

/// The sender's DACP service through avahi-daemon (it already hears the network's mDNS):
/// `busctl` asks its D-Bus API, the system bus allows that to anyone.
fn resolve_dacp(id: &str) -> Result<SocketAddr, String> {
    let name = dacp_service(id);
    let mut cmd = Command::new("busctl");
    apply_safe_subprocess_env(&mut cmd, &[]);
    let out = cmd
        .args([
            "--system",
            "--json=short",
            "call",
            "org.freedesktop.Avahi",
            "/",
        ])
        .args([
            "org.freedesktop.Avahi.Server",
            "ResolveService",
            "iisssiu",
            "--",
        ])
        // any interface, IPv4, the name, its type, domain, IPv4 address, no flags
        .args(["-1", "0", &name, "_dacp._tcp", "local", "0", "0"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("busctl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{name}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let addr = parse_resolved(&String::from_utf8_lossy(&out.stdout))
        .ok_or_else(|| format!("{name}: no address"))?;
    validate_dacp_addr(addr)
}

/// The sender's DACP-ID header drops leading zeros, its service name has all 16 digits.
pub fn dacp_service(id: &str) -> String {
    format!("iTunes_Ctrl_{id:0>16}")
}

/// busctl's JSON answer of ResolveService (`iissssisqaayu`): the address is the 8th field, the
/// port the 9th.
pub fn parse_resolved(json: &str) -> Option<SocketAddr> {
    let v: serde_json::Value = serde_json::from_str(json.trim()).ok()?;
    let data = v.get("data")?.as_array()?;
    let ip: std::net::IpAddr = data.get(7)?.as_str()?.parse().ok()?;
    let port = u16::try_from(data.get(8)?.as_u64()?).ok()?;
    Some(SocketAddr::new(ip, port))
}

/// One DACP command; the HTTP status.
#[cfg(test)]
fn dacp_get(addr: SocketAddr, cmd: &str, active_remote: &str) -> Result<u16, String> {
    let addr = validate_dacp_addr(addr)?;
    let mut s =
        TcpStream::connect_timeout(&addr, DACP_TIMEOUT).map_err(|e| format!("{addr}: {e}"))?;
    let _ = s.set_nodelay(true);
    let _ = s.set_read_timeout(Some(DACP_TIMEOUT));
    let _ = s.set_write_timeout(Some(DACP_TIMEOUT));
    s.write_all(dacp_request(addr, cmd, active_remote).as_bytes())
        .map_err(|e| format!("{addr}: {e}"))?;
    let mut head = [0u8; 64];
    let n = s.read(&mut head).map_err(|e| format!("{addr}: {e}"))?;
    http_status(&head[..n]).ok_or_else(|| format!("{addr}: not an HTTP answer"))
}

pub fn dacp_request(addr: SocketAddr, cmd: &str, active_remote: &str) -> String {
    format!(
        "GET /ctrl-int/1/{cmd} HTTP/1.1\r\nHost: {addr}\r\nActive-Remote: {active_remote}\r\nConnection: close\r\n\r\n"
    )
}

/// "HTTP/1.1 204 No Content" → 204.
pub fn http_status(head: &[u8]) -> Option<u16> {
    let line = std::str::from_utf8(head).ok()?.lines().next()?;
    let mut parts = line.split_whitespace();
    parts.next().filter(|p| p.starts_with("HTTP/"))?;
    parts.next()?.parse().ok()
}

/// Load or generate a persistent per-unit UUID v4 (`pi`) stored in `<dir>/airplay-pi-uuid`.
pub fn ensure_airplay_pi_uuid(dir: &Path) -> String {
    let path = dir.join("airplay-pi-uuid");
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let trimmed = existing.trim();
        if trimmed.len() == 36
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b'-')
        {
            return trimmed.to_string();
        }
    }
    let uuid = std::fs::read_to_string("/proc/sys/kernel/random/uuid")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| s.len() == 36)
        .unwrap_or_else(|| {
            let mut b = [0u8; 16];
            if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
                let _ = f.read_exact(&mut b);
            }
            b[6] = (b[6] & 0x0f) | 0x40;
            b[8] = (b[8] & 0x3f) | 0x80;
            format!(
                "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
                b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
            )
        });
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::write(&path, &uuid);
    uuid
}

fn sanitize_airplay_model(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed.bytes().all(|b| (0x20..0x7f).contains(&b))
    {
        return None;
    }
    Some(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hls_transport_requires_capability_and_the_current_session() {
        let Some(Event::MirrorTransport(Some(video))) =
            parse_video_record("key 1000 34.0 180.0 0.0 180.0 1", "key")
        else {
            panic!("valid HLS state");
        };
        assert_eq!(video.position, 34.0);
        assert_eq!(video.duration, 180.0);
        assert!(video.playing && video.seekable);
        assert_eq!(video.command(1000, VideoAction::BackTen).as_deref(), Some("1000 -10 0\n"));
        assert_eq!(video.command(1000, VideoAction::ForwardTen).as_deref(), Some("1000 10 0\n"));
        assert_eq!(video.command(1000, VideoAction::Seek(7500)).as_deref(), Some("1000 1 7500\n"));
        assert_eq!(video.command(999, VideoAction::Toggle), None);
        assert_eq!(video.command(1000, VideoAction::Seek(10_001)), None);

        let live = VideoTransport::parse("1000 34 180 0 0 0").unwrap();
        assert!(!live.playing && !live.seekable);
        assert_eq!(live.command(1000, VideoAction::Seek(5000)), None);
        assert_eq!(live.command(1000, VideoAction::Toggle).as_deref(), Some("1000 0 0\n"));
        for invalid in [
            "1000 NaN 180 0 180 1",
            "1000 34 0 0 180 1",
            "1000 -1 180 0 180 1",
            "1000 34 180 0 180 2",
            "0 34 180 0 180 1",
        ] {
            assert!(VideoTransport::parse(invalid).is_none(), "{invalid}");
        }
        assert_eq!(parse_video_record("key off", "key"), Some(Event::MirrorTransport(None)));
        assert_eq!(parse_video_record("forged 1000 34 180 0 180 1", "key"), None);
        assert_eq!(parse_event("@hc video-state 1000 34 180 0 180 1"), None);
        assert_eq!(parse_event("@hc mirror start"), Some(Event::Mirror(true)));
    }

    #[test]
    fn the_patchs_lines() {
        assert_eq!(
            parse_event("@hc client iPhone di Test"),
            Some(Event::Client("iPhone di Test".into()))
        );
        assert_eq!(
            parse_event("@hc volume -12.500000"),
            Some(Event::Volume(-12.5))
        );
        assert_eq!(
            parse_event("@hc dacp 1A2B3C4D5E6F7788 123456789"),
            Some(Event::Dacp {
                id: "1A2B3C4D5E6F7788".into(),
                active_remote: "123456789".into()
            })
        );
        assert_eq!(
            parse_event("@hc meta minm Via con me"),
            Some(Event::Title("Via con me".into()))
        );
        assert_eq!(
            parse_event("@hc meta asar Paolo Conte"),
            Some(Event::Artist("Paolo Conte".into()))
        );
        assert_eq!(
            parse_event("@hc meta asal Gli anni"),
            Some(Event::Album("Gli anni".into()))
        );
        assert_eq!(parse_event("@hc meta asgn Jazz"), None);
        assert_eq!(parse_event("@hc meta-end"), Some(Event::MetaEnd));
        assert_eq!(
            parse_event("@hc cover /var/lib/home-companion/airplay/cover.jpg"),
            Some(Event::Cover(Some(
                "/var/lib/home-companion/airplay/cover.jpg".into()
            )))
        );
        assert_eq!(parse_event("@hc cover"), Some(Event::Cover(None)));
        assert_eq!(parse_event("@hc audio-start"), Some(Event::AudioStart));
        assert_eq!(parse_event("@hc stop"), Some(Event::Stop));
        assert_eq!(parse_event("@hc flush"), Some(Event::Flush));
        assert_eq!(parse_event("@hc mirror start"), Some(Event::Mirror(true)));
        assert_eq!(parse_event("@hc mirror stop"), Some(Event::Mirror(false)));
        assert_eq!(
            parse_event("@hc mirror-size reset"),
            Some(Event::MirrorAspect(0.0))
        );
        assert_eq!(
            parse_event("@hc mirror-size 1112 1600 556 800"),
            Some(Event::MirrorAspect(1112.0 / 1600.0))
        );
        assert_eq!(
            parse_event("@hc mirror-size 0 0 556 800"),
            Some(Event::MirrorAspect(556.0 / 800.0))
        );
        assert_eq!(parse_event("@hc mirror-size"), None);
        assert_eq!(parse_event("@hc end\r"), Some(Event::End));
        assert_eq!(parse_event("@hc volume loud"), None);
        assert_eq!(parse_event("connection request from iPhone"), None);
        assert_eq!(parse_event("Title: @hc end"), None);
    }

    #[test]
    fn a_track_with_its_sender() {
        let mut now = NowPlaying::default();
        let evs: Vec<MusicEvent> = [
            "@hc client iPhone",
            "@hc meta minm Azzurro",
            "@hc meta asar Paolo Conte",
            "@hc meta asal Gli anni",
            "@hc meta-end",
        ]
        .iter()
        .filter_map(|l| parse_event(l))
        .filter_map(|e| apply(&mut now, &e))
        .collect();
        assert_eq!(evs.len(), 2);
        let MusicEvent::Now(n) = &evs[1] else {
            panic!()
        };
        assert_eq!(
            (n.title.as_str(), n.artist.as_str(), n.album.as_str()),
            ("Azzurro", "Paolo Conte", "Gli anni")
        );
        assert_eq!(n.source, "iPhone");
    }

    #[test]
    fn track_timeline_preserves_pause_and_rejects_previous_track_progress() {
        let mut now = NowPlaying::default();
        let progress = |start, position, duration| Event::Progress {
            start,
            position,
            duration,
        };
        apply(&mut now, &Event::Title("First".into()));
        apply(&mut now, &progress(100, 44_100, 441_000));
        let anchor = now.timeline.as_ref().unwrap().anchored_at;
        assert_eq!(now.position_at(anchor + Duration::from_secs(2)), Some(1000));
        now.set_playing(true);
        let anchor = now.timeline.as_ref().unwrap().anchored_at;
        assert_eq!(now.position_at(anchor + Duration::from_secs(2)), Some(3000));

        apply(&mut now, &Event::Title("Second".into()));
        assert_eq!(now.position_ms(), None);
        assert_eq!(apply(&mut now, &progress(100, 88_200, 441_000)), None);
        apply(&mut now, &progress(200, 0, 441_000));
        let anchor = now.timeline.as_ref().unwrap().anchored_at;
        assert_eq!(now.position_at(anchor), Some(0));

        // A sender can also announce the RTP clock before it announces the title.
        apply(&mut now, &progress(300, 44_100, 441_000));
        assert_eq!(now.position_ms(), None);
        apply(&mut now, &Event::Title("Third".into()));
        let anchor = now.timeline.as_ref().unwrap().anchored_at;
        assert_eq!(now.position_at(anchor), Some(1000));

        assert_eq!(parse_event("@hc progress 1 2 3"), Some(progress(1, 2, 3)));
        assert_eq!(parse_event("@hc progress 1 3 2"), None);
        assert_eq!(parse_event("@hc progress 1 0 0"), None);

        // Compensating MixBus audio_latency_ms subtracts queued latency cleanly without underflow.
        now.audio_latency_ms = 220;
        apply(&mut now, &progress(300, 44_100, 441_000));
        let anchor = now.timeline.as_ref().unwrap().anchored_at;
        assert_eq!(now.position_at(anchor), Some(780));
        apply(&mut now, &progress(300, 4_410, 441_000));
        let anchor = now.timeline.as_ref().unwrap().anchored_at;
        assert_eq!(now.position_at(anchor), Some(0));
    }

    #[test]
    fn the_senders_slider_is_a_percentage() {
        assert_eq!(volume_percent(-30.0), 0);
        assert_eq!(volume_percent(-15.0), 50);
        assert_eq!(volume_percent(0.0), 100);
        assert_eq!(volume_percent(-144.0), 0);
        let mut now = NowPlaying::default();
        assert_eq!(
            apply(&mut now, &Event::Volume(-7.5)),
            Some(MusicEvent::Volume(75))
        );
    }

    #[test]
    fn a_cover_just_before_the_title_stays_an_old_one_goes() {
        let mut now = NowPlaying::default();
        apply(&mut now, &Event::Title("First".into()));
        apply(&mut now, &Event::Cover(Some("/x/cover.jpg".into())));
        apply(&mut now, &Event::Title("Second".into()));
        assert!(
            now.cover.is_some(),
            "the cover sent just before the new title"
        );
        now.cover_at = Some(Instant::now() - Duration::from_secs(10));
        apply(&mut now, &Event::Title("Third".into()));
        assert!(now.cover.is_none(), "an old cover is not the new track's");
    }

    #[test]
    fn problems_reach_the_log() {
        assert!(is_problem(
            "0:00:01.2 1 0x1 ERROR   v4l2 gstv4l2object.c: error"
        ));
        assert!(is_problem(
            "*** ERROR: Failed to initialize GStreamer video renderer 1"
        ));
        assert!(!is_problem("Accepted IPv4 client on socket 22"));
    }

    #[test]
    fn hls_and_gstreamer_warnings_reach_the_log() {
        assert!(is_problem(
            "0:00:09.1 77 0xffff WARN   hlsdemux gsthlsdemux.c:1120: Could not fetch the playlist"
        ));
        assert!(is_problem("*** WARNING: no video for 5 seconds"));
        assert!(is_problem("hls: failed to open media playlist (HTTP 403)"));
        assert!(!is_problem("Accepted IPv6 client on socket 23"));
    }

    #[test]
    fn subprocess_lines_are_redacted_before_the_journal() {
        // Built at runtime so the fixture itself never trips tools/check-private.sh.
        let mac = ["aa", "bb", "cc", "dd", "ee", "ff"].join(":");
        let safe = redact_subprocess_line(&format!(
            "raop: connection from 192.0.2.17:52044 [fe80::1c2d:3e4f:5a6b:7c8d]:7000 \
             device {mac} mapped ::ffff:192.0.2.18 url https://cdn.example/x.m3u8"
        ));
        for leaked in [
            "192.0.2.17",
            "fe80::1c2d",
            mac.as_str(),
            "192.0.2.18",
            "cdn.example",
        ] {
            assert!(!safe.contains(leaked), "{leaked} leaked: {safe}");
        }
        assert!(safe.contains("[addr]"), "{safe}");
        // GStreamer timestamps and element names are not network identifiers.
        let gst = redact_subprocess_line("0:00:01.234567890 1 0x1 ERROR v4l2h264dec0 failed");
        assert!(gst.contains("0:00:01.234567890"), "{gst}");
        assert!(gst.contains("v4l2h264dec0"), "{gst}");
        // `sanitize_text` appends one ellipsis after the cap.
        assert!(
            redact_subprocess_line(&"x".repeat(4096)).chars().count()
                <= SUBPROCESS_LOG_MAX_CHARS + 1
        );
    }

    #[test]
    fn subprocess_log_limiter_caps_each_window_and_reports_suppressed_lines() {
        let mut limiter = LogLineLimiter::new(2, Duration::from_secs(60));
        let t0 = Instant::now();
        assert_eq!(limiter.admit(t0), Some(0));
        assert_eq!(limiter.admit(t0), Some(0));
        assert_eq!(limiter.admit(t0), None);
        assert_eq!(limiter.admit(t0 + Duration::from_secs(59)), None);
        assert_eq!(limiter.admit(t0 + Duration::from_secs(60)), Some(2));
        assert_eq!(limiter.admit(t0 + Duration::from_secs(61)), Some(0));
    }

    #[test]
    fn command_line() {
        let cfg = AirplayCfg::default();
        assert_eq!(cfg.hls, HlsMode::Default);
        let a = uxplay_args(
            "Alfred",
            cfg.port,
            Path::new("/var/lib/home-companion/airplay"),
            cfg.hls,
        );
        let pos = |s: &str| a.iter().position(|x| x == s).unwrap();
        assert_eq!(a[pos("-n") + 1], "Alfred");
        assert_eq!(a[pos("-p") + 1], "6010");
        assert_eq!(
            a[pos("-vs") + 1],
            "unixfdsink socket-path=/var/lib/home-companion/airplay/video.sock"
        );
        assert_eq!(a[pos("-vd") + 1], "avdec_h264 max-threads=4");
        assert_eq!(a[pos("-vc") + 1], "videoconvert ! video/x-raw,format=NV12");
        assert!(UXPLAY_GST_PLUGIN_FEATURE_RANK.contains("v4l2vp9dec:NONE"));
        assert!(UXPLAY_GST_PLUGIN_FEATURE_RANK.contains("v4l2h264dec:MAX"));
        assert!(!UXPLAY_GST_PLUGIN_FEATURE_RANK.contains("v4l2h264dec:NONE"));
        assert!(uxplay_gst_plugin_feature_rank(HlsMode::Off).contains("v4l2h264dec:MAX"));
        assert!(uxplay_gst_plugin_feature_rank(HlsMode::Default).contains("v4l2h264dec:NONE"));
        assert!(uxplay_gst_plugin_feature_rank(HlsMode::Level(3)).contains("v4l2h264dec:NONE"));

        let hw = uxplay_args_with_hw_h264(
            "Alfred",
            cfg.port,
            Path::new("/var/lib/home-companion/airplay"),
            cfg.hls,
            true,
        );
        let hw_pos = hw.iter().position(|x| x == "-vd").unwrap();
        assert_eq!(hw[hw_pos + 1], "v4l2h264dec");
        assert_eq!(a[pos("-as") + 1], AUDIO_SINK);
        assert_eq!(a[pos("-hc") + 1], "/var/lib/home-companion/airplay");
        assert_eq!(
            a[pos("-key") + 1],
            "/var/lib/home-companion/airplay/uxplay.pem"
        );
        assert!(a.contains(&"-nh".to_string()) && a.contains(&"-nohold".to_string()));
        assert!(
            a.contains(&"-async".to_string()),
            "packets played at their own time"
        );
        assert!(
            !a.contains(&"-d".to_string()),
            "debug packet/plist dump must stay off by default so handshakes stay fast"
        );
        assert!(is_drop_ack("secret-key\r\n", "secret-key"));
        assert!(!is_drop_ack("wrong-key", "secret-key"));
        assert!(!is_drop_ack("", ""));
        assert_eq!(a[a.len() - 2..], ["-hls", "2"]);
        assert_eq!(a.iter().filter(|arg| *arg == "-hls").count(), 1);

        let hls_off = uxplay_args(
            "Alfred",
            6010,
            Path::new("/var/lib/home-companion/airplay"),
            HlsMode::Off,
        );
        assert_eq!(hls_off, &a[..a.len() - 2]);

        let hls_three = uxplay_args(
            "Alfred",
            6010,
            Path::new("/var/lib/home-companion/airplay"),
            HlsMode::Level(3),
        );
        let hls_pos = hls_three.iter().position(|x| x == "-hls").unwrap();
        assert_eq!(hls_three.get(hls_pos + 1).map(String::as_str), Some("3"));
    }

    #[test]
    fn hls_config_parses_bool_int_and_string() {
        let default: AirplayCfg = toml::from_str("").unwrap();
        assert_eq!(default.hls, HlsMode::Default);
        let on: AirplayCfg = toml::from_str("hls = true").unwrap();
        assert_eq!(on.hls, HlsMode::Default);
        let two_int: AirplayCfg = toml::from_str("hls = 2").unwrap();
        assert_eq!(two_int.hls, HlsMode::Level(2));
        let two_str: AirplayCfg = toml::from_str("hls = \"2\"").unwrap();
        assert_eq!(two_str.hls, HlsMode::Level(2));
        let disabled: AirplayCfg = toml::from_str("hls = false").unwrap();
        assert_eq!(disabled.hls, HlsMode::Off);
    }

    #[test]
    fn avahi_answer() {
        let j = r#"{"type":"iissssisqaayu","data":[4,0,"iTunes_Ctrl_0D5FBE6CF5C2BE3C","_dacp._tcp","local","phone.example",0,"192.0.2.7",49813,[],5]}"#;
        assert_eq!(parse_resolved(j), Some("192.0.2.7:49813".parse().unwrap()));
        assert_eq!(
            dacp_service("D5FBE6CF5C2BE3C"),
            "iTunes_Ctrl_0D5FBE6CF5C2BE3C"
        );
        assert_eq!(
            dacp_service("1A2B3C4D5E6F7788"),
            "iTunes_Ctrl_1A2B3C4D5E6F7788"
        );
        assert_eq!(parse_resolved("{}"), None);
    }

    #[test]
    fn dacp_http() {
        let r = dacp_request("192.0.2.7:3689".parse().unwrap(), "nextitem", "42");
        assert!(r.starts_with("GET /ctrl-int/1/nextitem HTTP/1.1\r\n"));
        assert!(r.contains("\r\nActive-Remote: 42\r\n") && r.ends_with("\r\n\r\n"));
        assert_eq!(http_status(b"HTTP/1.1 204 No Content\r\n"), Some(204));
        assert_eq!(
            http_status(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0"),
            Some(400)
        );
        assert_eq!(http_status(b"garbage"), None);
        assert_eq!(Remote::VolumeDown.command(), "volumedown");
    }

    #[test]
    fn detects_v4l2_h264_decoder_and_rejects_webcam_only_sysfs() {
        let dir = std::env::temp_dir().join(format!("quack-v4l2-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("video0")).unwrap();
        std::fs::write(dir.join("video0/name"), "UVC Camera\n").unwrap();
        assert!(!detect_hw_h264_decoder_in(&dir));

        std::fs::create_dir_all(dir.join("video6")).unwrap();
        std::fs::write(dir.join("video6/name"), "qcom-venus-decoder\n").unwrap();
        assert!(detect_hw_h264_decoder_in(&dir));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn optimistic_seek_accumulates_rapid_taps_and_suppresses_stale_polls() {
        let base_vt = VideoTransport {
            session: 42,
            position: 30.0,
            duration: 180.0,
            seekable: true,
            playing: true,
        };
        let t0 = Instant::now();
        // Rapid double +10s tap accumulates to +20s (50.0s) instead of re-seeking to 40.0s.
        let target1 = base_vt
            .optimistic_seek_target(VideoAction::ForwardTen, None, t0)
            .unwrap();
        assert_eq!(target1, 40.0);
        let mut pending = Some((42, target1, t0 + Duration::from_millis(1600)));
        let target2 = base_vt
            .optimistic_seek_target(VideoAction::ForwardTen, pending, t0 + Duration::from_millis(200))
            .unwrap();
        assert_eq!(target2, 50.0);
        pending = Some((42, target2, t0 + Duration::from_millis(1800)));

        // Stale poll reporting pre-seek 30.2s does not snap UI backwards while settling.
        let stale = VideoTransport { position: 30.2, ..base_vt };
        let reconciled = stale.reconcile_poll(&mut pending, t0 + Duration::from_millis(400));
        assert_eq!(reconciled.position, 50.0);
        assert!(pending.is_some());

        // Once pipeline reaches target keyframe (~50.8s), pending clears and live position wins.
        let settled = VideoTransport { position: 50.8, ..base_vt };
        let reconciled = settled.reconcile_poll(&mut pending, t0 + Duration::from_millis(700));
        assert_eq!(reconciled.position, 50.8);
        assert!(pending.is_none());

        // -10s near start clamps cleanly to 0.0.
        let near_start = VideoTransport { position: 4.0, ..base_vt };
        assert_eq!(
            near_start.optimistic_seek_target(VideoAction::BackTen, None, t0),
            Some(0.0)
        );
    }

    #[test]
    fn dacp_get_rejects_loopback_link_local_multicast_unspecified_and_port_zero() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let loopback = listener.local_addr().unwrap();
        assert!(dacp_get(loopback, "play", "1").is_err());

        let imds_addr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::new(169, 254, 169, 254)), 80);
        let lan_ip = std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 50));
        let lan_port_zero = SocketAddr::new(lan_ip, 0);
        let lan_valid = SocketAddr::new(lan_ip, 3689);
        assert!(dacp_get(imds_addr, "play", "1").is_err(), "IMDS must be blocked");
        assert!(dacp_get(lan_port_zero, "play", "1").is_err(), "port 0 must be blocked");

        for blocked in [
            "127.0.0.1:3689",
            "[::1]:3689",
            "[::ffff:127.0.0.1]:3689",
            "[fe80::1]:3689",
            "0.0.0.0:3689",
            "[::]:3689",
            "224.0.0.1:3689",
        ] {
            let addr: SocketAddr = blocked.parse().unwrap();
            assert!(dacp_get(addr, "play", "1").is_err(), "{blocked} must be blocked");
        }
        assert!(validate_dacp_addr(lan_valid).is_ok());
        assert!(validate_dacp_addr("192.0.2.7:49813".parse().unwrap()).is_ok());
    }

    #[test]
    fn subprocess_env_allowlist_blocks_credentials() {
        for secret in [
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "OPENROUTER_API_KEY",
            "FAL_KEY",
            "ELEVENLABS_API_KEY",
            "QUACK_HA_TOKEN",
            "QUACK_MCP_TOKEN",
            "QUACK_IMAGEN_API_KEY",
        ] {
            assert!(!is_safe_subprocess_env_key(secret, &[]), "{secret} leaked");
            assert!(
                !is_safe_subprocess_env_key(secret, &["UXPLAY_"]),
                "{secret} leaked to uxplay"
            );
        }
        assert!(is_safe_subprocess_env_key("PATH", &[]));
        assert!(is_safe_subprocess_env_key("QUACK_WEB_AUDIO_SOCKET", &[]));
        assert!(!is_safe_subprocess_env_key("UXPLAY_HLS_KEY", &[]));
        assert!(is_safe_subprocess_env_key("UXPLAY_HLS_KEY", &["UXPLAY_"]));
    }

    #[test]
    fn parse_video_state_handles_trimmed_off_and_seekable_hls() {
        assert_eq!(
            parse_video_state(" off \r\n"),
            Some(Event::MirrorTransport(None))
        );
        let Some(Event::MirrorTransport(Some(vt))) =
            parse_video_state(" 1001 12.5 240.0 0.0 240.0 1 ")
        else {
            panic!("expected seekable HLS VideoTransport");
        };
        assert_eq!(vt.session, 1001);
        assert_eq!(vt.position, 12.5);
        assert_eq!(vt.duration, 240.0);
        assert!(vt.seekable);
        assert!(vt.playing);
    }

    #[test]
    fn generates_and_persists_unique_airplay_pi_uuid_and_sanitizes_model() {
        let dir = tempfile::TempDir::new().unwrap();
        let u1 = ensure_airplay_pi_uuid(dir.path());
        assert_eq!(u1.len(), 36);
        let u2 = ensure_airplay_pi_uuid(dir.path());
        assert_eq!(u1, u2);
        assert!(dir.path().join("airplay-pi-uuid").is_file());

        let cfg: AirplayCfg = toml::from_str("model = \"AudioAccessory5,1\"").unwrap();
        assert_eq!(cfg.model.as_deref(), Some("AudioAccessory5,1"));
        assert_eq!(
            sanitize_airplay_model(cfg.model.as_deref()).as_deref(),
            Some("AudioAccessory5,1")
        );
        assert_eq!(sanitize_airplay_model(Some("bad\nmodel")), None);
        assert_eq!(sanitize_airplay_model(Some("")), None);
    }

    #[test]
    fn versioned_airplay_drop_fences_mirror_toctou_and_writes_epoch_scoped_pipe_under_state_lock() {
        use std::io::{BufRead, BufReader, Read};
        use std::process::{Command, Stdio};

        let dir = tempfile::TempDir::new().unwrap();
        let player = Player::headless(48_000);
        let events: Arc<Mutex<Vec<MusicEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_c = Arc::clone(&events);
        let (music, transport_key) = Music::new_headless_qa(
            "Quack",
            dir.path(),
            player.clone(),
            move |ev| events_c.lock().unwrap().push(ev),
        )
        .unwrap();

        let mut cat_child = Command::new("sh")
            .arg("-c")
            .arg("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn pipe sink child");
        let mut cat_stdout = cat_child.stdout.take().unwrap();
        music.attach_test_child(cat_child, transport_key.clone());

        // Start audio + mirror on authenticated UxPlay epoch 7 and verify forged/unkeyed
        // `@hc session` lines cannot advance `latest_uxplay_epoch`.
        music.qa_push_line(&format!("@hc session {transport_key} 7"), &transport_key);
        music.qa_push_line("@hc session wrongkey 999", &transport_key);
        music.qa_push_line("@hc session 999", &transport_key);
        assert_eq!(lock(&music.0.state).latest_uxplay_epoch, 7);

        music.qa_push_line("@hc client iPhone", &transport_key);
        music.qa_push_pcm(&[0u8; 64]);
        music.qa_push_line("@hc mirror start", &transport_key);
        let audio_gen = music.session_gen();
        let mirror_gen = lock(&music.0.state).mirror_gen;
        assert!(audio_gen > 0 && mirror_gen > 0);
        assert!(music.session() && music.is_mirroring());
        assert_eq!(lock(&music.0.state).session_uxplay_epoch, 7);
        assert_eq!(lock(&music.0.state).mirror_uxplay_epoch, 7);

        // `drop_session_for_gen` MUST return false whenever `st.mirroring` is active
        // (preventing mirror TOCTOU teardown even if `st.session == true`).
        assert!(
            !music.drop_session_for_gen(audio_gen),
            "versioned audio drop must fail closed when mirroring is active"
        );
        assert!(music.is_mirroring() && music.session());

        // Finding #1 exact gap (strictly falsifiable):
        // 1) Audio-only on epoch 7 (`!is_mirroring()`), then `@hc session <key> 8` arrives before
        //    `@hc client` / `@hc mirror start`: `drop_session_for_gen` MUST return `false` solely
        //    because `latest_uxplay_epoch (8) > session_uxplay_epoch (7)`.
        // 2) `@hc mirror start` binds epoch 8, then `@hc session <key> 9` arrives before replacement
        //    `@hc mirror start`: `drop_mirror_for_gen` MUST return `false`.
        {
            let gap_dir = tempfile::TempDir::new().unwrap();
            let (music_gap, gap_key) =
                Music::new_headless_qa("Quack", gap_dir.path(), player.clone(), |_| ()).unwrap();
            let mut gap_child = Command::new("sh")
                .arg("-c")
                .arg("cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn gap cat child");
            let mut gap_stdout = gap_child.stdout.take().unwrap();
            music_gap.attach_test_child(gap_child, gap_key.clone());
            music_gap.qa_push_line(&format!("@hc session {gap_key} 7"), &gap_key);
            music_gap.qa_push_line("@hc client iPhone", &gap_key);
            music_gap.qa_push_pcm(&[0u8; 64]);
            assert!(!music_gap.is_mirroring());
            let gap_audio_gen = music_gap.session_gen();
            assert_eq!(lock(&music_gap.0.state).session_uxplay_epoch, 7);

            music_gap.qa_push_line(&format!("@hc session {gap_key} 8"), &gap_key);
            {
                let st = lock(&music_gap.0.state);
                assert_eq!(st.latest_uxplay_epoch, 8);
                assert_eq!(st.session_uxplay_epoch, 7);
                assert!(!st.mirroring);
            }
            assert!(
                !music_gap.drop_session_for_gen(gap_audio_gen),
                "stale audio drop must fail once newer session epoch arrived before client"
            );

            music_gap.qa_push_line("@hc mirror start", &gap_key);
            assert!(music_gap.is_mirroring());
            let gap_mirror_gen = lock(&music_gap.0.state).mirror_gen;
            assert_eq!(lock(&music_gap.0.state).mirror_uxplay_epoch, 8);

            music_gap.qa_push_line(&format!("@hc session {gap_key} 9"), &gap_key);
            {
                let st = lock(&music_gap.0.state);
                assert_eq!(st.latest_uxplay_epoch, 9);
                assert_eq!(st.mirror_uxplay_epoch, 8);
            }
            assert!(
                !music_gap.drop_mirror_for_gen(gap_mirror_gen),
                "stale mirror drop must fail once newer session epoch arrived before mirror start"
            );
            assert!(music_gap.session() && music_gap.is_mirroring());
            if let Some(mut c) = lock(&music_gap.0.child).take() {
                drop(c.stdin.take());
                let _ = c.wait();
            }
            let mut gap_written = String::new();
            gap_stdout.read_to_string(&mut gap_written).unwrap();
            assert!(
                gap_written.is_empty(),
                "rejected epoch-gap drops must write zero bytes: {gap_written:?}"
            );
        }

        // Surviving audio after mirror stop must re-sync `session_uxplay_epoch` AND advance
        // `session_gen` (emitting `MusicEvent::Now` with the new generation) so pre-mirror
        // `survive_audio_gen` is rejected while post-mirror `survive_audio_gen2` drops cleanly.
        {
            let survive_dir = tempfile::TempDir::new().unwrap();
            let survive_events = Arc::new(Mutex::new(Vec::new()));
            let survive_events_c = Arc::clone(&survive_events);
            let (music_survive, survive_key) =
                Music::new_headless_qa("Quack", survive_dir.path(), player.clone(), move |ev| {
                    survive_events_c.lock().unwrap().push(ev);
                })
                .unwrap();
            let mut survive_child = Command::new("sh")
                .arg("-c")
                .arg("cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn survive cat child");
            let mut survive_stdout = survive_child.stdout.take().unwrap();
            music_survive.attach_test_child(survive_child, survive_key.clone());
            music_survive.qa_push_line(&format!("@hc session {survive_key} 7"), &survive_key);
            music_survive.qa_push_line("@hc client iPhone", &survive_key);
            music_survive.qa_push_pcm(&[0u8; 64]);
            let survive_audio_gen = music_survive.session_gen();
            music_survive.qa_push_line(&format!("@hc session {survive_key} 8"), &survive_key);
            music_survive.qa_push_line("@hc mirror start", &survive_key);
            survive_events.lock().unwrap().clear();
            music_survive.qa_push_line("@hc mirror stop", &survive_key);
            assert!(!music_survive.is_mirroring() && music_survive.session());
            let survive_audio_gen2 = music_survive.session_gen();
            assert!(survive_audio_gen2 > survive_audio_gen);
            assert_eq!(lock(&music_survive.0.state).session_uxplay_epoch, 8);
            assert!(
                survive_events
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|ev| matches!(ev, MusicEvent::Now(np) if np.session_gen == survive_audio_gen2)),
                "mirror stop with surviving audio must emit MusicEvent::Now with advanced session_gen"
            );
            assert!(
                !music_survive.drop_session_for_gen(survive_audio_gen),
                "pre-mirror audio gen must NOT drop new epoch 8 after mirror stop"
            );
            assert!(music_survive.session());
            assert!(music_survive.drop_session_for_gen(survive_audio_gen2));
            assert!(!music_survive.session());

            // Already-inactive `@hc end` state on epoch 8 (`session_uxplay_epoch == 0`):
            music_survive.qa_push_line("@hc end", &survive_key);
            assert!(!music_survive.session());
            assert_eq!(lock(&music_survive.0.state).latest_uxplay_epoch, 8);
            assert_eq!(lock(&music_survive.0.state).session_uxplay_epoch, 0);
            assert!(music_survive.drop_session_for_gen(survive_audio_gen2));

            if let Some(mut c) = lock(&music_survive.0.child).take() {
                drop(c.stdin.take());
                let _ = c.wait();
            }
            let mut survive_written = String::new();
            survive_stdout.read_to_string(&mut survive_written).unwrap();
            assert_eq!(survive_written, format!("drop {survive_key} 8\n"));
        }

        // Finding #2 parent guarantee 1: versioned stop with epoch 0 sends zero unversioned commands
        // and does NOT kill the child process.
        {
            let zero_dir = tempfile::TempDir::new().unwrap();
            let (music_zero, zero_key) =
                Music::new_headless_qa("Quack", zero_dir.path(), player.clone(), |_| ()).unwrap();
            let mut zero_child = Command::new("sh")
                .arg("-c")
                .arg("cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn zero-epoch cat child");
            let mut zero_stdout = zero_child.stdout.take().unwrap();
            music_zero.attach_test_child(zero_child, zero_key.clone());
            music_zero.qa_push_line("@hc client Phone", &zero_key);
            music_zero.qa_push_pcm(&[0u8; 64]);
            let zero_gen = music_zero.session_gen();
            assert_eq!(lock(&music_zero.0.state).session_uxplay_epoch, 0);
            assert!(music_zero.drop_session_for_gen(zero_gen));
            assert!(!music_zero.session());
            {
                let mut child_guard = lock(&music_zero.0.child);
                let child = child_guard.as_mut().expect("child must remain present");
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "versioned stop with epoch 0 must not kill live child"
                );
            }
            if let Some(mut c) = lock(&music_zero.0.child).take() {
                drop(c.stdin.take());
                let _ = c.wait();
            }
            let mut zero_written = String::new();
            zero_stdout.read_to_string(&mut zero_written).unwrap();
            assert!(
                zero_written.is_empty(),
                "versioned stop with epoch 0 must never write unversioned drop: {zero_written:?}"
            );
        }

        // Finding #2 parent guarantee 2: versioned stop encountering EPIPE on child stdin clears
        // Rust state and leaves the live child process unkilled.
        {
            let epipe_dir = tempfile::TempDir::new().unwrap();
            let (music_epipe, epipe_key) =
                Music::new_headless_qa("Quack", epipe_dir.path(), player, |_| ()).unwrap();
            let mut epipe_child = Command::new("sh")
                .arg("-c")
                .arg("exec 0<&-; echo READY; exec sleep 30")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn epipe child");
            let mut ready_reader = BufReader::new(epipe_child.stdout.take().unwrap());
            let mut ready_line = String::new();
            ready_reader.read_line(&mut ready_line).unwrap();
            assert_eq!(ready_line.trim(), "READY");

            music_epipe.attach_test_child(epipe_child, epipe_key.clone());
            music_epipe.qa_push_line(&format!("@hc session {epipe_key} 5"), &epipe_key);
            music_epipe.qa_push_line("@hc client Phone", &epipe_key);
            music_epipe.qa_push_pcm(&[0u8; 64]);
            let epipe_gen = music_epipe.session_gen();
            assert_eq!(lock(&music_epipe.0.state).session_uxplay_epoch, 5);
            assert!(music_epipe.drop_session_for_gen(epipe_gen));
            assert!(!music_epipe.session());
            if let Some(mut c) = lock(&music_epipe.0.child).take() {
                assert!(
                    c.try_wait().unwrap().is_none(),
                    "versioned stop hitting pipe EPIPE must not kill live child"
                );
                let _ = c.kill();
                let _ = c.wait();
            }
        }

        // Versioned mirror drop MUST hold `self.0.state` across pipe write (blocking concurrent
        // real-order `@hc session <key> 8` + `@hc mirror start` until pipe write finishes) and
        // include epoch 7.
        let lock_held = Arc::new(AtomicBool::new(false));
        let lock_held_c = Arc::clone(&lock_held);
        let music_c = music.clone();
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        music.set_before_drop_pipe_write_hook(move || {
            lock_held_c.store(music_c.state_is_locked_for_test(), Ordering::Release);
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        });
        let music_drop = music.clone();
        let t_drop = std::thread::spawn(move || music_drop.drop_mirror_for_gen(mirror_gen));
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("drop_mirror_for_gen must reach pipe write hook under state lock");
        assert!(
            lock_held.load(Ordering::Acquire),
            "before_drop_pipe_write_hook must observe self.0.state locked"
        );

        let music_concurrent = music.clone();
        let concurrent_key = transport_key.clone();
        let (concurrent_started_tx, concurrent_started_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (concurrent_done_tx, concurrent_done_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let t_concurrent = std::thread::spawn(move || {
            let _ = concurrent_started_tx.send(());
            music_concurrent.qa_push_line(&format!("@hc session {concurrent_key} 8"), &concurrent_key);
            music_concurrent.qa_push_line("@hc mirror start", &concurrent_key);
            let _ = concurrent_done_tx.send(());
        });
        concurrent_started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("concurrent Mirror 2 thread must enter before block check");
        assert!(
            concurrent_done_rx
                .recv_timeout(Duration::from_millis(60))
                .is_err(),
            "concurrent Mirror 2 arrival must block on self.0.state until pipe write finishes"
        );
        release_tx.send(()).unwrap();
        assert!(t_drop.join().unwrap());
        concurrent_done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("concurrent Mirror 2 arrival must complete once state lock releases");
        t_concurrent.join().unwrap();
        music.qa_push_line(&format!("@hc dropped {transport_key}"), &transport_key);
        assert!(
            music.is_mirroring(),
            "replacement Mirror 2 admitted after drop pipe write must stay mirroring"
        );
        assert_eq!(lock(&music.0.state).mirror_uxplay_epoch, 8);
        assert!(!music.drop_mirror_for_gen(mirror_gen));
        assert!(music.is_mirroring());

        // Close pipe child cleanly (drop child stdin -> EOF -> cat exits) and verify exact written bytes.
        if let Some(mut c) = lock(&music.0.child).take() {
            drop(c.stdin.take());
            let _ = c.wait();
        }
        let mut written = String::new();
        cat_stdout.read_to_string(&mut written).unwrap();
        assert_eq!(written, format!("drop {transport_key} 7\n"));
    }

    #[test]
    fn read_pcm_cross_reader_inflight_chunk_and_presession_pcm_are_fenced() {
        let dir = tempfile::TempDir::new().unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_c = Arc::clone(&events);
        let player = Player::headless(48_000);
        let (music, transport_key) =
            Music::new_headless_qa("Quack", dir.path(), player, move |ev| {
                events_c.lock().unwrap().push(ev);
            })
            .unwrap();

        // 1. Pre-session PCM arriving before stdout session/client must be dropped synchronously.
        let mut pre_cursor = std::io::Cursor::new(vec![1u8; 64]);
        music.read_pcm(&mut pre_cursor);
        assert!(!music.session() && !music.playing());
        assert!(
            !events
                .lock()
                .unwrap()
                .iter()
                .any(|ev| matches!(ev, MusicEvent::Now(_))),
            "pre-session PCM before stdout session/client must not emit MusicEvent::Now"
        );

        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let rd_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let wr_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        let mut wr_file = std::fs::File::from(wr_fd);

        let music_r = music.clone();
        let pcm_thread = std::thread::spawn(move || music_r.read_pcm_fd(rd_fd));

        // 2. Establish active session on epoch 2 (`@hc session` + `@hc client`), then play PCM.
        music.qa_push_line(&format!("@hc session {transport_key} 2"), &transport_key);
        music.qa_push_line("@hc client Phone 2", &transport_key);
        let (play2_tx, play2_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (play2_rel_tx, play2_rel_rx) = std::sync::mpsc::sync_channel::<()>(1);
        music.set_after_pcm_read_hook(move || {
            let _ = play2_tx.send(());
            let _ = play2_rel_rx.recv();
        });
        wr_file.write_all(&[3u8; 64]).unwrap();
        play2_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("read_pcm_fd must read chunk 3");
        // Set next read hook BEFORE releasing chunk 3 so we pause on chunk 4 while chunk 3 completes.
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        music.set_after_pcm_read_hook(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        });
        play2_rel_tx.send(()).unwrap();
        wr_file.write_all(&[4u8; 64]).unwrap();
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("read_pcm_fd must pause on in-flight pre-Stop chunk 4");
        assert!(music.playing());
        let gen2 = music.session_gen();
        let seq_before_stop = music.qa_pcm_drop_seq();

        // 3. While chunk 4 is paused in `read_pcm_fd` (and with UNREAD stale bytes queued in fd 3
        //    both before Stop and while fenced), drop `gen2`, deliver `@hc session 3` + `@hc client
        //    Phone 3`, release chunk 4, and verify BOTH the in-flight chunk AND the queued unread
        //    bytes in fd 3 are dropped/drained without reopening playback, before chunk 5 plays `gen3`.
        wr_file.write_all(&[6u8; 64]).unwrap();
        assert!(music.drop_session_for_gen(gen2));
        assert!(!music.session() && !music.playing());
        assert_ne!(music.qa_pcm_drop_seq(), seq_before_stop);
        wr_file.write_all(&[7u8; 64]).unwrap();
        music.qa_push_line(&format!("@hc session {transport_key} 3"), &transport_key);
        music.qa_push_line("@hc client Phone 3", &transport_key);
        let gen3 = music.session_gen();
        assert!(gen3 > gen2);
        assert!(!music.playing());

        let (post5_tx, post5_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (post5_rel_tx, post5_rel_rx) = std::sync::mpsc::sync_channel::<()>(1);
        music.set_after_pcm_read_hook(move || {
            let _ = post5_tx.send(());
            let _ = post5_rel_rx.recv();
        });
        release_tx.send(()).unwrap();
        assert!(
            post5_rx.recv_timeout(Duration::from_millis(80)).is_err(),
            "unread stale bytes queued in fd 3 before replacement must be drained, not read"
        );
        assert!(
            !music.playing(),
            "stale pre-Stop in-flight PCM chunk and unread pipe bytes must not set playing=true"
        );

        wr_file.write_all(&[5u8; 64]).unwrap();
        post5_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("read_pcm_fd must read fresh post-Stop chunk 5");
        let (end_entered_tx, end_entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (end_rel_tx, end_rel_rx) = std::sync::mpsc::sync_channel::<()>(1);
        music.set_after_pcm_read_hook(move || {
            let _ = end_entered_tx.send(());
            let _ = end_rel_rx.recv();
        });
        post5_rel_tx.send(()).unwrap();
        wr_file.write_all(&[8u8; 64]).unwrap();
        end_entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("read_pcm_fd must pause on chunk 8 before @hc end");
        assert!(music.playing());

        // 4. While chunk 8 is in-flight right before `on_pcm_with_seq`, deliver `@hc end`:
        //    `end_session_all` must atomically close the stream, emit Gone (never trailing Now),
        //    and prevent chunk 8 from reopening the stream when released.
        wr_file.write_all(&[9u8; 64]).unwrap();
        events.lock().unwrap().clear();
        music.qa_push_line("@hc end", &transport_key);
        let (after_end_tx, after_end_rx) = std::sync::mpsc::sync_channel::<()>(1);
        music.set_after_pcm_read_hook(move || {
            let _ = after_end_tx.send(());
        });
        end_rel_tx.send(()).unwrap();
        // Unread [9u8; 64] was drained on `@hc end`, so wait briefly for chunk 8 to complete
        // and verify `after_end_rx` is not even triggered by drained bytes.
        assert!(after_end_rx.recv_timeout(Duration::from_millis(80)).is_err());
        assert!(!music.session() && !music.playing());
        assert!(
            lock(&music.0.state).stream.is_none(),
            "in-flight PCM during @hc end must never leave an orphaned open stream"
        );
        let end_evs = events.lock().unwrap();
        assert!(end_evs.iter().any(|ev| matches!(ev, MusicEvent::Gone)));
        assert!(
            !end_evs.iter().any(|ev| matches!(ev, MusicEvent::Now(_))),
            "@hc end must never emit a transient Now after/during end_session_all: {end_evs:?}"
        );
        drop(end_evs);

        drop(wr_file);
        pcm_thread.join().unwrap();
    }

    #[test]
    fn child_exit_and_end_session_all_emit_no_transient_now_and_reset_epochs() {
        use std::io::Write;
        use std::os::unix::io::FromRawFd;
        use std::process::{Command, Stdio};

        let dir = tempfile::TempDir::new().unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_c = Arc::clone(&events);
        let (gone_tx, gone_rx) = std::sync::mpsc::sync_channel::<()>(2);
        let player = Player::headless(48_000);
        let (music, transport_key) =
            Music::new_headless_qa("Quack", dir.path(), player, move |ev| {
                let is_gone = matches!(ev, MusicEvent::Gone);
                events_c.lock().unwrap().push(ev);
                if is_gone {
                    let _ = gone_tx.send(());
                }
            })
            .unwrap();

        music.qa_push_line(&format!("@hc session {transport_key} 7"), &transport_key);
        music.qa_push_line("@hc client Phone 1", &transport_key);
        music.qa_push_pcm(&[1u8; 64]);
        music.qa_push_line(&format!("@hc session {transport_key} 8"), &transport_key);
        music.qa_push_line("@hc mirror start", &transport_key);
        assert!(music.is_mirroring() && music.session() && music.playing());

        events.lock().unwrap().clear();
        music.end_session_all(false, true);
        assert!(!music.is_mirroring() && !music.session() && !music.playing());
        let st = lock(&music.0.state);
        assert!(st.stream.is_none());
        assert_eq!(st.latest_uxplay_epoch, 0);
        assert_eq!(st.session_uxplay_epoch, 0);
        assert_eq!(st.mirror_uxplay_epoch, 0);
        assert!(!st.drop_fence_active);
        assert_eq!(st.drop_fence_epoch, 0);
        assert!(!st.pcm_stopped);
        drop(st);

        let evs = events.lock().unwrap();
        assert!(
            evs.iter().any(|ev| matches!(ev, MusicEvent::Mirror(None, 0)))
                && evs.iter().any(|ev| matches!(ev, MusicEvent::Gone)),
            "child exit must emit Mirror(None, 0) and Gone: {evs:?}"
        );
        assert!(
            !evs.iter().any(|ev| matches!(ev, MusicEvent::Now(_))),
            "child exit with active audio + mirror must never emit transient MusicEvent::Now: {evs:?}"
        );
        drop(evs);

        // Drain gone signal from direct call above, then test full `finish_child_exit` ordering
        // while `read_pcm_fd` holds buffered fd-3 PCM on an active session whose stream was closed.
        while gone_rx.try_recv().is_ok() {}
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let rd_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let wr_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        let mut wr_file = std::fs::File::from(wr_fd);

        let child = Command::new("sh")
            .arg("-c")
            .arg("sleep 30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn sleep child");
        music.attach_test_child(child, transport_key.clone());

        let music_r = music.clone();
        let pcm_thread = std::thread::spawn(move || music_r.read_pcm_fd(rd_fd));

        music.qa_push_line(&format!("@hc session {transport_key} 9"), &transport_key);
        music.qa_push_line("@hc client Phone 1", &transport_key);
        music.qa_push_pcm(&[1u8; 64]);
        music.close_stream();
        assert!(music.session() && !music.playing());

        let (paused_tx, paused_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (resume_tx, resume_rx) = std::sync::mpsc::sync_channel::<()>(1);
        music.set_after_pcm_read_hook(move || {
            let _ = paused_tx.send(());
            let _ = resume_rx.recv();
        });
        wr_file.write_all(&[2u8; 64]).unwrap();
        paused_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("read_pcm_fd must pause holding buffered PCM before supervisor exit");

        events.lock().unwrap().clear();
        let music_exit = music.clone();
        let exit_thread = std::thread::spawn(move || music_exit.finish_child_exit(Some(pcm_thread)));
        gone_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("finish_child_exit must emit Gone via end_session_all before joining reader");
        drop(wr_file);
        resume_tx.send(()).unwrap();
        let _ = exit_thread.join().unwrap();

        assert!(!music.session() && !music.playing());
        let st = lock(&music.0.state);
        assert!(st.stream.is_none());
        assert_eq!(st.latest_uxplay_epoch, 0);
        assert_eq!(st.session_uxplay_epoch, 0);
        assert_eq!(st.mirror_uxplay_epoch, 0);
        assert!(!st.drop_fence_active);
        assert_eq!(st.drop_fence_epoch, 0);
        assert!(!st.pcm_stopped);
        drop(st);
        let evs = events.lock().unwrap();
        assert!(evs.iter().any(|ev| matches!(ev, MusicEvent::Gone)));
        assert!(
            !evs.iter().any(|ev| matches!(ev, MusicEvent::Now(_))),
            "supervisor exit must never let buffered fd-3 PCM reopen stream or emit Now: {evs:?}"
        );
    }

    #[test]
    fn replacement_client_clears_prior_dacp_credentials_without_dacp_event() {
        use std::io::Read;
        use std::net::TcpListener;

        let dir = tempfile::TempDir::new().unwrap();
        let player = Player::headless(48_000);
        let (music, transport_key) =
            Music::new_headless_qa("Quack", dir.path(), player, |_| ()).unwrap();

        music.qa_push_line(&format!("@hc session {transport_key} 1"), &transport_key);
        music.qa_push_line("@hc client Phone 1", &transport_key);
        music.qa_push_line("@hc dacp 1111 ar1", &transport_key);
        let gen1 = music.session_gen();
        assert!(lock(&music.0.state).dacp.is_some());

        // Producer post-admit order: `@hc session -> @hc client -> @hc dacp` binds Phone 2.
        music.qa_push_line(&format!("@hc session {transport_key} 2"), &transport_key);
        music.qa_push_line("@hc client Phone 2", &transport_key);
        music.qa_push_line("@hc dacp 2222 ar2", &transport_key);
        let gen2 = music.session_gen();
        assert!(gen2 > gen1);
        {
            let st = lock(&music.0.state);
            let d = st.dacp.as_ref().expect("Phone 2 DACP must bind");
            assert_eq!(d.id, "2222");
            assert_eq!(d.active_remote, "ar2");
            assert_eq!(d.uxplay_epoch, 2);
        }

        // Replacement client connects on epoch 3 WITHOUT its own `@hc dacp`:
        // stale Phone 2 DACP credentials MUST be cleared immediately.
        music.qa_push_line(&format!("@hc session {transport_key} 3"), &transport_key);
        music.qa_push_line("@hc client Phone 3", &transport_key);
        let gen3 = music.session_gen();
        assert!(gen3 > gen2);
        assert!(
            lock(&music.0.state).dacp.is_none(),
            "new sender must never inherit previous phone's DACP credentials"
        );
        assert_eq!(
            music.send_remote_for_gen(gen3, Remote::Pause),
            Err("no remote from this sender".to_string())
        );

        // Order check: `@hc dacp` arriving BEFORE `@hc client` on epoch 4 must NOT be wiped,
        // and an in-flight `send_remote_for_gen` must abort with zero bytes if epoch 5 arrives
        // BEFORE Phone 5's `@hc client`.
        music.qa_push_line(&format!("@hc session {transport_key} 4"), &transport_key);
        music.qa_push_line("@hc dacp 4444 ar4", &transport_key);
        music.qa_push_line("@hc client Phone 4", &transport_key);
        let gen4 = music.session_gen();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let listener_addr = listener.local_addr().unwrap();
        {
            let mut st = lock(&music.0.state);
            let d = st.dacp.as_mut().expect("Phone 4 DACP must bind");
            assert_eq!(d.id, "4444");
            assert_eq!(d.uxplay_epoch, 4);
            d.addr = Some("192.0.2.7:3689".parse().unwrap());
        }
        music.set_dacp_test_addr_map(Arc::new(move |_| listener_addr));
        let received_bytes = Arc::new(Mutex::new(Vec::<u8>::new()));
        let received_c = Arc::clone(&received_bytes);
        let accept_thread = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                let _ = stream.read_to_end(&mut received_c.lock().unwrap());
            }
        });

        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        music.set_before_dacp_send_hook(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        });
        let music_send = music.clone();
        let send_thread =
            std::thread::spawn(move || music_send.send_remote_for_gen(gen4, Remote::Pause));
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("send_remote_for_gen must reach before_dacp_send_hook");

        music.qa_push_line(&format!("@hc session {transport_key} 5"), &transport_key);
        release_tx.send(()).unwrap();
        assert_eq!(
            send_thread.join().unwrap(),
            Ok(false),
            "new session epoch before @hc client must abort stale Phone 4 DACP send"
        );
        accept_thread.join().unwrap();
        assert!(
            received_bytes.lock().unwrap().is_empty(),
            "aborted DACP request must write zero HTTP bytes"
        );
        assert_eq!(
            music.send_remote_for_gen(gen4, Remote::Pause),
            Ok(false),
            "Lock 1 must also reject stale DACP epoch once latest_uxplay_epoch advances"
        );
    }

    #[test]
    fn drop_stalled_mirror_is_fenced_by_mirror_gen_and_video_session() {
        use std::io::Read;
        use std::process::{Command, Stdio};

        let dir = tempfile::TempDir::new().unwrap();
        let player = Player::headless(48_000);
        let (music, transport_key) =
            Music::new_headless_qa("Quack", dir.path(), player, |_| ()).unwrap();

        let mut cat = Command::new("sh")
            .arg("-c")
            .arg("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn cat");
        let mut cat_stdout = cat.stdout.take().unwrap();
        music.attach_test_child(cat, transport_key.clone());

        music.qa_push_line(&format!("@hc session {transport_key} 7"), &transport_key);
        music.qa_push_line("@hc mirror start", &transport_key);
        music.qa_push_line(
            &format!("@hc video-state {transport_key} 101 12.000 120.000 0.000 120.000 1"),
            &transport_key,
        );
        let mirror_gen1 = lock(&music.0.state).mirror_gen;
        assert!(!music.drop_stalled_mirror(mirror_gen1, 999));
        assert!(music.is_mirroring());

        // Replacement Mirror 2 arrives on epoch 8 with session 202 before stall worker fires:
        // stale `(mirror_gen1, 101)` must be rejected without touching Mirror 2.
        music.qa_push_line(&format!("@hc session {transport_key} 8"), &transport_key);
        music.qa_push_line("@hc mirror start", &transport_key);
        music.qa_push_line(
            &format!("@hc video-state {transport_key} 202 1.000 60.000 0.000 60.000 1"),
            &transport_key,
        );
        let mirror_gen2 = lock(&music.0.state).mirror_gen;
        assert!(mirror_gen2 > mirror_gen1);
        assert!(!music.drop_stalled_mirror(mirror_gen1, 101));
        assert!(music.is_mirroring());

        // Matching stalled `(mirror_gen2, 202)` drops cleanly with versioned epoch 8.
        assert!(music.drop_stalled_mirror(mirror_gen2, 202));
        assert!(!music.is_mirroring());
        if let Some(mut c) = lock(&music.0.child).take() {
            drop(c.stdin.take());
            let _ = c.wait();
        }
        let mut written = String::new();
        cat_stdout.read_to_string(&mut written).unwrap();
        assert_eq!(written, format!("drop {transport_key} 8\n"));
    }

    #[test]
    fn stop_and_end_late_fd3_writes_stay_fenced_with_paused_reader() {
        use std::io::Write;
        use std::os::unix::io::FromRawFd;

        let dir = tempfile::TempDir::new().unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_c = Arc::clone(&events);
        let player = Player::headless(48_000);
        let (music, transport_key) =
            Music::new_headless_qa("Quack", dir.path(), player, move |ev| {
                events_c.lock().unwrap().push(ev);
            })
            .unwrap();

        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let rd_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let wr_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        let mut wr_file = std::fs::File::from(wr_fd);
        let music_r = music.clone();
        let pcm_thread = std::thread::spawn(move || music_r.read_pcm_fd(rd_fd));

        // Establish active audio stream on epoch 1.
        music.qa_push_line(&format!("@hc session {transport_key} 1"), &transport_key);
        music.qa_push_line("@hc client Phone 1", &transport_key);
        music.qa_push_line("@hc audio-start", &transport_key);
        let (c1_tx, c1_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (c1_rel_tx, c1_rel_rx) = std::sync::mpsc::sync_channel::<()>(1);
        music.set_after_pcm_read_hook(move || {
            let _ = c1_tx.send(());
            let _ = c1_rel_rx.recv();
        });
        wr_file.write_all(&[1u8; 64]).unwrap();
        c1_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        c1_rel_tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(40));
        assert!(music.playing());

        // Deliver `@hc stop`: late fd-3 writes BEFORE `@hc audio-start` must be rejected
        // even with post-Stop `pcm_drop_seq` and active session.
        music.qa_push_line("@hc stop", &transport_key);
        assert!(lock(&music.0.state).pcm_stopped && !music.playing());
        events.lock().unwrap().clear();

        let (late_stop_tx, late_stop_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (late_stop_rel_tx, late_stop_rel_rx) = std::sync::mpsc::sync_channel::<()>(1);
        music.set_after_pcm_read_hook(move || {
            let _ = late_stop_tx.send(());
            let _ = late_stop_rel_rx.recv();
        });
        wr_file.write_all(&[2u8; 64]).unwrap();
        late_stop_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader must read late chunk written after @hc stop");
        late_stop_rel_tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(40));
        assert!(!music.playing() && lock(&music.0.state).stream.is_none());
        assert!(
            !events
                .lock()
                .unwrap()
                .iter()
                .any(|ev| matches!(ev, MusicEvent::Now(_))),
            "late PCM after @hc stop must never emit MusicEvent::Now"
        );

        // Second check on `@hc stop`: pause in-flight chunk 2b while unread chunk 2c sits in fd 3,
        // send `@hc audio-start`, verify BOTH 2b and 2c are dropped/drained, then chunk 3 plays.
        let (inflight_stop_tx, inflight_stop_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (inflight_stop_rel_tx, inflight_stop_rel_rx) = std::sync::mpsc::sync_channel::<()>(1);
        music.set_after_pcm_read_hook(move || {
            let _ = inflight_stop_tx.send(());
            let _ = inflight_stop_rel_rx.recv();
        });
        wr_file.write_all(&[3u8; 64]).unwrap();
        inflight_stop_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        wr_file.write_all(&[4u8; 64]).unwrap();
        music.qa_push_line("@hc audio-start", &transport_key);
        assert!(!lock(&music.0.state).pcm_stopped);
        inflight_stop_rel_tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(40));
        assert!(!music.playing(), "stale chunk + unread bytes across audio-start must not reopen");

        let (resume_tx, resume_rx) = std::sync::mpsc::sync_channel::<()>(1);
        music.set_after_pcm_read_hook(move || {
            let _ = resume_tx.send(());
        });
        wr_file.write_all(&[5u8; 64]).unwrap();
        resume_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        std::thread::sleep(Duration::from_millis(40));
        assert!(music.playing());

        // Deliver `@hc end`: late fd-3 writes AFTER `@hc end` while reader is paused must stay
        // fenced until replacement session opens and drains them atomically.
        music.qa_push_line("@hc end", &transport_key);
        assert!(!music.session() && !music.playing());
        assert!(lock(&music.0.state).drop_fence_active);
        events.lock().unwrap().clear();

        let (late_end_tx, late_end_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (late_end_rel_tx, late_end_rel_rx) = std::sync::mpsc::sync_channel::<()>(1);
        music.set_after_pcm_read_hook(move || {
            let _ = late_end_tx.send(());
            let _ = late_end_rel_rx.recv();
        });
        wr_file.write_all(&[6u8; 64]).unwrap();
        late_end_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader must read late chunk written after @hc end");
        // Write another unread chunk into fd 3 right BEFORE replacement sender opens session 2.
        wr_file.write_all(&[7u8; 64]).unwrap();
        music.qa_push_line(&format!("@hc session {transport_key} 2"), &transport_key);
        music.qa_push_line("@hc client Phone 2", &transport_key);
        assert!(music.session() && !music.playing());
        assert!(!lock(&music.0.state).drop_fence_active);
        late_end_rel_tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(40));
        assert!(
            !music.playing(),
            "late post-@hc-end chunk and unread fd-3 bytes must never leak to Phone 2"
        );

        let (p2_tx, p2_rx) = std::sync::mpsc::sync_channel::<()>(1);
        music.set_after_pcm_read_hook(move || {
            let _ = p2_tx.send(());
        });
        wr_file.write_all(&[8u8; 64]).unwrap();
        p2_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        std::thread::sleep(Duration::from_millis(40));
        assert!(music.playing());

        drop(wr_file);
        pcm_thread.join().unwrap();
    }

    #[test]
    fn watch_idle_resets_stall_timer_on_new_mirror_gen_before_transport_update() {
        let dir = tempfile::TempDir::new().unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_c = Arc::clone(&events);
        let player = Player::headless(48_000);
        let (music, transport_key) =
            Music::new_headless_qa("Quack", dir.path(), player, move |ev| {
                events_c.lock().unwrap().push(ev);
            })
            .unwrap();

        music.qa_push_line(&format!("@hc session {transport_key} 7"), &transport_key);
        music.qa_push_line("@hc mirror start", &transport_key);
        music.qa_push_line(
            &format!("@hc video-state {transport_key} 101 12.000 120.000 0.000 120.000 1"),
            &transport_key,
        );
        let mirror_gen1 = lock(&music.0.state).mirror_gen;
        let t0 = Instant::now();
        let mut last_hls_pos = None;
        assert_eq!(music.poll_hls_stall(&mut last_hls_pos, t0), None);
        assert_eq!(
            music.poll_hls_stall(&mut last_hls_pos, t0 + Duration::from_secs(13)),
            Some((mirror_gen1, 101))
        );

        // New mirror starts BEFORE its `@hc video-state` arrives: retained `video_transport` and
        // `pending_video_seek` must be cleared immediately and `poll_hls_stall` must reset.
        events.lock().unwrap().clear();
        lock(&music.0.state).pending_video_seek = Some((101, 45.0, t0 + Duration::from_secs(5)));
        music.qa_push_line(&format!("@hc session {transport_key} 8"), &transport_key);
        music.qa_push_line("@hc mirror start", &transport_key);
        let mirror_gen2 = lock(&music.0.state).mirror_gen;
        assert!(mirror_gen2 > mirror_gen1);
        assert!(lock(&music.0.state).video_transport.is_none());
        assert!(lock(&music.0.state).pending_video_seek.is_none());
        assert!(
            events
                .lock()
                .unwrap()
                .iter()
                .any(|ev| matches!(ev, MusicEvent::MirrorTransport(None)))
        );
        assert_eq!(
            music.poll_hls_stall(&mut last_hls_pos, t0 + Duration::from_secs(14)),
            None
        );

        // Even if Mirror 2 reports the same numeric session id before another 12s pass, its timer
        // starts fresh at t0 + 14s and only fires once Mirror 2 itself stalls for >= 12s.
        music.qa_push_line(
            &format!("@hc video-state {transport_key} 101 12.000 120.000 0.000 120.000 1"),
            &transport_key,
        );
        assert_eq!(
            music.poll_hls_stall(&mut last_hls_pos, t0 + Duration::from_secs(14)),
            None
        );
        assert_eq!(
            music.poll_hls_stall(&mut last_hls_pos, t0 + Duration::from_secs(20)),
            None
        );
        assert_eq!(
            music.poll_hls_stall(&mut last_hls_pos, t0 + Duration::from_secs(26)),
            Some((mirror_gen2, 101))
        );

        // Direct transition without any empty-transport intermediate poll: Mirror 3 immediately
        // pushes `@hc video-state` with identical session & position (`101`, `12.000`), and
        // `poll_hls_stall` must still reset because `mirror_gen3 != mirror_gen2`.
        music.qa_push_line(&format!("@hc session {transport_key} 9"), &transport_key);
        music.qa_push_line("@hc mirror start", &transport_key);
        let mirror_gen3 = lock(&music.0.state).mirror_gen;
        assert!(mirror_gen3 > mirror_gen2);
        music.qa_push_line(
            &format!("@hc video-state {transport_key} 101 12.000 120.000 0.000 120.000 1"),
            &transport_key,
        );
        assert_eq!(
            music.poll_hls_stall(&mut last_hls_pos, t0 + Duration::from_secs(27)),
            None
        );
        assert_eq!(
            music.poll_hls_stall(&mut last_hls_pos, t0 + Duration::from_secs(38)),
            None
        );
        assert_eq!(
            music.poll_hls_stall(&mut last_hls_pos, t0 + Duration::from_secs(39)),
            Some((mirror_gen3, 101))
        );
    }

    #[test]
    fn same_client_mirror_cycle_preserves_dacp_and_epoch_advance_blocks_remote_failed_rollback() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let dir = tempfile::TempDir::new().unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_c = Arc::clone(&events);
        let player = Player::headless(48_000);
        let (music, transport_key) =
            Music::new_headless_qa("Quack", dir.path(), player, move |ev| {
                events_c.lock().unwrap().push(ev);
            })
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let listener_addr = listener.local_addr().unwrap();
        let first_req_bytes = Arc::new(Mutex::new(Vec::<u8>::new()));
        let first_req_c = Arc::clone(&first_req_bytes);
        let (req2_received_tx, req2_received_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (send_err_tx, send_err_rx) = std::sync::mpsc::sync_channel::<()>(1);
        fn read_request_line(stream: &mut std::net::TcpStream) -> String {
            let mut buf = Vec::with_capacity(128);
            let mut byte = [0u8; 1];
            while buf.len() < 4096 {
                match stream.read(&mut byte) {
                    Ok(0) => break,
                    Ok(_) => {
                        buf.push(byte[0]);
                        if byte[0] == b'\n' {
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => panic!("failed reading request line from DACP socket: {e}"),
                }
            }
            assert!(
                buf.ends_with(b"\r\n"),
                "DACP request line must end with CRLF before acknowledging receipt, got: {:?}",
                String::from_utf8_lossy(&buf)
            );
            String::from_utf8(buf).expect("valid UTF-8 DACP request line")
        }
        let server_thread = std::thread::spawn(move || {
            if let Ok((mut s1, _)) = listener.accept() {
                let _ = s1.set_read_timeout(Some(Duration::from_millis(200)));
                let req_line = read_request_line(&mut s1);
                assert_eq!(
                    req_line, "GET /ctrl-int/1/pause HTTP/1.1\r\n",
                    "s1 must receive complete pause request line"
                );
                first_req_c.lock().unwrap().extend_from_slice(req_line.as_bytes());
                let _ = s1.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n");
            }
            if let Ok((mut s2, _)) = listener.accept() {
                let _ = s2.set_read_timeout(Some(Duration::from_millis(500)));
                let req_line = read_request_line(&mut s2);
                assert_eq!(
                    req_line, "GET /ctrl-int/1/pause HTTP/1.1\r\n",
                    "s2 must receive complete pause request line before advancing epoch"
                );
                let _ = req2_received_tx.send(());
                let _ = send_err_rx.recv();
                // Return invalid HTTP response AFTER epoch advances so `send_remote_for_gen`
                // finishes Lock 4, enters `if res.is_err()`, and exercises rollback gating.
                let _ = s2.write_all(b"GARBAGE\r\n\r\n");
            }
        });

        // Audio session on epoch 1 with DACP bound.
        music.qa_push_line(&format!("@hc session {transport_key} 1"), &transport_key);
        music.qa_push_line("@hc client Phone 1", &transport_key);
        music.qa_push_line("@hc dacp 1111 ar1", &transport_key);
        {
            let mut st = lock(&music.0.state);
            let d = st.dacp.as_mut().expect("Phone 1 DACP must bind");
            d.addr = Some("192.0.2.7:3689".parse().unwrap());
        }
        music.set_dacp_test_addr_map(Arc::new(move |_| listener_addr));

        // Same client mirrors on epoch 2 and stops mirroring: surviving audio rebinds DACP to epoch 2.
        music.qa_push_line(&format!("@hc session {transport_key} 2"), &transport_key);
        music.qa_push_line("@hc mirror start", &transport_key);
        assert!(music.is_mirroring());
        music.qa_push_line("@hc mirror stop", &transport_key);
        assert!(!music.is_mirroring());
        let surviving_gen = music.session_gen();
        {
            let st = lock(&music.0.state);
            assert_eq!(st.session_uxplay_epoch, 2);
            let d = st.dacp.as_ref().expect("same-client mirror cycle must keep DACP");
            assert_eq!(d.uxplay_epoch, 2);
        }
        assert_eq!(music.send_remote_for_gen(surviving_gen, Remote::Pause), Ok(true));
        assert!(!first_req_bytes.lock().unwrap().is_empty());

        // Start `remote_for_gen` with optimistic pause flip: let request 2 pass Lock 4 and write
        // to the socket, then advance epoch BEFORE server sends malformed response (`res.is_err()`).
        let done_rx = music.subscribe_dacp_worker_done_for_test();
        {
            let mut st = lock(&music.0.state);
            st.now.set_playing(true);
        }
        events.lock().unwrap().clear();
        music.remote_for_gen(surviving_gen, Remote::Pause);
        req2_received_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("second remote_for_gen request must pass Lock 4 and reach server");
        assert!(!lock(&music.0.state).now.playing);

        // Epoch 3 arrives (`@hc session` before `@hc client`): `remote()` (`expected_gen == 0`) must
        // refuse while epoch mismatches, and epoch 2's error must NOT roll back `now` or emit `RemoteFailed`.
        events.lock().unwrap().clear();
        music.qa_push_line(&format!("@hc session {transport_key} 3"), &transport_key);
        music.remote(Remote::Play);
        assert!(!lock(&music.0.state).now.playing);

        send_err_tx.send(()).unwrap();
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)), Ok(surviving_gen));
        assert_eq!(
            music.0.dacp_worker_err_count.load(Ordering::Acquire),
            1,
            "worker must genuinely take res.is_err() rollback branch"
        );
        assert!(
            !lock(&music.0.state).now.playing,
            "stale DACP error after epoch advance must not roll back UI state"
        );
        assert!(
            !events
                .lock()
                .unwrap()
                .iter()
                .any(|ev| matches!(ev, MusicEvent::RemoteFailed(_, _, _))),
            "stale DACP error after epoch advance must not emit RemoteFailed"
        );
        assert_eq!(
            music.apply_remote_failed_mute(Remote::Pause, surviving_gen, 2),
            None,
            "core mute fallback must refuse stale epoch when latest_uxplay_epoch moved on"
        );
        assert!(!music.muted());

        // Current epoch applies `apply_remote_failed_mute` cleanly.
        music.qa_push_line(&format!("@hc session {transport_key} 4"), &transport_key);
        music.qa_push_line("@hc client Phone 4", &transport_key);
        let gen4 = music.session_gen();
        assert_eq!(
            music.apply_remote_failed_mute(Remote::Pause, gen4, 4),
            Some(true)
        );
        assert!(music.muted());

        server_thread.join().unwrap();
    }

    #[test]
    fn start_pcm_reader_registers_fd_before_first_event_and_drains_pre_end_bytes() {
        use std::io::Write;
        use std::os::unix::io::FromRawFd;

        let dir = tempfile::TempDir::new().unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_c = Arc::clone(&events);
        let player = Player::headless(48_000);
        let (music, transport_key) =
            Music::new_headless_qa("Quack", dir.path(), player, move |ev| {
                events_c.lock().unwrap().push(ev);
            })
            .unwrap();

        let wait_playing = || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if music.playing() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("music did not enter playing state before deadline");
        };

        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let rd_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let mut wr_file = unsafe { std::fs::File::from_raw_fd(fds[1]) };

        assert_eq!(music.0.pcm_pipe_fd.load(Ordering::Acquire), -1);
        let chunk_done_rx = music.subscribe_pcm_chunk_done_for_test();
        let pcm_thread = music
            .start_pcm_reader(rd_fd)
            .expect("start_pcm_reader must register O_NONBLOCK fd cleanly");
        let registered_fd = music.0.pcm_pipe_fd.load(Ordering::Acquire);
        assert!(
            registered_fd >= 0,
            "pcm_pipe_fd must be published before supervise begins reading stdout"
        );
        let flags = unsafe { libc::fcntl(registered_fd, libc::F_GETFL) };
        assert_ne!(flags, -1);
        assert_ne!(
            flags & libc::O_NONBLOCK,
            0,
            "start_pcm_reader must configure O_NONBLOCK itself"
        );

        music.qa_push_line(&format!("@hc session {transport_key} 1"), &transport_key);
        music.qa_push_line("@hc client Phone 1", &transport_key);
        wr_file.write_all(&[1u8; 64]).unwrap();
        chunk_done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        wait_playing();

        let (paused_tx, paused_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (rel_tx, rel_rx) = std::sync::mpsc::sync_channel::<()>(1);
        music.set_after_pcm_read_hook(move || {
            let _ = paused_tx.send(());
            let _ = rel_rx.recv();
        });
        wr_file.write_all(&[8u8; 64]).unwrap();
        paused_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Queue unread bytes BEFORE `@hc end` and immediate replacement Phone 2.
        wr_file.write_all(&[9u8; 64]).unwrap();
        events.lock().unwrap().clear();
        music.qa_push_line("@hc end", &transport_key);
        music.qa_push_line(&format!("@hc session {transport_key} 2"), &transport_key);
        music.qa_push_line("@hc client Phone 2", &transport_key);
        assert!(music.session() && !music.playing());
        assert!(!lock(&music.0.state).drop_fence_active);
        let mut probe = [0u8; 1];
        let n = unsafe { libc::read(registered_fd, probe.as_mut_ptr().cast(), 1) };
        let err = std::io::Error::last_os_error().raw_os_error();
        assert_eq!(
            n, -1,
            "queued pre-End PCM bytes ([9; 64]) must already be drained while reader is paused, got byte {:?}",
            probe[0]
        );
        assert!(
            err == Some(libc::EAGAIN) || err == Some(libc::EWOULDBLOCK),
            "expected EAGAIN/EWOULDBLOCK on drained pipe, got {err:?}"
        );

        rel_tx.send(()).unwrap();
        chunk_done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("paused stale chunk must complete drop check before checking silence");
        assert!(!music.playing());
        assert!(
            !events
                .lock()
                .unwrap()
                .iter()
                .any(|ev| matches!(ev, MusicEvent::Now(n) if n.playing)),
            "stale pre-End bytes must never reopen Phone 2 playback"
        );

        wr_file.write_all(&[10u8; 64]).unwrap();
        chunk_done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        wait_playing();

        drop(wr_file);
        pcm_thread.join().unwrap();
        assert_eq!(music.0.pcm_pipe_fd.load(Ordering::Acquire), -1);
    }

    #[test]
    fn hls_replacement_acceptance_epoch_blocks_stale_remote_failed_and_fences_pcm() {
        let dir = tempfile::TempDir::new().unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_c = Arc::clone(&events);
        let player = Player::headless(48_000);
        let (music, transport_key) =
            Music::new_headless_qa("Quack", dir.path(), player, move |ev| {
                events_c.lock().unwrap().push(ev);
            })
            .unwrap();

        // Active Phone 1 audio session on epoch 1.
        music.qa_push_line(&format!("@hc session {transport_key} 1"), &transport_key);
        music.qa_push_line("@hc client Phone 1", &transport_key);
        music.qa_push_line("@hc dacp 1111 ar1", &transport_key);
        let gen1 = music.session_gen();
        assert_eq!(lock(&music.0.state).latest_uxplay_epoch, 1);

        // Replacement `/play` acceptance emits epoch 2 and `@hc stop` BEFORE renderer teardown
        // completes and before `main()` announces epoch 3 + `@hc mirror start`.
        music.qa_push_line(&format!("@hc session {transport_key} 2"), &transport_key);
        music.qa_push_line("@hc stop", &transport_key);
        assert_eq!(
            music.apply_remote_failed_mute(Remote::Pause, gen1, 1),
            None,
            "acceptance epoch on replacement /play must block stale RemoteFailed mute immediately"
        );
        assert!(!music.muted());
        assert!(lock(&music.0.state).pcm_stopped);

        // Later `main()` announces HLS launch after old renderer destruction.
        events.lock().unwrap().clear();
        music.qa_push_line("@hc flush", &transport_key);
        music.qa_push_line("@hc mirror-size reset", &transport_key);
        music.qa_push_line(&format!("@hc video-state {transport_key} off"), &transport_key);
        music.qa_push_line(&format!("@hc session {transport_key} 3"), &transport_key);
        music.qa_push_line("@hc mirror start", &transport_key);
        assert!(
            events
                .lock()
                .unwrap()
                .iter()
                .any(|ev| matches!(ev, MusicEvent::MirrorAspect(a) if *a == 0.0)),
            "HLS launch from main() must emit MirrorAspect(0.0)"
        );
        assert!(music.is_mirroring());
        assert!(!lock(&music.0.state).pcm_stopped);
        assert_eq!(lock(&music.0.state).mirror_uxplay_epoch, 3);

        // Live HLS video transport + active PCM audio before direct HLS -> mirror handoff.
        music.qa_push_line(&format!("@hc video-state {transport_key} 123 10.0 120.0 0.0 120.0 1"), &transport_key);
        assert!(lock(&music.0.state).video_transport.is_some());
        music.qa_push_pcm_from_seq(&[1u8; 64], music.qa_pcm_drop_seq());
        assert!(music.playing());
        assert!(lock(&music.0.state).stream.is_some());

        // Direct HLS -> mirror codec handoff: report size, retire HLS transport, flush active PCM,
        // advance epoch, and emit mirror start WITHOUT overwriting the incoming aspect with reset.
        events.lock().unwrap().clear();
        let drop_seq_before_handoff = music.qa_pcm_drop_seq();

        // Step A (`video_report_size`): incoming sender picture aspect.
        music.qa_push_line("@hc mirror-size 1112 1600 556 800", &transport_key);
        let expected_aspect = 1112.0_f32 / 1600.0_f32;
        assert!(
            events.lock().unwrap().iter().any(
                |ev| matches!(ev, MusicEvent::MirrorAspect(a) if (*a - expected_aspect).abs() < 1e-6)
            ),
            "incoming mirror-size must emit MirrorAspect({expected_aspect})"
        );

        // Step B (`video_set_codec` transport retire): cleared BEFORE flush / session / mirror start.
        music.qa_push_line(&format!("@hc video-state {transport_key} off"), &transport_key);
        assert!(lock(&music.0.state).video_transport.is_none());
        assert!(
            events
                .lock()
                .unwrap()
                .iter()
                .any(|ev| matches!(ev, MusicEvent::MirrorTransport(None))),
            "video-state off must emit MirrorTransport(None) before mirror start"
        );

        // Step C (`video_set_codec` flush): advances pcm_drop_seq and aborts active PCM stream BEFORE mirror start.
        music.qa_push_line("@hc flush", &transport_key);
        assert!(music.qa_pcm_drop_seq() > drop_seq_before_handoff);
        assert!(!music.playing());
        assert!(lock(&music.0.state).stream.is_none());
        assert!(
            events
                .lock()
                .unwrap()
                .iter()
                .any(|ev| matches!(ev, MusicEvent::Now(n) if !n.playing)),
            "flush must emit Now {{ playing: false }} before mirror start"
        );

        // Step D (`video_set_codec` epoch + mirror start, NO mirror-size reset).
        music.qa_push_line(&format!("@hc session {transport_key} 4"), &transport_key);
        music.qa_push_line("@hc mirror start", &transport_key);
        assert!(music.is_mirroring());
        {
            let st = lock(&music.0.state);
            assert_eq!(st.mirror_uxplay_epoch, 4);
            assert!(st.video_transport.is_none());
            assert!(!st.pcm_stopped);
        }
        let last_aspect = events
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|ev| match ev {
                MusicEvent::MirrorAspect(a) => Some(*a),
                _ => None,
            })
            .expect("incoming MirrorAspect must remain in events across direct handoff");
        assert!(
            (last_aspect - expected_aspect).abs() < 1e-6,
            "incoming MirrorAspect must survive direct handoff without mirror-size reset, got {last_aspect}"
        );
        assert_eq!(crate::ui::mirror_video::visible(560, 800, Some(last_aspect)), (556, 800));
    }

    #[test]
    fn lossy_line_reader_survives_invalid_utf8() {
        let input: &[u8] = b"@hc title valid\n@hc title \xE4\xB8\n@hc mirror start\r\n";
        let mut lines = Vec::new();
        for_each_lossy_line(std::io::Cursor::new(input), |line| lines.push(line));
        assert_eq!(
            lines,
            vec![
                "@hc title valid".to_string(),
                "@hc title \u{FFFD}".to_string(),
                "@hc mirror start".to_string(),
            ]
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn kids_mode_blocker_drops_airplay_audio_and_hls_mirror_cleanly() {
        let dir = tempfile::TempDir::new().unwrap();
        let player = Player::headless(48_000);
        player.set_silent_tap(true, 48_000 * 4);
        let events: Arc<Mutex<Vec<MusicEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_c = Arc::clone(&events);
        let (music, transport_key) = Music::new_headless_qa(
            "Quack",
            dir.path(),
            player.clone(),
            move |ev| events_c.lock().unwrap().push(ev),
        )
        .unwrap();

        let blocked = Arc::new(AtomicBool::new(true));
        let blocked_c = Arc::clone(&blocked);
        music.set_kids_mode_blocker(Some(Arc::new(move || blocked_c.load(Ordering::Acquire))));

        // Incoming AirPlay audio + HLS mirror are dropped cleanly while Kids Mode blocks external receivers.
        let pcm = 12_000i16.to_le_bytes().repeat(2_048);
        music.qa_push_line(&format!("@hc session {transport_key} 1"), &transport_key);
        music.qa_push_line("@hc client Phone", &transport_key);
        music.qa_push_line("@hc title Blocked Song", &transport_key);
        music.qa_push_pcm(&pcm);
        music.qa_push_line("@hc mirror start", &transport_key);
        let _ = player.render_frames(960, 1);

        assert!(!music.session(), "AirPlay session must not open while blocked");
        assert!(!music.playing(), "AirPlay audio must not play while blocked");
        assert!(!music.is_mirroring(), "AirPlay HLS mirror must not start while blocked");
        assert_eq!(
            player.tap_snapshot().nonzero_frames,
            0,
            "AirPlay must leak zero audio frames while Kids Mode blocks external receivers"
        );
        assert!(
            events.lock().unwrap().is_empty(),
            "blocked AirPlay events must not emit Now/Mirror events: {:?}",
            events.lock().unwrap()
        );

        // Unblocking allows AirPlay playback cleanly, and re-enabling drops the active session.
        blocked.store(false, Ordering::Release);
        music.qa_push_line(&format!("@hc session {transport_key} 2"), &transport_key);
        music.qa_push_line("@hc client Phone", &transport_key);
        music.qa_push_line("@hc title Allowed Song", &transport_key);
        music.qa_push_pcm(&pcm);
        assert!(music.session());
        assert!(music.playing());

        blocked.store(true, Ordering::Release);
        music.qa_push_pcm(&pcm);
        assert!(!music.playing(), "re-enabling Kids Mode must abort active AirPlay audio");
        assert!(!music.session(), "re-enabling Kids Mode must drop active AirPlay session");
    }
}
