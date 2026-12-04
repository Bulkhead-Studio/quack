// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Background Wi-Fi, Bluetooth proxy/BlueZ, and camera shutter probes and caches.

use super::*;

impl<S: Screen> Ui<S> {
    /// The Wi-Fi bars & SSID now and every 15 s (page headers, control center); a fixed 3 in
    /// demo mode. All `iw` subprocess probes run on a background thread so the Slint UI thread
    /// never blocks.
    pub fn start_wifi(&self) {
        if self.opts.demo.is_some() {
            self.screen.set_wifi_level(3);
            return;
        }
        self.trigger_wifi_refresh();
        let ui = self.this.borrow().clone();
        self.wifi_timer
            .start(TimerMode::Repeated, Duration::from_secs(15), move || {
                if let Some(ui) = ui.upgrade() {
                    ui.sync_wifi_from_cache();
                    ui.trigger_wifi_refresh();
                }
            });
    }

    /// Spawn a background probe for `wlan0` SSID + signal bars, `btproxy.service` / BlueZ, and
    /// camera lens shutter (coalesced via `AtomicBool`), then schedule a lightweight UI-thread
    /// cache sync without ever blocking the UI thread.
    pub(super) fn trigger_wifi_refresh(&self) {
        if self.opts.demo.is_some() {
            return;
        }
        if self.wifi_cache.try_start_refresh() {
            let cache = Arc::clone(&self.wifi_cache);
            let spawn_res = std::thread::Builder::new()
                .name("quack-wifi-probe".into())
                .spawn(move || {
                    let ssid = wifi_ssid("wlan0");
                    let level = wifi_level("wlan0").unwrap_or(-1);
                    cache.finish_refresh(ssid, level);
                });
            if spawn_res.is_err() {
                self.wifi_cache.abort_refresh();
            }
        }
        if self.bt_cache.try_start_refresh() {
            let bt_cache = Arc::clone(&self.bt_cache);
            let probe_camera = self.camera;
            let spawn_res = std::thread::Builder::new()
                .name("quack-hw-probe".into())
                .spawn(move || {
                    let bt = probe_bt_status();
                    let covered = if probe_camera {
                        probe_lens_covered()
                    } else {
                        None
                    };
                    bt_cache.finish_refresh(bt, covered);
                });
            if spawn_res.is_err() {
                self.bt_cache.abort_refresh();
            }
        }
        let ui = self.this.borrow().clone();
        self.wifi_sync_timer
            .start(TimerMode::SingleShot, Duration::from_millis(180), move || {
                if let Some(ui) = ui.upgrade() {
                    ui.sync_wifi_from_cache();
                }
            });
    }

    /// Apply any newer background Wi-Fi, Bluetooth proxy, or camera shutter results onto the UI thread.
    pub(super) fn sync_wifi_from_cache(&self) {
        let wifi_rev = self.wifi_cache.revision();
        let bt_rev = self.bt_cache.revision();
        let wifi_changed = wifi_rev != self.wifi_seen_rev.get();
        let bt_changed = bt_rev != self.bt_seen_rev.get();
        if !wifi_changed && !bt_changed {
            return;
        }
        if wifi_changed {
            self.wifi_seen_rev.set(wifi_rev);
            *self.wifi_name.borrow_mut() = self.wifi_cache.ssid();
            self.screen.set_wifi_level(self.wifi_cache.level());
        }
        if bt_changed {
            self.bt_seen_rev.set(bt_rev);
        }
        if self.screen.get_control_open() {
            self.refresh_control();
        }
        if wifi_changed && self.screen.get_page() == "setup" {
            self.refresh_desk();
        }
    }
}

/// The Wi-Fi signal as bars (`iw dev <if> link`, no privilege needed): 0 not connected, else
/// 1..4 from the signal in dBm; None without `iw`.
pub(super) fn wifi_level(interface: &str) -> Option<i32> {
    let mut cmd = std::process::Command::new("/usr/sbin/iw");
    crate::airplay::apply_safe_subprocess_env(&mut cmd, &[]);
    let out = cmd
        .args(["dev", interface, "link"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    Some(parse_wifi_level(&String::from_utf8_lossy(&out.stdout)))
}

/// Bars from `iw dev <if> link`: "Not connected." → 0; "signal: -61 dBm" → 3.
pub fn parse_wifi_level(text: &str) -> i32 {
    let dbm = text.lines().find_map(|l| {
        l.trim()
            .strip_prefix("signal:")
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse::<i32>().ok())
    });
    match dbm {
        None => 0,
        Some(d) if d >= -55 => 4,
        Some(d) if d >= -65 => 3,
        Some(d) if d >= -75 => 2,
        Some(_) => 1,
    }
}

/// Background-refreshed cache for Wi-Fi SSID and signal strength so the Slint UI thread
/// never calls `std::process::Command::output()` synchronously (e.g. during live top-edge pull).
pub(super) struct WifiCache {
    pub(super) ssid: Mutex<Option<String>>,
    pub(super) level: AtomicI32,
    pub(super) refreshing: AtomicBool,
    pub(super) revision: AtomicU64,
}

impl WifiCache {
    pub(super) fn new() -> Self {
        Self {
            ssid: Mutex::new(None),
            level: AtomicI32::new(-1),
            refreshing: AtomicBool::new(false),
            revision: AtomicU64::new(0),
        }
    }

    pub(super) fn try_start_refresh(&self) -> bool {
        self.refreshing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub(super) fn finish_refresh(&self, ssid: Option<String>, level: i32) {
        if let Ok(mut guard) = self.ssid.lock() {
            *guard = ssid;
        }
        self.level.store(level, Ordering::Release);
        self.revision.fetch_add(1, Ordering::AcqRel);
        self.refreshing.store(false, Ordering::Release);
    }

    pub(super) fn abort_refresh(&self) {
        self.refreshing.store(false, Ordering::Release);
    }

    pub(super) fn ssid(&self) -> Option<String> {
        self.ssid.lock().ok().and_then(|g| g.clone())
    }

    pub(super) fn level(&self) -> i32 {
        self.level.load(Ordering::Acquire)
    }

    pub(super) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }
}

/// Live Bluetooth backend status probed off the UI thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BtStatus {
    /// Neither `btproxy.service` nor BlueZ is installed/present on this host.
    Absent,
    /// `yuzi-co/btproxy` (`btproxy.service`) is installed on this device.
    BtProxy { active: bool },
    /// Standard BlueZ Bluetooth adapter is present.
    BlueZ { active: bool },
}

impl BtStatus {
    pub(super) fn to_u8(self) -> u8 {
        match self {
            BtStatus::Absent => 0,
            BtStatus::BtProxy { active: false } => 1,
            BtStatus::BtProxy { active: true } => 2,
            BtStatus::BlueZ { active: false } => 3,
            BtStatus::BlueZ { active: true } => 4,
        }
    }

    pub(super) fn from_u8(v: u8) -> Self {
        match v {
            1 => BtStatus::BtProxy { active: false },
            2 => BtStatus::BtProxy { active: true },
            3 => BtStatus::BlueZ { active: false },
            4 => BtStatus::BlueZ { active: true },
            _ => BtStatus::Absent,
        }
    }
}

/// Lock-free background-refreshed cache for Bluetooth proxy (`btproxy.service`) / BlueZ status
/// and camera lens shutter state so opening or dragging the Control Tray has 0 ms UI-thread I/O.
pub(super) struct BtProxyCache {
    pub(super) status: AtomicU8,
    /// 0 = unknown (`None`), 1 = open (`Some(false)`), 2 = covered (`Some(true)`).
    pub(super) lens: AtomicU8,
    pub(super) refreshing: AtomicBool,
    pub(super) revision: AtomicU64,
}

impl BtProxyCache {
    pub(super) fn new() -> Self {
        Self {
            status: AtomicU8::new(BtStatus::Absent.to_u8()),
            lens: AtomicU8::new(0),
            refreshing: AtomicBool::new(false),
            revision: AtomicU64::new(0),
        }
    }

    pub(super) fn try_start_refresh(&self) -> bool {
        self.refreshing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub(super) fn finish_refresh(&self, status: BtStatus, lens_covered: Option<bool>) {
        self.status.store(status.to_u8(), Ordering::Release);
        let lens_val = match lens_covered {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        };
        self.lens.store(lens_val, Ordering::Release);
        self.revision.fetch_add(1, Ordering::AcqRel);
        self.refreshing.store(false, Ordering::Release);
    }

    pub(super) fn abort_refresh(&self) {
        self.refreshing.store(false, Ordering::Release);
    }

    pub(super) fn status(&self) -> BtStatus {
        BtStatus::from_u8(self.status.load(Ordering::Acquire))
    }

    pub(super) fn lens_covered(&self) -> Option<bool> {
        match self.lens.load(Ordering::Acquire) {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        }
    }

    pub(super) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }
}

pub(super) fn systemd_service_active(unit: &str) -> bool {
    let mut cmd = std::process::Command::new("systemctl");
    crate::airplay::apply_safe_subprocess_env(&mut cmd, &[]);
    cmd.args(["is-active", "--quiet", unit])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Probes `btproxy.service` (Unit 01 kernel-HCI proxy) or BlueZ off the UI thread.
pub(super) fn probe_bt_status() -> BtStatus {
    let btproxy_installed = Path::new("/etc/systemd/system/btproxy.service").exists()
        || Path::new("/usr/lib/systemd/system/btproxy.service").exists()
        || Path::new("/lib/systemd/system/btproxy.service").exists()
        || Path::new("/etc/btproxy/config.json").exists();
    if btproxy_installed {
        return BtStatus::BtProxy {
            active: systemd_service_active("btproxy.service"),
        };
    }
    let has_hci = std::fs::read_dir("/sys/class/bluetooth")
        .ok()
        .is_some_and(|mut rd| rd.next().is_some());
    let bluez_installed = Path::new("/usr/lib/systemd/system/bluetooth.service").exists()
        || Path::new("/lib/systemd/system/bluetooth.service").exists();
    if has_hci && bluez_installed {
        return BtStatus::BlueZ {
            active: systemd_service_active("bluetooth.service"),
        };
    }
    BtStatus::Absent
}

/// Reads the camera shutter state off the UI thread: prefers the `quack-camera-gate` tmpfs file
/// (`/run/quack-camera/shutter`), falling back to the evdev `SW_CAMERA_LENS_COVER` ioctl.
pub(super) fn probe_lens_covered() -> Option<bool> {
    if let Ok(raw) = std::fs::read_to_string("/run/quack-camera/shutter") {
        match raw.trim() {
            "closed" => return Some(true),
            "open" => return Some(false),
            _ => {}
        }
    }
    crate::ui::camera::lens_covered()
}

/// The network a Wi-Fi interface is on (`iw dev <if> info`: nl80211 GET_INTERFACE, no privilege
/// needed); None without `iw` or a network. Called only from background threads.
pub(super) fn wifi_ssid(interface: &str) -> Option<String> {
    let mut cmd = std::process::Command::new("/usr/sbin/iw");
    crate::airplay::apply_safe_subprocess_env(&mut cmd, &[]);
    let out = cmd
        .args(["dev", interface, "info"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    parse_ssid(&String::from_utf8_lossy(&out.stdout))
}

/// The `ssid` line of `iw dev <if> info`.
pub(super) fn parse_ssid(info: &str) -> Option<String> {
    info.lines()
        .find_map(|l| l.trim().strip_prefix("ssid "))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}
