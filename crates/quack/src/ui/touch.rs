// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! The touch screen without libinput: a thread reads the evdev device (multi-touch slot 0 or
//! the single-touch axes), turns it into press/move/release in the landscape screen's
//! coordinates (the same rotation as the picture) and the UI thread hands them to Slint with
//! `Window::dispatch_event`. Works with every renderer (our fbdev platform has no input of
//! its own, and Slint's linuxkms backend is built without libinput: the device image has no
//! libinput).

use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use super::orientation::SharedOrientation;

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_ABS: u16 = 3;
const SYN_REPORT: u16 = 0;
const SYN_DROPPED: u16 = 3;
const BTN_TOUCH: u16 = 0x14a;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_TOUCH_MAJOR: u16 = 0x30;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;

// Tuned for 800x1280 / 1280x800 logical pixels at ~60-120 Hz sampling.
// `ONE_EURO_BETA = 0.06` keeps slow/stationary jitter cutoff low (~2.5 Hz) while opening rapidly
// to ~38+ Hz at 600 px/s (~4 ms filter lag) so the 10 ms prediction yields net positive lead
// (~+6 ms) ahead of raw coordinates during normal Control Tray and slider drags.
pub const TAP_DEADBAND_PX: f32 = 3.5;
pub const ONE_EURO_MIN_CUTOFF: f32 = 2.5;
pub const ONE_EURO_BETA: f32 = 0.06;
pub const ONE_EURO_D_CUTOFF: f32 = 1.0;
pub const PREDICT_LEAD_SECS: f32 = 0.010;
pub const PREDICT_MIN_SPEED_PX_S: f32 = 60.0;
pub const PREDICT_FULL_SPEED_PX_S: f32 = 200.0;
pub const PREDICT_MAX_OFFSET_PX: f32 = 18.0;
pub const VEL_SMOOTH_ALPHA: f32 = 0.45;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TouchKind {
    Down,
    Move,
    Up,
}

/// A touch in the landscape screen's logical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TouchEvent {
    pub kind: TouchKind,
    pub x: f32,
    pub y: f32,
}

const fn ioc_read(nr: u64, size: u64) -> u64 {
    (2 << 30) | (size << 16) | ((b'E' as u64) << 8) | nr
}

#[repr(C)]
#[derive(Default, Debug, Clone, Copy)]
pub struct AbsInfo {
    pub value: i32,
    pub minimum: i32,
    pub maximum: i32,
    pub fuzz: i32,
    pub flat: i32,
    pub resolution: i32,
}

fn abs_info(fd: i32, code: u16) -> Option<AbsInfo> {
    let mut info = AbsInfo::default();
    let req = ioc_read(0x40 + code as u64, std::mem::size_of::<AbsInfo>() as u64);
    // SAFETY: EVIOCGABS writes one input_absinfo into the struct passed.
    let r = unsafe { libc::ioctl(fd, req as _, &mut info) };
    (r == 0 && info.maximum > info.minimum).then_some(info)
}

fn has_ev_bit<const N: usize>(fd: i32, ev_type: u16, code: u16) -> bool {
    let idx = (code / 8) as usize;
    if idx >= N {
        return false;
    }
    let mut bits = [0u8; N];
    let req = ioc_read(0x20 + ev_type as u64, N as u64);
    // SAFETY: EVIOCGBIT writes at most `N` bytes into `bits`.
    let r = unsafe { libc::ioctl(fd, req as _, bits.as_mut_ptr()) };
    r >= 0 && bits[idx] & (1 << (code % 8)) != 0
}

fn has_abs(fd: i32, code: u16) -> bool {
    has_ev_bit::<8>(fd, EV_ABS, code)
}

fn has_key(fd: i32, code: u16) -> bool {
    has_ev_bit::<96>(fd, EV_KEY, code)
}

/// The first `/dev/input/event*` with multi-touch position axes, falling back to the first
/// single-touch device with `ABS_X`, `ABS_Y`, and `BTN_TOUCH`.
pub fn find_device() -> Option<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir("/dev/input")
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("event"))
        })
        .collect();
    v.sort();
    if let Some(mt_dev) = v.iter().find(|p| {
        std::fs::File::open(p).is_ok_and(|f| has_abs(f.as_raw_fd(), ABS_MT_POSITION_X))
    }) {
        return Some(mt_dev.clone());
    }
    v.into_iter().find(|p| {
        std::fs::File::open(p).is_ok_and(|f| {
            let fd = f.as_raw_fd();
            has_abs(fd, ABS_X) && has_abs(fd, ABS_Y) && has_key(fd, BTN_TOUCH)
        })
    })
}

/// Collapses any consecutive run of [`TouchKind::Move`] events down to only the last
/// `Move` in that run while preserving every `Down`, `Up`, and their exact relative order.
pub fn coalesce_events(events: Vec<TouchEvent>) -> Vec<TouchEvent> {
    let mut out = Vec::with_capacity(events.len());
    for ev in events {
        if ev.kind == TouchKind::Move
            && out
                .last()
                .is_some_and(|prev: &TouchEvent| prev.kind == TouchKind::Move)
        {
            if let Some(last) = out.last_mut() {
                *last = ev;
            }
        } else {
            out.push(ev);
        }
    }
    out
}

#[derive(Debug, Clone, Copy, Default)]
struct OneEuroAxis {
    x_hat: f32,
    dx_hat: f32,
    initialized: bool,
}

impl OneEuroAxis {
    fn reset(&mut self, x: f32) {
        self.x_hat = x;
        self.dx_hat = 0.0;
        self.initialized = true;
    }

    fn smoothing_factor(dt: f32, cutoff: f32) -> f32 {
        let r = 2.0 * std::f32::consts::PI * cutoff * dt;
        r / (r + 1.0)
    }

    fn filter(&mut self, x: f32, dt: f32) -> f32 {
        if !self.initialized {
            self.reset(x);
            return x;
        }
        let dx = (x - self.x_hat) / dt;
        let a_d = Self::smoothing_factor(dt, ONE_EURO_D_CUTOFF);
        self.dx_hat = a_d * dx + (1.0 - a_d) * self.dx_hat;
        let cutoff = ONE_EURO_MIN_CUTOFF + ONE_EURO_BETA * self.dx_hat.abs();
        let a = Self::smoothing_factor(dt, cutoff);
        self.x_hat = a * x + (1.0 - a) * self.x_hat;
        self.x_hat
    }
}

fn clamp_dt_secs(prev_ts_us: u64, ts_us: u64) -> f32 {
    if ts_us <= prev_ts_us {
        1.0 / 120.0
    } else {
        let dt = (ts_us - prev_ts_us) as f32 * 1e-6;
        dt.clamp(0.001, 0.1)
    }
}

/// One-Euro adaptive low-pass filter, tap deadband, and clamped drag predictor for raw touch
/// samples in logical pixels.
#[derive(Debug, Clone, Default)]
pub struct TouchProcessor {
    active: bool,
    dragging: bool,
    anchor_x: f32,
    anchor_y: f32,
    last_fx: f32,
    last_fy: f32,
    vx: f32,
    vy: f32,
    move_samples: u32,
    last_ts_us: u64,
    filter_x: OneEuroAxis,
    filter_y: OneEuroAxis,
}

impl TouchProcessor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Processes one raw [`TouchKind`] sample at `(x, y)` with kernel timestamp `ts_us` (in
    /// microseconds) and logical viewport `bounds = (width, height)`.
    pub fn process(
        &mut self,
        kind: TouchKind,
        x: f32,
        y: f32,
        ts_us: u64,
        bounds: (f32, f32),
    ) -> Option<TouchEvent> {
        let max_x = bounds.0.max(0.0);
        let max_y = bounds.1.max(0.0);
        match kind {
            TouchKind::Down => {
                self.active = true;
                self.dragging = false;
                self.anchor_x = x;
                self.anchor_y = y;
                self.last_fx = x;
                self.last_fy = y;
                self.vx = 0.0;
                self.vy = 0.0;
                self.move_samples = 0;
                self.last_ts_us = ts_us;
                self.filter_x.reset(x);
                self.filter_y.reset(y);
                Some(TouchEvent {
                    kind: TouchKind::Down,
                    x,
                    y,
                })
            }
            TouchKind::Move => {
                if !self.active {
                    return None;
                }
                if !self.dragging {
                    if (x - self.anchor_x).hypot(y - self.anchor_y) < TAP_DEADBAND_PX {
                        return None;
                    }
                    self.dragging = true;
                }
                let dt = clamp_dt_secs(self.last_ts_us, ts_us);
                self.last_ts_us = ts_us;
                let fx = self.filter_x.filter(x, dt);
                let fy = self.filter_y.filter(y, dt);
                if self.move_samples == 0 {
                    self.vx = 0.0;
                    self.vy = 0.0;
                } else {
                    let inst_vx = (fx - self.last_fx) / dt;
                    let inst_vy = (fy - self.last_fy) / dt;
                    self.vx = VEL_SMOOTH_ALPHA * inst_vx + (1.0 - VEL_SMOOTH_ALPHA) * self.vx;
                    self.vy = VEL_SMOOTH_ALPHA * inst_vy + (1.0 - VEL_SMOOTH_ALPHA) * self.vy;
                }
                self.move_samples = self.move_samples.saturating_add(1);
                self.last_fx = fx;
                self.last_fy = fy;

                let (px, py) = if self.move_samples >= 2 {
                    let speed = self.vx.hypot(self.vy);
                    if speed > PREDICT_MIN_SPEED_PX_S {
                        let ramp = ((speed - PREDICT_MIN_SPEED_PX_S)
                            / (PREDICT_FULL_SPEED_PX_S - PREDICT_MIN_SPEED_PX_S))
                            .clamp(0.0, 1.0);
                        let lead = PREDICT_LEAD_SECS * ramp;
                        let mut ox = self.vx * lead;
                        let mut oy = self.vy * lead;
                        let mag = ox.hypot(oy);
                        if mag > PREDICT_MAX_OFFSET_PX {
                            let s = PREDICT_MAX_OFFSET_PX / mag;
                            ox *= s;
                            oy *= s;
                        }
                        ((fx + ox).clamp(0.0, max_x), (fy + oy).clamp(0.0, max_y))
                    } else {
                        (fx.clamp(0.0, max_x), fy.clamp(0.0, max_y))
                    }
                } else {
                    (fx.clamp(0.0, max_x), fy.clamp(0.0, max_y))
                };
                Some(TouchEvent {
                    kind: TouchKind::Move,
                    x: px,
                    y: py,
                })
            }
            TouchKind::Up => {
                if !self.active {
                    return None;
                }
                let (ux, uy) = if !self.dragging {
                    (self.anchor_x, self.anchor_y)
                } else {
                    (
                        self.last_fx.clamp(0.0, max_x),
                        self.last_fy.clamp(0.0, max_y),
                    )
                };
                self.active = false;
                self.dragging = false;
                self.move_samples = 0;
                self.vx = 0.0;
                self.vy = 0.0;
                Some(TouchEvent {
                    kind: TouchKind::Up,
                    x: ux,
                    y: uy,
                })
            }
        }
    }
}

/// Pure Linux `evdev` touch state machine handling multi-touch slot-0 isolation, single-touch
/// fallback, `SYN_DROPPED` ring-buffer overrun recovery, and optional `ABS_MT_TOUCH_MAJOR` palm
/// rejection.
#[derive(Debug, Clone)]
pub struct EvdevParser {
    mt: bool,
    cx: u16,
    cy: u16,
    ix: AbsInfo,
    iy: AbsInfo,
    palm_major_threshold: Option<i32>,
    slot: i32,
    x: i32,
    y: i32,
    down: bool,
    was_down: bool,
    moved: bool,
    palm_active: bool,
    dropped: bool,
    processor: TouchProcessor,
}

impl EvdevParser {
    pub fn new(
        mt: bool,
        cx: u16,
        cy: u16,
        ix: AbsInfo,
        iy: AbsInfo,
        palm_major_threshold: Option<i32>,
    ) -> Self {
        Self {
            mt,
            cx,
            cy,
            ix,
            iy,
            palm_major_threshold,
            slot: 0,
            x: ix.value,
            y: iy.value,
            down: false,
            was_down: false,
            moved: false,
            palm_active: false,
            dropped: false,
            processor: TouchProcessor::new(),
        }
    }

    pub fn palm_threshold_from_info(info: AbsInfo) -> Option<i32> {
        if info.maximum <= info.minimum {
            return None;
        }
        Some(if info.resolution > 0 {
            info.resolution.saturating_mul(28)
        } else {
            (info.minimum as i64 + (info.maximum as i64 - info.minimum as i64) * 3 / 4) as i32
        })
    }

    fn map_current(&self, rotation: u32, lw: f32, lh: f32) -> (f32, f32) {
        let span_x = (self.ix.maximum - self.ix.minimum).max(1) as f32;
        let span_y = (self.iy.maximum - self.iy.minimum).max(1) as f32;
        let u = (self.x - self.ix.minimum) as f32 / span_x;
        let v = (self.y - self.iy.minimum) as f32 / span_y;
        map(u, v, rotation, lw, lh)
    }

    /// Feeds one `input_event` record and emits a processed [`TouchEvent`] on `SYN_REPORT`
    /// (or an immediate synthetic `Up` on `SYN_DROPPED` if a touch was active).
    pub fn feed(
        &mut self,
        kind: u16,
        code: u16,
        value: i32,
        ts_us: u64,
        rotation: u32,
        logical_size: (u32, u32),
    ) -> Option<TouchEvent> {
        if (kind, code) == (EV_SYN, SYN_DROPPED) {
            self.dropped = true;
            self.slot = 0;
            if self.was_down {
                self.was_down = false;
                self.down = false;
                self.moved = false;
                self.palm_active = false;
                let (lw, lh) = (logical_size.0 as f32, logical_size.1 as f32);
                let (lx, ly) = self.map_current(rotation, lw, lh);
                return self
                    .processor
                    .process(TouchKind::Up, lx, ly, ts_us, (lw, lh));
            }
            self.down = false;
            self.moved = false;
            self.palm_active = false;
            return None;
        }

        if self.dropped {
            if (kind, code) == (EV_SYN, SYN_REPORT) {
                self.dropped = false;
            }
            return None;
        }

        match (kind, code) {
            (EV_ABS, ABS_MT_SLOT) => {
                self.slot = value;
            }
            (EV_ABS, c) if c == self.cx && (!self.mt || self.slot == 0) => {
                self.x = value;
                self.moved = true;
            }
            (EV_ABS, c) if c == self.cy && (!self.mt || self.slot == 0) => {
                self.y = value;
                self.moved = true;
            }
            (EV_ABS, ABS_MT_TRACKING_ID) if self.mt && self.slot == 0 => {
                self.down = value >= 0;
                if !self.down {
                    self.palm_active = false;
                }
            }
            (EV_ABS, ABS_MT_TOUCH_MAJOR) if self.mt && self.slot == 0 => {
                if self.palm_major_threshold.is_some_and(|th| value > th) {
                    self.palm_active = true;
                }
            }
            (EV_KEY, BTN_TOUCH) if !self.mt => {
                self.down = value != 0;
            }
            (EV_SYN, SYN_REPORT) => {
                let eff_down = self.down && !self.palm_active;
                let (lw, lh) = (logical_size.0 as f32, logical_size.1 as f32);
                let (lx, ly) = self.map_current(rotation, lw, lh);
                let raw_kind = match (self.was_down, eff_down) {
                    (false, true) => Some(TouchKind::Down),
                    (true, false) => Some(TouchKind::Up),
                    (true, true) if self.moved => Some(TouchKind::Move),
                    _ => None,
                };
                self.was_down = eff_down;
                self.moved = false;
                return raw_kind.and_then(|k| {
                    self.processor
                        .process(k, lx, ly, ts_us, (lw, lh))
                });
            }
            _ => {}
        }
        None
    }
}

/// Normalized panel coordinates (0..1) → landscape logical pixels, for a picture turned by
/// `rotation` degrees clockwise onto the panel.
pub fn map(u: f32, v: f32, rotation: u32, w: f32, h: f32) -> (f32, f32) {
    let (u, v) = (u.clamp(0.0, 1.0), v.clamp(0.0, 1.0));
    match rotation {
        90 => (v * w, (1.0 - u) * h),
        180 => ((1.0 - u) * w, (1.0 - v) * h),
        270 => ((1.0 - v) * w, u * h),
        _ => (u * w, v * h),
    }
}

/// Inverse of [`map`]: logical `(lx, ly)` in `0..w × 0..h` → normalized physical panel `(u, v)`
/// in `0..1`, used by kernel `evdev` QA touch injection across `0°`/`90°`/`180°`/`270°` rotations.
pub fn unmap(lx: f32, ly: f32, rotation: u32, w: f32, h: f32) -> (f32, f32) {
    let nx = (lx / w.max(1.0)).clamp(0.0, 1.0);
    let ny = (ly / h.max(1.0)).clamp(0.0, 1.0);
    match rotation {
        90 => (1.0 - ny, nx),
        180 => (1.0 - nx, 1.0 - ny),
        270 => (ny, 1.0 - nx),
        _ => (nx, ny),
    }
}

/// Coalesced event-driven wake handle bridging the `"touch"` evdev thread and the Slint UI loop.
#[derive(Clone, Default)]
pub struct TouchWakeHandle {
    pending: Arc<AtomicBool>,
    callback: Arc<Mutex<Option<Box<dyn Fn() + Send + Sync>>>>,
}

impl TouchWakeHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers the UI-thread wakeup callback (e.g. `slint::invoke_from_event_loop`).
    /// Fires immediately if a touch arrived before registration.
    pub fn set_callback(&self, cb: Box<dyn Fn() + Send + Sync>) {
        let mut guard = self.callback.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(cb);
        if self.pending.load(Ordering::SeqCst) {
            if let Some(f) = guard.as_ref() {
                f();
            }
        }
    }

    /// Fires the wakeup callback on the `false -> true` transition so rapid 120 Hz touch
    /// bursts coalesce into a single immediate event-loop wake.
    pub fn notify(&self) {
        if !self.pending.swap(true, Ordering::SeqCst) {
            let guard = self.callback.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(f) = guard.as_ref() {
                f();
            }
        }
    }

    /// Resets the coalescing gate immediately before draining the touch channel on the UI thread.
    pub fn clear_pending(&self) {
        self.pending.store(false, Ordering::SeqCst);
    }

    pub fn is_pending(&self) -> bool {
        self.pending.load(Ordering::SeqCst)
    }
}

fn try_touch_realtime() {
    let param = libc::sched_param { sched_priority: 5 };
    // SAFETY: `pthread_self()` is valid on the calling thread; `param` is a plain POD struct.
    let rc = unsafe { libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_FIFO, &param) };
    if rc == 0 {
        log::info!("touch: SCHED_FIFO 5 granted");
    } else {
        log::debug!(
            "touch: SCHED_FIFO 5 refused ({}), running with normal priority",
            std::io::Error::from_raw_os_error(rc)
        );
    }
}

/// Starts the reader thread with a fixed rotation (legacy helper).
pub fn spawn(
    path: &Path,
    rotation: u32,
    tx: Sender<TouchEvent>,
    wake: impl Fn() + Send + 'static,
) -> Result<PathBuf, String> {
    let (panel_w, panel_h) = if rotation % 180 == 90 {
        (800, 1280)
    } else {
        (1280, 800)
    };
    spawn_shared(
        path,
        SharedOrientation::new(panel_w, panel_h, rotation as u16),
        tx,
        wake,
    )
}

/// Starts the reader thread driven by a lock-free [`SharedOrientation`] so runtime rotation
/// realigns touch coordinates on the very next `SYN_REPORT`.
pub fn spawn_shared(
    path: &Path,
    orientation: SharedOrientation,
    tx: Sender<TouchEvent>,
    wake: impl Fn() + Send + 'static,
) -> Result<PathBuf, String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let fd = file.as_raw_fd();
    let mt = has_abs(fd, ABS_MT_POSITION_X);
    let (cx, cy) = if mt {
        (ABS_MT_POSITION_X, ABS_MT_POSITION_Y)
    } else {
        (ABS_X, ABS_Y)
    };
    let (ix, iy) = match (abs_info(fd, cx), abs_info(fd, cy)) {
        (Some(x), Some(y)) => (x, y),
        _ => return Err(format!("{}: no absolute position axes", path.display())),
    };
    let palm_major_threshold = if mt {
        abs_info(fd, ABS_MT_TOUCH_MAJOR).and_then(EvdevParser::palm_threshold_from_info)
    } else {
        None
    };
    log::info!(
        "touch: {} ({}), x {}..{}, y {}..{}, initial rotation {}°, palm_th={:?}",
        path.display(),
        if mt { "multi-touch" } else { "single-touch" },
        ix.minimum,
        ix.maximum,
        iy.minimum,
        iy.maximum,
        orientation.rotation_deg(),
        palm_major_threshold
    );
    let mut parser = EvdevParser::new(mt, cx, cy, ix, iy, palm_major_threshold);
    let p = path.to_path_buf();
    std::thread::Builder::new()
        .name("touch".into())
        .spawn(move || {
            try_touch_realtime();
            let mut buf = [0u8; 24 * 64];
            loop {
                let n = match file.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                for ev in buf[..n].chunks_exact(24) {
                    let sec = i64::from_ne_bytes(ev[0..8].try_into().unwrap());
                    let usec = i64::from_ne_bytes(ev[8..16].try_into().unwrap());
                    let ts_us = (sec.max(0) as u64)
                        .saturating_mul(1_000_000)
                        .saturating_add(usec.max(0) as u64);
                    let kind = u16::from_ne_bytes([ev[16], ev[17]]);
                    let code = u16::from_ne_bytes([ev[18], ev[19]]);
                    let value = i32::from_ne_bytes([ev[20], ev[21], ev[22], ev[23]]);
                    let rotation = orientation.rotation_deg() as u32;
                    let logical_size = orientation.logical_size();
                    if let Some(touch_ev) =
                        parser.feed(kind, code, value, ts_us, rotation, logical_size)
                    {
                        if tx.send(touch_ev).is_err() {
                            return;
                        }
                        wake();
                    }
                }
            }
            log::warn!("touch: {} closed", p.display());
        })
        .map_err(|e| format!("touch thread: {e}"))?;
    Ok(path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotations_map_the_corners() {
        // The panel's top-left corner, turned 90 degrees clockwise, is the screen's bottom-left.
        assert_eq!(map(0.0, 0.0, 90, 1280.0, 800.0), (0.0, 800.0));
        assert_eq!(map(1.0, 0.0, 90, 1280.0, 800.0), (0.0, 0.0));
        assert_eq!(map(0.0, 1.0, 270, 1280.0, 800.0), (0.0, 0.0));
        assert_eq!(map(0.5, 0.5, 180, 1280.0, 800.0), (640.0, 400.0));
        assert_eq!(map(0.25, 0.75, 0, 1280.0, 800.0), (320.0, 600.0));
    }

    #[test]
    fn unmap_is_exact_inverse_of_map_across_all_rotations() {
        for (rot, w, h) in [(0, 800.0, 1280.0), (90, 1280.0, 800.0), (180, 800.0, 1280.0), (270, 1280.0, 800.0)] {
            for (lx, ly) in [(0.0, 0.0), (w * 0.5, h * 0.5), (140.0, 20.0), (w - 1.0, h - 1.0)] {
                let (u, v) = unmap(lx, ly, rot, w, h);
                let (rx, ry) = map(u, v, rot, w, h);
                assert!(
                    (rx - lx).abs() < 0.01 && (ry - ly).abs() < 0.01,
                    "rot={rot} ({lx},{ly}) -> ({u},{v}) -> ({rx},{ry})"
                );
            }
        }
    }

    #[test]
    fn ioctl_numbers() {
        // EVIOCGABS(ABS_MT_POSITION_X) and EVIOCGBIT(EV_ABS, 8) as in <linux/input.h>.
        assert_eq!(ioc_read(0x40 + 0x35, 24), 0x80184575);
        assert_eq!(ioc_read(0x20 + 3, 8), 0x80084523);
    }

    #[test]
    fn coalesced_wake_gating_fires_without_dropping_notifications() {
        use std::sync::atomic::AtomicUsize;

        let wake = TouchWakeHandle::new();
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        wake.set_callback(Box::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        }));

        // Rapid burst of 10 events before drain coalesces to 1 wake.
        for _ in 0..10 {
            wake.notify();
        }
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert!(wake.is_pending());

        // Clearing pending before drain allows the next burst to wake again.
        wake.clear_pending();
        assert!(!wake.is_pending());
        wake.notify();
        wake.notify();
        assert_eq!(wakes.load(Ordering::SeqCst), 2);

        // Concurrent producer + consumer channel drain never loses an event.
        wake.clear_pending();
        let (tx, rx) = std::sync::mpsc::channel::<usize>();
        let (wake_tx, wake_rx) = std::sync::mpsc::channel::<()>();
        let wake_prod = wake.clone();
        wake.set_callback(Box::new(move || {
            let _ = wake_tx.send(());
        }));
        let producer = std::thread::spawn(move || {
            for i in 0..500 {
                tx.send(i).unwrap();
                wake_prod.notify();
                if i % 37 == 0 {
                    std::thread::yield_now();
                }
            }
        });
        let mut received = Vec::new();
        while received.len() < 500 {
            let _ = wake_rx.recv_timeout(std::time::Duration::from_millis(50));
            wake.clear_pending();
            while let Ok(v) = rx.try_recv() {
                received.push(v);
            }
        }
        producer.join().unwrap();
        assert_eq!(received.len(), 500);
        assert_eq!(received[0], 0);
        assert_eq!(received[499], 499);
    }

    fn abs_range(min: i32, max: i32) -> AbsInfo {
        AbsInfo {
            value: min,
            minimum: min,
            maximum: max,
            fuzz: 0,
            flat: 0,
            resolution: 0,
        }
    }

    #[test]
    fn coalesce_events_collapses_moves_and_preserves_edges() {
        let burst = vec![
            TouchEvent {
                kind: TouchKind::Down,
                x: 10.0,
                y: 20.0,
            },
            TouchEvent {
                kind: TouchKind::Move,
                x: 11.0,
                y: 21.0,
            },
            TouchEvent {
                kind: TouchKind::Move,
                x: 12.0,
                y: 22.0,
            },
            TouchEvent {
                kind: TouchKind::Move,
                x: 13.0,
                y: 23.0,
            },
            TouchEvent {
                kind: TouchKind::Up,
                x: 13.0,
                y: 23.0,
            },
        ];
        assert_eq!(
            coalesce_events(burst),
            vec![
                TouchEvent {
                    kind: TouchKind::Down,
                    x: 10.0,
                    y: 20.0,
                },
                TouchEvent {
                    kind: TouchKind::Move,
                    x: 13.0,
                    y: 23.0,
                },
                TouchEvent {
                    kind: TouchKind::Up,
                    x: 13.0,
                    y: 23.0,
                },
            ]
        );

        let double_tap = vec![
            TouchEvent {
                kind: TouchKind::Down,
                x: 1.0,
                y: 2.0,
            },
            TouchEvent {
                kind: TouchKind::Up,
                x: 1.0,
                y: 2.0,
            },
            TouchEvent {
                kind: TouchKind::Down,
                x: 3.0,
                y: 4.0,
            },
            TouchEvent {
                kind: TouchKind::Up,
                x: 3.0,
                y: 4.0,
            },
        ];
        assert_eq!(coalesce_events(double_tap.clone()), double_tap);
        assert!(coalesce_events(Vec::new()).is_empty());
    }

    #[test]
    fn touch_processor_suppresses_stationary_jitter_and_tap_deadband() {
        let mut p = TouchProcessor::new();
        let bounds = (1280.0, 800.0);
        let down = p
            .process(TouchKind::Down, 400.0, 300.0, 1_000_000, bounds)
            .unwrap();
        assert_eq!(
            down,
            TouchEvent {
                kind: TouchKind::Down,
                x: 400.0,
                y: 300.0,
            }
        );

        // 120 Hz ±2.5 px jitter within the 3.5 px tap deadband emits 0 Move events.
        for i in 1..=24 {
            let sign = if i % 2 == 0 { 1.0 } else { -1.0 };
            let ev = p.process(
                TouchKind::Move,
                400.0 + sign * 1.75,
                300.0 - sign * 1.75,
                1_000_000 + i * 8_333,
                bounds,
            );
            assert!(ev.is_none(), "expected deadband suppression at sample {i}");
        }
        let up = p
            .process(TouchKind::Up, 401.5, 298.5, 1_210_000, bounds)
            .unwrap();
        assert_eq!(
            up,
            TouchEvent {
                kind: TouchKind::Up,
                x: 400.0,
                y: 300.0,
            }
        );

        // Synthetic 0-timestamp events never produce NaN.
        let _ = p.process(TouchKind::Down, 200.0, 200.0, 0, bounds);
        let mv0 = p
            .process(TouchKind::Move, 220.0, 200.0, 0, bounds)
            .unwrap();
        assert!(mv0.x.is_finite() && mv0.y.is_finite());
        let _ = p.process(TouchKind::Up, 220.0, 200.0, 0, bounds);

        // Slow jittery drag after exiting deadband has lower residual variance than raw input.
        let mut p2 = TouchProcessor::new();
        let mut ts = 2_000_000u64;
        p2.process(TouchKind::Down, 100.0, 400.0, ts, bounds);
        let mut raw_err_sq = 0.0f32;
        let mut filt_err_sq = 0.0f32;
        let mut count = 0usize;
        for i in 1..=48 {
            ts += 8_333;
            let ideal_x = 100.0 + i as f32 * 0.4; // ~48 px/s slow drag
            let jitter = if i % 2 == 0 { 3.0 } else { -3.0 };
            let raw_x = ideal_x + jitter;
            if let Some(ev) = p2.process(TouchKind::Move, raw_x, 400.0, ts, bounds) {
                if i > 12 {
                    raw_err_sq += (raw_x - ideal_x).powi(2);
                    filt_err_sq += (ev.x - ideal_x).powi(2);
                    count += 1;
                }
            }
        }
        assert!(count > 20);
        assert!(
            filt_err_sq < raw_err_sq * 0.35,
            "expected filtered variance {filt_err_sq} << raw {raw_err_sq}"
        );
    }

    #[test]
    fn touch_processor_predicts_fast_drag_without_overshoot_on_release() {
        let bounds = (1280.0, 800.0);

        // Steady 600 px/s drag at 120 Hz (5 px per 8.333 ms frame).
        let mut p = TouchProcessor::new();
        let mut ts = 1_000_000u64;
        p.process(TouchKind::Down, 100.0, 300.0, ts, bounds);
        let mut last_move = None;
        for i in 1..=40 {
            ts += 8_333;
            let raw_x = 100.0 + i as f32 * 5.0;
            last_move = p.process(TouchKind::Move, raw_x, 300.0, ts, bounds);
        }
        let mv = last_move.unwrap();
        let final_raw_x = 100.0 + 40.0 * 5.0;
        let lead_over_filtered = mv.x - p.last_fx;
        assert!(
            lead_over_filtered > 5.0 && lead_over_filtered <= PREDICT_MAX_OFFSET_PX + 1e-3,
            "expected ~6.0 px prediction lead at 600 px/s, got {lead_over_filtered}"
        );
        assert!(
            mv.x > final_raw_x,
            "expected net positive lead ahead of raw {final_raw_x} at 600 px/s, got {}",
            mv.x
        );

        // Release emits unpredicted filtered coordinate without overshooting past final resting point.
        let up = p
            .process(TouchKind::Up, final_raw_x, 300.0, ts + 8_333, bounds)
            .unwrap();
        assert!((up.x - p.last_fx).abs() < 1e-4);
        assert!(up.x <= final_raw_x + 1e-3);

        // Ultra-fast 3000 px/s drag (25 px/frame at 120 Hz) predicts ahead of raw position while
        // respecting the 18 px radial clamp.
        let mut p_fast = TouchProcessor::new();
        let mut ts_fast = 5_000_000u64;
        p_fast.process(TouchKind::Down, 50.0, 300.0, ts_fast, bounds);
        let mut last_fast_x = 50.0;
        let mut last_fast_mv = None;
        for i in 1..=25 {
            ts_fast += 8_333;
            last_fast_x = 50.0 + i as f32 * 25.0;
            last_fast_mv = p_fast.process(TouchKind::Move, last_fast_x, 300.0, ts_fast, bounds);
        }
        let fast_mv = last_fast_mv.unwrap();
        assert!(
            fast_mv.x > last_fast_x,
            "expected prediction {} ahead of raw {} at 3000 px/s",
            fast_mv.x,
            last_fast_x
        );
        assert!(
            fast_mv.x - p_fast.last_fx <= PREDICT_MAX_OFFSET_PX + 1e-3,
            "prediction {} exceeded 18 px clamp above filtered {}",
            fast_mv.x,
            p_fast.last_fx
        );
        let fast_up = p_fast
            .process(TouchKind::Up, last_fast_x, 300.0, ts_fast + 8_333, bounds)
            .unwrap();
        assert!((fast_up.x - p_fast.last_fx).abs() < 1e-4);
        assert!(fast_up.x <= last_fast_x + 1e-3);
    }

    #[test]
    fn evdev_parser_recovers_from_syn_dropped_without_stuck_finger() {
        let mut parser = EvdevParser::new(
            true,
            ABS_MT_POSITION_X,
            ABS_MT_POSITION_Y,
            abs_range(0, 800),
            abs_range(0, 1280),
            None,
        );
        let rot = 90;
        let size = (1280, 800);

        // Press down.
        assert!(parser
            .feed(EV_ABS, ABS_MT_SLOT, 0, 10_000, rot, size)
            .is_none());
        assert!(parser
            .feed(EV_ABS, ABS_MT_TRACKING_ID, 1, 10_000, rot, size)
            .is_none());
        assert!(parser
            .feed(EV_ABS, ABS_MT_POSITION_X, 400, 10_000, rot, size)
            .is_none());
        assert!(parser
            .feed(EV_ABS, ABS_MT_POSITION_Y, 640, 10_000, rot, size)
            .is_none());
        let down = parser
            .feed(EV_SYN, SYN_REPORT, 0, 10_000, rot, size)
            .unwrap();
        assert_eq!(down.kind, TouchKind::Down);

        // Ring-buffer overrun emits immediate synthetic Up so finger never gets stuck.
        let syn_up = parser
            .feed(EV_SYN, SYN_DROPPED, 0, 20_000, rot, size)
            .unwrap();
        assert_eq!(syn_up.kind, TouchKind::Up);

        // Truncated events before next SYN_REPORT are discarded.
        assert!(parser
            .feed(EV_ABS, ABS_MT_TRACKING_ID, 2, 21_000, rot, size)
            .is_none());
        assert!(parser
            .feed(EV_ABS, ABS_MT_POSITION_X, 200, 21_000, rot, size)
            .is_none());
        // SYN_REPORT clears dropped state without emitting truncated frame.
        assert!(parser
            .feed(EV_SYN, SYN_REPORT, 0, 21_000, rot, size)
            .is_none());

        // Next complete touch frame resumes cleanly.
        parser.feed(EV_ABS, ABS_MT_SLOT, 0, 30_000, rot, size);
        parser.feed(EV_ABS, ABS_MT_TRACKING_ID, 3, 30_000, rot, size);
        parser.feed(EV_ABS, ABS_MT_POSITION_X, 300, 30_000, rot, size);
        parser.feed(EV_ABS, ABS_MT_POSITION_Y, 500, 30_000, rot, size);
        let next_down = parser
            .feed(EV_SYN, SYN_REPORT, 0, 30_000, rot, size)
            .unwrap();
        assert_eq!(next_down.kind, TouchKind::Down);
    }

    #[test]
    fn evdev_parser_isolates_mt_slot_zero_from_slot_one_and_palm() {
        let mut parser = EvdevParser::new(
            true,
            ABS_MT_POSITION_X,
            ABS_MT_POSITION_Y,
            abs_range(0, 800),
            abs_range(0, 1280),
            Some(500),
        );
        let rot = 0;
        let size = (800, 1280);

        // Slot 0 down at (100, 100).
        parser.feed(EV_ABS, ABS_MT_SLOT, 0, 10_000, rot, size);
        parser.feed(EV_ABS, ABS_MT_TRACKING_ID, 10, 10_000, rot, size);
        parser.feed(EV_ABS, ABS_MT_POSITION_X, 100, 10_000, rot, size);
        parser.feed(EV_ABS, ABS_MT_POSITION_Y, 100, 10_000, rot, size);
        let down = parser
            .feed(EV_SYN, SYN_REPORT, 0, 10_000, rot, size)
            .unwrap();
        assert_eq!(down, TouchEvent { kind: TouchKind::Down, x: 100.0, y: 100.0 });

        // Stray BTN_TOUCH = 0 on MT panel must NOT kill slot 0.
        parser.feed(EV_KEY, BTN_TOUCH, 0, 15_000, rot, size);
        assert!(parser.feed(EV_SYN, SYN_REPORT, 0, 15_000, rot, size).is_none());

        // Slot 1 touch, large touch_major, move, and release must NOT disturb slot 0.
        parser.feed(EV_ABS, ABS_MT_SLOT, 1, 20_000, rot, size);
        parser.feed(EV_ABS, ABS_MT_TRACKING_ID, 11, 20_000, rot, size);
        parser.feed(EV_ABS, ABS_MT_POSITION_X, 700, 20_000, rot, size);
        parser.feed(EV_ABS, ABS_MT_POSITION_Y, 1100, 20_000, rot, size);
        parser.feed(EV_ABS, ABS_MT_TOUCH_MAJOR, 900, 20_000, rot, size);
        assert!(parser.feed(EV_SYN, SYN_REPORT, 0, 20_000, rot, size).is_none());
        parser.feed(EV_ABS, ABS_MT_TRACKING_ID, -1, 25_000, rot, size);
        assert!(parser.feed(EV_SYN, SYN_REPORT, 0, 25_000, rot, size).is_none());

        // Slot 0 moves smoothly past deadband.
        parser.feed(EV_ABS, ABS_MT_SLOT, 0, 30_000, rot, size);
        parser.feed(EV_ABS, ABS_MT_POSITION_X, 150, 30_000, rot, size);
        let mv = parser
            .feed(EV_SYN, SYN_REPORT, 0, 30_000, rot, size)
            .unwrap();
        assert_eq!(mv.kind, TouchKind::Move);
        assert!(mv.x > 100.0 && mv.x <= 150.0);

        // Oversized ABS_MT_TOUCH_MAJOR on slot 0 triggers clean palm release.
        parser.feed(EV_ABS, ABS_MT_TOUCH_MAJOR, 600, 40_000, rot, size);
        let palm_up = parser
            .feed(EV_SYN, SYN_REPORT, 0, 40_000, rot, size)
            .unwrap();
        assert_eq!(palm_up.kind, TouchKind::Up);

        // Further slot-0 moves while palm latches remain suppressed until lift + new contact.
        parser.feed(EV_ABS, ABS_MT_POSITION_X, 200, 50_000, rot, size);
        assert!(parser.feed(EV_SYN, SYN_REPORT, 0, 50_000, rot, size).is_none());
        parser.feed(EV_ABS, ABS_MT_TRACKING_ID, -1, 60_000, rot, size);
        assert!(parser.feed(EV_SYN, SYN_REPORT, 0, 60_000, rot, size).is_none());

        parser.feed(EV_ABS, ABS_MT_TRACKING_ID, 12, 70_000, rot, size);
        parser.feed(EV_ABS, ABS_MT_POSITION_X, 220, 70_000, rot, size);
        let next = parser
            .feed(EV_SYN, SYN_REPORT, 0, 70_000, rot, size)
            .unwrap();
        assert_eq!(next.kind, TouchKind::Down);
    }

    #[test]
    fn evdev_parser_supports_single_touch_btn_touch() {
        let mut parser = EvdevParser::new(
            false,
            ABS_X,
            ABS_Y,
            abs_range(0, 1000),
            abs_range(0, 1000),
            None,
        );
        let rot = 0;
        let size = (1000, 1000);

        parser.feed(EV_ABS, ABS_X, 200, 10_000, rot, size);
        parser.feed(EV_ABS, ABS_Y, 300, 10_000, rot, size);
        parser.feed(EV_KEY, BTN_TOUCH, 1, 10_000, rot, size);
        let down = parser
            .feed(EV_SYN, SYN_REPORT, 0, 10_000, rot, size)
            .unwrap();
        assert_eq!(
            down,
            TouchEvent {
                kind: TouchKind::Down,
                x: 200.0,
                y: 300.0,
            }
        );

        parser.feed(EV_ABS, ABS_X, 260, 20_000, rot, size);
        let mv = parser
            .feed(EV_SYN, SYN_REPORT, 0, 20_000, rot, size)
            .unwrap();
        assert_eq!(mv.kind, TouchKind::Move);

        parser.feed(EV_KEY, BTN_TOUCH, 0, 30_000, rot, size);
        let up = parser
            .feed(EV_SYN, SYN_REPORT, 0, 30_000, rot, size)
            .unwrap();
        assert_eq!(up.kind, TouchKind::Up);
    }
}
