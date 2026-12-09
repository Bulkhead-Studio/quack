// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! U-03 Empirical SNR Benchmark for `MediaPlaying` quick phrases (`"Pause"` / `"Next"`).
//!
//! Runs closed-loop `VirtualAcousticRoom` (`thinksmart_75pct` 250 ms & `thinksmart_75pct_reverberant`
//! 500 ms RT60) -> WebRTC `Aec3` -> production [`quack::wake_thread::WakeVadGate`] under 70% playback:
//! 1. **Negative control (>= 10 s music-only):** verifies false triggers stay 0 and logs post-AEC3 ERLE.
//! 2. **Positive control (10 short voiced double-talk bursts):** measures detection rate across rooms.

#![cfg(any(feature = "webrtc", feature = "webrtc-system"))]

use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use audio::virtual_room::{
    VirtualAcousticRoom, VirtualRoomProfile, double_talk_correlation_and_retention, erle_db,
    synth_broadband_jet_16k, synth_speech_band_16k,
};
use audio::{Aec3, CAPTURE_RATE, CaptureFrame, FRAME_SAMPLES, Level, WakeCaptureFrame};
use quack::core::{MicControl, MicMode};
use quack::wake_thread::{
    STOP_WORD_MEDIA_MIN_SNR_DB, WakeVadGate, spawn_manager_wake, stop_word_passes_media_gate,
    stop_word_passes_media_snr_gate,
};
use wakeword::engine::{MWW_MEDIA_CUTOFF_BOOST, MWW_MEDIA_CUTOFF_CAP};
use wakeword::{
    DetectorConfig, Error as WakeError, MicroWakeWordGroup, Stats as WakeStats, WakeDetection,
    WakeDetectorGroup, WakeEngineKind, WakeManager, WakeModelMeta, WakeSensitivityLevel,
    WakeSlotSpec, inspect_mww_manifest,
};

/// Synthesize realistic music-like far-end 16 kHz audio at ~70% playback level:
/// broadband percussion/texture mixed with harmonic bass/chord progression.
fn synth_music_16k(num_samples: usize, seed: u64) -> Vec<i16> {
    let broad = synth_broadband_jet_16k(num_samples, seed, 0.42);
    let speech_band = synth_speech_band_16k(num_samples, seed ^ 0x55AA_1234, 0.38);
    let sr = CAPTURE_RATE as f32;
    let mut out = Vec::with_capacity(num_samples);
    for i in 0..num_samples {
        let t = i as f32 / sr;
        let beat = ((t * 2.0) % 1.0) < 0.18;
        let kick = if beat {
            0.22 * (2.0 * std::f32::consts::PI * 92.0 * t).sin()
        } else {
            0.0
        };
        let chord = 0.14 * (2.0 * std::f32::consts::PI * 261.6 * t).sin()
            + 0.10 * (2.0 * std::f32::consts::PI * 329.6 * t).sin()
            + 0.08 * (2.0 * std::f32::consts::PI * 392.0 * t).sin();
        let mix = (broad[i] as f32 * 0.45 + speech_band[i] as f32 * 0.45) / 32768.0 + kick + chord;
        out.push((mix * 0.70 * 32767.0).round().clamp(-32768.0, 32767.0) as i16);
    }
    out
}

#[derive(Debug)]
struct SnrRoomMetrics {
    label: &'static str,
    music_erle_db: f32,
    music_only_false_opens: usize,
    double_talk_bursts_detected: usize,
    double_talk_bursts_total: usize,
    near_end_corr: f32,
    near_end_ret: f32,
}

fn eval_room(label: &'static str, profile: VirtualRoomProfile) -> SnrRoomMetrics {
    let sr = CAPTURE_RATE as usize;
    // 1. Negative control: 12.0 s continuous 70% music playback (first 1.5 s AEC3 convergence +
    //    10.5 s active music-only observation window >= 10 s).
    let neg_total = sr * 12;
    let neg_music = synth_music_16k(neg_total, 0xCAFE_2026);
    let mut room = VirtualAcousticRoom::new(profile.clone());
    let mut aec = Aec3::new(CAPTURE_RATE).expect("init WebRTC AEC3");
    let mut gate = WakeVadGate::new();

    let mut mic_raw = Vec::with_capacity(neg_total);
    let mut aec_out = Vec::with_capacity(neg_total);
    let mut vad_buf = Vec::with_capacity(FRAME_SAMPLES * 2);
    let mut music_only_false_opens = 0usize;
    let conv_sample = (sr * 3) / 2;

    for (idx, far_frame) in neg_music.chunks_exact(FRAME_SAMPLES).enumerate() {
        let mut mic = room.process_frame(far_frame, &[]);
        mic_raw.extend_from_slice(&mic);
        aec.process_frame(far_frame, &mut mic, Some(40))
            .expect("process AEC3 negative control frame");
        aec_out.extend_from_slice(&mic);
        vad_buf.extend_from_slice(&mic);
        if vad_buf.len() >= FRAME_SAMPLES * 2 {
            let opened = gate.feed(&vad_buf[..FRAME_SAMPLES * 2]);
            vad_buf.clear();
            if idx * FRAME_SAMPLES >= conv_sample && opened {
                music_only_false_opens += 1;
            }
        }
    }

    let music_erle_db = erle_db(&mic_raw[conv_sample..], &aec_out[conv_sample..]);

    // 2. Positive control: 10 short voiced double-talk bursts (500 ms each = 10 x "Pause"/"Next")
    //    spaced 1.2 s apart after initial 2.0 s convergence.
    let burst_count = 10usize;
    let pre_conv = sr * 2;
    let stride = (sr * 12) / 10; // 1.2 s per slot
    let burst_len = sr / 2; // 500 ms utterance
    let pos_total = pre_conv + burst_count * stride + sr;
    let pos_music = synth_music_16k(pos_total, 0xDEAD_BEEF);

    let echo_only = VirtualAcousticRoom::new(profile.clone()).process_frame(&pos_music, &[]);
    let echo_rms = (echo_only[pre_conv..pre_conv + stride]
        .iter()
        .map(|&s| (s as f64) * (s as f64))
        .sum::<f64>()
        / stride as f64)
        .sqrt()
        .max(1.0);

    let mut near = vec![0i16; pos_total];
    let mut burst_windows = Vec::with_capacity(burst_count);
    for b in 0..burst_count {
        let start = pre_conv + b * stride;
        let end = start + burst_len;
        let voice = synth_speech_band_16k(burst_len, 0x4200 + b as u64, 0.8);
        let voice_rms = (voice
            .iter()
            .map(|&s| (s as f64) * (s as f64))
            .sum::<f64>()
            / burst_len as f64)
            .sqrt()
            .max(1.0);
        // Realistic bedside/kitchen near-end voice SER = +3 dB over far-end speaker echo.
        let scale = (echo_rms / voice_rms) * 1.4125;
        for (dst, &s) in near[start..end].iter_mut().zip(voice.iter()) {
            *dst = (s as f64 * scale).round().clamp(-32768.0, 32767.0) as i16;
        }
        burst_windows.push((start, end + (sr * 3) / 10));
    }

    let mut room2 = VirtualAcousticRoom::new(profile);
    let mut aec2 = Aec3::new(CAPTURE_RATE).expect("init WebRTC AEC3 positive");
    let mut gate2 = WakeVadGate::new();
    let mut detected = vec![false; burst_count];
    let mut pos_aec_out = Vec::with_capacity(pos_total);
    vad_buf.clear();

    for (idx, far_frame) in pos_music.chunks_exact(FRAME_SAMPLES).enumerate() {
        let offset = idx * FRAME_SAMPLES;
        let near_frame = &near[offset..offset + FRAME_SAMPLES];
        let mut mic = room2.process_frame(far_frame, near_frame);
        aec2.process_frame(far_frame, &mut mic, Some(40))
            .expect("process AEC3 positive frame");
        pos_aec_out.extend_from_slice(&mic);
        vad_buf.extend_from_slice(&mic);
        if vad_buf.len() >= FRAME_SAMPLES * 2 {
            let opened = gate2.feed(&vad_buf[..FRAME_SAMPLES * 2]);
            vad_buf.clear();
            if opened {
                let sample_pos = offset + FRAME_SAMPLES;
                for (b_idx, &(ws, we)) in burst_windows.iter().enumerate() {
                    if sample_pos >= ws && sample_pos <= we {
                        detected[b_idx] = true;
                    }
                }
            }
        }
    }

    let first_start = burst_windows[0].0;
    let first_end = burst_windows[0].0 + burst_len;
    let (near_end_corr, near_end_ret) =
        double_talk_correlation_and_retention(&near[first_start..first_end], &pos_aec_out[first_start..first_end]);

    SnrRoomMetrics {
        label,
        music_erle_db,
        music_only_false_opens,
        double_talk_bursts_detected: detected.into_iter().filter(|&d| d).count(),
        double_talk_bursts_total: burst_count,
        near_end_corr,
        near_end_ret,
    }
}

#[test]
fn u03_media_playing_quick_phrase_snr_benchmark() {
    let m250 = eval_room("thinksmart_75pct_250ms", VirtualRoomProfile::thinksmart_75pct());
    let m500 = eval_room(
        "thinksmart_75pct_reverberant_500ms",
        VirtualRoomProfile::thinksmart_75pct_reverberant(),
    );
    eprintln!("U-03 Benchmark [250ms]: {m250:?}");
    eprintln!("U-03 Benchmark [500ms]: {m500:?}");

    assert!(
        m250.music_erle_db >= 8.0,
        "expected >= 8.0 dB music ERLE in 250ms room, got {:?}",
        m250
    );
    assert!(
        m500.music_erle_db >= 8.0,
        "expected >= 8.0 dB music ERLE in 500ms reverberant room, got {:?}",
        m500
    );
    assert_eq!(
        m250.music_only_false_opens, 0,
        "10.5s 70% music-only negative control must stay 0 false triggers (250ms): {m250:?}"
    );
    assert_eq!(
        m500.music_only_false_opens, 0,
        "10.5s 70% music-only negative control must stay 0 false triggers (500ms): {m500:?}"
    );
    assert!(
        m250.double_talk_bursts_detected >= 9 && m500.double_talk_bursts_detected >= 9,
        "expected >= 90% (9/10) double-talk detection across both rooms; got 250ms={}/10, 500ms={}/10",
        m250.double_talk_bursts_detected,
        m500.double_talk_bursts_detected
    );
}

#[test]
fn mww_stop_word_media_bleed_negative_control_and_snr_gate() {
    let stop_manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../wakewords/en/stop.json");
    assert!(
        stop_manifest.is_file(),
        "missing built-in stop manifest: {}",
        stop_manifest.display()
    );
    let stop_meta = inspect_mww_manifest(&stop_manifest, true).expect("inspect stop.json");
    let spec = WakeSlotSpec {
        meta: stop_meta,
        detector_cfg: DetectorConfig::default(),
        sensitivity: WakeSensitivityLevel::Normal,
    };
    let mut group = MicroWakeWordGroup::new(&[spec]).expect("build MicroWakeWordGroup(stop)");
    assert!(
        group.prefers_pre_agc(),
        "MicroWakeWordGroup must prefer pre-AGC2 audio tap"
    );

    let active_cutoff = |g: &MicroWakeWordGroup| -> f32 {
        g.slot_cutoffs()
            .into_iter()
            .find_map(|(id, c)| (id == "stop").then_some(c))
            .expect("stop slot present")
    };

    // 2026-12-08 Kitchen incident baseline: quiet stop.json base cutoff is 0.800,
    // which a 0.844 media-bleed score would clear in quiet mode.
    let incident_score = 0.844_f32;
    let quiet_cutoff = active_cutoff(&group);
    assert!(
        (quiet_cutoff - 0.80).abs() < 1e-5,
        "expected stop quiet cutoff 0.800, got {quiet_cutoff:.4}"
    );
    assert!(
        incident_score > quiet_cutoff,
        "0.844 incident score triggers under quiet cutoff {quiet_cutoff:.3}"
    );

    // Enabling external media raises stop cutoff by +0.04 (0.800 -> 0.840 <= 0.960)
    // to tighten media bleed without deafening real double-talk; residual 0.844 bleed
    // at -0.3 dB SNR is still rejected by `stop_word_passes_media_gate`.
    group.set_media_playing(true);
    let media_cutoff = active_cutoff(&group);
    assert!(
        (media_cutoff - (quiet_cutoff + MWW_MEDIA_CUTOFF_BOOST)).abs() < 1e-5
            && media_cutoff <= MWW_MEDIA_CUTOFF_CAP + 1e-5,
        "expected raised media cutoff 0.840 (<= 0.960), got {media_cutoff:.4}"
    );
    assert!(
        !stop_word_passes_media_gate(true, -50.4, -50.1, incident_score, media_cutoff),
        "0.844 media-bleed at -0.3 dB SNR must be rejected by media stop gate (cutoff={media_cutoff:.3})"
    );

    // Changing sensitivity while media plays preserves the media boost; stopping playback
    // restores the exact active sensitivity cutoff.
    group.set_sensitivity(WakeSensitivityLevel::More);
    let more_media_cutoff = active_cutoff(&group);
    assert!(
        (more_media_cutoff - (0.76 + MWW_MEDIA_CUTOFF_BOOST)).abs() < 1e-5,
        "More sensitivity under media playback must keep +{MWW_MEDIA_CUTOFF_BOOST:.2} boost (0.800), got {more_media_cutoff:.4}"
    );
    assert!(
        !stop_word_passes_media_gate(true, -50.4, -50.1, incident_score, more_media_cutoff),
        "More sensitivity under media playback must still reject -0.3 dB Kitchen media bleed"
    );
    group.set_media_playing(false);
    assert!(
        (active_cutoff(&group) - 0.76).abs() < 1e-5,
        "set_media_playing(false) must restore exact More sensitivity cutoff 0.760"
    );
    group.set_sensitivity(WakeSensitivityLevel::Normal);
    assert!((active_cutoff(&group) - 0.80).abs() < 1e-5);

    // Closed-loop 12 s 70% music playback -> VirtualAcousticRoom -> WebRTC AEC3 -> MicroWakeWordGroup(stop)
    // with set_media_playing(true): must produce 0 false triggers.
    group.set_media_playing(true);
    group.reset();
    let sr = CAPTURE_RATE as usize;
    let music = synth_music_16k(sr * 12, 0x2026_1208);
    let mut room = VirtualAcousticRoom::new(VirtualRoomProfile::thinksmart_75pct());
    let mut aec = Aec3::new(CAPTURE_RATE).expect("init AEC3");
    let mut at = 0u64;
    let mut false_triggers = 0usize;
    for far_frame in music.chunks_exact(FRAME_SAMPLES) {
        let mut mic = room.process_frame(far_frame, &[]);
        aec.process_frame(far_frame, &mut mic, Some(40))
            .expect("process AEC3 frame");
        if group.feed(&mic, at).expect("feed stop MWW").is_some() {
            false_triggers += 1;
        }
        at += mic.len() as u64;
    }
    assert_eq!(
        false_triggers, 0,
        "stop.tflite under set_media_playing(true) must produce 0 false triggers across 12s music bleed"
    );

    // Pre-AGC media SNR gate: Kitchen incident (-50.4 dBFS vs -50.1 dBFS floor = -0.3 dB SNR)
    // is rejected, while nearby double-talk "stop" (>= +3.0 dB SNR) passes.
    assert!(
        !stop_word_passes_media_snr_gate(true, -50.4, -50.1),
        "2026-12-08 Kitchen incident (-0.3 dB SNR) must be rejected under media playback"
    );
    assert!(
        !stop_word_passes_media_snr_gate(true, -47.2, -50.1),
        "+2.9 dB SNR below 3.0 dB floor must be rejected"
    );
    assert!(
        stop_word_passes_media_snr_gate(true, -50.0 + STOP_WORD_MEDIA_MIN_SNR_DB, -50.0),
        "exact +3.0 dB SNR floor must pass"
    );
    assert!(
        stop_word_passes_media_snr_gate(true, -24.0, -50.1),
        "nearby double-talk 'stop' (+26.1 dB SNR) must pass under media playback"
    );
    assert!(
        stop_word_passes_media_gate(true, -45.0, -46.0, 0.91, 0.84),
        "high-confidence double-talk stop (+0.07 above cutoff, -45 dBFS, +1 dB SNR) must pass"
    );
    assert!(
        stop_word_passes_media_snr_gate(false, -50.4, -50.1),
        "quiet-room stop words (media_playing = false) must bypass media SNR gate"
    );
    assert!(!stop_word_passes_media_snr_gate(true, f32::NAN, -50.1));
    assert!(!stop_word_passes_media_snr_gate(
        true,
        f32::NEG_INFINITY,
        -50.1
    ));
}

#[test]
fn post_agc_detector_stays_on_post_agc_tap_via_feed_with_taps_quiet_room_guard() {
    // 1. Post-AGC detector group (`prefers_pre_agc() == false`) wrapped in WakeManager: must detect
    //    when spoken audio is on post_agc (&frame.samples) even while pre_agc is silent, and must
    //    NOT trigger when audio is only on pre_agc.
    struct PostAgcEnergyGroup {
        triggered: bool,
        stats: WakeStats,
    }
    impl WakeDetectorGroup for PostAgcEnergyGroup {
        fn kind(&self) -> WakeEngineKind {
            WakeEngineKind::External
        }
        fn prefers_pre_agc(&self) -> bool {
            false
        }
        fn feed(
            &mut self,
            samples: &[i16],
            at_samples: u64,
        ) -> Result<Option<WakeDetection>, WakeError> {
            self.stats.samples += samples.len() as u64;
            self.stats.invocations += 1;
            if !self.triggered && Level::of(samples).rms_dbfs > -30.0 {
                self.triggered = true;
                self.stats.detections += 1;
                let end = at_samples + samples.len() as u64;
                return Ok(Some(WakeDetection {
                    id: "stop_custom".into(),
                    phrase: "Stop".into(),
                    engine: WakeEngineKind::External,
                    language_hint: Some("en".into()),
                    score: 0.95,
                    threshold: 0.80,
                    at_samples: end,
                    at: Duration::from_secs_f64(end as f64 / CAPTURE_RATE as f64),
                }));
            }
            Ok(None)
        }
        fn set_sensitivity(&mut self, _sensitivity: WakeSensitivityLevel) {}
        fn reset(&mut self) {
            self.triggered = false;
        }
        fn stats(&self) -> WakeStats {
            self.stats
        }
        fn slot_count(&self) -> usize {
            1
        }
    }

    let make_take = |f0: f32, f1: f32, ms: usize| -> Vec<i16> {
        let n = (CAPTURE_RATE as usize * ms) / 1000;
        let mut out = Vec::with_capacity(n);
        let mut phase = 0.0f32;
        for i in 0..n {
            let t = i as f32 / n as f32;
            let env = (t * std::f32::consts::PI).sin().powf(0.4);
            let syl = 0.4 + 0.6 * (3.0 * std::f32::consts::PI * t).sin().abs();
            let f = f0 + (f1 - f0) * t;
            phase += std::f32::consts::TAU * f / CAPTURE_RATE as f32;
            let s = (phase.sin() + 0.4 * (2.3 * phase).sin()) * 0.7 * env * syl * 0.34;
            out.push((s * 32767.0).clamp(-32767.0, 32767.0) as i16);
        }
        out
    };
    let post_group = PostAgcEnergyGroup {
        triggered: false,
        stats: WakeStats::default(),
    };
    assert!(
        !post_group.prefers_pre_agc(),
        "post-AGC detector group must stay on post-AGC tap (prefers_pre_agc() == false)"
    );

    let meta = WakeModelMeta {
        id: "stop_custom".into(),
        phrase: "Stop".into(),
        engine: WakeEngineKind::External,
        path: PathBuf::new(),
        cluster_paths: Vec::new(),
        language_hint: Some("en".into()),
        user_recorded: true,
        voice_clusters: 1,
        read_only: false,
    };
    let mut mgr = WakeManager::from_groups(
        vec![Box::new(post_group)],
        vec![meta],
        Duration::from_secs(2),
    );

    let mut phrase_stream = vec![0i16; CAPTURE_RATE as usize];
    phrase_stream.extend_from_slice(&make_take(241.0, 922.0, 825));
    phrase_stream.extend(std::iter::repeat_n(0i16, CAPTURE_RATE as usize * 3 / 2));
    let silent_chunk = [0i16; FRAME_SAMPLES];

    // Feed spoken phrase strictly on post_agc while pre_agc is silence -> MUST detect.
    let mut detected_on_post_agc = None;
    for chunk in phrase_stream.chunks_exact(FRAME_SAMPLES) {
        if let Some(det) = mgr
            .feed_with_taps(chunk, &silent_chunk)
            .expect("feed_with_taps post_agc")
        {
            detected_on_post_agc = Some(det);
            break;
        }
    }
    assert!(
        detected_on_post_agc.is_some(),
        "post-AGC group must detect from post_agc (&frame.samples) via feed_with_taps"
    );

    // Feed spoken phrase strictly on pre_agc while post_agc is silence -> MUST NOT detect.
    mgr.reset();
    for chunk in phrase_stream.chunks_exact(FRAME_SAMPLES) {
        let det = mgr
            .feed_with_taps(&silent_chunk, chunk)
            .expect("feed_with_taps pre_agc only");
        assert!(
            det.is_none(),
            "post-AGC group must ignore pre_agc tap when post_agc is silent: {det:?}"
        );
    }

    // 2. End-to-end wake_thread check: stop_manager and snooze_manager route pre_agc_samples to
    //    MicroWakeWord (prefers_pre_agc=true) and frame.samples to post-AGC groups (prefers_pre_agc=false).
    struct TapRecorder {
        kind: WakeEngineKind,
        pre_agc: bool,
        first_samples: Arc<Mutex<Vec<i16>>>,
    }
    impl WakeDetectorGroup for TapRecorder {
        fn kind(&self) -> WakeEngineKind {
            self.kind
        }
        fn prefers_pre_agc(&self) -> bool {
            self.pre_agc
        }
        fn feed(
            &mut self,
            samples: &[i16],
            _at_samples: u64,
        ) -> Result<Option<WakeDetection>, WakeError> {
            if let Some(&first) = samples.first() {
                self.first_samples.lock().unwrap().push(first);
            }
            Ok(None)
        }
        fn set_sensitivity(&mut self, _sensitivity: WakeSensitivityLevel) {}
        fn reset(&mut self) {}
        fn stats(&self) -> WakeStats {
            WakeStats::default()
        }
        fn slot_count(&self) -> usize {
            1
        }
    }

    let stop_mww_tap = Arc::new(Mutex::new(Vec::new()));
    let stop_post_tap = Arc::new(Mutex::new(Vec::new()));
    let snooze_mww_tap = Arc::new(Mutex::new(Vec::new()));
    let snooze_post_tap = Arc::new(Mutex::new(Vec::new()));

    let stop_mgr = WakeManager::from_groups(
        vec![
            Box::new(TapRecorder {
                kind: WakeEngineKind::MicroWakeWord,
                pre_agc: true,
                first_samples: Arc::clone(&stop_mww_tap),
            }),
            Box::new(TapRecorder {
                kind: WakeEngineKind::External,
                pre_agc: false,
                first_samples: Arc::clone(&stop_post_tap),
            }),
        ],
        Vec::new(),
        Duration::from_secs(2),
    );
    let snooze_mgr = WakeManager::from_groups(
        vec![
            Box::new(TapRecorder {
                kind: WakeEngineKind::MicroWakeWord,
                pre_agc: true,
                first_samples: Arc::clone(&snooze_mww_tap),
            }),
            Box::new(TapRecorder {
                kind: WakeEngineKind::External,
                pre_agc: false,
                first_samples: Arc::clone(&snooze_post_tap),
            }),
        ],
        Vec::new(),
        Duration::from_secs(2),
    );

    let (tx, rx) = mpsc::sync_channel(8);
    let post_samples: Arc<[i16]> = vec![333i16; FRAME_SAMPLES].into();
    let pre_samples: Arc<[i16]> = vec![77i16; FRAME_SAMPLES].into();
    let post_level = Level::of(&post_samples);
    let pre_level = Level::of(&pre_samples);
    for idx in 0..4u64 {
        tx.send(WakeCaptureFrame {
            frame: CaptureFrame {
                samples: Arc::clone(&post_samples),
                index: idx,
                level: post_level,
            },
            pre_agc_samples: Arc::clone(&pre_samples),
            pre_agc_level: pre_level,
            coherence: 1.0,
            tdoa_samples: 0.0,
            mvdr_suppression_db: 0.0,
            speech_gate: None,
        })
        .unwrap();
    }
    drop(tx);

    let mic = Arc::new(MicControl::default());
    mic.set(MicMode::Wake);
    mic.set_stop_listening(true);
    mic.set_snooze_listening(true);
    let (core_tx, _core_rx) = mpsc::channel();
    spawn_manager_wake(
        rx,
        None,
        Some(stop_mgr),
        Some(snooze_mgr),
        Duration::from_secs(2),
        mic,
        core_tx,
        None,
        Arc::new(Mutex::new(None)),
    )
    .expect("spawn wake thread")
    .join()
    .expect("join wake thread");

    assert_eq!(*stop_mww_tap.lock().unwrap(), vec![77i16; 4]);
    assert_eq!(*stop_post_tap.lock().unwrap(), vec![333i16; 4]);
    assert_eq!(*snooze_mww_tap.lock().unwrap(), vec![77i16; 4]);
    assert_eq!(*snooze_post_tap.lock().unwrap(), vec![333i16; 4]);
}
