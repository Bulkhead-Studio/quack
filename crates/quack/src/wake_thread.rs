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
/// Start-of-sound grace window before arming local neural-VAD barge-in during `MediaPlaying`
/// so WebRTC AEC3 settles on speaker onset transients (matches `FollowupPolicy::media_barge_in_grace`).
const MEDIA_BARGE_IN_GRACE_MS: u32 = 450;
/// Pre-roll frames buffered during `MediaPlaying` VAD confirmation (16 x 20 ms = 320 ms) so
/// the user's interrupting opening words reach Gemini Live cleanly once `LocalBargeIn` fires.
const MEDIA_BARGE_IN_PREROLL_FRAMES: usize = 16;

struct MediaBargeInGuard {
    vad: audio::NeuralVad,
    armed: bool,
    elapsed_ms: u32,
    fired: bool,
    preroll: VecDeque<CaptureFrame>,
}

impl MediaBargeInGuard {
    fn new() -> Self {
        Self {
            vad: audio::NeuralVad::new(audio::VadConfig::for_media_barge_in()),
            armed: false,
            elapsed_ms: 0,
            fired: false,
            preroll: VecDeque::with_capacity(MEDIA_BARGE_IN_PREROLL_FRAMES + 1),
        }
    }

    fn disarm(&mut self) {
        if self.armed {
            self.vad.reset();
            self.preroll.clear();
        }
        self.armed = false;
        self.elapsed_ms = 0;
        self.fired = false;
    }

    /// Evaluates one post-AEC3 capture frame while `MicMode::Wake && mic.local_barge_in_enabled()`.
    fn feed(&mut self, frame: &CaptureFrame) -> Option<(f32, u32, Vec<CaptureFrame>)> {
        if !self.armed {
            self.vad.reset();
            self.preroll.clear();
            self.armed = true;
            self.elapsed_ms = 0;
            self.fired = false;
        }
        if self.fired {
            return None;
        }
        let frame_ms = (frame.samples.len() as u64 * 1000 / audio::CAPTURE_RATE as u64) as u32;
        self.elapsed_ms = self.elapsed_ms.saturating_add(frame_ms);
        if self.elapsed_ms <= MEDIA_BARGE_IN_GRACE_MS {
            return None;
        }
        self.preroll.push_back(frame.clone());
        while self.preroll.len() > MEDIA_BARGE_IN_PREROLL_FRAMES {
            self.preroll.pop_front();
        }
        let update = self.vad.feed(&frame.samples);
        if update.barge_in_triggered {
            self.fired = true;
            let preroll: Vec<CaptureFrame> = self.preroll.drain(..).collect();
            self.vad.reset();
            return Some((update.peak_prob, update.sustained_speech_ms, preroll));
        }
        None
    }
}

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
            let mut barge_in = MediaBargeInGuard::new();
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
                let mut stop_fired = false;
                if stop_on {
                    for s in &mut stop_detectors {
                        if !stop_was_on {
                            s.reset();
                        }
                        match s.feed(&frame.samples) {
                            Ok(Some(det)) => {
                                stop_fired = true;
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
                if stop_fired {
                    barge_in.disarm();
                } else if mic.local_barge_in_enabled() && mic.mode() == MicMode::Wake {
                    if let Some((peak_prob, sustained_ms, preroll)) = barge_in.feed(&frame) {
                        mic.set_local_barge_in(false);
                        mic.set(MicMode::Stream);
                        if let Some(d) = &mut detector {
                            d.reset();
                        }
                        recent.clear();
                        if core
                            .send(CoreEvent::LocalBargeIn {
                                peak_prob,
                                sustained_ms,
                            })
                            .is_err()
                        {
                            break;
                        }
                        for f in preroll {
                            if core
                                .send(CoreEvent::MicFrame {
                                    frame: f,
                                    wake_preroll: false,
                                })
                                .is_err()
                            {
                                gone = true;
                                break;
                            }
                        }
                        if gone {
                            break;
                        }
                        continue;
                    }
                } else {
                    barge_in.disarm();
                }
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
    manager: Option<wakeword::WakeManager>,
    stop_manager: Option<wakeword::WakeManager>,
    refractory: Duration,
    mic: Arc<MicControl>,
    core: Sender<CoreEvent>,
    enroll_tx: Option<SyncSender<CaptureFrame>>,
    stats: Arc<Mutex<Option<wakeword::Stats>>>,
) -> std::io::Result<JoinHandle<()>> {
    spawn_manager_with_snooze(
        frames,
        manager,
        stop_manager,
        None,
        refractory,
        mic,
        core,
        enroll_tx,
        stats,
    )
}

/// Pluggable multi-slot wake thread with optional dedicated `"Snooze"` quick-phrase manager
/// armed strictly during `Phase::Ringing`.
#[allow(clippy::too_many_arguments)]
pub fn spawn_manager_with_snooze(
    frames: Receiver<CaptureFrame>,
    mut manager: Option<wakeword::WakeManager>,
    mut stop_manager: Option<wakeword::WakeManager>,
    mut snooze_manager: Option<wakeword::WakeManager>,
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
            let mut snooze_was_on = false;
            let mut barge_in = MediaBargeInGuard::new();
            let mut pre_roll_limit = manager
                .as_ref()
                .map_or(PRE_ROLL_FRAMES, wakeword::WakeManager::recommended_pre_roll_frames);
            let mut recent: VecDeque<CaptureFrame> = VecDeque::with_capacity(24);

            while let Ok(frame) = frames.recv() {
                if let Some(new_snooze) = mic.take_snooze_manager() {
                    snooze_manager = Some(new_snooze);
                    snooze_was_on = false;
                }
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

                let snooze_on = !stop_fired && mic.snooze_listening() && mic.mode() == MicMode::Wake;
                let mut snooze_fired = false;
                if snooze_on {
                    if let Some(snz) = &mut snooze_manager {
                        if !snooze_was_on {
                            snz.reset();
                        }
                        match snz.feed(&frame.samples) {
                            Ok(Some(det)) => {
                                snooze_fired = true;
                                let legacy = wakeword::Detection {
                                    name: det.id,
                                    probability: det.score,
                                    at: det.at,
                                    at_samples: det.at_samples,
                                };
                                if core.send(CoreEvent::SnoozeWord(legacy)).is_err() {
                                    gone = true;
                                }
                            }
                            Ok(None) => {}
                            Err(e) => log::warn!("snooze quick-phrase manager: {e}"),
                        }
                    }
                }
                if gone {
                    break;
                }
                snooze_was_on = snooze_on;

                if stop_fired || snooze_fired {
                    barge_in.disarm();
                    if let Some(m) = &mut manager {
                        m.reset();
                    }
                    recent.clear();
                } else {
                    if mic.local_barge_in_enabled() && mic.mode() == MicMode::Wake {
                        if let Some((peak_prob, sustained_ms, preroll)) = barge_in.feed(&frame) {
                            mic.set_local_barge_in(false);
                            mic.set(MicMode::Stream);
                            if let Some(m) = &mut manager {
                                m.reset();
                            }
                            recent.clear();
                            if core
                                .send(CoreEvent::LocalBargeIn {
                                    peak_prob,
                                    sustained_ms,
                                })
                                .is_err()
                            {
                                break;
                            }
                            for f in preroll {
                                if core
                                    .send(CoreEvent::MicFrame {
                                        frame: f,
                                        wake_preroll: false,
                                    })
                                    .is_err()
                                {
                                    gone = true;
                                    break;
                                }
                            }
                            if gone {
                                break;
                            }
                            continue;
                        }
                    } else {
                        barge_in.disarm();
                    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn load_speech_fixture() -> Vec<i16> {
        let wav = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/e2e-okay-alfred-what-time.wav");
        hound::WavReader::open(&wav)
            .unwrap()
            .samples::<i16>()
            .map(Result::unwrap)
            .collect()
    }

    fn run_manager_with_pcm(samples: &[i16], local_barge_in: bool) -> (Vec<CoreEvent>, Arc<MicControl>) {
        let (tx, rx) = mpsc::sync_channel(samples.len() / audio::FRAME_SAMPLES + 2);
        for (i, chunk) in samples.chunks_exact(audio::FRAME_SAMPLES).enumerate() {
            tx.send(CaptureFrame {
                samples: chunk.to_vec().into(),
                index: i as u64,
                level: audio::Level::of(chunk),
            })
            .unwrap();
        }
        drop(tx);
        let mic = Arc::new(MicControl::default());
        mic.set(MicMode::Wake);
        mic.set_local_barge_in(local_barge_in);
        let (core_tx, core_rx) = mpsc::channel();
        let h = spawn_manager(
            rx,
            None,
            None,
            Duration::from_secs(2),
            Arc::clone(&mic),
            core_tx,
            None,
            Arc::new(Mutex::new(None)),
        )
        .unwrap();
        h.join().unwrap();
        (core_rx.try_iter().collect(), mic)
    }

    #[test]
    fn media_local_barge_in_fires_only_when_armed_and_past_450ms_grace_window() {
        let speech = load_speech_fixture();
        // Prepend 500 ms of silence (simulating Sound Pack onset grace window) before speech.
        let mut after_grace = vec![0i16; 8_000];
        after_grace.extend_from_slice(&speech);

        // 1. Disarmed (e.g. AEC disabled or idle): zero LocalBargeIn events.
        let (idle_events, idle_mic) = run_manager_with_pcm(&after_grace, false);
        assert!(
            idle_events.is_empty(),
            "disarmed local_barge_in must never emit events"
        );
        assert_eq!(idle_mic.mode(), MicMode::Wake);

        // 2. Armed, speech ONLY during first 440 ms grace window followed by silence: zero LocalBargeIn.
        let active_start = speech
            .windows(audio::FRAME_SAMPLES)
            .position(|w| audio::Level::of(w).rms_dbfs > -24.0)
            .unwrap();
        let mut only_during_grace = speech[active_start..active_start + 7_040].to_vec(); // 440 ms
        only_during_grace.extend(std::iter::repeat_n(0i16, 16_000));
        let (grace_events, grace_mic) = run_manager_with_pcm(&only_during_grace, true);
        assert!(
            !grace_events
                .iter()
                .any(|e| matches!(e, CoreEvent::LocalBargeIn { .. })),
            "speech solely within 450 ms Sound Pack onset grace must not trigger LocalBargeIn"
        );
        assert_eq!(grace_mic.mode(), MicMode::Wake);

        // 3. Armed, sustained speech AFTER 450 ms grace: emits LocalBargeIn, switches mic to
        //    Stream, disarms local_barge_in, and forwards pre-roll MicFrames right after it.
        let (events, mic) = run_manager_with_pcm(&after_grace, true);
        let first_barge_pos = events
            .iter()
            .position(|e| matches!(e, CoreEvent::LocalBargeIn { .. }))
            .expect("expected CoreEvent::LocalBargeIn on sustained speech after grace window");
        assert_eq!(first_barge_pos, 0, "LocalBargeIn must precede forwarded MicFrames");
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, CoreEvent::LocalBargeIn { .. }))
                .count(),
            1,
            "LocalBargeIn must fire once"
        );
        assert!(
            events[1..]
                .iter()
                .any(|e| matches!(e, CoreEvent::MicFrame { wake_preroll: false, .. })),
            "expected pre-roll / live MicFrames forwarded right after LocalBargeIn"
        );
        assert_eq!(mic.mode(), MicMode::Stream);
        assert!(!mic.local_barge_in_enabled());
    }

    #[test]
    fn snooze_quick_phrase_fires_strictly_when_snooze_listening_and_wake_mode() {
        let alfred_manifest =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../characters/alfred/wakeword/okay_alfred.json");
        let mut cfg = wakeword::DetectorConfig::default();
        cfg.cooloff = crate::STOP_WORD_COOLOFF;
        let spec = wakeword::WakeSlotSpec {
            meta: wakeword::inspect_mww_manifest(&alfred_manifest, true).unwrap(),
            detector_cfg: cfg,
            sensitivity: wakeword::WakeSensitivityLevel::Normal,
        };
        let speech = load_speech_fixture();

        let run_snooze = |mode: MicMode, snooze_on: bool| -> Vec<CoreEvent> {
            let mgr = wakeword::WakeManager::from_slots_with_limit(
                &[spec.clone()],
                crate::STOP_WORD_REFRACTORY,
                4,
            )
            .unwrap();
            let (tx, rx) = mpsc::sync_channel(speech.len() / audio::FRAME_SAMPLES + 2);
            for (i, chunk) in speech.chunks_exact(audio::FRAME_SAMPLES).enumerate() {
                tx.send(CaptureFrame {
                    samples: chunk.to_vec().into(),
                    index: i as u64,
                    level: audio::Level::of(chunk),
                })
                .unwrap();
            }
            drop(tx);
            let mic = Arc::new(MicControl::default());
            mic.set(mode);
            mic.set_snooze_listening(snooze_on);
            let (core_tx, core_rx) = mpsc::channel();
            let h = spawn_manager_with_snooze(
                rx,
                None,
                None,
                Some(mgr),
                Duration::from_secs(2),
                mic,
                core_tx,
                None,
                Arc::new(Mutex::new(None)),
            )
            .unwrap();
            h.join().unwrap();
            core_rx.try_iter().collect()
        };

        assert!(
            run_snooze(MicMode::Wake, false)
                .iter()
                .all(|e| !matches!(e, CoreEvent::SnoozeWord(_))),
            "snooze must never fire when snooze_listening is false"
        );
        assert!(
            run_snooze(MicMode::Off, true)
                .iter()
                .all(|e| !matches!(e, CoreEvent::SnoozeWord(_))),
            "snooze must never fire when MicMode::Off"
        );
        assert!(
            run_snooze(MicMode::Wake, true)
                .iter()
                .any(|e| matches!(e, CoreEvent::SnoozeWord(_))),
            "expected SnoozeWord when snooze_listening is true and MicMode::Wake"
        );
    }
}
