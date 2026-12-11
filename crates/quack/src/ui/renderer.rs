// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Renderer selection (GPU first, software fallback, never a black screen) and the UI loop.
//!
//! - `gpu`: Slint's linuxkms backend with femtovg (EGL/GBM, page flipping). A Slint platform
//!   can be installed only once per process, so when the GPU path fails `home-companion` re-executes
//!   itself with `--renderer software` (env `HOME_COMPANION_RENDERER_FALLBACK=1`); this happens before
//!   the audio and the Wyoming server are opened.
//! - `software`: our fbdev platform rendering into RAM and copying the dirty rows to /dev/fb0.
//! - `headless`: the same platform with no framebuffer (CI, screenshots).
//! - `window`: winit + the software renderer (the simulator).
//!
//! Demand-driven UI loop: wakes immediately via `invoke_from_event_loop` on touch, commands,
//! sensors, and Quack state updates, runs at 60 Hz (`16 ms`) only while active, and settles to
//! a `1000 ms` idle safety-net cadence when quiet.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slint::platform::software_renderer::MinimalSoftwareWindow;
use slint::{LogicalPosition, Timer, TimerMode};

use super::Screen;
use super::backlight::WakeSource;
use super::orientation::{
    BoardOrientationProfile, CAMERA_ORIENTATION_FILE, SETTLED_ORIENTATION_FILE, SharedOrientation,
    write_camera_orientation_file, write_settled_orientation_file,
};
use super::platform_fb::{self, FbEventQueue, Framebuffer, Output, VtGuard};
use super::screen::{Ui, UiOptions, save_png};
use super::touch::{TouchEvent, TouchKind, TouchWakeHandle};
use crate::core::{CoreEvent, Phase, UiCommand};

/// Idle safety-net drain cadence when the UI is completely settled.
pub(crate) const IDLE_DRAIN_INTERVAL: Duration = Duration::from_millis(1000);
/// Grace window keeping fast cadence after discrete input or queued UI work.
pub(crate) const ACTIVE_HOLD_DURATION: Duration = Duration::from_millis(500);

thread_local! {
    static TOUCH_DRAIN_CB: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
    static UI_DRAIN_CB: RefCell<Option<Rc<dyn Fn(bool)>>> = const { RefCell::new(None) };
}

static GLOBAL_UI_WAKE: Mutex<Option<UiLoopWake>> = Mutex::new(None);

#[cfg(test)]
static TEST_DRAIN_TICKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Coalesced cross-thread wakeup handle for the active Slint UI event loop.
#[derive(Clone)]
struct UiLoopWake {
    pending: Arc<AtomicBool>,
    fb_queue: Option<Arc<FbEventQueue>>,
}

impl UiLoopWake {
    fn new(fb_queue: Option<Arc<FbEventQueue>>) -> Self {
        Self {
            pending: Arc::new(AtomicBool::new(false)),
            fb_queue,
        }
    }

    fn wake(&self) {
        if self.pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let pending = Arc::clone(&self.pending);
        let invoke = move || {
            pending.store(false, Ordering::Release);
            UI_DRAIN_CB.with(|cell| {
                let cb = cell.borrow().as_ref().cloned();
                if let Some(cb) = cb {
                    // Drain immediately. Sensor or dirty notifications may have no
                    // visible effect and do not, by themselves, extend fast polling.
                    cb(false);
                }
            });
        };
        if let Some(fb_queue) = &self.fb_queue {
            fb_queue.push(Box::new(invoke));
        } else if let Err(err) = slint::invoke_from_event_loop(invoke) {
            self.pending.store(false, Ordering::Release);
            log::debug!("ui wake invoke_from_event_loop skipped: {err}");
        }
    }
}

/// Wake the Slint UI drain loop promptly from any background sensor/backlight thread.
pub(crate) fn wake_ui_loop() {
    let wake = GLOBAL_UI_WAKE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(wake) = wake {
        wake.wake();
    }
}

/// Snapshot of continuous UI workloads requiring fast (`16–20 ms`) drain cadence.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DrainActivity {
    pub in_active_phase: bool,
    pub mirror_active: bool,
    pub loading: bool,
    pub pending_background_ui: bool,
    pub cameras_open: bool,
    pub youtube_playing: bool,
    pub music_playing: bool,
    pub wake_enroll_open: bool,
    pub canvas_active: bool,
    pub startup_welcome_active: bool,
    pub sounds_overlay_active: bool,
    pub sounds_bench_active: bool,
    pub qa_lease_active: bool,
}

impl DrainActivity {
    fn is_active(self) -> bool {
        self.in_active_phase
            || self.mirror_active
            || self.loading
            || self.pending_background_ui
            || self.cameras_open
            || self.youtube_playing
            || self.music_playing
            || self.wake_enroll_open
            || self.canvas_active
            || self.startup_welcome_active
            || self.sounds_overlay_active
            || self.sounds_bench_active
            || self.qa_lease_active
    }
}

/// Adaptive UI drain cadence: fast (`16/20 ms`) during active workloads or right after an
/// external event, settling to [`IDLE_DRAIN_INTERVAL`] (`1000 ms`) when quiet.
#[derive(Debug, Clone)]
pub(crate) struct DrainCadence {
    fast_interval: Duration,
    idle_interval: Duration,
    active_hold: Duration,
    active_until: Instant,
}

impl DrainCadence {
    pub(crate) fn new(fast_interval: Duration, now: Instant) -> Self {
        Self {
            fast_interval,
            idle_interval: IDLE_DRAIN_INTERVAL,
            active_hold: ACTIVE_HOLD_DURATION,
            active_until: now + ACTIVE_HOLD_DURATION,
        }
    }

    pub(crate) fn note_activity(&mut self, now: Instant) {
        let target = now + self.active_hold;
        if target > self.active_until {
            self.active_until = target;
        }
    }

    pub(crate) fn next_interval(
        &self,
        now: Instant,
        activity: DrainActivity,
        exit_remaining: Option<Duration>,
    ) -> Duration {
        let base = if activity.is_active() || now < self.active_until {
            self.fast_interval
        } else {
            self.idle_interval
        };
        match exit_remaining {
            Some(rem) if rem.is_zero() => Duration::from_millis(1),
            Some(rem) => base.min(rem),
            None => base,
        }
    }
}

/// Blocking relay from `Receiver<UiCommand>` into a mutex queue + coalesced UI wakeup.
/// Sleeps at 0% CPU on `recv()` while idle and wakes the UI loop in sub-millisecond time
/// whenever `core` sends a command or closes the channel.
struct CommandRelay {
    queue: Mutex<VecDeque<UiCommand>>,
    disconnected: AtomicBool,
}

impl CommandRelay {
    fn spawn(commands: Receiver<UiCommand>, wake: UiLoopWake) -> Arc<Self> {
        let relay = Arc::new(Self {
            queue: Mutex::new(VecDeque::new()),
            disconnected: AtomicBool::new(false),
        });
        let bg = Arc::clone(&relay);
        let _ = std::thread::Builder::new()
            .name("ui-cmd-wake".into())
            .spawn(move || {
                while let Ok(cmd) = commands.recv() {
                    {
                        let mut q = bg.queue.lock().unwrap_or_else(|e| e.into_inner());
                        q.push_back(cmd);
                    }
                    wake.wake();
                }
                bg.disconnected.store(true, Ordering::Release);
                wake.wake();
            });
        relay
    }

    /// Drains all queued commands, returning `(core_running, drained_any)`.
    fn drain(&self, mut apply: impl FnMut(UiCommand)) -> (bool, bool) {
        let batch: VecDeque<UiCommand> = {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *q)
        };
        let drained_any = !batch.is_empty();
        for cmd in batch {
            apply(cmd);
        }
        let still_running = !self.disconnected.load(Ordering::Acquire)
            || !self.queue.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
        (still_running, drained_any)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Gpu,
    Software,
    Window,
    Headless,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Gpu => "gpu",
            Kind::Software => "software",
            Kind::Window => "window",
            Kind::Headless => "headless",
        }
    }
}

fn can_dlopen(name: &str) -> bool {
    let c = std::ffi::CString::new(name).unwrap();
    // SAFETY: dlopen/dlclose of a system library by name; nothing is called in it.
    unsafe {
        let h = libc::dlopen(c.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
        if h.is_null() {
            return false;
        }
        libc::dlclose(h);
    }
    true
}

/// Why the GPU path is not usable here (None = try it).
pub fn gpu_unavailable() -> Option<String> {
    if !cfg!(feature = "gpu") {
        return Some("built without the gpu feature".into());
    }
    if let Err(e) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/dri/card0")
    {
        return Some(format!("/dev/dri/card0: {e}"));
    }
    for lib in ["libgbm.so.1", "libEGL.so.1"] {
        if !can_dlopen(lib) {
            return Some(format!(
                "{lib} cannot be loaded (LD_LIBRARY_PATH=/opt/mesa-freedreno/lib on the device)"
            ));
        }
    }
    None
}

/// `ui.renderer` → what runs. `auto`: GPU if usable, else the framebuffer, else a window.
pub fn choose(name: &str) -> Kind {
    match name {
        "gpu" => Kind::Gpu,
        "software" => Kind::Software,
        "window" => Kind::Window,
        "headless" => Kind::Headless,
        _ => match gpu_unavailable() {
            None => Kind::Gpu,
            Some(why) => {
                log::info!("renderer auto: no GPU ({why})");
                if cfg!(feature = "fbdev") && Path::new("/dev/fb0").exists() {
                    Kind::Software
                } else if cfg!(feature = "simulator")
                    && std::env::var_os("DISPLAY")
                        .or(std::env::var_os("WAYLAND_DISPLAY"))
                        .is_some()
                {
                    Kind::Window
                } else {
                    Kind::Headless
                }
            }
        },
    }
}

/// The panel's native size (width, height) from sysfs, for `rotation = auto`.
pub fn panel_size() -> Option<(u32, u32)> {
    if let Ok(dir) = std::fs::read_dir("/sys/class/drm") {
        for e in dir.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with("card0-") {
                continue;
            }
            if let Ok(modes) = std::fs::read_to_string(e.path().join("modes")) {
                if let Some((w, h)) = modes.lines().next().and_then(|l| l.split_once('x')) {
                    if let (Ok(w), Ok(h)) = (
                        w.trim().parse(),
                        h.trim()
                            .trim_end_matches(|c: char| !c.is_ascii_digit())
                            .parse(),
                    ) {
                        return Some((w, h));
                    }
                }
            }
        }
    }
    let v = std::fs::read_to_string("/sys/class/graphics/fb0/virtual_size").ok()?;
    let (w, h) = v.trim().split_once(',')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

/// `ui.rotation` in degrees; `auto` = 270 on a portrait panel (the ThinkSmart View standing in
/// landscape, as on the device), else 0.
pub fn rotation(setting: &str, kind: Kind) -> u32 {
    match setting {
        "90" => 90,
        "180" => 180,
        "270" => 270,
        "0" => 0,
        _ => match kind {
            Kind::Gpu | Kind::Software => match panel_size() {
                Some((w, h)) if h > w => 270,
                _ => 0,
            },
            _ => 0,
        },
    }
}

/// Re-executes home-companion with the software renderer (the GPU path failed before anything else was
/// opened). Returns only if exec itself failed.
pub fn reexec_software(why: &str) -> String {
    log::warn!(event = "renderer_fallback", reason = why; "GPU renderer failed ({why}): restarting with the software renderer");
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => return format!("current_exe: {e}"),
    };
    let mut args: Vec<std::ffi::OsString> = Vec::new();
    let mut it = std::env::args_os().skip(1);
    while let Some(a) = it.next() {
        if a == "--renderer" {
            it.next();
            continue;
        }
        args.push(a);
    }
    args.push("--renderer".into());
    args.push("software".into());
    let err = std::process::Command::new(exe)
        .args(args)
        .env("QUACK_RENDERER_FALLBACK", "1")
        .exec();
    format!("exec: {err}")
}

/// The window and whatever must live as long as it (console guard, fbdev loop).
pub struct Prepared<S: Screen> {
    pub screen: S,
    pub kind: Kind,
    pub rotation: u32,
    pub panel_size: (u32, u32),
    pub orientation: SharedOrientation,
    fb: Option<(Rc<MinimalSoftwareWindow>, Output)>,
    _vt: Option<VtGuard>,
}

impl<S: Screen> Prepared<S> {
    /// Software/headless `MinimalSoftwareWindow` handle (for runtime resize in tests/QA).
    pub fn fb_window(&self) -> Option<Rc<MinimalSoftwareWindow>> {
        self.fb.as_ref().map(|(w, _)| Rc::clone(w))
    }
}

/// Software, headless: our platform, the `sw` build of the screen.
pub fn prepare_fb(
    kind: Kind,
    framebuffer: &Path,
    rotation: u32,
) -> Result<Prepared<super::sw::CompanionWindow>, String> {
    let fb = if kind == Kind::Software {
        match Framebuffer::open(framebuffer) {
            Ok(f) => {
                log::info!("framebuffer: {}", f.info);
                Some(f)
            }
            Err(e) => {
                // Nothing to show on, but the satellite still works.
                log::error!("{e}: running headless");
                None
            }
        }
    } else {
        None
    };
    let rotation = if fb.is_some() { rotation } else { 0 };
    let vt = if fb.is_some() {
        VtGuard::enter()
            .map_err(|e| log::warn!("console left in text mode: {e}"))
            .ok()
    } else {
        None
    };
    let window = platform_fb::install()?;
    let panel_size = fb
        .as_ref()
        .map(|f| (f.xres, f.yres))
        .unwrap_or_else(|| {
            if rotation % 180 == 90 {
                (platform_fb::SCREEN_H, platform_fb::SCREEN_W)
            } else {
                (platform_fb::SCREEN_W, platform_fb::SCREEN_H)
            }
        });
    let orientation = SharedOrientation::new(panel_size.0, panel_size.1, rotation as u16);
    let out = Output::new(fb, rotation);
    window.set_size(out.window_size());
    let screen =
        <super::sw::CompanionWindow as Screen>::create().map_err(|e| format!("window: {e}"))?;
    screen.set_gpu_renderer(false);
    Ok(Prepared {
        screen,
        kind,
        rotation,
        panel_size,
        orientation,
        fb: Some((window, out)),
        _vt: vt,
    })
}

/// The simulator's window (winit, software renderer).
pub fn prepare_window() -> Result<Prepared<super::sw::CompanionWindow>, String> {
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .select()
        .map_err(|e| format!("winit backend (software renderer): {e}"))?;
    let screen =
        <super::sw::CompanionWindow as Screen>::create().map_err(|e| format!("window: {e}"))?;
    let panel_size = (platform_fb::SCREEN_W, platform_fb::SCREEN_H);
    Ok(Prepared {
        screen,
        kind: Kind::Window,
        rotation: 0,
        panel_size,
        orientation: SharedOrientation::new(panel_size.0, panel_size.1, 0),
        fb: None,
        _vt: None,
    })
}

/// The GPU path. Err = fall back (re-exec) with the reason.
#[cfg(feature = "gpu")]
pub fn prepare_gpu(rotation: u32) -> Result<Prepared<super::gpu::CompanionWindow>, String> {
    if let Some(why) = gpu_unavailable() {
        return Err(why);
    }
    let vt = VtGuard::enter()
        .map_err(|e| log::warn!("console left in text mode: {e}"))
        .ok();
    slint::BackendSelector::new()
        .backend_name("linuxkms".into())
        .renderer_name("femtovg".into())
        .select()
        .map_err(|e| format!("linuxkms + femtovg: {e}"))?;
    let screen = <super::gpu::CompanionWindow as Screen>::create()
        .map_err(|e| format!("linuxkms + femtovg window: {e}"))?;
    screen.set_gpu_renderer(true);
    let size = screen.window().size();
    let panel_size = panel_size().unwrap_or_else(|| {
        if rotation % 180 == 90 {
            (size.height, size.width)
        } else {
            (size.width, size.height)
        }
    });
    let orientation = SharedOrientation::new(panel_size.0, panel_size.1, rotation as u16);
    log::info!(
        "gpu output {}x{} (panel {}x{}, rotation {rotation})",
        size.width,
        size.height,
        panel_size.0,
        panel_size.1
    );
    Ok(Prepared {
        screen,
        kind: Kind::Gpu,
        rotation,
        panel_size,
        orientation,
        fb: None,
        _vt: vt,
    })
}

/// Applies all pending commands and reports whether a command sender is still alive.
#[cfg(test)]
fn drain_commands(commands: &Receiver<UiCommand>, mut apply: impl FnMut(UiCommand)) -> bool {
    loop {
        match commands.try_recv() {
            Ok(cmd) => apply(cmd),
            Err(std::sync::mpsc::TryRecvError::Empty) => return true,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => return false,
        }
    }
}

/// What the UI loop needs besides the screen.
pub struct UiContext {
    pub character: Option<Rc<character::Character>>,
    pub opts: UiOptions,
    pub core: Sender<CoreEvent>,
    pub commands: Receiver<UiCommand>,
    pub touch: Option<Receiver<TouchEvent>>,
    pub touch_wake: Option<TouchWakeHandle>,
    /// Volume keys and the accelerometer (sensors.rs).
    pub wake: Option<Receiver<WakeSource>>,
    /// The weather thread (crate::ha): `None` = no real data.
    pub weather: Option<Receiver<Option<crate::ha::weather::Weather>>>,
    /// Home Assistant's cards thread (crate::ha::hub): what it says and what the screen tells it.
    pub hub: Option<(
        Receiver<crate::ha::hub::HubMsg>,
        std::sync::mpsc::Sender<crate::ha::hub::HubCmd>,
    )>,
    /// The setup of Home Assistant (crate::ha::setup): Settings → Home Assistant.
    pub ha_setup: Option<crate::ha::setup::Setup>,
    pub fps: u32,
    pub exit_after: Option<f64>,
    pub screenshot: Option<PathBuf>,
    pub stop_requested: fn() -> bool,
    pub sounds_bench: Option<super::sounds_bench::Bench>,
    /// "Casa", Home Assistant's frontend (`[web]`, None = off).
    pub web: Option<super::webview::WebOptions>,
    /// Project Quack live controller + audio player (when `[quack] enabled = true`).
    pub quack: Option<(
        std::sync::Arc<crate::quack_bridge::QuackApplianceController>,
        audio::Player,
    )>,
    /// Committed accelerometer orientation changes in degrees clockwise (sensors.rs).
    pub orientation_rx: Option<Receiver<u16>>,
    /// Declarative board orientation profile.
    pub orientation_profile: BoardOrientationProfile,
    /// True when a hardware accelerometer was probed at startup.
    pub orientation_sensor_available: bool,
    /// A numeric installer rotation pins the first and all subsequent appliance frames.
    pub install_rotation_fixed: bool,
}

fn appliance_rotation(
    kind: Kind,
    fixed: bool,
    qa_override: bool,
    simulated: impl FnOnce() -> u16,
    sensor_or_initial: u16,
    initial: u16,
) -> u16 {
    match kind {
        Kind::Gpu | Kind::Software if qa_override => simulated(),
        Kind::Gpu | Kind::Software if fixed => initial,
        Kind::Gpu | Kind::Software => sensor_or_initial,
        Kind::Window | Kind::Headless => simulated(),
    }
}

/// Runs the screen until quit (core stopped, signal, `--exit-after`, window closed).
pub fn run<S: Screen>(p: Prepared<S>, ctx: UiContext) -> Result<(), String> {
    let Prepared {
        screen,
        kind,
        orientation,
        fb,
        _vt,
        ..
    } = p;
    let allow_startup_welcome =
        ctx.opts.demo.is_none() && ctx.opts.screen.animations && ctx.screenshot.is_none();
    let ui = Ui::new(screen, ctx.character.clone(), ctx.opts, ctx.core.clone())?;
    // Wire Project Quack UI driver AFTER `Ui::new` (`ui.wire`) so Quack callbacks are active.
    let quack_driver = ctx.quack.map(|(controller, player)| {
        let (lw, lh) = orientation.logical_size();
        controller.runtime().ctx.set_orientation_snapshot(
            quack_agent::state::DisplayOrientationSnapshot {
                active_stance: orientation.stance_name().to_string(),
                rotation_deg: orientation.rotation_deg(),
                viewport: [lw, lh],
                sensor_available: ctx.orientation_sensor_available,
            },
        );
        let initial_stance = orientation.stance_name();
        std::thread::spawn(move || {
            write_camera_orientation_file(Path::new(CAMERA_ORIENTATION_FILE), initial_stance);
            write_settled_orientation_file(Path::new(SETTLED_ORIENTATION_FILE), initial_stance);
        });
        let mut driver = crate::quack_bridge::QuackUiDriver::new(
            controller,
            player,
            ctx.core.clone(),
        );
        driver.wire_callbacks(&ui.screen);
        driver.wire_brightness(&ui);
        driver.sync_now(&ui.screen);
        driver.begin_startup_welcome(&ui.screen, allow_startup_welcome);
        Rc::new(RefCell::new(driver))
    });
    // The Home Assistant button opens "Casa" instead of telling the core.
    let casa = ctx.web.map(|mut w| {
        w.gpu = kind == Kind::Gpu;
        let casa = super::webview::Casa::new(ui.clone(), w);
        let c = Rc::downgrade(&casa);
        let u = Rc::downgrade(&ui);
        ui.screen.on_home_assistant_clicked(move || {
            if u.upgrade()
                .is_some_and(|u| u.link_instead_of_home_assistant())
            {
                return;
            }
            if let Some(c) = c.upgrade() {
                c.open();
            }
        });
        casa
    });
    let quit = Rc::new(Cell::new(false));
    let start = Instant::now();
    let booster = crate::boost::InteractiveBooster::new_system();
    crate::preload::spawn_self_preload();

    let pressed = Rc::new(Cell::new(false));
    let drain_touch_core: Rc<dyn Fn() -> bool> = {
        let ui = ui.clone();
        let casa = casa.clone();
        let touch = ctx.touch;
        let touch_wake = ctx.touch_wake.clone();
        let booster = booster.clone();
        let pressed = Rc::clone(&pressed);
        Rc::new(move || {
            if let Some(w) = &touch_wake {
                w.clear_pending();
            }
            let mut had_touch = false;
            if let Some(t) = &touch {
                let mut raw = Vec::new();
                while let Ok(ev) = t.try_recv() {
                    raw.push(ev);
                }
                for ev in super::touch::coalesce_events(raw) {
                    had_touch = true;
                    super::auto_presence::set_touch_held(ev.kind != TouchKind::Up);
                    match ev.kind {
                        TouchKind::Down => {
                            booster.pulse(Duration::from_millis(2500));
                            ui.wake(WakeSource::Touch);
                        }
                        TouchKind::Move => {
                            booster.pulse(Duration::from_millis(2500));
                        }
                        TouchKind::Up => {}
                    }
                    if casa.as_ref().is_some_and(|c| c.touch(&ev)) {
                        continue;
                    }
                    #[cfg(all(feature = "gpu", feature = "qa-render-detail"))]
                    if matches!(ev.kind, TouchKind::Down | TouchKind::Move) {
                        i_slint_backend_linuxkms::quack_qa_frame_cpu::mark_pointer_input(
                            ev.kind == TouchKind::Move,
                        );
                    }
                    let position = LogicalPosition::new(ev.x, ev.y);
                    let button = slint::platform::PointerEventButton::Left;
                    let e = match ev.kind {
                        TouchKind::Down => {
                            pressed.set(true);
                            ui.screen.window().dispatch_event(
                                slint::platform::WindowEvent::PointerMoved { position },
                            );
                            slint::platform::WindowEvent::PointerPressed { position, button }
                        }
                        TouchKind::Move => slint::platform::WindowEvent::PointerMoved { position },
                        TouchKind::Up if pressed.replace(false) => {
                            slint::platform::WindowEvent::PointerReleased { position, button }
                        }
                        TouchKind::Up => continue,
                    };
                    ui.screen.window().dispatch_event(e);
                }
            }
            had_touch
        })
    };

    let fb_queue = fb.as_ref().and_then(|_| platform_fb::current_event_queue());
    let ui_wake = UiLoopWake::new(fb_queue.clone());
    struct GlobalWakeGuard;
    impl Drop for GlobalWakeGuard {
        fn drop(&mut self) {
            *GLOBAL_UI_WAKE.lock().unwrap_or_else(|e| e.into_inner()) = None;
            UI_DRAIN_CB.with(|cell| {
                *cell.borrow_mut() = None;
            });
        }
    }
    *GLOBAL_UI_WAKE.lock().unwrap_or_else(|e| e.into_inner()) = Some(ui_wake.clone());
    let _global_wake_guard = GlobalWakeGuard;

    struct TouchDrainGuard;
    impl Drop for TouchDrainGuard {
        fn drop(&mut self) {
            super::auto_presence::set_touch_held(false);
            TOUCH_DRAIN_CB.with(|cell| {
                *cell.borrow_mut() = None;
            });
        }
    }
    let drain_touch_wake_cb: Rc<dyn Fn()> = {
        let drain_touch_core = Rc::clone(&drain_touch_core);
        Rc::new(move || {
            if drain_touch_core() {
                UI_DRAIN_CB.with(|cell| {
                    let cb = cell.borrow().as_ref().cloned();
                    if let Some(cb) = cb {
                        cb(true);
                    }
                });
            }
        })
    };
    TOUCH_DRAIN_CB.with(|cell| {
        *cell.borrow_mut() = Some(drain_touch_wake_cb);
    });
    let _touch_cb_guard = TouchDrainGuard;
    if let Some(wake_handle) = &ctx.touch_wake {
        let fb_queue = fb_queue.clone();
        wake_handle.set_callback(Box::new(move || {
            let invoke = || {
                TOUCH_DRAIN_CB.with(|cell| {
                    let cb = cell.borrow().as_ref().cloned();
                    if let Some(cb) = cb {
                        cb();
                    }
                });
            };
            if let Some(q) = &fb_queue {
                q.push(Box::new(invoke));
            } else if let Err(err) = slint::invoke_from_event_loop(invoke) {
                log::debug!("touch wake invoke_from_event_loop skipped: {err}");
            }
        }));
    }

    if let Some(driver_rc) = quack_driver.as_ref() {
        let wake = ui_wake.clone();
        driver_rc
            .borrow()
            .controller()
            .set_ui_wake_callback(Box::new(move || {
                wake.wake();
            }));
    }

    let command_relay = CommandRelay::spawn(ctx.commands, ui_wake.clone());
    let drain_timer = Rc::new(Timer::default());
    let drain_step_slot: Rc<RefCell<Option<Rc<dyn Fn(bool)>>>> = Rc::new(RefCell::new(None));
    struct DrainSlotGuard(Rc<RefCell<Option<Rc<dyn Fn(bool)>>>>);
    impl Drop for DrainSlotGuard {
        fn drop(&mut self) {
            *self.0.borrow_mut() = None;
        }
    }
    let _drain_slot_guard = DrainSlotGuard(Rc::clone(&drain_step_slot));
    {
        struct DrainState<S: Screen> {
            ui: Rc<Ui<S>>,
            quit: Rc<Cell<bool>>,
            command_relay: Arc<CommandRelay>,
            wake: Option<Receiver<WakeSource>>,
            drain_touch_core: Rc<dyn Fn() -> bool>,
            booster: crate::boost::InteractiveBooster,
            weather: Option<Receiver<Option<crate::ha::weather::Weather>>>,
            hub: Option<Receiver<crate::ha::hub::HubMsg>>,
            exit_after: Option<f64>,
            screenshot: Option<PathBuf>,
            stop: fn() -> bool,
            sounds_bench: Option<super::sounds_bench::Bench>,
            orientation_rx: Option<Receiver<u16>>,
            orientation_profile: BoardOrientationProfile,
            orientation_sensor_available: bool,
            install_rotation_fixed: bool,
            initial_rotation: u16,
            shared_orientation: SharedOrientation,
            last_sensor_deg: u16,
            applied_deg: u16,
            quack_driver: Option<Rc<RefCell<crate::quack_bridge::QuackUiDriver>>>,
            cadence: DrainCadence,
        }

        let hub = ctx.hub.map(|(rx, tx)| {
            ui.set_hub(tx);
            rx
        });
        if let Some(s) = ctx.ha_setup {
            ui.set_ha_setup(s);
        }
        let initial_rotation = orientation.rotation_deg();
        let fast_interval = Duration::from_millis(if quack_driver.is_some() { 16 } else { 20 });
        let state = Rc::new(RefCell::new(DrainState {
            ui: ui.clone(),
            quit: quit.clone(),
            command_relay,
            wake: ctx.wake,
            drain_touch_core: Rc::clone(&drain_touch_core),
            booster: booster.clone(),
            weather: ctx.weather,
            hub,
            exit_after: ctx.exit_after,
            screenshot: ctx.screenshot.clone(),
            stop: ctx.stop_requested,
            sounds_bench: ctx.sounds_bench,
            orientation_rx: ctx.orientation_rx,
            orientation_profile: ctx.orientation_profile,
            orientation_sensor_available: ctx.orientation_sensor_available,
            install_rotation_fixed: ctx.install_rotation_fixed,
            initial_rotation,
            shared_orientation: orientation.clone(),
            last_sensor_deg: initial_rotation,
            applied_deg: initial_rotation,
            quack_driver,
            cadence: DrainCadence::new(fast_interval, start),
        }));

        let drain_step: Rc<dyn Fn(bool)> = {
            let state = Rc::clone(&state);
            let drain_timer = Rc::clone(&drain_timer);
            let drain_step_weak = Rc::downgrade(&drain_step_slot);
            let fb_queue_quit = fb_queue.clone();
            Rc::new(move |handled_touch: bool| {
                let Ok(mut s) = state.try_borrow_mut() else {
                    return;
                };
                if s.quit.get() {
                    return;
                }
                #[cfg(test)]
                TEST_DRAIN_TICKS.fetch_add(1, Ordering::Relaxed);

                let now = Instant::now();
                let mut had_activity = handled_touch;
                let ui = Rc::clone(&s.ui);
                let booster = s.booster.clone();
                let (core_running, drained_cmds) = s.command_relay.drain(|cmd| {
                    if matches!(
                        &cmd,
                        UiCommand::MirrorVideo(Some(_)) | UiCommand::Music(Some(_))
                    ) {
                        booster.pulse(Duration::from_millis(2500));
                    }
                    ui.apply(cmd);
                });
                had_activity |= drained_cmds;
                ui.poll_mirror();
                had_activity |= (s.drain_touch_core)();
                if let Some(w) = &s.wake {
                    while let Ok(why) = w.try_recv() {
                        had_activity = true;
                        booster.pulse(Duration::from_millis(2500));
                        ui.wake(why);
                    }
                }
                // After the wake events: the pair's own key presses never wake what it put to sleep.
                if super::backlight::take_sleep_request() {
                    had_activity = true;
                    booster.release_for_sleep();
                    ui.sleep();
                }
                if let Some(w) = &s.weather {
                    // Only the latest matters.
                    if let Some(last) = w.try_iter().last() {
                        had_activity = true;
                        ui.set_weather(last);
                    }
                }
                if let Some(h) = &s.hub {
                    while let Ok(m) = h.try_recv() {
                        had_activity = true;
                        ui.apply_hub(m);
                    }
                }
                if crate::signals::take_wake() {
                    had_activity = true;
                    log::info!("SIGUSR1: waking the screen");
                    booster.pulse(Duration::from_millis(2500));
                    ui.wake(WakeSource::Signal);
                }
                if crate::signals::take_shot() {
                    had_activity = true;
                    log::info!("SIGUSR2: a screenshot");
                    ui.request_screenshot();
                }
                ui.poll();
                let mut next_sensor_deg = None;
                if let Some(orx) = &s.orientation_rx {
                    while let Ok(sensor_deg) = orx.try_recv() {
                        next_sensor_deg = Some(sensor_deg);
                    }
                }
                if let Some(sensor_deg) = next_sensor_deg {
                    had_activity = true;
                    s.last_sensor_deg = sensor_deg;
                }
                let mut qa_lease_active = false;
                if let Some(driver_rc) = s.quack_driver.clone()
                    && let Ok(mut driver) = driver_rc.try_borrow_mut()
                {
                    qa_lease_active = driver.qa_orientation_override_active();
                    // Persisted household preferences from older builds are safe to leave on disk.
                    // Only the simulator (or an active `qa` lease) honors these controls; unleased
                    // appliances remain strictly accelerometer-only or install-fixed.
                    let desired_deg = appliance_rotation(
                        kind,
                        s.install_rotation_fixed,
                        qa_lease_active,
                        || s.orientation_profile.resolve_rotation(driver.orientation_mode(), s.last_sensor_deg),
                        s.last_sensor_deg,
                        s.initial_rotation,
                    );
                    if desired_deg != s.applied_deg {
                        had_activity = true;
                        booster.pulse(Duration::from_millis(2500));
                        let delta_deg =
                            super::orientation::signed_rotation_delta_deg(s.applied_deg, desired_deg);
                        s.applied_deg = desired_deg;
                        ui.screen.set_orient_delta_deg(delta_deg);
                        s.shared_orientation.set_rotation_deg(desired_deg);
                        let (lw, lh) = s.shared_orientation.logical_size();
                        match kind {
                            #[cfg(feature = "gpu")]
                            Kind::Gpu => {
                                if let Err(err) = i_slint_backend_linuxkms::set_runtime_rotation(desired_deg) {
                                    log::warn!("runtime KMS rotation {desired_deg}° failed: {err}");
                                } else {
                                    let _ = slint::invoke_from_event_loop(|| {});
                                }
                            }
                            #[cfg(not(feature = "gpu"))]
                            Kind::Gpu => {}
                            Kind::Window => {
                                ui.screen
                                    .window()
                                    .set_size(slint::PhysicalSize::new(lw, lh));
                            }
                            Kind::Software | Kind::Headless => {
                                // `platform_fb::run` picks up `shared_orientation` on the next frame.
                            }
                        }
                        let stance = s.shared_orientation.stance_name();
                        driver.set_orientation_snapshot(
                            quack_agent::state::DisplayOrientationSnapshot {
                                active_stance: stance.to_string(),
                                rotation_deg: desired_deg,
                                viewport: [lw, lh],
                                sensor_available: s.orientation_sensor_available,
                            },
                        );
                        // Skip settled disk persistence when driven by a QA orientation override so
                        // sync_all() does not contend with SettingsStore ext4 journal writes during QA.
                        let persist_settled = !qa_lease_active;
                        std::thread::spawn(move || {
                            write_camera_orientation_file(Path::new(CAMERA_ORIENTATION_FILE), stance);
                            if persist_settled {
                                write_settled_orientation_file(
                                    Path::new(SETTLED_ORIENTATION_FILE),
                                    stance,
                                );
                            }
                        });
                        log::info!(
                            event = "orientation_applied",
                            rotation = desired_deg,
                            stance = stance,
                            width = lw,
                            height = lh;
                            "display rotated to {} ({}°, {}×{})",
                            stance,
                            desired_deg,
                            lw,
                            lh
                        );
                    }
                    driver.poll(&ui.screen, ui.phase());
                }
                if let Some(bench) = &mut s.sounds_bench {
                    bench.poll(&ui.screen);
                }
                if had_activity {
                    s.cadence.note_activity(now);
                }
                let elapsed = start.elapsed();
                let exit_remaining = s.exit_after.map(|secs| {
                    Duration::from_secs_f64(secs.max(0.0)).saturating_sub(elapsed)
                });
                let expired = exit_remaining.is_some_and(|rem| rem.is_zero());
                if (expired || (s.stop)() || !core_running) && !s.quit.get() {
                    if !core_running {
                        log::warn!(event = "core_gone"; "core command channel closed, closing the screen");
                    }
                    if let Some(path) = &s.screenshot {
                        if let Err(e) = save_png(&ui.screen, path) {
                            log::error!("screenshot {}: {e}", path.display());
                        }
                    }
                    s.quit.set(true);
                    drain_timer.stop();
                    if let Some(q) = &fb_queue_quit {
                        q.request_quit();
                    }
                    let _ = slint::quit_event_loop();
                    return;
                }
                let phase = ui.phase();
                let page = ui.screen.get_page();
                let activity = DrainActivity {
                    in_active_phase: !matches!(phase, Phase::Home | Phase::Offline),
                    mirror_active: ui.has_active_mirror(),
                    loading: ui.is_loading(),
                    pending_background_ui: ui.has_pending_background_ui(),
                    cameras_open: page == "cameras",
                    youtube_playing: ui.screen.is_youtube_actively_playing(),
                    music_playing: ui.screen.get_music_active() && !ui.screen.get_music_paused(),
                    wake_enroll_open: ui.screen.is_wake_enroll_open(),
                    canvas_active: ui.screen.is_canvas_active() || page == "play",
                    startup_welcome_active: ui.screen.is_startup_welcome_active(),
                    sounds_overlay_active: ui.screen.is_sounds_overlay_active(),
                    sounds_bench_active: s.sounds_bench.is_some(),
                    qa_lease_active,
                };
                let next_interval = s.cadence.next_interval(now, activity, exit_remaining);
                let step_weak = drain_step_weak.clone();
                drain_timer.start(TimerMode::SingleShot, next_interval, move || {
                    if let Some(slot) = step_weak.upgrade() {
                        let cb = slot.borrow().as_ref().cloned();
                        if let Some(cb) = cb {
                            cb(false);
                        }
                    }
                });
            })
        };
        *drain_step_slot.borrow_mut() = Some(Rc::clone(&drain_step));
        UI_DRAIN_CB.with(|cell| {
            *cell.borrow_mut() = Some(Rc::clone(&drain_step));
        });
        let step_weak = Rc::downgrade(&drain_step_slot);
        drain_timer.start(TimerMode::SingleShot, Duration::from_millis(1), move || {
            if let Some(slot) = step_weak.upgrade() {
                let cb = slot.borrow().as_ref().cloned();
                if let Some(cb) = cb {
                    cb(false);
                }
            }
        });
    }
    let clock = Timer::default();
    {
        let ui = ui.clone();
        let last = Cell::new(Instant::now());
        clock.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            ui.tick_clock();
            if last.get().elapsed() >= Duration::from_secs(60) {
                last.set(Instant::now());
                let (frames, cpu) = ui.take_frame_stats();
                log::info!(
                    event = "screen_stats",
                    frames = frames,
                    frame_cpu_ms = if frames > 0 { cpu.as_secs_f64() * 1e3 / frames as f64 } else { 0.0 },
                    backlight = ui.backlight_level().map_or(-1, |l| l as i64);
                    "screen: {frames} animation frames in the last minute"
                );
            }
        });
    }
    // No rendering notifier on the GPU path: with one, Slint 1.18's femtovg renderer sizes the
    // canvas from the window instead of the rotated surface, and a rotated screen (270 on the
    // ThinkSmart View) is drawn shifted off the panel.

    log::info!(event = "renderer", renderer = kind.name(); "renderer {}", kind.name());
    let r = match fb {
        Some((window, mut out)) => {
            platform_fb::run(&window, &mut out, &orientation, &quit, ctx.fps.max(15));
            Ok(())
        }
        None => {
            let mut retries = 0u8;
            loop {
                match ui.screen.run() {
                    Ok(()) => break Ok(()),
                    Err(e) => {
                        let msg = e.to_string();
                        if !quit.get()
                            && retries < 5
                            && msg.contains("Device or resource busy")
                        {
                            retries += 1;
                            log::warn!(
                                "event loop transient DRM EBUSY ({retries}/5): {msg}; retrying"
                            );
                            std::thread::sleep(Duration::from_millis(50));
                            continue;
                        }
                        break Err(format!("event loop: {e}"));
                    }
                }
            }
        }
    };
    ui.on_exit();
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_drain_keeps_an_idle_core_running() {
        let (_tx, rx) = std::sync::mpsc::channel();
        assert!(drain_commands(&rx, |_| panic!("unexpected command")));
    }

    #[test]
    fn command_drain_delivers_pending_commands_before_reporting_shutdown() {
        let (tx, rx) = std::sync::mpsc::channel();
        let notifications = [40, 60].map(|percent| UiCommand::Volume {
            percent,
            muted: false,
            reveal: false,
        });
        for notification in &notifications {
            tx.send(notification.clone()).unwrap();
        }
        drop(tx);
        let mut delivered = Vec::new();
        let running = drain_commands(&rx, |cmd| delivered.push(cmd));
        assert_eq!(delivered, notifications);
        assert!(!running);
        assert!(!drain_commands(&rx, |_| panic!("unexpected command")));
    }

    #[test]
    fn old_manual_preference_cannot_override_appliance_auto_or_fixed_mount() {
        assert_eq!(appliance_rotation(Kind::Gpu, false, false, || 0, 270, 0), 270);
        assert_eq!(appliance_rotation(Kind::Gpu, true, false, || 270, 270, 180), 180);
        assert_eq!(appliance_rotation(Kind::Software, true, false, || 270, 270, 0), 0);
        assert_eq!(appliance_rotation(Kind::Headless, false, false, || 0, 270, 270), 0);
    }

    #[test]
    fn qa_lease_override_allows_simulated_orientation_on_gpu() {
        // Active QA lease honors simulated() even when fixed=true or sensor reports landscape (270).
        assert_eq!(appliance_rotation(Kind::Gpu, false, true, || 0, 270, 180), 0);
        assert_eq!(appliance_rotation(Kind::Gpu, true, true, || 0, 270, 180), 0);
        assert_eq!(appliance_rotation(Kind::Software, true, true, || 0, 270, 180), 0);
    }

    #[test]
    fn drain_cadence_settles_to_idle_and_wakes_immediately_on_activity() {
        let fast = Duration::from_millis(16);
        let t0 = Instant::now();
        let mut cadence = DrainCadence::new(fast, t0);
        let idle = DrainActivity::default();

        // Within initial active hold, cadence stays fast.
        assert_eq!(cadence.next_interval(t0 + Duration::from_millis(100), idle, None), fast);

        // Once active hold elapses and no continuous workload is active, cadence settles to idle.
        let settled = t0 + ACTIVE_HOLD_DURATION + Duration::from_millis(10);
        assert_eq!(cadence.next_interval(settled, idle, None), IDLE_DRAIN_INTERVAL);
        assert!(IDLE_DRAIN_INTERVAL >= Duration::from_millis(500));

        // Discrete activity immediately restores fast cadence for ACTIVE_HOLD_DURATION.
        cadence.note_activity(settled);
        assert_eq!(cadence.next_interval(settled, idle, None), fast);
        assert_eq!(
            cadence.next_interval(settled + ACTIVE_HOLD_DURATION + Duration::from_millis(1), idle, None),
            IDLE_DRAIN_INTERVAL
        );

        // Continuous active states keep fast cadence even past active_until.
        let later = settled + Duration::from_secs(10);
        assert_eq!(
            cadence.next_interval(later, DrainActivity { in_active_phase: true, ..idle }, None),
            fast
        );
        assert_eq!(
            cadence.next_interval(later, DrainActivity { mirror_active: true, ..idle }, None),
            fast
        );
        assert_eq!(
            cadence.next_interval(later, DrainActivity { qa_lease_active: true, ..idle }, None),
            fast
        );
        assert_eq!(
            cadence.next_interval(later, DrainActivity { youtube_playing: true, ..idle }, None),
            fast
        );
        assert_eq!(
            cadence.next_interval(later, DrainActivity { cameras_open: true, ..idle }, None),
            fast
        );

        // Short `exit_after` clamps idle cadence so CLI runs never overshoot.
        assert_eq!(
            cadence.next_interval(later, idle, Some(Duration::from_millis(120))),
            Duration::from_millis(120)
        );
    }

    #[cfg(feature = "fbdev")]
    #[test]
    fn idle_ui_loop_stays_bounded_and_wakes_promptly_on_command() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, mpsc};

        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let (core_tx, _core_rx) = mpsc::channel();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        cmd_tx.send(UiCommand::View(crate::core::Phase::Home)).unwrap();

        let idle_ticks_sample = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let background_ticks_sample = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let wake_latency_ms = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX));
        let observed_volume_55 = Arc::new(AtomicBool::new(false));
        let idle_ticks_bg = Arc::clone(&idle_ticks_sample);
        let background_ticks_bg = Arc::clone(&background_ticks_sample);
        let wake_latency_bg = Arc::clone(&wake_latency_ms);
        let observed_bg = Arc::clone(&observed_volume_55);

        let driver_thread = std::thread::spawn(move || {
            // Let initial startup + active hold window settle.
            std::thread::sleep(Duration::from_millis(750));
            let t0 = TEST_DRAIN_TICKS.load(Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(800));
            let t1 = TEST_DRAIN_TICKS.load(Ordering::Relaxed);
            idle_ticks_bg.store(t1.saturating_sub(t0), Ordering::Release);

            // A background wake can prompt a drain even when no commands or visible
            // work are pending. Four such wakes must not hold the fast timer open.
            for _ in 0..4 {
                wake_ui_loop();
                std::thread::sleep(Duration::from_millis(200));
            }
            let after_background = TEST_DRAIN_TICKS.load(Ordering::Relaxed);
            background_ticks_bg.store(after_background.saturating_sub(t1), Ordering::Release);

            // Send a command while idle and verify demand-driven wakeup happens promptly.
            let sent = Instant::now();
            let before_wake = TEST_DRAIN_TICKS.load(Ordering::Relaxed);
            let _ = cmd_tx.send(UiCommand::Volume {
                percent: 55,
                muted: false,
                reveal: false,
            });
            while sent.elapsed() < Duration::from_millis(500) {
                if TEST_DRAIN_TICKS.load(Ordering::Relaxed) > before_wake {
                    wake_latency_bg.store(sent.elapsed().as_millis() as u64, Ordering::Release);
                    observed_bg.store(true, Ordering::Release);
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            // Drop cmd_tx so the UI loop shuts down cleanly.
            drop(cmd_tx);
        });

        let opts = UiOptions {
            locales: locale::repo_locales(),
            language: "en".into(),
            sample_weather: false,
            demo: None,
            screen: super::super::screen::ScreenOptions {
                animations: false,
                ..Default::default()
            },
            state_dir: None,
            ha_linked: false,
            ha_host: None,
            setup_at_start: false,
            first_start: crate::settings::FirstStart {
                language: false,
                home_assistant: false,
            },
            link: None,
            quack_managed_character: true,
        };
        let ctx = UiContext {
            character: None,
            opts,
            core: core_tx,
            commands: cmd_rx,
            touch: None,
            touch_wake: None,
            wake: None,
            weather: None,
            hub: None,
            ha_setup: None,
            fps: 60,
            exit_after: Some(4.0),
            screenshot: None,
            stop_requested: || false,
            sounds_bench: None,
            web: None,
            quack: None,
            orientation_rx: None,
            orientation_profile: BoardOrientationProfile::default(),
            orientation_sensor_available: false,
            install_rotation_fixed: true,
        };
        run(prepared, ctx).unwrap();
        driver_thread.join().unwrap();

        let idle_ticks = idle_ticks_sample.load(Ordering::Acquire);
        assert!(
            idle_ticks <= 3,
            "idle UI drain must settle instead of spinning at 50-62.5 Hz (observed {idle_ticks} ticks in 800 ms)"
        );
        assert!(
            observed_volume_55.load(Ordering::Acquire),
            "command sent during idle must wake the UI loop"
        );
        let background_ticks = background_ticks_sample.load(Ordering::Acquire);
        assert!(
            (4..=8).contains(&background_ticks),
            "four background wakes must drain promptly without a fast timer hold (observed {background_ticks} ticks in 800 ms)"
        );
        let latency = wake_latency_ms.load(Ordering::Acquire);
        assert!(
            latency < 200,
            "demand-driven command wake must be prompt (< 200 ms), got {latency} ms"
        );
    }
}
