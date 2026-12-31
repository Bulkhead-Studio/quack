// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Wake-word model management, WhisperWake enrollment wiring, and `WakeToolBackend` adapter.

use super::*;
use crate::wake_models::WakeWordModelInfo;

/// A display can opt in before upgrading. Older builds rewrite settings.json without
/// unknown keys, so keep the request separate until the running app can persist it.
pub(super) fn apply_pending_voice_feedback(
    dir: &Path,
    settings: &quack_agent::state::SettingsStore,
) -> Result<(), String> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Feedback {
        wake_chime: bool,
        thinking_chime: bool,
        conversation_end_chime: bool,
    }

    let path = dir.join("pending-voice-feedback.json");
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    let request: Feedback = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let current = settings.get();
    if !current.wake_chime_explicit
        || current.wake_chime != request.wake_chime
        || current.thinking_chime != request.thinking_chime
        || current.conversation_end_chime != request.conversation_end_chime
    {
        settings.patch(SettingsPatch {
            expected_revision: Some(current.revision),
            wake_chime: Some(request.wake_chime),
            thinking_chime: Some(request.thinking_chime),
            conversation_end_chime: Some(request.conversation_end_chime),
            ..Default::default()
        })?;
    }
    std::fs::remove_file(path).map_err(|e| e.to_string())?;
    log::info!(event = "voice_feedback_applied"; "Applied pending voice feedback preferences");
    Ok(())
}

// Background discovery can change the base list without a reload. Re-enrollment
// can change probe contents without changing the paths. Both invalidate the view.
#[derive(PartialEq)]
struct CatalogInputs {
    generation: u64,
    base: Vec<WakeWordModelInfo>,
    pack: Option<wakeword::WhisperWakePack>,
    phrases: Vec<String>,
}

pub(super) struct WakeCatalog {
    inputs: CatalogInputs,
    models: Vec<WakeWordModelInfo>,
}

impl WakeCatalog {
    fn resolve(
        cache: &Mutex<Option<Self>>,
        generation: &AtomicU64,
        inputs: CatalogInputs,
    ) -> Vec<WakeWordModelInfo> {
        if let Some(catalog) = cache.lock().unwrap().as_ref()
            && catalog.inputs == inputs
        {
            return catalog.models.clone();
        }
        // No locks during probe I/O. Never publish an older generation over a reload.
        let models = crate::wake_models::apply_whisper_wake_overlay(
            &inputs.base,
            inputs.pack.as_ref(),
            &inputs.phrases,
        );
        let mut catalog = cache.lock().unwrap();
        if generation.load(Ordering::Acquire) == inputs.generation {
            log::debug!(
                event = "wake_catalog_refreshed",
                model_count = models.len(),
                generation = inputs.generation;
                "wake catalog updated"
            );
            *catalog = Some(Self {
                inputs,
                models: models.clone(),
            });
        }
        models
    }
}

impl QuackApplianceController {
    /// Cached list of installed primary wake-word models (WhisperWake probes).
    pub fn available_wake_models(&self) -> Vec<WakeWordModelInfo> {
        let generation = self.wake_reload_generation();
        let base = self.wake_models.lock().unwrap().clone();
        let pack = self.whisper_wake_pack.lock().unwrap().clone();
        let phrases = self.runtime.ctx.settings.get().custom_wake_phrases;
        WakeCatalog::resolve(
            &self.wake_catalog,
            &self.wake_reload_generation,
            CatalogInputs { generation, base, pack, phrases },
        )
    }

    /// Monotonic generation bumped on every enrollment save or wake model mutation so
    /// `QuackUiDriver` hot-reloads active slots even when the active wake-word ID list is unchanged.
    pub fn wake_reload_generation(&self) -> u64 {
        self.wake_reload_generation.load(Ordering::Acquire)
    }

    /// Re-scan wake word directories off the UI thread so post-install probes & enrollments appear live.
    pub fn refresh_wake_models(&self) {
        let discovered = crate::wake_models::discover_wake_models_with_config(
            &self.state_dir,
            &self.character_dir,
            &self.configured_wake_model,
            &self.wake_cfg,
        );
        *self.wake_models.lock().unwrap() = discovered;
        *self.whisper_wake_pack.lock().unwrap() =
            wakeword::find_whisper_wake_pack(Some(&self.state_dir), Some(&self.character_dir));
        self.wake_reload_generation.fetch_add(1, Ordering::AcqRel);
        self.mark_ui_dirty();
    }

    /// Attach live VCNL4200 Active Force and 48 kHz ultrasonic sonar hardware handles for `QuackUiDriver`.
    pub fn attach_presence_hardware(
        &self,
        vcnl_active: Arc<AtomicBool>,
        ultrasonic_set: Arc<dyn Fn(bool) + Send + Sync>,
        ultrasonic_obs: Arc<dyn Fn() -> Option<audio::UltrasonicObservation> + Send + Sync>,
        capture_rate: u32,
    ) {
        *self.presence_hardware.lock().unwrap() = Some(PresenceHardware {
            vcnl_active,
            ultrasonic_set,
            ultrasonic_obs,
            capture_rate,
        });
    }

    /// Returns `true` when the live microphone pipeline is muted (`MicMode::Off`).
    pub fn is_mic_muted(&self) -> bool {
        self.wake_mic
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|m| m.mode() == crate::core::MicMode::Off)
    }

    /// Attaches the live on-device wake-word enrollment worker consuming frames from `wake_thread`.
    pub fn attach_wake_enrollment(
        &self,
        mic: Arc<MicControl>,
        frames_rx: std::sync::mpsc::Receiver<audio::CaptureFrame>,
    ) {
        *self.wake_mic.lock().unwrap() = Some(Arc::clone(&mic));
        let wakewords_dir = self.state_dir.join("wakewords");
        let state_dir = self.state_dir.clone();
        let character_dir = self.character_dir.clone();
        let configured_wake_model = self.configured_wake_model.clone();
        let wake_cfg = self.wake_cfg.clone();
        let wake_models = Arc::clone(&self.wake_models);
        let whisper_wake_pack = Arc::clone(&self.whisper_wake_pack);
        let enroll_pack = Arc::clone(&self.whisper_wake_pack);
        let wake_reload_generation = Arc::clone(&self.wake_reload_generation);
        let runtime = Arc::clone(&self.runtime);
        let touch_tx = self.touch_tx.clone();
        let wake_toast = Arc::clone(&self.wake_toast);
        let ui_dirty = self.ui_dirty.clone();
        let enroll_dirty_flag = self.ui_dirty.dirty_flag();
        let on_saved = Arc::new(move |saved_id: String, saved_phrase: String| {
            let discovered = crate::wake_models::discover_wake_models_with_config(
                &state_dir,
                &character_dir,
                &configured_wake_model,
                &wake_cfg,
            );
            let settings = runtime.ctx.settings.get();
            let whisper = whisper_wake_pack.lock().unwrap().clone();
            let mut active = enrollment_active_ids(
                &discovered,
                whisper.as_ref(),
                &settings,
                &wake_cfg,
                &configured_wake_model,
            );
            *wake_models.lock().unwrap() = discovered;
            let max_cap = wake_cfg.max_active.clamp(1, wakeword::MAX_ACTIVE_WAKE_WORDS);
            if active.contains(&saved_id) {
                let _ = touch_tx.send(TouchCommand::Invoke(
                    "wake.set_active",
                    json!({ "ids": active }),
                ));
                *wake_toast.lock().unwrap() = Some((
                    format!("Updated \"{saved_phrase}\""),
                    Instant::now() + Duration::from_secs(4),
                ));
            } else if active.len() < max_cap {
                active.push(saved_id);
                let _ = touch_tx.send(TouchCommand::Invoke(
                    "wake.set_active",
                    json!({ "ids": active }),
                ));
                *wake_toast.lock().unwrap() = Some((
                    format!("Saved \"{saved_phrase}\" & turned on"),
                    Instant::now() + Duration::from_secs(4),
                ));
            } else {
                *wake_toast.lock().unwrap() = Some((
                    format!("Saved \"{saved_phrase}\" — turn one off to activate ({max_cap}/{max_cap})"),
                    Instant::now() + Duration::from_secs(5),
                ));
            }
            wake_reload_generation.fetch_add(1, Ordering::AcqRel);
            ui_dirty.mark();
        });
        let ctrl = Arc::new(WakeEnrollController::spawn_with_pack(
            wakewords_dir,
            enroll_pack,
            mic,
            frames_rx,
            enroll_dirty_flag,
            on_saved,
        ));
        *self.wake_enroll.lock().unwrap() = Some(ctrl);
    }

    pub fn wake_enroll_controller(&self) -> Option<Arc<WakeEnrollController>> {
        self.wake_enroll.lock().unwrap().clone()
    }

    /// Resolve up to `max_active` (1..=4) concurrently active wake words for current settings.
    pub fn active_wake_models(&self) -> Vec<crate::wake_models::WakeWordModelInfo> {
        let models = self.available_wake_models();
        let settings = self.runtime.ctx.settings.get();
        crate::wake_models::resolve_active_wake_models_with_custom(
            &models,
            &settings.custom_wake_phrases,
            &settings.active_wake_words,
            settings.wake_word.as_deref(),
            &self.wake_cfg.active,
            &self.configured_wake_model,
            self.wake_cfg.max_active,
        )
    }

    /// Resolve the primary active wake word model (backward-compatible helper).
    pub fn active_wake_model(&self) -> Option<crate::wake_models::WakeWordModelInfo> {
        self.active_wake_models().into_iter().next()
    }

    pub fn wake_sensitivity_level(&self) -> wakeword::WakeSensitivityLevel {
        let s = self.runtime.ctx.settings.get().wake_sensitivity;
        let raw = if s.trim().is_empty() {
            self.wake_cfg.sensitivity.as_str()
        } else {
            s.as_str()
        };
        wakeword::WakeSensitivityLevel::parse(raw).unwrap_or_default()
    }

    pub(super) fn set_wake_toast(&self, msg: impl Into<String>, secs: u64) {
        *self.wake_toast.lock().unwrap() =
            Some((msg.into(), Instant::now() + Duration::from_secs(secs)));
        self.mark_ui_dirty();
    }

    pub(super) fn active_wake_toast(&self) -> String {
        let mut guard = self.wake_toast.lock().unwrap();
        if let Some((ref msg, until)) = *guard {
            if Instant::now() < until {
                return msg.clone();
            }
            *guard = None;
        }
        String::new()
    }

    /// Toggle one wake word on/off (enforcing `1..=max_active` with calm household toasts).
    pub fn toggle_wake_word(&self, id: &str, enable: bool) {
        let mut active: Vec<String> = self
            .active_wake_models()
            .into_iter()
            .map(|m| m.id)
            .collect();
        let needle = id.trim().to_ascii_lowercase();
        let max_cap = self
            .wake_cfg
            .max_active
            .clamp(1, wakeword::MAX_ACTIVE_WAKE_WORDS);
        if enable {
            if active.iter().any(|x| x == &needle) {
                return;
            }
            if active.len() >= max_cap {
                self.set_wake_toast(
                    format!("Up to {max_cap} wake words can be active at once"),
                    4,
                );
                return;
            }
            active.push(needle);
        } else {
            if active.len() <= 1 && active.iter().any(|x| x == &needle) {
                self.set_wake_toast("Keep at least 1 wake word active", 3);
                return;
            }
            active.retain(|x| x != &needle);
        }
        self.invoke_touch("wake.set_active", json!({ "ids": active }));
    }

    /// Cycle to the next installed wake word model and persist it via `settings.patch`.
    pub fn cycle_wake_word(&self) {
        let models = self.available_wake_models();
        if models.len() < 2 {
            return;
        }
        let current_id = self
            .active_wake_model()
            .map(|m| m.id)
            .unwrap_or_default();
        if let Some(next) = crate::wake_models::next_wake_model(&models, &current_id) {
            self.invoke_touch("wake.set_active", json!({ "ids": [next.id] }));
        }
    }
}

fn enrollment_active_ids(
    discovered: &[crate::wake_models::WakeWordModelInfo],
    whisper: Option<&wakeword::WhisperWakePack>,
    settings: &quack_agent::state::DeviceSettings,
    wake_cfg: &QuackWakeCfg,
    configured_model: &str,
) -> Vec<String> {
    let models = crate::wake_models::apply_whisper_wake_overlay(
        discovered,
        whisper,
        &settings.custom_wake_phrases,
    );
    crate::wake_models::resolve_active_wake_models_with_custom(
        &models,
        &settings.custom_wake_phrases,
        &settings.active_wake_words,
        settings.wake_word.as_deref(),
        &wake_cfg.active,
        configured_model,
        wake_cfg.max_active,
    )
    .into_iter()
    .map(|model| model.id)
    .collect()
}

/// Pluggable backend connecting `quack-agent` `wake.*` tools to `home-companion`.
pub(super) struct QuackWakeBackend {
    pub(super) state_dir: PathBuf,
    pub(super) character_dir: PathBuf,
    pub(super) configured_wake_model: String,
    pub(super) wake_cfg: QuackWakeCfg,
    pub(super) wake_models: Arc<Mutex<Vec<crate::wake_models::WakeWordModelInfo>>>,
    pub(super) wake_reload_generation: Arc<AtomicU64>,
    pub(super) wake_enroll: Arc<Mutex<Option<Arc<WakeEnrollController>>>>,
    pub(super) runtime: Arc<QuackRuntime>,
    pub(super) ui_dirty: UiDirtyWake,
}

impl quack_agent::state::WakeToolBackend for QuackWakeBackend {
    fn list_models(&self, active_ids: &[String]) -> Vec<quack_agent::state::WakeModelSummary> {
        let base = crate::wake_models::discover_wake_models_with_config(
            &self.state_dir,
            &self.character_dir,
            &self.configured_wake_model,
            &self.wake_cfg,
        );
        let settings = self.runtime.ctx.settings.get();
        let whisper =
            wakeword::find_whisper_wake_pack(Some(&self.state_dir), Some(&self.character_dir));
        let discovered = crate::wake_models::apply_whisper_wake_overlay(
            &base,
            whisper.as_ref(),
            &settings.custom_wake_phrases,
        );
        let resolved = crate::wake_models::resolve_active_wake_models_with_custom(
            &discovered,
            &settings.custom_wake_phrases,
            if active_ids.is_empty() {
                settings.active_wake_words.as_slice()
            } else {
                active_ids
            },
            settings.wake_word.as_deref(),
            &self.wake_cfg.active,
            &self.configured_wake_model,
            self.wake_cfg.max_active,
        );
        let active_set: std::collections::HashSet<&str> =
            resolved.iter().map(|m| m.id.as_str()).collect();
        *self.wake_models.lock().unwrap() = base;
        discovered
            .iter()
            .map(|m| m.to_agent_summary(active_set.contains(m.id.as_str())))
            .collect()
    }

    fn enroll_start(
        &self,
        phrase: Option<String>,
        language_hint: Option<String>,
        append_to_id: Option<String>,
    ) -> Result<quack_agent::state::WakeEnrollSnapshot, String> {
        let Some(enroll) = self.wake_enroll.lock().unwrap().clone() else {
            return Err("on-device microphone enrollment is not attached in this mode".into());
        };
        let langs = self.runtime.ctx.locale().spoken_languages;
        if let Some(target_id) = append_to_id.filter(|s| !s.trim().is_empty()) {
            let model = self
                .wake_models
                .lock()
                .unwrap()
                .iter()
                .find(|m| m.id.eq_ignore_ascii_case(&target_id))
                .cloned()
                .ok_or_else(|| format!("wake word '{target_id}' not found"))?;
            enroll.open_add_voice(langs, model.to_wake_meta());
        } else {
            enroll.open(langs, phrase, language_hint);
        }
        std::thread::sleep(Duration::from_millis(30));
        self.ui_dirty.mark();
        Ok(enroll.snapshot().to_agent_snapshot())
    }

    fn enroll_status(&self) -> quack_agent::state::WakeEnrollSnapshot {
        self.wake_enroll
            .lock()
            .unwrap()
            .as_ref()
            .map(|e| e.snapshot().to_agent_snapshot())
            .unwrap_or_default()
    }

    fn enroll_cancel(&self) -> quack_agent::state::WakeEnrollSnapshot {
        if let Some(enroll) = self.wake_enroll.lock().unwrap().as_ref() {
            enroll.cancel();
            std::thread::sleep(Duration::from_millis(30));
            self.ui_dirty.mark();
            return enroll.snapshot().to_agent_snapshot();
        }
        Default::default()
    }

    fn delete_model(&self, id: &str) -> Result<bool, String> {
        let needle = id.trim().to_ascii_lowercase();
        let existing = self
            .wake_models
            .lock()
            .unwrap()
            .iter()
            .find(|m| m.id == needle)
            .cloned();
        let Some(model) = existing else {
            return Ok(false);
        };
        if model.read_only {
            return Err(format!(
                "built-in wake word '{}' cannot be deleted; toggle it off instead",
                model.phrase
            ));
        }
        let removed = wakeword::delete_user_wakeword(&self.state_dir.join("wakewords"), &model.id)?;
        let discovered = crate::wake_models::discover_wake_models_with_config(
            &self.state_dir,
            &self.character_dir,
            &self.configured_wake_model,
            &self.wake_cfg,
        );
        *self.wake_models.lock().unwrap() = discovered;
        // Also prune deleted id from persisted active_wake_words if present.
        let cur = self.runtime.ctx.settings.get();
        if cur.active_wake_words.iter().any(|x| x == &needle) {
            let next: Vec<String> = cur
                .active_wake_words
                .into_iter()
                .filter(|x| x != &needle)
                .collect();
            let _ = self.runtime.ctx.settings.patch(SettingsPatch {
                active_wake_words: Some(next),
                ..Default::default()
            });
        }
        self.wake_reload_generation.fetch_add(1, Ordering::AcqRel);
        self.ui_dirty.mark();
        Ok(removed)
    }

    fn validate_custom_phrases(&self, phrases: &[String]) -> Result<(), String> {
        let cap = self
            .wake_cfg
            .max_active
            .clamp(1, wakeword::MAX_ACTIVE_WAKE_WORDS);
        if phrases.len() > cap {
            return Err(format!(
                "this device allows up to {cap} active wake phrases at once"
            ));
        }
        let Some(pack) =
            wakeword::find_whisper_wake_pack(Some(&self.state_dir), Some(&self.character_dir))
        else {
            return Err("WhisperWake pack is not installed on this device yet".to_string());
        };
        let user_dir = self.state_dir.join("wakewords");
        let mut seen_ids = std::collections::HashSet::new();
        for raw in phrases {
            let canonical = raw.split_whitespace().collect::<Vec<_>>().join(" ");
            let chars = canonical.chars().count();
            if !(2..=48).contains(&chars) {
                return Err(format!(
                    "custom wake phrase '{}' must be 2–48 characters",
                    raw.trim()
                ));
            }
            let id = if canonical.eq_ignore_ascii_case("hey quack") {
                "hey_quack".to_string()
            } else {
                wakeword::custom_phrase_id(&canonical)
            };
            let has_user_probe = user_dir.join(format!("{id}.qwake")).is_file();
            if !has_user_probe && pack.find_probe_for(&id, &canonical).is_none() {
                return Err(format!(
                    "custom phrase '{}' requires a compiled .qwake probe (record it on-device to enroll)",
                    canonical
                ));
            }
            if !seen_ids.insert(id) {
                return Err(format!("duplicate custom wake phrase '{}'", canonical));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_voice_feedback_is_applied_once_and_rejects_unrelated_settings() {
        use quack_agent::state::SettingsStore;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending-voice-feedback.json");
        let settings = SettingsStore::open(dir.path()).unwrap();
        let mut request = json!({
            "wake_chime": true, "thinking_chime": true, "conversation_end_chime": true,
            "muted": false,
        });
        std::fs::write(&path, request.to_string()).unwrap();
        assert!(apply_pending_voice_feedback(dir.path(), &settings).is_err());
        assert!(path.exists());
        assert_eq!(settings.undo_depth(), 0);

        request.as_object_mut().unwrap().remove("muted");
        std::fs::write(&path, request.to_string()).unwrap();
        apply_pending_voice_feedback(dir.path(), &settings).unwrap();
        assert!(!path.exists());
        let store = SettingsStore::open(dir.path()).unwrap();
        let on = store.get();
        assert!(on.wake_chime && on.thinking_chime && on.conversation_end_chime);
        assert_eq!(store.undo_depth(), 1);
        store.undo().unwrap();
        apply_pending_voice_feedback(dir.path(), &store).unwrap();
        assert!(!store.get().conversation_end_chime);
    }

    fn test_probe(id: &str, phrase: &str) -> wakeword::WhisperPhraseProbe {
        wakeword::WhisperPhraseProbe {
            id: id.into(),
            phrase: phrase.into(),
            language_hint: Some("en".into()),
            dims: 16,
            n_bins: 5,
            win_mel_frames: 100,
            threshold: 0.60,
            media_delta: 0.10,
            sens_delta: 0.25,
            bias: -0.25,
            weights: vec![0.1; 16],
        }
    }

    #[test]
    fn wake_catalog_stays_stable_between_refreshes_and_tracks_new_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let mut pack = wakeword::WhisperWakePack {
            dir: dir.path().to_owned(),
            encoder_path: dir.path().join("test.onnx"),
            neg_bank_path: None,
            presets_dir: dir.path().to_owned(),
            adapted_dir: None,
        };
        let cache = Mutex::new(None);
        let generation = AtomicU64::new(0);
        let resolve = |base, pack, phrases| {
            WakeCatalog::resolve(&cache, &generation, CatalogInputs {
                generation: generation.load(Ordering::Acquire),
                base,
                pack: Some(pack),
                phrases,
            })
        };
        let probe = dir.path().join("test_catalog.qwake");
        test_probe("test_catalog", "Test Catalog").save_atomic(&probe).unwrap();
        let first = resolve(vec![], pack.clone(), vec![]);
        assert_eq!(first.len(), 1);
        // A repaint during a pack replacement must not read a half-written preset.
        std::fs::remove_file(&probe).unwrap();
        assert_eq!(resolve(vec![], pack.clone(), vec![]), first);
        generation.fetch_add(1, Ordering::AcqRel);
        assert!(resolve(vec![], pack.clone(), vec![]).is_empty());
        assert_eq!(resolve(first.clone(), pack.clone(), vec![]), first);
        assert!(resolve(vec![], pack.clone(), vec![]).is_empty());
        pack.presets_dir = dir.path().join("second");
        std::fs::create_dir(&pack.presets_dir).unwrap();
        for id in ["alpha", "beta"] {
            test_probe(id, id).save_atomic(&pack.presets_dir.join(format!("{id}.qwake"))).unwrap();
        }
        assert_eq!(resolve(vec![], pack.clone(), vec![])[0].id, "alpha");
        assert_eq!(resolve(vec![], pack, vec!["beta".into()])[0].id, "beta");
    }

    #[test]
    fn enrollment_keeps_selected_whisper_custom_and_recorded_phrases() {
        let dir = tempfile::tempdir().unwrap();
        let presets_dir = dir.path().join("presets");
        std::fs::create_dir(&presets_dir).unwrap();
        let whispered = "Hello Computer";
        let whisper_id = wakeword::custom_phrase_id(whispered);
        let probe = test_probe(&whisper_id, whispered);
        probe
            .save_atomic(&presets_dir.join(format!("{whisper_id}.qwake")))
            .unwrap();
        let whisper = wakeword::WhisperWakePack {
            dir: dir.path().to_owned(),
            encoder_path: dir.path().join("tiny-encoder.int8.onnx"),
            neg_bank_path: Some(dir.path().join("neg_bank.qnb1")),
            presets_dir,
            adapted_dir: None,
        };
        let saved = crate::wake_models::WakeWordModelInfo {
            id: "recorded".into(),
            phrase: "Recorded Phrase".into(),
            manifest_path: whisper.encoder_path.clone(),
            engine: wakeword::WakeEngineKind::WhisperWake,
            cluster_paths: vec![dir.path().join("recorded.qwake")],
            language_hint: None,
            user_recorded: true,
            voice_clusters: 1,
            read_only: false,
            cutoff_override: None,
        };
        let settings = quack_agent::state::DeviceSettings {
            custom_wake_phrases: vec![whispered.into()],
            active_wake_words: vec![whisper_id, saved.id.clone()],
            ..Default::default()
        };
        let ids = enrollment_active_ids(
            &[saved],
            Some(&whisper),
            &settings,
            &QuackWakeCfg::default(),
            "",
        );
        assert_eq!(ids, settings.active_wake_words);
    }
}
