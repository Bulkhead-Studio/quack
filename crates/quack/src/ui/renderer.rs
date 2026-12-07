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
//! On every backend a 20 ms `slint::Timer` drains the core's commands and the touch events.

use std::cell::{Cell, RefCell};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use slint::platform::software_renderer::MinimalSoftwareWindow;
use slint::{LogicalPosition, Timer, TimerMode};

use super::Screen;
use super::backlight::WakeSource;
use super::orientation::{
    BoardOrientationProfile, CAMERA_ORIENTATION_FILE, SETTLED_ORIENTATION_FILE, SharedOrientation,
    write_camera_orientation_file, write_settled_orientation_file,
};
use super::platform_fb::{self, Framebuffer, Output, VtGuard};
use super::screen::{Ui, UiOptions, save_png};
use super::touch::{TouchEvent, TouchKind, TouchWakeHandle};
use crate::core::{CoreEvent, UiCommand};

thread_local! {
    static TOUCH_DRAIN_CB: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
    static QUACK_POLL_CB: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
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
fn drain_commands(commands: &Receiver<UiCommand>, mut apply: impl FnMut(UiCommand)) -> bool {
    loop {
        match commands.try_recv() {
            Ok(cmd) => apply(cmd),
            Err(TryRecvError::Empty) => return true,
            Err(TryRecvError::Disconnected) => return false,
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
    let drain_touch: Rc<dyn Fn()> = {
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
            if let Some(t) = &touch {
                let mut raw = Vec::new();
                while let Ok(ev) = t.try_recv() {
                    raw.push(ev);
                }
                for ev in super::touch::coalesce_events(raw) {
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
        })
    };
    struct TouchDrainGuard;
    impl Drop for TouchDrainGuard {
        fn drop(&mut self) {
            super::auto_presence::set_touch_held(false);
            TOUCH_DRAIN_CB.with(|cell| {
                *cell.borrow_mut() = None;
            });
        }
    }
    TOUCH_DRAIN_CB.with(|cell| {
        *cell.borrow_mut() = Some(Rc::clone(&drain_touch));
    });
    let _touch_cb_guard = TouchDrainGuard;
    if let Some(wake_handle) = &ctx.touch_wake {
        wake_handle.set_callback(Box::new(|| {
            if let Err(err) = slint::invoke_from_event_loop(|| {
                TOUCH_DRAIN_CB.with(|cell| {
                    if let Some(cb) = cell.borrow().as_ref() {
                        cb();
                    }
                });
            }) {
                log::debug!("touch wake invoke_from_event_loop skipped: {err}");
            }
        }));
    }

    struct QuackPollGuard;
    impl Drop for QuackPollGuard {
        fn drop(&mut self) {
            QUACK_POLL_CB.with(|cell| {
                *cell.borrow_mut() = None;
            });
        }
    }
    let _quack_poll_guard = if let Some(driver_rc) = quack_driver.as_ref() {
        let poll_quack: Rc<dyn Fn()> = {
            let driver_rc = Rc::clone(driver_rc);
            let ui = ui.clone();
            Rc::new(move || {
                if let Ok(mut driver) = driver_rc.try_borrow_mut() {
                    driver.poll(&ui.screen, ui.phase());
                }
            })
        };
        QUACK_POLL_CB.with(|cell| {
            *cell.borrow_mut() = Some(poll_quack);
        });
        driver_rc
            .borrow()
            .controller()
            .set_ui_wake_callback(Box::new(|| {
                if let Err(err) = slint::invoke_from_event_loop(|| {
                    QUACK_POLL_CB.with(|cell| {
                        if let Some(cb) = cell.borrow().as_ref() {
                            cb();
                        }
                    });
                }) {
                    log::debug!("quack ui wake invoke_from_event_loop skipped: {err}");
                }
            }));
        Some(QuackPollGuard)
    } else {
        None
    };

    let drain = Timer::default();
    {
        let (ui, quit) = (ui.clone(), quit.clone());
        let (commands, wake) = (ctx.commands, ctx.wake);
        let drain_touch = Rc::clone(&drain_touch);
        let booster = booster.clone();
        let weather = ctx.weather;
        let hub = ctx.hub.map(|(rx, tx)| {
            ui.set_hub(tx);
            rx
        });
        if let Some(s) = ctx.ha_setup {
            ui.set_ha_setup(s);
        }
        let (exit_after, screenshot, stop) =
            (ctx.exit_after, ctx.screenshot.clone(), ctx.stop_requested);
        let mut sounds_bench = ctx.sounds_bench;
        let orientation_rx = ctx.orientation_rx;
        let orientation_profile = ctx.orientation_profile;
        let orientation_sensor_available = ctx.orientation_sensor_available;
        let install_rotation_fixed = ctx.install_rotation_fixed;
        let initial_rotation = orientation.rotation_deg();
        let shared_orientation = orientation.clone();
        let mut last_sensor_deg = shared_orientation.rotation_deg();
        let mut applied_deg = shared_orientation.rotation_deg();
        let drain_interval = if quack_driver.is_some() { 16 } else { 20 };
        drain.start(TimerMode::Repeated, Duration::from_millis(drain_interval), move || {
            let core_running = drain_commands(&commands, |cmd| {
                if matches!(
                    &cmd,
                    UiCommand::MirrorVideo(Some(_)) | UiCommand::Music(Some(_))
                ) {
                    booster.pulse(Duration::from_millis(2500));
                }
                ui.apply(cmd);
            });
            ui.poll_mirror();
            drain_touch();
            if let Some(w) = &wake {
                while let Ok(why) = w.try_recv() {
                    booster.pulse(Duration::from_millis(2500));
                    ui.wake(why);
                }
            }
            // After the wake events: the pair's own key presses never wake what it put to sleep.
            if super::backlight::take_sleep_request() {
                booster.release_for_sleep();
                ui.sleep();
            }
            if let Some(w) = &weather {
                // Only the latest matters.
                if let Some(last) = w.try_iter().last() {
                    ui.set_weather(last);
                }
            }
            if let Some(h) = &hub {
                while let Ok(m) = h.try_recv() {
                    ui.apply_hub(m);
                }
            }
            if crate::signals::take_wake() {
                log::info!("SIGUSR1: waking the screen");
                booster.pulse(Duration::from_millis(2500));
                ui.wake(WakeSource::Signal);
            }
            if crate::signals::take_shot() {
                log::info!("SIGUSR2: a screenshot");
                ui.request_screenshot();
            }
            ui.poll();
            if let Some(orx) = &orientation_rx {
                while let Ok(sensor_deg) = orx.try_recv() {
                    last_sensor_deg = sensor_deg;
                }
            }
            if let Some(driver_rc) = &quack_driver
                && let Ok(mut driver) = driver_rc.try_borrow_mut()
            {
                // Persisted household preferences from older builds are safe to leave on disk.
                // Only the simulator (or an active `qa` lease) honors these controls; unleased
                // appliances remain strictly accelerometer-only or install-fixed.
                let desired_deg = appliance_rotation(
                    kind,
                    install_rotation_fixed,
                    driver.qa_orientation_override_active(),
                    || orientation_profile.resolve_rotation(driver.orientation_mode(), last_sensor_deg),
                    last_sensor_deg,
                    initial_rotation,
                );
                if desired_deg != applied_deg {
                    booster.pulse(Duration::from_millis(2500));
                    let delta_deg = super::orientation::signed_rotation_delta_deg(applied_deg, desired_deg);
                    applied_deg = desired_deg;
                    ui.screen.set_orient_delta_deg(delta_deg);
                    shared_orientation.set_rotation_deg(desired_deg);
                    let (lw, lh) = shared_orientation.logical_size();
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
                    let stance = shared_orientation.stance_name();
                    driver.set_orientation_snapshot(
                        quack_agent::state::DisplayOrientationSnapshot {
                            active_stance: stance.to_string(),
                            rotation_deg: desired_deg,
                            viewport: [lw, lh],
                            sensor_available: orientation_sensor_available,
                        },
                    );
                    // Skip settled disk persistence when driven by a QA orientation override so
                    // sync_all() does not contend with SettingsStore ext4 journal writes during QA.
                    let persist_settled = !driver.qa_orientation_override_active();
                    std::thread::spawn(move || {
                        write_camera_orientation_file(Path::new(CAMERA_ORIENTATION_FILE), stance);
                        if persist_settled {
                            write_settled_orientation_file(Path::new(SETTLED_ORIENTATION_FILE), stance);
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
            if let Some(bench) = &mut sounds_bench {
                bench.poll(&ui.screen);
            }
            let expired = exit_after.is_some_and(|s| start.elapsed().as_secs_f64() >= s);
            if (expired || stop() || !core_running) && !quit.get() {
                if !core_running {
                    log::warn!(event = "core_gone"; "core command channel closed, closing the screen");
                }
                if let Some(path) = &screenshot {
                    if let Err(e) = save_png(&ui.screen, path) {
                        log::error!("screenshot {}: {e}", path.display());
                    }
                }
                quit.set(true);
                let _ = slint::quit_event_loop();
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
}
