// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! What the rest of the program plays (`Player`, `Clip`, `Stream`) and the playback thread.

use crate::apm::{AecRefBus, Decimator48To16};
use crate::backend::Playback;
use crate::mixer::{AudioRail, MixBus, StreamShared};
use crate::resample::{Quality, StreamResampler, resample_clip};
use crate::stats::{StatsShared, thread_cpu_seconds, try_realtime};
use crate::{AudioEvent, Error, EventSink, Level, OUTPUT_RATE, SourceId, lock};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Default bounded queue depth for non-dropping voice streams (`gemini-3.8-flash-tts` bursts at
/// 3–7× real-time; separate from AirPlay's 300 ms live-sync drop rule).
pub const VOICE_STREAM_MAX_QUEUED: Duration = Duration::from_secs(5);

/// Target startup buffer for a [`Stream`], in milliseconds. The mixer currently controls
/// playback startup and will use this value once its threshold is wired to the player.
const STREAM_PREBUFFER_MS: u32 = 50;

/// [`STREAM_PREBUFFER_MS`] in frames at `rate` (at least one frame).
pub(crate) fn stream_prebuffer_frames(rate: u32) -> usize {
    ((rate as u64 * STREAM_PREBUFFER_MS as u64) / 1000).max(1) as usize
}

/// A sound held in memory: mono at [`OUTPUT_RATE`].
#[derive(Debug, Clone, PartialEq)]
pub struct Clip {
    pub samples: Vec<i16>,
}

impl Clip {
    /// Loads a 16-bit PCM WAV of any rate and channel count (channels averaged), resampled
    /// once to [`OUTPUT_RATE`] and enveloped.
    pub fn from_wav(path: &Path) -> Result<Arc<Clip>, Error> {
        let (mono, rate) = crate::wav::read_mono(path, crate::ChannelPick::Average)?;
        Self::from_pcm(&mono, rate)
    }

    /// Decodes a 16-bit PCM WAV from in-memory bytes (e.g., embedded brand startup chime),
    /// resampled once to [`OUTPUT_RATE`] and enveloped.
    pub fn from_wav_bytes(bytes: &[u8]) -> Result<Arc<Clip>, Error> {
        let (mono, rate) = crate::wav::read_mono_bytes(bytes, crate::ChannelPick::Average)?;
        Self::from_pcm(&mono, rate)
    }

    /// Loads 16-bit PCM WAV or Ogg Opus/Vorbis from a file. WAV uses the `.wav` extension
    /// (case-insensitive). Ogg is identified by its container header.
    pub fn from_file(path: &Path) -> Result<Arc<Clip>, Error> {
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("wav"))
        {
            return Self::from_wav(path);
        }
        let file = std::fs::File::open(path)?;
        crate::ogg::decode(Box::new(file)).map_err(|err| match err {
            Error::Unsupported(message) => {
                Error::Unsupported(format!("{}: {message}", path.display()))
            }
            other => other,
        })
    }

    /// Decodes an Ogg container with Opus or Vorbis audio.
    pub fn from_opus_or_ogg(bytes: &[u8]) -> Result<Arc<Clip>, Error> {
        crate::ogg::decode(Box::new(std::io::Cursor::new(bytes)))
    }

    /// Builds a clip from mono signed 16-bit PCM with a click-free attack and release.
    pub fn from_pcm(mono: &[i16], rate: u32) -> Result<Arc<Clip>, Error> {
        if rate == 0 {
            return Err(Error::Unsupported("PCM sample rate is zero".into()));
        }
        let mut samples = resample_clip(mono, rate, OUTPUT_RATE);
        let edge = samples.len().saturating_sub(1);
        let attack = (OUTPUT_RATE as usize / 100).min(edge / 3);
        let release = (OUTPUT_RATE as usize / 50).min(edge - attack);

        // Squaring the half-Hann on attack keeps a full-scale step below 500 counts
        // in the first 2 ms, with unity gain at 10 ms for a full-length attack.
        for (i, sample) in samples.iter_mut().take(attack).enumerate() {
            *sample = (*sample as f32 * half_hann(i, attack).powi(2)).round() as i16;
        }
        for (i, sample) in samples.iter_mut().rev().take(release).enumerate() {
            *sample = (*sample as f32 * half_hann(i, release)).round() as i16;
        }
        // Clips too short to have a rising edge still start at zero.
        if let Some(first) = samples.first_mut() {
            *first = 0;
        }
        Ok(Arc::new(Clip { samples }))
    }

    /// Sine notes one after the other (`gap_ms` of silence between them), each with 10 ms
    /// linear fades, at `amp` of full scale. The cues are in [`crate::cues`].
    pub fn tones(notes: &[(f32, u32)], gap_ms: u32, amp: f32) -> Arc<Clip> {
        let rate = OUTPUT_RATE as f32;
        let amp = amp.clamp(0.0, 1.0);
        let gap = (OUTPUT_RATE as u64 * gap_ms as u64 / 1000) as usize;
        let fade = (OUTPUT_RATE / 100) as usize;
        let mut samples = Vec::new();
        for (k, &(freq, ms)) in notes.iter().enumerate() {
            if k > 0 {
                samples.extend(std::iter::repeat_n(0i16, gap));
            }
            let n = (OUTPUT_RATE as u64 * ms as u64 / 1000) as usize;
            samples.extend((0..n).map(|i| {
                let env = (i.min(n - 1 - i) as f32 / fade as f32).min(1.0);
                let x = (2.0 * std::f32::consts::PI * freq * i as f32 / rate).sin();
                (x * env * amp * 32767.0).round() as i16
            }));
        }
        Arc::new(Clip { samples })
    }

    pub fn silence(ms: u32) -> Arc<Clip> {
        Arc::new(Clip {
            samples: vec![0; (OUTPUT_RATE as u64 * ms as u64 / 1000) as usize],
        })
    }

    /// Decode for offline speech screening. Avoid sending PCM through the
    /// 48 kHz playback rate and attack envelope before a 16 kHz detector.
    pub fn decode_for_speech(bytes: &[u8]) -> Result<Vec<i16>, Error> {
        if bytes.starts_with(b"RIFF") {
            let (mono, rate) = crate::wav::read_mono_bytes(bytes, crate::ChannelPick::Average)?;
            if rate == 0 {
                return Err(Error::Unsupported("PCM sample rate is zero".into()));
            }
            return Ok(resample_clip(&mono, rate, 16_000));
        }
        let clip = Self::from_opus_or_ogg(bytes)?;
        Ok(resample_clip(&clip.samples, OUTPUT_RATE, 16_000))
    }

    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.samples.len() as f64 / OUTPUT_RATE as f64)
    }

    /// Cap a clip cleanly to at most `max_duration`, applying a smooth 320 ms half-Hann
    /// fade-out at the boundary so truncated SFX clips glide out cleanly without abrupt cuts.
    pub fn with_max_duration(self: &Arc<Clip>, max_duration: Duration) -> Arc<Clip> {
        let max_samples =
            ((OUTPUT_RATE as f64) * max_duration.as_secs_f64()).round().max(1.0) as usize;
        if self.samples.len() <= max_samples {
            return Arc::clone(self);
        }
        let mut samples = self.samples[..max_samples].to_vec();
        let fade_out = ((OUTPUT_RATE as usize * 320) / 1000).min(samples.len() / 4).max(1);
        for (i, sample) in samples.iter_mut().rev().take(fade_out).enumerate() {
            *sample = (*sample as f32 * half_hann(i, fade_out)).round() as i16;
        }
        if let Some(last) = samples.last_mut() {
            *last = 0;
        }
        Arc::new(Clip { samples })
    }
}

fn half_hann(frame: usize, fade_frames: usize) -> f32 {
    let phase = std::f32::consts::FRAC_PI_2 * frame as f32 / fade_frames as f32;
    phase.sin().powi(2)
}

/// Format of an answer or announcement stream as received (Wyoming `audio-start`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamFormat {
    pub rate: u32,
    /// Bytes per sample, signed little endian: 1, 2 (what Home Assistant sends) or 4.
    pub width: u16,
    pub channels: u16,
}

/// Plays sounds through the mixer. Cheap to clone; every method returns at once.
#[derive(Clone)]
pub struct Player(Arc<MixBus>);

impl Player {
    pub(crate) fn new(m: Arc<MixBus>) -> Self {
        Self(m)
    }

    /// Observe capture activity for this mixer without polling the live stats gauge.
    pub fn echo_window(&self) -> crate::EchoWindow {
        self.0.echo.window()
    }

    #[cfg(feature = "qa")]
    pub fn qa_observe_echo(&self, active: bool, db: Option<f32>) {
        if active {
            self.0.echo.render();
        }
        self.0.echo.observe(active, db);
    }

    #[cfg(feature = "qa")]
    pub fn qa_observe_reverb(&self, db: f32) {
        self.0.echo.observe(true, Some(db));
    }

    /// Creates a mixer with no playback thread or audio device. The caller owns its clock.
    #[cfg(feature = "qa")]
    pub fn headless(rate: u32) -> Self {
        Self::new(Arc::new(MixBus::new(rate, 1.0)))
    }

    /// Drives the production mixer and captures exactly the samples sent to the output.
    #[cfg(feature = "qa")]
    pub fn render_frames(&self, frames: usize, channels: usize) -> Vec<i16> {
        self.render_frames_with_events(frames, channels).0
    }

    /// Render through a zero-latency sink and report the same lifecycle events as playback.
    #[cfg(feature = "qa")]
    pub fn render_frames_with_events(&self, frames: usize, channels: usize) -> (Vec<i16>, Vec<AudioEvent>) {
        assert!(matches!(channels, 1 | 2));
        let mut samples = vec![0; frames * channels];
        let rendered = self.0.render(&mut samples, channels);
        let events = rendered.stopped.into_iter().map(AudioEvent::Stopped)
            .chain(self.0.retire(self.0.position()).into_iter().map(AudioEvent::Finished))
            .collect();
        (samples, events)
    }

    fn at_mixer_rate(&self, clip: &Arc<Clip>) -> Arc<Clip> {
        if self.0.rate() == OUTPUT_RATE {
            clip.clone()
        } else {
            // cpal on a device that is not at 48 kHz (simulator only).
            Arc::new(Clip {
                samples: resample_clip(&clip.samples, OUTPUT_RATE, self.0.rate()),
            })
        }
    }

    /// Starts continuous zero-disk procedural ambient audio on [`AudioRail::Media`].
    pub fn play_ambient(&self, kind: crate::ambient::AmbientKind) -> SourceId {
        let id = self.0.next_id();
        self.0.add_ambient(id, kind);
        id
    }

    /// Starts an endless equal-power crossfaded loop clip on [`AudioRail::Media`].
    pub fn play_looping_clip(&self, clip: &Arc<Clip>) -> Result<SourceId, Error> {
        let looped = crate::ambient::GaplessLoopClip::from_clip(clip, self.0.rate())?;
        let id = self.0.next_id();
        self.0.add_loop_clip(id, looped);
        Ok(id)
    }

    /// Starts at once (the next period), mixed over anything else on [`AudioRail::Earcon`].
    pub fn play(&self, clip: &Arc<Clip>) -> SourceId {
        self.play_repeated_on_rail(clip, 1, Duration::ZERO, AudioRail::Earcon)
    }

    /// Starts a clip explicitly tagged on `rail` (`Alarm`, `Voice`, `Media`, or `Earcon`).
    pub fn play_on_rail(&self, clip: &Arc<Clip>, rail: AudioRail) -> SourceId {
        self.play_repeated_on_rail(clip, 1, Duration::ZERO, rail)
    }

    /// Queues a short, interruptible feedback cue only if nothing is scheduled, active or
    /// draining. It yields the next period to any new source and leaves mic capture open.
    pub fn play_if_idle(&self, clip: &Arc<Clip>) -> Option<SourceId> {
        self.0.add_idle_clip(self.at_mixer_rate(clip))
    }

    /// Plays the clip `times` times with `gap` of silence between on [`AudioRail::Earcon`].
    pub fn play_repeated(&self, clip: &Arc<Clip>, times: u32, gap: Duration) -> SourceId {
        self.play_repeated_on_rail(clip, times, gap, AudioRail::Earcon)
    }

    /// Plays the clip `times` times with `gap` of silence between on `rail` (the alarm/timer bell
    /// uses [`AudioRail::Alarm`]).
    pub fn play_repeated_on_rail(
        &self,
        clip: &Arc<Clip>,
        times: u32,
        gap: Duration,
        rail: AudioRail,
    ) -> SourceId {
        let id = self.0.next_id();
        self.0
            .add_clip_on_rail(id, self.at_mixer_rate(clip), times, gap, None, rail);
        id
    }

    /// Plays the clip at an absolute position of the output timeline (time since `start`,
    /// counted in mixed frames; it starts at once if that moment has passed). Meant for tests
    /// and benches with the file backend, where it places a sound on an exact frame.
    pub fn play_at(&self, clip: &Arc<Clip>, at: Duration) -> SourceId {
        let id = self.0.next_id();
        let frame = (at.as_secs_f64() * self.0.rate() as f64).round() as u64;
        self.0
            .add_clip(id, self.at_mixer_rate(clip), 1, Duration::ZERO, Some(frame));
        id
    }

    /// Opens an answer/announcement stream: any rate (8-48 kHz), width 1/2/4, 1-2 channels.
    ///
    /// Unbounded queue (never blocks on `push`) on [`AudioRail::Media`]; live receivers such as
    /// AirPlay and music streams enforce their own latency/prebuffer policies.
    pub fn open_stream(&self, format: StreamFormat) -> Stream {
        self.open_stream_on_rail(format, AudioRail::Media, None)
    }

    /// Opens a dedicated non-dropping voice stream on [`AudioRail::Voice`] with a bounded ~5 s queue
    /// ([`VOICE_STREAM_MAX_QUEUED`]) and instant [`Stream::flush`] for 3–7× real-time TTS bursts
    /// (e.g. `gemini-3.8-flash-tts`), completely separate from AirPlay's 300 ms drop policy.
    ///
    /// When the queue reaches capacity, [`Stream::push`] applies clean backpressure (waiting for
    /// the playback mixer to drain space rather than dropping spoken words) and unblocks
    /// immediately on [`Stream::flush`] or [`Stream::abort`].
    pub fn open_voice_stream(&self, format: StreamFormat) -> Stream {
        self.open_voice_stream_with_capacity(format, VOICE_STREAM_MAX_QUEUED)
    }

    /// Opens a non-dropping voice stream on [`AudioRail::Voice`] with an explicit bounded queue
    /// capacity.
    pub fn open_voice_stream_with_capacity(
        &self,
        format: StreamFormat,
        max_queued: Duration,
    ) -> Stream {
        self.open_stream_on_rail(format, AudioRail::Voice, Some(max_queued))
    }

    /// Opens a playback stream explicitly tagged on `rail` with optional bounded queue duration.
    pub fn open_stream_on_rail(
        &self,
        format: StreamFormat,
        rail: AudioRail,
        max_queued: Option<Duration>,
    ) -> Stream {
        let max_frames = max_queued.map(|d| {
            let min_cap = (self.0.rate() as usize / 5).max(1); // at least 200 ms
            ((d.as_secs_f64() * self.0.rate() as f64).round() as usize).max(min_cap)
        });
        self.open_stream_inner(format, rail, max_frames)
    }

    fn open_stream_inner(
        &self,
        format: StreamFormat,
        rail: AudioRail,
        max_frames: Option<usize>,
    ) -> Stream {
        let id = self.0.next_id();
        let shared = Arc::new(StreamShared::new(max_frames));
        let conv = StreamConv {
            format,
            rs: StreamResampler::new(format.rate.max(1), self.0.rate(), Quality::Cubic),
            leftover: Vec::new(),
            scratch: Vec::new(),
        };
        self.0.add_stream_on_rail(id, shared.clone(), rail);
        Stream {
            id,
            shared,
            conv: Mutex::new(conv),
            mixer: self.0.clone(),
            done: AtomicBool::new(false),
        }
    }

    /// 10 ms fade, then `Stopped`.
    pub fn stop(&self, id: SourceId) {
        self.0.stop(id);
    }

    /// Smooth `-60 dB` logarithmic fade-out over `duration` (e.g. 30 s sleep timer fade), then `Stopped`.
    pub fn fade_out(&self, id: SourceId, duration: Duration) {
        self.0.fade_out_source(id, duration);
    }

    pub fn stop_all(&self) {
        self.0.stop_all();
    }

    pub fn set_rail_gain(&self, rail: AudioRail, gain: f32) {
        self.0.set_rail_gain(rail, gain);
    }

    pub fn rail_gain(&self, rail: AudioRail) -> f32 {
        self.0.rail_gain(rail)
    }

    pub fn set_media_duck_gain(&self, gain: f32) {
        self.0.set_media_duck_gain(gain);
    }

    pub fn media_duck_gain(&self) -> f32 {
        self.0.media_duck_gain()
    }

    /// Set the orthogonal voice/ringing ducking factor for all `AudioRail::Media` sources (`0.0..=1.0`).
    pub fn set_voice_media_duck_gain(&self, gain: f32) {
        self.0.set_voice_media_duck_gain(gain);
    }

    pub fn voice_media_duck_gain(&self) -> f32 {
        self.0.voice_media_duck_gain()
    }

    pub fn set_volume(&self, v: f32) {
        self.0.set_volume(v);
    }

    pub fn volume(&self) -> f32 {
        self.0.volume()
    }

    pub fn set_speaker_muted(&self, muted: bool) {
        self.0.set_speaker_muted(muted);
    }

    pub fn is_speaker_muted(&self) -> bool {
        self.0.is_speaker_muted()
    }

    /// True from `play` until its `Finished` or `Stopped`.
    pub fn is_active(&self, id: SourceId) -> bool {
        self.0.is_active(id)
    }

    /// Level of the last mixed period (after the volume), for the UI wave while speaking.
    pub fn output_level(&self) -> Level {
        self.0.output_level()
    }

    /// Speaker level for speech detection, excluding interruptible idle feedback.
    pub fn vad_output_rms_dbfs(&self) -> f32 {
        self.0.vad_output_rms_dbfs()
    }

    /// RMS dBFS of the [`AudioRail::Voice`] rail alone in the last mixed period (after master
    /// volume and mute), isolated from concurrent [`AudioRail::Media`] or earcon playback.
    pub fn voice_output_rms_dbfs(&self) -> f32 {
        self.0.voice_output_rms_dbfs()
    }

    /// RMS dBFS of non-media playback (`Voice`, `Earcon`, `Alarm`) in the last mixed period,
    /// excluding background media and interruptible [`Self::play_if_idle`] feedback.
    pub fn non_media_output_rms_dbfs(&self) -> f32 {
        self.0.non_media_output_rms_dbfs()
    }

    /// Engage or release the hardware zero-decibel silence gate + mono PCM tap.
    pub fn set_silent_tap(&self, silent: bool, capacity_frames: usize) {
        self.0.set_silent_tap(silent, capacity_frames);
    }

    pub fn is_silent_tap(&self) -> bool {
        self.0.is_silent_tap()
    }

    pub fn clear_tap(&self) {
        self.0.clear_tap();
    }

    pub fn tap_snapshot(&self) -> crate::mixer::TapStats {
        self.0.tap_snapshot()
    }

    pub fn tap_samples(&self, max_frames: usize) -> Vec<i16> {
        self.0.tap_samples(max_frames)
    }

    /// Write the buffered mono tap samples to a 16-bit PCM WAV file for silent QA inspection.
    pub fn save_tap_wav(&self, path: &Path, max_frames: usize) -> Result<crate::mixer::TapStats, Error> {
        let stats = self.0.tap_snapshot();
        let samples = self.0.tap_samples(max_frames);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut writer = hound::WavWriter::create(
            path,
            hound::WavSpec {
                channels: 1,
                sample_rate: stats.sample_rate.max(1),
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )
        .map_err(|e| Error::Device(format!("wav create {}: {e}", path.display())))?;
        for sample in samples {
            writer
                .write_sample(sample)
                .map_err(|e| Error::Device(format!("wav write {}: {e}", path.display())))?;
        }
        writer
            .finalize()
            .map_err(|e| Error::Device(format!("wav finalize {}: {e}", path.display())))?;
        Ok(stats)
    }
}

struct StreamConv {
    format: StreamFormat,
    rs: StreamResampler,
    /// Bytes of an incomplete frame left from the previous push.
    leftover: Vec<u8>,
    scratch: Vec<f32>,
}

/// An answer or announcement being received. Dropping it without `finish` or `abort`
/// finishes it (whatever was pushed plays out and `Finished` follows).
pub struct Stream {
    id: SourceId,
    shared: Arc<StreamShared>,
    conv: Mutex<StreamConv>,
    mixer: Arc<MixBus>,
    done: AtomicBool,
}

impl Stream {
    pub fn id(&self) -> SourceId {
        self.id
    }

    /// Interleaved bytes as received: converted, downmixed to mono and resampled into the
    /// source's buffer. The mixer starts playback when its prebuffer threshold is met or on
    /// `finish`.
    ///
    /// For streams opened with [`Player::open_stream`], this never blocks. For bounded voice
    /// streams ([`Player::open_voice_stream`]), pushes never drop audio: once the ~5 s queue is
    /// full, `push` waits for the mixer to drain space (or wakes immediately on [`Stream::flush`]
    /// or [`Stream::abort`]).
    pub fn push(&self, pcm: &[u8]) -> Result<(), Error> {
        if self.done.load(Ordering::Relaxed) {
            return Err(Error::Unsupported(
                "push after finish/abort on an audio stream".into(),
            ));
        }
        let mut produced = std::collections::VecDeque::new();
        {
            let mut c = lock(&self.conv);
            let width = c.format.width as usize;
            let channels = c.format.channels.max(1) as usize;
            if !matches!(width, 1 | 2 | 4) {
                return Err(Error::Unsupported(format!("sample width {width} bytes")));
            }
            let frame_bytes = width * channels;
            let StreamConv {
                rs,
                leftover,
                scratch,
                ..
            } = &mut *c;
            let joined: Vec<u8>;
            let data: &[u8] = if leftover.is_empty() {
                pcm
            } else {
                joined = [leftover.as_slice(), pcm].concat();
                leftover.clear();
                &joined
            };
            let whole = data.len() / frame_bytes * frame_bytes;
            leftover.extend_from_slice(&data[whole..]);
            scratch.clear();
            scratch.extend(data[..whole].chunks_exact(frame_bytes).map(|f| {
                let sum: f32 = f.chunks_exact(width).map(sample_i16_scale).sum();
                sum / channels as f32
            }));
            rs.push(scratch);
            rs.drain_into(&mut produced);
        }

        if let Some(cap) = self.shared.max_frames {
            let mut b = lock(&self.shared.buf);
            while !produced.is_empty() {
                if b.preempted {
                    return Err(Error::StreamPreempted);
                }
                if b.closed || self.done.load(Ordering::Relaxed) {
                    return Err(Error::Unsupported(
                        "stream closed while waiting for voice queue capacity".into(),
                    ));
                }
                if b.data.len() < cap {
                    let room = cap - b.data.len();
                    let take = room.min(produced.len());
                    b.data.extend(produced.drain(..take));
                    if !produced.is_empty() {
                        self.mixer.wake();
                    }
                } else {
                    self.mixer.wake();
                    b = self
                        .shared
                        .space_cond
                        .wait(b)
                        .unwrap_or_else(|e| e.into_inner());
                }
            }
        } else {
            let mut b = lock(&self.shared.buf);
            if b.preempted {
                return Err(Error::StreamPreempted);
            }
            if b.closed || self.done.load(Ordering::Relaxed) {
                return Err(Error::Unsupported("stream closed by mixer".into()));
            }
            b.data.extend(produced);
        }
        Ok(())
    }

    /// Instantly discards all queued audio (e.g. on barge-in) without closing the stream,
    /// resets the resampler state, and immediately unblocks any waiting voice-stream `push`.
    /// Returns the duration of queued audio that was flushed.
    pub fn flush(&self) -> Duration {
        {
            let mut c = lock(&self.conv);
            c.leftover.clear();
            c.rs = StreamResampler::new(c.format.rate.max(1), self.mixer.rate(), Quality::Cubic);
        }
        let dropped = {
            let mut b = lock(&self.shared.buf);
            let n = b.data.len();
            b.data.clear();
            b.flushed = true;
            n
        };
        self.shared.space_cond.notify_all();
        Duration::from_secs_f64(dropped as f64 / self.mixer.rate() as f64)
    }

    /// Bounded queue capacity if opened as a voice stream (`None` for unbounded streams).
    pub fn max_queued(&self) -> Option<Duration> {
        self.shared
            .max_frames
            .map(|n| Duration::from_secs_f64(n as f64 / self.mixer.rate() as f64))
    }

    /// No more data: flushes the resampler. `Finished` follows when the last sample has left
    /// the pcm.
    pub fn finish(&self) {
        if self.done.swap(true, Ordering::Relaxed) {
            return;
        }
        let mut c = lock(&self.conv);
        c.rs.finish();
        let mut b = lock(&self.shared.buf);
        c.rs.drain_into(&mut b.data);
        b.finished = true;
        drop(b);
        self.shared.space_cond.notify_all();
        self.mixer.wake();
    }

    /// = `Player::stop(id)`.
    pub fn abort(&self) {
        self.done.store(true, Ordering::Relaxed);
        {
            let mut b = lock(&self.shared.buf);
            b.closed = true;
            b.data.clear();
        }
        self.shared.space_cond.notify_all();
        self.mixer.stop(self.id);
    }

    /// This stream's own gain, 0..1 (1 = as pushed), ramped over one period: music ducked
    /// under an answer. The player's volume still applies on top.
    pub fn set_gain(&self, gain: f32) {
        let g = if gain.is_finite() {
            gain.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.shared.gain.store(g.to_bits(), Ordering::Relaxed);
    }

    /// Audio pushed but not yet mixed.
    pub fn queued(&self) -> Duration {
        let n = lock(&self.shared.buf).data.len();
        Duration::from_secs_f64(n as f64 / self.mixer.rate() as f64)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.finish();
    }
}

/// One sample of `width` bytes, signed little endian, scaled to the i16 range.
fn sample_i16_scale(b: &[u8]) -> f32 {
    match b.len() {
        1 => (b[0] as i8) as f32 * 256.0,
        2 => i16::from_le_bytes([b[0], b[1]]) as f32,
        _ => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 65536.0,
    }
}

pub(crate) struct PlayThreadCfg {
    pub keep_open: bool,
    pub idle_close: Duration,
    pub realtime_prio: bool,
    /// false only for the file backend in non-real-time mode.
    pub realtime_pacing: bool,
}

/// The single owner of the speaker. Never returns early except on stop or a device error.
pub(crate) fn playback_thread(
    mut be: Box<dyn Playback>,
    mixer: Arc<MixBus>,
    cfg: PlayThreadCfg,
    aec_bus: Option<Arc<AecRefBus>>,
    stats: Arc<StatsShared>,
    stop: Arc<AtomicBool>,
    events: EventSink,
) {
    if cfg.realtime_prio {
        try_realtime("audio-play");
    }
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        playback_loop(
            &mut *be,
            &mixer,
            &cfg,
            aec_bus.as_deref(),
            &stats,
            &stop,
            &events,
        )
    }));
    let err = match res {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(format!("playback: {e}")),
        Err(_) => Some("playback thread panicked".to_string()),
    };
    if let Err(e) = be.finish() {
        log::warn!("playback: closing: {e}");
    }
    stats.pcm_open.store(false, Ordering::Relaxed);
    stats.playback_cpu_s.set(thread_cpu_seconds());
    if let Some(e) = err {
        log::error!("{e}");
        events(AudioEvent::Error(e));
    }
}

fn playback_loop(
    be: &mut dyn Playback,
    mixer: &MixBus,
    cfg: &PlayThreadCfg,
    aec_bus: Option<&AecRefBus>,
    stats: &StatsShared,
    stop: &AtomicBool,
    events: &EventSink,
) -> std::io::Result<()> {
    let ch = be.channels();
    let rate = mixer.rate();
    let mut buf = vec![0i16; be.period_frames() * ch];
    let mut aec_decimator = aec_bus.map(|_| Decimator48To16::new(rate));
    let mut open = be.is_open();
    stats.pcm_open.store(open, Ordering::Relaxed);
    let mut written: u64 = 0;
    let mut idle_since = Instant::now();
    let mut last_underruns = 0u64;
    let mut periods = 0u64;
    let t0 = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        let busy = mixer.busy();
        if busy {
            idle_since = Instant::now();
        }
        if !cfg.keep_open && !busy {
            if open && idle_since.elapsed() >= cfg.idle_close {
                be.suspend()?;
                open = false;
                stats.pcm_open.store(false, Ordering::Relaxed);
                stats.queued_ms.set(f64::NAN);
                log::debug!("playback: idle for {:?}, pcm closed", cfg.idle_close);
            }
            if !open {
                mixer.wait_for_work(Duration::from_millis(200));
                continue;
            }
        }
        if !open {
            let took = be.resume()?;
            open = true;
            stats.pcm_open.store(true, Ordering::Relaxed);
            log::info!(
                "playback: pcm reopened in {:.1} ms",
                took.as_secs_f64() * 1e3
            );
            // Time passed while closed: sounds placed with play_at stay on the wall clock.
            // `written` follows the mixer's timeline, otherwise every end frame in `pending`
            // would sit ahead of `played` by the time spent closed and `Finished` would come
            // that much late (the reopened card's delay restarts from zero).
            let pos = mixer.skip_to((t0.elapsed().as_secs_f64() * rate as f64) as u64);
            written = written.max(pos);
            let period = be.period_frames();
            if buf.len() != period * ch {
                buf = vec![0i16; period * ch];
            }
        }
        if !cfg.realtime_pacing {
            // Deterministic mode: give a starving answer stream a moment to receive its data
            // instead of mixing silence into it.
            let waited = Instant::now();
            while mixer.stream_starving(buf.len() / ch)
                && waited.elapsed() < Duration::from_millis(50)
                && !stop.load(Ordering::Relaxed)
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            be.hint_busy(mixer.has_work());
        }
        let r = mixer.render(&mut buf, ch);
        if r.starved {
            stats.stream_starved.fetch_add(1, Ordering::Relaxed);
        }
        be.write(&buf)?;
        written += (buf.len() / ch) as u64;
        periods += 1;
        let delay = be.delay_frames();
        if let (Some(bus), Some(dec)) = (aec_bus, aec_decimator.as_mut()) {
            if r.active_audio {
                mixer.echo.render();
            }
            bus.push_playback(&buf, ch, r.active_audio, delay, dec);
        }
        let played = written.saturating_sub(delay.unwrap_or(0).max(0) as u64);
        for id in r.stopped {
            events(AudioEvent::Stopped(id));
        }
        for id in mixer.retire(played) {
            events(AudioEvent::Finished(id));
        }
        stats
            .queued_ms
            .set(delay.map_or(f64::NAN, |d| d as f64 * 1000.0 / rate as f64));
        stats.playback_audio_s.set(written as f64 / rate as f64);
        let xr = be.xruns();
        stats.underruns.store(xr.underruns, Ordering::Relaxed);
        stats
            .play_recoveries
            .store(xr.recoveries, Ordering::Relaxed);
        if xr.underruns > last_underruns {
            last_underruns = xr.underruns;
            log::warn!("playback: underrun (total {})", xr.underruns);
            events(AudioEvent::Underrun {
                total: xr.underruns,
            });
        }
        if periods % 25 == 0 {
            stats.playback_cpu_s.set(thread_cpu_seconds());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_conversions() {
        assert_eq!(sample_i16_scale(&[0x80]), -32768.0);
        assert_eq!(sample_i16_scale(&[0x7f]), 127.0 * 256.0);
        assert_eq!(sample_i16_scale(&(-1234i16).to_le_bytes()), -1234.0);
        assert_eq!(sample_i16_scale(&(i32::MIN).to_le_bytes()), -32768.0);
    }

    #[test]
    fn tones_have_the_requested_shape() {
        let c = Clip::tones(&[(880.0, 200), (660.0, 100)], 50, 0.3);
        assert_eq!(c.samples.len(), 48000 * 350 / 1000);
        assert_eq!(c.duration(), Duration::from_millis(350));
        let peak = c.samples.iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!((9700..=9831).contains(&peak), "{peak}");
        assert!(c.samples[9600..12000].iter().all(|&s| s == 0), "gap");
    }

    #[test]
    fn stream_prebuffer_is_50_ms() {
        assert_eq!(STREAM_PREBUFFER_MS, 50);
        assert_eq!(stream_prebuffer_frames(48_000), 2_400);
        assert_eq!(stream_prebuffer_frames(24_000), 1_200);
        assert_eq!(stream_prebuffer_frames(1), 1);
    }

    #[test]
    fn pcm_envelope_preserves_duration_and_the_middle() {
        let clip = Clip::from_pcm(&[20_084; 2_400], 24_000).unwrap();
        let s = &clip.samples;
        assert_eq!(s.len(), 4_800);
        assert_eq!(s[0], 0);
        assert_eq!(s[4_799], 0);
        assert!(s[..96].iter().all(|x| x.unsigned_abs() < 500));
        assert_eq!(s[480], 20_084);
        assert_eq!(s[3_839], 20_084);
        assert!(s[4_319].abs_diff(10_042) <= 1);
        assert_eq!(Clip::from_pcm(&[30_000], 48_000).unwrap().samples, [0]);
        assert!(Clip::from_pcm(&[], 48_000).unwrap().samples.is_empty());
    }

    #[test]
    fn idle_feedback_waits_for_clips_and_streams() {
        let mixer = Arc::new(MixBus::new(48_000, 1.0));
        let player = Player::new(mixer.clone());
        let tick = crate::cues::volume_tick();
        player.play(&tick);
        assert!(player.play_if_idle(&tick).is_none());
        mixer.render(&mut [0; 1_056], 1);
        assert!(player.play_if_idle(&tick).is_none(), "still in the PCM");
        mixer.retire(1_056);
        let stream = player.open_stream(StreamFormat {
            rate: 48_000,
            width: 2,
            channels: 1,
        });
        stream.push(&[0; 4_800]).unwrap();
        mixer.render(&mut [0; 480], 1);
        assert!(player.play_if_idle(&tick).is_none());
        stream.abort();
        mixer.render(&mut [0; 480], 1);
        assert!(player.play_if_idle(&tick).is_some());
    }

    #[test]
    fn idle_feedback_yields_the_first_frame_to_a_reply() {
        let mixer = Arc::new(MixBus::new(48_000, 1.0));
        let player = Player::new(mixer.clone());
        let clip = Arc::new(Clip { samples: vec![3000; 4800] });
        let id = player.play_if_idle(&clip).unwrap();
        let mut buf = [0; 480];
        mixer.render(&mut buf, 1);
        assert!(player.output_level().rms_dbfs > -55.0);
        assert!(player.vad_output_rms_dbfs() < -100.0);
        assert!(player.non_media_output_rms_dbfs() < -100.0);
        player.play_on_rail(&clip, AudioRail::Voice);
        let rendered = mixer.render(&mut buf, 1);
        assert_eq!(rendered.stopped, [id]);
        assert!(buf.iter().all(|&s| s == 3000));
        assert_eq!(player.vad_output_rms_dbfs(), player.output_level().rms_dbfs);
        assert!(player.non_media_output_rms_dbfs() > -55.0);
    }

    #[test]
    fn partial_frames_are_kept_between_pushes() {
        let m = Arc::new(MixBus::new(48000, 1.0));
        let p = Player::new(m.clone());
        let s = p.open_stream(StreamFormat {
            rate: 48000,
            width: 2,
            channels: 2,
        });
        let bytes: Vec<u8> = (0..100i16)
            .flat_map(|i| [i * 10, i * 10 + 2])
            .flat_map(|v| v.to_le_bytes())
            .collect();
        for c in bytes.chunks(3) {
            s.push(c).unwrap();
        }
        s.finish();
        let b = lock(&s.shared.buf);
        assert_eq!(b.data.len(), 100);
        assert_eq!(b.data[7], 71.0);
        assert!(b.finished);
    }

    #[test]
    fn clip_with_max_duration_clamps_and_fades_out_smoothly() {
        let clip = Clip::from_pcm(&vec![20_000i16; 48_000 * 10], 48_000).unwrap();
        assert_eq!(clip.duration(), Duration::from_secs(10));

        // Short cap clamps to 4.8 s and smoothly fades tail to zero.
        let capped = clip.with_max_duration(Duration::from_millis(4_800));
        assert_eq!(capped.samples.len(), 48_000 * 48 / 10);
        assert_eq!(*capped.samples.last().unwrap(), 0);
        // Mid-clip stays full amplitude; last 80 ms monotonically tapers.
        assert!(capped.samples[48_000 * 2].abs() >= 19_000);
        assert!(capped.samples[capped.samples.len() - 10].abs() < 500);

        // Clip already shorter than cap returns same Arc without reallocating.
        let short = Clip::from_pcm(&vec![12_000i16; 48_000 * 2], 48_000).unwrap();
        let same = short.with_max_duration(Duration::from_millis(4_800));
        assert!(Arc::ptr_eq(&short, &same));
    }
}
