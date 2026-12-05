// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Ambient sleep soundscapes and calm zero-speech sleep-timer state controller.
//!
//! Enforces two bedroom-trust invariants cleanly decoupled from `crates/audio`:
//! 1. **Continuous by default:** *"Play rain sounds"* plays indefinitely unless the household
//!    explicitly specifies a duration (`sleep_mins`) — zero surprise 1-hour cutoffs.
//! 2. **Strict zero-speech exit + 30 s log fade:** When a sleep timer reaches `<= 30 s`,
//!    `AmbientController` triggers a smooth logarithmic `-60 dB` fade, then stops playback
//!    silently without chimes or spoken goodbye/error messages.

use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

/// Built-in ambient soundscape catalog metadata mirrored from `audio::AmbientKind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmbientPreset {
    pub id: String,
    pub label: String,
}

impl AmbientPreset {
    pub fn catalog() -> Vec<Self> {
        vec![
            Self {
                id: "rain".into(),
                label: "Rain".into(),
            },
            Self {
                id: "white_noise".into(),
                label: "White Noise".into(),
            },
            Self {
                id: "pink_noise".into(),
                label: "Pink Noise".into(),
            },
            Self {
                id: "brown_noise".into(),
                label: "Brown Noise".into(),
            },
            Self {
                id: "ocean".into(),
                label: "Ocean Waves".into(),
            },
            Self {
                id: "fan".into(),
                label: "Fan".into(),
            },
            Self {
                id: "fireplace".into(),
                label: "Fireplace".into(),
            },
        ]
    }
}

/// Resolve an EN/HE/RU query into a canonical ambient preset ID + human label.
pub fn match_ambient_preset(query: &str) -> Option<AmbientPreset> {
    let lower = query.trim().to_lowercase();
    if lower.is_empty() {
        return None;
    }
    let id = if let Some(exact) = AmbientPreset::catalog()
        .into_iter()
        .find(|p| p.id == lower || p.label.eq_ignore_ascii_case(&lower))
    {
        return Some(exact);
    } else if lower.contains("pink") || lower.contains("ורוד") || lower.contains("розов") {
        "pink_noise"
    } else if lower.contains("brown")
        || lower.contains("brownian")
        || lower.contains("red noise")
        || lower.contains("חום")
        || lower.contains("коричнев")
    {
        "brown_noise"
    } else if lower.contains("white") || lower.contains("לבן") || lower.contains("бел") {
        "white_noise"
    } else if lower.contains("rain")
        || lower.contains("thunder")
        || lower.contains("storm")
        || lower.contains("גשם")
        || lower.contains("רעם")
        || lower.contains("дожд")
        || lower.contains("гром")
        || lower.contains("ливень")
    {
        "rain"
    } else if lower.contains("ocean")
        || lower.contains("wave")
        || lower.contains("surf")
        || lower.contains("sea")
        || lower.contains("אוקיינוס")
        || lower.contains("גלים")
        || lower.contains("ים")
        || lower.contains("океан")
        || lower.contains("волн")
        || lower.contains("мор")
    {
        "ocean"
    } else if lower.contains("fan")
        || lower.contains("מאוורר")
        || lower.contains("вентилятор")
    {
        "fan"
    } else if lower.contains("fireplace")
        || lower.contains("campfire")
        || lower.contains("hearth")
        || lower.contains("fire")
        || lower.contains("אח")
        || lower.contains("מדור")
        || lower.contains("камин")
        || lower.contains("кост")
        || lower.contains("огон")
    {
        "fireplace"
    } else if lower.contains("noise")
        || lower.contains("ambient")
        || lower.contains("sleep sound")
        || lower.contains("רעש")
        || lower.contains("шум")
    {
        "brown_noise"
    } else {
        return None;
    };
    AmbientPreset::catalog().into_iter().find(|p| p.id == id)
}

/// Deterministic Night Mode fail-closed ambient fallback (zero speech/cloud failure buzz).
pub fn night_fallback_preset() -> AmbientPreset {
    AmbientPreset {
        id: "brown_noise".into(),
        label: "Brown Noise".into(),
    }
}

/// Which long-running media source owns an active sleep timer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SleepTarget {
    Ambient,
    Music,
}

/// Action emitted by [`AmbientController::tick_sleep_timer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SleepTimerAction {
    None,
    /// `<= 30 s` remain: start 30-second logarithmic `-60 dB` fade-out on `target` (`source_id`).
    BeginLogFade30s {
        target: SleepTarget,
        source_id: Option<u64>,
        remaining_ms: u64,
    },
    /// Timer expired: stop playback with **strict zero-speech, zero-chime silence**.
    SilentStop {
        target: SleepTarget,
        source_id: Option<u64>,
        sleep_screen: bool,
    },
}

/// Snapshot of active ambient soundscape & sleep-timer state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AmbientSessionState {
    pub active: bool,
    pub preset_id: Option<String>,
    pub label: Option<String>,
    pub source_id: Option<u64>,
    pub continuous: bool,
    pub sleep_target: Option<SleepTarget>,
    pub sleep_end_ms: Option<u64>,
    pub fade_started: bool,
}

/// Bridge trait implemented by `crates/quack` to start/fade/stop gapless `MixBus` loops.
pub trait AmbientPlaybackBackend: Send + Sync {
    fn start_ambient(&self, preset_id: &str) -> Result<u64, String>;
    fn stop_ambient(&self, source_id: Option<u64>);
    fn fade_out_ambient(&self, source_id: Option<u64>, duration: Duration);
}

#[derive(Default)]
struct Inner {
    state: AmbientSessionState,
    /// Optional Sound Pack presentation ID that owns this layered ambient bed (`sounds.play(ambient_bed=...)`).
    /// `None` means the ambient stream was started independently by the user (`sounds.ambient`).
    owner_presentation_id: Option<u64>,
    #[cfg_attr(not(test), allow(dead_code))]
    suppress_tts_on_stop: bool,
}

/// Thread-safe coordinator for endless ambient soundscapes and zero-speech sleep timers.
pub struct AmbientController {
    inner: Mutex<Inner>,
    backend: RwLock<Option<Arc<dyn AmbientPlaybackBackend>>>,
}

impl Default for AmbientController {
    fn default() -> Self {
        Self::new()
    }
}

impl AmbientController {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            backend: RwLock::new(None),
        }
    }

    pub fn attach_backend(&self, backend: Arc<dyn AmbientPlaybackBackend>) {
        *self.backend.write().unwrap() = Some(backend);
    }

    pub fn state(&self) -> AmbientSessionState {
        self.inner.lock().unwrap().state.clone()
    }

    /// Start (or switch) an ambient soundscape. When `sleep_mins` is `None`, plays
    /// continuously (`continuous = true`, `sleep_end_ms = None`, never a 1 h default cutoff).
    /// When `night_mode` is `true` and the requested preset is unknown, fails closed to calm local
    /// Brown Noise rather than speaking an error in a quiet bedroom.
    pub fn start(
        &self,
        query: &str,
        sleep_mins: Option<u32>,
        night_mode: bool,
        now_ms: u64,
    ) -> Result<AmbientSessionState, String> {
        self.start_owned(query, sleep_mins, night_mode, now_ms, None)
    }

    /// Start an ambient soundscape optionally owned by a specific Sound Pack `presentation_id`
    /// so teardown (`stop_if_owner`) stops ONLY this bed and never clobbers a newer or user-owned stream.
    pub fn start_owned(
        &self,
        query: &str,
        sleep_mins: Option<u32>,
        night_mode: bool,
        now_ms: u64,
        owner_presentation_id: Option<u64>,
    ) -> Result<AmbientSessionState, String> {
        self.start_owned_if(query, sleep_mins, night_mode, now_ms, owner_presentation_id, || true)
            .map(|opt| opt.expect("unconditional start_owned always starts"))
    }

    /// Atomically check `allow_start()`, replace any prior ambient source, start the new source,
    /// and record `owner_presentation_id` under `self.inner` so a cancelled presentation NEVER
    /// silences an independent user ambient stream and concurrent starts NEVER orphan a source.
    pub fn start_owned_if(
        &self,
        query: &str,
        sleep_mins: Option<u32>,
        night_mode: bool,
        now_ms: u64,
        owner_presentation_id: Option<u64>,
        allow_start: impl FnOnce() -> bool,
    ) -> Result<Option<AmbientSessionState>, String> {
        let preset = match match_ambient_preset(query) {
            Some(p) => p,
            None if night_mode => night_fallback_preset(),
            None => {
                return Err(format!(
                    "unknown ambient sound '{}'; try rain, white_noise, pink_noise, brown_noise, ocean, fan, or fireplace",
                    query.trim()
                ));
            }
        };

        let clamped_mins = sleep_mins.map(|m| m.clamp(1, 720) as u64);
        let sleep_end_ms = clamped_mins.map(|m| now_ms.saturating_add(m * 60_000));

        let mut guard = self.inner.lock().unwrap();
        if !allow_start() {
            return Ok(None);
        }
        let prev_source = guard.state.source_id;
        let backend_guard = self.backend.read().unwrap();
        if let Some(be) = backend_guard.as_ref() {
            if prev_source.is_some() {
                be.stop_ambient(prev_source);
            }
        }
        let source_id = if let Some(be) = backend_guard.as_ref() {
            Some(be.start_ambient(&preset.id)?)
        } else {
            None
        };
        drop(backend_guard);

        guard.state = AmbientSessionState {
            active: true,
            preset_id: Some(preset.id),
            label: Some(preset.label),
            source_id,
            continuous: sleep_end_ms.is_none(),
            sleep_target: sleep_end_ms.map(|_| SleepTarget::Ambient),
            sleep_end_ms,
            fade_started: false,
        };
        guard.owner_presentation_id = owner_presentation_id;
        guard.suppress_tts_on_stop = sleep_end_ms.is_some();
        Ok(Some(guard.state.clone()))
    }

    /// Attach, update, or clear a sleep timer on active ambient or music playback.
    pub fn set_sleep_timer(
        &self,
        target: SleepTarget,
        sleep_mins: Option<u32>,
        now_ms: u64,
    ) -> AmbientSessionState {
        let clamped_mins = sleep_mins.map(|m| m.clamp(1, 720) as u64);
        let sleep_end_ms = clamped_mins.map(|m| now_ms.saturating_add(m * 60_000));

        let mut guard = self.inner.lock().unwrap();
        guard.state.sleep_target = sleep_end_ms.map(|_| target);
        guard.state.sleep_end_ms = sleep_end_ms;
        guard.state.fade_started = false;
        if guard.state.active {
            guard.state.continuous = sleep_end_ms.is_none();
        }
        guard.suppress_tts_on_stop = sleep_end_ms.is_some();
        guard.state.clone()
    }

    /// Stop active ambient playback and clear any pending sleep timer. Returns `true` if active.
    pub fn stop(&self) -> bool {
        let prev = {
            let mut guard = self.inner.lock().unwrap();
            let was = guard.state.active || guard.state.sleep_end_ms.is_some();
            let src = guard.state.source_id;
            guard.state = AmbientSessionState::default();
            guard.owner_presentation_id = None;
            guard.suppress_tts_on_stop = false;
            was.then_some(src)
        };
        let Some(src) = prev else {
            return false;
        };
        if let Some(be) = self.backend.read().unwrap().as_ref() {
            be.stop_ambient(src);
        }
        true
    }

    /// Stop active ambient playback ONLY if it is owned by `presentation_id`.
    /// Prevents late/superseded Sound Pack presentations from killing a newer or user-owned stream.
    pub fn stop_if_owner(&self, presentation_id: u64) -> bool {
        let prev = {
            let mut guard = self.inner.lock().unwrap();
            if guard.owner_presentation_id != Some(presentation_id) {
                return false;
            }
            let was = guard.state.active || guard.state.sleep_end_ms.is_some();
            let src = guard.state.source_id;
            guard.state = AmbientSessionState::default();
            guard.owner_presentation_id = None;
            guard.suppress_tts_on_stop = false;
            was.then_some(src)
        };
        let Some(src) = prev else {
            return false;
        };
        if let Some(be) = self.backend.read().unwrap().as_ref() {
            be.stop_ambient(src);
        }
        true
    }

    /// Poll sleep-timer progression (`now_ms` monotonic or unix millis). Emits
    /// [`SleepTimerAction::BeginLogFade30s`] at `<= 30_000 ms` remaining, and
    /// [`SleepTimerAction::SilentStop`] at expiry with strict 0-speech / 0-chime semantics.
    pub fn tick_sleep_timer(&self, now_ms: u64) -> SleepTimerAction {
        let mut fade_to_trigger: Option<(SleepTarget, Option<u64>, u64)> = None;
        let mut stop_to_trigger: Option<(SleepTarget, Option<u64>)> = None;

        {
            let mut guard = self.inner.lock().unwrap();
            let Some(end_ms) = guard.state.sleep_end_ms else {
                return SleepTimerAction::None;
            };
            let target = guard.state.sleep_target.unwrap_or(SleepTarget::Ambient);
            let source_id = guard.state.source_id;

            if now_ms >= end_ms {
                guard.state.sleep_end_ms = None;
                guard.state.sleep_target = None;
                guard.state.fade_started = false;
                if target == SleepTarget::Ambient {
                    guard.state.active = false;
                    guard.state.preset_id = None;
                    guard.state.label = None;
                    guard.state.source_id = None;
                    guard.state.continuous = false;
                }
                guard.suppress_tts_on_stop = true;
                stop_to_trigger = Some((target, source_id));
            } else {
                let remaining = end_ms - now_ms;
                if remaining <= 30_000 && !guard.state.fade_started {
                    guard.state.fade_started = true;
                    fade_to_trigger = Some((target, source_id, remaining));
                }
            }
        }

        if let Some((target, source_id)) = stop_to_trigger {
            if target == SleepTarget::Ambient
                && let Some(be) = self.backend.read().unwrap().as_ref()
            {
                be.stop_ambient(source_id);
            }
            return SleepTimerAction::SilentStop {
                target,
                source_id,
                sleep_screen: true,
            };
        }
        if let Some((target, source_id, remaining_ms)) = fade_to_trigger {
            if target == SleepTarget::Ambient
                && let Some(be) = self.backend.read().unwrap().as_ref()
            {
                be.fade_out_ambient(source_id, Duration::from_secs(30));
            }
            return SleepTimerAction::BeginLogFade30s {
                target,
                source_id,
                remaining_ms,
            };
        }
        SleepTimerAction::None
    }

    /// Compact remaining sleep-timer badge (`"Sleep 30m"`, `"Sleep <1m"`, or `""`).
    pub fn remaining_label(&self, now_ms: u64) -> String {
        let guard = self.inner.lock().unwrap();
        let Some(end_ms) = guard.state.sleep_end_ms else {
            return String::new();
        };
        if now_ms >= end_ms {
            return String::new();
        }
        let secs = (end_ms - now_ms).div_ceil(1000);
        if secs < 60 {
            "Sleep <1m".into()
        } else {
            format!("Sleep {}m", secs.div_ceil(60))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    struct MockAmbientBackend {
        next_id: AtomicU64,
        faded: AtomicBool,
        stopped: AtomicBool,
    }

    impl Default for MockAmbientBackend {
        fn default() -> Self {
            Self {
                next_id: AtomicU64::new(10),
                faded: AtomicBool::new(false),
                stopped: AtomicBool::new(false),
            }
        }
    }

    impl AmbientPlaybackBackend for MockAmbientBackend {
        fn start_ambient(&self, _preset_id: &str) -> Result<u64, String> {
            Ok(self.next_id.fetch_add(1, Ordering::Relaxed))
        }

        fn stop_ambient(&self, _source_id: Option<u64>) {
            self.stopped.store(true, Ordering::Release);
        }

        fn fade_out_ambient(&self, _source_id: Option<u64>, _duration: Duration) {
            self.faded.store(true, Ordering::Release);
        }
    }

    #[test]
    fn continuous_by_default_has_no_1h_cutoff_and_sleep_timer_fades_silently() {
        let ctrl = AmbientController::new();
        let be = Arc::new(MockAmbientBackend::default());
        ctrl.attach_backend(be.clone());

        // 1. Omitting `sleep_mins` starts continuous playback with NO 1-hour cutoff.
        let st = ctrl.start("rain", None, false, 1_000_000).unwrap();
        assert!(st.active);
        assert!(st.continuous);
        assert_eq!(st.sleep_end_ms, None);
        assert_eq!(ctrl.tick_sleep_timer(1_000_000 + 3_600_000 * 8), SleepTimerAction::None);
        assert!(ctrl.state().active, "continuous rain must still run after 8 hours");

        // 2. Setting a 45-minute sleep timer runs cleanly until T - 30 s, then triggers a 30 s
        //    logarithmic fade and ends with SilentStop (zero speech, zero chime).
        let st2 = ctrl.start("brown noise", Some(45), false, 10_000).unwrap();
        assert!(!st2.continuous);
        assert_eq!(st2.sleep_end_ms, Some(10_000 + 45 * 60_000));
        assert_eq!(ctrl.remaining_label(10_000), "Sleep 45m");

        // At 44:00 elapsed (60 s remaining) -> no fade yet.
        assert_eq!(ctrl.tick_sleep_timer(10_000 + 44 * 60_000), SleepTimerAction::None);
        assert!(!be.faded.load(Ordering::Acquire));

        // At 44:35 elapsed (25 s remaining) -> BeginLogFade30s once.
        assert_eq!(
            ctrl.tick_sleep_timer(10_000 + 44 * 60_000 + 35_000),
            SleepTimerAction::BeginLogFade30s {
                target: SleepTarget::Ambient,
                source_id: st2.source_id,
                remaining_ms: 25_000,
            }
        );
        assert!(be.faded.load(Ordering::Acquire));
        assert_eq!(
            ctrl.tick_sleep_timer(10_000 + 44 * 60_000 + 40_000),
            SleepTimerAction::None,
            "fade trigger must fire once per sleep timer"
        );

        // At 45:00 elapsed -> SilentStop with sleep_screen: true and active == false.
        assert_eq!(
            ctrl.tick_sleep_timer(10_000 + 45 * 60_000),
            SleepTimerAction::SilentStop {
                target: SleepTarget::Ambient,
                source_id: st2.source_id,
                sleep_screen: true,
            }
        );
        assert!(be.stopped.load(Ordering::Acquire));
        assert!(!ctrl.state().active);
        assert_eq!(ctrl.remaining_label(10_000 + 46 * 60_000), "");
    }

    #[test]
    fn night_mode_unknown_ambient_fails_closed_to_calm_brown_noise() {
        let ctrl = AmbientController::new();
        assert!(ctrl.start("weird nonexistent galaxy hum", None, false, 0).is_err());
        let st = ctrl
            .start("weird nonexistent galaxy hum", None, true, 0)
            .unwrap();
        assert_eq!(st.preset_id.as_deref(), Some("brown_noise"));
    }
}
