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
