// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Feature-gated appliance QA, screen control, Slint element-tree introspection,
//! frame-paced touch/evdev agitation, off-UI-thread screenshot/filmstrip encoding,
//! and silent voice/AudioTap verification.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

static MIRROR_FRAMES_DRAWN: AtomicU64 = AtomicU64::new(0);
static YOUTUBE_FRAMES_DRAWN: AtomicU64 = AtomicU64::new(0);

pub fn reset_mirror_frames() {
    MIRROR_FRAMES_DRAWN.store(0, Ordering::Release);
}

pub fn inc_mirror_frames() {
    MIRROR_FRAMES_DRAWN.fetch_add(1, Ordering::AcqRel);
}

pub fn mirror_frames_count() -> u64 {
    MIRROR_FRAMES_DRAWN.load(Ordering::Acquire)
}

pub fn reset_youtube_frames() {
    YOUTUBE_FRAMES_DRAWN.store(0, Ordering::Release);
}

pub fn inc_youtube_frames() {
    YOUTUBE_FRAMES_DRAWN.fetch_add(1, Ordering::AcqRel);
}

pub fn youtube_frames_count() -> u64 {
    YOUTUBE_FRAMES_DRAWN.load(Ordering::Acquire)
}

use quack_agent::state::{HomeAdapter, HomeEntity, SoundPackEntry};
use quack_agent::voice::{VoiceEvent, VoiceSession};
use serde_json::{Value, json};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, Rgba8Pixel, SharedPixelBuffer};
use tokio::sync::{Mutex, mpsc, oneshot};

pub(crate) struct Request {
    pub name: String,
    pub args: Value,
    pub reply: oneshot::Sender<Result<Value, String>>,
}

/// Immediate synchronous tap/drag helper preserved for fast in-process unit tests.
pub fn touch(window: &slint::Window, points: &[[f32; 2]]) -> Result<(), String> {
    let (max_w, max_h) = logical_viewport(window);
    validate_points(points, max_w, max_h)?;
    let position = |p: &[f32; 2]| LogicalPosition::new(p[0], p[1]);
    let start = position(&points[0]);
    let button = PointerEventButton::Left;
    window.dispatch_event(WindowEvent::PointerMoved { position: start });
    window.dispatch_event(WindowEvent::PointerPressed {
        position: start,
        button,
    });
    for point in &points[1..] {
        window.dispatch_event(WindowEvent::PointerMoved {
            position: position(point),
        });
    }
    window.dispatch_event(WindowEvent::PointerReleased {
        position: position(points.last().unwrap()),
        button,
    });
    Ok(())
}

pub fn logical_viewport(window: &slint::Window) -> (f32, f32) {
    let logical = window.size().to_logical(window.scale_factor());
    if logical.width > 0.0 && logical.height > 0.0 {
        (logical.width, logical.height)
    } else {
        (1280.0, 800.0)
    }
}

fn validate_points(points: &[[f32; 2]], max_w: f32, max_h: f32) -> Result<(), String> {
    if !(1..=128).contains(&points.len())
        || points.iter().flatten().any(|n| !n.is_finite())
        || points
            .iter()
            .any(|[x, y]| *x < 0.0 || *x >= max_w || *y < 0.0 || *y >= max_h)
    {
        return Err(format!(
            "expected 1–128 points within the {}×{} logical screen",
            max_w as u32, max_h as u32
        ));
    }
    Ok(())
}

/// Collect a compact, high-signal Slint element tree (`@e1..@eN` refs) plus pragmatic bounds warnings.
pub fn collect_ui_tree<C>(component: &C) -> (Value, HashMap<String, [f32; 4]>)
where
    C: i_slint_backend_testing::ElementRoot + ComponentHandle,
{
    let window = component.window();
    let (vw, vh) = logical_viewport(window);
    let all = i_slint_backend_testing::ElementQuery::from_root(component)
        .match_descendants()
        .find_all();

    let mut elements = Vec::new();
    let mut refs = HashMap::new();
    let mut seen = HashSet::new();
    let mut warnings = Vec::new();
    let mut next_ref = 1usize;

    for elem in all {
        if !elem.is_valid() {
            continue;
        }
        let opacity = elem.computed_opacity();
        if opacity <= 0.05 {
            continue;
        }
        let sz = elem.size();
        if sz.width < 4.0 || sz.height < 4.0 {
            continue;
        }
        let pos = elem.absolute_position();
        let id = elem.id().map(|s| s.to_string()).unwrap_or_default();
        let type_name = elem.type_name().map(|s| s.to_string()).unwrap_or_default();
        let label = elem
            .accessible_label()
            .map(|s| s.to_string())
            .unwrap_or_default();
        let value = elem
            .accessible_value()
            .map(|s| s.to_string())
            .unwrap_or_default();
        let role = elem
            .accessible_role()
            .map(|r| format!("{r:?}"))
            .unwrap_or_default();

        let is_touch = type_name == "TouchArea" || type_name == "Flickable";
        let has_semantics = !label.is_empty()
            || !value.is_empty()
            || (!role.is_empty() && role != "None")
            || is_touch;
        // Skip purely decorative unnamed layout containers to keep snapshots compact and fast.
        if !has_semantics && (type_name == "Rectangle" || type_name == "Empty" || id.ends_with("::root")) {
            continue;
        }
        if elements.len() >= 600 {
            break;
        }

        let cx = pos.x + sz.width * 0.5;
        let cy = pos.y + sz.height * 0.5;
        let on_screen = pos.x + sz.width > 1.0 && pos.x < vw - 1.0 && pos.y + sz.height > 1.0 && pos.y < vh - 1.0;
        if !on_screen {
            if is_touch && (!label.is_empty() || !id.is_empty()) {
                // Scrollable lists legitimately keep off-screen children; only note partially clipped controls.
                if pos.x > -sz.width && pos.x < vw && pos.y > -sz.height && pos.y < vh {
                    warnings.push(format!(
                        "partially clipped interactive element {} '{}' at [{:.0},{:.0},{:.0},{:.0}] outside {}×{}",
                        id, label, pos.x, pos.y, sz.width, sz.height, vw as u32, vh as u32
                    ));
                }
            }
            continue;
        }

        let handle = format!("@e{next_ref}");
        let dedupe_key = (
            id.clone(),
            type_name.clone(),
            role.clone(),
            label.clone(),
            value.clone(),
            (pos.x * 10.0).round() as i32,
            (pos.y * 10.0).round() as i32,
            (sz.width * 10.0).round() as i32,
            (sz.height * 10.0).round() as i32,
        );
        if !seen.insert(dedupe_key) {
            continue;
        }
        next_ref += 1;
        let rect = [pos.x, pos.y, sz.width, sz.height];
        refs.insert(handle.clone(), rect);

        let mut item = json!({
            "ref": handle,
            "bounds": [round1(pos.x), round1(pos.y), round1(sz.width), round1(sz.height)],
            "center": [round1(cx), round1(cy)],
        });
        if let Some(obj) = item.as_object_mut() {
            if !id.is_empty() {
                obj.insert("id".into(), json!(id));
            }
            if !type_name.is_empty() {
                obj.insert("type".into(), json!(type_name));
            }
            if !role.is_empty() && role != "None" {
                obj.insert("role".into(), json!(role));
            }
            if !label.is_empty() {
                obj.insert("label".into(), json!(label));
            }
            if !value.is_empty() {
                obj.insert("value".into(), json!(value));
            }
            if let Some(checked) = elem.accessible_checked() {
                obj.insert("checked".into(), json!(checked));
            }
            if let Some(enabled) = elem.accessible_enabled() {
                obj.insert("enabled".into(), json!(enabled));
            }
        }
        elements.push(item);
    }

    let summary = json!({
        "viewport": [vw as u32, vh as u32],
        "count": elements.len(),
        "elements": elements,
        "warnings": warnings,
    });
    (summary, refs)
}

fn round1(v: f32) -> f32 {
    (v * 10.0).round() / 10.0
}

// ---- Non-blocking frame-paced Slint gesture state machine -----------------------------------

#[derive(Debug, Clone)]
pub enum GestureOp {
    Move([f32; 2]),
    Press([f32; 2]),
    Release([f32; 2]),
    Wait,
}

pub struct PacedGesture {
    pub ops: VecDeque<GestureOp>,
    pub start: [f32; 2],
    pub end: [f32; 2],
    pub action: String,
    pub reply: Option<oneshot::Sender<Result<Value, String>>>,
}

impl PacedGesture {
    /// Build a realistic 20 ms tick-paced gesture (`tap`, `double_tap`, `long_press`, `swipe`, `drag`).
    pub fn build(
        action: &str,
        points: &[[f32; 2]],
        duration_ms: u64,
        hold_ms: u64,
        settle_ms: u64,
        max_w: f32,
        max_h: f32,
        reply: oneshot::Sender<Result<Value, String>>,
    ) -> Result<Self, String> {
        validate_points(points, max_w, max_h)?;
        let start = points[0];
        let end = *points.last().unwrap();
        let mut ops = VecDeque::new();
        let settle_ticks = (settle_ms / 20).clamp(0, 50) as usize;

        match action {
            "tap" => {
                ops.push_back(GestureOp::Move(start));
                ops.push_back(GestureOp::Press(start));
                ops.push_back(GestureOp::Wait);
                ops.push_back(GestureOp::Release(start));
            }
            "double_tap" => {
                for i in 0..2 {
                    ops.push_back(GestureOp::Move(start));
                    ops.push_back(GestureOp::Press(start));
                    ops.push_back(GestureOp::Release(start));
                    if i == 0 {
                        ops.push_back(GestureOp::Wait);
                        ops.push_back(GestureOp::Wait);
                    }
                }
            }
            "long_press" => {
                let hold_ticks = (hold_ms.max(450) / 20).clamp(10, 150) as usize;
                ops.push_back(GestureOp::Move(start));
                ops.push_back(GestureOp::Press(start));
                for _ in 0..hold_ticks {
                    ops.push_back(GestureOp::Wait);
                }
                ops.push_back(GestureOp::Release(start));
            }
            "swipe" | "drag" => {
                let interpolated = interpolate_path(points, (duration_ms.max(120) / 20).clamp(6, 60) as usize);
                ops.push_back(GestureOp::Move(interpolated[0]));
                ops.push_back(GestureOp::Press(interpolated[0]));
                for pt in &interpolated[1..] {
                    ops.push_back(GestureOp::Move(*pt));
                }
                if action == "drag" {
                    // Brief pause before release prevents flick inertia overshoot on sliders.
                    ops.push_back(GestureOp::Wait);
                }
                ops.push_back(GestureOp::Release(*interpolated.last().unwrap()));
            }
            other => return Err(format!("unsupported gesture action '{other}'")),
        }

        for _ in 0..settle_ticks {
            ops.push_back(GestureOp::Wait);
        }

        Ok(Self {
            ops,
            start,
            end,
            action: action.to_string(),
            reply: Some(reply),
        })
    }

    /// Execute one non-blocking 20 ms tick step; returns `true` when finished.
    pub fn step(&mut self, window: &slint::Window) -> bool {
        let button = PointerEventButton::Left;
        match self.ops.pop_front() {
            Some(GestureOp::Move([x, y])) => {
                window.dispatch_event(WindowEvent::PointerMoved {
                    position: LogicalPosition::new(x, y),
                });
            }
            Some(GestureOp::Press([x, y])) => {
                let position = LogicalPosition::new(x, y);
                window.dispatch_event(WindowEvent::PointerMoved { position });
                window.dispatch_event(WindowEvent::PointerPressed { position, button });
            }
            Some(GestureOp::Release([x, y])) => {
                window.dispatch_event(WindowEvent::PointerReleased {
                    position: LogicalPosition::new(x, y),
                    button,
                });
            }
            Some(GestureOp::Wait) => {}
            None => return true,
        }
        self.ops.is_empty()
    }
}

/// Interpolate a 2D polyline into `steps` cubic-eased samples for realistic finger motion.
pub fn interpolate_path(points: &[[f32; 2]], steps: usize) -> Vec<[f32; 2]> {
    if points.len() <= 1 || steps <= 1 {
        return points.to_vec();
    }
    if points.len() > 2 {
        // Respect caller-provided multi-waypoint paths while ensuring enough density.
        let mut dense = Vec::with_capacity(points.len() * 2);
        for seg in points.windows(2) {
            let sub = (steps / (points.len() - 1).max(1)).max(2);
            for i in 0..sub {
                let t = i as f32 / sub as f32;
                dense.push([
                    seg[0][0] + (seg[1][0] - seg[0][0]) * t,
                    seg[0][1] + (seg[1][1] - seg[0][1]) * t,
                ]);
            }
        }
        dense.push(*points.last().unwrap());
        return dense;
    }
    let [x0, y0] = points[0];
    let [x1, y1] = points[1];
    (0..=steps)
        .map(|i| {
            let u = i as f32 / steps as f32;
            // Smoothstep blended with linear cruise: natural finger ramp without front-loaded snap or tail stall.
            let smooth = u * u * (3.0 - 2.0 * u);
            let ease = 0.35 * u + 0.65 * smooth;
            [x0 + (x1 - x0) * ease, y0 + (y1 - y0) * ease]
        })
        .collect()
}

// ---- Linux kernel evdev touch & key injection (Layer 2 Live Hardware) -----------------------

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_ABS: u16 = 3;
const SYN_REPORT: u16 = 0;
const BTN_TOUCH: u16 = 0x14a;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RawInputEvent {
    tv_sec: libc::time_t,
    tv_usec: libc::suseconds_t,
    kind: u16,
    code: u16,
    value: i32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct RawAbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

const fn ioc_read(nr: u64, size: u64) -> u64 {
    (2 << 30) | (size << 16) | ((b'E' as u64) << 8) | nr
}

fn read_abs_info(fd: i32, code: u16) -> Option<RawAbsInfo> {
    let mut info = RawAbsInfo::default();
    let req = ioc_read(0x40 + code as u64, std::mem::size_of::<RawAbsInfo>() as u64);
    // SAFETY: EVIOCGABS writes one input_absinfo into `info`.
    let r = unsafe { libc::ioctl(fd, req as _, &mut info) };
    (r == 0 && info.maximum > info.minimum).then_some(info)
}

fn has_abs_axis(fd: i32, code: u16) -> bool {
    let mut bits = [0u8; 8];
    let req = ioc_read(0x20 + EV_ABS as u64, bits.len() as u64);
    // SAFETY: EVIOCGBIT writes at most `bits.len()` bytes.
    let r = unsafe { libc::ioctl(fd, req as _, bits.as_mut_ptr()) };
    r >= 0 && bits[(code / 8) as usize] & (1 << (code % 8)) != 0
}

fn write_ev(file: &mut std::fs::File, events: &[(u16, u16, i32)]) -> Result<(), String> {
    let mut bytes = Vec::with_capacity(events.len() * std::mem::size_of::<RawInputEvent>());
    for &(kind, code, value) in events {
        let ev = RawInputEvent {
            tv_sec: 0,
            tv_usec: 0,
            kind,
            code,
            value,
        };
        // SAFETY: RawInputEvent is repr(C) POD.
        let slice = unsafe {
            std::slice::from_raw_parts(
                (&ev as *const RawInputEvent).cast::<u8>(),
                std::mem::size_of::<RawInputEvent>(),
            )
        };
        bytes.extend_from_slice(slice);
    }
    file.write_all(&bytes).map_err(|e| format!("evdev write: {e}"))
}

/// Inject a real kernel multi-touch gesture into `/dev/input/event*` at 120 Hz, testing
/// `touch.rs`, hardware rotation (`0°`/`90°`/`180°`/`270°`), backlight wake, and WebView passthrough.
pub fn inject_evdev_gesture(
    action: &str,
    points: &[[f32; 2]],
    duration_ms: u64,
    hold_ms: u64,
    rotation_deg: u32,
    vw: f32,
    vh: f32,
) -> Result<PathBuf, String> {
    validate_points(points, vw, vh)?;
    let dev = crate::ui::touch::find_device()
        .ok_or_else(|| "no multi-touch /dev/input/event* device found".to_string())?;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&dev)
        .map_err(|e| format!("open {} for evdev injection: {e}", dev.display()))?;
    let fd = file.as_raw_fd();
    let mt = has_abs_axis(fd, ABS_MT_POSITION_X);
    let (cx, cy) = if mt {
        (ABS_MT_POSITION_X, ABS_MT_POSITION_Y)
    } else {
        (ABS_X, ABS_Y)
    };
    let (ix, iy) = match (read_abs_info(fd, cx), read_abs_info(fd, cy)) {
        (Some(x), Some(y)) => (x, y),
        _ => return Err(format!("{}: missing ABS axes", dev.display())),
    };

    let to_raw = |[lx, ly]: [f32; 2]| -> (i32, i32) {
        let (u, v) = crate::ui::touch::unmap(lx, ly, rotation_deg, vw, vh);
        let rx = ix.minimum + ((ix.maximum - ix.minimum) as f32 * u).round() as i32;
        let ry = iy.minimum + ((iy.maximum - iy.minimum) as f32 * v).round() as i32;
        (rx.clamp(ix.minimum, ix.maximum), ry.clamp(iy.minimum, iy.maximum))
    };

    let press_at = |f: &mut std::fs::File, pt: [f32; 2], tracking_id: i32| -> Result<(), String> {
        let (rx, ry) = to_raw(pt);
        if mt {
            write_ev(
                f,
                &[
                    (EV_ABS, ABS_MT_SLOT, 0),
                    (EV_ABS, ABS_MT_TRACKING_ID, tracking_id),
                    (EV_ABS, cx, rx),
                    (EV_ABS, cy, ry),
                    (EV_KEY, BTN_TOUCH, 1),
                    (EV_SYN, SYN_REPORT, 0),
                ],
            )
        } else {
            write_ev(
                f,
                &[
                    (EV_ABS, cx, rx),
                    (EV_ABS, cy, ry),
                    (EV_KEY, BTN_TOUCH, 1),
                    (EV_SYN, SYN_REPORT, 0),
                ],
            )
        }
    };

    let move_to = |f: &mut std::fs::File, pt: [f32; 2]| -> Result<(), String> {
        let (rx, ry) = to_raw(pt);
        if mt {
            write_ev(
                f,
                &[
                    (EV_ABS, ABS_MT_SLOT, 0),
                    (EV_ABS, cx, rx),
                    (EV_ABS, cy, ry),
                    (EV_SYN, SYN_REPORT, 0),
                ],
            )
        } else {
            write_ev(f, &[(EV_ABS, cx, rx), (EV_ABS, cy, ry), (EV_SYN, SYN_REPORT, 0)])
        }
    };

    let release = |f: &mut std::fs::File| -> Result<(), String> {
        if mt {
            write_ev(
                f,
                &[
                    (EV_ABS, ABS_MT_SLOT, 0),
                    (EV_ABS, ABS_MT_TRACKING_ID, -1),
                    (EV_KEY, BTN_TOUCH, 0),
                    (EV_SYN, SYN_REPORT, 0),
                ],
            )
        } else {
            write_ev(f, &[(EV_KEY, BTN_TOUCH, 0), (EV_SYN, SYN_REPORT, 0)])
        }
    };

    match action {
        "tap" => {
            press_at(&mut file, points[0], 41)?;
            std::thread::sleep(Duration::from_millis(35));
            release(&mut file)?;
        }
        "double_tap" => {
            for id in [41, 42] {
                press_at(&mut file, points[0], id)?;
                std::thread::sleep(Duration::from_millis(30));
                release(&mut file)?;
                if id == 41 {
                    std::thread::sleep(Duration::from_millis(70));
                }
            }
        }
        "long_press" => {
            press_at(&mut file, points[0], 43)?;
            std::thread::sleep(Duration::from_millis(hold_ms.max(500)));
            release(&mut file)?;
        }
        "swipe" | "drag" => {
            let steps = (duration_ms.max(140) / 10).clamp(10, 80) as usize;
            let path = interpolate_path(points, steps);
            let step_wait = Duration::from_millis((duration_ms.max(140) / steps as u64).max(8));
            press_at(&mut file, path[0], 44)?;
            for pt in &path[1..] {
                std::thread::sleep(step_wait);
                move_to(&mut file, *pt)?;
            }
            if action == "drag" {
                std::thread::sleep(Duration::from_millis(30));
            }
            release(&mut file)?;
        }
        other => return Err(format!("unsupported evdev action '{other}'")),
    }
    Ok(dev)
}

/// Inject hardware volume or combo keys (`volume_up`, `volume_down`, `home_combo`) via `/dev/input/event*`.
pub fn inject_evdev_key(key: &str) -> Result<(), String> {
    let devices = crate::ui::sensors::find_key_devices();
    if devices.is_empty() {
        return Err("no volume key /dev/input/event* devices found".into());
    }
    let send_code = |code: u16, value: i32| -> Result<(), String> {
        let mut sent = false;
        for path in &devices {
            if let Ok(mut f) = std::fs::OpenOptions::new().read(true).write(true).open(path) {
                let fd = f.as_raw_fd();
                let mut bits = [0u8; 96];
                let req = ioc_read(0x20 + EV_KEY as u64, bits.len() as u64);
                let ok = unsafe { libc::ioctl(fd, req as _, bits.as_mut_ptr()) } >= 0
                    && bits[(code / 8) as usize] & (1 << (code % 8)) != 0;
                if ok {
                    write_ev(&mut f, &[(EV_KEY, code, value), (EV_SYN, SYN_REPORT, 0)])?;
                    sent = true;
                    break;
                }
            }
        }
        if sent {
            Ok(())
        } else {
            Err(format!("no input device handles key code {code}"))
        }
    };

    match key {
        "volume_up" => {
            send_code(crate::ui::sensors::KEY_VOLUMEUP, 1)?;
            std::thread::sleep(Duration::from_millis(45));
            send_code(crate::ui::sensors::KEY_VOLUMEUP, 0)?;
        }
        "volume_down" => {
            send_code(crate::ui::sensors::KEY_VOLUMEDOWN, 1)?;
            std::thread::sleep(Duration::from_millis(45));
            send_code(crate::ui::sensors::KEY_VOLUMEDOWN, 0)?;
        }
        "home_combo" => {
            send_code(crate::ui::sensors::KEY_VOLUMEUP, 1)?;
            send_code(crate::ui::sensors::KEY_VOLUMEDOWN, 1)?;
            std::thread::sleep(Duration::from_millis(60));
            send_code(crate::ui::sensors::KEY_VOLUMEUP, 0)?;
            send_code(crate::ui::sensors::KEY_VOLUMEDOWN, 0)?;
        }
        other => return Err(format!("unknown hardware key '{other}'")),
    }
    Ok(())
}

// ---- Off-UI-thread PNG, annotations, filmstrip & base64 helpers -----------------------------

const RECORDING_MAX_EDGE: u32 = 640;

/// Keep only the resolution used by motion-proof clips. Full-resolution stills
/// use the separate screenshot command.
pub fn recording_thumbnail(
    buffer: SharedPixelBuffer<Rgba8Pixel>,
) -> SharedPixelBuffer<Rgba8Pixel> {
    let width = buffer.width();
    let height = buffer.height();
    let edge = width.max(height);
    if edge <= RECORDING_MAX_EDGE {
        return buffer;
    }
    let scaled_dimension = |n: u32| ((n * RECORDING_MAX_EDGE + edge / 2) / edge).max(1);
    let dst_width = scaled_dimension(width);
    let dst_height = scaled_dimension(height);
    let mut result = SharedPixelBuffer::new(dst_width, dst_height);
    let input = buffer.as_slice();
    let columns: Vec<_> = (0..dst_width as usize)
        .map(|x| x * width as usize / dst_width as usize)
        .collect();
    for (y, row) in result
        .make_mut_slice()
        .chunks_exact_mut(dst_width as usize)
        .enumerate()
    {
        let source_row = y * height as usize / dst_height as usize * width as usize;
        for (pixel, &x) in row.iter_mut().zip(&columns) {
            *pixel = input[source_row + x];
        }
    }
    result
}

#[derive(Clone)]
pub struct RecordedFrame {
    pub elapsed_ms: u64,
    pub ui_tick_ms: f64,
    pub page: String,
    pub state: String,
    pub rms_dbfs: f32,
    pub sounds_fullbleed: bool,
    pub home_on_states: Vec<(String, bool)>,
    pub buffer: SharedPixelBuffer<Rgba8Pixel>,
}

#[derive(Clone, Copy)]
pub struct TouchMark {
    pub start: [f32; 2],
    pub end: [f32; 2],
}

pub fn encode_png_with_stats(
    buf: &SharedPixelBuffer<Rgba8Pixel>,
    mark: Option<TouchMark>,
    save_path: Option<&Path>,
) -> Result<(Vec<u8>, Value), String> {
    encode_owned_png_with_stats(buf.clone(), mark, save_path)
}

pub(crate) fn encode_owned_png_with_stats(
    mut buf: SharedPixelBuffer<Rgba8Pixel>,
    mark: Option<TouchMark>,
    save_path: Option<&Path>,
) -> Result<(Vec<u8>, Value), String> {
    let w = buf.width();
    let h = buf.height();
    let rgba = buf.as_bytes();

    // Compute fast visual health stats before drawing any QA overlay annotations.
    let mut lit_pixels = 0u64;
    let mut luma_sum = 0u64;
    for px in rgba.chunks_exact(4) {
        let r = px[0] as u64;
        let g = px[1] as u64;
        let b = px[2] as u64;
        if r.max(g).max(b) > 20 {
            lit_pixels += 1;
        }
        luma_sum += (r * 299 + g * 587 + b * 114) / 1000;
    }
    let total = (w as u64 * h as u64).max(1);
    let non_black_ratio = lit_pixels as f64 / total as f64;
    let mean_luma = luma_sum as f64 / total as f64;

    if let Some(m) = mark {
        draw_touch_mark(buf.make_mut_bytes(), w, h, m);
    }
    let png_bytes = encode_rgba_png(buf.as_bytes(), w, h)?;
    if let Some(path) = save_path {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        std::fs::write(path, &png_bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    let stats = json!({
        "width": w,
        "height": h,
        "non_black_ratio": (non_black_ratio * 10000.0).round() / 10000.0,
        "mean_luma": (mean_luma * 10.0).round() / 10.0,
    });
    Ok((png_bytes, stats))
}

pub fn encode_filmstrip_png(
    frames: &[RecordedFrame],
    save_dir: Option<&Path>,
) -> Result<(Vec<u8>, Value), String> {
    encode_filmstrip_with_frames(frames, save_dir, false, 320)
}

pub fn encode_filmstrip_with_frames(
    frames: &[RecordedFrame],
    save_dir: Option<&Path>,
    include_frames: bool,
    thumb_width: u32,
) -> Result<(Vec<u8>, Value), String> {
    if frames.is_empty() {
        return Err("no frames recorded".into());
    }
    if let Some(dir) = save_dir {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }

    let cols = 4usize.min(frames.len().max(1));
    let rows = frames.len().div_ceil(cols);
    let src_w = frames[0].buffer.width().max(1);
    let src_h = frames[0].buffer.height().max(1);
    let thumb_w = thumb_width.clamp(160, 640);
    let thumb_h = ((src_h as f32 / src_w as f32) * thumb_w as f32).round().max(120.0) as u32;
    let pad = 10u32;
    let header = 8u32;
    let sheet_w = pad + cols as u32 * (thumb_w + pad);
    let sheet_h = pad + rows as u32 * (thumb_h + header + pad);
    let mut sheet = vec![18u8; (sheet_w * sheet_h * 4) as usize];
    for px in sheet.chunks_exact_mut(4) {
        px[0] = 16;
        px[1] = 20;
        px[2] = 24;
        px[3] = 255;
    }

    let mut max_tick_ms = 0.0f64;
    let mut black_frames = 0usize;
    let mut pages = Vec::<String>::new();
    let mut states = Vec::<String>::new();
    let mut sounds_fullbleed_drops = 0usize;
    let mut entity_last_on: HashMap<&str, bool> = HashMap::new();
    let mut entity_changes: HashMap<&str, usize> = HashMap::new();
    let mut frames_png_base64 = Vec::with_capacity(if include_frames { frames.len() } else { 0 });
    let mut frame_rms_dbfs = Vec::with_capacity(if include_frames { frames.len() } else { 0 });
    let mut frame_pages = Vec::with_capacity(if include_frames { frames.len() } else { 0 });
    let mut frame_elapsed_ms = Vec::with_capacity(if include_frames { frames.len() } else { 0 });

    for (idx, frame) in frames.iter().enumerate() {
        max_tick_ms = max_tick_ms.max(frame.ui_tick_ms);
        if pages.last() != Some(&frame.page) {
            pages.push(frame.page.clone());
        }
        if states.last() != Some(&frame.state) {
            states.push(frame.state.clone());
        }
        if idx > 0 && frames[idx - 1].sounds_fullbleed && !frame.sounds_fullbleed {
            sounds_fullbleed_drops += 1;
        }
        for (id, on) in &frame.home_on_states {
            if let Some(prev) = entity_last_on.insert(id.as_str(), *on)
                && prev != *on
            {
                *entity_changes.entry(id.as_str()).or_insert(0) += 1;
            }
        }
        let fw = frame.buffer.width();
        let fh = frame.buffer.height();
        let bytes = frame.buffer.as_bytes();
        let lit = bytes
            .chunks_exact(4)
            .filter(|px| px[0].max(px[1]).max(px[2]) > 20)
            .count();
        if lit * 500 < (fw as usize * fh as usize).max(1) {
            black_frames += 1;
        }

        if include_frames && fw > 0 && fh > 0 {
            let frame_png = encode_rgba_png(bytes, fw, fh)?;
            frames_png_base64.push(base64_encode(&frame_png));
            frame_rms_dbfs.push(frame.rms_dbfs);
            frame_pages.push(frame.page.clone());
            frame_elapsed_ms.push(frame.elapsed_ms);
        }

        let col = (idx % cols) as u32;
        let row = (idx / cols) as u32;
        let ox = pad + col * (thumb_w + pad);
        let oy = pad + row * (thumb_h + header + pad) + header;

        // Audio activity bar along the 4px header above each thumbnail (gold when active).
        let level = ((frame.rms_dbfs + 60.0) / 58.0).clamp(0.0, 1.0);
        let bar_w = (thumb_w as f32 * level).round() as u32;
        for by in (oy - 6)..(oy - 2) {
            for bx in ox..(ox + thumb_w) {
                let off = ((by * sheet_w + bx) * 4) as usize;
                if bx - ox < bar_w {
                    sheet[off..off + 4].copy_from_slice(&[230, 195, 92, 255]);
                } else {
                    sheet[off..off + 4].copy_from_slice(&[38, 44, 52, 255]);
                }
            }
        }

        for ty in 0..thumb_h {
            let sy = ((ty as u64 * fh as u64) / thumb_h as u64).min(fh.saturating_sub(1) as u64) as u32;
            for tx in 0..thumb_w {
                let sx = ((tx as u64 * fw as u64) / thumb_w as u64).min(fw.saturating_sub(1) as u64) as u32;
                let src_off = ((sy * fw + sx) * 4) as usize;
                let dst_off = (((oy + ty) * sheet_w + (ox + tx)) * 4) as usize;
                if src_off + 4 <= bytes.len() && dst_off + 4 <= sheet.len() {
                    sheet[dst_off..dst_off + 4].copy_from_slice(&bytes[src_off..src_off + 4]);
                }
            }
        }
    }

    let home_blink_count = entity_changes.values().filter(|&&c| c >= 2).count();
    let png = encode_rgba_png(&sheet, sheet_w, sheet_h)?;
    let mut saved_filmstrip = None;
    if let Some(dir) = save_dir {
        let out = dir.join("filmstrip.png");
        std::fs::write(&out, &png).map_err(|e| format!("{}: {e}", out.display()))?;
        saved_filmstrip = Some(out.display().to_string());
    }
    let mut meta = json!({
        "frame_count": frames.len(),
        "duration_ms": frames.last().map_or(0, |f| f.elapsed_ms),
        "max_ui_tick_ms": (max_tick_ms * 100.0).round() / 100.0,
        "black_frames": black_frames,
        "sounds_fullbleed_drops": sounds_fullbleed_drops,
        "home_blink_count": home_blink_count,
        "pages_seen": pages,
        "states_seen": states,
        "filmstrip_path": saved_filmstrip,
    });
    if include_frames {
        meta["frames_png_base64"] = json!(frames_png_base64);
        meta["frame_rms_dbfs"] = json!(frame_rms_dbfs);
        meta["frame_pages"] = json!(frame_pages);
        meta["frame_elapsed_ms"] = json!(frame_elapsed_ms);
    }
    Ok((png, meta))
}

fn draw_touch_mark(rgba: &mut [u8], w: u32, h: u32, mark: TouchMark) {
    let mut put = |x: i32, y: i32, color: [u8; 4]| {
        if x >= 0 && y >= 0 && (x as u32) < w && (y as u32) < h {
            let idx = ((y as u32 * w + x as u32) * 4) as usize;
            rgba[idx..idx + 4].copy_from_slice(&color);
        }
    };
    let (x0, y0) = (mark.start[0].round() as i32, mark.start[1].round() as i32);
    let (x1, y1) = (mark.end[0].round() as i32, mark.end[1].round() as i32);

    // Draw trajectory line if swipe/drag moved > 4 px.
    let dx = (x1 - x0) as f32;
    let dy = (y1 - y0) as f32;
    let dist = (dx * dx + dy * dy).sqrt();
    if dist > 4.0 {
        let steps = (dist as usize).max(1);
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let lx = (x0 as f32 + dx * t).round() as i32;
            let ly = (y0 as f32 + dy * t).round() as i32;
            for ox in -1..=1 {
                for oy in -1..=1 {
                    put(lx + ox, ly + oy, [255, 92, 92, 255]);
                }
            }
        }
    }
    // Draw start ring (amber) and end crosshair (crimson).
    for deg in 0..72 {
        let rad = (deg as f32) * 5.0 * std::f32::consts::PI / 180.0;
        let rx = x0 + (12.0 * rad.cos()).round() as i32;
        let ry = y0 + (12.0 * rad.sin()).round() as i32;
        put(rx, ry, [255, 196, 64, 255]);
    }
    for d in -14..=14 {
        put(x1 + d, y1, [255, 64, 80, 255]);
        put(x1, y1 + d, [255, 64, 80, 255]);
    }
}

fn encode_rgba_png(rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity((w * h / 2) as usize);
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().map_err(|e| format!("png header: {e}"))?;
        writer
            .write_image_data(rgba)
            .map_err(|e| format!("png data: {e}"))?;
    }
    Ok(out)
}

pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

// ---- Scripted voice session & synthetic speech PCM24k ---------------------------------------

/// A deterministic transport for the real live voice loop.
pub struct ScriptedVoice {
    input: mpsc::UnboundedSender<VoiceEvent>,
    events: Mutex<mpsc::UnboundedReceiver<VoiceEvent>>,
    responses: std::sync::Mutex<Vec<(String, Value)>>,
    prompt_count: AtomicUsize,
    closed: AtomicBool,
}

impl Default for ScriptedVoice {
    fn default() -> Self {
        let (input, events) = mpsc::unbounded_channel();
        Self {
            input,
            events: Mutex::new(events),
            responses: std::sync::Mutex::default(),
            prompt_count: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
        }
    }
}

impl ScriptedVoice {
    pub fn push(&self, event: VoiceEvent) {
        let _ = self.input.send(event);
    }

    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn prompt_count(&self) -> usize {
        self.prompt_count.load(Ordering::Relaxed)
    }

    pub fn responses(&self) -> Vec<(String, Value)> {
        self.responses.lock().unwrap().clone()
    }
}

/// Generate a realistic 24 kHz mono speech-envelope PCM16 buffer (`duration_ms`) so `MixBus`
/// resamples, drives the Slint speaking wave, sequences Sound Packs, and fills `AudioTap`
/// while physical hardware output stays locked at `0 dB`.
pub fn synthesize_speech_pcm24k(duration_ms: u64) -> Vec<u8> {
    let samples = ((24_000 * duration_ms.clamp(120, 4_000)) / 1000) as usize;
    let mut bytes = Vec::with_capacity(samples * 2);
    for i in 0..samples {
        let t = i as f32 / 24_000.0;
        // Syllabic 4.5 Hz envelope modulating a warm 190 Hz + 380 Hz voice-like harmonic.
        let syllable = (std::f32::consts::PI * 4.5 * t).sin().abs();
        let carrier = 0.7 * (2.0 * std::f32::consts::PI * 190.0 * t).sin()
            + 0.3 * (2.0 * std::f32::consts::PI * 380.0 * t).sin();
        let s = (syllable * carrier * 9_500.0).round() as i16;
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    bytes
}

#[async_trait::async_trait]
impl VoiceSession for ScriptedVoice {
    fn backend_name(&self) -> &'static str {
        "scripted-qa"
    }
    async fn send_pcm16_16k(&self, _: &[u8]) -> Result<(), String> {
        Ok(())
    }
    async fn commit_audio(&self) -> Result<(), String> {
        Ok(())
    }
    async fn send_text(&self, _: &str) -> Result<(), String> {
        self.prompt_count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    async fn interrupt(&self) -> Result<(), String> {
        Ok(())
    }

    async fn send_tool_response(&self, _: &str, name: &str, response: Value) -> Result<(), String> {
        self.responses
            .lock()
            .unwrap()
            .push((name.to_owned(), response));
        Ok(())
    }

    async fn next_event(&self, timeout: Duration) -> Result<Option<VoiceEvent>, String> {
        let mut events = self.events.lock().await;
        Ok(tokio::time::timeout(timeout, events.recv())
            .await
            .ok()
            .flatten())
    }

    async fn close(&self) -> Result<(), String> {
        self.closed.store(true, Ordering::Release);
        Ok(())
    }
}

// ---- Standalone Simulator Demo Fixtures (`HOME_COMPANION_QA_FIXTURES=1`) --------------------

pub struct QaDemoHomeAdapter {
    entities: std::sync::Mutex<Vec<HomeEntity>>,
}

impl Default for QaDemoHomeAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl QaDemoHomeAdapter {
    pub fn new() -> Self {
        let mk = |id: &str, name: &str, state: &str, room: &str, class: &str, mut attrs: Value| {
            if !room.is_empty() {
                attrs["area_id"] = json!(room.to_ascii_lowercase().replace(' ', "_"));
                attrs["area_name"] = json!(room);
            }
            HomeEntity {
                entity_id: id.into(),
                domain: id.split_once('.').map_or("sensor", |(d, _)| d).into(),
                friendly_name: name.into(),
                device_class: class.into(),
                state: state.into(),
                attributes: attrs,
            }
        };
        let rows = vec![
            mk("person.alex", "Alex", "home", "", "", json!({})),
            mk("person.sam", "Sam", "home", "", "", json!({})),
            mk("person.atlas", "Atlas", "not_home", "", "", json!({})),
            mk("input_boolean.nova_home", "Nova", "off", "", "", json!({})),
            mk(
                "light.kitchen_island",
                "Kitchen Island",
                "on",
                "Kitchen",
                "",
                json!({
                    "brightness": 200,
                    "supported_color_modes": ["color_temp", "rgb"],
                    "color_temp_kelvin": 3200,
                    "min_color_temp_kelvin": 2200,
                    "max_color_temp_kelvin": 5500,
                    "rgb_color": [255, 214, 170],
                }),
            ),
            mk("light.kitchen_cabinet", "Under Cabinet", "off", "Kitchen", "", json!({"brightness": 0})),
            mk("light.living_chandelier", "Living Room Ceiling Chandelier", "on", "Living Room", "", json!({"brightness": 210})),
            mk("light.bedroom_sconce", "Master Bedroom Accent Sconce", "off", "Bedroom", "", json!({"brightness": 0})),
            mk("switch.espresso_machine", "Espresso Machine", "off", "Kitchen", "outlet", json!({})),
            mk("light.living_floor_lamp", "Floor Lamp", "on", "Living Room", "", json!({"brightness": 160})),
            mk(
                "cover.living_blinds",
                "Window Blinds",
                "open",
                "Living Room",
                "shade",
                json!({"current_position": 80, "supported_features": 15}),
            ),
            mk(
                "fan.bedroom_ceiling",
                "Bedroom Ceiling Fan",
                "on",
                "Bedroom",
                "",
                json!({
                    "percentage": 66,
                    "percentage_step": 25,
                    "preset_modes": ["normal", "breeze", "sleep"],
                    "preset_mode": "normal",
                }),
            ),
            mk(
                "climate.hall_thermostat",
                "Thermostat",
                "heat",
                "Living Room",
                "",
                json!({
                    "current_temperature": 21.5,
                    "temperature": 22.0,
                    "min_temp": 16.0,
                    "max_temp": 30.0,
                    "target_temp_step": 0.5,
                    "hvac_modes": ["off", "cool", "heat", "auto"],
                    "fan_modes": ["auto", "low", "high"],
                    "swing_modes": ["off", "vertical"],
                }),
            ),
            mk("light.bedroom_lamp", "Bedside Lamp", "off", "Bedroom", "", json!({"brightness": 0})),
            mk("light.studio_key", "Key Light", "on", "Studio", "", json!({"brightness": 180})),
            mk("scene.movie_night", "Movie Night", "scening", "", "", json!({})),
            mk("scene.good_morning", "Good Morning", "scening", "", "", json!({})),
        ];
        Self {
            entities: std::sync::Mutex::new(rows),
        }
    }
    pub fn set_stage_presence(&self, id: &str, home: bool) -> Result<(), String> {
        let (entity_id, present, away) = match id {
            "atlas" => ("person.atlas", "home", "not_home"),
            "nova" => ("input_boolean.nova_home", "on", "off"),
            _ => return Err("unknown stage fixture".into()),
        };
        let mut entities = self.entities.lock().unwrap();
        let entity = entities.iter_mut().find(|entity| entity.entity_id == entity_id)
            .ok_or("missing stage presence fixture")?;
        entity.state = if home { present } else { away }.into();
        Ok(())
    }

}

impl HomeAdapter for QaDemoHomeAdapter {
    fn list_entities(&self) -> Vec<HomeEntity> {
        self.entities.lock().unwrap().clone()
    }

    fn get_entity(&self, id: &str) -> Option<HomeEntity> {
        self.entities
            .lock()
            .unwrap()
            .iter()
            .find(|e| e.entity_id == id)
            .cloned()
    }

    fn set_entity(&self, id: &str, action: &str, params: &Value) -> Result<HomeEntity, String> {
        let mut guard = self.entities.lock().unwrap();
        let entry = guard
            .iter_mut()
            .find(|e| e.entity_id == id)
            .ok_or_else(|| format!("unknown entity {id}"))?;
        match action {
            "on" | "turn_on" => {
                entry.state = if entry.domain == "cover" { "open" } else { "on" }.into();
                if let Some(pct) = params.get("brightness_pct").and_then(Value::as_u64) {
                    let b = ((pct.min(100) * 255) + 50) / 100;
                    entry.attributes["brightness_pct"] = json!(pct.min(100));
                    entry.attributes["brightness"] = json!(b);
                } else if let Some(b) = params.get("brightness") {
                    entry.attributes["brightness"] = b.clone();
                }
                if let Some(k) = params.get("color_temp_kelvin").and_then(Value::as_u64) {
                    entry.attributes["color_temp_kelvin"] = json!(k.clamp(1500, 10000));
                }
                if let Some(rgb) = params.get("rgb_color").and_then(Value::as_array) {
                    if rgb.len() == 3 {
                        let channels: Vec<u64> = rgb
                            .iter()
                            .filter_map(Value::as_u64)
                            .filter(|&v| v <= 255)
                            .collect();
                        if channels.len() == 3 {
                            entry.attributes["rgb_color"] =
                                json!([channels[0], channels[1], channels[2]]);
                        }
                    }
                }
            }
            "off" | "turn_off" => {
                entry.state = if entry.domain == "cover" { "closed" } else { "off" }.into();
            }
            "open" => {
                entry.state = "open".into();
                entry.attributes["current_position"] = json!(100);
            }
            "close" => {
                entry.state = "closed".into();
                entry.attributes["current_position"] = json!(0);
            }
            "stop" => {}
            "toggle" => {
                entry.state = if matches!(
                    entry.state.to_ascii_lowercase().as_str(),
                    "on" | "open" | "heat" | "cool" | "heat_cool" | "auto" | "dry" | "fan_only"
                ) {
                    if entry.domain == "cover" { "closed" } else { "off" }.into()
                } else if entry.domain == "cover" {
                    "open".into()
                } else if entry.domain == "climate" {
                    "heat".into()
                } else {
                    "on".into()
                };
            }
            "set_temperature" => {
                if let Some(t) = params.get("temperature").and_then(Value::as_f64) {
                    entry.attributes["temperature"] = json!(t);
                }
            }
            "set_hvac_mode" => {
                if let Some(m) = params.get("hvac_mode").and_then(Value::as_str) {
                    entry.state = m.into();
                }
            }
            "set_fan_mode" => {
                if let Some(m) = params.get("fan_mode").and_then(Value::as_str) {
                    let key = if entry.domain == "fan" {
                        "preset_mode"
                    } else {
                        "fan_mode"
                    };
                    entry.attributes[key] = json!(m);
                }
            }
            "set_swing_mode" => {
                if let Some(m) = params.get("swing_mode").and_then(Value::as_str) {
                    entry.attributes["swing_mode"] = json!(m);
                }
            }
            "set_percentage" => {
                if let Some(pct) = params.get("percentage").and_then(Value::as_u64) {
                    let p = pct.min(100);
                    entry.attributes["percentage"] = json!(p);
                    entry.state = if p == 0 { "off" } else { "on" }.into();
                }
            }
            "set_position" => {
                if let Some(pos) = params.get("position").and_then(Value::as_u64) {
                    let p = pos.min(100);
                    entry.attributes["current_position"] = json!(p);
                    entry.state = if p == 0 { "closed" } else { "open" }.into();
                }
            }
            _ => {}
        }
        let mut observed = entry.clone();
        // The service's single-entity readback omits area enrichment from the listing.
        if let Some(attributes) = observed.attributes.as_object_mut() {
            attributes.remove("area_id");
            attributes.remove("area_name");
        }
        Ok(observed)
    }

    fn activate_scene(&self, id: &str) -> Result<HomeEntity, String> {
        let friendly_name = self
            .entities
            .lock()
            .unwrap()
            .iter()
            .find(|e| e.entity_id == id)
            .map(|e| e.friendly_name.clone())
            .unwrap_or_else(|| id.into());
        Ok(HomeEntity {
            entity_id: id.into(),
            domain: "scene".into(),
            friendly_name,
            device_class: String::new(),
            state: "scening".into(),
            attributes: json!({}),
        })
    }
}

fn write_demo_gradient_png(path: &Path, palette: u8) {
    let (w, h) = (640u32, 400u32);
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let off = ((y * w + x) * 4) as usize;
            let px = match palette {
                0 => [
                    24 + (x * 48 / w) as u8,
                    128 + (y * 84 / h) as u8,
                    118 + (x * 72 / w) as u8,
                    255,
                ], // teal/emerald
                1 => [
                    195 + (x * 50 / w) as u8,
                    120 + (y * 75 / h) as u8,
                    28 + (x * 36 / w) as u8,
                    255,
                ], // warm amber/gold
                _ => [
                    140 + (x * 80 / w) as u8,
                    95 + (y * 70 / h) as u8,
                    64,
                    255,
                ],
            };
            rgba[off..off + 4].copy_from_slice(&px);
        }
    }
    if let Ok(png) = encode_rgba_png(&rgba, w, h) {
        let _ = std::fs::write(path, png);
    }
}

/// Seed two deterministic Sound Packs (`duck`, `dump-truck`) in `packs_dir` for standalone headless runs.
pub fn seed_demo_sound_packs(packs_dir: &Path, repo_hint: Option<&Path>) -> Vec<SoundPackEntry> {
    let mut seeded = Vec::new();
    for (id, freq_a, freq_b) in [("duck", 520.0f32, 390.0f32), ("dump-truck", 140.0f32, 195.0f32)] {
        let dir = packs_dir.join(id);
        if std::fs::create_dir_all(&dir).is_err() {
            continue;
        }
        if id == "duck" {
            let img1 = dir.join("duck-1.png");
            let img2 = dir.join("duck-2.png");
            if !img1.exists() {
                write_demo_gradient_png(&img1, 0);
            }
            if !img2.exists() {
                write_demo_gradient_png(&img2, 1);
            }
        } else {
            let visual = dir.join("visual.png");
            if !visual.exists() {
                let copied = repo_hint.is_some_and(|root| {
                    let fixture = root.join("crates/spike-ui/fixtures/sounds/dump-truck.png");
                    std::fs::copy(fixture, &visual).is_ok()
                });
                if !copied {
                    write_demo_gradient_png(&visual, 2);
                }
            }
        }
        for (take, freq) in [("primary", freq_a), ("alt", freq_b)] {
            let wav = dir.join(format!("{take}.wav"));
            if !wav.exists() {
                let clip = audio::Clip::tones(&[(freq, 260), (freq * 1.15, 220)], 40, 0.45);
                let mut bytes = Vec::with_capacity(44 + clip.samples.len() * 2);
                let data_len = (clip.samples.len() * 2) as u32;
                bytes.extend_from_slice(b"RIFF");
                bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
                bytes.extend_from_slice(b"WAVEfmt ");
                bytes.extend_from_slice(&16u32.to_le_bytes());
                bytes.extend_from_slice(&1u16.to_le_bytes());
                bytes.extend_from_slice(&1u16.to_le_bytes());
                bytes.extend_from_slice(&48_000u32.to_le_bytes());
                bytes.extend_from_slice(&96_000u32.to_le_bytes());
                bytes.extend_from_slice(&2u16.to_le_bytes());
                bytes.extend_from_slice(&16u16.to_le_bytes());
                bytes.extend_from_slice(b"data");
                bytes.extend_from_slice(&data_len.to_le_bytes());
                for &s in &clip.samples {
                    bytes.extend_from_slice(&s.to_le_bytes());
                }
                let _ = std::fs::write(&wav, bytes);
            }
        }
        let pack_toml = dir.join("pack.toml");
        if !pack_toml.exists() {
            let toml_body = if id == "duck" {
                concat!(
                    "schema_version = 2\n",
                    "id = \"duck\"\n",
                    "subject = \"duck\"\n",
                    "title = \"Duck\"\n",
                    "pinned = true\n",
                    "\n",
                    "[titles]\n",
                    "en = \"Duck\"\n",
                    "he = \"ברווז\"\n",
                    "ru = \"Утка\"\n",
                    "\n",
                    "[[images]]\n",
                    "id = \"img-1\"\n",
                    "path = \"duck-1.png\"\n",
                    "\n",
                    "[[images]]\n",
                    "id = \"img-2\"\n",
                    "path = \"duck-2.png\"\n",
                    "\n",
                    "[[takes]]\n",
                    "id = \"take-1\"\n",
                    "path = \"primary.wav\"\n",
                    "image_id = \"img-1\"\n",
                    "\n",
                    "[[takes]]\n",
                    "id = \"take-2\"\n",
                    "path = \"alt.wav\"\n",
                    "image_id = \"img-2\"\n",
                )
            } else {
                concat!(
                    "schema_version = 2\n",
                    "id = \"dump-truck\"\n",
                    "subject = \"dump-truck\"\n",
                    "title = \"Dump Truck\"\n",
                    "pinned = false\n",
                    "\n",
                    "[titles]\n",
                    "en = \"Dump Truck\"\n",
                    "he = \"משאית עפר\"\n",
                    "ru = \"Самосвал\"\n",
                    "\n",
                    "[[images]]\n",
                    "id = \"img-1\"\n",
                    "path = \"visual.png\"\n",
                    "\n",
                    "[[takes]]\n",
                    "id = \"take-1\"\n",
                    "path = \"primary.wav\"\n",
                    "image_id = \"img-1\"\n",
                    "\n",
                    "[[takes]]\n",
                    "id = \"take-2\"\n",
                    "path = \"alt.wav\"\n",
                    "image_id = \"img-1\"\n",
                )
            };
            let _ = std::fs::write(&pack_toml, toml_body);
        }
        if let Ok(entry) = SoundPackEntry::from_pack_dir(&dir) {
            seeded.push(entry);
        }
    }
    seeded
}

/// Check whether explicit audible speaker output is permitted right now.
pub fn check_audible_permission() -> Result<(), String> {
    if std::env::var_os("QUACK_QA_ALLOW_SPEAKER").is_none()
        && std::env::var_os("HOME_COMPANION_QA_ALLOW_SPEAKER").is_none()
    {
        return Err(
            "speaker audio is locked to 0 dB by default; set QUACK_QA_ALLOW_SPEAKER=1 \
             (--allow-speaker-audio) to test physical speaker output"
                .into(),
        );
    }
    let (_, _, _, hour, _) = crate::ui::screen::local_now();
    if !(9..20).contains(&hour)
        && std::env::var_os("QUACK_QA_FORCE_NIGHT_AUDIO").is_none()
        && std::env::var_os("HOME_COMPANION_QA_FORCE_NIGHT_AUDIO").is_none()
    {
        return Err(format!(
            "quiet-hours interlock active (local hour {hour:02}:00 is outside 09:00–20:00); \
             refusing audible speaker output without QUACK_QA_FORCE_NIGHT_AUDIO=1"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshot_annotations_preserve_source_pixels_and_unmarked_stats() {
        let input = SharedPixelBuffer::new(48, 32);
        let mark = Some(TouchMark { start: [12.0, 12.0], end: [32.0, 20.0] });
        let (plain, stats) = encode_png_with_stats(&input, None, None).unwrap();
        let (annotated, marked_stats) = encode_png_with_stats(&input, mark, None).unwrap();
        assert_ne!(plain, annotated);
        assert_eq!(stats, marked_stats);
        assert!(input.as_bytes().iter().all(|&value| value == 0));
        assert_eq!(encode_owned_png_with_stats(input, mark, None).unwrap(), (annotated, stats));
    }

    #[test]
    fn recording_frames_store_only_motion_proof_resolution() {
        for (width, height, dst_width, dst_height) in [
            (1280, 800, 640, 400),
            (800, 1280, 400, 640),
            (320, 200, 320, 200),
        ] {
            let mut input = SharedPixelBuffer::new(width, height);
            let mark = Rgba8Pixel { r: 80, g: 160, b: 240, a: 255 };
            input.make_mut_slice()[0] = mark;
            let output = recording_thumbnail(input);
            assert_eq!((output.width(), output.height()), (dst_width, dst_height));
            assert_eq!(output.as_slice()[0], mark);
            assert!(output.as_bytes().len() <= 640 * 400 * 4);
        }
    }

    #[test]
    fn base64_roundtrip_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"quack"), "cXVhY2s=");
    }

    #[test]
    fn interpolate_path_preserves_endpoints_and_monotonic_progress() {
        let path = interpolate_path(&[[640.0, 20.0], [640.0, 260.0]], 12);
        assert_eq!(path.len(), 13);
        assert_eq!(path[0], [640.0, 20.0]);
        assert_eq!(*path.last().unwrap(), [640.0, 260.0]);
        for w in path.windows(2) {
            assert!(w[1][1] >= w[0][1]);
        }
    }

    #[test]
    fn synthesize_speech_produces_non_silent_24k_pcm() {
        let pcm = synthesize_speech_pcm24k(400);
        assert_eq!(pcm.len(), 9_600 * 2);
        let peak = pcm
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs())
            .max()
            .unwrap();
        assert!(peak > 4_000);
    }

    #[test]
    fn qa_demo_home_adapter_domain_controls() {
        let adapter = QaDemoHomeAdapter::new();

        // Light color temperature clamping and RGB updates
        let light = adapter
            .set_entity(
                "light.kitchen_island",
                "turn_on",
                &json!({"color_temp_kelvin": 12000, "rgb_color": [12, 34, 56]}),
            )
            .unwrap();
        assert_eq!(light.state, "on");
        assert_eq!(light.attributes["color_temp_kelvin"], 10000);
        assert_eq!(light.attributes["rgb_color"], json!([12, 34, 56]));

        let light_low = adapter
            .set_entity(
                "light.kitchen_island",
                "on",
                &json!({"color_temp_kelvin": 500, "rgb_color": [300, 10, 20]}),
            )
            .unwrap();
        assert_eq!(light_low.attributes["color_temp_kelvin"], 1500);
        // Invalid out-of-range rgb_color leaves previous value untouched
        assert_eq!(light_low.attributes["rgb_color"], json!([12, 34, 56]));

        // Cover open, set_position, stop, close
        let cover_pos = adapter
            .set_entity("cover.living_blinds", "set_position", &json!({"position": 45}))
            .unwrap();
        assert_eq!(cover_pos.state, "open");
        assert_eq!(cover_pos.attributes["current_position"], 45);

        let cover_stopped = adapter
            .set_entity("cover.living_blinds", "stop", &json!({}))
            .unwrap();
        assert_eq!(cover_stopped.state, "open");
        assert_eq!(cover_stopped.attributes["current_position"], 45);

        let cover_closed = adapter
            .set_entity("cover.living_blinds", "close", &json!({}))
            .unwrap();
        assert_eq!(cover_closed.state, "closed");
        assert_eq!(cover_closed.attributes["current_position"], 0);

        let cover_opened = adapter
            .set_entity("cover.living_blinds", "open", &json!({}))
            .unwrap();
        assert_eq!(cover_opened.state, "open");
        assert_eq!(cover_opened.attributes["current_position"], 100);

        // Fan preset mode via set_fan_mode
        let fan = adapter
            .set_entity(
                "fan.bedroom_ceiling",
                "set_fan_mode",
                &json!({"fan_mode": "breeze"}),
            )
            .unwrap();
        assert_eq!(fan.attributes["preset_mode"], "breeze");
    }
}
