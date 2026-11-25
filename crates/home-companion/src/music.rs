// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Native music receivers & frictionless LAN OAuth callback server (ADR 0016).
//!
//! - [`SpotifyConnectSupervisor`]: opt-in `librespot` v0.8.0 child supervisor (`--backend pipe`,
//!   `--format S16`, `--zeroconf-backend avahi`, `--onevent`) feeding raw 44.1 kHz S16LE stereo
//!   PCM directly into Quack's single `crates/audio::Player` mixer (continuously draining even when
//!   muted/ducked so Spotify clients never auto-skip tracks) and ingesting JSON `--onevent` lines
//!   (`USER_NAME`, `NAME`, `ARTISTS`, `ALBUM`, `COVERS`, `DURATION_MS`, `POSITION_MS`) into
//!   [`quack_agent::music::MusicService`].
//! - [`MusicLinkServer`]: ephemeral local LAN HTTP callback listener (8 KiB cap, 3 s read timeout,
//!   CSRF `state` verification) for zero-typing QR-to-URL multi-account OAuth onboarding.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use audio::{Player, StreamFormat};
use quack_agent::music::{ClockConfidence, MusicProviderKind, MusicService, MusicSourceConfig};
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
        }
        "track_changed" | "playing" | "paused" | "seeked" | "position_correction" => {
            let playing = matches!(
                ev.event.as_str(),
                "playing" | "track_changed" | "seeked" | "position_correction"
            );
            let cur = music.now_playing();
            let title = ev.name.as_deref().unwrap_or(&cur.title);
            let artist = ev.artists.as_deref().unwrap_or(&cur.artist);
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
            let _ = music.stop_local();
        }
        _ => {}
    }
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

/// Supervised `librespot` child process + PCM drain thread + Unix-socket event listener.
pub struct SpotifyConnectSupervisor {
    stop: Arc<AtomicBool>,
    child: Mutex<Option<Child>>,
    pcm_thread: Option<JoinHandle<()>>,
    event_thread: Option<JoinHandle<()>>,
    sock_path: PathBuf,
}

impl SpotifyConnectSupervisor {
    /// Start `librespot` if enabled and binary exists. Returns `Ok(None)` cleanly if disabled or
    /// `librespot` is not installed (0 MB RAM overhead).
    pub fn start_if_available(
        cfg: &MusicSourceConfig,
        default_device_name: &str,
        state_dir: &Path,
        player: Player,
        music: Arc<MusicService>,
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

        let args = build_librespot_args(cfg, device_name, &cache_dir, None);
        let mut child = match Command::new(bin)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                log::info!("Spotify Connect: '{bin}' not installed; skipping native receiver");
                return Ok(None);
            }
            Err(err) => return Err(err),
        };

        let stop = Arc::new(AtomicBool::new(false));
        let stdout = child.stdout.take();
        let stop_pcm = Arc::clone(&stop);
        let pcm_thread = stdout.map(|mut pipe| {
            thread::Builder::new()
                .name("spotify-pcm".into())
                .spawn(move || {
                    let mut buf = [0u8; 4096];
                    let mut active_stream = None;
                    while !stop_pcm.load(Ordering::Relaxed) {
                        match pipe.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                let stream = active_stream.get_or_insert_with(|| {
                                    player.open_stream(SPOTIFY_PCM)
                                });
                                // Always drain the pipe even if muted/ducked so Spotify clients
                                // never stall and auto-skip tracks.
                                let _ = stream.push(&buf[..n]);
                            }
                            Err(_) => break,
                        }
                    }
                })
                .expect("spawn spotify-pcm")
        });

        let provider_id = if cfg.id.is_empty() {
            "spotify".to_string()
        } else {
            cfg.id.clone()
        };
        let stop_ev = Arc::clone(&stop);
        let sock_clone = sock_path.clone();
        let event_thread = UnixListener::bind(&sock_path).ok().map(|listener| {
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
                                            apply_librespot_event(
                                                &music,
                                                &provider_id,
                                                &ev,
                                                &last_user,
                                            );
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
            sock_path,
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
    let mut code = None;
    let mut state = None;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            match k {
                "code" => code = Some(v.to_string()),
                "state" => state = Some(v.to_string()),
                _ => {}
            }
        }
    }
    match (code, state) {
        (Some(code), Some(state)) if !code.is_empty() && state == expected_state => {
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

#[cfg(test)]
mod tests {
    use super::*;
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
    }
}
