// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! The wake word thread: consumes the capture frames. In `Wake` mode it runs the detector(s)
//! and reports detections; in `Stream` mode it bypasses the detector and forwards the frames
//! to the core; in `Enroll` mode it forwards frames non-blockingly to the on-device enrollment
//! worker; in `Off` mode it drops them.

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use audio::CaptureFrame;

use crate::core::{CoreEvent, MicControl, MicMode};

/// Frames of audio from before a detection sent with the utterance (8 x 20 ms).
const PRE_ROLL_FRAMES: usize = 8;

/// Legacy single-detector wake thread (preserved for stock Alfred mode & legacy integration tests).
pub fn spawn(
    frames: Receiver<CaptureFrame>,
    mut detector: Option<wakeword::Detector>,
    mut stop_detectors: Vec<wakeword::Detector>,
    mic: Arc<MicControl>,
    core: Sender<CoreEvent>,
    stats: Arc<Mutex<Option<wakeword::Stats>>>,
) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("wakeword".into())
        .spawn(move || {
            let mut last_stats = Instant::now();
            let mut stop_was_on = false;
            let mut last_sensitivity: Option<crate::settings::WakeSensitivity> = None;
            // The last frames heard by the detector: sent after a detection, so the phrase keeps
            // a first word said without a pause (the detector fires a little after "Alfred").
            let mut recent: VecDeque<CaptureFrame> = VecDeque::with_capacity(PRE_ROLL_FRAMES + 1);
            // Ends when the audio subsystem stops (its sender is dropped).
            while let Ok(frame) = frames.recv() {
                // Live microWakeWord model hot-swap from Settings / voice / MCP (zero restart).
                if let Some((manifest_path, dc)) = mic.take_wake_model() {
                    match wakeword::Model::load(&manifest_path)
                        .map_err(|e| e.to_string())
                        .and_then(|m| {
                            wakeword::Detector::new(&m, &dc)
                                .map(|d| (m, d))
                                .map_err(|e| e.to_string())
                        }) {
                        Ok((m, mut new_det)) => {
                            if let Some(s) = last_sensitivity {
                                let cutoff = s.cutoff(new_det.base_cutoff());
                                new_det.set_cutoff(cutoff);
                            }
                            log::info!(
                                event = "wake_model_switched",
                                name = m.name.as_str(),
                                phrase = m.phrase();
                                "wake word hot-swapped to {} \"{}\"",
                                m.name,
                                m.phrase()
                            );
                            detector = Some(new_det);
                            recent.clear();
                        }
                        Err(e) => {
                            log::warn!(
                                event = "wake_model_switch_error";
                                "wake word hot-swap {} failed: {e}",
                                manifest_path.display()
                            );
                        }
                    }
                }
                if mic.take_reset() {
                    if let Some(d) = &mut detector {
                        d.reset();
                    }
                }
                // Settings → the wake word's sensitivity: a step around the detector's own cutoff.
                if let Some(s) = mic.take_wake_sensitivity() {
                    last_sensitivity = Some(s);
                    if let Some(d) = &mut detector {
                        let (was, cutoff) = (d.cutoff(), s.cutoff(d.base_cutoff()));
                        d.set_cutoff(cutoff);
                        log::info!(
                            event = "wake_sensitivity", sensitivity = s.key(), cutoff = cutoff as f64;
                            "wake word {}: {} sensitivity, cutoff {was:.2} -> {cutoff:.2}", d.name(), s.key()
                        );
                    }
                }
                // The stop words: only while the core asks for them, from a clean state each time;
                // any of them stops.
                let stop_on = mic.stop_listening() && mic.mode() == MicMode::Wake;
                let mut gone = false;
                if stop_on {
                    for s in &mut stop_detectors {
                        if !stop_was_on {
                            s.reset();
                        }
                        match s.feed(&frame.samples) {
                            Ok(Some(det)) => {
                                if core.send(CoreEvent::StopWord(det)).is_err() {
                                    gone = true;
                                }
                            }
                            Ok(None) => {}
                            Err(e) => log::warn!("stop word: {e}"),
                        }
                    }
                }
                if gone {
                    break;
                }
                stop_was_on = stop_on;
                match mic.mode() {
                    MicMode::Wake => {
                        let Some(d) = &mut detector else { continue };
                        let result = d.feed(&frame.samples);
                        recent.push_back(frame);
                        if recent.len() > PRE_ROLL_FRAMES {
                            recent.pop_front();
                        }
                        match result {
                            Ok(Some(det)) => {
                                mic.set(MicMode::Stream);
                                if core.send(CoreEvent::WakeWord(det)).is_err() {
                                    break;
                                }
                                let mut gone = false;
                                for f in recent.drain(..) {
                                    if core.send(CoreEvent::MicFrame { frame: f, wake_preroll: true }).is_err() {
                                        gone = true;
                                        break;
                                    }
                                }
                                if gone {
                                    break;
                                }
                            }
                            Ok(None) => {}
                            Err(e) => log::warn!("wake word: {e}"),
                        }
                    }
                    MicMode::Stream => {
                        recent.clear();
                        if core.send(CoreEvent::MicFrame { frame, wake_preroll: false }).is_err() {
                            break;
                        }
                    }
                    MicMode::Enroll | MicMode::Off => recent.clear(),
                }
                if last_stats.elapsed() >= Duration::from_secs(1) {
                    last_stats = Instant::now();
                    if let (Some(d), Ok(mut s)) = (&detector, stats.lock()) {
                        *s = Some(d.stats());
                    }
                }
            }
            if let (Some(d), Ok(mut s)) = (&detector, stats.lock()) {
                *s = Some(d.stats());
            }
            log::debug!("wake word thread stopped");
        })
}

/// Pluggable multi-slot wake thread: runs up to 4 concurrent `microWakeWord v2`
/// and/or `Rustpotter` wake words via [`wakeword::WakeManager`], runs a multi-engine
/// stop-word [`wakeword::WakeManager`] (`microWakeWord v2` + `Rustpotter`) only while
/// timer or alarm ringing, supports zero-restart atomic slot swaps, and routes
/// `MicMode::Enroll` frames non-blockingly to the on-device enrollment worker.
#[allow(clippy::too_many_arguments)]
pub fn spawn_manager(
    frames: Receiver<CaptureFrame>,
    mut manager: Option<wakeword::WakeManager>,
    mut stop_manager: Option<wakeword::WakeManager>,
    refractory: Duration,
    mic: Arc<MicControl>,
    core: Sender<CoreEvent>,
    enroll_tx: Option<SyncSender<CaptureFrame>>,
    stats: Arc<Mutex<Option<wakeword::Stats>>>,
) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("wakeword".into())
        .spawn(move || {
            let mut last_stats = Instant::now();
            let mut stop_was_on = false;
            let mut pre_roll_limit = manager
                .as_ref()
                .map_or(PRE_ROLL_FRAMES, wakeword::WakeManager::recommended_pre_roll_frames);
            let mut recent: VecDeque<CaptureFrame> = VecDeque::with_capacity(24);

            while let Ok(frame) = frames.recv() {
                // Zero-restart atomic multi-slot hot-swap (1..=4 microWakeWord + Rustpotter slots).
                if let Some((slots, sens)) = mic.take_wake_slots() {
                    let mut adjusted = slots;
                    for s in &mut adjusted {
                        s.sensitivity = sens;
                    }
                    match wakeword::WakeManager::from_slots(&adjusted, refractory) {
                        Ok(new_mgr) => {
                            let ids: Vec<String> = new_mgr
                                .active_metas()
                                .into_iter()
                                .map(|m| m.id.clone())
                                .collect();
                            pre_roll_limit = new_mgr.recommended_pre_roll_frames();
                            log::info!(
                                event = "wake_slots_switched",
                                count = ids.len() as u64,
                                sensitivity = sens.as_str();
                                "wake word slots hot-swapped to [{}] (sensitivity={}, pre_roll={} frames)",
                                ids.join(", "),
                                sens.as_str(),
                                pre_roll_limit
                            );
                            manager = Some(new_mgr);
                            recent.clear();
                        }
                        Err(e) => {
                            log::warn!(
                                event = "wake_slots_switch_error";
                                "wake word multi-slot hot-swap failed: {e}"
                            );
                        }
                    }
                }
                // Legacy single-slot swap path (kept compatible if triggered).
                if let Some((manifest_path, dc)) = mic.take_wake_model() {
                    if let Some(meta) = wakeword::inspect_mww_manifest(&manifest_path, true)
                        .or_else(|| wakeword::inspect_rustpotter_entry(&manifest_path, true, false))
                    {
                        let spec = wakeword::WakeSlotSpec {
                            meta,
                            detector_cfg: dc,
                            sensitivity: wakeword::WakeSensitivityLevel::Normal,
                        };
                        match wakeword::WakeManager::from_slots(&[spec], refractory) {
                            Ok(new_mgr) => {
                                pre_roll_limit = new_mgr.recommended_pre_roll_frames();
                                manager = Some(new_mgr);
                                recent.clear();
                            }
                            Err(e) => log::warn!("single wake swap failed: {e}"),
                        }
                    }
                }
                if mic.take_reset() {
                    if let Some(m) = &mut manager {
                        m.reset();
                    }
                }
                if let Some(level) = mic.take_wake_sensitivity_level() {
                    if let Some(m) = &mut manager {
                        m.set_sensitivity(level);
                        log::info!(
                            event = "wake_sensitivity",
                            sensitivity = level.as_str();
                            "wake manager sensitivity set to {}",
                            level.as_str()
                        );
                    }
                }
                if let Some(s) = mic.take_wake_sensitivity() {
                    let level = match s {
                        crate::settings::WakeSensitivity::Less => wakeword::WakeSensitivityLevel::Less,
                        crate::settings::WakeSensitivity::Normal => wakeword::WakeSensitivityLevel::Normal,
                        crate::settings::WakeSensitivity::More => wakeword::WakeSensitivityLevel::More,
                    };
                    if let Some(m) = &mut manager {
                        m.set_sensitivity(level);
                    }
                }

                // Local stop words (microWakeWord v2 + Rustpotter) only while ringing.
                let stop_on = mic.stop_listening() && mic.mode() == MicMode::Wake;
                let mut gone = false;
                let mut stop_fired = false;
                if stop_on {
                    if let Some(sm) = &mut stop_manager {
                        if !stop_was_on {
                            sm.reset();
                        }
                        match sm.feed(&frame.samples) {
                            Ok(Some(det)) => {
                                stop_fired = true;
                                let legacy = wakeword::Detection {
                                    name: det.id,
                                    probability: det.score,
                                    at: det.at,
                                    at_samples: det.at_samples,
                                };
                                if core.send(CoreEvent::StopWord(legacy)).is_err() {
                                    gone = true;
                                }
                            }
                            Ok(None) => {}
                            Err(e) => log::warn!("stop word manager: {e}"),
                        }
                    }
                }
                if gone {
                    break;
                }
                stop_was_on = stop_on;

                if stop_fired {
                    if let Some(m) = &mut manager {
                        m.reset();
                    }
                    recent.clear();
                } else {
                    match mic.mode() {
                        MicMode::Wake => {
                            let Some(m) = &mut manager else { continue };
                            let result = m.feed(&frame.samples);
                            recent.push_back(frame);
                            while recent.len() > pre_roll_limit {
                                recent.pop_front();
                            }
                            match result {
                                Ok(Some(det)) => {
                                    mic.set(MicMode::Stream);
                                    if core.send(CoreEvent::QuackWakeDetected(det)).is_err() {
                                        break;
                                    }
                                    let mut gone = false;
                                    for f in recent.drain(..) {
                                        if core.send(CoreEvent::MicFrame { frame: f, wake_preroll: true }).is_err() {
                                            gone = true;
                                            break;
                                        }
                                    }
                                    if gone {
                                        break;
                                    }
                                }
                                Ok(None) => {}
                                Err(e) => log::warn!("wake manager: {e}"),
                            }
                        }
                        MicMode::Stream => {
                            recent.clear();
                            if core.send(CoreEvent::MicFrame { frame, wake_preroll: false }).is_err() {
                                break;
                            }
                        }
                        MicMode::Enroll => {
                            recent.clear();
                            if let Some(tx) = &enroll_tx {
                                // Never block capture thread during enrollment.
                                let _ = tx.try_send(frame);
                            }
                        }
                        MicMode::Off => recent.clear(),
                    }
                }

                if last_stats.elapsed() >= Duration::from_secs(1) {
                    last_stats = Instant::now();
                    if let (Some(m), Ok(mut s)) = (&manager, stats.lock()) {
                        *s = Some(m.stats());
                    }
                }
            }
            if let (Some(m), Ok(mut s)) = (&manager, stats.lock()) {
                *s = Some(m.stats());
            }
            log::debug!("wake word manager thread stopped");
        })
}
