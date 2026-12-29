// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! `home-companion`: home-companion's body. See `home-companion --help` and `packaging/INSTALL.md`.
//!
//! Start-up order matters: the screen (renderer) is set up first, on the main thread, before
//! any other thread exists and before the sound card and the port are opened, so a failed GPU
//! start can re-execute the program with the software renderer.

use std::path::Path;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use quack::args::{self, Command};
use quack::config::{self, Config, Source};
use quack::core::{Core, CoreConfig, CoreEvent, Deps, MicControl, UiEvent};
use quack::settings::Settings;
use quack::timers::{Timers, now_unix};
use quack::ui::Screen;
use quack::ui::backlight::Levels;
use quack::ui::renderer::{self, Kind, Prepared, UiContext};
use quack::ui::screen::{Demo, ScreenOptions, UiOptions};
use quack::{exit, logger, signals, subcommands, wake_thread};

fn main() -> ExitCode {
    let a = match args::parse(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("quack: {e}");
            }
            eprintln!("{}", args::USAGE);
            return ExitCode::from(if e.is_empty() { exit::OK } else { exit::USAGE });
        }
    };
    match a.command {
        Command::VoiceLicenses => {
            println!("{}", include_str!("../../wakeword/THIRD_PARTY.md"));
            println!("Silero VAD v6.3\n{}", include_str!("../../../third_party/silero-vad/LICENSE"));
            return ExitCode::SUCCESS;
        }
        Command::Version => {
            println!("quack {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Command::ResetConsole => {
            return match quack::ui::platform_fb::reset_console() {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("quack: {e}");
                    ExitCode::from(exit::SUBSYSTEM)
                }
            };
        }
        Command::PrepareStage { ref packs } => {
            for pack in packs {
                if let Err(err) = quack::presence::prepare_stage_idle(pack) {
                    eprintln!("quack: {}: {err}", pack.display());
                    return ExitCode::from(exit::DATA);
                }
            }
            return ExitCode::SUCCESS;
        }
        _ => {}
    }
    let (mut cfg, source) = match config::load(a.config.as_deref(), a.simulator) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("quack: config: {e}");
            return ExitCode::from(exit::USAGE);
        }
    };
    if let Some(r) = &a.renderer {
        cfg.ui.renderer = r.clone();
    }
    let logger = match logger::Logger::new(&cfg.log.format, &cfg.log.level, &cfg.log.file) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("quack: {e}");
            return ExitCode::from(exit::USAGE);
        }
    };
    let _ = logger.install();
    match &source {
        Source::File(p) => log::info!("config {}", p.display()),
        Source::Missing(p) => log::warn!("{} not found: defaults used", p.display()),
    }
    // The language and Home Assistant's address chosen on the screen (settings.toml).
    let saved = Settings::in_dir(&cfg.state_dir());
    let first = quack::settings::apply(&mut cfg, &saved);
    log::debug!("effective configuration:\n{}", cfg.to_toml());
    let result = match a.command {
        Command::PrintConfig => {
            print!("{}", cfg.to_toml());
            Ok(())
        }
        Command::CheckConfig => subcommands::check_config(&cfg, &source),
        Command::PreflightJson => subcommands::preflight_json(&cfg, &source),
        Command::WebLogin => quack::ui::webview::login_line(&cfg).map(|l| println!("{l}")),
        Command::WebUrl => quack::ui::webview::configured_page(&cfg)
            .map(|l| println!("{l}")),
        Command::HaSetup { ref action } => subcommands::ha_setup(&cfg, action),
        Command::AudioProbe => subcommands::audio_probe(&cfg),
        Command::PresenceProbe {
            vcnl4200,
            ultrasound,
            simulate,
            hf_rolloff_db,
            samples,
        } => subcommands::presence_probe(&cfg, vcnl4200, ultrasound, simulate, hf_rolloff_db, samples),
        Command::MicLevels { seconds } => subcommands::mic_levels(&cfg, seconds),
        Command::WakeTest { ref files } => subcommands::wake_test(&cfg, files).map(|_| ()),
        Command::Run => {
            let code = run(&a, cfg, first);
            if signals::restart_requested() {
                return restart();
            }
            return code;
        }
        Command::Version | Command::VoiceLicenses | Command::ResetConsole | Command::PrepareStage { .. } => unreachable!(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("quack: {e}");
            ExitCode::from(exit::DATA)
        }
    }
}

/// Relaunches after a clean shutdown. Under systemd, [`exit::RESTART`] triggers
/// `Restart=on-failure`. Outside systemd, re-execute with the same arguments.
fn restart() -> ExitCode {
    use std::os::unix::process::CommandExt;
    if std::env::var_os("INVOCATION_ID").is_some() {
        log::info!(event = "restart"; "Restart requested: exit {} for systemd to relaunch Quack", exit::RESTART);
        log::logger().flush();
        return ExitCode::from(exit::RESTART);
    }
    log::info!(event = "restart"; "Restart requested: relaunching Quack");
    log::logger().flush();
    let err = match std::env::current_exe() {
        Ok(exe) => std::process::Command::new(exe)
            .args(std::env::args_os().skip(1))
            .exec()
            .to_string(),
        Err(e) => format!("current_exe: {e}"),
    };
    log::error!("restart: {err}");
    ExitCode::from(exit::RESTART)
}

fn run(a: &args::Args, cfg: Config, first: quack::settings::FirstStart) -> ExitCode {
    // Before any thread exists (environment changes are not thread safe).
    if (a.simulator || cfg.ui.renderer == "window")
        && std::env::var_os("SLINT_SCALE_FACTOR").is_none()
    {
        // The glyphs are pre-rendered at the .slint sizes; scale 1 shows the device's pixels.
        // SAFETY: no other thread exists yet.
        unsafe { std::env::set_var("SLINT_SCALE_FACTOR", "1") };
    }
    signals::install();
    if std::env::var_os("QUACK_RENDERER_FALLBACK").is_some() || std::env::var_os("HOME_COMPANION_RENDERER_FALLBACK").is_some() {
        log::warn!(event = "renderer_fallback"; "running with the software renderer after the GPU renderer failed");
    }

    let state_dir = cfg.state_dir();
    let settings = Settings::in_dir(&state_dir);
    let language = cfg.character.language.clone();

    // The screen.
    let kind = renderer::choose(&cfg.ui.renderer);
    let mut rotation = renderer::rotation(&cfg.ui.rotation, kind);
    let appliance = matches!(kind, Kind::Gpu | Kind::Software);
    let install_rotation_fixed = appliance && cfg.ui.rotation != "auto";
    let accel_dir = appliance
        .then(|| quack::ui::sensors::find_accelerometer(&cfg.screen.accelerometer))
        .flatten();
    let profile = &cfg.quack.orientation;
    if appliance
        && !install_rotation_fixed
        && renderer::panel_size().is_none_or(|size| size == (profile.native_width, profile.native_height))
    {
        use quack::ui::orientation::{OrientationClassifier, SETTLED_ORIENTATION_FILE};
        let classifier = OrientationClassifier::new(profile.clone(), rotation as u16);
        let boot_rotation = accel_dir
            .as_deref()
            .and_then(quack::ui::sensors::accelerometer_sample)
            .and_then(|g| classifier.initial_candidate(g));
        let saved_rotation = || {
            let saved = std::fs::read_to_string(SETTLED_ORIENTATION_FILE).ok()?;
            match saved.trim() {
                "portrait" => Some(profile.portrait_rotation()),
                "landscape" => Some(profile.landscape_rotation()),
                _ => None,
            }
        };
        if let Some(initial) = boot_rotation.or_else(saved_rotation) {
            rotation = initial.into();
        }
    }
    let demo = a.state.as_deref().and_then(Demo::parse);
    // The explicit screenshot/demo route may still use an installed creative pack.
    let character = demo.as_ref().and_then(|_| {
        match character::load(Path::new(&cfg.character.dir)) {
            Ok(c) => Some(Rc::new(c)),
            Err(e) => {
                log::warn!("demo character {}: {}", cfg.character.dir, e.join("; "));
                None
            }
        }
    });
    let quack_managed_character = demo.is_none();
    let opts = UiOptions {
        locales: cfg.paths.locales_dir.clone().into(),
        language,
        // The simulator shows the sample weather unless Home Assistant gives the real one.
        sample_weather: kind == Kind::Window
            && weather_config(a, &cfg, std::sync::Arc::new(cfg.ha_auth())).is_none(),
        demo,
        screen: ScreenOptions {
            backlight: cfg.screen.backlight.clone(),
            levels: Levels {
                idle: cfg.screen.idle_brightness,
                active: cfg.screen.active_brightness,
            },
            night_levels: Levels {
                idle: cfg.screen.night_brightness,
                active: cfg.screen.night_active_brightness,
            },
            auto: cfg.brightness_curve(),
            awake_seconds: cfg.screen.awake_seconds,
            animations: cfg.screen.animations,
            loading_seconds: cfg.screen.loading_seconds,
        },
        state_dir: a.state.is_none().then(|| state_dir.clone()),
        ha_linked: cfg.ha_linked(),
        ha_host: cfg.ha_host(),
        setup_at_start: matches!(kind, Kind::Gpu | Kind::Software),
        quack_managed_character,
        first_start: first,
        link: (a.state.is_none())
            .then(|| cfg.enabled_ha_url())
            .flatten()
            .map(|hass_url| quack::ha::link::LinkSetup {
                hass_url,
                port: cfg.home_assistant.link_port,
                state_dir: state_dir.clone(),
                name: String::new(),
                done_text: String::new(),
                failed_text: String::new(),
            }),
    };
    match kind {
        #[cfg(feature = "gpu")]
        Kind::Gpu => {
            // Keep KMS, the touch transform and the splash on the same installed rotation.
            // SAFETY: no other thread exists yet.
            unsafe { std::env::set_var("SLINT_KMS_ROTATION", rotation.to_string()) };
            match renderer::prepare_gpu(rotation) {
                Ok(p) => go(a, &cfg, p, character, opts, settings, accel_dir),
                Err(why) => {
                    let e = renderer::reexec_software(&why);
                    log::error!("{e}");
                    ExitCode::from(exit::RENDERER)
                }
            }
        }
        #[cfg(not(feature = "gpu"))]
        Kind::Gpu => {
            let e = renderer::reexec_software("built without the gpu feature");
            log::error!("{e}");
            ExitCode::from(exit::RENDERER)
        }
        Kind::Window => match renderer::prepare_window() {
            Ok(p) => go(a, &cfg, p, character, opts, settings, accel_dir),
            Err(e) => {
                log::error!("{e}");
                ExitCode::from(exit::RENDERER)
            }
        },
        Kind::Software | Kind::Headless => {
            match renderer::prepare_fb(kind, Path::new(&cfg.ui.framebuffer), rotation) {
                Ok(p) => go(a, &cfg, p, character, opts, settings, accel_dir),
                Err(e) => {
                    log::error!("{e}");
                    ExitCode::from(exit::RENDERER)
                }
            }
        }
    }
}

/// Retain the wire name of older directed HA events, including custom names when their
/// metadata is still present. The stock alias survives removal of the pack directory.
fn legacy_ha_event_device(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("character.toml"))
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .and_then(|manifest| manifest.get("name")?.as_str().map(str::to_owned))
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "Alfred".to_owned())
}

/// Starts audio, wake words and the core, then runs the screen.
fn go<S: Screen>(
    a: &args::Args,
    cfg: &Config,
    prepared: Prepared<S>,
    character: Option<Rc<character::Character>>,
    opts: UiOptions,
    settings: Settings,
    accel_dir: Option<std::path::PathBuf>,
) -> ExitCode {
    let (core_tx, core_rx) = mpsc::channel::<CoreEvent>();
    let (ui_tx, ui_rx) = mpsc::channel();
    let mic = Arc::new(MicControl::default());
    // The wake word's sensitivity chosen in Settings: applied by the wake word thread on its
    // first frame, around the cutoff the detector is made with.
    let sensitivity = settings.wake_sensitivity();
    if sensitivity != quack::settings::WakeSensitivity::Normal {
        mic.set_wake_sensitivity(sensitivity);
    }

    // Touch (device only).
    let (touch, touch_wake) = if matches!(prepared.kind, Kind::Gpu | Kind::Software)
        && !cfg.ui.touch.is_empty()
    {
        let dev = if cfg.ui.touch == "auto" {
            quack::ui::touch::find_device()
        } else {
            Some(cfg.ui.touch.clone().into())
        };
        match dev {
            Some(d) => {
                let (tx, rx) = mpsc::channel();
                let wake_handle = quack::ui::touch::TouchWakeHandle::new();
                let wake_for_thread = wake_handle.clone();
                match quack::ui::touch::spawn_shared(
                    &d,
                    prepared.orientation.clone(),
                    tx,
                    move || wake_for_thread.notify(),
                ) {
                    Ok(_) => (Some(rx), Some(wake_handle)),
                    Err(e) => {
                        log::warn!("touch: {e}");
                        (None, None)
                    }
                }
            }
            None => {
                log::warn!("touch: no multi-touch device in /dev/input");
                (None, None)
            }
        }
    } else {
        (None, None)
    };

    // Declarative board orientation profile synced to the detected panel geometry.
    let mut orientation_profile = cfg.quack.orientation.clone();
    orientation_profile.native_width = prepared.panel_size.0;
    orientation_profile.native_height = prepared.panel_size.1;
    orientation_profile.default_rotation = prepared.rotation as u16;
    if prepared.panel_size.0 >= prepared.panel_size.1 && orientation_profile.allowed_rotations == [270, 0] {
        orientation_profile.allowed_rotations = vec![0, 90];
    }

    // Volume keys (volume and wake) and the accelerometer (wake + auto-portrait), device only.
    let vcnl_active = Arc::new(AtomicBool::new(false));
    let mut orientation_rx = None;
    let mut orientation_sensor_available = false;
    let wake_sources = if matches!(prepared.kind, Kind::Gpu | Kind::Software) {
        let (tx, rx) = mpsc::channel();
        if cfg.screen.keys {
            quack::ui::sensors::spawn_keys(
                &quack::ui::sensors::find_key_devices(),
                &tx,
                Some(core_tx.clone()),
            );
        }
        // The light sensor is read by the motion thread for auto-brightness and presence.
        let light = match quack::ui::light::find_bus() {
            Some(bus) => match quack::ui::light::Als::open(&bus) {
                Ok(a) => Some(a),
                Err(e) => {
                    log::warn!("light sensor: {e}: fixed brightness");
                    None
                }
            },
            None => {
                log::info!("light sensor: none found (fixed brightness)");
                None
            }
        };
        match accel_dir {
            Some(dir) => {
                orientation_sensor_available = true;
                let (otx, orx) = mpsc::channel();
                orientation_rx = Some(orx);
                quack::ui::sensors::spawn_motion_with_presence(
                    dir,
                    cfg.screen.motion_threshold,
                    Duration::from_millis(500),
                    tx,
                    light,
                    Some((orientation_profile.clone(), prepared.rotation as u16, otx)),
                    Some((Arc::clone(&vcnl_active), cfg.screen.proximity_low_power)),
                );
            }
            None if !cfg.screen.accelerometer.is_empty() => {
                log::info!("accelerometer: none found")
            }
            None => {}
        }
        Some(rx)
    } else {
        None
    };

    // Audio.
    let tx = core_tx.clone();
    let audio = match quack::audio_recovery::start(
        &cfg.audio_config(),
        Some(audio::UltrasonicConfig {
            start_active: false,
            ..audio::UltrasonicConfig::default()
        }),
        move |e| {
            let _ = tx.send(CoreEvent::Audio(e));
        },
    ) {
        Ok(audio) => audio,
        Err(code) => return ExitCode::from(code),
    };
    audio.set_ultrasonic_active(false);
    quack::volume::tune_capture_hpf(&cfg.audio.volume_card);
    log::info!(
        "audio: {} (output {} Hz)",
        cfg.audio.backend,
        audio.output_rate()
    );
    let player = audio.player();
    let volume =
        quack::volume::Volume::open(&cfg.volume_config(), &player, settings.volume());

    // Shared capture feeds the configured wake words, stop group and enrollment.
    let wake_stats = Arc::new(Mutex::new(None));
    let (manager, active_models, sensitivity) = match quack::build_quack_wake_manager(cfg)
    {
        Ok(built) => built,
        Err(e) => {
            log::error!("quack wake manager: {e}");
            audio.stop();
            return ExitCode::from(exit::DATA);
        }
    };
    let summary = quack::wake_models::format_active_wake_summary(&active_models);
    let active_ids: Vec<String> = manager
        .active_metas()
        .into_iter()
        .map(|m| m.id.clone())
        .collect();
    log::info!(
        event = "wake_manager_started",
        active_count = manager.active_count() as u64,
        sensitivity = sensitivity.as_str(),
        summary = summary.as_str();
        "Project Quack wake manager active with {} slot(s) [{}] (sensitivity={})",
        manager.active_count(),
        active_ids.join(", "),
        sensitivity.as_str()
    );
    // Offline microWakeWord v2 stop-word manager (shared MwwFrontend for `stop` + user drop-ins),
    // complemented by WhisperWake's trilingual `.qcmd` bank (`probes/reflex.qcmd`) when present.
    let stop_manager = quack::build_quack_stop_manager(cfg);
    let stop_word_enabled = stop_manager.is_some()
        || manager.has_cmd_kind(wakeword::ReflexCommandKind::Stop)
        || manager.has_cmd_kind(wakeword::ReflexCommandKind::VolUp)
        || manager.has_cmd_kind(wakeword::ReflexCommandKind::VolDown);
    let snooze_word_enabled = manager.has_cmd_kind(wakeword::ReflexCommandKind::Snooze);
    let (enroll_tx, enroll_rx) = mpsc::sync_channel::<audio::CaptureFrame>(32);
    let refractory = Duration::from_secs_f32(cfg.wake_word.refractory_seconds.max(0.0));
    // Subscribe to capture frames immediately before spawning the draining wake thread so
    // model initialization (e.g. WhisperWake ONNX session creation) never overflows the 16-frame queue.
    let frames = audio.subscribe_wake(16);
    let wake = match wake_thread::spawn_manager_wake(
        frames,
        Some(manager),
        stop_manager,
        None,
        refractory,
        mic.clone(),
        core_tx.clone(),
        Some(enroll_tx),
        wake_stats.clone(),
    ) {
        Ok(h) => h,
        Err(e) => {
            log::error!("wake word thread: {e}");
            audio.stop();
            return ExitCode::from(exit::SUBSYSTEM);
        }
    };

    // Timers.
    let (timers, loaded) = Timers::load(
        &cfg.state_dir().join("timers.json"),
        cfg.timers.overdue_limit_seconds,
        now_unix(),
    );
    if loaded.kept > 0 || !loaded.dropped.is_empty() {
        log::info!(
            "timers: {} kept, {} overdue dropped",
            loaded.kept,
            loaded.dropped.len()
        );
    }

    // The core.
    let core_cfg = CoreConfig {
        bell_repeats: cfg.timers.bell_repeats,
        bell_gap: Duration::from_secs_f32(cfg.timers.bell_gap_seconds.max(0.0)),
        fps: cfg.ui.fps,
        screenshot_dir: cfg.ui.screenshot_dir.clone().into(),
        aec_enabled: cfg.audio.aec,
        stop_word_enabled,
        snooze_word_enabled,
        night_voice_cap_pct: cfg.audio.night_voice_cap_pct,
        ..Default::default()
    };
    let quack_controller = match quack::quack_bridge::QuackApplianceController::from_config(
        cfg,
    ) {
        Ok(controller) => {
            logger::attach_device_log_store(Arc::clone(&controller.runtime().ctx.device_logs));
            controller.attach_wake_enrollment(Arc::clone(&mic), enroll_rx);
            controller.attach_audio_backends(player.clone());
            if matches!(prepared.kind, Kind::Gpu | Kind::Software) {
                controller.start_dial(cfg);
                controller.start_spotify_connect(cfg, player.clone());
            }
            if !cfg.quack.mcp_bind.is_empty() {
                let mut allow_ips = Vec::with_capacity(cfg.quack.mcp_allow_ips.len());
                let mut mcp_cfg_err: Option<String> = None;
                for raw in &cfg.quack.mcp_allow_ips {
                    match raw.parse::<std::net::IpAddr>() {
                        Ok(ip) => allow_ips.push(ip),
                        Err(e) => {
                            mcp_cfg_err =
                                Some(format!("invalid quack.mcp_allow_ips entry {raw:?}: {e}"));
                            break;
                        }
                    }
                }
                let bearer_token = if mcp_cfg_err.is_some() {
                    None
                } else {
                    let env_name = cfg.quack.mcp_bearer_token_env.trim();
                    if env_name.is_empty() {
                        None
                    } else {
                        match std::env::var(env_name) {
                            Ok(val) if !val.trim().is_empty() => Some(val),
                            Ok(_) => {
                                mcp_cfg_err = Some(format!(
                                    "quack.mcp_bearer_token_env {env_name:?} is set but empty"
                                ));
                                None
                            }
                            Err(e) => {
                                mcp_cfg_err = Some(format!(
                                    "quack.mcp_bearer_token_env {env_name:?} could not be read: {e}"
                                ));
                                None
                            }
                        }
                    }
                };
                if let Some(err) = mcp_cfg_err {
                    log::error!(
                        event = "quack_mcp_error";
                        "Project Quack MCP HTTP not started: {err}"
                    );
                } else {
                    match controller.start_mcp_http_with_auth(
                        &cfg.quack.mcp_bind,
                        allow_ips,
                        bearer_token,
                    ) {
                        Ok(addr) => {
                            log::info!(
                                event = "quack_mcp_listening",
                                addr = addr.to_string().as_str();
                                "Project Quack MCP HTTP server listening on {addr}"
                            );
                        }
                        Err(e) => {
                            log::error!(
                                event = "quack_mcp_error";
                                "Project Quack MCP HTTP failed: {e}"
                            );
                        }
                    }
                }
            }
            if cfg.quack.companion_enabled && !cfg.quack.companion_bind.is_empty() {
                match controller.start_companion_server(cfg) {
                    Ok(addr) => {
                        log::info!(
                            event = "quack_companion_listening",
                            addr = addr.to_string().as_str();
                            "Local Web Companion listening on {addr}"
                        );
                    }
                    Err(e) => {
                        log::warn!(
                            event = "quack_companion_error";
                            "Local Web Companion failed to start: {e}"
                        );
                    }
                }
            }
            log::info!(
                event = "quack_direct_voice_active",
                model = cfg.quack.model.as_str(),
                ha_configured = controller.runtime().home_configured();
                "Project Quack direct voice active (model={}, ha_configured={})",
                cfg.quack.model,
                controller.runtime().home_configured()
            );
            controller
        }
        Err(e) => {
            log::error!(event = "quack_init_error"; "Project Quack init failed: {e}");
            audio.stop();
            return ExitCode::from(exit::SUBSYSTEM);
        }
    };

    let capture_rate = audio.ultrasonic_capture_rate();
    let shared_audio = Arc::new(Mutex::new(Some(audio)));
    let snapshot_from_telem = |telem: audio::SpatialTelemetry,
                               win: Option<audio::SpatialTurnWindow>|
     -> quack_agent::trace::SpatialTurnSnapshot {
        let w = win.unwrap_or_else(|| audio::SpatialTurnWindow::from_telemetry(telem));
        quack_agent::trace::SpatialTurnSnapshot {
            tdoa_samples: telem.tdoa_samples,
            coherence: telem.coherence,
            mvdr_suppression_db: telem.mvdr_suppression_db,
            cdr_avg_gain: telem.cdr_avg_gain,
            noise_frozen: telem.noise_frozen,
            noise_hops: telem.noise_hops,
            rollbacks: telem.rollbacks,
            health: telem.health.as_str().to_string(),
            aec_active: telem.aec_active,
            peak_mvdr_suppression_db: w.peak_mvdr_suppression_db,
            peak_coherence: w.peak_coherence,
            tdoa_at_peak_coherence: w.tdoa_at_peak_coherence,
            min_cdr_gain: w.min_cdr_gain,
            aec_active_any: w.aec_active_any,
            failover_any: w.failover_any,
            rollbacks_delta: w.rollbacks_delta(),
            acoustics: Some(quack_agent::trace::AcousticLevels {
                capture_clip_samples: [w.cap_ch0_clip_delta(), w.cap_ch1_clip_delta()],
                processed_clip_samples: w.post_clip_delta(),
                capture_peak: [w.max_cap_ch0_peak, w.max_cap_ch1_peak],
                processed_peak: w.max_out_peak,
                peak_imbalance_db: w.max_cap_imbalance_db,
                peak_capture_rms_dbfs: [w.max_cap_ch0_rms_dbfs, w.max_cap_ch1_rms_dbfs],
                peak_processed_rms_dbfs: w.max_out_rms_dbfs,
            }),
        }
    };
    let qa_spatial_live = Arc::clone(&shared_audio);
    let qa_spatial_turn = Arc::clone(&shared_audio);
    let qa_spatial_begin = Arc::clone(&shared_audio);
    let last_shadow_rescue_blocks = Arc::new(std::sync::atomic::AtomicU64::new(0));
    quack_controller.runtime().ctx.traces.set_spatial_hooks(
        Arc::new(move || {
            let guard = qa_spatial_live.lock().ok()?;
            let telem = guard.as_ref()?.spatial_telemetry()?;
            Some(snapshot_from_telem(telem, None))
        }),
        Arc::new(move || {
            let guard = qa_spatial_turn.lock().ok()?;
            let audio = guard.as_ref()?;
            let st = audio.stats();
            let prev = last_shadow_rescue_blocks.swap(
                st.aec_shadow_rescue_blocks,
                std::sync::atomic::Ordering::Relaxed,
            );
            let delta = if st.aec_shadow_rescue_blocks >= prev {
                st.aec_shadow_rescue_blocks - prev
            } else {
                // Counter restarted after Aec3::reset_cold; report all rescues since reset.
                st.aec_shadow_rescue_blocks
            };
            if delta > 0 {
                log::info!(
                    event = "aec_double_talk_rescue",
                    rescue_blocks = st.aec_shadow_rescue_blocks,
                    delta_blocks = delta,
                    path_resets = st.aec_shadow_path_resets,
                    base_delay_ms = st.aec_shadow_delay_ms.unwrap_or(-1.0),
                    running_erle_db = st.aec_shadow_erle_db.unwrap_or(-1.0);
                    "AEC3 linear shadow rescued double-talk during voice turn"
                );
            }
            let win = audio.take_spatial_turn_window()?;
            Some(snapshot_from_telem(win.latest, Some(win)))
        }),
        Arc::new(move || {
            if let Ok(guard) = qa_spatial_begin.lock()
                && let Some(a) = guard.as_ref()
            {
                a.reset_spatial_turn_window();
            }
        }),
    );
    let qa_set = Arc::clone(&shared_audio);
    let qa_obs = Arc::clone(&shared_audio);
    quack_controller.attach_presence_hardware(
        Arc::clone(&vcnl_active),
        Arc::new(move |active| {
            if let Some(ref a) = *qa_set.lock().unwrap() {
                a.set_ultrasonic_active(active);
            }
        }),
        Arc::new(move || {
            qa_obs
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|a| a.ultrasonic_observation())
        }),
        capture_rate,
    );

    let music = if cfg.airplay.enabled {
        let tx = core_tx.clone();
        match quack::airplay::Music::start(
            &cfg.airplay,
            &cfg.satellite.name,
            &cfg.state_dir(),
            player.clone(),
            move |e| {
                let _ = tx.send(CoreEvent::Music(e));
            },
        ) {
            Ok(m) => Some(m),
            Err(e) => {
                log::warn!(event = "airplay_error"; "AirPlay: {e}: off");
                None
            }
        }
    } else {
        None
    };
    let sounds_bench = if prepared.kind == Kind::Headless && a.state.is_none() {
        std::env::var_os("QUACK_SOUNDS_BENCH").and_then(|root| {
            std::fs::canonicalize(root)
                .map_err(|e| e.to_string())
                .and_then(|root| {
                    quack::ui::sounds_bench::Bench::open(root, player.clone())
                })
                .map_err(|e| log::error!("Sounds bench: {e}"))
                .ok()
        })
    } else {
        None
    };
    let ui_player = player.clone();
    let deps = Deps {
        player,
        ui: ui_tx,
        mic,
        audio: Some(Arc::clone(&shared_audio)),
        timers,
        alarms: quack::alarms::Alarms::load(&cfg.state_dir().join("alarms.json")),
        settings: Some(settings),
        volume: Some(volume),
        wake_stats,
        stop_flag: Some(&signals::STOP),
        music,
    };
    let core = Core::new(
        core_cfg,
        deps,
        Arc::clone(&quack_controller),
        core_tx.clone(),
    );
    let core_thread = match std::thread::Builder::new()
        .name("core".into())
        .spawn(move || core.run(core_rx))
    {
        Ok(h) => h,
        Err(e) => {
            log::error!("core thread: {e}");
            return ExitCode::from(exit::SUBSYSTEM);
        }
    };
    if let Some(t) = a.auto_talk_at {
        let tx = core_tx.clone();
        let _ = std::thread::Builder::new()
            .name("auto-talk".into())
            .spawn(move || {
                std::thread::sleep(Duration::from_secs_f64(t));
                let _ = tx.send(CoreEvent::Ui(UiEvent::Talk));
            });
    }

    // The weather from Home Assistant's WebSocket API (its own thread; nothing blocks on it).
    let weather = weather_config(a, cfg, std::sync::Arc::new(cfg.ha_auth())).and_then(|wc| {
        let (tx, rx) = mpsc::channel();
        match quack::ha::spawn_weather(wc, tx, signals::stop_requested) {
            Ok(_) => Some(rx),
            Err(e) => {
                log::warn!("weather thread: {e}");
                None
            }
        }
    });

    // Cards and screen events from Home Assistant (one WebSocket connection, its own thread).
    // Never starts on Keel-only units or when `home_assistant` is disabled in `[[home.providers]]`.
    let hub = a
        .state
        .is_none()
        .then(|| cfg.enabled_ha_url())
        .flatten()
        .and_then(|url| {
            let hc = quack::ha::hub::HubConfig {
                url,
                auth: std::sync::Arc::new(cfg.ha_auth()),
                device: legacy_ha_event_device(Path::new(&cfg.character.dir)),
            };
            match quack::ha::hub::spawn(hc, signals::stop_requested) {
                Ok((rx, tx, _)) => Some((rx, tx)),
                Err(e) => {
                    log::warn!("Home Assistant hub thread: {e}");
                    None
                }
            }
        });

    // Settings → Home Assistant: the setup after the QR link and its checks (own thread).
    let ha_setup = (a.state.is_none() && opts.demo.is_none() && cfg.enabled_ha_url().is_some())
        .then(|| {
            let sc = cfg.setup_config(Arc::new(cfg.ha_auth()));
            quack::ha::setup::spawn(sc, signals::stop_requested)
                .map_err(|e| log::warn!("Home Assistant setup thread: {e}"))
                .ok()
        })
        .flatten();

    // The screen, until quit.
    let web = if opts.demo.is_none() {
        quack::ui::webview::configured_page(cfg)
            .ok()
            .map(|page| quack::ui::webview::WebOptions {
                cfg: cfg.web.clone(),
                locales: opts.locales.clone(),
                language: opts.language.clone(),
                state_dir: cfg.state_dir(),
                gpu: false,
                page,
                audio: std::env::var_os("QUACK_WEB_AUDIO_SOCKET").and_then(|path| {
                    match quack::ui::webview::WebAudio::start(Path::new(&path), ui_player.clone()) {
                        Ok(audio) => Some(audio),
                        Err(err) => {
                            log::warn!("YouTube TV audio unavailable: {err}");
                            None
                        }
                    }
                }),
            })
    } else {
        None
    };
    let quack = opts.demo.is_none().then_some((quack_controller, ui_player));
    let ctx = UiContext {
        character,
        opts,
        core: core_tx.clone(),
        commands: ui_rx,
        touch,
        touch_wake,
        wake: wake_sources,
        weather,
        hub,
        ha_setup,
        fps: cfg.ui.fps,
        exit_after: a.exit_after,
        screenshot: a.screenshot.clone(),
        stop_requested: signals::stop_requested,
        sounds_bench,
        web,
        quack,
        orientation_rx,
        orientation_profile,
        orientation_sensor_available,
        install_rotation_fixed: cfg.ui.rotation != "auto",
    };
    let ui_result = renderer::run(prepared, ctx);
    if let Err(e) = &ui_result {
        log::error!("{e}");
    }
    let _ = core_tx.send(CoreEvent::Quit);
    let result = core_thread.join();
    if let Some(a) = shared_audio.lock().unwrap().take() {
        a.stop();
    }
    let summary = match result {
        Ok(s) => s,
        Err(_) => {
            log::error!("the core thread panicked");
            return ExitCode::from(exit::SUBSYSTEM);
        }
    };
    let _ = wake.join();
    log::info!(event = "exit", code = summary.exit_code as i64; "exit {}", summary.exit_code);
    log::logger().flush();
    if summary.exit_code != 0 {
        return ExitCode::from(summary.exit_code as u8);
    }
    if ui_result.is_err() {
        ExitCode::from(exit::RENDERER)
    } else {
        ExitCode::SUCCESS
    }
}

/// The weather thread's settings; none in demo mode (`--state` shows the sample).
fn weather_config(
    a: &args::Args,
    cfg: &Config,
    auth: std::sync::Arc<quack::ha::auth::Auth>,
) -> Option<quack::ha::WeatherConfig> {
    if a.state.is_some() {
        return None;
    }
    cfg.weather_config(auth)
}
