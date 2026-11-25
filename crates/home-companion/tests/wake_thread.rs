// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! The wake word thread runs the detector exactly once over each capture frame: the same work as
//! `wakeword-run` on the same audio (same samples, same invocations), so the stats line's
//! wake_cpu_s / wake_audio_s compares with `wakeword-run --realtime`.

use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use audio::{CaptureFrame, FRAME_SAMPLES, Level};
use home_companion::core::{CoreEvent, MicControl, MicMode};

#[test]
fn every_frame_is_fed_once() {
    let model = wakeword::Model::load(
        &character::repo_characters().join("alfred/wakeword/okay_alfred.json"),
    )
    .unwrap();
    let cfg = wakeword::DetectorConfig::default();
    let detector = wakeword::Detector::new(&model, &cfg).unwrap();
    let stride = detector.stride();

    // 10 s of a quiet tone, as 320-sample capture frames.
    let frames_n = 500u64;
    let (tx, rx) = mpsc::sync_channel(frames_n as usize);
    for i in 0..frames_n {
        let samples: Vec<i16> = (0..FRAME_SAMPLES)
            .map(|k| {
                let t = (i as usize * FRAME_SAMPLES + k) as f32 / 16000.0;
                (300.0 * (t * 440.0 * std::f32::consts::TAU).sin()) as i16
            })
            .collect();
        let level = Level::of(&samples);
        tx.send(CaptureFrame {
            samples: samples.into(),
            index: i,
            level,
        })
        .unwrap();
    }
    drop(tx);

    let mic = Arc::new(MicControl::default());
    mic.set(MicMode::Wake);
    let (core_tx, _core_rx) = mpsc::channel::<CoreEvent>();
    let stats = Arc::new(Mutex::new(None));
    let h = home_companion::wake_thread::spawn(
        rx,
        Some(detector),
        Vec::new(),
        mic,
        core_tx,
        stats.clone(),
    )
    .unwrap();
    h.join().unwrap();

    let s = stats.lock().unwrap().expect("stats");
    let samples = frames_n * FRAME_SAMPLES as u64;
    assert_eq!(s.samples, samples, "every sample fed exactly once");
    // One invocation every `stride` feature steps of 10 ms (160 samples); the front end's
    // 30 ms window delays the first slices.
    let expected = samples / (160 * stride as u64);
    assert!(
        s.invocations <= expected && s.invocations + 3 >= expected,
        "{} invocations, expected about {expected}",
        s.invocations
    );

    // The same audio through a fresh detector, as wakeword-run feeds it.
    let mut d = wakeword::Detector::new(&model, &cfg).unwrap();
    for i in 0..frames_n {
        let samples: Vec<i16> = (0..FRAME_SAMPLES)
            .map(|k| {
                let t = (i as usize * FRAME_SAMPLES + k) as f32 / 16000.0;
                (300.0 * (t * 440.0 * std::f32::consts::TAU).sin()) as i16
            })
            .collect();
        d.feed(&samples).unwrap();
    }
    assert_eq!(d.stats().invocations, s.invocations);
}

/// The stop word detector runs only while the core asks for it (the character speaks or rings):
/// the okay_alfred model stands in for a stop word on a recording that contains it.
#[test]
fn the_stop_word_is_heard_only_when_asked() {
    let model = wakeword::Model::load(
        &character::repo_characters().join("alfred/wakeword/okay_alfred.json"),
    )
    .unwrap();
    let cfg = wakeword::DetectorConfig::default();
    let wav = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/e2e-okay-alfred-what-time.wav");
    let mut r = hound::WavReader::open(&wav).unwrap();
    let samples: Vec<i16> = r.samples::<i16>().map(|s| s.unwrap()).collect();
    let run = |stop_on: bool| -> (usize, usize) {
        let (tx, rx) = mpsc::sync_channel(samples.len() / FRAME_SAMPLES + 1);
        for (i, c) in samples.chunks_exact(FRAME_SAMPLES).enumerate() {
            tx.send(CaptureFrame {
                samples: c.to_vec().into(),
                index: i as u64,
                level: Level::of(c),
            })
            .unwrap();
        }
        drop(tx);
        let mic = Arc::new(MicControl::default());
        mic.set(MicMode::Wake);
        mic.set_stop_listening(stop_on);
        let (core_tx, core_rx) = mpsc::channel::<CoreEvent>();
        let stop = wakeword::Detector::new(&model, &cfg).unwrap();
        let h = home_companion::wake_thread::spawn(
            rx,
            None,
            vec![stop],
            mic,
            core_tx,
            Arc::new(Mutex::new(None)),
        )
        .unwrap();
        h.join().unwrap();
        let ev: Vec<CoreEvent> = core_rx.try_iter().collect();
        let stops = ev
            .iter()
            .filter(|e| matches!(e, CoreEvent::StopWord(_)))
            .count();
        let wakes = ev
            .iter()
            .filter(|e| matches!(e, CoreEvent::WakeWord(_)))
            .count();
        (stops, wakes)
    };
    assert_eq!(run(false), (0, 0), "no stop word while nothing plays");
    let (stops, wakes) = run(true);
    assert!(stops >= 1, "the stop word is heard while asked for");
    assert_eq!(wakes, 0);
}

/// Pluggable multi-slot WakeManager thread: runs concurrent microWakeWord + Rustpotter slots,
/// emits CoreEvent::QuackWakeDetected with language_hint, and forwards MicMode::Enroll frames
/// non-blockingly without triggering wake detection.
#[test]
fn manager_thread_runs_concurrent_slots_and_enroll_mode() {
    let alfred_manifest = character::repo_characters().join("alfred/wakeword/okay_alfred.json");
    let stop_manifest = character::repo_characters().join("alfred/stopword/stop.json");
    let wav = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/e2e-okay-alfred-what-time.wav");
    let mut r = hound::WavReader::open(&wav).unwrap();
    let samples: Vec<i16> = r.samples::<i16>().map(|s| s.unwrap()).collect();

    let spec1 = wakeword::WakeSlotSpec {
        meta: wakeword::inspect_mww_manifest(&alfred_manifest, true).unwrap(),
        detector_cfg: wakeword::DetectorConfig::default(),
        sensitivity: wakeword::WakeSensitivityLevel::Normal,
    };
    let spec2 = wakeword::WakeSlotSpec {
        meta: wakeword::inspect_mww_manifest(&stop_manifest, true).unwrap(),
        detector_cfg: wakeword::DetectorConfig::default(),
        sensitivity: wakeword::WakeSensitivityLevel::Normal,
    };
    let mgr = wakeword::WakeManager::from_slots(
        &[spec1, spec2],
        std::time::Duration::from_secs(2),
    )
    .unwrap();
    assert_eq!(mgr.active_count(), 2);

    let (tx, rx) = mpsc::sync_channel(samples.len() / FRAME_SAMPLES + 1);
    for (i, c) in samples.chunks_exact(FRAME_SAMPLES).enumerate() {
        tx.send(CaptureFrame {
            samples: c.to_vec().into(),
            index: i as u64,
            level: Level::of(c),
        })
        .unwrap();
    }
    drop(tx);

    let mic = Arc::new(MicControl::default());
    mic.set(MicMode::Wake);
    let (core_tx, core_rx) = mpsc::channel::<CoreEvent>();
    let (enroll_tx, enroll_rx) = mpsc::sync_channel::<CaptureFrame>(16);
    let stats = Arc::new(Mutex::new(None));
    let h = home_companion::wake_thread::spawn_manager(
        rx,
        Some(mgr),
        None,
        std::time::Duration::from_secs(2),
        Arc::clone(&mic),
        core_tx,
        Some(enroll_tx),
        stats,
    )
    .unwrap();
    h.join().unwrap();

    let events: Vec<CoreEvent> = core_rx.try_iter().collect();
    let wake_hit = events.iter().find_map(|e| match e {
        CoreEvent::QuackWakeDetected(d) => Some(d),
        _ => None,
    });
    let hit = wake_hit.expect("expected QuackWakeDetected from concurrent WakeManager");
    assert_eq!(hit.id, "okay_alfred");
    assert_eq!(hit.language_hint.as_deref(), Some("en"));
    assert!(enroll_rx.try_recv().is_err(), "no frames sent to enroll_rx while in Wake mode");

    // Verify MicMode::Enroll forwards frames cleanly and never triggers wake detections.
    let (tx2, rx2) = mpsc::sync_channel(32);
    for i in 0..10u64 {
        let zeros = vec![0i16; FRAME_SAMPLES];
        tx2.send(CaptureFrame {
            samples: zeros.into(),
            index: i,
            level: Level::of(&[0; FRAME_SAMPLES]),
        })
        .unwrap();
    }
    drop(tx2);
    let mic2 = Arc::new(MicControl::default());
    mic2.set(MicMode::Enroll);
    let (core_tx2, core_rx2) = mpsc::channel::<CoreEvent>();
    let (enroll_tx2, enroll_rx2) = mpsc::sync_channel::<CaptureFrame>(32);
    let h2 = home_companion::wake_thread::spawn_manager(
        rx2,
        None,
        None,
        std::time::Duration::from_secs(2),
        mic2,
        core_tx2,
        Some(enroll_tx2),
        Arc::new(Mutex::new(None)),
    )
    .unwrap();
    h2.join().unwrap();
    assert_eq!(enroll_rx2.try_iter().count(), 10);
    assert_eq!(core_rx2.try_iter().count(), 0);
}
