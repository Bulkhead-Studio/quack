// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Off-UI-thread Local Web Companion (`Phone Companion`) QR rendering, mDNS/Avahi
//! advertisement (`_quack._tcp`), and Slint `QuackCompanionOverlay` / `QuackCompanionPairBanner` state projection.

use std::net::UdpSocket;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use quack_agent::companion::{CompanionServerHandle, CompanionUiSnapshot, mdns_fqdn};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use tokio::sync::mpsc;

use crate::ui::Screen;

pub const QR_IMAGE_SIZE: usize = 220;
const PERIODIC_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

pub enum CompanionQrMsg {
    Ready {
        url: String,
        qr: SharedPixelBuffer<Rgba8Pixel>,
    },
    Failed { url: String },
}

/// Manages an `avahi-publish-service` child process advertising `_quack._tcp` on the LAN.
pub struct AvahiPublisher {
    child: Mutex<Option<Child>>,
}

impl AvahiPublisher {
    fn build_args(friendly_name: &str, port: u16, mdns_hostname: &str, unit_id: &str) -> Vec<String> {
        let clean_name: String = friendly_name
            .chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
            .trim()
            .to_string();
        let service_name = if clean_name.is_empty() {
            "Quack".to_string()
        } else {
            clean_name
        };
        let clean_host: String = mdns_hostname
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        let fqdn = mdns_fqdn(&clean_host);
        let clean_unit_id: String = unit_id
            .chars()
            .filter(|c| !c.is_control() && !c.is_whitespace())
            .collect();
        let mut args = vec![
            "--no-fail".to_string(),
            service_name.clone(),
            "_quack._tcp".to_string(),
            port.to_string(),
            "v=1".to_string(),
            "path=/".to_string(),
            format!("host={fqdn}"),
            format!("name={service_name}"),
        ];
        if !clean_unit_id.is_empty() {
            args.push(format!("unit_id={clean_unit_id}"));
        }
        args
    }

    /// Spawn `avahi-publish-service --no-fail <friendly_name> _quack._tcp <port> v=1 path=/ host=<fqdn> name=<friendly_name> unit_id=<unit_id>`
    /// directly via argv (zero shell interpolation). Silently skips if unavailable.
    pub fn spawn(friendly_name: &str, port: u16, mdns_hostname: &str, unit_id: &str) -> Self {
        let args = Self::build_args(friendly_name, port, mdns_hostname, unit_id);

        let mut cmd = Command::new("avahi-publish-service");
        crate::airplay::apply_safe_subprocess_env(&mut cmd, &[]);
        let child = cmd
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok();

        Self {
            child: Mutex::new(child),
        }
    }

    pub fn is_active(&self) -> bool {
        let mut guard = self.child.lock().unwrap();
        let Some(child) = guard.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(None) => true,
            _ => {
                *guard = None;
                false
            }
        }
    }
}

impl Drop for AvahiPublisher {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.child.lock()
            && let Some(mut child) = guard.take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// UI projection & callback coordinator for the Phone Companion overlay and tap-to-approve banner.
pub struct CompanionUiState {
    handle: Option<CompanionServerHandle>,
    avahi: Option<AvahiPublisher>,
    mdns_hostname: String,
    qr_tx: mpsc::UnboundedSender<CompanionQrMsg>,
    qr_rx: mpsc::UnboundedReceiver<CompanionQrMsg>,
    last_qr_url: Option<String>,
    last_qr_image: Option<Image>,
    last_qr_failed: Option<String>,
    displayed_request: Option<String>,
    last_poll: Instant,
    dirty: Arc<AtomicBool>,
    tokio_handle: tokio::runtime::Handle,
}

impl CompanionUiState {
    pub fn new(
        handle: Option<CompanionServerHandle>,
        avahi: Option<AvahiPublisher>,
        mdns_hostname: String,
        dirty: Arc<AtomicBool>,
        tokio_handle: tokio::runtime::Handle,
    ) -> Self {
        let (qr_tx, qr_rx) = mpsc::unbounded_channel();
        Self {
            handle,
            avahi,
            mdns_hostname,
            qr_tx,
            qr_rx,
            last_qr_url: None,
            last_qr_image: None,
            last_qr_failed: None,
            displayed_request: None,
            last_poll: Instant::now() - PERIODIC_REFRESH_INTERVAL,
            dirty,
            tokio_handle,
        }
    }

    /// Read `/etc/hostname` (or fallback `"quack"`) and sanitize to `[a-zA-Z0-9-]`.
    pub fn detect_hostname() -> String {
        let raw = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
        sanitize_hostname(&raw)
    }

    /// Resolve the host authority to embed in QR pairing URLs.
    ///
    /// Prefers the device's LAN IPv4 address over `.local` mDNS so iPhones and
    /// segmented Wi-Fi clients connect immediately without mDNS resolution delays,
    /// falling back to `.local` only when no LAN IPv4 address is available.
    pub fn qr_host(&self) -> String {
        let is_loopback = self
            .handle
            .as_ref()
            .is_some_and(|h| h.local_addr().ip().is_loopback());
        let lan_ip = try_detect_lan_ipv4();
        let avahi_active = self.avahi.as_ref().is_some_and(AvahiPublisher::is_active);
        resolve_qr_host(is_loopback, lan_ip.as_deref(), avahi_active, &self.mdns_hostname)
    }

    fn address_for_snapshot(&self, snap: &CompanionUiSnapshot) -> String {
        let host = self.qr_host();
        let avahi_active = self.avahi.as_ref().is_some_and(AvahiPublisher::is_active);
        format_companion_address(&host, snap.bind_port, avahi_active, &snap.friendly_url)
    }

    fn enqueue_qr_render(&mut self, url: String) {
        self.last_qr_url = Some(url.clone());
        self.last_qr_image = None;
        self.last_qr_failed = None;
        let tx = self.qr_tx.clone();
        let dirty = Arc::clone(&self.dirty);
        self.tokio_handle.spawn(async move {
            let url_for_task = url.clone();
            let encoded = tokio::task::spawn_blocking(move || {
                encode_qr_rgba(&url_for_task, QR_IMAGE_SIZE)
            })
            .await
            .ok()
            .flatten();
            let msg = match encoded {
                Some(qr) => CompanionQrMsg::Ready { url, qr },
                None => CompanionQrMsg::Failed { url },
            };
            let _ = tx.send(msg);
            dirty.store(true, Ordering::Release);
        });
    }

    fn prepare_projection(&mut self, snap: &CompanionUiSnapshot) -> (String, String, Option<Image>) {
        // Resolve the request that was actually drawn, even if the next poll has a new one.
        self.displayed_request = snap.pending_request.as_ref().map(|p| p.request_id.clone());
        if let Some(ref url) = snap.qr_pair_url {
            if self.last_qr_url.as_ref() != Some(url)
                || (self.last_qr_image.is_none() && self.last_qr_failed.is_none())
            {
                self.enqueue_qr_render(url.clone());
            }
        } else if self.last_qr_url.is_some() {
            self.last_qr_url = None;
            self.last_qr_image = None;
            self.last_qr_failed = None;
        }
        let address = self.address_for_snapshot(snap);
        let status = if snap.pending_request.is_some() {
            "Match the 6-digit code in the Quack app".to_string()
        } else if let Some(ref err) = self.last_qr_failed {
            format!("QR unavailable. {err}")
        } else if snap.qr_pair_url.is_none() {
            "Choose New QR to get a fresh code.".to_string()
        } else if snap.paired_count > 0 {
            "Paired · Open Quack on another iPhone to add it".to_string()
        } else {
            "Open Quack on your iPhone on the same Wi-Fi".to_string()
        };
        (address, status, self.last_qr_image.clone())
    }

    /// Wire all 6 `CompanionWindow` callbacks onto `state`.
    pub fn wire_callbacks(state: &Arc<Mutex<Self>>, screen: &impl Screen) {
        if let Some(handle) = &state.lock().unwrap().handle {
            screen.set_companion_display_name(handle.display_name());
        }
        {
            let st = Arc::clone(state);
            let s = screen.clone_handle();
            screen.on_quack_companion_open_requested(move || {
                let projection = {
                    let mut guard = st.lock().unwrap();
                    if let Some(handle) = guard.handle.clone() {
                        let host = guard.qr_host();
                        let snap = handle.start_qr_pairing(&host);
                        let (address, status, qr) = guard.prepare_projection(&snap);
                        Some((snap, address, status, qr))
                    } else {
                        None
                    }
                };
                match projection {
                    Some((snap, address, status, qr)) => {
                        apply_snapshot_to_screen(&s, &snap, &address, &status, qr);
                    }
                    None => {
                        s.set_companion_snapshot(
                            "",
                            "Phone Companion is turned off",
                            0,
                            false,
                            "",
                            "",
                        );
                        s.set_companion_qr(None);
                    }
                }
                s.set_companion_open(true);
            });
        }
        {
            let st = Arc::clone(state);
            let s = screen.clone_handle();
            screen.on_quack_companion_close_requested(move || {
                {
                    let mut guard = st.lock().unwrap();
                    if let Some(ref handle) = guard.handle {
                        handle.clear_qr_pairing();
                    }
                    guard.last_qr_url = None;
                    guard.last_qr_image = None;
                    guard.last_qr_failed = None;
                }
                s.set_companion_open(false);
            });
        }
        {
            let st = Arc::clone(state);
            let s = screen.clone_handle();
            screen.on_quack_companion_rotate_code(move || {
                let projection = {
                    let mut guard = st.lock().unwrap();
                    if let Some(handle) = guard.handle.clone() {
                        let host = guard.qr_host();
                        guard.last_qr_image = None;
                        let snap = handle.start_qr_pairing(&host);
                        let (address, status, qr) = guard.prepare_projection(&snap);
                        Some((snap, address, status, qr))
                    } else {
                        None
                    }
                };
                if let Some((snap, address, status, qr)) = projection {
                    apply_snapshot_to_screen(&s, &snap, &address, &status, qr);
                }
            });
        }
        {
            let st = Arc::clone(state);
            screen.on_quack_companion_approve_pairing(move || {
                let mut guard = st.lock().unwrap();
                if let Some(id) = guard.displayed_request.take()
                    && let Some(handle) = &guard.handle
                {
                    if let Err(err) = handle.approve_pending(&id) {
                        log::warn!("companion approve_pending failed: {err}");
                    }
                    guard.dirty.store(true, Ordering::Release);
                }
            });
        }
        {
            let st = Arc::clone(state);
            screen.on_quack_companion_deny_pairing(move || {
                let mut guard = st.lock().unwrap();
                if let Some(id) = guard.displayed_request.take()
                    && let Some(handle) = &guard.handle
                {
                    if let Err(err) = handle.deny_pending(&id) {
                        log::warn!("companion deny_pending failed: {err}");
                    }
                    guard.dirty.store(true, Ordering::Release);
                }
            });
        }
        {
            let st = Arc::clone(state);
            screen.on_quack_companion_unpair_all(move || {
                let (handle, dirty, tokio_handle) = {
                    let guard = st.lock().unwrap();
                    (
                        guard.handle.clone(),
                        Arc::clone(&guard.dirty),
                        guard.tokio_handle.clone(),
                    )
                };
                if let Some(handle) = handle {
                    tokio_handle.spawn_blocking(move || {
                        if let Err(err) = handle.revoke_all_devices() {
                            log::warn!("companion revoke_all_devices failed: {err}");
                        }
                        dirty.store(true, Ordering::Release);
                    });
                }
            });
        }
    }

    /// Non-blocking UI tick projection. Returns immediately on the fast path when idle.
    /// Poll companion state without blocking the UI thread.
    /// Returns `true` when the companion dirty flag fired (e.g. pairing or AI auth update).
    pub fn poll(&mut self, screen: &impl Screen) -> bool {
        let mut got_qr = false;
        while let Ok(msg) = self.qr_rx.try_recv() {
            match msg {
                CompanionQrMsg::Ready { url, qr } => {
                    if self.last_qr_url.as_ref() == Some(&url) {
                        self.last_qr_image = Some(Image::from_rgba8(qr));
                        self.last_qr_failed = None;
                        got_qr = true;
                    }
                }
                CompanionQrMsg::Failed { url } => {
                    if self.last_qr_url.as_ref() == Some(&url) {
                        self.last_qr_image = None;
                        self.last_qr_failed = Some("Choose New QR to try again.".into());
                        got_qr = true;
                    }
                }
            }
        }

        let was_dirty = self.dirty.swap(false, Ordering::AcqRel);
        let periodic_due = (self.displayed_request.is_some() || screen.get_quack_companion_open())
            && self.last_poll.elapsed() >= PERIODIC_REFRESH_INTERVAL;
        if !was_dirty && !got_qr && !periodic_due {
            return false;
        }
        self.last_poll = Instant::now();

        let Some(handle) = self.handle.clone() else {
            self.displayed_request = None;
            screen.set_companion_snapshot("", "Phone Companion is turned off", 0, false, "", "");
            screen.set_companion_qr(None);
            return was_dirty;
        };

        let snap = handle.snapshot();
        let (address, status, qr) = self.prepare_projection(&snap);
        apply_snapshot_to_screen(screen, &snap, &address, &status, qr);
        was_dirty
    }

    pub fn clear_qr_pairing(&mut self) {
        if let Some(ref handle) = self.handle {
            handle.clear_qr_pairing();
        }
        self.last_qr_url = None;
        self.last_qr_image = None;
        self.last_qr_failed = None;
    }
}

fn apply_snapshot_to_screen(
    screen: &impl Screen,
    snap: &CompanionUiSnapshot,
    address: &str,
    status: &str,
    qr: Option<Image>,
) {
    let (pending_open, pending_device, pending_code) = match &snap.pending_request {
        Some(req) => (
            true,
            req.device_name.as_str(),
            req.verification_code.as_str(),
        ),
        None => (false, "", ""),
    };
    screen.set_companion_snapshot(
        address,
        status,
        snap.paired_count as i32,
        pending_open,
        pending_device,
        pending_code,
    );
    screen.set_companion_qr(qr);
}

fn sanitize_hostname(raw: &str) -> String {
    let mut clean: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    clean = clean.trim_matches('-').to_string();
    while clean.contains("--") {
        clean = clean.replace("--", "-");
    }
    if clean.is_empty() {
        "quack".to_string()
    } else {
        clean
    }
}

fn resolve_qr_host(
    is_loopback: bool,
    lan_ipv4: Option<&str>,
    avahi_active: bool,
    mdns_hostname: &str,
) -> String {
    if is_loopback {
        return "127.0.0.1".to_string();
    }
    if let Some(ip) = lan_ipv4
        .map(str::trim)
        .filter(|ip| !ip.is_empty() && *ip != "127.0.0.1" && *ip != "0.0.0.0")
    {
        return ip.to_string();
    }
    if avahi_active && !mdns_hostname.trim().is_empty() {
        return mdns_fqdn(mdns_hostname);
    }
    "127.0.0.1".to_string()
}

fn format_companion_address(
    qr_host: &str,
    bind_port: u16,
    avahi_active: bool,
    friendly_url: &str,
) -> String {
    let primary = if bind_port == 80 {
        format!("http://{qr_host}")
    } else {
        format!("http://{qr_host}:{bind_port}")
    };
    let friendly = friendly_url.trim();
    if avahi_active && !friendly.is_empty() && !friendly.eq_ignore_ascii_case(&primary) {
        format!("{primary} · {friendly}")
    } else {
        primary
    }
}

pub fn try_detect_lan_ipv4() -> Option<String> {
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
        && sock.connect("1.1.1.1:80").is_ok()
        && let Ok(addr) = sock.local_addr()
    {
        let ip = addr.ip();
        if !ip.is_loopback() && !ip.is_unspecified() {
            return Some(ip.to_string());
        }
    }
    None
}

pub fn detect_lan_ipv4() -> String {
    try_detect_lan_ipv4().unwrap_or_else(|| "127.0.0.1".to_string())
}

pub fn encode_qr_rgba(text: &str, target_size: usize) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let qr = qrcodegen::QrCode::encode_text(text, qrcodegen::QrCodeEcc::Medium).ok()?;
    let side = qr.size().max(1) as usize;
    let quiet = 2usize;
    let total = side + quiet * 2;
    let scale = (target_size / total).max(1);
    let size = target_size.max(total * scale);
    let off = (size - side * scale) / 2;
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(size as u32, size as u32);
    let pixels = buf.make_mut_slice();
    for px in pixels.iter_mut() {
        *px = Rgba8Pixel {
            r: 255,
            g: 255,
            b: 255,
            a: 255,
        };
    }
    for my in 0..side {
        for mx in 0..side {
            if qr.get_module(mx as i32, my as i32) {
                for dy in 0..scale {
                    for dx in 0..scale {
                        let px = off + mx * scale + dx;
                        let py = off + my * scale + dy;
                        pixels[py * size + px] = Rgba8Pixel {
                            r: 0,
                            g: 0,
                            b: 0,
                            a: 255,
                        };
                    }
                }
            }
        }
    }
    Some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_hostname_cleans_and_falls_back() {
        assert_eq!(sanitize_hostname("quack-01\n"), "quack-01");
        assert_eq!(sanitize_hostname("  my_unit!!  "), "my-unit");
        assert_eq!(sanitize_hostname("   "), "quack");
        assert_eq!(sanitize_hostname("---"), "quack");
        assert!(!CompanionUiState::detect_hostname().is_empty());
    }

    #[test]
    fn avahi_publisher_handles_missing_binary_gracefully() {
        let args = AvahiPublisher::build_args("Kitchen\nTest", 8080, "kitchen", "unit-abc123\n");
        assert!(args.iter().any(|a| a == "name=KitchenTest"));
        assert!(args.iter().any(|a| a == "unit_id=unit-abc123"));
        assert!(args.iter().any(|a| a == "v=1"));
        assert!(args.iter().any(|a| a == "path=/"));

        let publisher = AvahiPublisher::spawn("Kitchen\nTest", 8080, "kitchen", "unit-abc123");
        // Drop must never panic whether avahi-publish-service is installed or not.
        let _active = publisher.is_active();
        drop(publisher);
    }

    #[test]
    fn companion_qr_bitmap_is_220x220_with_white_quiet_zone() {
        let qr = encode_qr_rgba("http://192.0.2.10:8080/?pair=0123456789abcdef", QR_IMAGE_SIZE)
            .expect("qr bitmap");
        assert_eq!(qr.width(), 220);
        assert_eq!(qr.height(), 220);
        assert_eq!(
            qr.as_slice()[0],
            Rgba8Pixel {
                r: 255,
                g: 255,
                b: 255,
                a: 255
            }
        );
    }

    #[test]
    fn qr_host_prefers_lan_ipv4_over_mdns_local_and_falls_back_cleanly() {
        let mdns = mdns_fqdn("quack");
        assert_eq!(
            resolve_qr_host(false, Some("192.0.2.42"), true, "quack"),
            "192.0.2.42"
        );
        assert_eq!(resolve_qr_host(false, None, true, "quack"), mdns);
        assert_eq!(
            resolve_qr_host(false, Some("127.0.0.1"), true, "quack"),
            mdns
        );
        assert_eq!(
            resolve_qr_host(true, Some("192.0.2.42"), true, "quack"),
            "127.0.0.1"
        );
        assert_eq!(resolve_qr_host(false, None, false, "quack"), "127.0.0.1");
    }

    #[test]
    fn format_companion_address_displays_both_ip_and_local_when_avahi_active() {
        let mdns = mdns_fqdn("quack");
        let friendly = format!("http://{mdns}:8080");
        assert_eq!(
            format_companion_address("192.0.2.42", 8080, true, &friendly),
            format!("http://192.0.2.42:8080 · {friendly}")
        );
        assert_eq!(
            format_companion_address("192.0.2.42", 8080, false, &friendly),
            "http://192.0.2.42:8080"
        );
        assert_eq!(
            format_companion_address(&mdns, 8080, true, &friendly),
            friendly
        );
    }
}
