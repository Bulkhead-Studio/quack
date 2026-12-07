// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Wake-word model management, enrollment wiring, and `WakeToolBackend` adapter.

use super::*;

impl QuackApplianceController {
    /// Cached list of installed wake-word models (WhisperWake + ZIPA open-vocab + mWW v2 + Rustpotter).
    pub fn available_wake_models(&self) -> Vec<crate::wake_models::WakeWordModelInfo> {
        let base = self.wake_models.lock().unwrap().clone();
        let whisper = self.whisper_wake_pack.lock().unwrap().clone();
        let zipa = self.zipa_model_path.lock().unwrap().clone();
        let settings = self.runtime.ctx.settings.get();
        crate::wake_models::apply_neural_wake_overlays(
            &base,
            whisper.as_ref(),
            zipa.as_deref(),
            &settings.custom_wake_phrases,
        )
    }

    /// Monotonic generation bumped on every enrollment save or wake model mutation so
    /// `QuackUiDriver` hot-reloads active slots even when the active wake-word ID list is unchanged.
    pub fn wake_reload_generation(&self) -> u64 {
        self.wake_reload_generation.load(Ordering::Acquire)
    }

    /// Re-scan wake word directories off the UI thread so post-install drop-ins & recordings appear live.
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
        *self.zipa_model_path.lock().unwrap() =
            wakeword::find_zipa_model(Some(&self.state_dir), Some(&self.character_dir));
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
        let zipa_model_path = Arc::clone(&self.zipa_model_path);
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
            let zipa = zipa_model_path.lock().unwrap().clone();
            let mut active = enrollment_active_ids(
                &discovered, whisper.as_ref(), zipa.as_deref(), &settings,
                &wake_cfg, &configured_wake_model,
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
        let ctrl = Arc::new(WakeEnrollController::spawn(
            wakewords_dir,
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
    zipa: Option<&Path>,
    settings: &quack_agent::state::DeviceSettings,
    wake_cfg: &QuackWakeCfg,
    configured_model: &str,
) -> Vec<String> {
    let models = crate::wake_models::apply_neural_wake_overlays(
        discovered, whisper, zipa, &settings.custom_wake_phrases,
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
        let zipa = wakeword::find_zipa_model(Some(&self.state_dir), Some(&self.character_dir));
        let discovered = crate::wake_models::apply_neural_wake_overlays(
            &base,
            whisper.as_ref(),
            zipa.as_deref(),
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
        let whisper =
            wakeword::find_whisper_wake_pack(Some(&self.state_dir), Some(&self.character_dir));
        let has_zipa =
            wakeword::find_zipa_model(Some(&self.state_dir), Some(&self.character_dir)).is_some();
        if !has_zipa && whisper.is_none() {
            return Err(
                "neural wake pack (WhisperWake / ZIPA) is not installed on this device yet"
                    .to_string(),
            );
        }
        let mut seen_ids = std::collections::HashSet::new();
        for raw in phrases {
            let compiled = wakeword::compile_phrase(raw)?;
            if !has_zipa
                && whisper
                    .as_ref()
                    .is_none_or(|p| p.find_probe_for(&compiled.id, &compiled.phrase).is_none())
            {
                return Err(format!(
                    "custom phrase '{}' requires ZIPA or a compiled .qwake probe",
                    compiled.phrase
                ));
            }
            if !seen_ids.insert(compiled.id.clone()) {
                return Err(format!(
                    "duplicate custom wake phrase '{}'",
                    compiled.phrase
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enrollment_keeps_selected_whisper_and_open_vocab_custom_phrases() {
        let dir = tempfile::tempdir().unwrap();
        let presets_dir = dir.path().join("presets");
        std::fs::create_dir(&presets_dir).unwrap();
        let whispered = "Hello Computer";
        let open_vocab = "Okay Quack";
        let whisper_id = wakeword::custom_phrase_id(whispered);
        let open_vocab_id = wakeword::custom_phrase_id(open_vocab);
        std::fs::write(presets_dir.join(format!("{whisper_id}.qwake")), b"probe").unwrap();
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
            manifest_path: dir.path().join("recorded.rpw"),
            engine: wakeword::WakeEngineKind::Rustpotter,
            cluster_paths: Vec::new(),
            language_hint: None,
            user_recorded: true,
            voice_clusters: 1,
            read_only: false,
            cutoff_override: None,
        };
        let settings = quack_agent::state::DeviceSettings {
            custom_wake_phrases: vec![whispered.into(), open_vocab.into()],
            active_wake_words: vec![whisper_id, open_vocab_id, saved.id.clone()],
            ..Default::default()
        };
        let ids = enrollment_active_ids(
            &[saved], Some(&whisper), Some(&dir.path().join("zipa.onnx")),
            &settings, &QuackWakeCfg::default(), "",
        );
        assert_eq!(ids, settings.active_wake_words);
    }
}
