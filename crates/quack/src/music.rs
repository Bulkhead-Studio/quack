// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Native music receivers & frictionless LAN OAuth callback server.
//!
//! - [`SpotifyConnectSupervisor`]: opt-in `librespot` v0.8.0 child supervisor (`--backend pipe`,
//!   `--format S16`, `--zeroconf-backend avahi`, `--onevent`) feeding raw 44.1 kHz S16LE stereo
//!   PCM directly into Quack's single `crates/audio::Player` mixer (continuously draining even when
//!   muted/ducked so Spotify clients never auto-skip tracks) and ingesting JSON `--onevent` lines
//!   (`USER_NAME`, `NAME`, `ARTISTS`, `ALBUM`, `COVERS`, `DURATION_MS`, `POSITION_MS`) into
//!   [`quack_agent::music::MusicService`].
//! - [`MusicLinkServer`]: ephemeral local LAN HTTP callback listener (8 KiB cap, 3 s read timeout,
//!   CSRF `state` verification) for zero-typing QR-to-URL multi-account OAuth onboarding.

use std::io::{self, BufRead, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use audio::{AudioRail, Clip, Player, Stream, StreamFormat};
use quack_agent::music::{
    ClockConfidence, LocalPlayRequest, LocalPlaybackEvent, MusicProviderKind, MusicService,
    MusicSourceConfig, MusicTransportAction, NowPlayingState, fetch_bounded_audio_bytes,
    validate_audio_stream_url,
};
use serde::Deserialize;

/// PCM format emitted by `librespot --backend pipe --format S16`: 44.1 kHz, 16-bit LE, stereo.
pub const SPOTIFY_PCM: StreamFormat = StreamFormat {
    rate: 44_100,
    width: 2,
    channels: 2,
};

const MAX_CALLBACK_REQUEST_BYTES: usize = 8 << 10;
const CALLBACK_READ_TIMEOUT: Duration = Duration::from_secs(3);

/// JSON event line forwarded by `--onevent` helper over the local Unix socket.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct LibrespotEvent {
    pub event: String,
    #[serde(default)]
    pub user_name: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub artists: Option<String>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub covers: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub position_ms: Option<u64>,
}

/// Apply one parsed `librespot` event to the unified [`MusicService`].
pub fn apply_librespot_event(
    music: &MusicService,
    provider_id: &str,
    ev: &LibrespotEvent,
    last_user: &Mutex<Option<String>>,
) {
    match ev.event.as_str() {
        "session_connected" => {
            if let Some(ref u) = ev.user_name {
                *last_user.lock().unwrap() = Some(u.clone());
                let _ = music.accounts().match_zeroconf_username(provider_id, u);
            }
        }
        "session_disconnected" => {
            *last_user.lock().unwrap() = None;
            let _ = music.stop_receiver(provider_id);
        }
        "track_changed" | "playing" | "paused" | "seeked" | "position_correction" => {
            let cur = music.now_playing();
            let same_provider = cur.active_provider_id.as_deref() == Some(provider_id);
            if !same_provider && !matches!(ev.event.as_str(), "playing" | "track_changed") {
                return;
            }
            let playing = match ev.event.as_str() {
                "playing" => true,
                "paused" => false,
                "track_changed" => !same_provider || !cur.paused,
                _ => cur.playing,
            };
            let cur = if same_provider && ev.event != "track_changed" {
                cur
            } else {
                Default::default()
            };
            let title = ev.name.as_deref().unwrap_or(&cur.title);
            let joined_artists = ev.artists.as_deref().map(|raw| {
                raw.lines()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ")
            });
            let artist = joined_artists.as_deref().unwrap_or(&cur.artist);
            let album = ev.album.clone().or(cur.album);
            let cover = ev
                .covers
                .as_deref()
                .and_then(|c| c.lines().next())
                .map(String::from)
                .or(cur.cover_url);
            let pos = ev.position_ms.unwrap_or(cur.position_ms);
            let dur = ev.duration_ms.or(cur.duration_ms);
            let user = last_user.lock().unwrap().clone();
            music.ingest_receiver_state(
                provider_id,
                MusicProviderKind::Spotify,
                "Spotify",
                title,
                artist,
                album,
                cover,
                playing,
                pos,
                dur,
                100,
                ClockConfidence::Exact,
                user.as_deref(),
            );
        }
        "stopped" => {
            let _ = music.stop_receiver(provider_id);
        }
        _ => {}
    }
}

/// Single-owner audio arbitration gate for `librespot` PCM draining: audible ONLY while the
/// matching Spotify Connect provider owns `active_provider_id` and `np.playing` is `true`
/// (`None` -> silenced immediately so `stop_local()` / `media.stop` cuts speaker output at once).
#[cfg(test)]
pub(crate) fn spotify_pcm_audible(np: &NowPlayingState, pcm_provider_id: &str) -> bool {
    spotify_pcm_gate_should_play(np, pcm_provider_id, false)
}

/// Spotify Connect PCM gate combining single-owner arbitration with Kids Mode external-receiver
/// blocking. When `kids_blocked` is `true`, returns `false` unconditionally so zero audio leaks.
pub(crate) fn spotify_pcm_gate_should_play(
    np: &NowPlayingState,
    pcm_provider_id: &str,
    kids_blocked: bool,
) -> bool {
    if kids_blocked {
        return false;
    }
    matches!(
        np.active_provider_id.as_deref(),
        Some(id) if id == pcm_provider_id && np.playing
    )
}

type KidsModeBlocker = Arc<dyn Fn() -> bool + Send + Sync>;

fn is_kids_mode_blocked(blocker: &Mutex<Option<KidsModeBlocker>>) -> bool {
    blocker
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|f| f())
}

/// Apply one parsed `librespot` event while honoring Kids Mode external-receiver blocking.
/// Returns `true` when the event was suppressed by Kids Mode.
pub(crate) fn apply_librespot_event_gated(
    music: &MusicService,
    provider_id: &str,
    ev: &LibrespotEvent,
    last_user: &Mutex<Option<String>>,
    kids_blocked: bool,
) -> bool {
    if kids_blocked && !matches!(ev.event.as_str(), "stopped" | "session_disconnected") {
        let _ = music.stop_receiver(provider_id);
        if matches!(
            ev.event.as_str(),
            "session_connected" | "track_changed" | "playing"
        ) {
            log::info!(
                event = "kids_external_receiver_blocked",
                receiver = "spotify";
                "blocked Spotify Connect receiver event due to Kids Mode"
            );
        }
        return true;
    }
    apply_librespot_event(music, provider_id, ev, last_user);
    false
}

/// Build the exact `librespot` v0.8.0 CLI argument vector for pipe + Avahi Zeroconf mode.
pub fn build_librespot_args(
    cfg: &MusicSourceConfig,
    device_name: &str,
    cache_dir: &Path,
    onevent_bin: Option<&Path>,
) -> Vec<String> {
    let mut args = vec![
        "--name".into(),
        device_name.to_string(),
        "--device-type".into(),
        "speaker".into(),
        "--backend".into(),
        "pipe".into(),
        "--format".into(),
        "S16".into(),
        "--bitrate".into(),
        "320".into(),
        "--enable-volume-normalisation".into(),
        "--zeroconf-backend".into(),
        "avahi".into(),
        "--zeroconf-port".into(),
        cfg.zeroconf_port.to_string(),
        "--cache".into(),
        cache_dir.display().to_string(),
        "--cache-size-limit".into(),
        "64M".into(),
    ];
    if let Some(helper) = onevent_bin {
        args.push("--onevent".into());
        args.push(helper.display().to_string());
    }
    args
}

const LIBRESPOT_ONEVENT_SCRIPT: &str = r#"#!/usr/bin/env python3
import json, os, socket, sys

sock_path = os.environ.get("QUACK_SPOTIFY_SOCK", "")
event = os.environ.get("PLAYER_EVENT", "")
if not sock_path or not event:
    sys.exit(0)

def opt_int(key):
    val = os.environ.get(key, "")
    return int(val) if val.isdigit() else None

artists_raw = os.environ.get("ARTISTS", "")
artists = ", ".join(line.strip() for line in artists_raw.splitlines() if line.strip()) or None
payload = {
    "event": event,
    "user_name": os.environ.get("USER_NAME") or None,
    "name": os.environ.get("NAME") or None,
    "artists": artists,
    "album": os.environ.get("ALBUM") or None,
    "covers": os.environ.get("COVERS") or None,
    "duration_ms": opt_int("DURATION_MS"),
    "position_ms": opt_int("POSITION_MS"),
}
try:
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
        s.settimeout(1.0)
        s.connect(sock_path)
        s.sendall((json.dumps(payload) + "\n").encode("utf-8"))
except Exception:
    pass
"#;

/// Write an executable `--onevent` JSON forwarder script when `/usr/bin/python3` is installed.
pub fn write_librespot_onevent_script(state_dir: &Path) -> Option<PathBuf> {
    if !Path::new("/usr/bin/python3").is_file() {
        return None;
    }
    let path = state_dir.join("librespot-onevent.py");
    if std::fs::write(&path, LIBRESPOT_ONEVENT_SCRIPT).is_err() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
    }
    Some(path)
}

fn pump_spotify_pcm_pipe(
    mut pipe: impl Read,
    stop_pcm: &AtomicBool,
    music_pcm: &MusicService,
    pcm_provider_id: &str,
    player: &Player,
    blocker_pcm: &Mutex<Option<KidsModeBlocker>>,
    dirty_pcm: Option<&Arc<AtomicBool>>,
) {
    let mut buf = [0u8; 4096];
    let mut active_stream: Option<Stream> = None;
    let mut was_audible = false;
    let mut preempted_until_rearm = false;
    let mut was_kids_blocked = false;
    while !stop_pcm.load(Ordering::Relaxed) {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let kids_blocked = is_kids_mode_blocked(blocker_pcm);
                if kids_blocked {
                    // Drop incoming Spotify Connect PCM cleanly with zero audio leak while
                    // continuing to drain the pipe so `librespot` cannot wedge.
                    if let Some(stream) = active_stream.take() {
                        stream.abort();
                    }
                    was_audible = false;
                    preempted_until_rearm = false;
                    if !was_kids_blocked {
                        was_kids_blocked = true;
                        let _ = music_pcm.stop_receiver(pcm_provider_id);
                        if let Some(dirty) = dirty_pcm {
                            dirty.store(true, Ordering::Release);
                        }
                        log::info!(
                            event = "kids_external_receiver_blocked",
                            receiver = "spotify";
                            "blocked Spotify Connect PCM playback due to Kids Mode"
                        );
                    }
                    continue;
                }
                was_kids_blocked = false;
                let np = music_pcm.now_playing();
                let audible = spotify_pcm_gate_should_play(&np, pcm_provider_id, false);
                if !audible {
                    // Drain pipe without holding a MixBus Media stream so muted/inactive
                    // Spotify never preempts another Media owner.
                    if let Some(stream) = active_stream.take() {
                        stream.abort();
                    }
                    was_audible = false;
                    preempted_until_rearm = false;
                    continue;
                }
                if !was_audible {
                    preempted_until_rearm = false;
                }
                was_audible = true;
                if preempted_until_rearm {
                    continue;
                }
                let stream = active_stream.get_or_insert_with(|| {
                    let s = player.open_stream(SPOTIFY_PCM);
                    s.set_gain(1.0);
                    s
                });
                if let Err(err) = stream.push(&buf[..n]) {
                    let was_preempted = matches!(err, audio::Error::StreamPreempted);
                    log::info!(
                        event = "spotify_pcm_stream_preempted",
                        preempted = was_preempted;
                        "Spotify Connect PCM stream closed/preempted; dropping stream while draining pipe"
                    );
                    if let Some(stream) = active_stream.take() {
                        stream.abort();
                    }
                    if was_preempted {
                        let _ = music_pcm.stop_receiver(pcm_provider_id);
                        if let Some(dirty) = dirty_pcm {
                            dirty.store(true, Ordering::Release);
                        }
                    }
                    preempted_until_rearm = true;
                }
            }
            Err(_) => break,
        }
    }
}

/// QA helper: pump raw PCM bytes through the production Spotify Connect pipe handler.
#[cfg(feature = "qa")]
pub fn qa_pump_spotify_pcm(
    pipe: impl Read,
    music: &MusicService,
    provider_id: &str,
    player: &Player,
) {
    let stop = AtomicBool::new(false);
    let blocker = Mutex::new(None);
    pump_spotify_pcm_pipe(pipe, &stop, music, provider_id, player, &blocker, None);
}

/// Supervised `librespot` child process + PCM drain thread + Unix-socket event listener.
pub struct SpotifyConnectSupervisor {
    stop: Arc<AtomicBool>,
    child: Mutex<Option<Child>>,
    pcm_thread: Option<JoinHandle<()>>,
    event_thread: Option<JoinHandle<()>>,
    kids_mode_blocker: Arc<Mutex<Option<KidsModeBlocker>>>,
    sock_path: PathBuf,
    device_name: String,
    zeroconf_port: u16,
}

impl SpotifyConnectSupervisor {
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn zeroconf_port(&self) -> u16 {
        self.zeroconf_port
    }

    /// Update or clear the optional Kids Mode external-receiver blocker at runtime.
    pub fn set_kids_mode_blocker(&self, blocker: Option<KidsModeBlocker>) {
        *self
            .kids_mode_blocker
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = blocker;
    }

    /// Start `librespot` if enabled and binary exists. Returns `Ok(None)` cleanly if disabled or
    /// `librespot` is not installed (0 MB RAM overhead).
    pub fn start_if_available(
        cfg: &MusicSourceConfig,
        default_device_name: &str,
        state_dir: &Path,
        player: Player,
        music: Arc<MusicService>,
        ui_dirty: Option<Arc<AtomicBool>>,
        kids_mode_blocker: Option<KidsModeBlocker>,
    ) -> io::Result<Option<Self>> {
        if !cfg.enabled || cfg.kind != MusicProviderKind::Spotify {
            return Ok(None);
        }
        let bin = if cfg.librespot_bin.trim().is_empty() {
            "librespot"
        } else {
            cfg.librespot_bin.trim()
        };
        let device_name = if cfg.device_name.trim().is_empty() {
            default_device_name
        } else {
            cfg.device_name.trim()
        };
        let cache_dir = state_dir.join("librespot-cache");
        std::fs::create_dir_all(&cache_dir)?;
        let sock_path = state_dir.join("music-spotify.sock");
        let _ = std::fs::remove_file(&sock_path);

        // Bind the Unix socket before spawning `librespot` so early `--onevent` callbacks
        // never race startup.
        let listener = UnixListener::bind(&sock_path).ok();
        let onevent_script = listener
            .as_ref()
            .and_then(|_| write_librespot_onevent_script(state_dir));

        let args = build_librespot_args(cfg, device_name, &cache_dir, onevent_script.as_deref());
        let mut cmd = Command::new(bin);
        crate::airplay::apply_safe_subprocess_env(&mut cmd, &[]);
        let mut child = match cmd
            .args(&args)
            .env("QUACK_SPOTIFY_SOCK", &sock_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                drop(listener);
                let _ = std::fs::remove_file(&sock_path);
                log::info!("Spotify Connect: '{bin}' not installed; skipping native receiver");
                return Ok(None);
            }
            Err(err) => {
                drop(listener);
                let _ = std::fs::remove_file(&sock_path);
                return Err(err);
            }
        };

        let provider_id = if cfg.id.is_empty() {
            "spotify".to_string()
        } else {
            cfg.id.clone()
        };
        let stop = Arc::new(AtomicBool::new(false));
        let blocker_slot = Arc::new(Mutex::new(kids_mode_blocker));
        let stdout = child.stdout.take();
        let stop_pcm = Arc::clone(&stop);
        let music_pcm = Arc::clone(&music);
        let pcm_provider_id = provider_id.clone();
        let blocker_pcm = Arc::clone(&blocker_slot);
        let dirty_pcm = ui_dirty.clone();
        let pcm_thread = stdout.map(|pipe| {
            thread::Builder::new()
                .name("spotify-pcm".into())
                .spawn(move || {
                    pump_spotify_pcm_pipe(
                        pipe,
                        &stop_pcm,
                        &music_pcm,
                        &pcm_provider_id,
                        &player,
                        &blocker_pcm,
                        dirty_pcm.as_ref(),
                    );
                })
                .expect("spawn spotify-pcm")
        });

        let stop_ev = Arc::clone(&stop);
        let sock_clone = sock_path.clone();
        let blocker_ev = Arc::clone(&blocker_slot);
        let event_thread = listener.map(|listener| {
            let _ = listener.set_nonblocking(true);
            thread::Builder::new()
                .name("spotify-events".into())
                .spawn(move || {
                    let last_user = Mutex::new(None);
                    while !stop_ev.load(Ordering::Relaxed) {
                        match listener.accept() {
                            Ok((mut stream, _)) => {
                                let mut raw = String::new();
                                if stream.read_to_string(&mut raw).is_ok() {
                                    for line in raw.lines() {
                                        if let Ok(ev) = serde_json::from_str::<LibrespotEvent>(line)
                                        {
                                            let kids_blocked = is_kids_mode_blocked(&blocker_ev);
                                            let _ = apply_librespot_event_gated(
                                                &music,
                                                &provider_id,
                                                &ev,
                                                &last_user,
                                                kids_blocked,
                                            );
                                            if let Some(ref dirty) = ui_dirty {
                                                dirty.store(true, Ordering::Release);
                                            }
                                        }
                                    }
                                }
                            }
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(50));
                            }
                            Err(_) => break,
                        }
                    }
                    let _ = std::fs::remove_file(&sock_clone);
                })
                .expect("spawn spotify-events")
        });

        Ok(Some(Self {
            stop,
            child: Mutex::new(Some(child)),
            pcm_thread,
            event_thread,
            kids_mode_blocker: blocker_slot,
            sock_path,
            device_name: device_name.to_string(),
            zeroconf_port: cfg.zeroconf_port,
        }))
    }
}

impl Drop for SpotifyConnectSupervisor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(mut child) = self.child.lock().unwrap().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(t) = self.pcm_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.event_thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_file(&self.sock_path);
    }
}

// ---------------------------------------------------------------------------
// Ephemeral Local LAN OAuth Callback Server (QR-to-URL multi-account linking)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthCallbackPayload {
    pub code: String,
    pub state: String,
}

/// Ephemeral LAN HTTP callback listener active only while an account-link QR code is shown.
pub struct MusicLinkServer {
    pub callback_url: String,
    expected_state: String,
    events: mpsc::Receiver<OAuthCallbackPayload>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MusicLinkServer {
    pub fn start(
        bind_ip: IpAddr,
        port: u16,
        expected_state: String,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(SocketAddr::new(bind_ip, port))?;
        let local = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let callback_url = format!("http://{}/music/callback", local);
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let state_bg = expected_state.clone();
        let thread = thread::Builder::new()
            .name("music-link-http".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if handle_callback_connection(stream, &state_bg, &tx) {
                                break;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(25));
                        }
                        Err(_) => break,
                    }
                }
            })?;
        Ok(Self {
            callback_url,
            expected_state,
            events: rx,
            stop,
            thread: Some(thread),
        })
    }

    pub fn expected_state(&self) -> &str {
        &self.expected_state
    }

    pub fn try_recv(&self) -> Option<OAuthCallbackPayload> {
        self.events.try_recv().ok()
    }
}

impl Drop for MusicLinkServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn handle_callback_connection(
    mut stream: TcpStream,
    expected_state: &str,
    tx: &mpsc::Sender<OAuthCallbackPayload>,
) -> bool {
    let _ = stream.set_read_timeout(Some(CALLBACK_READ_TIMEOUT));
    let mut buf = [0u8; MAX_CALLBACK_REQUEST_BYTES];
    let n = match stream.read(&mut buf) {
        Ok(n) if n > 0 => n,
        _ => return false,
    };
    let req = String::from_utf8_lossy(&buf[..n]);
    let first_line = req.lines().next().unwrap_or("");
    let target = first_line.split_whitespace().nth(1).unwrap_or("");
    let Some(query) = target.strip_prefix("/music/callback?") else {
        let _ = write_http_html(&mut stream, "404 Not Found", "Not found.");
        return false;
    };
    let pairs = crate::ha::auth::query_pairs(query);
    let get = |k: &str| {
        pairs
            .iter()
            .find(|(name, _)| name == k)
            .map(|(_, val)| val.clone())
    };
    let code = get("code");
    let state = get("state");
    match (code, state) {
        (Some(code), Some(state))
            if !expected_state.is_empty()
                && !code.is_empty()
                && crate::ha::link::constant_time_eq(
                    state.as_bytes(),
                    expected_state.as_bytes(),
                ) =>
        {
            let _ = tx.send(OAuthCallbackPayload { code, state });
            let _ = write_http_html(
                &mut stream,
                "200 OK",
                "Linked! You can close this tab and return to your Quack display.",
            );
            true
        }
        _ => {
            let _ = write_http_html(
                &mut stream,
                "400 Bad Request",
                "Invalid or expired link code. Please scan the QR code again.",
            );
            false
        }
    }
}

fn write_http_html(stream: &mut TcpStream, status: &str, message: &str) -> io::Result<()> {
    let body = format!(
        "<!doctype html><html><body style='font-family:system-ui;background:#000;color:#efe9df;padding:2rem;text-align:center'><h2>Quack Music</h2><p>{message}</p></body></html>"
    );
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes())
}

/// Helper to pick a LAN IPv4 address for ephemeral OAuth callbacks (falls back to loopback).
pub fn default_lan_ip() -> IpAddr {
    let sock = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok();
    if let Some(s) = sock
        && s.connect((Ipv4Addr::new(239, 255, 255, 250), 1900)).is_ok()
        && let Ok(SocketAddr::V4(v4)) = s.local_addr()
    {
        return IpAddr::V4(*v4.ip());
    }
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

/// 250 ms mono prebuffer target (at 48 kHz = 12,000 samples = 24,000 bytes S16LE).
const NATIVE_AUDIO_PREBUFFER_FRAMES: usize = 12_000;
const NATIVE_AUDIO_STEREO_48K: StreamFormat = StreamFormat {
    rate: 48_000,
    width: 2,
    channels: 2,
};
const NATIVE_AUDIO_MONO_48K: StreamFormat = StreamFormat {
    rate: 48_000,
    width: 2,
    channels: 1,
};

const DEFAULT_NATIVE_STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const MIXBUS_TAIL_DRAIN_TIMEOUT: Duration = Duration::from_millis(2_500);
const PCM_EOS_DRAIN_TIMEOUT: Duration = Duration::from_millis(2_500);
const LIBMPV_SEEK_FENCE: Duration = Duration::from_millis(80);
/// Poll slice for decoder PCM so cancel, `eos`/`error`, and stalls are seen while the helper is silent.
const DECODER_PCM_POLL: Duration = Duration::from_millis(100);
/// After `eos`/`error` (and `quit`), the helper must close its PCM pipe within this or be killed.
const DECODER_QUIT_GRACE: Duration = Duration::from_secs(2);
/// No PCM for this long while playing (not paused, MixBus not full): the helper is wedged
/// (e.g. on a dead `:443` stream) and is killed + reaped instead of lingering for hours.
const DEFAULT_DECODER_PCM_STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// What the PCM loop should do with a subprocess decoder that has nothing to read right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecoderVerdict {
    Alive,
    /// `eos`/`error` arrived but the PCM pipe stayed open past `DECODER_QUIT_GRACE`.
    IgnoredQuit,
    /// No PCM for this long while the loop wanted to read.
    Stalled(Duration),
}

/// Liveness clock of one subprocess decoder (pure: driven by explicit `Instant`s).
#[derive(Debug)]
struct DecoderLiveness {
    last_progress: Instant,
    terminal_since: Option<Instant>,
    stall_timeout: Duration,
}

impl DecoderLiveness {
    fn new(now: Instant, stall_timeout: Duration) -> Self {
        Self {
            last_progress: now,
            terminal_since: None,
            stall_timeout,
        }
    }

    /// PCM arrived, or the loop chose not to read (paused, MixBus lookahead full): not a stall.
    fn progress(&mut self, now: Instant) {
        self.last_progress = now;
    }

    fn verdict(&mut self, now: Instant, terminal_seen: bool) -> DecoderVerdict {
        if terminal_seen {
            let since = *self.terminal_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= DECODER_QUIT_GRACE {
                return DecoderVerdict::IgnoredQuit;
            }
            return DecoderVerdict::Alive;
        }
        let idle = now.saturating_duration_since(self.last_progress);
        if idle >= self.stall_timeout {
            DecoderVerdict::Stalled(idle)
        } else {
            DecoderVerdict::Alive
        }
    }
}
const MAX_STDERR_LOG_LINES: usize = 20;
const MAX_STDERR_LINE_BYTES: usize = 512;
const MAX_STDOUT_LINE_BYTES: usize = 4_096;
/// Hard byte cap for locally pinned offline `.ogg` tracks (25 MiB).
const MAX_PINNED_OGG_BYTES: u64 = 25 * 1024 * 1024;

/// Strictly open and read a locally pinned `.ogg` file under `pinned_root`:
/// - Fails closed if `pinned_root` is `None`.
/// - Opens with `O_NOFOLLOW` so symlinks are rejected atomically.
/// - Verifies `metadata().is_file()` and `<= 25 MiB` bounded read.
/// - Verifies canonical path containment inside canonical `pinned_root` and inode parity.
fn read_verified_pinned_ogg(path: &Path, pinned_root: Option<&Path>) -> Result<Vec<u8>, String> {
    let root = pinned_root.ok_or_else(|| "pinned audio root is not configured".to_string())?;
    let canon_root = std::fs::canonicalize(root)
        .map_err(|e| format!("pinned audio root unavailable: {e}"))?;

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts
        .open(path)
        .map_err(|e| format!("pinned audio open rejected: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("pinned audio stat failed: {e}"))?;
    if !meta.is_file() {
        return Err("pinned audio path is not a regular file".into());
    }
    if meta.len() > MAX_PINNED_OGG_BYTES {
        return Err(format!(
            "pinned audio file exceeds {} MiB limit",
            MAX_PINNED_OGG_BYTES >> 20
        ));
    }

    let canon_path = std::fs::canonicalize(path)
        .map_err(|e| format!("pinned audio canonicalize failed: {e}"))?;
    if !canon_path.starts_with(&canon_root) {
        return Err("pinned audio path escapes pinned_root".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let canon_meta = std::fs::metadata(&canon_path)
            .map_err(|e| format!("pinned audio canonical stat failed: {e}"))?;
        if meta.dev() != canon_meta.dev() || meta.ino() != canon_meta.ino() {
            return Err("pinned audio path changed during open".into());
        }
    }

    let mut bytes = Vec::with_capacity(meta.len().min(MAX_PINNED_OGG_BYTES) as usize);
    file.take(MAX_PINNED_OGG_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read pinned audio failed: {e}"))?;
    if (bytes.len() as u64) > MAX_PINNED_OGG_BYTES {
        return Err(format!(
            "pinned audio file exceeds {} MiB limit",
            MAX_PINNED_OGG_BYTES >> 20
        ));
    }
    if bytes.is_empty() {
        return Err("pinned audio file is empty".into());
    }
    Ok(bytes)
}

type LocalEventCallback = Arc<dyn Fn(LocalPlaybackEvent) + Send + Sync>;

#[derive(Default)]
struct PcmDrain {
    state: Mutex<PcmDrainState>,
    changed: Condvar,
}

#[derive(Default)]
struct PcmDrainState {
    consumed: u64,
    closed: bool,
}

impl PcmDrain {
    fn consumed(&self, n: usize) {
        let mut st = self.state.lock().unwrap();
        st.consumed = st.consumed.saturating_add(n as u64);
        self.changed.notify_all();
    }

    fn close(&self) {
        let mut st = self.state.lock().unwrap();
        st.closed = true;
        self.changed.notify_all();
    }

    fn wait_for_eos(&self, target_bytes: Option<u64>, cancel: &AtomicBool, timeout: Duration) {
        let Some(target) = target_bytes else {
            return;
        };
        let deadline = Instant::now() + timeout;
        let mut st = self.state.lock().unwrap();
        while !st.closed && st.consumed < target && !cancel.load(Ordering::Acquire) {
            let now = Instant::now();
            if now >= deadline {
                log::warn!(
                    event = "native_audio_pcm_drain_incomplete",
                    expected = target,
                    consumed = st.consumed;
                    "native audio PCM pipe did not reach EOS byte count"
                );
                break;
            }
            let wait = (deadline - now).min(Duration::from_millis(25));
            let (next_st, _) = self.changed.wait_timeout(st, wait).unwrap();
            st = next_st;
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum AudioWorkerEvent {
    Ready,
    State(String),
    Position { position_secs: u64, duration_secs: u64 },
    SeekDone { position_secs: f64 },
    Eos { pcm_bytes: Option<u64> },
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WorkerTerminalEvent {
    Eos,
    Error(String),
}

fn parse_audio_worker_event(line: &str) -> Option<AudioWorkerEvent> {
    let payload = line.trim().strip_prefix("@yt ")?;
    let val: serde_json::Value = serde_json::from_str(payload).ok()?;
    let ev = val.get("event")?.as_str()?;
    match ev {
        "ready" => Some(AudioWorkerEvent::Ready),
        "state" => val
            .get("state")
            .and_then(serde_json::Value::as_str)
            .map(|s| AudioWorkerEvent::State(s.to_string())),
        "position" => Some(AudioWorkerEvent::Position {
            position_secs: val
                .get("position")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
            duration_secs: val
                .get("duration")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
        }),
        "seek_done" => Some(AudioWorkerEvent::SeekDone {
            position_secs: val
                .get("position")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0),
        }),
        "eos" => Some(AudioWorkerEvent::Eos {
            pcm_bytes: val.get("pcm_bytes").and_then(serde_json::Value::as_u64),
        }),
        "error" => Some(AudioWorkerEvent::Error(
            val.get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown audio worker error")
                .to_string(),
        )),
        _ => None,
    }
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
/// `quack_agent::policy::redact_live_context_text` (private-token + IP + credential scrubber).
fn scrub_audio_worker_stderr(raw: &str) -> String {
    let stripped = strip_http_urls(raw);
    quack_agent::policy::redact_live_context_text(&stripped, 240)
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<bool> {
    buf.clear();
    loop {
        let avail = match reader.fill_buf() {
            Ok([]) => return Ok(false),
            Ok(b) => b,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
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

fn drain_scrubbed_stderr(stderr: ChildStderr) {
    let mut reader = io::BufReader::new(stderr);
    let mut logged = 0usize;
    let mut line_buf = Vec::with_capacity(MAX_STDERR_LINE_BYTES);
    let mut discard = [0u8; 1024];
    loop {
        if logged >= MAX_STDERR_LOG_LINES {
            match reader.read(&mut discard) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let saw_newline = match read_bounded_line(&mut reader, &mut line_buf, MAX_STDERR_LINE_BYTES)
        {
            Ok(v) => v,
            Err(_) => break,
        };
        if !line_buf.is_empty() {
            let raw = String::from_utf8_lossy(&line_buf);
            let cleaned = scrub_audio_worker_stderr(raw.trim());
            if crate::youtube_player::is_expected_helper_stderr_noise(&cleaned) {
                log::debug!(
                    event = "native_audio_worker_stderr",
                    expected = true;
                    "native audio worker: {cleaned}"
                );
            } else if !cleaned.is_empty() {
                log::warn!(
                    event = "native_audio_worker_stderr";
                    "native audio worker: {cleaned}"
                );
                logged += 1;
            }
        }
        if !saw_newline {
            break;
        }
    }
}

fn find_video_player_bin(bin_override: Option<&Path>) -> Option<PathBuf> {
    if let Some(override_bin) = bin_override {
        return override_bin.is_file().then(|| override_bin.to_path_buf());
    }
    if let Some(path) = std::env::var_os("QUACK_VIDEO_PLAYER_BIN")
        .map(PathBuf::from)
        .filter(|path| path.is_file())
    {
        return Some(path);
    }
    if let Ok(exe) = std::env::current_exe() {
        let sibling = exe.with_file_name("quack-video-player");
        if sibling.is_file() {
            return Some(sibling);
        }
        if let Some(grandparent_bin) = exe
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.join("quack-video-player"))
            && grandparent_bin.is_file()
        {
            return Some(grandparent_bin);
        }
    }
    [
        "/opt/quack/quack-video-player",
        "/usr/local/bin/quack-video-player",
        "/usr/bin/quack-video-player",
    ]
    .into_iter()
    .map(PathBuf::from)
    .find(|path| path.is_file())
}

fn create_cloexec_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    #[cfg(target_os = "linux")]
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    #[cfg(not(target_os = "linux"))]
    let rc = unsafe {
        let r = libc::pipe(fds.as_mut_ptr());
        if r == 0 {
            let _ = libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
            let _ = libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
        }
        r
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    unsafe { Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))) }
}

enum SeekTarget {
    Symphonia {
        cursor: Arc<AtomicUsize>,
        total_samples: usize,
    },
    Libmpv {
        seek_fence_until: Arc<Mutex<Option<Instant>>>,
    },
    Unsupported,
}

struct NativeStartupReady {
    format: StreamFormat,
    first_pcm: Vec<u8>,
    seek_target: SeekTarget,
}

enum DecoderPcmReader {
    Fd(std::fs::File),
    Stdout(ChildStdout),
}

impl Read for DecoderPcmReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Fd(f) => f.read(buf),
            Self::Stdout(s) => s.read(buf),
        }
    }
}

impl DecoderPcmReader {
    /// Waits up to `timeout` for PCM: `Ok(true)` when a read will not block (data, EOF, or error).
    fn wait_readable(&self, timeout: Duration) -> io::Result<bool> {
        let fd = match self {
            Self::Fd(f) => f.as_raw_fd(),
            Self::Stdout(s) => s.as_raw_fd(),
        };
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = libc::c_int::try_from(timeout.as_millis()).unwrap_or(libc::c_int::MAX);
        // SAFETY: `pfd` is a valid, exclusively borrowed pollfd for the duration of the call.
        let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            return if err.kind() == io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(err)
            };
        }
        Ok(rc > 0)
    }
}

struct InteractiveLibmpvHandles {
    pcm_drain: Arc<PcmDrain>,
    terminal_event: Arc<Mutex<Option<WorkerTerminalEvent>>>,
    seek_fence_until: Arc<Mutex<Option<Instant>>>,
    stdout_thread: Option<JoinHandle<()>>,
}

struct SpawnedDecoder {
    child: Child,
    pcm: DecoderPcmReader,
    stderr_thread: Option<JoinHandle<()>>,
    interactive: Option<InteractiveLibmpvHandles>,
}

struct WorkerPlayParams {
    url: String,
    user_agent: Option<String>,
    start_pos_secs: u64,
    track_gain: f32,
    local_playback_epoch: u64,
    allow_loopback: bool,
    bin_override: Option<PathBuf>,
    /// Verified local pinned `.ogg` bytes decoded exclusively in-process via Symphonia
    /// (never passed as a filesystem path to any subprocess decoder).
    local_ogg_bytes: Option<Vec<u8>>,
    /// No-PCM window after which a playing subprocess decoder is killed and reaped.
    pcm_stall_timeout: Duration,
}

struct NativePlaybackSlot {
    stop: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    worker_done: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    track_gain: f32,
    stream: Arc<Mutex<Option<Stream>>>,
    child_pid: Arc<Mutex<Option<u32>>>,
    child_stdin: Arc<Mutex<Option<ChildStdin>>>,
    seek_target: SeekTarget,
    thread: Option<JoinHandle<()>>,
}

impl Drop for NativePlaybackSlot {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.stop.store(true, Ordering::Release);
        self.worker_done.store(true, Ordering::Release);
        if let Some(s) = self.stream.lock().unwrap().take() {
            s.abort();
        }
        NativeAudioPlayer::terminate_child(&self.child_stdin, &self.child_pid);
        if let Some(h) = self.thread.take()
            && h.thread().id() != thread::current().id()
        {
            let _ = h.join();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NativeAudioDecoder {
    Libmpv,
    GStreamer,
    Ffmpeg,
}

impl NativeAudioDecoder {
    const ORDER: [Self; 3] = [Self::Libmpv, Self::GStreamer, Self::Ffmpeg];
}

/// Native audio-only music streamer feeding `MixBus` (`AudioRail::Media`) without WPE WebKit.
///
/// Supports pure-Rust WAV/Ogg-Opus/Ogg-Vorbis direct decode with 250 ms startup prebuffer plus
/// interactive bundled `quack-video-player --audio-only --audio-fd 3` (libmpv) primary decoding
/// with GStreamer/FFmpeg fallbacks, live `seek_ms`, per-track loudness gain, and `< 1 ms`
/// `pause()` / `stop()` on the local `Stream`.
pub struct NativeAudioPlayer {
    player: Player,
    allow_loopback: bool,
    startup_timeout: Duration,
    pcm_stall_timeout: Duration,
    bin_override: Option<PathBuf>,
    pinned_root: Option<PathBuf>,
    event_cb: Arc<Mutex<Option<LocalEventCallback>>>,
    active: Mutex<Option<NativePlaybackSlot>>,
    #[cfg(test)]
    before_startup_ack_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl NativeAudioPlayer {
    pub fn new(player: Player) -> Self {
        Self::with_allow_loopback(player, false)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn with_allow_loopback(player: Player, allow_loopback: bool) -> Self {
        Self {
            player,
            allow_loopback,
            startup_timeout: DEFAULT_NATIVE_STARTUP_TIMEOUT,
            pcm_stall_timeout: DEFAULT_DECODER_PCM_STALL_TIMEOUT,
            bin_override: None,
            pinned_root: None,
            event_cb: Arc::new(Mutex::new(None)),
            active: Mutex::new(None),
            #[cfg(test)]
            before_startup_ack_hook: Mutex::new(None),
        }
    }

    pub fn with_bin_override(mut self, bin: PathBuf) -> Self {
        self.bin_override = Some(bin);
        self
    }

    pub fn with_pinned_root(mut self, root: PathBuf) -> Self {
        self.pinned_root = Some(root);
        self
    }

    #[cfg(test)]
    pub fn with_startup_timeout(
        player: Player,
        allow_loopback: bool,
        startup_timeout: Duration,
    ) -> Self {
        Self {
            player,
            allow_loopback,
            startup_timeout,
            pcm_stall_timeout: DEFAULT_DECODER_PCM_STALL_TIMEOUT,
            bin_override: None,
            pinned_root: None,
            event_cb: Arc::new(Mutex::new(None)),
            active: Mutex::new(None),
            before_startup_ack_hook: Mutex::new(None),
        }
    }

    #[cfg(test)]
    fn with_pcm_stall_timeout(mut self, timeout: Duration) -> Self {
        self.pcm_stall_timeout = timeout;
        self
    }

    #[cfg(test)]
    pub fn set_before_startup_ack_hook(&self, hook: impl FnOnce() + Send + 'static) {
        *self.before_startup_ack_hook.lock().unwrap() = Some(Box::new(hook));
    }

    pub fn set_event_callback(&self, cb: LocalEventCallback) {
        *self.event_cb.lock().unwrap() = Some(cb);
    }

    fn kill_child_pid(child_pid: &Mutex<Option<u32>>) {
        if let Some(pid) = child_pid.lock().unwrap().take() {
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
        }
    }

    fn terminate_child(child_stdin: &Mutex<Option<ChildStdin>>, child_pid: &Mutex<Option<u32>>) {
        if let Some(mut stdin) = child_stdin.lock().unwrap().take() {
            let _ = stdin.write_all(b"quit\n");
            let _ = stdin.flush();
        }
        Self::kill_child_pid(child_pid);
    }

    pub fn is_active(&self) -> bool {
        self.active.lock().unwrap().as_ref().is_some_and(|s| {
            if s.cancel.load(Ordering::Acquire) {
                return false;
            }
            !s.stop.load(Ordering::Acquire)
                || s.stream
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|stream| !stream.queued().is_zero())
        })
    }

    pub fn pause(&self, paused: bool) {
        if let Some(slot) = self.active.lock().unwrap().as_ref() {
            slot.paused.store(paused, Ordering::Release);
            if let Some(s) = slot.stream.lock().unwrap().as_ref() {
                s.set_gain(if paused { 0.0 } else { slot.track_gain });
            }
            if let Some(stdin) = slot.child_stdin.lock().unwrap().as_mut() {
                let cmd = if paused { b"pause\n" as &[u8] } else { b"resume\n" };
                let _ = stdin.write_all(cmd);
                let _ = stdin.flush();
            }
        }
    }

    pub fn stop(&self) {
        let prev = self.active.lock().unwrap().take();
        drop(prev);
    }

    pub fn seek_ms(&self, position_ms: u64) -> Result<(), String> {
        let guard = self.active.lock().unwrap();
        let Some(slot) = guard.as_ref() else {
            return Err("no active seekable audio session".into());
        };
        if slot.cancel.load(Ordering::Acquire) || slot.worker_done.load(Ordering::Acquire) {
            return Err("no active seekable audio session".into());
        }
        match &slot.seek_target {
            SeekTarget::Symphonia {
                cursor,
                total_samples,
            } => {
                let stream_guard = slot.stream.lock().unwrap();
                if slot.cancel.load(Ordering::Acquire) || slot.worker_done.load(Ordering::Acquire) {
                    return Err("no active seekable audio session".into());
                }
                let sample_idx = ((position_ms as u128).saturating_mul(48_000) / 1_000)
                    .min(*total_samples as u128) as usize;
                cursor.store(sample_idx, Ordering::Release);
                if let Some(s) = stream_guard.as_ref() {
                    s.flush();
                }
                Ok(())
            }
            SeekTarget::Libmpv { seek_fence_until } => {
                let mut stdin_guard = slot.child_stdin.lock().unwrap();
                let Some(stdin) = stdin_guard.as_mut() else {
                    return Err("no active seekable audio session".into());
                };
                let secs = position_ms as f64 / 1_000.0;
                *seek_fence_until.lock().unwrap() = Some(Instant::now() + LIBMPV_SEEK_FENCE);
                if writeln!(stdin, "seek {secs:.3}").is_err() || stdin.flush().is_err() {
                    *seek_fence_until.lock().unwrap() = None;
                    return Err("failed to send seek to audio worker".into());
                }
                drop(stdin_guard);
                if let Some(s) = slot.stream.lock().unwrap().as_ref() {
                    s.flush();
                }
                Ok(())
            }
            SeekTarget::Unsupported => Err("no active seekable audio session".into()),
        }
    }

    pub fn seek_hook(self: &Arc<Self>) -> Arc<dyn Fn(u64) -> Result<(), String> + Send + Sync> {
        let this = Arc::clone(self);
        Arc::new(move |position_ms| this.seek_ms(position_ms))
    }

    /// Hook into `MusicService::attach_local_control_hook` for `< 1 ms` Pause/Resume/Stop/Seek.
    pub fn control_hook(self: &Arc<Self>) -> Arc<dyn Fn(MusicTransportAction) + Send + Sync> {
        let this = Arc::clone(self);
        Arc::new(move |action| match action {
            MusicTransportAction::Pause => this.pause(true),
            MusicTransportAction::Play => this.pause(false),
            MusicTransportAction::Toggle => {
                let was_paused = this
                    .active
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|s| s.paused.load(Ordering::Acquire));
                this.pause(!was_paused);
            }
            MusicTransportAction::Stop => this.stop(),
            MusicTransportAction::Seek { position_ms } => {
                let _ = this.seek_ms(position_ms);
            }
            MusicTransportAction::Next | MusicTransportAction::Previous => {}
        })
    }

    pub fn play_url(&self, url: &str) -> Result<(), String> {
        self.play_request(&LocalPlayRequest {
            url: url.to_string(),
            user_agent: None,
            start_pos_secs: 0,
            loudness_gain_milli: 1000,
            local_playback_epoch: 0,
            local_ogg_path: None,
        })
    }

    pub fn play_request(&self, req: &LocalPlayRequest) -> Result<(), String> {
        let (url, local_ogg_bytes) = if let Some(ref local_path) = req.local_ogg_path {
            let bytes = read_verified_pinned_ogg(local_path, self.pinned_root.as_deref())?;
            (String::new(), Some(bytes))
        } else {
            let url = validate_audio_stream_url(&req.url, self.allow_loopback)?;
            (url.to_string(), None)
        };
        let track_gain = f32::from(req.loudness_gain_milli.clamp(100, 1000)) / 1000.0;

        let stop = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_done = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let stream_holder: Arc<Mutex<Option<Stream>>> = Arc::new(Mutex::new(None));
        let child_pid: Arc<Mutex<Option<u32>>> = Arc::new(Mutex::new(None));
        let child_stdin: Arc<Mutex<Option<ChildStdin>>> = Arc::new(Mutex::new(None));
        let (startup_tx, startup_rx) = mpsc::sync_channel::<Result<NativeStartupReady, String>>(1);
        let (accept_tx, accept_rx) = mpsc::sync_channel::<bool>(1);

        let params = WorkerPlayParams {
            url,
            user_agent: req.user_agent.clone(),
            start_pos_secs: req.start_pos_secs,
            track_gain,
            local_playback_epoch: req.local_playback_epoch,
            allow_loopback: self.allow_loopback,
            bin_override: self.bin_override.clone(),
            local_ogg_bytes,
            pcm_stall_timeout: self.pcm_stall_timeout,
        };
        let stop_t = Arc::clone(&stop);
        let cancel_t = Arc::clone(&cancel);
        let worker_done_t = Arc::clone(&worker_done);
        let paused_t = Arc::clone(&paused);
        let stream_t = Arc::clone(&stream_holder);
        let pid_t = Arc::clone(&child_pid);
        let stdin_t = Arc::clone(&child_stdin);
        let event_cb_t = Arc::clone(&self.event_cb);
        #[cfg(test)]
        let before_ack = self.before_startup_ack_hook.lock().unwrap().take();

        let thread = thread::Builder::new()
            .name("quack-native-audio".into())
            .spawn(move || {
                Self::worker(
                    params,
                    &stop_t,
                    &cancel_t,
                    &worker_done_t,
                    &paused_t,
                    &stream_t,
                    &pid_t,
                    &stdin_t,
                    &event_cb_t,
                    startup_tx,
                    accept_rx,
                    #[cfg(test)]
                    before_ack,
                );
            })
            .map_err(|e| format!("spawn native audio thread: {e}"))?;

        match startup_rx.recv_timeout(self.startup_timeout) {
            Ok(Ok(ready)) => {
                // Only open the `MixBus` stream after `play_request` accepts startup within
                // `startup_timeout`, preventing `gain_now = 1.0` ramp leaks on timed-out or
                // failed starts.
                let s = self
                    .player
                    .open_stream_on_rail(ready.format, AudioRail::Media, None);
                s.set_gain(if paused.load(Ordering::Acquire) {
                    0.0
                } else {
                    track_gain
                });
                if s.push(&ready.first_pcm).is_err() {
                    s.abort();
                    cancel.store(true, Ordering::Release);
                    stop.store(true, Ordering::Release);
                    worker_done.store(true, Ordering::Release);
                    Self::terminate_child(&child_stdin, &child_pid);
                    drop(accept_tx);
                    let _ = thread.join();
                    return Err("native audio startup stream push failed".into());
                }
                *stream_holder.lock().unwrap() = Some(s);
                let _ = accept_tx.send(true);
                let prev = self.active.lock().unwrap().replace(NativePlaybackSlot {
                    stop,
                    cancel,
                    worker_done,
                    paused,
                    track_gain,
                    stream: stream_holder,
                    child_pid,
                    child_stdin,
                    seek_target: ready.seek_target,
                    thread: Some(thread),
                });
                drop(prev);
                Ok(())
            }
            Ok(Err(err)) => {
                cancel.store(true, Ordering::Release);
                stop.store(true, Ordering::Release);
                worker_done.store(true, Ordering::Release);
                Self::terminate_child(&child_stdin, &child_pid);
                drop(accept_tx);
                if let Some(s) = stream_holder.lock().unwrap().take() {
                    s.abort();
                }
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                cancel.store(true, Ordering::Release);
                stop.store(true, Ordering::Release);
                worker_done.store(true, Ordering::Release);
                Self::terminate_child(&child_stdin, &child_pid);
                drop(accept_tx);
                if let Some(s) = stream_holder.lock().unwrap().take() {
                    s.abort();
                }
                // Do not join on startup timeout: HTTP fetch on a stalled socket can block past
                // `startup_timeout`; `cancel` + closed `accept_tx` ensure the worker exits cleanly
                // without ever opening or pushing to a `MixBus` stream.
                drop(thread);
                Err(format!(
                    "native audio stream startup timed out after {} ms",
                    self.startup_timeout.as_millis()
                ))
            }
        }
    }

    fn wait_for_mixbus_tail_drain(stream_holder: &Mutex<Option<Stream>>, cancel: &AtomicBool) {
        let deadline = Instant::now() + MIXBUS_TAIL_DRAIN_TIMEOUT;
        while !cancel.load(Ordering::Acquire) {
            let still_queued = stream_holder
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|s| !s.queued().is_zero());
            if !still_queued || Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn dispatch_event(
        event_cb: &Arc<Mutex<Option<LocalEventCallback>>>,
        cancel: &Arc<AtomicBool>,
        event: LocalPlaybackEvent,
    ) {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let cb = event_cb.lock().unwrap().clone();
        if let Some(cb) = cb {
            let cancel_t = Arc::clone(cancel);
            let _ = thread::Builder::new()
                .name("quack-audio-ev".into())
                .spawn(move || {
                    if !cancel_t.load(Ordering::Acquire) {
                        cb(event);
                    }
                });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_symphonia_clip(
        clip: Arc<Clip>,
        start_pos_secs: u64,
        track_gain: f32,
        local_playback_epoch: u64,
        stop: &AtomicBool,
        cancel: &Arc<AtomicBool>,
        worker_done: &AtomicBool,
        paused: &AtomicBool,
        stream_holder: &Mutex<Option<Stream>>,
        event_cb: &Arc<Mutex<Option<LocalEventCallback>>>,
        startup_tx: mpsc::SyncSender<Result<NativeStartupReady, String>>,
        accept_rx: mpsc::Receiver<bool>,
        #[cfg(test)] mut before_ack: Option<Box<dyn FnOnce() + Send>>,
    ) {
        if clip.samples.is_empty() {
            let _ = startup_tx.send(Err("native audio clip is empty".into()));
            cancel.store(true, Ordering::Release);
            stop.store(true, Ordering::Release);
            worker_done.store(true, Ordering::Release);
            return;
        }
        let start_idx = ((start_pos_secs as u128).saturating_mul(48_000) as usize)
            .min(clip.samples.len().saturating_sub(1));
        let first_end = (start_idx + NATIVE_AUDIO_PREBUFFER_FRAMES).min(clip.samples.len());
        let first_bytes: Vec<u8> = clip.samples[start_idx..first_end]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let cursor = Arc::new(AtomicUsize::new(first_end));
        #[cfg(test)]
        if let Some(hook) = before_ack.take() {
            hook();
        }
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let _ = startup_tx.send(Ok(NativeStartupReady {
            format: NATIVE_AUDIO_MONO_48K,
            first_pcm: first_bytes,
            seek_target: SeekTarget::Symphonia {
                cursor: Arc::clone(&cursor),
                total_samples: clip.samples.len(),
            },
        }));
        if accept_rx.recv() != Ok(true) || cancel.load(Ordering::Acquire) {
            if let Some(stream) = stream_holder.lock().unwrap().take() {
                stream.abort();
            }
            cancel.store(true, Ordering::Release);
            stop.store(true, Ordering::Release);
            worker_done.store(true, Ordering::Release);
            return;
        }
        let mut reached_eof = false;
        while !cancel.load(Ordering::Acquire) {
            if paused.load(Ordering::Acquire) {
                if let Some(ref stream) = *stream_holder.lock().unwrap() {
                    stream.set_gain(0.0);
                }
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            let mut sleep_needed = false;
            {
                let guard = stream_holder.lock().unwrap();
                let Some(ref stream) = *guard else {
                    break;
                };
                if stream.queued() >= Duration::from_millis(500) {
                    sleep_needed = true;
                } else {
                    let idx = cursor.load(Ordering::Acquire);
                    if idx >= clip.samples.len() {
                        worker_done.store(true, Ordering::Release);
                        stream.finish();
                        reached_eof = true;
                        break;
                    }
                    stream.set_gain(track_gain);
                    let end = (idx + 1_920).min(clip.samples.len());
                    let pcm: Vec<u8> = clip.samples[idx..end]
                        .iter()
                        .flat_map(|v| v.to_le_bytes())
                        .collect();
                    if let Err(err) = stream.push(&pcm) {
                        log::info!(
                            event = "native_audio_stream_closed",
                            preempted = matches!(err, audio::Error::StreamPreempted);
                            "native Symphonia stream closed/preempted; stopping without EOF"
                        );
                        cancel.store(true, Ordering::Release);
                        break;
                    }
                    cursor.store(end, Ordering::Release);
                }
            }
            thread::sleep(Duration::from_millis(if sleep_needed { 20 } else { 25 }));
        }
        if cancel.load(Ordering::Acquire) {
            worker_done.store(true, Ordering::Release);
            if let Some(stream) = stream_holder.lock().unwrap().take() {
                stream.abort();
            }
            stop.store(true, Ordering::Release);
            return;
        }
        if !reached_eof {
            worker_done.store(true, Ordering::Release);
            if let Some(ref stream) = *stream_holder.lock().unwrap() {
                stream.finish();
            }
        }
        stop.store(true, Ordering::Release);
        Self::wait_for_mixbus_tail_drain(stream_holder, cancel);
        Self::dispatch_event(
            event_cb,
            cancel,
            LocalPlaybackEvent::Eof {
                local_playback_epoch,
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn worker(
        params: WorkerPlayParams,
        stop: &AtomicBool,
        cancel: &Arc<AtomicBool>,
        worker_done: &AtomicBool,
        paused: &AtomicBool,
        stream_holder: &Mutex<Option<Stream>>,
        child_pid: &Arc<Mutex<Option<u32>>>,
        child_stdin: &Arc<Mutex<Option<ChildStdin>>>,
        event_cb: &Arc<Mutex<Option<LocalEventCallback>>>,
        startup_tx: mpsc::SyncSender<Result<NativeStartupReady, String>>,
        accept_rx: mpsc::Receiver<bool>,
        #[cfg(test)] mut before_ack: Option<Box<dyn FnOnce() + Send>>,
    ) {
        // Pinned local `.ogg` tracks decode strictly in-process via Symphonia — never via
        // `quack-video-player` or any subprocess decoder.
        if let Some(bytes) = params.local_ogg_bytes {
            if cancel.load(Ordering::Acquire) {
                return;
            }
            match Clip::from_opus_or_ogg(&bytes) {
                Ok(clip) => {
                    Self::run_symphonia_clip(
                        clip,
                        params.start_pos_secs,
                        params.track_gain,
                        params.local_playback_epoch,
                        stop,
                        cancel,
                        worker_done,
                        paused,
                        stream_holder,
                        event_cb,
                        startup_tx,
                        accept_rx,
                        #[cfg(test)]
                        before_ack.take(),
                    );
                }
                Err(e) => {
                    let _ = startup_tx.send(Err(format!("pinned local ogg decode failed: {e}")));
                    cancel.store(true, Ordering::Release);
                    stop.store(true, Ordering::Release);
                    worker_done.store(true, Ordering::Release);
                }
            }
            return;
        }

        // Prefer zero-subprocess pure-Rust decode when URL points to WAV/Ogg or downloads as one.
        let lower = params.url.to_ascii_lowercase();
        if lower.contains(".wav") || lower.contains(".ogg") || lower.contains(".opus") {
            let bytes = match fetch_bounded_audio_bytes(&params.url, params.allow_loopback) {
                Ok(b) => b,
                Err(e) => {
                    let _ = startup_tx.send(Err(format!("native audio fetch failed: {e}")));
                    cancel.store(true, Ordering::Release);
                    stop.store(true, Ordering::Release);
                    worker_done.store(true, Ordering::Release);
                    return;
                }
            };
            if cancel.load(Ordering::Acquire) {
                return;
            }
            let clip_res = if bytes.starts_with(b"RIFF") {
                Clip::from_wav_bytes(&bytes)
            } else {
                Clip::from_opus_or_ogg(&bytes)
            };
            match clip_res {
                Ok(clip) => {
                    Self::run_symphonia_clip(
                        clip,
                        params.start_pos_secs,
                        params.track_gain,
                        params.local_playback_epoch,
                        stop,
                        cancel,
                        worker_done,
                        paused,
                        stream_holder,
                        event_cb,
                        startup_tx,
                        accept_rx,
                        #[cfg(test)]
                        before_ack.take(),
                    );
                    return;
                }
                Err(e) => {
                    let _ = startup_tx.send(Err(format!("native audio decode failed: {e}")));
                    cancel.store(true, Ordering::Release);
                    stop.store(true, Ordering::Release);
                    worker_done.store(true, Ordering::Release);
                    return;
                }
            }
        }

        let mut pcm = [0u8; 4096];
        let decoders: &[NativeAudioDecoder] = if params.bin_override.is_some() {
            &[NativeAudioDecoder::Libmpv]
        } else {
            &NativeAudioDecoder::ORDER
        };
        let started = Self::start_decoder(decoders, cancel, child_pid, child_stdin, &mut pcm, |decoder| {
            Self::spawn_decoder_child(decoder, &params, cancel, child_pid, child_stdin)
        });
        let (decoder, mut spawned, first_len) = match started {
            Ok(s) => s,
            Err(reason) => {
                if !cancel.swap(true, Ordering::AcqRel) {
                    let msg = reason
                        .unwrap_or_else(|| "no native audio decoder could play the stream".into());
                    log::warn!(
                        event = "native_audio_decoder_failed";
                        "native audio: libmpv, GStreamer, and FFmpeg could not produce PCM: {msg}"
                    );
                    let _ = startup_tx.send(Err(msg));
                }
                stop.store(true, Ordering::Release);
                worker_done.store(true, Ordering::Release);
                return;
            }
        };

        let pcm_drain = spawned
            .interactive
            .as_ref()
            .map(|i| Arc::clone(&i.pcm_drain));
        let seek_fence_until = spawned
            .interactive
            .as_ref()
            .map(|i| Arc::clone(&i.seek_fence_until));
        let seek_target = match seek_fence_until.as_ref() {
            Some(fence) if decoder == NativeAudioDecoder::Libmpv => SeekTarget::Libmpv {
                seek_fence_until: Arc::clone(fence),
            },
            _ => SeekTarget::Unsupported,
        };

        #[cfg(test)]
        if let Some(hook) = before_ack.take() {
            hook();
        }
        if !cancel.load(Ordering::Acquire) {
            let _ = startup_tx.send(Ok(NativeStartupReady {
                format: NATIVE_AUDIO_STEREO_48K,
                first_pcm: pcm[..first_len].to_vec(),
                seek_target,
            }));
            if accept_rx.recv() != Ok(true) {
                cancel.store(true, Ordering::Release);
            }
        }

        let is_fenced = |fence_opt: &Option<Arc<Mutex<Option<Instant>>>>| -> bool {
            let Some(fence_mu) = fence_opt else {
                return false;
            };
            let mut fence = fence_mu.lock().unwrap();
            match *fence {
                Some(until) if Instant::now() < until => true,
                Some(_) => {
                    *fence = None;
                    false
                }
                None => false,
            }
        };

        let terminal_handle = spawned
            .interactive
            .as_ref()
            .map(|i| Arc::clone(&i.terminal_event));
        let mut liveness = DecoderLiveness::new(Instant::now(), params.pcm_stall_timeout);
        let mut stalled: Option<String> = None;
        while !cancel.load(Ordering::Acquire) {
            let fenced = is_fenced(&seek_fence_until);
            if !fenced {
                // Decoders can write faster than real time. Bound MixBus lookahead without
                // holding the stream lock while waiting for pause, stop, or mixer progress.
                let full = stream_holder
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|stream| stream.queued() >= Duration::from_millis(500));
                if paused.load(Ordering::Acquire) || full {
                    liveness.progress(Instant::now());
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }
            }
            // INVARIANT: never block on PCM indefinitely: a helper that ignores `quit` or wedges on a
            // dead stream must still reach `cleanup_spawned_decoder` (SIGKILL + wait).
            match spawned.pcm.wait_readable(DECODER_PCM_POLL) {
                Ok(true) => {}
                Ok(false) => {
                    let terminal_seen = terminal_handle
                        .as_ref()
                        .is_some_and(|t| t.lock().unwrap().is_some());
                    match liveness.verdict(Instant::now(), terminal_seen) {
                        DecoderVerdict::Alive => continue,
                        DecoderVerdict::IgnoredQuit => {
                            log::warn!(
                                event = "native_audio_decoder_reaped",
                                reason = "ignored_quit",
                                epoch = params.local_playback_epoch;
                                "native audio helper kept its PCM pipe open after eos/error; killing it"
                            );
                            break;
                        }
                        DecoderVerdict::Stalled(idle) => {
                            log::warn!(
                                event = "native_audio_decoder_reaped",
                                reason = "pcm_stall",
                                idle_ms = idle.as_millis() as u64,
                                epoch = params.local_playback_epoch;
                                "native audio helper produced no PCM while playing; killing it"
                            );
                            stalled = Some(format!(
                                "audio worker stalled without pcm for {} s",
                                idle.as_secs()
                            ));
                            break;
                        }
                    }
                }
                Err(_) => break,
            }
            match spawned.pcm.read(&mut pcm) {
                Ok(0) => break,
                Ok(n) => {
                    liveness.progress(Instant::now());
                    if let Some(ref drain) = pcm_drain {
                        drain.consumed(n);
                    }
                    if is_fenced(&seek_fence_until) {
                        continue;
                    }
                    let stream = stream_holder.lock().unwrap();
                    match stream.as_ref() {
                        Some(s) => {
                            if let Err(err) = s.push(&pcm[..n]) {
                                log::info!(
                                    event = "native_audio_stream_closed",
                                    preempted = matches!(err, audio::Error::StreamPreempted);
                                    "native audio stream closed/preempted; stopping without EOF/Error"
                                );
                                cancel.store(true, Ordering::Release);
                                break;
                            }
                        }
                        None => {
                            cancel.store(true, Ordering::Release);
                            break;
                        }
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }

        let (exit_status, terminal_event) =
            Self::cleanup_spawned_decoder(spawned, child_pid, child_stdin);

        if cancel.load(Ordering::Acquire) {
            worker_done.store(true, Ordering::Release);
            if let Some(stream) = stream_holder.lock().unwrap().take() {
                stream.abort();
            }
            stop.store(true, Ordering::Release);
            return;
        }

        let outcome: Result<(), String> = match (decoder, stalled) {
            (_, Some(reason)) => Err(reason),
            (NativeAudioDecoder::Libmpv, None) => match terminal_event {
                Some(WorkerTerminalEvent::Eos) => Ok(()),
                Some(WorkerTerminalEvent::Error(reason)) => Err(reason),
                None => Err(match exit_status {
                    Some(st) => format!("audio worker exited before eos ({st})"),
                    None => "audio worker exited before eos".into(),
                }),
            },
            (NativeAudioDecoder::GStreamer | NativeAudioDecoder::Ffmpeg, None) => match exit_status {
                Some(st) if st.success() => Ok(()),
                Some(st) => Err(format!("fallback audio decoder failed ({st})")),
                None => Err("fallback audio decoder exited unexpectedly".into()),
            },
        };

        match outcome {
            Ok(()) => {
                worker_done.store(true, Ordering::Release);
                if let Some(ref stream) = *stream_holder.lock().unwrap() {
                    stream.finish();
                }
                stop.store(true, Ordering::Release);
                Self::wait_for_mixbus_tail_drain(stream_holder, cancel);
                Self::dispatch_event(
                    event_cb,
                    cancel,
                    LocalPlaybackEvent::Eof {
                        local_playback_epoch: params.local_playback_epoch,
                    },
                );
            }
            Err(reason) => {
                log::warn!(
                    event = "native_audio_playback_error",
                    epoch = params.local_playback_epoch;
                    "native audio playback failed mid-stream: {reason}"
                );
                worker_done.store(true, Ordering::Release);
                if let Some(stream) = stream_holder.lock().unwrap().take() {
                    stream.abort();
                }
                stop.store(true, Ordering::Release);
                Self::dispatch_event(
                    event_cb,
                    cancel,
                    LocalPlaybackEvent::Error {
                        local_playback_epoch: params.local_playback_epoch,
                        reason,
                    },
                );
            }
        }
    }

    fn reap_child(
        child: &mut Child,
        child_pid: &Mutex<Option<u32>>,
    ) -> Option<std::process::ExitStatus> {
        for _ in 0..20 {
            match child.try_wait() {
                Ok(Some(status)) => {
                    *child_pid.lock().unwrap() = None;
                    return Some(status);
                }
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
        let _ = child.kill();
        let status = child.wait().ok();
        *child_pid.lock().unwrap() = None;
        status
    }

    fn cleanup_spawned_decoder(
        mut spawned: SpawnedDecoder,
        child_pid: &Mutex<Option<u32>>,
        child_stdin: &Mutex<Option<ChildStdin>>,
    ) -> (Option<std::process::ExitStatus>, Option<WorkerTerminalEvent>) {
        if let Some(mut stdin) = child_stdin.lock().unwrap().take() {
            let _ = stdin.write_all(b"quit\n");
            let _ = stdin.flush();
        }
        if let Some(ref interactive) = spawned.interactive {
            interactive.pcm_drain.close();
        }
        drop(spawned.pcm);
        let exit_status = Self::reap_child(&mut spawned.child, child_pid);
        let terminal = if let Some(mut interactive) = spawned.interactive.take() {
            if let Some(t) = interactive.stdout_thread.take() {
                let _ = t.join();
            }
            interactive.terminal_event.lock().unwrap().take()
        } else {
            None
        };
        if let Some(t) = spawned.stderr_thread.take() {
            let _ = t.join();
        }
        (exit_status, terminal)
    }

    fn start_decoder(
        decoders: &[NativeAudioDecoder],
        cancel: &AtomicBool,
        child_pid: &Mutex<Option<u32>>,
        child_stdin: &Mutex<Option<ChildStdin>>,
        pcm: &mut [u8; 4096],
        mut spawn: impl FnMut(NativeAudioDecoder) -> Option<SpawnedDecoder>,
    ) -> Result<(NativeAudioDecoder, SpawnedDecoder, usize), Option<String>> {
        let mut last_error: Option<String> = None;
        for &decoder in decoders {
            if cancel.load(Ordering::Acquire) {
                return Err(last_error);
            }
            let Some(mut spawned) = spawn(decoder) else {
                continue;
            };
            {
                let mut pid = child_pid.lock().unwrap();
                if cancel.load(Ordering::Acquire) {
                    drop(pid);
                    Self::cleanup_spawned_decoder(spawned, child_pid, child_stdin);
                    return Err(last_error);
                }
                *pid = Some(spawned.child.id());
            }

            let mut len = 0usize;
            // Startup silence is bounded by `play_request`'s timeout (it sets `cancel`); a helper
            // that reported `error` but keeps the pipe open is abandoned after `DECODER_QUIT_GRACE`.
            let mut liveness = DecoderLiveness::new(Instant::now(), Duration::MAX);
            while len < 4 && !cancel.load(Ordering::Acquire) {
                match spawned.pcm.wait_readable(DECODER_PCM_POLL) {
                    Ok(true) => {}
                    Ok(false) => {
                        let terminal_seen = spawned
                            .interactive
                            .as_ref()
                            .is_some_and(|i| i.terminal_event.lock().unwrap().is_some());
                        if liveness.verdict(Instant::now(), terminal_seen) == DecoderVerdict::Alive {
                            continue;
                        }
                        break;
                    }
                    Err(_) => break,
                }
                match spawned.pcm.read(&mut pcm[len..]) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Some(ref interactive) = spawned.interactive {
                            interactive.pcm_drain.consumed(n);
                        }
                        len += n;
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            if len >= 4 && !cancel.load(Ordering::Acquire) {
                return Ok((decoder, spawned, len));
            }
            let (_, terminal) = Self::cleanup_spawned_decoder(spawned, child_pid, child_stdin);
            if let Some(WorkerTerminalEvent::Error(reason)) = terminal {
                last_error = Some(reason);
            }
        }
        Err(last_error)
    }

    fn spawn_interactive_libmpv(
        params: &WorkerPlayParams,
        cancel: &Arc<AtomicBool>,
        child_pid: &Arc<Mutex<Option<u32>>>,
        child_stdin: &Arc<Mutex<Option<ChildStdin>>>,
    ) -> Option<SpawnedDecoder> {
        let bin = find_video_player_bin(params.bin_override.as_deref())?;
        let (pcm_rd, pcm_wr) = create_cloexec_pipe().ok()?;

        let mut command = Command::new(&bin);
        crate::airplay::apply_safe_subprocess_env(&mut command, &[]);
        if let Some(ld) = std::env::var_os("LD_LIBRARY_PATH") {
            command.env("LD_LIBRARY_PATH", ld);
        }
        command
            .args(["--audio-only", "--audio-fd", "3"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let w = pcm_wr.as_raw_fd();
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(move || {
                if w == 3 {
                    if libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                } else if libc::dup2(w, 3) < 0 {
                    return Err(io::Error::last_os_error());
                }
                #[cfg(target_os = "linux")]
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }

        let mut child = command.spawn().ok()?;
        drop(pcm_wr);

        {
            let mut pid = child_pid.lock().unwrap();
            if cancel.load(Ordering::Acquire) {
                drop(pid);
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            *pid = Some(child.id());
        }

        let Some(mut stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            *child_pid.lock().unwrap() = None;
            return None;
        };
        let Some(stdout) = child.stdout.take() else {
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            *child_pid.lock().unwrap() = None;
            return None;
        };
        let stderr_thread = child.stderr.take().map(|stderr| {
            thread::Builder::new()
                .name("quack-audio-stderr".into())
                .spawn(move || drain_scrubbed_stderr(stderr))
                .expect("spawn quack-audio-stderr")
        });

        let payload = serde_json::json!({
            "audio_url": params.url,
            "user_agent": params.user_agent.as_deref(),
            "audio_only": true,
            "start_pos": params.start_pos_secs,
        });
        let load_cmd = format!("load {payload}\n");
        if stdin.write_all(load_cmd.as_bytes()).is_err() || stdin.flush().is_err() {
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            *child_pid.lock().unwrap() = None;
            if let Some(t) = stderr_thread {
                let _ = t.join();
            }
            return None;
        }
        *child_stdin.lock().unwrap() = Some(stdin);

        let pcm_drain = Arc::new(PcmDrain::default());
        let terminal_event: Arc<Mutex<Option<WorkerTerminalEvent>>> = Arc::new(Mutex::new(None));
        let seek_fence_until: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));

        let drain_t = Arc::clone(&pcm_drain);
        let term_t = Arc::clone(&terminal_event);
        let fence_t = Arc::clone(&seek_fence_until);
        let cancel_t = Arc::clone(cancel);
        let stdin_t = Arc::clone(child_stdin);
        let pid_t = Arc::clone(child_pid);

        let stdout_thread = thread::Builder::new()
            .name("quack-audio-stdout".into())
            .spawn(move || {
                let mut reader = io::BufReader::new(stdout);
                let mut line_buf = Vec::with_capacity(256);
                loop {
                    let saw_newline =
                        match read_bounded_line(&mut reader, &mut line_buf, MAX_STDOUT_LINE_BYTES) {
                            Ok(v) => v,
                            Err(_) => break,
                        };
                    if !line_buf.is_empty() {
                        let line = String::from_utf8_lossy(&line_buf);
                        if let Some(ev) = parse_audio_worker_event(&line) {
                            match ev {
                                AudioWorkerEvent::Ready => {
                                    log::debug!(event = "native_audio_worker_event", kind = "ready"; "audio worker ready");
                                }
                                AudioWorkerEvent::State(state) => {
                                    log::debug!(event = "native_audio_worker_event", kind = "state", state = state.as_str(); "audio worker state");
                                }
                                AudioWorkerEvent::Position {
                                    position_secs,
                                    duration_secs,
                                } => {
                                    log::debug!(
                                        event = "native_audio_worker_event",
                                        kind = "position",
                                        position_secs = position_secs,
                                        duration_secs = duration_secs;
                                        "audio worker position"
                                    );
                                }
                                AudioWorkerEvent::SeekDone { position_secs } => {
                                    log::debug!(
                                        event = "native_audio_worker_event",
                                        kind = "seek_done",
                                        position_secs = position_secs;
                                        "audio worker seek complete"
                                    );
                                    *fence_t.lock().unwrap() = None;
                                }
                                AudioWorkerEvent::Eos { pcm_bytes } => {
                                    drain_t.wait_for_eos(pcm_bytes, &cancel_t, PCM_EOS_DRAIN_TIMEOUT);
                                    {
                                        let mut term = term_t.lock().unwrap();
                                        if term.is_none() {
                                            *term = Some(WorkerTerminalEvent::Eos);
                                        }
                                    }
                                    if let Some(mut stdin) = stdin_t.lock().unwrap().take() {
                                        let _ = stdin.write_all(b"quit\n");
                                        let _ = stdin.flush();
                                    }
                                }
                                AudioWorkerEvent::Error(msg) => {
                                    let scrubbed = scrub_audio_worker_stderr(&msg);
                                    let reason = if scrubbed.is_empty() {
                                        "audio worker error".to_string()
                                    } else {
                                        scrubbed
                                    };
                                    {
                                        let mut term = term_t.lock().unwrap();
                                        if term.is_none() {
                                            *term = Some(WorkerTerminalEvent::Error(reason));
                                        }
                                    }
                                    let quit_ok = stdin_t
                                        .lock()
                                        .unwrap()
                                        .take()
                                        .is_some_and(|mut stdin| {
                                            stdin.write_all(b"quit\n").is_ok()
                                                && stdin.flush().is_ok()
                                        });
                                    if !quit_ok {
                                        Self::kill_child_pid(&pid_t);
                                    }
                                }
                            }
                        }
                    }
                    if !saw_newline {
                        break;
                    }
                }
            })
            .expect("spawn quack-audio-stdout");

        Some(SpawnedDecoder {
            child,
            pcm: DecoderPcmReader::Fd(std::fs::File::from(pcm_rd)),
            stderr_thread,
            interactive: Some(InteractiveLibmpvHandles {
                pcm_drain,
                terminal_event,
                seek_fence_until,
                stdout_thread: Some(stdout_thread),
            }),
        })
    }

    fn spawn_decoder_child(
        decoder: NativeAudioDecoder,
        params: &WorkerPlayParams,
        cancel: &Arc<AtomicBool>,
        child_pid: &Arc<Mutex<Option<u32>>>,
        child_stdin: &Arc<Mutex<Option<ChildStdin>>>,
    ) -> Option<SpawnedDecoder> {
        if decoder == NativeAudioDecoder::Libmpv {
            return Self::spawn_interactive_libmpv(params, cancel, child_pid, child_stdin);
        }
        let mut command = match decoder {
            NativeAudioDecoder::GStreamer => {
                let mut command = Command::new("gst-launch-1.0");
                crate::airplay::apply_safe_subprocess_env(&mut command, &[]);
                command.args(["-q", "souphttpsrc", &format!("location={}", params.url)]);
                if let Some(ref ua) = params.user_agent
                    && !ua.trim().is_empty()
                {
                    command.arg(format!("user-agent={ua}"));
                }
                command.args([
                    "!",
                    "decodebin",
                    "!",
                    "audioconvert",
                    "!",
                    "audioresample",
                    "!",
                    "audio/x-raw,format=S16LE,rate=48000,channels=2",
                    "!",
                    "fdsink",
                    "fd=1",
                ]);
                command
            }
            NativeAudioDecoder::Ffmpeg => {
                let mut command = Command::new("ffmpeg");
                crate::airplay::apply_safe_subprocess_env(&mut command, &[]);
                command.args(["-nostdin", "-loglevel", "error"]);
                if let Some(ref ua) = params.user_agent
                    && !ua.trim().is_empty()
                {
                    command.args(["-user_agent", ua]);
                }
                if params.start_pos_secs > 0 {
                    command.args(["-ss", &params.start_pos_secs.to_string()]);
                }
                command.args([
                    "-i", &params.url, "-vn", "-ac", "2", "-ar", "48000", "-f", "s16le", "pipe:1",
                ]);
                command
            }
            NativeAudioDecoder::Libmpv => unreachable!(),
        };
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .ok()?;
        let stdout = child.stdout.take()?;
        let stderr_thread = child.stderr.take().map(|stderr| {
            thread::Builder::new()
                .name("quack-audio-stderr".into())
                .spawn(move || drain_scrubbed_stderr(stderr))
                .expect("spawn quack-audio-stderr")
        });
        Some(SpawnedDecoder {
            child,
            pcm: DecoderPcmReader::Stdout(stdout),
            stderr_thread,
            interactive: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spawn_sh_pcm_decoder(script: &str) -> Option<SpawnedDecoder> {
        let mut child = Command::new("sh")
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdout = child.stdout.take()?;
        Some(SpawnedDecoder {
            child,
            pcm: DecoderPcmReader::Stdout(stdout),
            stderr_thread: None,
            interactive: None,
        })
    }

    #[test]
    fn native_audio_prefers_libmpv_first_and_falls_back_to_ffmpeg() {
        assert_eq!(
            NativeAudioDecoder::ORDER,
            [
                NativeAudioDecoder::Libmpv,
                NativeAudioDecoder::GStreamer,
                NativeAudioDecoder::Ffmpeg,
            ]
        );
        let cancel = AtomicBool::new(false);
        let pid = Mutex::new(None);
        let stdin = Mutex::new(None);
        let mut pcm = [0u8; 4096];
        let mut attempted = Vec::new();
        let (decoder, mut spawned, len) = NativeAudioPlayer::start_decoder(
            &NativeAudioDecoder::ORDER,
            &cancel,
            &pid,
            &stdin,
            &mut pcm,
            |decoder| {
                attempted.push(decoder);
                match decoder {
                    NativeAudioDecoder::Libmpv | NativeAudioDecoder::GStreamer => None,
                    NativeAudioDecoder::Ffmpeg => {
                        spawn_sh_pcm_decoder("printf '\\001\\002\\003\\004'")
                    }
                }
            },
        )
        .expect("fallback decoder produced a stereo PCM frame");
        assert_eq!(decoder, NativeAudioDecoder::Ffmpeg);
        assert_eq!(attempted, NativeAudioDecoder::ORDER);
        assert_eq!(&pcm[..len], &[1, 2, 3, 4]);
        assert!(spawned.child.wait().unwrap().success());
    }

    #[test]
    fn native_audio_tries_next_decoder_after_an_incomplete_start() {
        let cancel = AtomicBool::new(false);
        let pid = Mutex::new(None);
        let stdin = Mutex::new(None);
        let mut pcm = [0u8; 4096];
        let mut attempted = Vec::new();
        let (decoder, mut spawned, len) = NativeAudioPlayer::start_decoder(
            &NativeAudioDecoder::ORDER,
            &cancel,
            &pid,
            &stdin,
            &mut pcm,
            |decoder| {
                attempted.push(decoder);
                let command = match decoder {
                    NativeAudioDecoder::Libmpv => "printf '\\001\\002'",
                    NativeAudioDecoder::GStreamer => "printf '\\005\\006\\007\\010'",
                    NativeAudioDecoder::Ffmpeg => panic!("gstreamer should supply a complete frame"),
                };
                spawn_sh_pcm_decoder(command)
            },
        )
        .expect("second decoder produced a stereo PCM frame");
        assert_eq!(decoder, NativeAudioDecoder::GStreamer);
        assert_eq!(
            attempted,
            [NativeAudioDecoder::Libmpv, NativeAudioDecoder::GStreamer]
        );
        assert_eq!(&pcm[..len], &[5, 6, 7, 8]);
        assert!(spawned.child.wait().unwrap().success());
    }

    #[test]
    fn native_audio_stops_decoder_selection_on_cancellation() {
        let cancel = AtomicBool::new(false);
        let pid = Mutex::new(None);
        let stdin = Mutex::new(None);
        let mut pcm = [0u8; 4096];
        let result = NativeAudioPlayer::start_decoder(
            &NativeAudioDecoder::ORDER,
            &cancel,
            &pid,
            &stdin,
            &mut pcm,
            |decoder| {
                assert_eq!(decoder, NativeAudioDecoder::Libmpv);
                cancel.store(true, Ordering::Release);
                None
            },
        );
        assert!(result.is_err());
        assert_eq!(*pid.lock().unwrap(), None);
    }

    #[test]
    fn parse_audio_worker_events_and_scrub_stderr() {
        assert_eq!(
            parse_audio_worker_event(r#"@yt {"event":"ready"}"#),
            Some(AudioWorkerEvent::Ready)
        );
        assert_eq!(
            parse_audio_worker_event(r#"@yt {"event":"state","state":"playing"}"#),
            Some(AudioWorkerEvent::State("playing".into()))
        );
        assert_eq!(
            parse_audio_worker_event(r#"@yt {"event":"position","position":42,"duration":210}"#),
            Some(AudioWorkerEvent::Position {
                position_secs: 42,
                duration_secs: 210,
            })
        );
        assert_eq!(
            parse_audio_worker_event(r#"@yt {"event":"seek_done","position":30.5}"#),
            Some(AudioWorkerEvent::SeekDone {
                position_secs: 30.5
            })
        );
        assert_eq!(
            parse_audio_worker_event(r#"@yt {"event":"eos","pcm_bytes":16384}"#),
            Some(AudioWorkerEvent::Eos {
                pcm_bytes: Some(16_384)
            })
        );
        assert_eq!(
            parse_audio_worker_event(r#"@yt {"event":"eos"}"#),
            Some(AudioWorkerEvent::Eos { pcm_bytes: None })
        );
        assert_eq!(
            parse_audio_worker_event(r#"@yt {"event":"error","message":"HTTP 403"}"#),
            Some(AudioWorkerEvent::Error("HTTP 403".into()))
        );
        assert_eq!(parse_audio_worker_event("non-protocol line"), None);
        assert_eq!(parse_audio_worker_event("@yt not-json"), None);

        let raw_stderr = format!(
            "[ffmpeg] HTTP error 403 Forbidden for 'https://cdn.example/videoplayback?expire=1700&ip=192.0.2.42&sig={}' from 192.0.2.42 Authorization: {} {}",
            "canary_sig_99",
            "Bearer",
            "canary_tok_123456"
        );
        let scrubbed = scrub_audio_worker_stderr(&raw_stderr);
        assert!(
            scrubbed.contains("403 Forbidden"),
            "useful error text should remain: {scrubbed}"
        );
        assert!(
            !scrubbed.contains("cdn.example")
                && !scrubbed.contains("canary_sig_99")
                && !scrubbed.contains("192.0.2.42")
                && !scrubbed.contains("canary_tok_123456"),
            "stderr scrubber must strip URLs, public IPs, and tokens: {scrubbed}"
        );
    }

    #[test]
    fn native_audio_libmpv_interactive_session_gain_seek_pause_and_eos() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let cmd_log = dir.path().join("commands.log");
        let args_log = dir.path().join("args.log");
        let pcm1_path = dir.path().join("pcm1.raw");
        let pcm2_path = dir.path().join("pcm2.raw");

        // 200 ms stereo 48 kHz S16LE (9,600 frames = 38,400 bytes) > MixBus 50 ms prebuffer
        // with headroom for initial ramp + pause/resume gain assertions before seek.
        let mut pcm1 = Vec::with_capacity(9_600 * 4);
        for _ in 0..9_600 {
            let sample = 16_000i16.to_le_bytes();
            pcm1.extend_from_slice(&sample);
            pcm1.extend_from_slice(&sample);
        }
        let mut pcm2 = Vec::with_capacity(4_800 * 4);
        for _ in 0..4_800 {
            let sample = 20_000i16.to_le_bytes();
            pcm2.extend_from_slice(&sample);
            pcm2.extend_from_slice(&sample);
        }
        std::fs::write(&pcm1_path, &pcm1).unwrap();
        std::fs::write(&pcm2_path, &pcm2).unwrap();
        let total_bytes = pcm1.len() + pcm2.len();

        let fake_bin = dir.path().join("fake-quack-video-player.sh");
        let script = format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" > '{}'\n\
             printf '@yt {{\"event\":\"ready\"}}\\n'\n\
             while IFS= read -r line; do\n\
               printf '%s\\n' \"$line\" >> '{}'\n\
               case \"$line\" in\n\
                 load\\ *)\n\
                   cat '{}' >&3\n\
                   printf '@yt {{\"event\":\"state\",\"state\":\"playing\"}}\\n'\n\
                   ;;\n\
                 pause)\n\
                   printf '@yt {{\"event\":\"state\",\"state\":\"paused\"}}\\n'\n\
                   ;;\n\
                 resume)\n\
                   printf '@yt {{\"event\":\"state\",\"state\":\"playing\"}}\\n'\n\
                   ;;\n\
                 seek\\ *)\n\
                   pos=${{line#seek }}\n\
                   printf '@yt {{\"event\":\"seek_done\",\"position\":%s}}\\n' \"$pos\"\n\
                   sleep 0.1\n\
                   cat '{}' >&3\n\
                   printf '@yt {{\"event\":\"eos\",\"pcm_bytes\":{}}}\\n'\n\
                   ;;\n\
                 quit)\n\
                   exit 0\n\
                   ;;\n\
               esac\n\
             done\n",
            args_log.display(),
            cmd_log.display(),
            pcm1_path.display(),
            pcm2_path.display(),
            total_bytes,
        );
        std::fs::write(&fake_bin, script).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let player = Player::headless(48_000);
        player.set_silent_tap(true, 48_000 * 4);
        let native = Arc::new(
            NativeAudioPlayer::with_allow_loopback(player.clone(), true)
                .with_bin_override(fake_bin),
        );
        let (ev_tx, ev_rx) = mpsc::channel::<LocalPlaybackEvent>();
        native.set_event_callback(Arc::new(move |ev| {
            let _ = ev_tx.send(ev);
        }));

        native
            .play_request(&LocalPlayRequest {
                url: "https://audio.example/track.m4a".into(),
                user_agent: Some("QuackTestUA/1.0".into()),
                start_pos_secs: 12,
                loudness_gain_milli: 500,
                local_playback_epoch: 7,
                local_ogg_path: None,
            })
            .expect("interactive libmpv fake worker must start");
        assert!(native.is_active());

        // Let the first chunk arrive in MixBus and ramp from 1.0 -> 0.5 track_gain.
        let ready_deadline = Instant::now() + Duration::from_secs(2);
        while player.tap_snapshot().nonzero_frames < 480 && Instant::now() < ready_deadline {
            let hw = player.render_frames(480, 1);
            assert!(hw.iter().all(|&s| s == 0), "0 dB QA gate must stay silent");
            thread::sleep(Duration::from_millis(10));
        }
        player.clear_tap();
        let _ = player.render_frames(480, 1);
        let peak_initial = player
            .tap_samples(480)
            .into_iter()
            .map(i16::saturating_abs)
            .max()
            .unwrap_or(0);
        assert!(
            (6_000..=10_000).contains(&peak_initial),
            "track_gain 0.5 should scale 16000 PCM near 8000, got {peak_initial}"
        );

        // Pause silences MixBus synchronously; resume MUST restore 0.5 track_gain (never 1.0!).
        native.pause(true);
        for _ in 0..3 {
            let _ = player.render_frames(480, 1);
        }
        player.clear_tap();
        let _ = player.render_frames(480, 1);
        assert_eq!(player.tap_snapshot().nonzero_frames, 0);

        native.pause(false);
        let _ = player.render_frames(480, 1); // ramp 0.0 -> 0.5
        player.clear_tap();
        let _ = player.render_frames(480, 1);
        let peak_resumed = player
            .tap_samples(480)
            .into_iter()
            .map(i16::saturating_abs)
            .max()
            .unwrap_or(0);
        assert!(
            (6_000..=10_000).contains(&peak_resumed),
            "resume must restore track_gain 0.5 (never 1.0), got {peak_resumed}"
        );

        // Live seek through seek_hook triggers seek_done, second PCM chunk, and eos.
        let seek_hook = native.seek_hook();
        seek_hook(30_000).expect("live libmpv seek must succeed");

        // Wait until worker reaches EOS (still buffered in MixBus before render).
        let eof_deadline = Instant::now() + Duration::from_secs(2);
        while !native
            .active
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|s| s.stop.load(Ordering::Acquire))
        {
            assert!(Instant::now() < eof_deadline, "timed out waiting for worker EOF");
            thread::sleep(Duration::from_millis(10));
        }
        // Tail-preserving invariant: EOF callback must wait while MixBus still has queued audio.
        assert!(
            ev_rx.recv_timeout(Duration::from_millis(80)).is_err(),
            "LocalPlaybackEvent::Eof must not fire before MixBus tail finishes draining"
        );

        // Drain MixBus via render_frames and assert Eof fires with exact epoch 7.
        let drain_deadline = Instant::now() + Duration::from_secs(2);
        let mut got_eof = None;
        while Instant::now() < drain_deadline {
            let _ = player.render_frames(960, 1);
            if let Ok(ev) = ev_rx.try_recv() {
                got_eof = Some(ev);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            matches!(got_eof, Some(LocalPlaybackEvent::Eof { local_playback_epoch: 7 })),
            "expected Eof for epoch 7 after MixBus drain, got {got_eof:?}"
        );
        assert!(!native.is_active());
        assert!(
            native.seek_ms(1_000).is_err(),
            "seek_ms after EOF must fail so MusicService re-launches"
        );

        let args_text = std::fs::read_to_string(&args_log).unwrap();
        assert!(
            args_text.contains("--audio-only") && args_text.contains("--audio-fd 3"),
            "worker args must include --audio-only --audio-fd 3: {args_text}"
        );
        let cmds_text = std::fs::read_to_string(&cmd_log).unwrap();
        assert!(cmds_text.contains("\"audio_url\":\"https://audio.example/track.m4a\""));
        assert!(cmds_text.contains("\"user_agent\":\"QuackTestUA/1.0\""));
        assert!(cmds_text.contains("\"audio_only\":true"));
        assert!(cmds_text.contains("\"start_pos\":12"));
        assert!(cmds_text.contains("\npause\n"));
        assert!(cmds_text.contains("\nresume\n"));
        assert!(cmds_text.contains("\nseek 30.000\n"));
        assert!(cmds_text.contains("\nquit\n"));
    }

    #[test]
    fn decoder_liveness_flags_ignored_quit_and_pcm_stalls_but_not_chosen_idle() {
        let t0 = Instant::now();
        let mut l = DecoderLiveness::new(t0, Duration::from_secs(30));
        assert_eq!(l.verdict(t0 + Duration::from_secs(29), false), DecoderVerdict::Alive);
        l.progress(t0 + Duration::from_secs(29)); // paused / MixBus full is not a stall
        assert_eq!(l.verdict(t0 + Duration::from_secs(58), false), DecoderVerdict::Alive);
        assert_eq!(
            l.verdict(t0 + Duration::from_secs(59), false),
            DecoderVerdict::Stalled(Duration::from_secs(30))
        );
        let mut q = DecoderLiveness::new(t0, Duration::MAX);
        assert_eq!(q.verdict(t0 + Duration::from_secs(5), true), DecoderVerdict::Alive);
        assert_eq!(
            q.verdict(t0 + Duration::from_secs(5) + DECODER_QUIT_GRACE, true),
            DecoderVerdict::IgnoredQuit
        );
    }

    /// `quack-video-player --audio-only` that ignores `quit` and SIGTERM (the live wedge: a
    /// helper kept alive in `CLOSE-WAIT` hours after EOF) must still be killed and reaped on the
    /// EOF, stop, and PCM-stall paths.
    #[test]
    fn native_audio_reaps_helper_that_ignores_quit_and_sigterm() {
        use std::os::unix::fs::PermissionsExt;

        fn pid_alive(pid: libc::pid_t) -> bool {
            // A zombie still answers signal 0: only a reaped child returns ESRCH.
            unsafe { libc::kill(pid, 0) == 0 }
        }
        fn read_pid(path: &Path) -> libc::pid_t {
            std::fs::read_to_string(path).unwrap().trim().parse().unwrap()
        }
        let dir = tempfile::tempdir().unwrap();
        let pcm_path = dir.path().join("pcm.raw");
        std::fs::write(&pcm_path, 8_000i16.to_le_bytes().repeat(2_048)).unwrap(); // 4,096 bytes
        let write_bin = |name: &str, pid_file: &Path, after_load: &str| -> PathBuf {
            let bin = dir.path().join(name);
            std::fs::write(
                &bin,
                format!(
                    "#!/bin/sh\ntrap '' TERM\necho $$ > '{}'\nIFS= read -r _\ncat '{}' >&3\n{after_load}\nexec sleep 30\n",
                    pid_file.display(),
                    pcm_path.display(),
                ),
            )
            .unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            bin
        };
        let request = |epoch: u64| LocalPlayRequest {
            url: "https://audio.example/wedge.m4a".into(),
            user_agent: None,
            start_pos_secs: 0,
            loudness_gain_milli: 1000,
            local_playback_epoch: epoch,
            local_ogg_path: None,
        };

        // A: `eos`, then `quit` is ignored and the PCM pipe stays open -> Eof + reaped helper.
        let pid_a = dir.path().join("a.pid");
        let bin_a = write_bin(
            "eos-ignores-quit.sh",
            &pid_a,
            "printf '@yt {\"event\":\"eos\",\"pcm_bytes\":4096}\\n'\nwhile IFS= read -r line; do [ \"$line\" = quit ] && break; done",
        );
        let player = Player::headless(48_000);
        player.set_silent_tap(true, 48_000 * 2);
        let native = NativeAudioPlayer::with_allow_loopback(player.clone(), true).with_bin_override(bin_a);
        let (ev_tx, ev_rx) = mpsc::channel::<LocalPlaybackEvent>();
        native.set_event_callback(Arc::new(move |ev| {
            let _ = ev_tx.send(ev);
        }));
        native.play_request(&request(21)).expect("fake helper must start");
        let pid = read_pid(&pid_a);
        let deadline = Instant::now() + Duration::from_secs(8);
        let got = loop {
            let _ = player.render_frames(960, 1);
            if let Ok(ev) = ev_rx.try_recv() {
                break Some(ev);
            }
            if Instant::now() >= deadline {
                break None;
            }
            thread::sleep(Duration::from_millis(10));
        };
        assert!(
            matches!(got, Some(LocalPlaybackEvent::Eof { local_playback_epoch: 21 })),
            "EOF must be delivered although the helper ignored quit, got {got:?}"
        );
        assert!(!pid_alive(pid), "helper {pid} must be killed and reaped after EOF");

        // B: stop() with a helper ignoring quit + SIGTERM returns promptly and reaps it.
        let pid_b = dir.path().join("b.pid");
        let bin_b = write_bin("hold-ignores-term.sh", &pid_b, ":");
        let native_b = Arc::new(
            NativeAudioPlayer::with_allow_loopback(player.clone(), true).with_bin_override(bin_b),
        );
        native_b.play_request(&request(22)).expect("fake helper must start");
        let pid = read_pid(&pid_b);
        let (done_tx, done_rx) = mpsc::channel();
        let stopper = Arc::clone(&native_b);
        thread::spawn(move || {
            stopper.stop();
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("stop() must not hang on a helper that ignores SIGTERM");
        assert!(!pid_alive(pid), "helper {pid} must be killed and reaped on stop");

        // C: a playing helper that stops producing PCM is killed, reaped, and reported.
        let pid_c = dir.path().join("c.pid");
        let bin_c = write_bin("silent-stall.sh", &pid_c, "while IFS= read -r _; do :; done");
        let native_c = NativeAudioPlayer::with_allow_loopback(player.clone(), true)
            .with_bin_override(bin_c)
            .with_pcm_stall_timeout(Duration::from_millis(300));
        let (ev_tx, ev_rx) = mpsc::channel::<LocalPlaybackEvent>();
        native_c.set_event_callback(Arc::new(move |ev| {
            let _ = ev_tx.send(ev);
        }));
        native_c.play_request(&request(23)).expect("fake helper must start");
        let pid = read_pid(&pid_c);
        match ev_rx.recv_timeout(Duration::from_secs(4)) {
            Ok(LocalPlaybackEvent::Error { local_playback_epoch: 23, reason }) => {
                assert!(reason.contains("stalled"), "{reason}");
            }
            other => panic!("expected stall Error for epoch 23, got {other:?}"),
        }
        assert!(!pid_alive(pid), "stalled helper {pid} must be killed and reaped");
    }

    #[test]
    fn native_audio_libmpv_midstream_error_scrubs_reason_and_stop_suppresses_eof() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let pcm_path = dir.path().join("pcm.raw");
        let pcm_bytes = 8_000i16.to_le_bytes().repeat(2_048); // 4,096 bytes
        std::fs::write(&pcm_path, &pcm_bytes).unwrap();

        // Part A: mid-stream @yt error with private IP/token URL emits scrubbed Error event.
        let err_bin = dir.path().join("fake-err-worker.sh");
        std::fs::write(
            &err_bin,
            format!(
                "#!/bin/sh\n\
                 IFS= read -r _\n\
                 cat '{}' >&3\n\
                 sleep 0.05\n\
                 printf '@yt {{\"event\":\"error\",\"message\":\"HTTP 403 https://cdn.example/a?ip=192.0.2.77&sig=canary_sig\"}}\\n'\n\
                 while IFS= read -r line; do\n\
                   [ \"$line\" = \"quit\" ] && exit 0\n\
                 done\n",
                pcm_path.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&err_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let player = Player::headless(48_000);
        player.set_silent_tap(true, 48_000 * 2);
        let native = Arc::new(
            NativeAudioPlayer::with_allow_loopback(player.clone(), true)
                .with_bin_override(err_bin),
        );
        let (ev_tx, ev_rx) = mpsc::channel::<LocalPlaybackEvent>();
        native.set_event_callback(Arc::new(move |ev| {
            let _ = ev_tx.send(ev);
        }));

        native
            .play_request(&LocalPlayRequest {
                url: "https://audio.example/mid-err.m4a".into(),
                user_agent: None,
                start_pos_secs: 0,
                loudness_gain_milli: 1000,
                local_playback_epoch: 11,
                local_ogg_path: None,
            })
            .expect("initial PCM should start playback");

        match ev_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("mid-stream error must fire LocalPlaybackEvent::Error")
        {
            LocalPlaybackEvent::Error {
                local_playback_epoch,
                reason,
            } => {
                assert_eq!(local_playback_epoch, 11);
                assert!(reason.contains("403"), "error status should remain: {reason}");
                assert!(
                    !reason.contains("192.0.2.77") && !reason.contains("canary_sig"),
                    "error reason must scrub URLs and IPs: {reason}"
                );
            }
            other => panic!("expected Error event, got {other:?}"),
        }

        // Part B: explicit stop() suppresses any Eof/Error callback cleanly.
        let hold_bin = dir.path().join("fake-hold-worker.sh");
        std::fs::write(
            &hold_bin,
            format!(
                "#!/bin/sh\n\
                 IFS= read -r _\n\
                 cat '{}' >&3\n\
                 while IFS= read -r line; do\n\
                   [ \"$line\" = \"quit\" ] && exit 0\n\
                 done\n",
                pcm_path.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&hold_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let native_hold = Arc::new(
            NativeAudioPlayer::with_allow_loopback(player, true).with_bin_override(hold_bin),
        );
        let (hold_tx, hold_rx) = mpsc::channel::<LocalPlaybackEvent>();
        native_hold.set_event_callback(Arc::new(move |ev| {
            let _ = hold_tx.send(ev);
        }));
        native_hold
            .play_request(&LocalPlayRequest {
                url: "https://audio.example/hold.m4a".into(),
                user_agent: None,
                start_pos_secs: 0,
                loudness_gain_milli: 1000,
                local_playback_epoch: 12,
                local_ogg_path: None,
            })
            .expect("hold worker should start");
        native_hold.stop();
        assert!(!native_hold.is_active());
        assert!(
            hold_rx.recv_timeout(Duration::from_millis(150)).is_err(),
            "explicit stop must never fire LocalPlaybackEvent::Eof or Error"
        );
    }

    #[test]
    fn native_audio_symphonia_seek_ms_and_reentrant_eof_callback() {
        // 0.6 s mono 48 kHz WAV: first 0.3 s low amplitude (2000), second 0.3 s high (24000).
        let mut wav = Vec::new();
        {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut w = hound::WavWriter::new(std::io::Cursor::new(&mut wav), spec).unwrap();
            for i in 0..28_800 {
                let sample: i16 = if i < 14_400 { 2_000 } else { 24_000 };
                w.write_sample(sample).unwrap();
            }
            w.finalize().unwrap();
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut req = [0u8; 1024];
                let _ = s.read(&mut req);
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    wav.len()
                );
                let _ = s.write_all(hdr.as_bytes());
                let _ = s.write_all(&wav);
            }
        });

        let player = Player::headless(48_000);
        player.set_silent_tap(true, 48_000 * 4);
        let native = Arc::new(NativeAudioPlayer::with_allow_loopback(player.clone(), true));
        let (ev_tx, ev_rx) = mpsc::channel::<LocalPlaybackEvent>();
        let native_cb = Arc::clone(&native);
        native.set_event_callback(Arc::new(move |ev| {
            // Re-entrantly touching NativeAudioPlayer inside callback must never deadlock!
            let _ = native_cb.is_active();
            native_cb.stop();
            let _ = ev_tx.send(ev);
        }));

        native
            .play_request(&LocalPlayRequest {
                url: format!("http://{addr}/two-stage.wav"),
                user_agent: None,
                start_pos_secs: 0,
                loudness_gain_milli: 500,
                local_playback_epoch: 99,
                local_ogg_path: None,
            })
            .expect("WAV playback must start");

        // Seek into the high-amplitude second half (350 ms -> sample 16,800) via control_hook.
        let ctrl = native.control_hook();
        ctrl(MusicTransportAction::Seek { position_ms: 350 });

        // Wait deterministically for post-seek samples to pass MixBus prebuffer and ramp to 0.5 gain.
        let seek_ready_deadline = Instant::now() + Duration::from_secs(2);
        while player.tap_snapshot().nonzero_frames < 480 && Instant::now() < seek_ready_deadline {
            let hw = player.render_frames(480, 1);
            assert!(hw.iter().all(|&s| s == 0), "0 dB QA gate must stay silent");
            thread::sleep(Duration::from_millis(10));
        }
        player.clear_tap();
        let _ = player.render_frames(960, 1);
        let peak = player
            .tap_samples(960)
            .into_iter()
            .map(i16::saturating_abs)
            .max()
            .unwrap_or(0);
        assert!(
            (9_000..=14_000).contains(&peak),
            "post-seek 24000 WAV at 0.5 gain should peak near 12000, got {peak}"
        );

        // Drain the rest of MixBus until EOF callback fires cleanly without deadlock.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut got_eof = None;
        while Instant::now() < deadline {
            let _ = player.render_frames(1_920, 1);
            if let Ok(ev) = ev_rx.try_recv() {
                got_eof = Some(ev);
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            matches!(got_eof, Some(LocalPlaybackEvent::Eof { local_playback_epoch: 99 })),
            "expected Eof for epoch 99, got {got_eof:?}"
        );
        assert!(!native.is_active());
        let _ = srv.join();
    }
    use quack_agent::music::{AuthMethod, MusicAccount, MusicConfig};

    #[test]
    fn librespot_args_use_v08_s16_and_avahi() {
        let cfg = MusicSourceConfig {
            id: "spotify".into(),
            kind: MusicProviderKind::Spotify,
            zeroconf_port: 57621,
            ..Default::default()
        };
        let args = build_librespot_args(&cfg, "Quack Kitchen", Path::new("/tmp/cache"), None);
        assert!(args.windows(2).any(|w| w == ["--format", "S16"]));
        assert!(args.windows(2).any(|w| w == ["--zeroconf-backend", "avahi"]));
        assert!(args.windows(2).any(|w| w == ["--zeroconf-port", "57621"]));
    }

    #[test]
    fn librespot_events_update_music_service_and_match_user() {
        let dir = std::env::temp_dir().join(format!(
            "quack-music-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let svc = MusicService::from_config(&MusicConfig::default(), &dir).unwrap();
        svc.accounts()
            .upsert_and_activate(MusicAccount {
                account_id: "u1".into(),
                provider_id: "spotify".into(),
                provider_kind: MusicProviderKind::Spotify,
                display_name: "Alice".into(),
                handle: Some("alice_connect".into()),
                auth_method: AuthMethod::SameWifiZeroLogin,
                active: false,
                linked_at_epoch: 1,
                access_token: None,
                refresh_token: None,
                expires_at_epoch: None,
            })
            .unwrap();

        let last_user = Mutex::new(None);
        apply_librespot_event(
            &svc,
            "spotify",
            &LibrespotEvent {
                event: "session_connected".into(),
                user_name: Some("alice_connect".into()),
                name: None,
                artists: None,
                album: None,
                covers: None,
                duration_ms: None,
                position_ms: None,
            },
            &last_user,
        );
        apply_librespot_event(
            &svc,
            "spotify",
            &LibrespotEvent {
                event: "playing".into(),
                user_name: None,
                name: Some("Starlight".into()),
                artists: Some("Muse".into()),
                album: Some("Black Holes".into()),
                covers: Some("https://img.example/cover.jpg".into()),
                duration_ms: Some(240_000),
                position_ms: Some(12_500),
            },
            &last_user,
        );

        let np = svc.now_playing();
        assert!(np.playing);
        assert_eq!(np.source_label, "Spotify");
        assert_eq!(np.title, "Starlight");
        assert_eq!(np.artist, "Muse");
        assert_eq!(np.active_account_name.as_deref(), Some("Alice"));
        assert_eq!(np.clock_confidence, ClockConfidence::Exact);
    }

    #[test]
    fn paused_receiver_keeps_paused_on_track_change_and_cannot_stop_another_provider() {
        let state_dir = tempfile::tempdir().unwrap();
        let service = MusicService::from_config(&MusicConfig::default(), state_dir.path()).unwrap();
        let user = Mutex::new(None);
        let update = |event: &str, name: Option<&str>, covers: Option<&str>| LibrespotEvent {
            event: event.into(),
            user_name: None,
            name: name.map(String::from),
            artists: None,
            album: None,
            covers: covers.map(String::from),
            position_ms: None,
            duration_ms: None,
        };
        apply_librespot_event(
            &service,
            "spotify",
            &update("playing", Some("First"), Some("https://example.com/a.png")),
            &user,
        );
        apply_librespot_event(&service, "spotify", &update("paused", None, None), &user);
        apply_librespot_event(
            &service,
            "spotify",
            &update("track_changed", Some("Second"), None),
            &user,
        );
        let now = service.now_playing();
        assert!(now.paused);
        assert_eq!(now.title, "Second");
        assert!(now.cover_url.is_none());

        service.ingest_receiver_state(
            "radio",
            MusicProviderKind::HttpPlugin,
            "Radio",
            "Hour",
            "",
            None,
            None,
            true,
            0,
            None,
            0,
            ClockConfidence::Unsynced,
            None,
        );
        apply_librespot_event(
            &service,
            "spotify",
            &update("session_disconnected", None, None),
            &user,
        );
        assert!(service.now_playing().playing);
        assert_eq!(
            service.now_playing().active_provider_id.as_deref(),
            Some("radio")
        );
    }

    #[test]
    fn music_link_server_validates_state_and_returns_code() {
        let srv = MusicLinkServer::start(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            0,
            "state-xyz".into(),
        )
        .unwrap();
        let addr = srv
            .callback_url
            .strip_prefix("http://")
            .unwrap()
            .strip_suffix("/music/callback")
            .unwrap()
            .to_string();

        // Wrong state -> 400 and ignored.
        let mut s1 = TcpStream::connect(&addr).unwrap();
        s1.write_all(b"GET /music/callback?code=abc&state=wrong HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut resp1 = String::new();
        s1.read_to_string(&mut resp1).unwrap();
        assert!(resp1.contains("400 Bad Request"));
        assert!(srv.try_recv().is_none());

        // Matching state -> 200 and delivers code.
        let mut s2 = TcpStream::connect(&addr).unwrap();
        s2.write_all(
            b"GET /music/callback?code=auth123&state=state-xyz HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .unwrap();
        let mut resp2 = String::new();
        s2.read_to_string(&mut resp2).unwrap();
        assert!(resp2.contains("200 OK"));
        let payload = srv.events.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(payload.code, "auth123");
        assert_eq!(payload.state, "state-xyz");

        // Percent-encoded code & state are decoded before validation (fresh server since s2 completed).
        let enc_srv = MusicLinkServer::start(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            0,
            "state-xyz".into(),
        )
        .unwrap();
        let enc_addr = enc_srv
            .callback_url
            .strip_prefix("http://")
            .unwrap()
            .strip_suffix("/music/callback")
            .unwrap()
            .to_string();
        let mut s3 = TcpStream::connect(&enc_addr).unwrap();
        s3.write_all(
            b"GET /music/callback?code=auth%2F456&state=state%2Dxyz HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .unwrap();
        let mut resp3 = String::new();
        s3.read_to_string(&mut resp3).unwrap();
        assert!(resp3.contains("200 OK"));
        let payload3 = enc_srv.events.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(payload3.code, "auth/456");
        assert_eq!(payload3.state, "state-xyz");

        // Empty expected_state must never validate.
        let empty_srv =
            MusicLinkServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), 0, String::new()).unwrap();
        let empty_addr = empty_srv
            .callback_url
            .strip_prefix("http://")
            .unwrap()
            .strip_suffix("/music/callback")
            .unwrap()
            .to_string();
        let mut s4 = TcpStream::connect(&empty_addr).unwrap();
        s4.write_all(b"GET /music/callback?code=abc&state= HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut resp4 = String::new();
        s4.read_to_string(&mut resp4).unwrap();
        assert!(resp4.contains("400 Bad Request"));
        assert!(empty_srv.try_recv().is_none());
    }

    #[test]
    fn onevent_helper_delivers_json_over_unix_socket() {
        if !Path::new("/usr/bin/python3").is_file() {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "quack-spotify-onevent-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("music-spotify.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let script = write_librespot_onevent_script(&dir).expect("helper script written");
        let status = Command::new(&script)
            .env("QUACK_SPOTIFY_SOCK", &sock_path)
            .env("PLAYER_EVENT", "track_changed")
            .env("NAME", "Get Lucky")
            .env("ARTISTS", "Daft Punk\nPharrell Williams")
            .env("ALBUM", "Random Access Memories")
            .env("COVERS", "https://img.example/a.jpg\nhttps://img.example/b.jpg")
            .env("DURATION_MS", "248000")
            .env("POSITION_MS", "1200")
            .status()
            .unwrap();
        assert!(status.success());
        let (mut stream, _) = listener.accept().unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        let ev: LibrespotEvent = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(ev.event, "track_changed");
        assert_eq!(ev.name.as_deref(), Some("Get Lucky"));
        assert_eq!(ev.artists.as_deref(), Some("Daft Punk, Pharrell Williams"));
        assert_eq!(ev.duration_ms, Some(248_000));
        assert_eq!(ev.position_ms, Some(1_200));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spotify_pcm_audible_silences_when_provider_cleared_or_paused() {
        let mut np = NowPlayingState {
            active_provider_id: Some("spotify_connect".to_string()),
            playing: true,
            ..NowPlayingState::default()
        };
        assert!(spotify_pcm_audible(&np, "spotify_connect"));

        np.playing = false;
        np.paused = true;
        assert!(!spotify_pcm_audible(&np, "spotify_connect"));

        // stop_local() / media.stop clears active_provider_id to None: PCM MUST silence cleanly.
        np.active_provider_id = None;
        np.playing = true;
        np.paused = false;
        assert!(!spotify_pcm_audible(&np, "spotify_connect"));

        // Different active provider also silences this pipe stream.
        np.active_provider_id = Some("other_spotify".to_string());
        np.playing = false;
        assert!(!spotify_pcm_audible(&np, "spotify_connect"));
    }

    #[test]
    fn native_audio_url_validation_blocks_ssrf_schemes_and_ipv6_loopback() {
        assert!(validate_audio_stream_url("file:///etc/passwd", true).is_err());
        let link_local_ip = [169, 254, 169, 254]
            .into_iter()
            .map(|o| o.to_string())
            .collect::<Vec<_>>()
            .join(".");
        assert!(validate_audio_stream_url(&format!("http://{link_local_ip}/latest/meta-data"), true).is_err());
        assert!(validate_audio_stream_url("http://[::1]/audio.ogg", false).is_err());
        assert!(validate_audio_stream_url("http://[::ffff:127.0.0.1]/audio.ogg", false).is_err());
        assert!(validate_audio_stream_url("http://[::]/audio.ogg", true).is_err());
        assert!(validate_audio_stream_url("https://user:pass@audio.example/track.ogg", false).is_err());
        assert!(validate_audio_stream_url("https://audio.example/stream.ogg", false).is_ok());
    }

    #[cfg(feature = "qa")]
    #[test]
    fn native_audio_player_streams_wav_on_media_rail_under_0db_tap_and_pauses_instantly() {
        // Build a small 0.5 s 48 kHz mono WAV tone in memory.
        let mut wav = Vec::new();
        {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut w = hound::WavWriter::new(std::io::Cursor::new(&mut wav), spec).unwrap();
            for i in 0..24_000 {
                let s = ((i as f32 * 440.0 * 2.0 * std::f32::consts::PI / 48_000.0).sin() * 8_000.0)
                    as i16;
                w.write_sample(s).unwrap();
            }
            w.finalize().unwrap();
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut req = [0u8; 1024];
                let _ = s.read(&mut req);
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    wav.len()
                );
                let _ = s.write_all(hdr.as_bytes());
                let _ = s.write_all(&wav);
            }
        });

        let player = Player::headless(48_000);
        player.set_silent_tap(true, 48_000 * 2);
        let native = Arc::new(NativeAudioPlayer::with_allow_loopback(player.clone(), true));
        native.play_url(&format!("http://{addr}/tone.wav")).unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while player.tap_snapshot().nonzero_frames < 1_000 && std::time::Instant::now() < deadline
        {
            let hw = player.render_frames(960, 1);
            assert!(hw.iter().all(|&x| x == 0), "0 dB QA gate must stay silent");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            player.tap_snapshot().nonzero_frames >= 1_000,
            "AudioTap should observe NativeAudioPlayer PCM on Media rail"
        );

        let hook = native.control_hook();
        hook(MusicTransportAction::Pause);
        // After instant local pause, rendering several periods decays to zero without closing stream.
        for _ in 0..5 {
            player.render_frames(960, 1);
        }
        player.clear_tap();
        let _ = player.render_frames(960, 1);
        assert_eq!(player.tap_snapshot().nonzero_frames, 0, "pause must mute stream synchronously");

        hook(MusicTransportAction::Stop);
        let _ = srv.join();
    }

    #[test]
    fn native_audio_player_fails_on_http_404_and_empty_stream_without_dropping_prior_playback() {
        use std::io::BufRead;

        let mut wav_tone = Vec::new();
        {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut w = hound::WavWriter::new(std::io::Cursor::new(&mut wav_tone), spec).unwrap();
            for i in 0..144_000 {
                let s = ((i as f32 * 440.0 * 2.0 * std::f32::consts::PI / 48_000.0).sin() * 8_000.0)
                    as i16;
                w.write_sample(s).unwrap();
            }
            w.finalize().unwrap();
        }
        let mut wav_empty = Vec::new();
        {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let w = hound::WavWriter::new(std::io::Cursor::new(&mut wav_empty), spec).unwrap();
            w.finalize().unwrap();
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_done = Arc::new(AtomicBool::new(false));
        let srv_done_t = Arc::clone(&srv_done);
        let (hung_release_tx, hung_release_rx) = mpsc::sync_channel::<()>(1);
        let srv = thread::spawn(move || {
            while !srv_done_t.load(Ordering::Acquire) {
                let Ok((mut s, _)) = listener.accept() else {
                    break;
                };
                if srv_done_t.load(Ordering::Acquire) {
                    break;
                }
                let mut reader = io::BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                let _ = reader.read_line(&mut req_line);
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    if line.trim().is_empty() {
                        break;
                    }
                    line.clear();
                }
                if req_line.contains("/track1.wav") {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        wav_tone.len()
                    );
                    let _ = s.write_all(hdr.as_bytes());
                    let _ = s.write_all(&wav_tone);
                } else if req_line.contains("/empty.wav") {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        wav_empty.len()
                    );
                    let _ = s.write_all(hdr.as_bytes());
                    let _ = s.write_all(&wav_empty);
                } else if req_line.contains("/hung.wav") {
                    let _ = hung_release_rx.recv_timeout(Duration::from_secs(2));
                    let _ = s.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                } else {
                    let _ = s.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            }
        });

        let player = Player::headless(48_000);
        player.set_silent_tap(true, 48_000 * 4);
        let native = Arc::new(NativeAudioPlayer::with_startup_timeout(
            player.clone(),
            true,
            Duration::from_millis(120),
        ));

        native
            .play_url(&format!("http://{addr}/track1.wav"))
            .expect("valid track1.wav must start");
        assert!(native.is_active());
        player.clear_tap();
        let _ = player.render_frames(960, 1);
        assert!(
            player.tap_snapshot().nonzero_frames > 0,
            "initial native track must have pushed PCM before play_url returned Ok"
        );

        let err_404 = native
            .play_url(&format!("http://{addr}/missing.wav"))
            .expect_err("HTTP 404 wav must fail play_url");
        assert!(!err_404.is_empty());
        assert!(native.is_active(), "404 wav must preserve prior active track");

        let err_empty = native
            .play_url(&format!("http://{addr}/empty.wav"))
            .expect_err("zero-sample wav must fail play_url");
        assert!(!err_empty.is_empty());
        assert!(native.is_active(), "0-sample wav must preserve prior active track");

        let err_non_wav = native
            .play_url(&format!("http://{addr}/missing_stream"))
            .expect_err("non-wav HTTP 404 / missing decoder must fail play_url");
        assert!(!err_non_wav.is_empty());
        assert!(
            native.is_active(),
            "failed subprocess/non-wav start must preserve prior active track"
        );

        let started_wait = std::time::Instant::now();
        let err_timeout = native
            .play_url(&format!("http://{addr}/hung.wav"))
            .expect_err("stalled HTTP stream must time out startup");
        assert!(!err_timeout.is_empty());
        assert!(
            started_wait.elapsed() < Duration::from_millis(500),
            "startup timeout should return promptly without waiting for stalled socket: {:?}",
            started_wait.elapsed()
        );
        assert!(
            native.is_active(),
            "timed-out play_url must preserve prior active track"
        );
        let _ = hung_release_tx.send(());

        player.clear_tap();
        let _ = player.render_frames(960, 1);
        assert!(
            player.tap_snapshot().nonzero_frames > 0,
            "prior native track must continue outputting audio after failed starts"
        );

        native.stop();
        assert!(!native.is_active());
        srv_done.store(true, Ordering::Release);
        let _ = TcpStream::connect(addr);
        let _ = srv.join();
    }

    #[test]
    fn native_audio_player_timeout_after_first_push_emits_zero_pcm() {
        use std::io::BufRead;
        let mut wav_tone = Vec::new();
        {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut w = hound::WavWriter::new(std::io::Cursor::new(&mut wav_tone), spec).unwrap();
            for i in 0..48_000 {
                let s = ((i as f32 * 440.0 * 2.0 * std::f32::consts::PI / 48_000.0).sin() * 8_000.0)
                    as i16;
                w.write_sample(s).unwrap();
            }
            w.finalize().unwrap();
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_done = Arc::new(AtomicBool::new(false));
        let srv_done_t = Arc::clone(&srv_done);
        let srv = thread::spawn(move || {
            while !srv_done_t.load(Ordering::Acquire) {
                let Ok((mut s, _)) = listener.accept() else {
                    break;
                };
                if srv_done_t.load(Ordering::Acquire) {
                    break;
                }
                let mut reader = io::BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                let _ = reader.read_line(&mut req_line);
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    if line.trim().is_empty() {
                        break;
                    }
                    line.clear();
                }
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    wav_tone.len()
                );
                let _ = s.write_all(hdr.as_bytes());
                let _ = s.write_all(&wav_tone);
            }
        });

        let player = Player::headless(48_000);
        player.set_silent_tap(true, 48_000 * 4);
        let native = Arc::new(NativeAudioPlayer::with_startup_timeout(
            player.clone(),
            true,
            Duration::from_millis(60),
        ));

        let (hook_entered_tx, hook_entered_rx) = mpsc::sync_channel::<()>(1);
        let (hook_release_tx, hook_release_rx) = mpsc::sync_channel::<()>(1);
        native.set_before_startup_ack_hook(move || {
            let _ = hook_entered_tx.send(());
            let _ = hook_release_rx.recv();
        });

        let native_t = Arc::clone(&native);
        let url = format!("http://{addr}/track1.wav");
        let url_t = url.clone();
        let play_handle = thread::spawn(move || native_t.play_url(&url_t));

        hook_entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker must pause at startup ack hook after decoding first chunk");
        player.clear_tap();
        let _ = player.render_frames(960, 1);
        assert_eq!(
            player.tap_snapshot().nonzero_frames,
            0,
            "pending native startup must emit zero PCM while waiting on startup ack"
        );

        let err = play_handle
            .join()
            .unwrap()
            .expect_err("delayed startup ack past startup_timeout must fail play_url");
        assert!(err.contains("timed out"), "unexpected error: {err}");
        assert!(!native.is_active());

        player.clear_tap();
        let _ = player.render_frames(960, 1);
        assert_eq!(
            player.tap_snapshot().nonzero_frames,
            0,
            "timed-out play_url must emit zero PCM immediately after timeout"
        );

        let _ = hook_release_tx.send(());
        thread::sleep(Duration::from_millis(50));
        player.clear_tap();
        let _ = player.render_frames(2_400, 1);
        assert_eq!(
            player.tap_snapshot().nonzero_frames,
            0,
            "released post-timeout worker must never open a MixBus stream or emit PCM"
        );
        assert!(!native.is_active());

        // Negative control: normal startup without hook DOES open MixBus and emit nonzero PCM.
        native
            .play_url(&url)
            .expect("normal startup without hook delay must succeed");
        assert!(native.is_active());
        player.clear_tap();
        let _ = player.render_frames(960, 1);
        assert!(
            player.tap_snapshot().nonzero_frames > 0,
            "negative control: accepted native playback must produce nonzero PCM"
        );

        native.stop();
        srv_done.store(true, Ordering::Release);
        let _ = TcpStream::connect(addr);
        let _ = srv.join();
    }

    #[test]
    fn native_audio_player_stop_after_short_wav_eof_aborts_queued_pcm() {
        use std::io::BufRead;
        let mut wav_short = Vec::new();
        {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut w = hound::WavWriter::new(std::io::Cursor::new(&mut wav_short), spec).unwrap();
            // 200 ms (< NATIVE_AUDIO_PREBUFFER_FRAMES = 12,000), so worker hits EOF before render.
            for i in 0..9_600 {
                let s = ((i as f32 * 440.0 * 2.0 * std::f32::consts::PI / 48_000.0).sin() * 8_000.0)
                    as i16;
                w.write_sample(s).unwrap();
            }
            w.finalize().unwrap();
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_done = Arc::new(AtomicBool::new(false));
        let srv_done_t = Arc::clone(&srv_done);
        let srv = thread::spawn(move || {
            while !srv_done_t.load(Ordering::Acquire) {
                let Ok((mut s, _)) = listener.accept() else {
                    break;
                };
                if srv_done_t.load(Ordering::Acquire) {
                    break;
                }
                let mut reader = io::BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                let _ = reader.read_line(&mut req_line);
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    if line.trim().is_empty() {
                        break;
                    }
                    line.clear();
                }
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    wav_short.len()
                );
                let _ = s.write_all(hdr.as_bytes());
                let _ = s.write_all(&wav_short);
            }
        });

        let player = Player::headless(48_000);
        player.set_silent_tap(true, 48_000 * 4);
        let native = Arc::new(NativeAudioPlayer::with_allow_loopback(player.clone(), true));
        let url = format!("http://{addr}/short.wav");

        native.play_url(&url).expect("short WAV must start");
        // Wait deterministically until the short-WAV worker exits on EOF before any MixBus render.
        let eof_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !native
            .active
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|s| s.stop.load(Ordering::Acquire))
        {
            assert!(
                std::time::Instant::now() < eof_deadline,
                "timed out waiting for short-WAV worker EOF"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            native.is_active(),
            "post-EOF stream with queued PCM in MixBus must still report active"
        );
        native.stop();
        assert!(!native.is_active());
        player.clear_tap();
        let _ = player.render_frames(12_000, 1);
        assert_eq!(
            player.tap_snapshot().nonzero_frames,
            0,
            "Stop after worker EOF must abort queued mixer PCM with zero rendered frames"
        );

        // Negative control: without Stop, post-EOF queued PCM renders normally.
        native.play_url(&url).expect("short WAV must start again");
        let eof_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !native
            .active
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|s| s.stop.load(Ordering::Acquire))
        {
            assert!(
                std::time::Instant::now() < eof_deadline,
                "timed out waiting for short-WAV worker EOF (negative control)"
            );
            thread::sleep(Duration::from_millis(5));
        }
        player.clear_tap();
        let _ = player.render_frames(960, 1);
        assert!(
            player.tap_snapshot().nonzero_frames > 0,
            "negative control: without Stop, post-EOF queued PCM renders"
        );
        native.stop();

        srv_done.store(true, Ordering::Release);
        let _ = TcpStream::connect(addr);
        let _ = srv.join();
    }

    #[test]
    fn native_audio_pinned_local_ogg_plays_locally_rejects_symlinks_and_escapes_without_video_player() {
        #[cfg(unix)]
        use std::os::unix::fs::{PermissionsExt, symlink};

        let workspace_dir = tempfile::tempdir().unwrap();
        let pinned_root = workspace_dir.path().join("pinned");
        let outside_dir = workspace_dir.path().join("outside");
        std::fs::create_dir_all(&pinned_root).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();

        let fixture_ogg = Path::new(env!("CARGO_MANIFEST_DIR")).join("../audio/fixtures/clip-tone.ogg");
        let pinned_ogg = pinned_root.join("lullaby.ogg");
        let outside_ogg = outside_dir.join("escape.ogg");
        std::fs::copy(&fixture_ogg, &pinned_ogg).unwrap();
        std::fs::copy(&fixture_ogg, &outside_ogg).unwrap();

        let trap_marker = workspace_dir.path().join("video-player-launched.marker");
        let trap_bin = workspace_dir.path().join("trap-quack-video-player.sh");
        std::fs::write(
            &trap_bin,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", trap_marker.display()),
        )
        .unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&trap_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let player = Player::headless(48_000);
        player.set_silent_tap(true, 48_000 * 4);

        // 1. Fail closed when `pinned_root` is unconfigured (`None`).
        let unconfigured = NativeAudioPlayer::with_allow_loopback(player.clone(), false)
            .with_bin_override(trap_bin.clone());
        let err_unconfigured = unconfigured
            .play_request(&LocalPlayRequest {
                url: String::new(),
                user_agent: None,
                start_pos_secs: 0,
                loudness_gain_milli: 1000,
                local_playback_epoch: 1,
                local_ogg_path: Some(pinned_ogg.clone()),
            })
            .expect_err("unconfigured pinned_root must fail closed");
        assert!(err_unconfigured.contains("pinned audio root"));
        assert!(!trap_marker.exists(), "quack-video-player must never be invoked");

        // 2. Configured `pinned_root` rejects symlinks, outside paths, traversal, and directories.
        let native = Arc::new(
            NativeAudioPlayer::with_allow_loopback(player.clone(), false)
                .with_bin_override(trap_bin)
                .with_pinned_root(pinned_root.clone()),
        );
        #[cfg(unix)]
        {
            let sym_inside = pinned_root.join("sym-inside.ogg");
            symlink(&pinned_ogg, &sym_inside).unwrap();
            assert!(
                native
                    .play_request(&LocalPlayRequest {
                        url: String::new(),
                        user_agent: None,
                        start_pos_secs: 0,
                        loudness_gain_milli: 1000,
                        local_playback_epoch: 2,
                        local_ogg_path: Some(sym_inside),
                    })
                    .is_err(),
                "O_NOFOLLOW must reject symlinks inside pinned_root"
            );

            let sym_escape = pinned_root.join("sym-escape.ogg");
            symlink(&outside_ogg, &sym_escape).unwrap();
            assert!(
                native
                    .play_request(&LocalPlayRequest {
                        url: String::new(),
                        user_agent: None,
                        start_pos_secs: 0,
                        loudness_gain_milli: 1000,
                        local_playback_epoch: 3,
                        local_ogg_path: Some(sym_escape),
                    })
                    .is_err(),
                "O_NOFOLLOW must reject escaping symlinks"
            );
        }
        assert!(
            native
                .play_request(&LocalPlayRequest {
                    url: String::new(),
                    user_agent: None,
                    start_pos_secs: 0,
                    loudness_gain_milli: 1000,
                    local_playback_epoch: 4,
                    local_ogg_path: Some(outside_ogg),
                })
                .is_err(),
            "regular file outside pinned_root must be rejected"
        );
        assert!(
            native
                .play_request(&LocalPlayRequest {
                    url: String::new(),
                    user_agent: None,
                    start_pos_secs: 0,
                    loudness_gain_milli: 1000,
                    local_playback_epoch: 5,
                    local_ogg_path: Some(pinned_root.join("../outside/escape.ogg")),
                })
                .is_err(),
            "dotdot traversal outside pinned_root must be rejected"
        );
        assert!(
            native
                .play_request(&LocalPlayRequest {
                    url: String::new(),
                    user_agent: None,
                    start_pos_secs: 0,
                    loudness_gain_milli: 1000,
                    local_playback_epoch: 6,
                    local_ogg_path: Some(pinned_root.clone()),
                })
                .is_err(),
            "directory path must be rejected"
        );

        // 3. Verified regular `.ogg` under `pinned_root` plays strictly via local Symphonia path
        //    with full gain, pause, tail-preserving EOF, and zero `quack-video-player` launches.
        let (ev_tx, ev_rx) = mpsc::channel::<LocalPlaybackEvent>();
        native.set_event_callback(Arc::new(move |ev| {
            let _ = ev_tx.send(ev);
        }));
        native
            .play_request(&LocalPlayRequest {
                url: String::new(),
                user_agent: None,
                start_pos_secs: 0,
                loudness_gain_milli: 750,
                local_playback_epoch: 42,
                local_ogg_path: Some(pinned_ogg),
            })
            .expect("verified local pinned .ogg must play via Symphonia");

        let ready_deadline = Instant::now() + Duration::from_secs(2);
        while player.tap_snapshot().nonzero_frames < 480 && Instant::now() < ready_deadline {
            let hw = player.render_frames(480, 1);
            assert!(hw.iter().all(|&s| s == 0), "0 dB QA gate must stay silent");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            player.tap_snapshot().nonzero_frames >= 480,
            "pinned .ogg must produce nonzero Symphonia PCM on Media rail"
        );

        let eof_deadline = Instant::now() + Duration::from_secs(3);
        let mut got_eof = None;
        while Instant::now() < eof_deadline {
            let _ = player.render_frames(960, 1);
            if let Ok(ev) = ev_rx.try_recv() {
                got_eof = Some(ev);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            matches!(got_eof, Some(LocalPlaybackEvent::Eof { local_playback_epoch: 42 })),
            "expected tail-preserving Eof for epoch 42, got {got_eof:?}"
        );
        assert!(
            !trap_marker.exists(),
            "pinned .ogg playback must NEVER spawn quack-video-player"
        );
    }

    #[test]
    fn spotify_connect_kids_mode_blocker_drops_events_and_pcm_with_zero_audio_leak() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let svc = Arc::new(MusicService::from_config(&MusicConfig::default(), dir.path()).unwrap());
        let last_user = Mutex::new(None);
        let playing_ev = LibrespotEvent {
            event: "playing".into(),
            user_name: None,
            name: Some("Loud Track".into()),
            artists: Some("Band".into()),
            album: None,
            covers: None,
            duration_ms: Some(180_000),
            position_ms: Some(0),
        };

        // 1. Gated event ingestion suppresses playback while Kids Mode blocks external receivers.
        assert!(apply_librespot_event_gated(
            &svc,
            "spotify",
            &playing_ev,
            &last_user,
            true
        ));
        assert!(!svc.now_playing().playing);
        assert!(svc.now_playing().active_provider_id.is_none());

        // 2. Live supervisor PCM drain emits zero PCM frames while blocker returns `true`.
        let pcm_chunk = 14_000i16.to_le_bytes().repeat(1_024); // 2,048 bytes stereo S16LE
        let pcm_file = dir.path().join("spotify.pcm");
        std::fs::write(&pcm_file, &pcm_chunk).unwrap();
        let fake_librespot = dir.path().join("fake-librespot.sh");
        std::fs::write(
            &fake_librespot,
            format!(
                "#!/bin/sh\nwhile true; do cat '{}'; sleep 0.02; done\n",
                pcm_file.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&fake_librespot, std::fs::Permissions::from_mode(0o755)).unwrap();

        let player = Player::headless(48_000);
        player.set_silent_tap(true, 48_000 * 4);
        let kids_blocked = Arc::new(AtomicBool::new(true));
        let blocker_flag = Arc::clone(&kids_blocked);
        let cfg = MusicSourceConfig {
            id: "spotify".into(),
            kind: MusicProviderKind::Spotify,
            enabled: true,
            librespot_bin: fake_librespot.display().to_string(),
            ..Default::default()
        };
        let _sup = SpotifyConnectSupervisor::start_if_available(
            &cfg,
            "Quack Kids",
            dir.path(),
            player.clone(),
            Arc::clone(&svc),
            None,
            Some(Arc::new(move || blocker_flag.load(Ordering::Acquire))),
        )
        .unwrap()
        .expect("fake librespot supervisor started");

        // Even if someone forces receiver state, blocked PCM thread must emit 0 nonzero frames.
        assert!(!spotify_pcm_gate_should_play(
            &NowPlayingState {
                active_provider_id: Some("spotify".into()),
                playing: true,
                ..NowPlayingState::default()
            },
            "spotify",
            true
        ));
        for _ in 0..8 {
            let hw = player.render_frames(960, 1);
            assert!(hw.iter().all(|&s| s == 0), "0 dB QA gate must stay silent");
            thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(
            player.tap_snapshot().nonzero_frames,
            0,
            "Spotify Connect must leak zero audio frames while Kids Mode blocks external receivers"
        );

        // Negative control: unblocking Kids Mode + playing event lets Spotify PCM flow cleanly.
        kids_blocked.store(false, Ordering::Release);
        assert!(!apply_librespot_event_gated(
            &svc,
            "spotify",
            &playing_ev,
            &last_user,
            false
        ));
        let deadline = Instant::now() + Duration::from_secs(2);
        while player.tap_snapshot().nonzero_frames < 480 && Instant::now() < deadline {
            let _ = player.render_frames(960, 1);
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            player.tap_snapshot().nonzero_frames >= 480,
            "negative control: unblocked Spotify Connect should render audio frames"
        );

        // Re-enabling Kids Mode mid-stream aborts active stream immediately to zero PCM.
        kids_blocked.store(true, Ordering::Release);
        thread::sleep(Duration::from_millis(80));
        let _ = player.render_frames(960, 1);
        player.clear_tap();
        for _ in 0..4 {
            let _ = player.render_frames(960, 1);
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            player.tap_snapshot().nonzero_frames,
            0,
            "re-enabling Kids Mode mid-stream must cut Spotify Connect audio cleanly"
        );
    }
}
