// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Decode Ogg sound-pack assets using Symphonia's demuxer and Rust audio decoders.

use std::sync::Arc;

use symphonia::core::codecs::audio::well_known::{CODEC_ID_OPUS, CODEC_ID_VORBIS};
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as DecodeError;
use symphonia::core::formats::{FormatReader, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::default::{codecs::VorbisDecoder, formats::OggReader};
use symphonia_opus::OpusDecoder;

use crate::{Clip, Error};

pub(crate) fn decode(source: Box<dyn MediaSource + '_>) -> Result<Arc<Clip>, Error> {
    let media = MediaSourceStream::new(source, Default::default());
    let mut format = OggReader::try_new(media, Default::default()).map_err(decode_error)?;
    let (track_id, params) = format
        .default_track(TrackType::Audio)
        .and_then(|track| Some((track.id, track.codec_params.as_ref()?.audio()?)))
        .ok_or_else(|| Error::Unsupported("Ogg contains no audio track".into()))?;
    let options = AudioDecoderOptions::default();
    let opus = params.codec == CODEC_ID_OPUS;
    let mut pre_skip = 0;
    let mut decoder: Box<dyn AudioDecoder> = match params.codec {
        CODEC_ID_OPUS => {
            let decoder = OpusDecoder::try_new(params, &options).map_err(decode_error)?;
            pre_skip = usize::from(decoder.pre_skip());
            Box::new(decoder)
        }
        CODEC_ID_VORBIS => {
            Box::new(VorbisDecoder::try_new(params, &options).map_err(decode_error)?)
        }
        _ => {
            return Err(Error::Unsupported(
                "Ogg audio must be Opus or Vorbis".into(),
            ));
        }
    };
    let rate = decoder
        .codec_params()
        .sample_rate
        .ok_or_else(|| Error::Unsupported("Ogg audio has no sample rate".into()))?;

    let mut interleaved = Vec::<i16>::new();
    let mut mono = Vec::new();
    while let Some(packet) = format.next_packet().map_err(decode_error)? {
        if packet.track_id != track_id {
            continue;
        }
        let decoded = decoder.decode(&packet).map_err(decode_error)?;
        let channels = decoded.spec().channels().count();
        decoded.copy_to_vec_interleaved(&mut interleaved);
        let frames = interleaved.chunks_exact(channels);
        // Vorbis applies the demuxer's trim in its decoder. The Opus decoder returns
        // complete packets, so apply the pre-skip and final granule trim here.
        let (skip, trim_end) = if opus {
            let skip = pre_skip.min(frames.len());
            pre_skip -= skip;
            (skip, packet.trim_end.get() as usize)
        } else {
            (0, 0)
        };
        let keep = frames.len().saturating_sub(skip).saturating_sub(trim_end);
        mono.extend(frames.skip(skip).take(keep).map(|frame| {
            let sum = frame.iter().map(|&sample| i32::from(sample)).sum::<i32>();
            (sum / channels as i32) as i16
        }));
    }
    if mono.is_empty() {
        return Err(Error::Unsupported("Ogg audio contains no samples".into()));
    }
    Clip::from_pcm(&mono, rate)
}

fn decode_error(err: DecodeError) -> Error {
    match err {
        DecodeError::IoError(err) => Error::Io(err),
        err => Error::Unsupported(format!("Ogg audio: {err}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn ogg_clips_decode_to_click_free_48_khz_pcm() {
        // Both are synthetic 180 ms, 500 Hz tones with a nonzero initial phase.
        // The Opus source is 48 kHz stereo and the Vorbis source is 22.05 kHz mono.
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
        for name in ["clip-tone.opus", "clip-tone.ogg"] {
            let path = fixtures.join(name);
            let clip = Clip::from_file(&path).unwrap();
            let bytes = std::fs::read(path).unwrap();
            assert_eq!(clip, Clip::from_opus_or_ogg(&bytes).unwrap());
            let samples = &clip.samples;
            assert_eq!(samples.len(), 8_640, "{name}");
            assert_eq!(samples[0], 0);
            assert_eq!(samples[8_639], 0);
            let onset = samples[..96]
                .iter()
                .map(|s| s.unsigned_abs())
                .max()
                .unwrap();
            assert!(onset < 500, "{name} peaks at {onset} counts in 2 ms");
            let middle = &samples[1_920..6_720];
            let crossings = middle.windows(2).filter(|w| w[0] <= 0 && w[1] > 0).count();
            assert!(
                (49..=51).contains(&crossings),
                "{name}: {crossings} crossings"
            );
            assert!(middle.iter().any(|s| s.unsigned_abs() > 10_000), "{name}");
            eprintln!("{name}: {onset} counts in first 2 ms");
        }
    }

    #[test]
    fn invalid_ogg_returns_an_error() {
        assert!(Clip::from_opus_or_ogg(b"OggS invalid").is_err());
    }
}
