// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! DIAL discovery and the YouTube application resource. The bridge owns the actual web view.

use std::collections::BTreeMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};

const GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
const SSDP: SocketAddrV4 = SocketAddrV4::new(GROUP, 1900);
const TARGET: &str = "urn:dial-multiscreen-org:service:dial:1";
const SERVER: &str = "Linux/1.0 UPnP/1.1 DIAL/2.2.1 Quack/1.0";
const APP: &str = "/apps/YouTube";
const RUN: &str = "/apps/YouTube/run";
const DATA: &str = "/apps/YouTube/dial_data";
const YOUTUBE_ORIGIN: &str = "https://www.youtube.com";
const LOUNGE_TOKEN_REFRESH_INTERVAL_MS: u64 = 1_500_000;
const SSDP_ALIVE_REFRESH: Duration = Duration::from_secs(120);
const SSDP_BURST_OFFSETS: [Duration; 3] = [
    Duration::from_secs(0),
    Duration::from_secs(2),
    Duration::from_secs(5),
];
const DIAL_LOG_MIN_INTERVAL: Duration = Duration::from_secs(300);
const MAX_HEADER: usize = 8192;
const MAX_BODY: usize = 4096;
const MAX_CONNECTIONS: usize = 16;
pub const DEFAULT_DIAL_PORT: u16 = 8008;

#[derive(Clone, Debug)]
pub struct DialConfig {
    pub friendly_name: String,
    /// A persistent per-device UUID, supplied by the caller without the `uuid:` prefix.
    pub uuid: String,
    /// The IPv4 address of the interface used for discovery and LAN HTTP requests.
    /// Use loopback for HTTP-only operation.
    pub lan_ip: Ipv4Addr,
    pub port: u16,
}

pub fn device_config(friendly_name: String, port: u16, state_dir: &std::path::Path) -> io::Result<DialConfig> {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.connect(SSDP)?;
    let std::net::SocketAddr::V4(addr) = socket.local_addr()? else {
        return Err(io::Error::other("DIAL needs an IPv4 LAN interface"));
    };
    let path = state_dir.join("dial-device-id");
    let uuid = match std::fs::read_to_string(&path) {
        Ok(uuid) => uuid,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let uuid = std::fs::read_to_string("/proc/sys/kernel/random/uuid")
                .or_else(|_| generate_random_uuid_v4())?;
            std::fs::write(&path, &uuid)?;
            uuid
        }
        Err(err) => return Err(err),
    };
    Ok(DialConfig { friendly_name, uuid: uuid.trim().into(), lan_ip: *addr.ip(), port })
}

fn generate_random_uuid_v4() -> io::Result<String> {
    use std::io::Read as _;
    let mut b = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    ))
}

/// A TV app URL constructed from bounded DIAL launch parameters and our loopback callback.
#[derive(Clone, Eq, PartialEq)]
pub struct YouTubeLaunchUrl(String);

impl YouTubeLaunchUrl {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

/// Extracted query parameters from a mobile DIAL `POST /apps/YouTube` launch request.
#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct DialLaunchParams {
    pub video_id: Option<String>,
    pub pairing_code: Option<String>,
    pub position_secs: u64,
}

pub fn parse_launch_params(url: &YouTubeLaunchUrl) -> DialLaunchParams {
    let query = url.0.split_once('?').map_or("", |(_, q)| q);
    let mut out = DialLaunchParams::default();
    for field in query.split('&').filter(|f| !f.is_empty()) {
        let Some((k, v)) = field.split_once('=') else {
            continue;
        };
        let Some(k) = decode_form(k) else { continue };
        let Some(v) = decode_form(v) else { continue };
        match k.as_str() {
            "v" if !v.trim().is_empty() => out.video_id = Some(v.trim().to_string()),
            "pairingCode" if !v.trim().is_empty() => out.pairing_code = Some(v.trim().to_string()),
            "t" => {
                if let Ok(secs) = v.trim().parse::<u64>() {
                    out.position_secs = secs;
                } else if let Ok(secs_f) = v.trim().parse::<f64>()
                    && secs_f.is_finite()
                    && secs_f >= 0.0
                {
                    out.position_secs = secs_f.floor() as u64;
                }
            }
            _ => {}
        }
    }
    out
}

#[derive(Clone, Eq, PartialEq)]
pub enum DialEvent {
    LaunchYouTube {
        url: YouTubeLaunchUrl,
        seq: u64,
        expected_revs: Option<(u64, u64)>,
    },
    StopYouTube {
        seq: u64,
        expected_revs: Option<(u64, u64)>,
    },
}

pub type DialRevisionSource = Arc<dyn Fn() -> (u64, u64) + Send + Sync>;

/// The tasks run on the caller's Tokio runtime and are stopped when the handle is dropped.
pub struct DialServer {
    addr: SocketAddrV4,
    http: Vec<JoinHandle<()>>,
    ssdp: Option<JoinHandle<()>>,
    state: Arc<Mutex<AppState>>,
    #[cfg(test)]
    before_commit_if_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    on_clear_if_hook: Mutex<Option<Box<dyn FnOnce(bool) + Send>>>,
}

#[derive(Clone, Default)]
struct DialLoungeInfo {
    screen_id: Option<String>,
    lounge_token: Option<String>,
    device_id: Option<String>,
}

impl DialLoungeInfo {
    fn is_present(&self) -> bool {
        self.screen_id.is_some() || self.lounge_token.is_some() || self.device_id.is_some()
    }
}

#[derive(Default)]
struct AppState {
    launch: Option<YouTubeLaunchUrl>,
    additional_data: BTreeMap<String, String>,
    lounge_info: DialLoungeInfo,
    seq: u64,
    pending_stop_seq: Option<u64>,
    pending_stop_revs: Option<(u64, u64)>,
    pending_launch_seq: Option<u64>,
    pending_launch_revs: Option<(u64, u64)>,
    launched_at_revs: Option<(u64, u64)>,
}

struct HttpApp {
    description: String,
    authority: String,
    base: String,
    callback: String,
    events: mpsc::Sender<DialEvent>,
    state: Arc<Mutex<AppState>>,
    available: watch::Receiver<bool>,
    revisions_source: Option<DialRevisionSource>,
    http_log_times: Mutex<BTreeMap<(&'static str, &'static str), Instant>>,
}

impl DialServer {
    pub async fn start(
        config: DialConfig,
        available: watch::Receiver<bool>,
    ) -> io::Result<(Self, mpsc::Receiver<DialEvent>)> {
        Self::start_with_revisions(config, available, None).await
    }

    pub async fn start_with_revisions(
        config: DialConfig,
        available: watch::Receiver<bool>,
        revisions_source: Option<DialRevisionSource>,
    ) -> io::Result<(Self, mpsc::Receiver<DialEvent>)> {
        if !valid_uuid(&config.uuid)
            || config.lan_ip.is_unspecified()
            || config.lan_ip.is_multicast()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid DIAL address or UUID",
            ));
        }
        let listener = TcpListener::bind((config.lan_ip, config.port)).await?;
        let port = listener.local_addr()?.port();
        let addr = SocketAddrV4::new(config.lan_ip, port);
        let callback_addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        let loopback = if addr == callback_addr {
            None
        } else {
            Some(TcpListener::bind(callback_addr).await?)
        };
        let (events, rx) = mpsc::channel(16);
        let state = Arc::new(Mutex::new(AppState::default()));
        let app = Arc::new(HttpApp {
            description: description(&config),
            authority: addr.to_string(),
            base: format!("http://{addr}"),
            callback: format!("http://{callback_addr}{DATA}"),
            events,
            state: state.clone(),
            available: available.clone(),
            revisions_source,
            http_log_times: Mutex::new(BTreeMap::new()),
        });

        let ssdp = if config.lan_ip.is_loopback() {
            None
        } else {
            // On Linux, binding the multicast group scopes this listener to discovery traffic.
            let multicast = multicast_listener(config.lan_ip)?;
            let sender = UdpSocket::bind((config.lan_ip, 0)).await?;
            sender.set_multicast_ttl_v4(2)?;
            #[cfg(target_os = "linux")]
            set_udp_option(
                &sender,
                libc::IPPROTO_IP,
                libc::IP_MULTICAST_IF,
                &libc::in_addr {
                    s_addr: u32::from_ne_bytes(config.lan_ip.octets()),
                },
            )?;
            let url = format!("{}/dd.xml", app.base);
            Some(tokio::spawn(discover(multicast, sender, url, config.uuid, available)))
        };
        let mut http = vec![tokio::spawn(serve(listener, app.clone()))];
        if let Some(listener) = loopback {
            http.push(tokio::spawn(serve(listener, app)));
        }
        Ok((
            Self {
                addr,
                http,
                ssdp,
                state,
                #[cfg(test)]
                before_commit_if_hook: Mutex::new(None),
                #[cfg(test)]
                on_clear_if_hook: Mutex::new(None),
            },
            rx,
        ))
    }

    pub fn local_addr(&self) -> SocketAddrV4 {
        self.addr
    }

    fn event_matches_state(state: &AppState, event: &DialEvent) -> bool {
        match event {
            DialEvent::LaunchYouTube { url, seq, .. } => {
                state.seq == *seq && state.launch.as_ref() == Some(url)
            }
            DialEvent::StopYouTube { seq, .. } => state.seq == *seq && state.launch.is_none(),
        }
    }

    pub fn event_is_current(&self, event: &DialEvent) -> bool {
        let state = self.state.lock().unwrap();
        Self::event_matches_state(&state, event)
    }

    /// Execute `f` while holding `self.state` if and only if `event` is still current.
    pub fn run_if_event_current<R>(&self, event: &DialEvent, f: impl FnOnce() -> R) -> Option<R> {
        let state = self.state.lock().unwrap();
        if !Self::event_matches_state(&state, event) {
            return None;
        }
        Some(f())
    }

    fn consume_if_event_current_inner<R>(
        &self,
        event: &DialEvent,
        launched_at_revs: impl FnOnce(&mut R) -> Option<(u64, u64)>,
        f: impl FnOnce() -> R,
    ) -> Option<R> {
        let mut state = self.state.lock().unwrap();
        if !Self::event_matches_state(&state, event) {
            return None;
        }
        let mut out = f();
        let completed_revs = launched_at_revs(&mut out);
        match event {
            DialEvent::StopYouTube { seq, .. } if state.pending_stop_seq == Some(*seq) => {
                state.pending_stop_seq = None;
                state.pending_stop_revs = None;
            }
            DialEvent::LaunchYouTube { seq, .. } if state.pending_launch_seq == Some(*seq) => {
                state.pending_launch_seq = None;
                state.pending_launch_revs = None;
                state.launched_at_revs = completed_revs;
            }
            _ => {}
        }
        Some(out)
    }

    /// Execute `f` while holding `self.state` iff `event` is current, and consume
    /// `pending_stop_seq` or `pending_launch_seq` atomically in the same critical section.
    pub fn consume_if_event_current<R>(
        &self,
        event: &DialEvent,
        f: impl FnOnce() -> R,
    ) -> Option<R> {
        self.consume_if_event_current_inner(event, |_| None, f)
    }

    /// Consume a current `LaunchYouTube` event and record the YouTube service `stop_rev`
    /// at which that launch completed, so earlier voice stops cannot clear the finished DIAL app.
    pub fn consume_launch_at_stop_rev<R>(
        &self,
        event: &DialEvent,
        stop_rev: u64,
        f: impl FnOnce() -> R,
    ) -> Option<R> {
        self.consume_if_event_current_inner(event, |_| Some((0, stop_rev)), f)
    }

    /// Consume a current `LaunchYouTube` event and record the committed `(launch_rev, stop_rev)`
    /// atomically under `self.state` so later stops or local plays fence cleanly.
    pub fn consume_launch_at_revisions<R>(
        &self,
        event: &DialEvent,
        f: impl FnOnce() -> (R, (u64, u64)),
    ) -> Option<R> {
        self.consume_if_event_current_inner(
            event,
            |(_, revs)| Some(*revs),
            f,
        )
        .map(|(out, _)| out)
    }

    #[cfg(test)]
    pub fn state_lock_probe(&self) -> Arc<dyn Fn() -> bool + Send + Sync> {
        let state = Arc::clone(&self.state);
        Arc::new(move || state.try_lock().is_err())
    }

    pub fn has_pending_launch(&self) -> bool {
        self.state.lock().unwrap().pending_launch_seq.is_some()
    }

    #[cfg(test)]
    pub fn has_pending_stop(&self) -> bool {
        self.state.lock().unwrap().pending_stop_seq.is_some()
    }

    /// Update persistent YouTube Lounge `screenId` advertised inside `GET /apps/YouTube` `<additionalData>`.
    pub fn set_lounge_screen_id(&self, screen_id: Option<String>) {
        let mut state = self.state.lock().unwrap();
        state.lounge_info.screen_id = screen_id.filter(|s| !s.trim().is_empty());
    }

    /// Update persistent YouTube Lounge metadata (`screenId`, `loungeToken`, `deviceId`)
    /// advertised inside `GET /apps/YouTube` `<additionalData>` for DIAL v2.2 discovery.
    pub fn set_lounge_info(
        &self,
        screen_id: Option<String>,
        lounge_token: Option<String>,
        device_id: Option<String>,
    ) {
        let mut state = self.state.lock().unwrap();
        state.lounge_info = DialLoungeInfo {
            screen_id: screen_id.filter(|s| !s.trim().is_empty()),
            lounge_token: lounge_token.filter(|s| !s.trim().is_empty()),
            device_id: device_id.filter(|s| !s.trim().is_empty()),
        };
    }

    /// Mark YouTube as running when playback starts outside DIAL (e.g., via Lounge or voice).
    pub fn mark_youtube_running(&self, video_id: &str) {
        let mut state = self.state.lock().unwrap();
        if state.launch.is_none() && state.pending_stop_seq.is_none() {
            state.launch = Some(YouTubeLaunchUrl(format!("{YOUTUBE_ORIGIN}/tv?v={video_id}")));
        }
    }

    /// Mark YouTube as running when playback starts outside DIAL, superseding any staler pending
    /// stop/launch or pre-stop completed launch and recording `(launch_rev, stop_rev)` atomically.
    pub fn mark_youtube_running_for_revisions(
        &self,
        video_id: &str,
        launch_rev: u64,
        stop_rev: u64,
    ) {
        let mut state = self.state.lock().unwrap();
        let superseded_pending_stop = state.pending_stop_seq.is_some()
            && state
                .pending_stop_revs
                .is_some_and(|(dl, ds)| dl < launch_rev || ds < stop_rev);
        if state.pending_stop_seq.is_some() && !superseded_pending_stop {
            return;
        }
        let superseded_pending_launch = state.pending_launch_seq.is_some()
            && state.pending_launch_revs.is_some_and(|(pl, ps)| {
                ps < stop_rev
                    || (pl < launch_rev
                        && state
                            .launch
                            .as_ref()
                            .is_some_and(|u| parse_launch_params(u).video_id.is_some()))
            });
        let superseded_completed = state.pending_launch_seq.is_none()
            && state.launch.is_some()
            && state
                .launched_at_revs
                .is_some_and(|(prev_l, prev_s)| prev_s < stop_rev || prev_l < launch_rev);
        if state.launch.is_none()
            || superseded_pending_stop
            || superseded_pending_launch
            || superseded_completed
        {
            if state.launch.is_some() || state.pending_stop_seq.is_some() {
                state.seq = state.seq.wrapping_add(1);
            }
            state.launch = Some(YouTubeLaunchUrl(format!("{YOUTUBE_ORIGIN}/tv?v={video_id}")));
            state.additional_data.clear();
            state.pending_stop_seq = None;
            state.pending_stop_revs = None;
            state.pending_launch_seq = None;
            state.pending_launch_revs = None;
            state.launched_at_revs = Some((launch_rev, stop_rev));
        }
    }

    fn clear_youtube_state_locked(state: &mut AppState) {
        let seq = if state.launch.is_some() || state.pending_stop_seq.is_some() {
            state.seq.wrapping_add(1)
        } else {
            state.seq
        };
        let lounge_info = state.lounge_info.clone();
        *state = AppState {
            launch: None,
            additional_data: BTreeMap::new(),
            lounge_info,
            seq,
            ..AppState::default()
        };
    }

    /// Call when the bridge closes YouTube itself or cannot complete a DIAL launch.
    pub fn mark_youtube_stopped(&self) {
        let mut state = self.state.lock().unwrap();
        if state.pending_stop_seq.is_some() {
            return;
        }
        Self::clear_youtube_state_locked(&mut state);
    }

    fn mark_youtube_stopped_for_stop_rev_locked(state: &mut AppState, stop_rev: u64) {
        let protected_pending_stop = state.pending_stop_seq.is_some()
            && state.pending_stop_revs.is_none_or(|(_, rev)| rev >= stop_rev);
        let protected_pending_launch = state.pending_launch_seq.is_some()
            && state.pending_launch_revs.is_none_or(|(_, rev)| rev >= stop_rev);
        if protected_pending_stop
            || protected_pending_launch
            || state
                .launched_at_revs
                .is_some_and(|(_, rev)| rev >= stop_rev)
        {
            return;
        }
        Self::clear_youtube_state_locked(state);
    }

    /// Mark YouTube stopped in DIAL only when neither a DIAL stop/launch owned at `stop_rev` or
    /// newer is pending nor this completed launch already observed `stop_rev` or newer.
    pub fn mark_youtube_stopped_for_stop_rev(&self, stop_rev: u64) {
        let mut state = self.state.lock().unwrap();
        Self::mark_youtube_stopped_for_stop_rev_locked(&mut state, stop_rev);
    }

    /// Execute `commit()` while holding `self.state` continuously across checking
    /// `pending_launch_seq`, committing the service/player stop, and clearing DIAL state.
    pub fn commit_stop_if_no_pending_launch(
        &self,
        commit: impl FnOnce() -> Option<u64>,
    ) -> Option<u64> {
        let mut state = self.state.lock().unwrap();
        if state.pending_launch_seq.is_some() {
            return None;
        }
        let new_stop_rev = commit()?;
        Self::mark_youtube_stopped_for_stop_rev_locked(&mut state, new_stop_rev);
        Some(new_stop_rev)
    }

    /// Execute `commit()` while holding `self.state` continuously across committing the stop
    /// (incrementing `stop_revision`) and clearing DIAL state for `new_stop_rev`.
    pub fn commit_stop_and_clear(&self, commit: impl FnOnce() -> u64) -> u64 {
        let mut state = self.state.lock().unwrap();
        let new_stop_rev = commit();
        Self::mark_youtube_stopped_for_stop_rev_locked(&mut state, new_stop_rev);
        new_stop_rev
    }

    #[cfg(test)]
    pub(crate) fn set_before_commit_if_hook(&self, hook: impl FnOnce() + Send + 'static) {
        *self.before_commit_if_hook.lock().unwrap() = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn set_on_clear_if_hook(&self, hook: impl FnOnce(bool) + Send + 'static) {
        *self.on_clear_if_hook.lock().unwrap() = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn is_state_locked(&self) -> bool {
        self.state.try_lock().is_err()
    }

    /// Execute `commit()` while holding `self.state` continuously across an optional stop
    /// commit (`Some((new_stop_rev, extra))`) and clearing DIAL state for `new_stop_rev`
    /// (invoked inside `commit` via `&mut dyn FnMut(u64)` so outer caller locks stay held
    /// continuously through DIAL state clearing).
    pub fn commit_stop_and_clear_if<R>(
        &self,
        commit: impl FnOnce(&mut dyn FnMut(u64)) -> Option<(u64, R)>,
    ) -> Option<(u64, R)> {
        #[cfg(test)]
        if let Some(hook) = self.before_commit_if_hook.lock().unwrap().take() {
            hook();
        }
        let mut state = self.state.lock().unwrap();
        let cleared = std::cell::Cell::new(false);
        let mut clear_for_rev = |new_stop_rev: u64| {
            cleared.set(true);
            Self::mark_youtube_stopped_for_stop_rev_locked(&mut state, new_stop_rev);
            #[cfg(test)]
            if let Some(hook) = self.on_clear_if_hook.lock().unwrap().take() {
                hook(self.is_state_locked());
            }
        };
        let (new_stop_rev, extra) = commit(&mut clear_for_rev)?;
        if !cleared.get() {
            clear_for_rev(new_stop_rev);
        }
        Some((new_stop_rev, extra))
    }

    /// Clear a pending DIAL launch iff `event` is a `LaunchYouTube` event that is still current.
    pub fn cancel_launch_if_event_current(&self, event: &DialEvent) -> bool {
        let DialEvent::LaunchYouTube { .. } = event else {
            return false;
        };
        let mut state = self.state.lock().unwrap();
        if !Self::event_matches_state(&state, event) {
            return false;
        }
        let lounge_info = state.lounge_info.clone();
        let next_seq = state.seq.wrapping_add(1);
        *state = AppState {
            lounge_info,
            seq: next_seq,
            ..AppState::default()
        };
        true
    }
}

impl Drop for DialServer {
    fn drop(&mut self) {
        for task in &self.http {
            task.abort();
        }
        if let Some(task) = &self.ssdp {
            task.abort();
        }
    }
}

fn multicast_listener(lan_ip: Ipv4Addr) -> io::Result<UdpSocket> {
    #[cfg(target_os = "linux")]
    let socket = {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        // SAFETY: socket returns either a new owned fd or -1.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        set_udp_option(&fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, &1i32)?;
        let addr = libc::sockaddr_in {
            sin_family: libc::AF_INET as _,
            sin_port: SSDP.port().to_be(),
            sin_addr: libc::in_addr {
                s_addr: u32::from_ne_bytes(GROUP.octets()),
            },
            sin_zero: [0; 8],
        };
        // SAFETY: addr is an IPv4 socket address and fd is a live UDP socket.
        if unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&raw const addr).cast(),
                std::mem::size_of_val(&addr) as _,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        std::net::UdpSocket::from(fd)
    };
    #[cfg(not(target_os = "linux"))]
    let socket = std::net::UdpSocket::bind(SSDP)?;
    socket.join_multicast_v4(&GROUP, &lan_ip)?;
    socket.set_nonblocking(true)?;
    UdpSocket::from_std(socket)
}

#[cfg(target_os = "linux")]
fn set_udp_option<T>(
    socket: &impl std::os::fd::AsRawFd,
    level: i32,
    option: i32,
    value: &T,
) -> io::Result<()> {
    // SAFETY: the caller supplies a value of the type expected by this socket option.
    if unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            level,
            option,
            (value as *const T).cast(),
            std::mem::size_of_val(value) as _,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn valid_uuid(uuid: &str) -> bool {
    uuid.len() == 36
        && uuid.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

const ROOT_DEVICE: &str = "upnp:rootdevice";

fn search_target(message: &str) -> Option<&str> {
    let mut lines = message.lines();
    if lines.next()? != "M-SEARCH * HTTP/1.1" {
        return None;
    }
    let mut target = None;
    let mut discovery = false;
    for (key, value) in lines
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_once(':'))
    {
        if key.eq_ignore_ascii_case("ST") {
            target = Some(value.trim());
        }
        if key.eq_ignore_ascii_case("MAN") {
            discovery = value.trim().eq_ignore_ascii_case("\"ssdp:discover\"");
        }
    }
    target.filter(|t| discovery && matches!(*t, TARGET | "ssdp:all" | ROOT_DEVICE))
}

fn upnp_boot_id() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1, |d| d.as_secs().max(1))
}

fn rfc1123_date_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as i64;
    let days = secs.div_euclid(86_400);
    let sec_of_day = secs.rem_euclid(86_400);
    let hour = sec_of_day / 3600;
    let min = (sec_of_day % 3600) / 60;
    let sec = sec_of_day % 60;
    let wday = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][days.rem_euclid(7) as usize];

    // Civil date from Unix epoch days (Howard Hinnant algorithm).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    let mon = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][(m - 1) as usize];
    format!("{wday}, {d:02} {mon} {year:04} {hour:02}:{min:02}:{sec:02} GMT")
}

fn ssdp_response(location: &str, uuid: &str, st: &str, boot_id: u64) -> Vec<u8> {
    let actual_st = if st == ROOT_DEVICE { ROOT_DEVICE } else { TARGET };
    let date = rfc1123_date_now();
    format!(
        "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=1800\r\nDATE: {date}\r\nEXT:\r\nLOCATION: {location}\r\nSERVER: {SERVER}\r\nST: {actual_st}\r\nUSN: uuid:{uuid}::{actual_st}\r\nBOOTID.UPNP.ORG: {boot_id}\r\nCONFIGID.UPNP.ORG: 1\r\n\r\n"
    )
    .into_bytes()
}

fn ssdp_alive(location: &str, uuid: &str, boot_id: u64) -> Vec<u8> {
    format!(
        "NOTIFY * HTTP/1.1\r\nHOST: {SSDP}\r\nCACHE-CONTROL: max-age=1800\r\nLOCATION: {location}\r\nNT: {TARGET}\r\nNTS: ssdp:alive\r\nSERVER: {SERVER}\r\nUSN: uuid:{uuid}::{TARGET}\r\nBOOTID.UPNP.ORG: {boot_id}\r\nCONFIGID.UPNP.ORG: 1\r\n\r\n"
    )
    .into_bytes()
}

fn ssdp_burst_gap(step: usize) -> Option<Duration> {
    let next = step.checked_add(1)?;
    let cur = *SSDP_BURST_OFFSETS.get(step)?;
    let upcoming = *SSDP_BURST_OFFSETS.get(next)?;
    Some(upcoming.saturating_sub(cur))
}

async fn discover(
    receiver: UdpSocket,
    sender: UdpSocket,
    location: String,
    uuid: String,
    mut available: watch::Receiver<bool>,
) {
    let boot_id = upnp_boot_id();
    let alive = ssdp_alive(&location, &uuid, boot_id);
    let mut advertise = tokio::time::interval_at(
        tokio::time::Instant::now() + SSDP_ALIVE_REFRESH,
        SSDP_ALIVE_REFRESH,
    );
    advertise.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut packet = [0; 2048];
    let mut last_msearch_info: Option<Instant> = None;
    let mut burst_step: usize = 0;
    let mut next_burst: Option<tokio::time::Instant> = if *available.borrow() {
        Some(tokio::time::Instant::now())
    } else {
        None
    };
    loop {
        let outgoing: (Vec<u8>, std::net::SocketAddr) = tokio::select! {
            _ = async {
                if let Some(deadline) = next_burst {
                    tokio::time::sleep_until(deadline).await;
                }
            }, if next_burst.is_some() => {
                let gap = ssdp_burst_gap(burst_step);
                burst_step = burst_step.saturating_add(1);
                next_burst = gap.map(|d| tokio::time::Instant::now() + d);
                log::debug!(
                    event = "dial_ssdp_alive",
                    burst_index = burst_step as u64;
                    "DIAL SSDP startup/availability alive announcement"
                );
                (alive.clone(), SSDP.into())
            }
            _ = advertise.tick() => {
                log::debug!(
                    event = "dial_ssdp_alive",
                    periodic = true;
                    "DIAL SSDP periodic alive announcement"
                );
                (alive.clone(), SSDP.into())
            }
            result = available.changed() => {
                if result.is_err() {
                    return;
                }
                if *available.borrow() {
                    advertise.reset_after(SSDP_ALIVE_REFRESH);
                    burst_step = 1;
                    next_burst = ssdp_burst_gap(0).map(|d| tokio::time::Instant::now() + d);
                    log::debug!(
                        event = "dial_ssdp_alive",
                        burst_index = 1u64;
                        "DIAL SSDP availability alive announcement"
                    );
                    (alive.clone(), SSDP.into())
                } else {
                    next_burst = None;
                    continue;
                }
            }
            result = receiver.recv_from(&mut packet) => {
                match result {
                    Ok((n, from)) => {
                        let avail = *available.borrow();
                        let raw = std::str::from_utf8(&packet[..n]).ok();
                        if let Some(st) = raw.and_then(search_target) {
                            let now = Instant::now();
                            let emit_info = last_msearch_info
                                .is_none_or(|prev| now.duration_since(prev) >= DIAL_LOG_MIN_INTERVAL);
                            if emit_info {
                                last_msearch_info = Some(now);
                                log::info!(
                                    event = "dial_ssdp_msearch",
                                    st = st,
                                    matched = true,
                                    responded = avail;
                                    "DIAL SSDP M-SEARCH received"
                                );
                            } else {
                                log::debug!(
                                    event = "dial_ssdp_msearch",
                                    st = st,
                                    matched = true,
                                    responded = avail;
                                    "DIAL SSDP M-SEARCH received"
                                );
                            }
                            (ssdp_response(&location, &uuid, st, boot_id), from)
                        } else {
                            if raw.is_some_and(|s| s.starts_with("M-SEARCH ")) {
                                log::debug!(
                                    event = "dial_ssdp_msearch",
                                    st = "other",
                                    matched = false,
                                    responded = false;
                                    "DIAL SSDP M-SEARCH ignored"
                                );
                            }
                            continue;
                        }
                    }
                    Err(error) => {
                        log::warn!("DIAL discovery receive failed: {error}");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                }
            }
        };
        if !*available.borrow() {
            continue;
        }
        if let Err(error) = sender.send_to(&outgoing.0, outgoing.1).await {
            log::debug!("DIAL discovery send failed: {error}");
        }
    }
}

async fn serve(listener: TcpListener, app: Arc<HttpApp>) {
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            _ = clients.join_next(), if !clients.is_empty() => {}
            connection = listener.accept(), if clients.len() < MAX_CONNECTIONS => {
                match connection {
                    Ok((mut stream, _)) => {
                        let app = app.clone();
                        clients.spawn(async move {
                            let _ = tokio::time::timeout(Duration::from_secs(3), handle(&mut stream, &app)).await;
                        });
                    }
                    Err(error) => {
                        log::warn!("DIAL HTTP accept failed: {error}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        }
    }
}

async fn handle(stream: &mut TcpStream, app: &HttpApp) -> io::Result<()> {
    let localhost = stream.local_addr()?.to_string();
    let mut bytes = Vec::new();
    let mut chunk = [0; 1024];
    let end = loop {
        if let Some(i) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if bytes.len() >= MAX_HEADER {
            return reply(stream, "431 Request Header Fields Too Large", &[], "").await;
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        bytes.extend_from_slice(&chunk[..n]);
    };
    if end > MAX_HEADER {
        return reply(stream, "431 Request Header Fields Too Large", &[], "").await;
    }
    let Some(request) = parse_request(&bytes[..end]) else {
        return reply(stream, "400 Bad Request", &[], "").await;
    };
    if request.len > MAX_BODY {
        return reply(stream, "413 Payload Too Large", &[], "").await;
    }
    if request
        .host
        .as_deref()
        .is_some_and(|host| host != localhost && host != app.authority)
    {
        return reply(stream, "400 Bad Request", &[], "").await;
    }
    if request
        .origin
        .as_deref()
        .is_some_and(|origin| origin != YOUTUBE_ORIGIN)
    {
        return reply(stream, "403 Forbidden", &[], "").await;
    }
    if request.path == DATA
        && (!stream.local_addr()?.ip().is_loopback() || request.origin.is_none())
    {
        return reply(stream, "403 Forbidden", &[], "").await;
    }
    if request.expect_continue && request.len > bytes.len() - end {
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
    }
    let remaining = request.len.saturating_sub(bytes.len() - end);
    if remaining > 0 {
        let start = bytes.len();
        bytes.resize(start + remaining, 0);
        stream.read_exact(&mut bytes[start..]).await?;
    }
    let Ok(body) = std::str::from_utf8(&bytes[end..end + request.len]) else {
        return reply(stream, "400 Bad Request", &[], "").await;
    };
    let (status, mut headers, body) = app.dispatch(&request, body);
    app.log_http_request(&request.method, &request.path, status, request.origin.is_some());
    if request.origin.is_some() {
        headers.push(("Access-Control-Allow-Origin", YOUTUBE_ORIGIN.into()));
        headers.push(("Vary", "Origin".into()));
    }
    reply(stream, status, &headers, &body).await
}

struct Request {
    method: String,
    path: String,
    len: usize,
    host: Option<String>,
    origin: Option<String>,
    expect_continue: bool,
}

fn parse_request(header: &[u8]) -> Option<Request> {
    let mut lines = std::str::from_utf8(header).ok()?.split("\r\n");
    let mut first = lines.next()?.split_whitespace();
    let method = first.next()?.into();
    let raw_path = first.next()?;
    let path = raw_path.split('?').next().unwrap_or(raw_path).into();
    if !matches!(first.next()?, "HTTP/1.1" | "HTTP/1.0") || first.next().is_some() {
        return None;
    }
    let (mut len, mut host, mut origin, mut expect_continue) = (None, None, None, false);
    for line in lines.take_while(|line| !line.is_empty()) {
        let (key, value) = line.split_once(':')?;
        let (key, value) = (key.to_ascii_lowercase(), value.trim());
        match key.as_str() {
            "content-length" if len.is_none() => len = Some(value.parse().ok()?),
            "host" if host.is_none() => host = Some(value.into()),
            "origin" if origin.is_none() => origin = Some(value.into()),
            "expect" if value.eq_ignore_ascii_case("100-continue") => expect_continue = true,
            "content-length" | "host" | "origin" | "transfer-encoding" | "expect" => return None,
            _ => {}
        }
    }
    Some(Request {
        method,
        path,
        len: len.unwrap_or(0),
        host,
        origin,
        expect_continue,
    })
}

type Response = (&'static str, Vec<(&'static str, String)>, String);

impl HttpApp {
    fn log_http_request(&self, method: &str, path: &str, status: &str, has_origin: bool) {
        let method_tag: &'static str = match method {
            "GET" => "GET",
            "POST" => "POST",
            "DELETE" => "DELETE",
            "OPTIONS" => "OPTIONS",
            _ => "other",
        };
        let path_tag: &'static str = match path {
            "/dd.xml" => "/dd.xml",
            APP => APP,
            RUN => RUN,
            DATA => DATA,
            _ => "other",
        };
        let always_info = matches!(method_tag, "POST" | "DELETE") && path_tag != "other";
        let emit_info = if always_info {
            true
        } else {
            let now = Instant::now();
            let mut times = self.http_log_times.lock().unwrap();
            let should_log = times
                .get(&(method_tag, path_tag))
                .is_none_or(|prev| now.duration_since(*prev) >= DIAL_LOG_MIN_INTERVAL);
            if should_log {
                times.insert((method_tag, path_tag), now);
            }
            should_log
        };
        if emit_info {
            log::info!(
                event = "dial_http_request",
                method = method_tag,
                path = path_tag,
                status = status,
                has_origin = has_origin;
                "DIAL HTTP request handled"
            );
        } else {
            log::debug!(
                event = "dial_http_request",
                method = method_tag,
                path = path_tag,
                status = status,
                has_origin = has_origin;
                "DIAL HTTP request handled"
            );
        }
    }

    fn dispatch(&self, request: &Request, body: &str) -> Response {
        let empty = |status| (status, Vec::new(), String::new());
        let xml = || ("Content-Type", "text/xml; charset=utf-8".into());
        if !*self.available.borrow() {
            let mut state = self.state.lock().unwrap();
            let lounge_info = state.lounge_info.clone();
            let next_seq = state.seq.wrapping_add(1);
            *state = AppState {
                lounge_info,
                seq: next_seq,
                ..AppState::default()
            };
            return empty("503 Service Unavailable");
        }
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/dd.xml") => (
                "200 OK",
                vec![xml(), ("Application-URL", format!("{}/apps/", self.base))],
                self.description.clone(),
            ),
            ("GET", APP) => {
                let state = self.state.lock().unwrap();
                ("200 OK", vec![xml()], application(&state))
            }
            ("POST", APP) => {
                let Some(url) = launch_url(body, &self.callback) else {
                    return empty("400 Bad Request");
                };
                let mut state = self.state.lock().unwrap();
                let status = if state.launch.is_some() {
                    "200 OK"
                } else {
                    "201 Created"
                };
                let expected_revs = self.revisions_source.as_ref().map(|f| f());
                let has_video = parse_launch_params(&url).video_id.is_some();
                let launch_stale = expected_revs.is_some_and(|(cur_l, cur_s)| {
                    state.launch.is_some()
                        && state
                            .pending_launch_revs
                            .or(state.launched_at_revs)
                            .is_some_and(|(prev_l, prev_s)| {
                                prev_s < cur_s || (has_video && prev_l < cur_l)
                            })
                });
                if state.launch.is_none()
                    || launch_stale
                    || (!body.is_empty() && state.launch.as_ref() != Some(&url))
                {
                    let next_seq = state.seq.wrapping_add(1);
                    if self
                        .events
                        .try_send(DialEvent::LaunchYouTube {
                            url: url.clone(),
                            seq: next_seq,
                            expected_revs,
                        })
                        .is_err()
                    {
                        return empty("503 Service Unavailable");
                    }
                    state.seq = next_seq;
                    state.launch = Some(url);
                    state.additional_data.clear();
                    state.pending_stop_seq = None;
                    state.pending_stop_revs = None;
                    state.pending_launch_seq = Some(next_seq);
                    state.pending_launch_revs = expected_revs;
                    state.launched_at_revs = None;
                }
                (status, vec![("Location", format!("{}{RUN}", self.base))], String::new())
            }
            ("OPTIONS", DATA) if request.origin.is_some() => (
                "204 No Content",
                vec![
                    ("Access-Control-Allow-Methods", "POST".into()),
                    ("Access-Control-Allow-Headers", "Content-Type".into()),
                    ("Access-Control-Allow-Private-Network", "true".into()),
                ],
                String::new(),
            ),
            ("POST", DATA) => {
                let Some(data) = form_data(body) else {
                    return empty("400 Bad Request");
                };
                let mut state = self.state.lock().unwrap();
                if state.launch.is_none() {
                    return empty("404 Not Found");
                }
                state.additional_data = data;
                empty("200 OK")
            }
            ("DELETE", RUN) => {
                let mut state = self.state.lock().unwrap();
                if state.launch.is_none() {
                    return empty("404 Not Found");
                }
                let expected_revs = state
                    .pending_launch_revs
                    .or(state.launched_at_revs)
                    .or_else(|| self.revisions_source.as_ref().map(|f| f()));
                let next_seq = state.seq.wrapping_add(1);
                if self
                    .events
                    .try_send(DialEvent::StopYouTube {
                        seq: next_seq,
                        expected_revs,
                    })
                    .is_err()
                {
                    return empty("503 Service Unavailable");
                }
                let lounge_info = state.lounge_info.clone();
                *state = AppState {
                    lounge_info,
                    seq: next_seq,
                    pending_stop_seq: Some(next_seq),
                    pending_stop_revs: expected_revs,
                    ..AppState::default()
                };
                empty("200 OK")
            }
            _ => empty("404 Not Found"),
        }
    }
}

async fn reply(
    stream: &mut TcpStream,
    status: &str,
    headers: &[(&str, String)],
    body: &str,
) -> io::Result<()> {
    use std::fmt::Write as _;
    let mut response = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
    if status != "204 No Content" {
        write!(response, "Content-Length: {}\r\n", body.len()).unwrap();
    }
    for (name, value) in headers {
        write!(response, "{name}: {value}\r\n").unwrap();
    }
    response.push_str("\r\n");
    response.push_str(body);
    stream.write_all(response.as_bytes()).await
}

fn description(config: &DialConfig) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<root xmlns="urn:schemas-upnp-org:device-1-0"><specVersion><major>1</major><minor>0</minor></specVersion><device>
<deviceType>urn:schemas-upnp-org:device:tvdevice:1</deviceType><friendlyName>{}</friendlyName>
<manufacturer>Project Quack</manufacturer><modelName>Quack Companion</modelName><UDN>uuid:{}</UDN>
</device></root>"#,
        xml_escape(&config.friendly_name),
        config.uuid
    )
}

fn application(app: &AppState) -> String {
    use std::fmt::Write as _;
    let state = if app.launch.is_some() { "running" } else { "stopped" };
    let mut xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><service xmlns="urn:dial-multiscreen-org:schemas:dial" dialVer="2.2.1"><name>YouTube</name><options allowStop="true"/><state>{state}</state>"#
    );
    if app.launch.is_some() {
        xml.push_str(r#"<link rel="run" href="run"/>"#);
    }
    let has_lounge = app.lounge_info.is_present();
    if !app.additional_data.is_empty() || has_lounge {
        xml.push_str("<additionalData>");
        for (key, value) in &app.additional_data {
            write!(xml, "<{key}>{}</{key}>", xml_escape(value)).unwrap();
        }
        if has_lounge {
            if let Some(ref sid) = app.lounge_info.screen_id
                && !app.additional_data.contains_key("screenId")
            {
                write!(xml, "<screenId>{}</screenId>", xml_escape(sid)).unwrap();
            }
            if !app.additional_data.contains_key("theme") {
                xml.push_str("<theme>cl</theme>");
            }
            if let Some(ref did) = app.lounge_info.device_id
                && !app.additional_data.contains_key("deviceId")
            {
                write!(xml, "<deviceId>{}</deviceId>", xml_escape(did)).unwrap();
            }
            if let Some(ref tok) = app.lounge_info.lounge_token
                && !app.additional_data.contains_key("loungeToken")
            {
                write!(xml, "<loungeToken>{}</loungeToken>", xml_escape(tok)).unwrap();
            }
            if !app.additional_data.contains_key("loungeTokenRefreshIntervalMs") {
                write!(
                    xml,
                    "<loungeTokenRefreshIntervalMs>{LOUNGE_TOKEN_REFRESH_INTERVAL_MS}</loungeTokenRefreshIntervalMs>"
                )
                .unwrap();
            }
        }
        xml.push_str("</additionalData>");
    }
    xml.push_str("</service>");
    xml
}

fn xml_escape(s: &str) -> String {
    let mut escaped = String::new();
    for c in s.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            '\t'
            | '\n'
            | '\r'
            | '\u{20}'..='\u{d7ff}'
            | '\u{e000}'..='\u{fffd}'
            | '\u{10000}'..='\u{10ffff}' => escaped.push(c),
            _ => {}
        }
    }
    escaped
}

fn launch_url(body: &str, callback: &str) -> Option<YouTubeLaunchUrl> {
    use std::fmt::Write as _;
    // Preserve the sender’s encoding and order. Reject ambiguous callback overrides,
    // fragments, and malformed form data before assembling the fixed-origin URL.
    if body.bytes().any(|b| !b.is_ascii_graphic() || b == b'#')
        || body.split('&').filter(|field| !field.is_empty()).any(|field| {
            let Some((key, value)) = field.split_once('=') else { return true };
            decode_form(key).is_none_or(|key| {
                key.is_empty() || key.eq_ignore_ascii_case("additionalDataUrl")
                    || !key.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            }) || decode_form(value).is_none_or(|value| value.chars().any(char::is_control))
        })
    {
        return None;
    }
    let separator = if body.is_empty() || body.ends_with('&') {
        ""
    } else {
        "&"
    };
    let mut url = format!("{YOUTUBE_ORIGIN}/tv?{body}{separator}additionalDataUrl=");
    for b in callback.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            url.push(char::from(b));
        } else {
            write!(url, "%{b:02X}").unwrap();
        }
    }
    Some(YouTubeLaunchUrl(url))
}

fn form_data(body: &str) -> Option<BTreeMap<String, String>> {
    body.split('&')
        .filter(|item| !item.is_empty())
        .map(|item| {
            let (key, value) = item.split_once('=')?;
            let key = decode_form(key)?;
            let mut chars = key.bytes();
            if !chars
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                || !chars.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
                || key.to_ascii_lowercase().starts_with("xml")
            {
                return None;
            }
            Some((key, decode_form(value)?))
        })
        .collect()
}

fn decode_form(text: &str) -> Option<String> {
    let mut input = text.as_bytes().iter().copied();
    let mut decoded = Vec::with_capacity(text.len());
    while let Some(b) = input.next() {
        decoded.push(match b {
            b'+' => b' ',
            b'%' => {
                ((input.next()? as char).to_digit(16)? * 16
                    + (input.next()? as char).to_digit(16)?) as u8
            }
            _ => b,
        });
    }
    String::from_utf8(decoded).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const UUID: &str = "58a5a4b4-fdb8-4e8d-9b14-ece382b1d419";

    fn config() -> DialConfig {
        DialConfig {
            friendly_name: "Quack & Co.".into(),
            uuid: UUID.into(),
            lan_ip: Ipv4Addr::LOCALHOST,
            port: 0,
        }
    }

    async fn request(
        server: &DialServer,
        method: &str,
        path: &str,
        headers: &str,
        body: &str,
    ) -> String {
        let addr = server.local_addr();
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{headers}Content-Length: {}\r\n\r\n{body}",
            body.len()
        ).as_bytes()).await.unwrap();
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut client = BufReader::new(client);
        let mut response = String::new();
        let len = loop {
            let start = response.len();
            if client.read_line(&mut response).await.unwrap() == 0 {
                panic!("incomplete HTTP response");
            }
            if &response[start..] == "\r\n" {
                break response
                    .lines()
                    .find_map(|line| line.strip_prefix("Content-Length: ")?.parse::<usize>().ok())
                    .unwrap_or(0);
            }
        };
        let mut body = vec![0; len];
        client.read_exact(&mut body).await.unwrap();
        response.push_str(std::str::from_utf8(&body).unwrap());
        response
    }

    #[tokio::test]
    async fn loopback_youtube_lifecycle() {
        let (server, mut events) = DialServer::start(config(), watch::channel(true).1).await.unwrap();
        let addr = server.local_addr();
        let dd = request(&server, "GET", "/dd.xml", "", "").await;
        assert!(dd.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(dd.contains(&format!("\r\nApplication-URL: http://{addr}/apps/\r\n")));
        assert!(dd.contains("<deviceType>urn:schemas-upnp-org:device:tvdevice:1</deviceType>"));
        assert!(dd.contains("<friendlyName>Quack &amp; Co.</friendlyName>"));
        assert!(dd.contains("<manufacturer>Project Quack</manufacturer>"));
        assert!(dd.contains("<modelName>Quack Companion</modelName>"));
        assert!(dd.contains(&format!("<UDN>uuid:{UUID}</UDN>")));

        let stopped = request(&server, "GET", APP, "", "").await;
        assert!(stopped.contains("<state>stopped</state>"));
        assert!(stopped.contains(r#"<options allowStop="true"/>"#));
        assert!(!stopped.contains("rel=\"run\""));

        let body = "pairingCode=abc%2Bxyz&theme=cl&v=sample&t=42";
        let launched = request(&server, "POST", APP, "Content-Type: text/plain\r\n", body).await;
        assert!(launched.starts_with("HTTP/1.1 201 Created\r\n"));
        assert!(launched.contains(&format!("\r\nLocation: http://{addr}{RUN}\r\n")));
        let DialEvent::LaunchYouTube { url, .. } = events.try_recv().unwrap() else {
            panic!("expected the YouTube TV launch");
        };
        assert_eq!(
            url.into_string(),
            format!("https://www.youtube.com/tv?{body}&additionalDataUrl=http%3A%2F%2F127.0.0.1%3A{}%2Fapps%2FYouTube%2Fdial_data", addr.port())
        );
        let running = request(&server, "GET", APP, "", "").await;
        assert!(running.contains("<state>running</state>"));
        assert!(running.contains(r#"<link rel="run" href="run"/>"#));

        let preflight = request(
            &server,
            "OPTIONS",
            DATA,
            "Origin: https://www.youtube.com\r\nAccess-Control-Request-Method: POST\r\n",
            "",
        )
        .await;
        assert!(preflight.starts_with("HTTP/1.1 204 No Content"));
        assert!(preflight.contains("Access-Control-Allow-Origin: https://www.youtube.com"));
        let data = request(&server, "POST", DATA,
            "Origin: https://www.youtube.com\r\nContent-Type: application/x-www-form-urlencoded\r\n",
            "screenId=synthetic+id%26%3Ctest%3E&protocol=1"
        ).await;
        assert!(data.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(data.contains("Access-Control-Allow-Origin: https://www.youtube.com"));
        let running = request(&server, "GET", APP, "", "").await;
        assert!(running.contains("<additionalData><protocol>1</protocol><screenId>synthetic id&amp;&lt;test&gt;</screenId></additionalData>"));

        let spoofed = request(&server, "POST", DATA, "", "screenId=spoof").await;
        assert!(spoofed.starts_with("HTTP/1.1 403 Forbidden"));

        let deleted = request(&server, "DELETE", RUN, "", "").await;
        assert!(deleted.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(matches!(
            events.try_recv().unwrap(),
            DialEvent::StopYouTube { .. }
        ));
        let stopped = request(&server, "GET", APP, "", "").await;
        assert!(stopped.contains("<state>stopped</state>"));
        assert!(!stopped.contains("screenId"));
    }

    #[tokio::test]
    async fn rejects_invalid_requests_and_resets_when_bridge_closes() {
        let (server, mut events) = DialServer::start(config(), watch::channel(true).1).await.unwrap();
        let bad_origin = request(&server, "POST", APP, "Origin: https://example.com\r\n", "").await;
        assert!(bad_origin.starts_with("HTTP/1.1 403 Forbidden"));
        let oversized = request(&server, "POST", APP, "", &"a".repeat(MAX_BODY + 1)).await;
        assert!(oversized.starts_with("HTTP/1.1 413"));
        let injected = request(&server, "POST", APP, "", "additionalData%55rl=other").await;
        assert!(injected.starts_with("HTTP/1.1 400"));
        assert!(events.try_recv().is_err());

        assert!(
            request(&server, "POST", APP, "", "")
                .await
                .starts_with("HTTP/1.1 201")
        );
        assert!(matches!(
            events.try_recv().unwrap(),
            DialEvent::LaunchYouTube { .. }
        ));
        assert!(
            request(&server, "POST", DATA, "Origin: https://www.youtube.com\r\n", "bad%3Ckey=value")
                .await
                .starts_with("HTTP/1.1 400")
        );
        server.mark_youtube_stopped();
        assert!(
            request(&server, "GET", APP, "", "")
                .await
                .contains("<state>stopped</state>")
        );
        assert!(
            request(&server, "DELETE", RUN, "", "")
                .await
                .starts_with("HTTP/1.1 404")
        );
    }

    #[test]
    fn ssdp_recognizes_dial_and_upnp_rootdevice_and_formats_upnp11_headers() {
        let query = |target| {
            format!("M-SEARCH * HTTP/1.1\r\nman: \"ssdp:discover\"\r\nst: {target}\r\n\r\n")
        };
        assert_eq!(search_target(&query("ssdp:all")), Some("ssdp:all"));
        assert_eq!(search_target(&query(TARGET)), Some(TARGET));
        assert_eq!(search_target(&query("upnp:rootdevice")), Some("upnp:rootdevice"));
        assert_eq!(
            search_target(&query("urn:schemas-upnp-org:device:MediaRenderer:1")),
            None
        );
        assert_eq!(
            search_target(&format!("M-SEARCH * HTTP/1.1\r\nST: {TARGET}\r\n\r\n")),
            None
        );
        let resp = String::from_utf8(ssdp_response("http://192.0.2.10:8008/dd.xml", UUID, "upnp:rootdevice", 42)).unwrap();
        assert!(resp.contains("ST: upnp:rootdevice\r\n"));
        assert!(resp.contains("BOOTID.UPNP.ORG: 42\r\n"));
        assert!(resp.contains("CONFIGID.UPNP.ORG: 1\r\n"));
        assert!(resp.contains("DATE: "));
        assert!(valid_uuid(UUID));
        assert!(!valid_uuid("wrong"));
    }

    #[tokio::test]
    async fn dial_handles_query_string_client_dial_ver_and_lounge_screen_id() {
        let (server, mut events) = DialServer::start(config(), watch::channel(true).1).await.unwrap();
        server.set_lounge_screen_id(Some("lounge-screen-42".into()));

        let res = request(&server, "GET", "/apps/YouTube?clientDialVer=2.1", "", "").await;
        assert!(res.starts_with("HTTP/1.1 200 OK\r\n"), "unexpected response: {res}");
        assert!(res.contains(r#"dialVer="2.2.1""#));
        assert!(res.contains("<state>stopped</state>"));
        assert!(res.contains(
            "<additionalData><screenId>lounge-screen-42</screenId><theme>cl</theme><loungeTokenRefreshIntervalMs>1500000</loungeTokenRefreshIntervalMs></additionalData>"
        ));

        let post_res = request(
            &server,
            "POST",
            "/apps/YouTube?clientDialVer=2.1",
            "Content-Type: text/plain\r\n",
            "v=dQw4w9WgXcQ&t=42&pairingCode=pair-99",
        )
        .await;
        assert!(post_res.starts_with("HTTP/1.1 201 Created\r\n"));
        let DialEvent::LaunchYouTube { url, .. } = events.try_recv().unwrap() else {
            panic!("expected launch event");
        };
        let params = parse_launch_params(&url);
        assert_eq!(params.video_id.as_deref(), Some("dQw4w9WgXcQ"));
        assert_eq!(params.pairing_code.as_deref(), Some("pair-99"));
        assert_eq!(params.position_secs, 42);

        server.mark_youtube_stopped();
        let after_stop = request(&server, "GET", "/apps/YouTube?clientDialVer=2.1", "", "").await;
        assert!(after_stop.contains("<state>stopped</state>"));
        assert!(after_stop.contains("<screenId>lounge-screen-42</screenId>"));
        assert!(after_stop.contains("<theme>cl</theme>"));
        assert!(after_stop.contains("<loungeTokenRefreshIntervalMs>1500000</loungeTokenRefreshIntervalMs>"));
    }

    #[tokio::test]
    async fn dial_v221_xml_advertises_full_lounge_metadata_and_ssdp_burst_schedule() {
        let (server, _events) = DialServer::start(config(), watch::channel(true).1).await.unwrap();
        server.set_lounge_info(
            Some("screen-quack-99".into()),
            Some("tok-secret-xyz".into()),
            Some("dev-uuid-123".into()),
        );

        let xml = request(&server, "GET", "/apps/YouTube?clientDialVer=2.2.1", "", "").await;
        assert!(xml.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(xml.contains(r#"dialVer="2.2.1""#));
        assert!(xml.contains("<screenId>screen-quack-99</screenId>"));
        assert!(xml.contains("<theme>cl</theme>"));
        assert!(xml.contains("<deviceId>dev-uuid-123</deviceId>"));
        assert!(xml.contains("<loungeToken>tok-secret-xyz</loungeToken>"));
        assert!(xml.contains("<loungeTokenRefreshIntervalMs>1500000</loungeTokenRefreshIntervalMs>"));

        // Verify metadata survives stop & DELETE resets.
        assert!(
            request(&server, "POST", APP, "", "v=dQw4w9WgXcQ")
                .await
                .starts_with("HTTP/1.1 201")
        );
        assert!(
            request(&server, "DELETE", RUN, "", "")
                .await
                .starts_with("HTTP/1.1 200")
        );
        let after_delete = request(&server, "GET", APP, "", "").await;
        assert!(after_delete.contains("<state>stopped</state>"));
        assert!(after_delete.contains("<screenId>screen-quack-99</screenId>"));
        assert!(after_delete.contains("<deviceId>dev-uuid-123</deviceId>"));
        assert!(after_delete.contains("<loungeToken>tok-secret-xyz</loungeToken>"));

        // Verify startup SSDP burst gaps (0s -> +2s -> +3s = 0s/2s/5s) and 120s refresh interval.
        assert_eq!(ssdp_burst_gap(0), Some(Duration::from_secs(2)));
        assert_eq!(ssdp_burst_gap(1), Some(Duration::from_secs(3)));
        assert_eq!(ssdp_burst_gap(2), None);
        assert_eq!(SSDP_ALIVE_REFRESH, Duration::from_secs(120));
    }

    #[tokio::test]
    async fn dial_keeps_sender_theme_and_reuses_the_running_instance() {
        let (server, mut events) = DialServer::start(config(), watch::channel(true).1).await.unwrap();
        for (body, status) in [
            ("pairingCode=abc&theme=m", "201 Created"),
            ("pairingCode=def&theme=cl", "200 OK"),
        ] {
            let response = request(&server, "POST", APP, "", body).await;
            assert!(response.starts_with(&format!("HTTP/1.1 {status}")));
            let DialEvent::LaunchYouTube { url, .. } = events.try_recv().unwrap() else {
                panic!("expected the YouTube TV launch");
            };
            assert!(url.into_string().contains(body));
        }
        assert!(request(&server, "POST", APP, "", "pairingCode=def&theme=cl")
            .await.starts_with("HTTP/1.1 200 OK"));
        assert!(request(&server, "POST", APP, "", "")
            .await.starts_with("HTTP/1.1 200 OK"));
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn dial_rejects_launch_without_a_viewer() {
        let (server, mut events) = DialServer::start(config(), watch::channel(false).1).await.unwrap();
        assert!(request(&server, "POST", APP, "", "pairingCode=abc")
            .await.starts_with("HTTP/1.1 503 Service Unavailable"));
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn dial_pending_stop_blocks_mark_youtube_running_and_aba_seq_rejects_stale_launch() {
        let (server, mut events) = DialServer::start(config(), watch::channel(true).1).await.unwrap();
        assert!(
            request(&server, "POST", APP, "", "v=dQw4w9WgXcQ")
                .await
                .starts_with("HTTP/1.1 201")
        );
        let ev1 = events.try_recv().unwrap();
        assert!(server.event_is_current(&ev1));

        assert!(
            request(&server, "DELETE", RUN, "", "")
                .await
                .starts_with("HTTP/1.1 200")
        );
        let stop_ev = events.try_recv().unwrap();
        assert!(matches!(stop_ev, DialEvent::StopYouTube { .. }));
        assert!(!server.event_is_current(&ev1));
        assert!(server.event_is_current(&stop_ev));

        // Even if media sync calls mark_youtube_running while DELETE StopYouTube is pending,
        // state.launch must remain empty and StopYouTube must remain current.
        server.mark_youtube_running("dQw4w9WgXcQ");
        assert!(server.event_is_current(&stop_ev));
        assert!(
            request(&server, "GET", APP, "", "")
                .await
                .contains("<state>stopped</state>")
        );

        assert!(server.consume_if_event_current(&stop_ev, || ()).is_some());
        assert!(server.event_is_current(&stop_ev));

        // ABA relaunch of the exact same video URL gets a fresh sequence number so ev1 remains stale.
        assert!(
            request(&server, "POST", APP, "", "v=dQw4w9WgXcQ")
                .await
                .starts_with("HTTP/1.1 201")
        );
        let ev2 = events.try_recv().unwrap();
        assert!(server.event_is_current(&ev2));
        assert!(!server.event_is_current(&ev1));
        assert!(!server.event_is_current(&stop_ev));
        assert!(server.run_if_event_current(&ev1, || ()).is_none());
        assert!(server.run_if_event_current(&ev2, || ()).is_some());
    }
}
