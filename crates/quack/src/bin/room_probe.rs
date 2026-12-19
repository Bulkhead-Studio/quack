// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Offline, silent room evaluator. One bounded PCM record in, one counter
//! report out. Each record starts a fresh detector, with no device access.
//! A speech candidate is not an accepted wake or an addressed request.

use audio::VadConfig;
use quack::room_vad::{FOLLOWUP_RING_FRAMES, RoomVad, followup_frames};
use quack::wake_thread::WakeVadGate;
use quack_agent::duplex::{CONVERSATION_FOLLOWUP_SPEECH_CONFIRM_MS, FOLLOWUP_SPEECH_CONFIRM_MS};
use serde_json::{Value, json};
use std::io::{Read, Write};
use wakeword::whisper_wake::WHISPER_WAKE_WINDOW_SAMPLES;
use wakeword::{WakeSensitivityLevel, WhisperPhraseProbe, WhisperWakeSyncEvaluator};

const FRAME: usize = 320;
const MAX_SAMPLES: usize = 16_000 * 30;
struct Wake {
    encoder: WhisperWakeSyncEvaluator,
    probes: Vec<WhisperPhraseProbe>,
}
impl Wake {
    fn open(root: &std::path::Path, ort: &std::path::Path) -> Result<Self, String> {
        let encoder =
            WhisperWakeSyncEvaluator::open(&root.join("tiny-encoder.int8.onnx"), Some(ort), 4)?;
        let probes = ["hey_quack", "shalom_quack", "privet_kvak"]
            .iter()
            .map(|name| {
                WhisperPhraseProbe::load(&root.join("presets").join(format!("{name}.qwake")))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { encoder, probes })
    }
}

fn measure(input: &[i16], mut wake: Option<&mut Wake>, baseline: bool) -> Result<Value, String> {
    let open = if baseline {
        RoomVad::without_runtime
    } else {
        RoomVad::new
    };
    let mut speech = open(VadConfig::for_speaking_barge_in());
    let mut media = open(VadConfig::for_media_barge_in());
    let mut listen = open(VadConfig::for_speaking_barge_in());
    let detector = speech.detector();
    let mut gate = WakeVadGate::new();
    let (mut barge_ms, mut media_ms, mut follow_ms) = (None, None, None);
    let (mut conversation_ms, mut post_media_ms) = (None, None);
    let (mut conversation_trim_ms, mut post_media_trim_ms) = (None, None);
    let mut candidates = std::collections::VecDeque::with_capacity(FOLLOWUP_RING_FRAMES);
    let (mut gate_ms, mut voice_ms, mut peak_streak) = (0, 0, 0);
    let mut hits = [false; 3];
    let mut evaluated = 0;
    // An established, quiet room before the clip. The simulated speaker is
    // already past its grace period. Input represents residual near-end PCM.
    let pad = WHISPER_WAKE_WINDOW_SAMPLES;
    let mut samples = vec![0i16; pad];
    samples.extend_from_slice(input);
    samples.resize(samples.len().div_ceil(FRAME) * FRAME + 16_000, 0);
    for (i, frame) in samples.chunks_exact(FRAME).enumerate() {
        let end = (i + 1) * FRAME;
        let at = end.saturating_sub(pad) / 16;
        let v = speech.feed_armed(frame, true);
        let m = media.feed_media_barge_in(frame);
        let l = listen.feed_followup(frame, false);
        gate.feed(frame);
        if end <= pad {
            continue;
        }
        if candidates.len() == FOLLOWUP_RING_FRAMES {
            candidates.pop_front();
        }
        candidates.push_back(listen.followup_candidate());
        let discarded_ms =
            || at.saturating_sub(20 * followup_frames(candidates.iter().copied(), true));
        if v.barge_in_triggered {
            barge_ms.get_or_insert(at);
        }
        if m.barge_in_triggered {
            media_ms.get_or_insert(at);
        }
        if l.followup_speech_triggered {
            follow_ms.get_or_insert(at);
        }
        if l.sustained_speech_ms >= CONVERSATION_FOLLOWUP_SPEECH_CONFIRM_MS {
            conversation_ms.get_or_insert(at);
            conversation_trim_ms.get_or_insert_with(discarded_ms);
        }
        if l.sustained_speech_ms >= FOLLOWUP_SPEECH_CONFIRM_MS {
            post_media_ms.get_or_insert(at);
            post_media_trim_ms.get_or_insert_with(discarded_ms);
        }
        peak_streak = peak_streak.max(v.barge_in_streak_ms);
        if end <= pad + input.len() {
            gate_ms += 20 * usize::from(gate.neural_speech_active());
            voice_ms += 20 * usize::from(listen.last_chunk_voiced());
        }
        // Fixed 200 ms hop, including the post-speech tail. Score even when
        // the wake gate is closed so quiet decoys aren't excluded. This is
        // a synchronous probe score, not a count of actual wake dispatches.
        if let Some(w) = wake.as_deref_mut()
            && at.is_multiple_of(200)
        {
            let scores = w.encoder.score_probes(
                &samples[end - pad..end],
                &w.probes,
                WakeSensitivityLevel::Normal,
                false,
            )?;
            for (hit, (_, score, threshold, _, _)) in hits.iter_mut().zip(scores) {
                if !score.is_finite() || !threshold.is_finite() {
                    return Err("non-finite wake score".into());
                }
                *hit |= score >= threshold;
            }
            evaluated += 1;
        }
    }
    if [speech.detector(), media.detector(), listen.detector()]
        .iter()
        .any(|&d| d != detector)
    {
        return Err("detector changed mid-record".into());
    }
    Ok(
        json!({"detector":detector,"media_detector":media.detector(),"barge_ms":barge_ms, "media_ms":media_ms,"follow_ms":follow_ms,
        "conversation_ms": conversation_ms, "post_media_ms": post_media_ms,
        "conversation_trim_ms":conversation_trim_ms, "post_media_trim_ms":post_media_trim_ms,
        "wake_gate_ms":gate_ms,"voiced_ms":voice_ms,"streak_ms":peak_streak,
        "windows":evaluated,"wake_hits":wake.is_some().then_some(hits)}),
    )
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(_) => {
            eprintln!("room probe failed: check the PCM stream and optional local wake pack");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let baseline = args.first().is_some_and(|s| s == "--earshot");
    let mut wake = match &args[usize::from(baseline)..] {
        [] => None,
        [pack, lib] => Some(Wake::open(pack.as_ref(), lib.as_ref())?),
        _ => return Err("expected pack and runtime".into()),
    };
    let mut reader = std::io::stdin().lock();
    let mut writer = std::io::stdout().lock();
    loop {
        let mut size = [0; 4];
        if reader.read(&mut size[..1]).map_err(|_| "read")? == 0 {
            break;
        }
        reader.read_exact(&mut size[1..]).map_err(|_| "length")?;
        let count = u32::from_le_bytes(size) as usize;
        if !(1..=MAX_SAMPLES).contains(&count) {
            return Err("invalid length".into());
        }
        let mut bytes = vec![0; count * 2];
        reader.read_exact(&mut bytes).map_err(|_| "pcm")?;
        let samples: Vec<_> = bytes
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        writeln!(writer, "{}", measure(&samples, wake.as_mut(), baseline)?).map_err(|_| "write")?;
        writer.flush().map_err(|_| "flush")?;
    }
    Ok(())
}

#[test]
fn silence_has_neither_activity_nor_a_fabricated_wake_result() {
    let row = measure(&[0; 16000], None, false).unwrap();
    for name in [
        "barge_ms",
        "media_ms",
        "follow_ms",
        "conversation_ms",
        "post_media_ms",
        "wake_hits",
    ] {
        assert!(row[name].is_null());
    }
    for name in ["wake_gate_ms", "voiced_ms", "streak_ms", "windows"] {
        assert_eq!(row[name], 0);
    }
}
