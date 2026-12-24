// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Device-free, file-backed double talk through the real render reference,
//! two independent AEC3 channels, spatial processor, AGC2 and VAD.
//! Far-only playback must stay uninterrupted before a second voice enters.

use super::*;
use audio::{
    Aec3, AecRefBus, Agc, CAPTURE_RATE, Decimator48To16, DualMicSpatialProcessor, FRAME_SAMPLES,
    SpatialConfig, VirtualSpatialKitchen,
};

fn phrase() -> Vec<i16> {
    let wav = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/e2e-okay-alfred-what-time.wav");
    hound::WavReader::open(wav)
        .unwrap()
        .samples::<i16>()
        .map(Result::unwrap)
        .collect()
}

fn score_mode(
    vad: &mut RoomVad,
    rt60: u32,
    gain: f32,
    double_talk: bool,
    media_mode: bool,
) -> Option<usize> {
    let audio = phrase();
    let room = VirtualSpatialKitchen::thinksmart_kitchen();
    let total = 4 * CAPTURE_RATE as usize;
    let onset = 5 * CAPTURE_RATE as usize / 2;
    // Different utterances from the same fixture. A full-scale assistant
    // simulates a loud reply. Reference and mic use the same 48→16 kHz FIR.
    let render: Vec<_> = audio[36 * 1600..46 * 1600]
        .iter()
        .cycle()
        .take(total)
        .flat_map(|&s| [s; 6])
        .collect();
    let mut direct = Vec::with_capacity(total);
    Decimator48To16::new(48000).push_interleaved_channel_i16(&render, 2, 0, &mut direct);
    let (el, er) = room.render_asymmetric_speaker_echo(&direct, rt60, 0x4556);
    let mut spoken = vec![0.; total];
    if double_talk {
        for (slot, s) in spoken[onset..].iter_mut().zip(&audio[66 * 1600..74 * 1600]) {
            *slot = *s as f32 * gain / 32768.;
        }
    }
    let (nl, nr) = room.place_point_source(&spoken, -45.);
    let bus = AecRefBus::new(48000);
    let mut dec = Decimator48To16::new(48000);
    let (mut l, mut r) = (
        Aec3::new(CAPTURE_RATE).unwrap(),
        Aec3::new(CAPTURE_RATE).unwrap(),
    );
    let mut spatial = DualMicSpatialProcessor::with_config(SpatialConfig::default());
    let mut agc = Agc::new(CAPTURE_RATE).unwrap();
    let sample = |x: f32| (x * 32768.).round().clamp(-32768., 32767.) as i16;
    let grace = if media_mode {
        quack_agent::duplex::FollowupPolicy::default()
            .media_barge_in_grace
            .as_millis() as usize
    } else {
        quack_agent::duplex::FollowupPolicy::default()
            .speaking_barge_in_grace
            .as_millis() as usize
    };
    vad.reset();
    for start in (0..total).step_by(FRAME_SAMPLES) {
        bus.push_playback(
            &render[start * 6..(start + FRAME_SAMPLES) * 6],
            2,
            true,
            Some(1920),
            &mut dec,
        );
        let mut left: [i16; FRAME_SAMPLES] =
            std::array::from_fn(|i| sample(el[start + i] + nl[start + i]));
        let mut right: [i16; FRAME_SAMPLES] =
            std::array::from_fn(|i| sample(er[start + i] + nr[start + i]));
        let active =
            Aec3::process_stereo_if_active(&mut l, &mut r, &mut left, &mut right, &bus).unwrap();
        assert!(active);
        let mut out = [0; FRAME_SAMPLES];
        spatial.process_stereo_16k_into(&left, &right, false, active, &mut out);
        agc.process(&mut out).unwrap();
        let upd = if start / 16 < grace {
            continue;
        } else if media_mode {
            vad.feed_media_barge_in(&out)
        } else {
            vad.feed_armed(&out, true)
        };
        if upd.barge_in_triggered {
            return Some((start + FRAME_SAMPLES) / 16);
        }
    }
    None
}

fn score(vad: &mut RoomVad, rt60: u32, gain: f32, double_talk: bool) -> Option<usize> {
    score_mode(vad, rt60, gain, double_talk, false)
}

#[test]
fn far_end_speech_never_interrupts_but_overlapping_near_speech_does() {
    let mut vad = RoomVad::new(VadConfig::for_speaking_barge_in());
    for rt60 in [250, 500] {
        assert_eq!(
            score(&mut vad, rt60, 0., false),
            None,
            "far-end only, RT60={rt60}"
        );
        let hit = score(&mut vad, rt60, 0.5, true);
        assert!(
            hit.is_some_and(|ms| (2500..=3450).contains(&ms)),
            "double talk, RT60={rt60}, hit={hit:?}"
        );
    }
}

#[test]
fn media_barge_in_blocks_far_end_playback_and_triggers_on_quiet_room_near_speech() {
    let mut vad = RoomVad::new(VadConfig::for_media_barge_in());
    assert!(vad.is_recurrent(), "media barge-in double-talk test requires Silero");
    for rt60 in [250, 500] {
        assert_eq!(
            score_mode(&mut vad, rt60, 0., false, true),
            None,
            "media far-end only must not self-interrupt, RT60={rt60}"
        );
        let hit = score_mode(&mut vad, rt60, 0.5, true, true);
        assert!(
            hit.is_some_and(|ms| (2500..=3550).contains(&ms)),
            "quiet-room media barge-in must detect overlapping near speech without noisy-room wipes, RT60={rt60}, hit={hit:?}"
        );
    }
}

#[test]
fn noisy_kitchen_60ms_mid_word_dip_triggers_under_320ms_while_pure_noise_stays_silent() {
    let mut vad = RoomVad::new(VadConfig::for_speaking_barge_in());
    assert!(
        vad.is_recurrent(),
        "noisy-room mid-word dip test requires Silero"
    );

    // Deterministic -34 dBFS broadband kitchen noise (RMS = 654 / 32768 ~= -34.0 dBFS).
    let mut rng: u64 = 0x2026_1223_cafe_babe;
    let mut next_noise_frame = || -> [i16; FRAME_SAMPLES] {
        std::array::from_fn(|_| {
            rng ^= rng >> 12;
            rng ^= rng << 25;
            rng ^= rng >> 27;
            let u = ((rng.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 40) as f32
                / (1u64 << 24) as f32)
                * 2.0
                - 1.0;
            (u * 1135.0).round().clamp(-32768.0, 32767.0) as i16
        })
    };

    // 1. Prime ambient kitchen noise floor naturally (~-34 dBFS -> noisy_room = true).
    for _ in 0..100 {
        let frame = next_noise_frame();
        let _ = vad.feed(&frame);
    }
    let floor = vad.noise_floor_dbfs();
    assert!(
        (-36.5..=-31.0).contains(&floor),
        "expected primed kitchen floor near -34 dBFS, got {floor:.2}"
    );

    // 2. Negative control: 2.0 s of pure -34 dBFS kitchen noise under armed TTS playback
    //    must produce 0 false barge-in triggers.
    for idx in 0..100 {
        let frame = next_noise_frame();
        let upd = vad.feed_armed(&frame, true);
        assert!(
            !upd.barge_in_triggered,
            "pure -34 dBFS kitchen noise must never trigger barge-in (frame {idx})"
        );
    }

    // 3. Extract the longest contiguous voiced run (`> -26 dBFS`, >= 340 ms) from the real speech
    //    fixture, scale to -18 dBFS, and inject a 60 ms (3 x 20 ms) mid-word AEC3 double-talk
    //    attenuation dip at 120..180 ms (speech dipped 6.5 dB to -24.5 dBFS over -34 dBFS
    //    kitchen noise, above the -26 dBFS adaptive floor while stressing Silero confidence).
    //    Evidence must survive and trigger <= 320 ms.
    let audio = phrase();
    let all_frames: Vec<&[i16]> = audio.chunks_exact(FRAME_SAMPLES).collect();
    let (mut best_start, mut best_len) = (0usize, 0usize);
    let (mut cur_start, mut cur_len) = (0usize, 0usize);
    for (idx, c) in all_frames.iter().enumerate() {
        if Level::of(c).rms_dbfs > -26.0 {
            if cur_len == 0 {
                cur_start = idx;
            }
            cur_len += 1;
            if cur_len > best_len {
                best_start = cur_start;
                best_len = cur_len;
            }
        } else {
            cur_len = 0;
        }
    }
    assert!(
        best_len >= 16,
        "expected >= 320 ms contiguous voiced run in speech fixture, got {} ms",
        best_len * 20
    );
    let active_frames = &all_frames[best_start..best_start + best_len];
    let scale_to_dbfs = |src: &[i16], target_dbfs: f64| -> [i16; FRAME_SAMPLES] {
        let sq: f64 = src.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        let cur = (sq / src.len().max(1) as f64).sqrt().max(1.0);
        let target = 10.0f64.powf(target_dbfs / 20.0) * 32768.0;
        let gain = target / cur;
        std::array::from_fn(|i| (f64::from(src[i]) * gain).round().clamp(-32768.0, 32767.0) as i16)
    };

    let mut hit_ms = None;
    let mut speech_idx = 0usize;
    for tick in 0..25usize {
        let noise = next_noise_frame();
        let in_60ms_dip = (6..9).contains(&tick);
        let speech = scale_to_dbfs(
            active_frames[speech_idx % active_frames.len()],
            if in_60ms_dip { -24.5 } else { -18.0 },
        );
        speech_idx += 1;
        let frame: [i16; FRAME_SAMPLES] =
            std::array::from_fn(|i| speech[i].saturating_add(noise[i]));
        let upd = vad.feed_armed(&frame, true);
        if upd.barge_in_triggered {
            hit_ms = Some((tick + 1) * 20);
            break;
        }
    }
    let ms = hit_ms.expect(
        "foreground speech with a 60 ms mid-word AEC3 dip in -34 dBFS kitchen noise must trigger barge-in",
    );
    assert!(
        ms <= 320,
        "60 ms mid-word dip must preserve evidence and trigger <= 320 ms, got {ms} ms"
    );
}

/// Empirical Silero v6.3 long-silence and residual-playback drift audit (Issue #86).
///
/// Feeds 0 s (baseline), 15 s, 60 s, and 120 s of continuous `-50 dBFS` room bed and `-20 dBFS`
/// broadband residual playback through live `SileroVad` (`RoomVad`) before injecting a real
/// double-talk speech burst. Asserts 0 false triggers across every soak and `<= 400 ms` barge-in
/// trigger latency so any LSTM recurrent-state drift is caught deterministically at `0 dB`.
#[test]
fn silero_v6_3_long_silence_and_residual_playback_soak_preserves_barge_in_under_400ms() {
    let audio = phrase();
    let all_frames: Vec<&[i16]> = audio.chunks_exact(FRAME_SAMPLES).collect();
    let (mut best_start, mut best_len) = (0usize, 0usize);
    let (mut cur_start, mut cur_len) = (0usize, 0usize);
    for (idx, c) in all_frames.iter().enumerate() {
        if Level::of(c).rms_dbfs > -26.0 {
            if cur_len == 0 {
                cur_start = idx;
            }
            cur_len += 1;
            if cur_len > best_len {
                best_start = cur_start;
                best_len = cur_len;
            }
        } else {
            cur_len = 0;
        }
    }
    assert!(
        best_len >= 16,
        "need >= 320 ms real speech burst, got {} ms",
        best_len * 20
    );
    let speech_frames = &all_frames[best_start..best_start + best_len];
    let scale_frame = |src: &[i16], target_dbfs: f64| -> [i16; FRAME_SAMPLES] {
        let sq: f64 = src.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        let cur = (sq / src.len().max(1) as f64).sqrt().max(1.0);
        let target = 10.0f64.powf(target_dbfs / 20.0) * 32768.0;
        let gain = target / cur;
        std::array::from_fn(|i| (f64::from(src[i]) * gain).round().clamp(-32768.0, 32767.0) as i16)
    };

    let make_noise = |seed: u64, target_dbfs: f64| {
        let mut rng = seed;
        // Uniform [-1, 1] has RMS = 1/sqrt(3); scale peak so RMS matches target_dbfs.
        let peak = 10.0f64.powf(target_dbfs / 20.0) * 32768.0 * 3.0f64.sqrt();
        move || -> [i16; FRAME_SAMPLES] {
            std::array::from_fn(|_| {
                rng ^= rng >> 12;
                rng ^= rng << 25;
                rng ^= rng >> 27;
                let u = ((rng.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 40) as f64
                    / (1u64 << 24) as f64)
                    * 2.0
                    - 1.0;
                (u * peak).round().clamp(-32768.0, 32767.0) as i16
            })
        }
    };

    let mut vad_tts = RoomVad::new(VadConfig::for_speaking_barge_in());
    let mut vad_media = RoomVad::new(VadConfig::for_media_barge_in());
    assert!(vad_tts.is_recurrent() && vad_media.is_recurrent(), "audit requires Silero v6.3");

    for (label, media_mode, bed_dbfs, speech_dbfs) in [
        ("room_bed_-50dbfs_tts", false, -50.0, -18.0),
        ("room_bed_-50dbfs_media", true, -50.0, -18.0),
        ("residual_-20dbfs_media", true, -20.0, -10.0),
    ] {
        let vad = if media_mode { &mut vad_media } else { &mut vad_tts };
        for soak_secs in [0usize, 15, 60, 120] {
            vad.reset();
            vad.seed_noise_floor_dbfs(-50.0);
            let mut next_bed = make_noise(0x51e0_0001u64 ^ (soak_secs as u64), bed_dbfs);

            // Feed soak_secs of continuous room bed / residual playback (50 frames/sec @ 20 ms).
            let soak_frames = soak_secs * 50;
            let mut soak_false_triggers = 0usize;
            for _ in 0..soak_frames {
                let frame = next_bed();
                let upd = if media_mode {
                    vad.feed_media_barge_in(&frame)
                } else {
                    vad.feed_armed(&frame, true)
                };
                if upd.barge_in_triggered {
                    soak_false_triggers += 1;
                }
            }
            assert_eq!(
                soak_false_triggers, 0,
                "{label} soak={soak_secs}s produced {soak_false_triggers} false triggers"
            );

            // Inject real speech burst over the same bed and measure trigger latency & peak prob.
            let mut hit_ms = None;
            let mut peak_prob: f32 = 0.0;
            for tick in 0..30usize {
                let bed = next_bed();
                let sp = scale_frame(speech_frames[tick % speech_frames.len()], speech_dbfs);
                let mixed: [i16; FRAME_SAMPLES] =
                    std::array::from_fn(|i| sp[i].saturating_add(bed[i]));
                let upd = if media_mode {
                    vad.feed_media_barge_in(&mixed)
                } else {
                    vad.feed_armed(&mixed, true)
                };
                peak_prob = peak_prob.max(upd.peak_prob);
                if upd.barge_in_triggered {
                    hit_ms = Some((tick + 1) * 20);
                    break;
                }
            }
            eprintln!(
                "silero_v6_3_soak scenario={label} soak_secs={soak_secs} hit_ms={hit_ms:?} peak_prob={peak_prob:.4}"
            );
            let ms = hit_ms.unwrap_or_else(|| {
                panic!("{label} soak={soak_secs}s failed to trigger barge-in (peak_prob={peak_prob:.4})")
            });
            assert!(
                ms <= 400,
                "{label} soak={soak_secs}s exceeded 400 ms barge-in target: {ms} ms (peak_prob={peak_prob:.4})"
            );
        }
    }
}
