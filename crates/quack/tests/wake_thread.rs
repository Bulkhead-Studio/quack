// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! The wake word thread runs the detector exactly once over each capture frame: the same work as
//! `wakeword-run` on the same audio (same samples, same invocations), so the stats line's
//! wake_cpu_s / wake_audio_s compares with `wakeword-run --realtime`.

use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use audio::{CaptureFrame, FRAME_SAMPLES, Level};
use quack::core::{CoreEvent, MicControl, MicMode};

#[test]
fn every_frame_is_fed_once() {
    let model = wakeword::Model::load(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../crates/wakeword/fixtures/okay_alfred/okay_alfred.json"),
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
    let h = quack::wake_thread::spawn(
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
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../crates/wakeword/fixtures/okay_alfred/okay_alfred.json"),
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
        let h = quack::wake_thread::spawn(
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

/// Pluggable multi-slot WakeManager thread: runs concurrent slots, emits
/// CoreEvent::QuackWakeDetected with language_hint, and forwards MicMode::Enroll frames
/// non-blockingly without triggering wake detection.
#[test]
fn manager_thread_runs_concurrent_slots_and_enroll_mode() {
    let alfred_manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../crates/wakeword/fixtures/okay_alfred/okay_alfred.json");
    let stop_manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wakewords/en/stop.json");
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
    let h = quack::wake_thread::spawn_manager(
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
    let h2 = quack::wake_thread::spawn_manager(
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

/// Stop detection while ringing wins over a wake detector recognizing the same audio.
#[test]
fn manager_thread_prioritizes_ringing_stop_over_a_simultaneous_wake_detection() {
    let alfred_manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../crates/wakeword/fixtures/okay_alfred/okay_alfred.json");
    let wav = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/e2e-okay-alfred-what-time.wav");
    let mut r = hound::WavReader::open(&wav).unwrap();
    let samples: Vec<i16> = r.samples::<i16>().map(|s| s.unwrap()).collect();

    let run = |stop_on: bool| -> (usize, usize) {
        let mut stop_cfg = wakeword::DetectorConfig::default();
        stop_cfg.cooloff = quack::STOP_WORD_COOLOFF;
        let stop_spec = wakeword::WakeSlotSpec {
            meta: wakeword::inspect_mww_manifest(&alfred_manifest, true).unwrap(),
            detector_cfg: stop_cfg,
            sensitivity: wakeword::WakeSensitivityLevel::Normal,
        };
        let wake_spec = wakeword::WakeSlotSpec {
            meta: wakeword::inspect_mww_manifest(&alfred_manifest, true).unwrap(),
            detector_cfg: wakeword::DetectorConfig::default(),
            sensitivity: wakeword::WakeSensitivityLevel::Normal,
        };
        let wake_mgr = wakeword::WakeManager::from_slots(
            &[wake_spec],
            std::time::Duration::from_secs(2),
        )
        .unwrap();
        let stop_mgr = wakeword::WakeManager::from_slots_with_limit(
            &[stop_spec],
            quack::STOP_WORD_REFRACTORY,
            quack::MAX_ACTIVE_STOP_WORDS,
        )
        .unwrap();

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
        let h = quack::wake_thread::spawn_manager(
            rx,
            Some(wake_mgr),
            Some(stop_mgr),
            std::time::Duration::from_secs(2),
            mic,
            core_tx,
            None,
            Arc::new(Mutex::new(None)),
        )
        .unwrap();
        h.join().unwrap();

        let events: Vec<CoreEvent> = core_rx.try_iter().collect();
        let stops = events
            .iter()
            .filter(|e| matches!(e, CoreEvent::StopWord(_)))
            .count();
        let wakes = events
            .iter()
            .filter(|e| matches!(e, CoreEvent::QuackWakeDetected(_)))
            .count();
        (stops, wakes)
    };

    // Idle (`stop_listening = false`): zero StopWord events, wake fires normally.
    let (idle_stops, idle_wakes) = run(false);
    assert_eq!(idle_stops, 0, "stop word must not fire when stop_listening is false");
    assert_eq!(idle_wakes, 1, "wake word must still fire when idle");

    // Ringing (`stop_listening = true`): StopWord fires without racing wake word on the same frame.
    let (ring_stops, ring_wakes) = run(true);
    assert!(ring_stops >= 1, "stop word must fire when stop_listening is true");
    assert_eq!(
        ring_wakes, 0,
        "stop detection must not trigger simultaneous wake word on the same utterance"
    );

}

#[test]
fn standalone_english_stop_detects_only_in_ringing_capture() {
    let dir = tempfile::tempdir().unwrap();
    let system_stop = dir.path().join("opt/stopwords");
    std::fs::create_dir_all(&system_stop).unwrap();
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wakewords/en");
    for name in ["stop.json", "stop.tflite"] {
        std::fs::copy(source.join(name), system_stop.join(name)).unwrap();
    }
    let mut cfg = quack::config::Config::default();
    cfg.paths.state_dir = dir.path().join("state").display().to_string();
    cfg.character.dir.clear();
    cfg.quack.characters_dir = dir.path().join("opt/characters").display().to_string();

    let run = |pcm: &[i16], mode: MicMode, ringing: bool| {
        let mut stop_mgr = quack::build_quack_stop_manager(&cfg)
            .expect("the standalone installation must load a local Stop model");
        assert!(
            stop_mgr.active_metas().iter().any(|m| {
                m.id == "stop" && m.path == system_stop.join("stop.json")
            }),
            "must load the standalone asset even though no character kits are installed",
        );
        stop_mgr.reset();

        let (tx, rx) = mpsc::sync_channel(pcm.len() / FRAME_SAMPLES + 1);
        for (i, chunk) in pcm.chunks_exact(FRAME_SAMPLES).enumerate() {
            tx.send(CaptureFrame {
                samples: chunk.to_vec().into(),
                index: i as u64,
                level: Level::of(chunk),
            }).unwrap();
        }
        drop(tx);
        let mic = Arc::new(MicControl::default());
        mic.set(mode);
        mic.set_stop_listening(ringing);
        let (core_tx, core_rx) = mpsc::channel();
        quack::wake_thread::spawn_manager(
            rx,
            None,
            Some(stop_mgr),
            std::time::Duration::from_secs(2),
            mic,
            core_tx,
            None,
            Arc::new(Mutex::new(None)),
        ).unwrap().join().unwrap();
        core_rx.try_iter().collect::<Vec<_>>()
    };

    // Local synthetic "Stop." from the Flite CMU US RMS voice, at capture rate.
    let samples = hound::WavReader::new(std::io::Cursor::new(include_bytes!(
        "../fixtures/e2e-stop-en.wav"
    )))
    .unwrap()
    .into_samples::<i16>()
    .collect::<Result<Vec<_>, _>>()
    .unwrap();
    assert!(run(&samples, MicMode::Wake, false).is_empty());
    assert!(run(&samples, MicMode::Off, true).is_empty());
    assert!(matches!(
        run(&samples, MicMode::Wake, true).as_slice(),
        [CoreEvent::StopWord(detection)] if detection.name == "stop"
    ));

    let bell = quack::cues::Cues::new().bell;
    let mut bell_pcm = Vec::new();
    for _ in 0..3 {
        bell_pcm.extend(bell.samples.iter().step_by(3).copied());
        bell_pcm.extend(std::iter::repeat_n(0, 16_000));
    }
    assert!(
        run(&bell_pcm, MicMode::Wake, true).is_empty(),
        "the neutral timer bell must not trigger the Stop detector"
    );
}

#[test]
fn standalone_english_stop_detects_at_0db_snr_over_music_noise() {
    let dir = tempfile::tempdir().unwrap();
    let system_stop = dir.path().join("opt/stopwords");
    std::fs::create_dir_all(&system_stop).unwrap();
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wakewords/en");
    for name in ["stop.json", "stop.tflite"] {
        std::fs::copy(source.join(name), system_stop.join(name)).unwrap();
    }
    let mut cfg = quack::config::Config::default();
    cfg.paths.state_dir = dir.path().join("state").display().to_string();
    cfg.character.dir.clear();
    cfg.quack.characters_dir = dir.path().join("opt/characters").display().to_string();

    let clean = hound::WavReader::new(std::io::Cursor::new(include_bytes!(
        "../fixtures/e2e-stop-en.wav"
    )))
    .unwrap()
    .into_samples::<i16>()
    .collect::<Result<Vec<_>, _>>()
    .unwrap();

    // Measure active-speech RMS of the clean "Stop." utterance.
    let active_sq: Vec<f64> = clean
        .chunks_exact(FRAME_SAMPLES)
        .map(|c| c.iter().map(|&s| (s as f64) * (s as f64)).sum::<f64>() / FRAME_SAMPLES as f64)
        .filter(|&ms| ms > 500.0 * 500.0)
        .collect();
    let speech_rms = (active_sq.iter().sum::<f64>() / active_sq.len().max(1) as f64).sqrt();
    assert!(speech_rms > 1000.0, "expected voiced speech in e2e-stop-en.wav");

    // Deterministic multi-harmonic music/hum interferer scaled to exact 0 dB SNR (equal RMS).
    let raw_noise: Vec<f64> = (0..clean.len())
        .map(|i| {
            let t = i as f64 / 16_000.0;
            0.45 * (std::f64::consts::TAU * 220.0 * t).sin()
                + 0.30 * (std::f64::consts::TAU * 330.0 * t).sin()
                + 0.20 * (std::f64::consts::TAU * 523.25 * t).sin()
                + 0.15 * (std::f64::consts::TAU * 783.99 * t).sin()
        })
        .collect();
    let noise_rms = (raw_noise.iter().map(|v| v * v).sum::<f64>() / raw_noise.len() as f64).sqrt();
    let gain = speech_rms / noise_rms.max(1e-9);
    let noise_only: Vec<i16> = raw_noise
        .iter()
        .map(|&v| (v * gain).clamp(i16::MIN as f64, i16::MAX as f64) as i16)
        .collect();
    let mixed_0db: Vec<i16> = clean
        .iter()
        .zip(noise_only.iter())
        .map(|(&s, &n)| s.saturating_add(n))
        .collect();

    let run_stop = |pcm: &[i16]| {
        let mut stop_mgr = quack::build_quack_stop_manager(&cfg)
            .expect("standalone installation must load stop.tflite");
        stop_mgr.reset();
        let (tx, rx) = mpsc::sync_channel(pcm.len() / FRAME_SAMPLES + 1);
        for (i, chunk) in pcm.chunks_exact(FRAME_SAMPLES).enumerate() {
            tx.send(CaptureFrame {
                samples: chunk.to_vec().into(),
                index: i as u64,
                level: Level::of(chunk),
            })
            .unwrap();
        }
        drop(tx);
        let mic = Arc::new(MicControl::default());
        mic.set(MicMode::Wake);
        mic.set_stop_listening(true);
        let (core_tx, core_rx) = mpsc::channel();
        quack::wake_thread::spawn_manager(
            rx,
            None,
            Some(stop_mgr),
            std::time::Duration::from_secs(2),
            mic,
            core_tx,
            None,
            Arc::new(Mutex::new(None)),
        )
        .unwrap()
        .join()
        .unwrap();
        core_rx.try_iter().collect::<Vec<_>>()
    };

    assert!(
        run_stop(&noise_only).is_empty(),
        "0 dB music interferer alone must produce 0 false Stop triggers"
    );
    let hits = run_stop(&mixed_0db);
    assert!(
        matches!(hits.as_slice(), [CoreEvent::StopWord(d)] if d.name == "stop"),
        "stop.tflite must detect spoken 'Stop' at 0 dB SNR over music interferer; got {} event(s)",
        hits.len()
    );
}
