// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! U-03 Empirical SNR Benchmark for `MediaPlaying` quick phrases (`"Pause"` / `"Next"`).
//!
//! Runs closed-loop `VirtualAcousticRoom` (`thinksmart_75pct` 250 ms & `thinksmart_75pct_reverberant`
//! 500 ms RT60) -> WebRTC `Aec3` -> production [`quack::wake_thread::WakeVadGate`] under 70% playback:
//! 1. **Negative control (>= 10 s music-only):** verifies false triggers stay 0 and logs post-AEC3 ERLE.
//! 2. **Positive control (10 short voiced double-talk bursts):** measures detection rate across rooms.

#![cfg(any(feature = "webrtc", feature = "webrtc-system"))]

use audio::virtual_room::{
    VirtualAcousticRoom, VirtualRoomProfile, double_talk_correlation_and_retention, erle_db,
    synth_broadband_jet_16k, synth_speech_band_16k,
};
use audio::{Aec3, CAPTURE_RATE, FRAME_SAMPLES};
use quack::wake_thread::WakeVadGate;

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
