// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! home-companion's body, `home-companion`: a Wyoming satellite for Home Assistant with the wake
//! word on the device, the companion screen and local timers. The binary (src/main.rs) wires
//! the threads; the pieces live here so the tests can drive them.

pub mod airplay;
pub mod alarms;
pub mod args;
pub mod audio_recovery;
pub mod boost;
pub mod brain_link;
pub mod camera_ui;
pub mod cameras;
pub mod companion_ui;
pub mod dial;
pub mod config;
pub mod conversation;
pub mod core;
pub mod cues;
pub mod ha;
pub mod history;
pub mod logger;
pub mod music;
pub mod preload;
pub mod presence;
pub mod quack_bridge;
pub mod reflex;
pub mod repeat;
pub mod settings;
pub mod spectrum;
pub mod subcommands;
pub mod suspend;
pub mod timers;
pub mod ui;
pub mod update;
pub mod usage;
pub mod voice;
pub mod volume;
pub mod wake_enroll;
pub mod wake_models;
pub mod wake_thread;

pub mod signals {
    //! SIGINT, SIGTERM and SIGHUP only set a flag; every loop checks it and leaves normally,
    //! so the console mode, the audio and the Wyoming server are restored and closed. SIGUSR1
    //! wakes the screen as a touch would (a test hook: `systemctl kill -s USR1 home-companion`); SIGUSR2
    //! saves the screen as it is now as PNG in `[ui] screenshot_dir`
    //! (`systemctl kill -s USR2 home-companion`: Home Assistant's view included).

    use std::sync::atomic::{AtomicBool, Ordering};

    pub static STOP: AtomicBool = AtomicBool::new(false);
    pub static WAKE: AtomicBool = AtomicBool::new(false);
    pub static SHOT: AtomicBool = AtomicBool::new(false);
    /// Set with STOP: after the normal shutdown the program executes itself again (the
    /// first start picked Home Assistant: what needs its address is wired only at start).
    pub static RESTART: AtomicBool = AtomicBool::new(false);

    /// A clean stop, then the same program again with the same arguments (main.rs).
    pub fn request_restart() {
        RESTART.store(true, Ordering::Relaxed);
        STOP.store(true, Ordering::Relaxed);
    }

    pub fn restart_requested() -> bool {
        RESTART.load(Ordering::Relaxed)
    }

    extern "C" fn on_signal(_: libc::c_int) {
        STOP.store(true, Ordering::Relaxed);
    }

    extern "C" fn on_wake(_: libc::c_int) {
        WAKE.store(true, Ordering::Relaxed);
    }

    extern "C" fn on_shot(_: libc::c_int) {
        SHOT.store(true, Ordering::Relaxed);
    }

    pub fn install() {
        // SAFETY: the handler only stores to an atomic.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_signal as *const () as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                libc::sigaction(sig, &sa, std::ptr::null_mut());
            }
            sa.sa_sigaction = on_wake as *const () as usize;
            libc::sigaction(libc::SIGUSR1, &sa, std::ptr::null_mut());
            sa.sa_sigaction = on_shot as *const () as usize;
            libc::sigaction(libc::SIGUSR2, &sa, std::ptr::null_mut());
        }
    }

    pub fn stop_requested() -> bool {
        STOP.load(Ordering::Relaxed)
    }

    /// True once per SIGUSR2.
    pub fn take_shot() -> bool {
        SHOT.swap(false, Ordering::Relaxed)
    }

    /// True once per SIGUSR1.
    pub fn take_wake() -> bool {
        WAKE.swap(false, Ordering::Relaxed)
    }
}

/// Exit codes (architecture section 5).
pub mod exit {
    pub const OK: u8 = 0;
    pub const USAGE: u8 = 1;
    pub const SUBSYSTEM: u8 = 2;
    pub const RENDERER: u8 = 3;
    pub const DATA: u8 = 4;
    /// Not an error: the first start saved Home Assistant's address and the body must start
    /// again (under systemd, `Restart=on-failure` does it and pulls in the units it wants, the
    /// web helper among them; elsewhere the program executes itself).
    pub const RESTART: u8 = 5;
}

/// Loads the wake model named by the configuration (honoring persisted Quack `wake_word` choice
/// when `[quack] enabled = true`) and builds the `Info` Home Assistant gets.
pub fn wake_model(cfg: &config::Config) -> Result<wakeword::Model, String> {
    if cfg.quack.enabled {
        let persisted = quack_agent::state::SettingsStore::open(&cfg.state_dir())
            .ok()
            .map(|store| store.get());
        let models = wake_models::discover_wake_models_with_config(
            &cfg.state_dir(),
            std::path::Path::new(&cfg.character.dir),
            &cfg.wake_word.model,
            &cfg.quack.wake,
        );
        let mww_only: Vec<_> = models
            .into_iter()
            .filter(|m| m.engine == wakeword::WakeEngineKind::MicroWakeWord)
            .collect();
        let active = wake_models::resolve_active_wake_models(
            &mww_only,
            persisted
                .as_ref()
                .map(|s| s.active_wake_words.as_slice())
                .unwrap_or(&[]),
            persisted.as_ref().and_then(|s| s.wake_word.as_deref()),
            &cfg.quack.wake.active,
            &cfg.wake_word.model,
            1,
        );
        if let Some(chosen) = active.first() {
            return wakeword::Model::load(&chosen.manifest_path).map_err(|e| e.to_string());
        }
    }
    if cfg.wake_word.model.is_empty() {
        return Err(format!(
            "no wake word model: {}/wakeword has no *.json and wake_word.model is empty",
            cfg.character.dir
        ));
    }
    wakeword::Model::load(std::path::Path::new(&cfg.wake_word.model)).map_err(|e| e.to_string())
}

/// Builds the Project Quack multi-slot [`wakeword::WakeManager`] (up to 4 concurrent
/// `microWakeWord v2` and/or `Rustpotter` wake words) from persisted settings + config.
pub fn build_quack_wake_manager(
    cfg: &config::Config,
) -> Result<
    (
        wakeword::WakeManager,
        Vec<wake_models::WakeWordModelInfo>,
        wakeword::WakeSensitivityLevel,
    ),
    String,
> {
    let persisted = quack_agent::state::SettingsStore::open(&cfg.state_dir())
        .ok()
        .map(|store| store.get());
    let all = wake_models::discover_wake_models_with_config(
        &cfg.state_dir(),
        std::path::Path::new(&cfg.character.dir),
        &cfg.wake_word.model,
        &cfg.quack.wake,
    );
    let active = wake_models::resolve_active_wake_models(
        &all,
        persisted
            .as_ref()
            .map(|s| s.active_wake_words.as_slice())
            .unwrap_or(&[]),
        persisted.as_ref().and_then(|s| s.wake_word.as_deref()),
        &cfg.quack.wake.active,
        &cfg.wake_word.model,
        cfg.quack.wake.max_active,
    );
    let sens_str = persisted
        .as_ref()
        .map(|s| s.wake_sensitivity.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(cfg.quack.wake.sensitivity.as_str());
    let sensitivity = wakeword::WakeSensitivityLevel::parse(sens_str).unwrap_or_default();
    let base_cfg = cfg.detector_config();
    let specs: Vec<wakeword::WakeSlotSpec> = active
        .iter()
        .map(|m| m.to_slot_spec(&base_cfg, sensitivity))
        .collect();
    let refractory = std::time::Duration::from_secs_f32(cfg.wake_word.refractory_seconds.max(0.0));
    let manager = wakeword::WakeManager::from_slots(&specs, refractory).map_err(|e| e.to_string())?;
    Ok((manager, active, sensitivity))
}

pub fn satellite_info(cfg: &config::Config, model: &wakeword::Model) -> wyoming::Info {
    let m = &model.manifest;
    let attribution = wyoming::Attribution {
        name: m.author.clone().unwrap_or_else(|| "unknown".into()),
        url: m.website.clone().unwrap_or_default(),
    };
    wyoming::Info::for_satellite(wyoming::SatelliteInfo {
        name: cfg.satellite.name.clone(),
        area: Some(cfg.satellite.area.clone()).filter(|a| !a.is_empty()),
        description: Some("home-companion".into()),
        version: env!("CARGO_PKG_VERSION").into(),
        attribution: wyoming::Attribution {
            name: "home-companion".into(),
            url: "https://github.com/m0s4ik/home-companion".into(),
        },
        has_vad: false,
        wake_program_name: "home-companion-microwakeword".into(),
        wake_models: vec![wyoming::WakeModelInfo {
            name: model.name.clone(),
            phrase: model.phrase().to_string(),
            languages: model.languages(),
            attribution,
            description: Some(model.phrase().to_string()),
            version: Some(m.version.to_string()),
        }],
    })
}

#[cfg(feature = "qa")]
pub mod quack_qa;
