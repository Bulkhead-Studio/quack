// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Screen sound effects on the appliance before they can become durable
//! recordings. Never feed these frames into capture, wake, or live VAD.
//! Reuse the embedded Silero weights with independent recurrent state.

use quack_agent::sounds_pipeline::{SoundCreateFailure, validate_audio_bytes};

/// Shared by the Sounds player and the clue decoder. Inspect and decode
/// one byte buffer so replacing a file cannot change it between those steps.
pub(super) fn load(path: &std::path::Path) -> Result<std::sync::Arc<audio::Clip>, String> {
    let bytes = quack_agent::sounds_pipeline::read_sound_effect(path)?;
    if bytes.starts_with(b"RIFF") {
        audio::Clip::from_wav_bytes(&bytes)
    } else {
        audio::Clip::from_opus_or_ogg(&bytes)
    }
    .map_err(|_| "recording decode failed".into())
}

pub(super) fn check(bytes: &[u8]) -> Result<(), SoundCreateFailure> {
    use SoundCreateFailure::{AudioDecodeFailed, AudioReviewUnavailable, AudioSpeechDetected};
    validate_audio_bytes(bytes).map_err(|_| AudioDecodeFailed)?;
    let samples = audio::Clip::decode_for_speech(bytes).map_err(|_| AudioDecodeFailed)?;
    if samples.is_empty() || samples.len() > 16_000 * 5 {
        return Err(AudioDecodeFailed);
    }
    // Require strong evidence over 192 of 320 ms. Consonants and stops
    // can break a consecutive streak even within a single spoken word.
    let mut detector = wakeword::SileroVad::open(None).map_err(|_| AudioReviewUnavailable)?;
    let mut speech = 0_u16;
    for chunk in samples.chunks(512) {
        let mut frame = [0; 512];
        frame[..chunk.len()].copy_from_slice(chunk);
        let p = detector.predict(&frame).ok_or(AudioReviewUnavailable)?;
        speech = ((speech << 1) | u16::from(p >= 0.995)) & 0x03ff;
        if speech.count_ones() >= 6 {
            return Err(AudioSpeechDetected);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_human_speech_without_muting_animal_whistles() {
        let clear = include_bytes!("../../../quack-agent/assets/sounds/marmot.wav");
        for (label, words) in [
            (
                "amy-hey-alfred",
                include_bytes!("../../../wakeword/fixtures/alfred/amy_hey_alfred.wav").as_slice(),
            ),
            (
                "lessac-hey-alfred",
                include_bytes!("../../../wakeword/fixtures/alfred/lessac_hey_alfred.wav").as_slice(),
            ),
            (
                "paola-hey-alfred",
                include_bytes!("../../../wakeword/fixtures/alfred/paola_hey_alfred.wav").as_slice(),
            ),
        ] {
            assert_eq!(
                check(words),
                Err(SoundCreateFailure::AudioSpeechDetected),
                "{label}"
            );
            assert_eq!(check(clear), Ok(()));
        }
        assert_eq!(
            check(b"not a recording"),
            Err(SoundCreateFailure::AudioDecodeFailed)
        );
    }
}
