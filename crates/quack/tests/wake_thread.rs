// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! The wake word thread runs the detector exactly once over each capture frame: the same work as
//! `wakeword-run` on the same audio (same samples, same invocations), so the stats line's
//! wake_cpu_s / wake_audio_s compares with `wakeword-run --realtime`.

use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use std::time::Duration;

use audio::{CaptureFrame, FRAME_MS, FRAME_SAMPLES, Level, OverPlayback, WakeCaptureFrame};
use quack::core::{CoreEvent, MicControl, MicMode};
use wakeword::{WakeEngineKind, WakeManager, WakeModelMeta};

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

/// One frame as a detector gets it: its first sample, those of the playback and of the capture with the
/// playback suppressed, and whether the voice gate was open.
#[derive(Clone, Copy, Debug, PartialEq)]
struct HeardFrame {
    sample: i16,
    playback: Option<(i16, i16)>,
    gate_open: bool,
}

struct Listener {
    kind: WakeEngineKind,
    pre_agc: bool,
    heard: Heard,
    playback: Option<(i16, i16)>,
    speech_active: bool,
}

impl wakeword::WakeDetectorGroup for Listener {
    fn kind(&self) -> WakeEngineKind {
        self.kind
    }
    fn feed(&mut self, samples: &[i16], _at: u64) -> Result<Option<wakeword::WakeDetection>, wakeword::Error> {
        self.heard.lock().unwrap().push(HeardFrame {
            sample: samples[0],
            playback: self.playback.take(),
            gate_open: self.speech_active,
        });
        Ok(None)
    }
    fn set_own_playback(&mut self, played: Option<&[i16]>, suppressed: &[i16]) {
        self.playback = played.map(|s| (s[0], suppressed[0]));
    }
    fn set_speech_active(&mut self, active: bool) {
        self.speech_active = active;
    }
    fn set_sensitivity(&mut self, _: wakeword::WakeSensitivityLevel) {}
    fn reset(&mut self) {}
    fn prefers_pre_agc(&self) -> bool {
        self.pre_agc
    }
    fn stats(&self) -> wakeword::Stats {
        wakeword::Stats::default()
    }
    fn slot_count(&self) -> usize {
        1
    }
}

type Heard = Arc<Mutex<Vec<HeardFrame>>>;

fn listening_manager(kind: WakeEngineKind, pre_agc: bool) -> (WakeManager, Heard) {
    let heard = Arc::new(Mutex::new(Vec::new()));
    let meta = WakeModelMeta {
        id: "hey_quack".into(),
        phrase: "Hey Quack".into(),
        engine: kind,
        path: "model".into(),
        cluster_paths: Vec::new(),
        language_hint: None,
        user_recorded: false,
        voice_clusters: 0,
        read_only: true,
    };
    let group = Listener { kind, pre_agc, heard: Arc::clone(&heard), playback: None, speech_active: false };
    (WakeManager::from_groups(vec![Box::new(group)], vec![meta], Duration::from_secs(2)), heard)
}

/// Over music the wake model hears the capture with the music subtracted, not the one the echo
/// canceller also suppressed. The stop word and a silent room keep the cleaned signal.
#[test]
fn over_music_the_wake_model_hears_the_unsuppressed_voice() {
    const LEVELED: i16 = 333;
    const CLEANED: i16 = 77;
    const LINEAR: i16 = 55;
    const PLAYBACK: i16 = 1_111;
    let (wake, wake_heard) = listening_manager(WakeEngineKind::WhisperWake, true);
    let (stop, stop_heard) = listening_manager(WakeEngineKind::MicroWakeWord, true);
    let mic = Arc::new(MicControl::default());
    mic.set(MicMode::Wake);
    mic.set_stop_listening(true);
    let (tx, rx) = mpsc::sync_channel(8);
    for index in 0..4u64 {
        let frame = CaptureFrame {
            samples: vec![LEVELED; FRAME_SAMPLES].into(),
            index,
            level: Level::of(&[LEVELED; FRAME_SAMPLES]),
        };
        tx.send(WakeCaptureFrame {
            pre_agc_samples: vec![CLEANED; FRAME_SAMPLES].into(),
            pre_agc_level: Level::of(&[CLEANED; FRAME_SAMPLES]),
            over_playback: (index < 2).then(|| OverPlayback {
                linear: vec![LINEAR; FRAME_SAMPLES].into(),
                playback: vec![PLAYBACK; FRAME_SAMPLES].into(),
            }),
            ..frame.into()
        })
        .unwrap();
    }
    drop(tx);
    let (core_tx, _core_rx) = mpsc::channel::<CoreEvent>();
    quack::wake_thread::spawn_manager_wake(
        rx,
        Some(wake),
        Some(stop),
        None,
        Duration::from_secs(2),
        mic,
        core_tx,
        None,
        Arc::new(Mutex::new(None)),
    )
    .unwrap()
    .join()
    .unwrap();
    let frame = |sample, playback| HeardFrame { sample, playback, gate_open: false };
    let (music, quiet) = (frame(LINEAR, Some((PLAYBACK, CLEANED))), frame(CLEANED, None));
    assert_eq!(*wake_heard.lock().unwrap(), [music, music, quiet, quiet]);
    assert_eq!(*stop_heard.lock().unwrap(), [quiet; 4]);
}

/// Runs the real wake model over a capture. `own` is what the display itself played meanwhile, and the
/// capture with that suppressed.
fn real_model_wakes(capture: &[i16], own: Option<(&[i16], &[i16])>) -> bool {
    real_model_hears("okay_alfred", capture, own)
}

fn real_model_hears(phrase: &str, capture: &[i16], own: Option<(&[i16], &[i16])>) -> bool {
    let pack = wakeword::find_whisper_wake_pack(None, None).expect("the WhisperWake pack, which quack-cargo.sh mounts");
    let slot = wakeword::WakeSlotSpec {
        meta: WakeModelMeta {
            id: phrase.into(),
            phrase: phrase.into(),
            engine: WakeEngineKind::WhisperWake,
            path: pack.encoder_path.clone(),
            cluster_paths: vec![pack.presets_dir.join(format!("{phrase}.qwake"))],
            language_hint: None,
            user_recorded: false,
            voice_clusters: 0,
            read_only: true,
        },
        detector_cfg: wakeword::DetectorConfig::default(),
        sensitivity: wakeword::WakeSensitivityLevel::Normal,
    };
    let mut manager = WakeManager::from_slots(&[slot], Duration::from_secs(2)).unwrap();
    manager.set_media_playing(own.is_some());
    manager.set_speech_active(true);
    let mut woke = false;
    for (n, frame) in capture.chunks_exact(FRAME_SAMPLES).enumerate() {
        let slice = n * FRAME_SAMPLES..(n + 1) * FRAME_SAMPLES;
        manager.set_own_playback(
            own.map(|(played, _)| &played[slice.clone()]),
            own.map_or(frame, |(_, suppressed)| &suppressed[slice.clone()]),
        );
        woke |= manager.feed_with_taps(frame, frame).unwrap().is_some();
        // The model answers from its own thread, so feed it no faster than real life would.
        std::thread::sleep(Duration::from_millis(20));
    }
    woke
}

fn okay_alfred(gain_db: f32) -> Vec<i16> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/wakeword/fixtures/alfred/amy_okay_alfred.wav");
    let gain = 10f32.powf(gain_db / 20.0);
    let phrase = wakeword::wav::read_16k(&fixture, None).unwrap();
    phrase.iter().map(|&s| (f32::from(s) * gain) as i16).collect()
}

/// The signal that keeps a voice also keeps a little of the playback. When the speaker itself says
/// the phrase, in a video or an answer, that leftover sounds just like a call. A person calling at
/// that very moment, or over a rhyme full of ducks, must still be heard.
#[test]
fn the_display_is_not_woken_by_its_own_speaker() {
    let (phrase, person, leftover) = (okay_alfred(0.0), okay_alfred(-12.0), okay_alfred(-26.0));
    let frames = phrase.len() / FRAME_SAMPLES + 1;
    let (music, nobody) = (hiss(frames, -20.0), hiss(frames, -60.0));
    assert!(real_model_wakes(&person, Some((&music, &person))), "a person calling over music");
    assert!(real_model_wakes(&leftover, None), "the leftover alone does sound like a call");
    assert!(!real_model_wakes(&leftover, Some((&phrase, &nobody))), "but only the display said it");
    assert!(real_model_wakes(&person, Some((&phrase, &person))), "a person said it as well");
}

/// Sometimes it is the leftover playback that hides a call, and the suppressed signal that holds it.
#[test]
fn a_near_miss_over_playback_is_settled_by_the_suppressed_signal() {
    let faint = okay_alfred(-20.0);
    let frames = faint.len() / FRAME_SAMPLES + 1;
    let drowned: Vec<i16> = faint.iter().zip(hiss(frames, -22.5)).map(|(&voice, left)| voice.saturating_add(left)).collect();
    assert!(!real_model_wakes(&drowned, None), "drowned in leftovers, it is only a near miss");
    assert!(real_model_wakes(&drowned, Some((&hiss(frames, -20.0), &faint))), "a second signal settles it");
}

/// Close, clean calls that the first "Hey Quack" model missed: it knew five native English speakers.
/// None of these speakers trained a model, and the names they say must not wake the display.
#[test]
fn people_with_an_accent_are_heard() {
    let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../crates/wakeword/fixtures/hey_quack");
    let mut seen = 0;
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        let clip = [hiss(60, -60.0), wakeword::wav::read_16k(&path, None).unwrap(), hiss(40, -60.0)].concat();
        assert_eq!(real_model_hears("hey_quack", &clip, None), name.starts_with("call_"), "{name}");
        seen += 1;
    }
    assert_eq!(seen, 5, "three calls and two lookalikes");
}

fn fixture_speech_at(dbfs: f32) -> Vec<i16> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/e2e-okay-alfred-what-time.wav");
    let speech: Vec<i16> = hound::WavReader::open(path).unwrap().samples::<i16>().map(Result::unwrap).collect();
    let voiced: Vec<i16> = speech
        .chunks_exact(FRAME_SAMPLES)
        .filter(|f| Level::of(f).rms_dbfs > -30.0)
        .flatten()
        .copied()
        .collect();
    let gain = 10f32.powf((dbfs - Level::of(&voiced).rms_dbfs) / 20.0);
    voiced.iter().map(|&s| (f32::from(s) * gain) as i16).collect()
}

fn hiss(frames: usize, dbfs: f32) -> Vec<i16> {
    let (mut state, peak) = (0x51A7_BEEFu64, 10f32.powf(dbfs / 20.0) * 32768.0 * 3f32.sqrt());
    (0..frames * FRAME_SAMPLES)
        .map(|_| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((state >> 33) as i32 as f32 / i32::MAX as f32 * 2.0 - 1.0).mul_add(peak, 0.0) as i16
        })
        .collect()
}

/// Both homes had this in the field: the gate's floor stood at -30 to -36 dBFS for as long as music
/// played, so only a loud voice next to the display was ever put to the wake model.
#[test]
fn dishes_during_music_do_not_deafen_the_wake_gate_until_it_ends() {
    let second = 1_000 / FRAME_MS as usize;
    let voice = &fixture_speech_at(-38.0)[..FRAME_SAMPLES * 40];
    let parts = [
        ("music", hiss(second, -56.0), Some(false)),
        ("a voice from across the room", voice.to_vec(), Some(true)),
        ("two seconds of dishes", hiss(2 * second, -26.0), None), // a clang may pass for a voice
        ("half a minute of music", hiss(30 * second, -56.0), Some(false)),
        ("the same voice", voice.to_vec(), Some(true)),
    ];
    let (wake, heard) = listening_manager(WakeEngineKind::WhisperWake, true);
    let mic = Arc::new(MicControl::default());
    mic.set(MicMode::Wake);
    mic.set_external_media_playing(true);
    let pcm: Vec<i16> = parts.iter().flat_map(|(_, pcm, _)| pcm).copied().collect();
    let (tx, rx) = mpsc::sync_channel(pcm.len() / FRAME_SAMPLES);
    for (index, frame) in pcm.chunks_exact(FRAME_SAMPLES).enumerate() {
        let (samples, level) = (frame.into(), Level::of(frame));
        tx.send(CaptureFrame { samples, index: index as u64, level }.into()).unwrap();
    }
    drop(tx);
    let (core_tx, _core_rx) = mpsc::channel::<CoreEvent>();
    let stats = Arc::new(Mutex::new(None));
    quack::wake_thread::spawn_manager_wake(rx, Some(wake), None, None, Duration::from_secs(2), mic, core_tx, None, stats)
        .unwrap()
        .join()
        .unwrap();
    let heard = heard.lock().unwrap();
    let mut frames = heard.iter();
    for (what, pcm, expected) in parts {
        // The first 300 ms of each part belong to the gate's hangover from the one before.
        let part: Vec<_> = frames.by_ref().take(pcm.len() / FRAME_SAMPLES).collect();
        let open = part[15..].iter().any(|frame| frame.gate_open);
        assert!(expected.is_none_or(|expected| open == expected), "voice gate during {what}: open = {open}");
    }
}
