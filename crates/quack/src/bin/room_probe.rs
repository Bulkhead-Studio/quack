// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Offline, silent room evaluator. One bounded PCM record in, one counter
//! report out. Each record starts a fresh detector, with no device access.
//! A speech candidate is not an accepted wake or an addressed request.

use audio::{NeuralVad, VadConfig};
use quack::wake_thread::WakeVadGate;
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

fn measure(input: &[i16], mut wake: Option<&mut Wake>) -> Result<Value, String> {
    let mut speech = NeuralVad::new(VadConfig::for_speaking_barge_in());
    let mut media = NeuralVad::new(VadConfig::for_media_barge_in());
    let mut listen = NeuralVad::new(VadConfig::default());
    let mut gate = WakeVadGate::new();
    let (mut barge_ms, mut media_ms, mut follow_ms) = (None, None, None);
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
        let v = speech.feed_during_playback(frame);
        let m = media.feed_during_playback(frame);
        let l = listen.feed(frame);
        gate.feed(frame);
        if end <= pad {
            continue;
        }
        if v.barge_in_triggered {
            barge_ms.get_or_insert(at);
        }
        if m.barge_in_triggered {
            media_ms.get_or_insert(at);
        }
        if l.followup_speech_triggered {
            follow_ms.get_or_insert(at);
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
    Ok(
        json!({"barge_ms":barge_ms, "media_ms":media_ms,"follow_ms":follow_ms,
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
    let mut wake = match args.as_slice() {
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
        writeln!(writer, "{}", measure(&samples, wake.as_mut())?).map_err(|_| "write")?;
        writer.flush().map_err(|_| "flush")?;
    }
    Ok(())
}

#[test]
fn silence_has_neither_activity_nor_a_fabricated_wake_result() {
    let row = measure(&[0; 16000], None).unwrap();
    for name in ["barge_ms", "media_ms", "follow_ms", "wake_hits"] {
        assert!(row[name].is_null());
    }
    for name in ["wake_gate_ms", "voiced_ms", "streak_ms", "windows"] {
        assert_eq!(row[name], 0);
    }
}
