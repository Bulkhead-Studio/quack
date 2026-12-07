// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Project Quack's touchscreen appliance and the components wired up by the binary.

pub mod airplay;
pub mod alarms;
pub mod args;
pub mod audio_recovery;
pub mod boost;
pub mod camera_ui;
pub mod cameras;
pub mod companion_ui;
pub mod config;
pub mod core;
pub mod cues;
pub mod dial;
pub mod duplex;
pub mod ha;
pub mod history;
pub mod logger;
pub mod music;
mod net;
pub mod preload;
pub mod presence;
pub mod quack_bridge;
pub mod settings;
pub mod spectrum;
pub mod subcommands;
pub mod timers;
pub mod ui;
pub mod volume;
pub mod wake_enroll;
pub mod wake_models;
pub mod wake_thread;
pub mod youtube_lounge;
pub mod youtube_player;

pub mod signals {
    //! SIGINT, SIGTERM and SIGHUP only set a flag; every loop checks it and leaves normally,
    //! so audio shuts down and the console mode is restored. SIGUSR1
    //! wakes the screen as a touch would (a test hook: `systemctl kill -s USR1 home-companion`); SIGUSR2
    //! saves the screen as it is now as PNG in `[ui] screenshot_dir`
    //! (`systemctl kill -s USR2 home-companion`: Home Assistant's view included).

    use std::sync::atomic::{AtomicBool, Ordering};

    pub static STOP: AtomicBool = AtomicBool::new(false);
    pub static WAKE: AtomicBool = AtomicBool::new(false);
    pub static SHOT: AtomicBool = AtomicBool::new(false);
    /// Set alongside STOP to request a relaunch after normal shutdown.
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
    /// Intentional shutdown that asks systemd to relaunch Quack.
    pub const RESTART: u8 = 5;
}

/// Loads the microWakeWord model for the wake-test diagnostic.
pub fn wake_model(cfg: &config::Config) -> Result<wakeword::Model, String> {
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
    if cfg.wake_word.model.is_empty() {
        return Err("no installed wake word model or configured manifest".to_owned());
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
    let custom_phrases = persisted
        .as_ref()
        .map(|s| s.custom_wake_phrases.as_slice())
        .unwrap_or(&[]);
    let persisted_active = persisted
        .as_ref()
        .map(|s| s.active_wake_words.as_slice())
        .unwrap_or(&[]);
    let legacy_wake = persisted.as_ref().and_then(|s| s.wake_word.as_deref());

    let base_models = wake_models::discover_wake_models_with_config(
        &cfg.state_dir(),
        std::path::Path::new(&cfg.character.dir),
        &cfg.wake_word.model,
        &cfg.quack.wake,
    );
    let whisper_pack = wakeword::find_whisper_wake_pack(
        Some(&cfg.state_dir()),
        Some(std::path::Path::new(&cfg.character.dir)),
    );
    let zipa_model = wakeword::find_zipa_model(
        Some(&cfg.state_dir()),
        Some(std::path::Path::new(&cfg.character.dir)),
    );
    let all = wake_models::apply_neural_wake_overlays(
        &base_models,
        whisper_pack.as_ref(),
        zipa_model.as_deref(),
        custom_phrases,
    );
    let active = wake_models::resolve_active_wake_models_with_custom(
        &all,
        custom_phrases,
        persisted_active,
        legacy_wake,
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
    let has_neural_overlay = active.iter().any(|m| {
        matches!(
            m.engine,
            wakeword::WakeEngineKind::WhisperWake | wakeword::WakeEngineKind::OpenVocab
        )
    });

    match wakeword::WakeManager::from_slots(&specs, refractory) {
        Ok(manager) if manager.active_count() > 0 => {
            let loaded_ids: std::collections::HashSet<&str> = manager
                .active_metas()
                .iter()
                .map(|m| m.id.as_str())
                .collect();
            let loaded_active: Vec<_> = active
                .into_iter()
                .filter(|m| loaded_ids.contains(m.id.as_str()))
                .collect();
            Ok((manager, loaded_active, sensitivity))
        }
        first_res if has_neural_overlay => {
            if let Err(ref e) = first_res {
                log::warn!(
                    "neural wake pack unavailable ({e}); falling back to built-in wake models"
                );
            } else {
                log::warn!(
                    "neural wake pack loaded 0 slots; falling back to built-in wake models"
                );
            }
            let fallback_active = wake_models::resolve_active_wake_models(
                &base_models,
                persisted_active,
                legacy_wake,
                &cfg.quack.wake.active,
                &cfg.wake_word.model,
                cfg.quack.wake.max_active,
            );
            let fallback_specs: Vec<wakeword::WakeSlotSpec> = fallback_active
                .iter()
                .map(|m| m.to_slot_spec(&base_cfg, sensitivity))
                .collect();
            let manager = wakeword::WakeManager::from_slots(&fallback_specs, refractory)
                .map_err(|e| e.to_string())?;
            Ok((manager, fallback_active, sensitivity))
        }
        Ok(manager) => Ok((manager, active, sensitivity)),
        Err(e) => Err(e.to_string()),
    }
}

/// Short startup cool-off for stop words so saying "Stop!" right as a timer bell begins works
/// immediately instead of dropping the first full second (empirically verified: 0 false triggers
/// on repeated bell audio and negative fixtures).
pub const STOP_WORD_COOLOFF: std::time::Duration = std::time::Duration::from_millis(250);
/// Refractory window for stop words so a single "Stop" utterance fires once.
pub const STOP_WORD_REFRACTORY: std::time::Duration = std::time::Duration::from_secs(1);
/// Maximum concurrent stop-word slots (bundled `microWakeWord v2` + user multilingual `.rpw`).
pub const MAX_ACTIVE_STOP_WORDS: usize = 8;

/// Builds the local multi-engine stop-word [`wakeword::WakeManager`] (`microWakeWord v2` +
/// optional `Rustpotter` `.rpw` drop-ins) used for ringing timers and alarms.
pub fn build_quack_stop_manager(cfg: &config::Config) -> Option<wakeword::WakeManager> {
    let models = wake_models::discover_stop_models(
        &cfg.state_dir(),
        std::path::Path::new(&cfg.character.dir),
        std::path::Path::new(&cfg.quack.characters_dir),
        &cfg.wake_word.stop_model,
        &cfg.quack.locale.spoken_languages,
        &cfg.quack.locale.ui_language,
        &cfg.character.language,
    );
    if models.is_empty() {
        return None;
    }
    let mut base_cfg = cfg.detector_config();
    base_cfg.cutoff = None;
    base_cfg.cooloff = base_cfg.cooloff.min(STOP_WORD_COOLOFF);
    base_cfg.refractory = STOP_WORD_REFRACTORY;
    let specs: Vec<wakeword::WakeSlotSpec> = models
        .iter()
        .map(|m| m.to_slot_spec(&base_cfg, wakeword::WakeSensitivityLevel::Normal))
        .collect();
    match wakeword::WakeManager::from_slots_with_limit(
        &specs,
        STOP_WORD_REFRACTORY,
        MAX_ACTIVE_STOP_WORDS,
    ) {
        Ok(mgr) if mgr.active_count() > 0 => {
            let ids: Vec<&str> = mgr.active_metas().iter().map(|m| m.id.as_str()).collect();
            log::info!(
                event = "stop_group",
                count = mgr.active_count() as u64,
                models = ids.join(",").as_str();
                "stop word manager active ({} model(s): [{}])",
                mgr.active_count(),
                ids.join(", ")
            );
            Some(mgr)
        }
        Ok(_) => None,
        Err(e) => {
            log::warn!(event = "stop_model_error"; "stop word manager init failed: {e}");
            None
        }
    }
}

#[cfg(feature = "qa")]
pub mod quack_qa;
