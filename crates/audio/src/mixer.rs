// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! The software mix bus of the single speaker owner (this is not ALSA's mixer API: the crate
//! never touches the card's controls).
//!
//! Every source is mono at the mixer's rate. A period is mixed in i32, scaled by the volume,
//! saturated to i16 and duplicated to every output channel. The state lives behind one mutex
//! that the playback thread takes once per period and the `Player` takes briefly to add or
//! stop a source; answer streams keep their data in their own buffer so that resampling
//! (done by the caller of `Stream::push`) never holds the mix lock.

use crate::ambient::{AmbientKind, AmbientSynth, GaplessLoopClip};
use crate::player::Clip;
use crate::{Level, SourceId, lock};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Summary of mixed output captured by [`MixBus`]'s silent QA tap.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct TapStats {
    pub silent_gate_active: bool,
    pub tap_enabled: bool,
    pub sample_rate: u32,
    pub total_frames: u64,
    pub buffered_frames: usize,
    pub nonzero_frames: u64,
    pub rms_dbfs: f32,
    pub peak: f32,
    pub active_sources: usize,
}

struct TapState {
    enabled: bool,
    capacity: usize,
    samples: VecDeque<i16>,
    total_frames: u64,
    nonzero_frames: u64,
    sum_sq: f64,
    peak: i32,
}

impl Default for TapState {
    fn default() -> Self {
        Self {
            enabled: false,
            capacity: 48_000 * 30,
            samples: VecDeque::new(),
            total_frames: 0,
            nonzero_frames: 0,
            sum_sq: 0.0,
            peak: 0,
        }
    }
}

/// Data of an answer stream at the mixer's rate, filled by `Stream::push`.
#[derive(Default)]
pub(crate) struct StreamBuf {
    pub data: VecDeque<f32>,
    pub finished: bool,
    /// Set by `Stream::flush()`: tells the mixer to restart buffering cleanly on the next push.
    pub flushed: bool,
    /// Set by `Stream::abort()` or mixer stop: unblocks any bounded voice-stream pusher immediately.
    pub closed: bool,
    /// Set when another `AudioRail::Media` source preempts this voice in `MixBus::add`.
    pub preempted: bool,
}

pub(crate) struct StreamShared {
    pub buf: Mutex<StreamBuf>,
    /// Notified whenever the mixer drains samples or `flush()`/`abort()` frees capacity.
    pub space_cond: Condvar,
    /// Bounded queue capacity in mixer frames for non-dropping voice streams (`None` = unbounded).
    pub max_frames: Option<usize>,
    /// Gain of this stream alone (f32 bits, 0..1): music ducked under an answer. A change is
    /// ramped over one period.
    pub gain: AtomicU32,
}

impl StreamShared {
    pub fn new(max_frames: Option<usize>) -> Self {
        Self {
            buf: Mutex::new(StreamBuf::default()),
            space_cond: Condvar::new(),
            max_frames,
            gain: AtomicU32::new(1f32.to_bits()),
        }
    }
}

impl Default for StreamShared {
    fn default() -> Self {
        Self::new(None)
    }
}

enum Kind {
    Clip {
        clip: Arc<Clip>,
        pos: usize,
        repeats_left: u32,
        gap: usize,
        gap_left: usize,
    },
    Stream {
        shared: Arc<StreamShared>,
        started: bool,
        /// The gain applied at the end of the last period (the ramp starts there).
        gain_now: f32,
        /// Soft de-click fade-in armed on Media startup, flush reset, or starvation recovery.
        needs_fade_in: bool,
        /// Smooth exact-boundary underrun decay (enabled on Media rail streams).
        smooth_boundary_underrun: bool,
        /// Final sample value emitted on the previous period for smooth exact-boundary starvation decay.
        last_sample: f32,
    },
    Ambient(AmbientSynth),
    LoopClip {
        loop_clip: Arc<GaplessLoopClip>,
        pos: usize,
    },
}

/// Logical software gain rail inside [`MixBus`].
///
/// Decouples alarms/timers (`Alarm`), voice TTS (`Voice`), music/ambient (`Media`), and system UI
/// cues (`Earcon`). `Alarm` bypasses normal speaker mute (`MixBus::set_speaker_muted`) while still
/// obeying the `0 dB` QA gate (`silent_output`, post-tap digital zeroing).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum AudioRail {
    Alarm = 0,
    Voice = 1,
    Media = 2,
    Earcon = 3,
}

impl AudioRail {
    pub const COUNT: usize = 4;
    pub const ALL: [Self; Self::COUNT] = [Self::Alarm, Self::Voice, Self::Media, Self::Earcon];

    #[inline]
    pub const fn index(self) -> usize {
        self as usize
    }
}

#[derive(Debug, Clone, Copy)]
struct FadeState {
    left: usize,
    total: usize,
    start_gain: f32,
    log: bool,
}

impl FadeState {
    #[inline]
    fn current_gain(&self) -> f32 {
        if self.log {
            if self.left <= 1 {
                0.0
            } else {
                let progress = 1.0 - (self.left as f32 / self.total.max(1) as f32);
                self.start_gain * 10f32.powf(-3.0 * progress)
            }
        } else {
            self.start_gain * (self.left as f32 / self.total.max(1) as f32)
        }
    }
}

enum Done {
    Ended(u64),
    Stopped,
}

struct Voice {
    id: SourceId,
    rail: AudioRail,
    /// Brief UI feedback may play only while the mixer is otherwise empty.
    idle_feedback: bool,
    kind: Kind,
    /// Absolute output frame of its first sample (it starts at once if already past).
    start_at: u64,
    /// Fade-out countdown once a stop or timed fade-out was requested.
    fade: Option<FadeState>,
    /// Absolute frame of the first sample actually mixed.
    first: Option<u64>,
    done: Option<Done>,
}

struct State {
    voices: Vec<Voice>,
    /// Output frames mixed so far.
    pos: u64,
    /// Sources whose last sample was mixed, with the absolute frame just after it, waiting
    /// for that frame to leave the pcm.
    pending: Vec<(SourceId, u64)>,
    acc_alarm: Vec<f32>,
    acc_other: Vec<f32>,
    tmp: Vec<f32>,
    /// Reusable mono scratch buffer for the silent QA tap (zero per-period heap allocations).
    tap_scratch: Vec<i16>,
    /// Last applied voice-ducking multiplier on `AudioRail::Media` for click-free per-block ramps.
    voice_media_duck_now: f32,
}

impl Default for State {
    fn default() -> Self {
        Self {
            voices: Vec::new(),
            pos: 0,
            pending: Vec::new(),
            acc_alarm: Vec::new(),
            acc_other: Vec::new(),
            tmp: Vec::new(),
            tap_scratch: Vec::new(),
            voice_media_duck_now: 1.0,
        }
    }
}

impl State {
    fn add(&mut self, id: SourceId, rail: AudioRail, kind: Kind, at: Option<u64>, idle_feedback: bool) {
        self.voices.push(Voice {
            id,
            rail,
            idle_feedback,
            kind,
            start_at: at.unwrap_or(self.pos),
            fade: None,
            first: None,
            done: None,
        });
    }

    fn busy(&self) -> bool {
        !self.voices.is_empty() || !self.pending.is_empty()
    }
}

/// A source whose last sample was mixed in this period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ended {
    pub id: SourceId,
    /// Absolute frame of its first mixed sample (== end when it never produced audio).
    pub start: u64,
    /// Absolute frame just after its last sample.
    pub end: u64,
}

#[derive(Debug, Default)]
pub(crate) struct Rendered {
    pub ended: Vec<Ended>,
    pub stopped: Vec<SourceId>,
    /// A started stream ran out of data before its `finish`.
    pub starved: bool,
    /// True when at least one non-zero output sample was rendered (drives playback-gated AEC3).
    pub active_audio: bool,
}

pub(crate) struct MixBus {
    pub(crate) echo: Arc<crate::capture::EchoMeter>,
    rate: u32,
    state: Mutex<State>,
    tap: Mutex<TapState>,
    silent_output: AtomicBool,
    speaker_muted: AtomicBool,
    ultrasonic: Option<Arc<crate::ultrasonic::UltrasonicShared>>,
    cond: Condvar,
    volume: AtomicU32,
    rail_gains: [AtomicU32; AudioRail::COUNT],
    /// Orthogonal multiplier applied to `AudioRail::Media` (e.g. `-10 dB` ambient bed ducking
    /// beneath foreground Sound Pack SFX) without overwriting `rail_gains[Media]` owned by
    /// volume policy or sleep-timer fades.
    media_duck_gain: AtomicU32,
    /// Orthogonal multiplier applied to ALL `AudioRail::Media` sources during voice turns,
    /// proactive TTS, and ringing timers/alarms so no media source (YouTube Music, Spotify,
    /// AirPlay, YouTube, Ambient, WPE) can blast over speech or collide with SFX ducking.
    voice_media_duck_gain: AtomicU32,
    out_rms: AtomicU32,
    out_peak: AtomicU32,
    vad_rms: AtomicU32,
    voice_rms: AtomicU32,
    non_media_rms: AtomicU32,
    next_id: AtomicU64,
}

impl MixBus {
    #[cfg(any(test, feature = "qa"))]
    pub fn new(rate: u32, volume: f32) -> Self {
        Self::with_ultrasonic(rate, volume, None)
    }

    pub fn with_ultrasonic(
        rate: u32,
        volume: f32,
        ultrasonic: Option<Arc<crate::ultrasonic::UltrasonicShared>>,
    ) -> Self {
        Self {
            rate,
            echo: Arc::default(),
            state: Mutex::new(State::default()),
            tap: Mutex::new(TapState::default()),
            silent_output: AtomicBool::new(false),
            speaker_muted: AtomicBool::new(false),
            ultrasonic,
            cond: Condvar::new(),
            volume: AtomicU32::new(volume.clamp(0.0, 1.0).to_bits()),
            rail_gains: std::array::from_fn(|_| AtomicU32::new(1f32.to_bits())),
            media_duck_gain: AtomicU32::new(1f32.to_bits()),
            voice_media_duck_gain: AtomicU32::new(1f32.to_bits()),
            out_rms: AtomicU32::new((-120f32).to_bits()),
            out_peak: AtomicU32::new(0f32.to_bits()),
            vad_rms: AtomicU32::new((-120f32).to_bits()),
            voice_rms: AtomicU32::new((-120f32).to_bits()),
            non_media_rms: AtomicU32::new((-120f32).to_bits()),
            next_id: AtomicU64::new(1),
        }
    }

    /// Engage or release the hardware zero-decibel silence gate + mono PCM tap.
    /// When releasing (`silent == false`), all active voices/streams are immediately
    /// drained and aborted *before* unmuting so zero leftover QA audio can leak.
    pub fn set_silent_tap(&self, silent: bool, capacity_frames: usize) {
        if silent {
            self.silent_output.store(true, Ordering::Release);
            let mut tap = lock(&self.tap);
            tap.enabled = true;
            if capacity_frames > 0 {
                tap.capacity = capacity_frames.max(self.rate as usize);
                while tap.samples.len() > tap.capacity {
                    tap.samples.pop_front();
                }
            }
        } else {
            // Keep `silent_output == true` while purging every queued/active voice.
            {
                let mut st = lock(&self.state);
                for v in &st.voices {
                    if let Kind::Stream { shared, .. } = &v.kind {
                        let mut b = lock(&shared.buf);
                        b.closed = true;
                        b.data.clear();
                        drop(b);
                        shared.space_cond.notify_all();
                    }
                }
                st.voices.clear();
                st.pending.clear();
            }
            self.out_rms.store((-120f32).to_bits(), Ordering::Relaxed);
            self.out_peak.store(0f32.to_bits(), Ordering::Relaxed);
            self.vad_rms.store((-120f32).to_bits(), Ordering::Relaxed);
            self.voice_rms.store((-120f32).to_bits(), Ordering::Relaxed);
            self.non_media_rms.store((-120f32).to_bits(), Ordering::Relaxed);
            {
                *lock(&self.tap) = TapState::default();
            }
            self.silent_output.store(false, Ordering::Release);
            self.cond.notify_all();
        }
    }

    pub fn is_silent_tap(&self) -> bool {
        self.silent_output.load(Ordering::Acquire)
    }

    pub fn clear_tap(&self) {
        let mut tap = lock(&self.tap);
        tap.samples.clear();
        tap.total_frames = 0;
        tap.nonzero_frames = 0;
        tap.sum_sq = 0.0;
        tap.peak = 0;
    }

    pub fn tap_snapshot(&self) -> TapStats {
        let active_sources = {
            let st = lock(&self.state);
            st.voices.len() + st.pending.len()
        };
        let tap = lock(&self.tap);
        TapStats {
            silent_gate_active: self.silent_output.load(Ordering::Acquire),
            tap_enabled: tap.enabled,
            sample_rate: self.rate,
            total_frames: tap.total_frames,
            buffered_frames: tap.samples.len(),
            nonzero_frames: tap.nonzero_frames,
            rms_dbfs: if tap.total_frames > 0 {
                crate::stats::dbfs(tap.sum_sq, tap.total_frames) as f32
            } else {
                -120.0
            },
            peak: (tap.peak as f32 / 32768.0).min(1.0),
            active_sources,
        }
    }

    pub fn tap_samples(&self, max_frames: usize) -> Vec<i16> {
        let tap = lock(&self.tap);
        let len = tap.samples.len();
        let take = if max_frames == 0 { len } else { len.min(max_frames) };
        tap.samples.iter().skip(len - take).copied().collect()
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// Frames a stream must have buffered before it starts, unless finished.
    fn stream_min_start(&self) -> usize {
        crate::player::stream_prebuffer_frames(self.rate)
    }

    fn fade_frames(&self) -> usize {
        (self.rate as usize / 100).max(1)
    }

    pub fn next_id(&self) -> SourceId {
        SourceId(self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    pub fn set_volume(&self, v: f32) {
        let v = if v.is_finite() {
            v.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.volume.store(v.to_bits(), Ordering::Relaxed);
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Ordering::Relaxed))
    }

    pub fn set_speaker_muted(&self, muted: bool) {
        self.speaker_muted.store(muted, Ordering::Release);
    }

    pub fn is_speaker_muted(&self) -> bool {
        self.speaker_muted.load(Ordering::Acquire)
    }

    pub fn set_rail_gain(&self, rail: AudioRail, gain: f32) {
        let gain = if gain.is_finite() {
            gain.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.rail_gains[rail.index()].store(gain.to_bits(), Ordering::Relaxed);
    }

    pub fn rail_gain(&self, rail: AudioRail) -> f32 {
        f32::from_bits(self.rail_gains[rail.index()].load(Ordering::Relaxed))
    }

    /// Set the multiplicative ducking factor for `AudioRail::Media` (`0.0..=1.0`),
    /// composing cleanly with `set_rail_gain(AudioRail::Media, ...)` without clobbering it.
    pub fn set_media_duck_gain(&self, gain: f32) {
        let gain = if gain.is_finite() {
            gain.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.media_duck_gain.store(gain.to_bits(), Ordering::Relaxed);
    }

    pub fn media_duck_gain(&self) -> f32 {
        f32::from_bits(self.media_duck_gain.load(Ordering::Relaxed))
    }

    /// Set the multiplicative voice/ringing ducking factor for `AudioRail::Media` (`0.0..=1.0`),
    /// composing orthogonally with `set_rail_gain(AudioRail::Media, ...)` and `set_media_duck_gain`.
    pub fn set_voice_media_duck_gain(&self, gain: f32) {
        let gain = if gain.is_finite() {
            gain.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.voice_media_duck_gain
            .store(gain.to_bits(), Ordering::Relaxed);
    }

    pub fn voice_media_duck_gain(&self) -> f32 {
        f32::from_bits(self.voice_media_duck_gain.load(Ordering::Relaxed))
    }

    pub fn output_level(&self) -> Level {
        Level {
            rms_dbfs: f32::from_bits(self.out_rms.load(Ordering::Relaxed)),
            peak: f32::from_bits(self.out_peak.load(Ordering::Relaxed)),
        }
    }

    pub fn vad_output_rms_dbfs(&self) -> f32 {
        f32::from_bits(self.vad_rms.load(Ordering::Relaxed))
    }

    pub fn voice_output_rms_dbfs(&self) -> f32 {
        f32::from_bits(self.voice_rms.load(Ordering::Relaxed))
    }

    pub fn non_media_output_rms_dbfs(&self) -> f32 {
        f32::from_bits(self.non_media_rms.load(Ordering::Relaxed))
    }

    /// Output frames mixed so far.
    #[cfg(any(test, feature = "qa"))]
    pub fn position(&self) -> u64 {
        lock(&self.state).pos
    }

    pub fn add_clip(
        &self,
        id: SourceId,
        clip: Arc<Clip>,
        times: u32,
        gap: Duration,
        at: Option<u64>,
    ) {
        self.add_clip_on_rail(id, clip, times, gap, at, AudioRail::Earcon);
    }

    pub fn add_clip_on_rail(
        &self,
        id: SourceId,
        clip: Arc<Clip>,
        times: u32,
        gap: Duration,
        at: Option<u64>,
        rail: AudioRail,
    ) {
        let gap = (gap.as_secs_f64() * self.rate as f64).round() as usize;
        self.add(
            id,
            rail,
            Kind::Clip {
                clip,
                pos: 0,
                repeats_left: times.max(1),
                gap,
                gap_left: 0,
            },
            at,
        );
    }

    pub fn add_idle_clip(&self, clip: Arc<Clip>) -> Option<SourceId> {
        let mut st = lock(&self.state);
        if st.busy() {
            return None;
        }
        let id = self.next_id();
        st.add(
            id,
            AudioRail::Earcon,
            Kind::Clip {
                clip,
                pos: 0,
                repeats_left: 1,
                gap: 0,
                gap_left: 0,
            },
            None,
            true,
        );
        drop(st);
        self.cond.notify_all();
        Some(id)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn add_stream(&self, id: SourceId, shared: Arc<StreamShared>) {
        self.add_stream_on_rail(id, shared, AudioRail::Voice);
    }

    pub fn add_stream_on_rail(
        &self,
        id: SourceId,
        shared: Arc<StreamShared>,
        rail: AudioRail,
    ) {
        self.add(
            id,
            rail,
            Kind::Stream {
                shared,
                started: false,
                gain_now: 1.0,
                needs_fade_in: rail == AudioRail::Media,
                smooth_boundary_underrun: rail == AudioRail::Media,
                last_sample: 0.0,
            },
            None,
        );
    }

    pub fn add_ambient(&self, id: SourceId, kind: AmbientKind) {
        self.add(
            id,
            AudioRail::Media,
            Kind::Ambient(AmbientSynth::new(kind, self.rate)),
            None,
        );
    }

    pub fn add_loop_clip(&self, id: SourceId, loop_clip: Arc<GaplessLoopClip>) {
        self.add(
            id,
            AudioRail::Media,
            Kind::LoopClip { loop_clip, pos: 0 },
            None,
        );
    }

    fn add(&self, id: SourceId, rail: AudioRail, kind: Kind, at: Option<u64>) {
        let fade = self.fade_frames();
        let mut st = lock(&self.state);
        if rail == AudioRail::Media {
            // System-level single-media invariant: at most one `AudioRail::Media` owner plays at a
            // time (Voice, Alarm, and Earcon rails remain independent). Any prior Media voice
            // smoothly fades out from its instantaneous gain over 10 ms and closes so competing
            // receivers (including long sleep-timer fades) can never overlap or click.
            for v in st.voices.iter_mut() {
                if v.rail == AudioRail::Media {
                    if let Kind::Stream { shared, .. } = &v.kind {
                        let mut b = lock(&shared.buf);
                        b.preempted = true;
                        drop(b);
                        shared.space_cond.notify_all();
                    }
                    if v.fade.as_ref().is_none_or(|f| f.left > fade) {
                        let start_gain = v.fade.map_or(1.0, |f| f.current_gain());
                        v.fade = Some(FadeState {
                            left: fade,
                            total: fade,
                            start_gain,
                            log: false,
                        });
                    }
                }
            }
        }
        st.add(id, rail, kind, at, false);
        drop(st);
        self.cond.notify_all();
    }

    /// Starts a 10 ms fade; `Stopped` follows. No effect on a source already fully mixed
    /// (its `Finished` comes when it leaves the pcm).
    pub fn stop(&self, id: SourceId) {
        let fade = self.fade_frames();
        let mut st = lock(&self.state);
        for v in st
            .voices
            .iter_mut()
            .filter(|v| v.id == id && v.fade.as_ref().is_none_or(|f| f.left > fade))
        {
            let start_gain = v.fade.map_or(1.0, |f| f.current_gain());
            v.fade = Some(FadeState {
                left: fade,
                total: fade,
                start_gain,
                log: false,
            });
        }
        drop(st);
        self.cond.notify_all();
    }

    /// Starts a logarithmic (`-60 dB` over `duration`) fade-out on `id`; `Stopped` follows.
    pub fn fade_out_source(&self, id: SourceId, duration: Duration) {
        let fade = ((duration.as_secs_f64() * self.rate as f64).round() as usize).max(1);
        let mut st = lock(&self.state);
        for v in st
            .voices
            .iter_mut()
            .filter(|v| v.id == id && v.fade.as_ref().is_none_or(|f| f.left > fade))
        {
            let start_gain = v.fade.map_or(1.0, |f| f.current_gain());
            v.fade = Some(FadeState {
                left: fade,
                total: fade,
                start_gain,
                log: true,
            });
        }
        drop(st);
        self.cond.notify_all();
    }

    pub fn stop_all(&self) {
        let fade = self.fade_frames();
        let mut st = lock(&self.state);
        for v in st
            .voices
            .iter_mut()
            .filter(|v| v.fade.as_ref().is_none_or(|f| f.left > fade))
        {
            let start_gain = v.fade.map_or(1.0, |f| f.current_gain());
            v.fade = Some(FadeState {
                left: fade,
                total: fade,
                start_gain,
                log: false,
            });
        }
        drop(st);
        self.cond.notify_all();
    }

    /// True while the source is mixed, scheduled, or not yet out of the pcm.
    pub fn is_active(&self, id: SourceId) -> bool {
        let st = lock(&self.state);
        st.voices.iter().any(|v| v.id == id) || st.pending.iter().any(|p| p.0 == id)
    }

    /// Something is playing, scheduled, or waiting to leave the pcm.
    pub fn busy(&self) -> bool {
        lock(&self.state).busy()
    }

    /// Something can be mixed right now (a clip, scheduled or playing, or a stream with data
    /// or finished). Streams waiting for their data do not count: the non-real-time file
    /// backend paces those periods like a card instead of racing ahead.
    pub fn has_work(&self) -> bool {
        let st = lock(&self.state);
        let min_start = self.stream_min_start();
        st.voices.iter().any(|v| match &v.kind {
            Kind::Clip { .. } | Kind::Ambient(_) | Kind::LoopClip { .. } => true,
            Kind::Stream {
                shared, started, ..
            } => {
                let b = lock(&shared.buf);
                b.finished
                    || v.fade.is_some()
                    || (*started && !b.data.is_empty())
                    || b.data.len() >= min_start
            }
        })
    }

    /// A started, unfinished stream holds less than `frames`.
    pub fn stream_starving(&self, frames: usize) -> bool {
        let st = lock(&self.state);
        st.voices.iter().any(|v| match &v.kind {
            Kind::Stream {
                shared, started, ..
            } if *started && v.fade.is_none() => {
                let b = lock(&shared.buf);
                !b.finished && b.data.len() < frames
            }
            _ => false,
        })
    }

    /// Waits until something is queued (or `timeout`).
    pub fn wait_for_work(&self, timeout: Duration) {
        let st = lock(&self.state);
        if !st.busy() {
            let _ = self.cond.wait_timeout(st, timeout);
        }
    }

    /// Wakes a playback thread waiting in `wait_for_work`.
    pub fn wake(&self) {
        self.cond.notify_all();
    }

    /// Moves the timeline forward (close policy: time passed while the pcm was closed) and
    /// returns the new position, which the caller's count of written frames must follow.
    pub fn skip_to(&self, frame: u64) -> u64 {
        let mut st = lock(&self.state);
        st.pos = st.pos.max(frame);
        st.pos
    }

    /// Sources whose last sample is now out of the pcm (`played` = frames that left it).
    pub fn retire(&self, played: u64) -> Vec<SourceId> {
        let mut st = lock(&self.state);
        let mut out = Vec::new();
        st.pending.retain(|&(id, end)| {
            if end <= played {
                out.push(id);
                false
            } else {
                true
            }
        });
        out
    }

    /// Mixes `out.len() / channels` interleaved frames.
    pub fn render(&self, out: &mut [i16], channels: usize) -> Rendered {
        let channels = channels.max(1);
        let frames = out.len() / channels;
        let min_start = self.stream_min_start();
        let mut res = Rendered::default();
        let mut st = lock(&self.state);
        let (p0, p1) = (st.pos, st.pos + frames as u64);
        let mut rail_gains = AudioRail::ALL.map(|r| self.rail_gain(r));
        rail_gains[AudioRail::Media.index()] *= self.media_duck_gain();
        let voice_duck_prev = st.voice_media_duck_now;
        let voice_duck_target = self.voice_media_duck_gain();
        let State {
            voices,
            pending,
            acc_alarm,
            acc_other,
            tmp,
            tap_scratch,
            voice_media_duck_now,
            ..
        } = &mut *st;
        acc_alarm.clear();
        acc_alarm.resize(frames, 0.0);
        acc_other.clear();
        acc_other.resize(frames, 0.0);
        tmp.clear();
        tmp.resize(frames, 0.0);
        let mut voice_sum = 0f64;
        let mut non_media_other_sum = 0f64;
        let mut alarm_sum = 0f64;

        let competing_source = voices.len() > 1;
        let feedback_only = matches!(voices.as_slice(), [v] if v.idle_feedback);
        for v in voices.iter_mut() {
            // A reply, alarm or other sound may arrive after play_if_idle accepted a cue.
            // Give the entire next period to that source, even before the UI changes phase.
            if v.idle_feedback && competing_source {
                v.done = Some(Done::Stopped);
                continue;
            }
            if v.fade.is_some_and(|f| !f.log) && v.first.is_none() {
                // Stopped before it made a sound: nothing to fade.
                v.done = Some(Done::Stopped);
                continue;
            }
            if v.start_at >= p1 {
                continue;
            }
            let first = (v.start_at.saturating_sub(p0) as usize).min(frames);
            let buf = &mut tmp[first..frames];
            buf.fill(0.0);
            let (n, ended, produced) = fill(&mut v.kind, buf, min_start, &mut res.starved);
            if let Kind::Stream {
                shared, gain_now, ..
            } = &mut v.kind
            {
                let target = f32::from_bits(shared.gain.load(Ordering::Relaxed)).clamp(0.0, 1.0);
                if target != 1.0 || *gain_now != 1.0 {
                    ramp(&mut buf[..n], *gain_now, target);
                }
                *gain_now = target;
            }
            if produced && v.first.is_none() {
                v.first = Some(p0 + first as u64);
            }
            let mut stopped = false;
            if let Some(fade) = v.fade.as_mut() {
                for s in buf[..n].iter_mut() {
                    let g = fade.current_gain();
                    *s *= g;
                    fade.left = fade.left.saturating_sub(1);
                }
                if fade.left == 0 || ended || (n == 0 && !fade.log) {
                    stopped = true;
                }
            }
            let rg = rail_gains[v.rail.index()];
            let is_media_rail = v.rail == AudioRail::Media;
            let is_voice_rail = v.rail == AudioRail::Voice;
            let is_alarm_rail = v.rail == AudioRail::Alarm;
            // Keep feedback in the echo reference and output meter, but never let it
            // gate the microphone like an assistant reply or a Sound Pack.
            let is_non_media_other = !is_media_rail && !is_alarm_rail && !v.idle_feedback;
            let dst = if is_alarm_rail {
                &mut acc_alarm[first..first + n]
            } else {
                &mut acc_other[first..first + n]
            };
            let denom = frames.max(1) as f32;
            let ramp_voice_duck = is_media_rail && voice_duck_prev != voice_duck_target;
            let const_voice_duck = if is_media_rail { voice_duck_target } else { 1.0 };
            for (idx, (a, &s)) in dst.iter_mut().zip(&buf[..n]).enumerate() {
                let voice_duck = if ramp_voice_duck {
                    let t = (first + idx + 1) as f32 / denom;
                    voice_duck_prev + (voice_duck_target - voice_duck_prev) * t
                } else {
                    const_voice_duck
                };
                let scaled = s * rg * voice_duck;
                *a += scaled;
                let sq = f64::from(scaled) * f64::from(scaled);
                if is_voice_rail {
                    voice_sum += sq;
                }
                if is_non_media_other {
                    non_media_other_sum += sq;
                } else if is_alarm_rail {
                    alarm_sum += sq;
                }
            }
            if stopped {
                v.done = Some(Done::Stopped);
            } else if ended {
                v.done = Some(Done::Ended(p0 + (first + n) as u64));
            }
        }
        *voice_media_duck_now = voice_duck_target;

        voices.retain_mut(|v| match v.done.take() {
            None => true,
            Some(Done::Stopped) => {
                if let Kind::Stream { shared, .. } = &v.kind {
                    let mut b = lock(&shared.buf);
                    b.closed = true;
                    b.data.clear();
                    drop(b);
                    shared.space_cond.notify_all();
                }
                res.stopped.push(v.id);
                false
            }
            Some(Done::Ended(end)) => {
                res.ended.push(Ended {
                    id: v.id,
                    start: v.first.unwrap_or(end),
                    end,
                });
                pending.push((v.id, end));
                false
            }
        });

        let muted = self.is_speaker_muted();
        let master_vol = self.volume();
        let other_vol = if muted { 0.0 } else { master_vol };
        let alarm_vol = master_vol;
        let silent = self.silent_output.load(Ordering::Acquire);
        let mut sum = 0f64;
        let mut peak = 0i32;
        let tap_enabled = lock(&self.tap).enabled;
        if tap_enabled {
            tap_scratch.clear();
            if tap_scratch.capacity() < frames {
                tap_scratch.reserve(frames - tap_scratch.len());
            }
        }
        for ((frame, &a_alarm), &a_other) in out
            .chunks_exact_mut(channels)
            .zip(acc_alarm.iter())
            .zip(acc_other.iter())
        {
            let s = soft_limit_minus_2dbfs(a_alarm * alarm_vol + a_other * other_vol);
            sum += (s as f64) * (s as f64);
            peak = peak.max((s as i32).abs());
            if tap_enabled {
                tap_scratch.push(s);
            }
            if silent {
                frame.fill(0);
            } else {
                frame.fill(s);
            }
        }
        if tap_enabled {
            let mut tap = lock(&self.tap);
            if tap.enabled {
                let cap = tap.capacity.max(1);
                for &s in tap_scratch.iter() {
                    if tap.samples.len() >= cap {
                        tap.samples.pop_front();
                    }
                    tap.samples.push_back(s);
                    tap.total_frames += 1;
                    if s.unsigned_abs() > 2 {
                        tap.nonzero_frames += 1;
                    }
                    tap.sum_sq += (s as f64) * (s as f64);
                    tap.peak = tap.peak.max((s as i32).abs());
                }
            }
        }
        res.active_audio = !silent && peak > 0;
        let normal_busy = peak > 0 || !st.voices.is_empty();
        st.pos = p1;
        drop(st);
        if let Some(us) = &self.ultrasonic {
            us.mix_period(out, channels, self.rate, silent || muted, normal_busy);
        }
        let out_dbfs = crate::stats::dbfs(sum, frames as u64) as f32;
        self.out_rms.store(out_dbfs.to_bits(), Ordering::Relaxed);
        // Feedback is exclusive, so it can be removed from VAD without subtracting
        // samples from the physical output or the echo canceller's reference.
        let vad_dbfs = if feedback_only { -120.0 } else { out_dbfs };
        self.vad_rms.store(vad_dbfs.to_bits(), Ordering::Relaxed);
        self.out_peak.store(
            (peak as f32 / 32768.0).min(1.0).to_bits(),
            Ordering::Relaxed,
        );
        self.voice_rms.store(
            (crate::stats::dbfs(voice_sum * f64::from(other_vol) * f64::from(other_vol), frames as u64)
                as f32)
                .to_bits(),
            Ordering::Relaxed,
        );
        let non_media_sum = non_media_other_sum * f64::from(other_vol) * f64::from(other_vol)
            + alarm_sum * f64::from(alarm_vol) * f64::from(alarm_vol);
        self.non_media_rms.store(
            (crate::stats::dbfs(non_media_sum, frames as u64) as f32).to_bits(),
            Ordering::Relaxed,
        );
        res
    }
}

/// Fills `out` from one source. Returns (frames occupied, ended at that point, produced any
/// real sample).
fn fill(
    kind: &mut Kind,
    out: &mut [f32],
    min_start: usize,
    starved: &mut bool,
) -> (usize, bool, bool) {
    let want = out.len();
    match kind {
        Kind::Clip {
            clip,
            pos,
            repeats_left,
            gap,
            gap_left,
        } => {
            let samples = &clip.samples;
            let len = samples.len();
            let mut i = 0;
            let mut ended = false;
            let produced = true;
            loop {
                if *gap_left > 0 {
                    if i == want {
                        break;
                    }
                    let k = (*gap_left).min(want - i);
                    i += k;
                    *gap_left -= k;
                    continue;
                }
                if *pos >= len {
                    if *repeats_left > 1 {
                        *repeats_left -= 1;
                        *pos = 0;
                        *gap_left = *gap;
                        continue;
                    }
                    ended = true;
                    break;
                }
                if i == want {
                    break;
                }
                let k = (len - *pos).min(want - i);
                for (o, &s) in out[i..i + k].iter_mut().zip(&samples[*pos..*pos + k]) {
                    *o = s as f32;
                }
                *pos += k;
                i += k;
            }
            (i, ended, produced)
        }
        Kind::Stream {
            shared,
            started,
            needs_fade_in,
            smooth_boundary_underrun,
            last_sample,
            ..
        } => {
            let mut b = lock(&shared.buf);
            if b.flushed {
                b.flushed = false;
                *started = false;
                *needs_fade_in = true;
                *last_sample = 0.0;
            }
            let is_done = b.finished || b.closed || b.preempted;
            if !*started {
                if is_done && b.data.is_empty() {
                    return (0, true, false);
                }
                if is_done || b.data.len() >= min_start {
                    *started = true;
                } else {
                    return (0, false, false);
                }
            }
            let k = want.min(b.data.len());
            for (o, s) in out[..k].iter_mut().zip(b.data.drain(..k)) {
                *o = s;
            }
            if k > 0 && shared.max_frames.is_some() {
                shared.space_cond.notify_all();
            }
            let is_starving = k < want && !is_done;
            if *needs_fade_in && k > 0 {
                // Linear 5 ms (240 frames @ 48 kHz) de-click fade-in using `(i + 1) / ramp_len`
                // so frame 0 remains strictly non-zero for non-zero inputs.
                let ramp_len = k.min(240);
                for (i, s) in out[..ramp_len].iter_mut().enumerate() {
                    *s *= (i + 1) as f32 / ramp_len as f32;
                }
                *needs_fade_in = false;
            }
            if is_starving {
                // Taper starvation onset cleanly even when starvation hits on an exact period boundary.
                if k > 0 {
                    let tail = k.min(128);
                    let start = k - tail;
                    for (i, s) in out[start..k].iter_mut().enumerate() {
                        *s *= (tail - 1 - i) as f32 / tail as f32;
                    }
                    *last_sample = out[k - 1];
                } else if *smooth_boundary_underrun && last_sample.abs() > 1.0 {
                    let tail = want.min(128);
                    for (i, s) in out[..tail].iter_mut().enumerate() {
                        *s = *last_sample * (tail - 1 - i) as f32 / tail as f32;
                    }
                    *last_sample = 0.0;
                }
                *needs_fade_in = true;
                *starved = true;
                (want, false, true)
            } else if k < want {
                *last_sample = 0.0;
                (k, true, true)
            } else {
                *last_sample = if is_done && b.data.is_empty() {
                    0.0
                } else {
                    out[k - 1]
                };
                (k, is_done && b.data.is_empty(), true)
            }
        }
        Kind::Ambient(synth) => {
            synth.fill(out);
            (want, false, true)
        }
        Kind::LoopClip { loop_clip, pos } => {
            let samples = loop_clip.samples();
            let len = samples.len();
            if len == 0 {
                return (0, true, false);
            }
            let mut written = 0;
            while written < want {
                let avail = len - *pos;
                let k = avail.min(want - written);
                out[written..written + k].copy_from_slice(&samples[*pos..*pos + k]);
                *pos = (*pos + k) % len;
                written += k;
            }
            (want, false, true)
        }
    }
}

/// Scales `buf` by a gain going linearly from `from` to `to` (no click when ducking).
fn ramp(buf: &mut [f32], from: f32, to: f32) {
    let n = buf.len().max(1) as f32;
    for (i, s) in buf.iter_mut().enumerate() {
        *s *= from + (to - from) * (i + 1) as f32 / n;
    }
}

/// −2.0 dBFS ceiling in `i16` counts (`32767 * 10^(-2/20) ≈ 26027.7`), preventing ThinkSmart
/// enclosure rattle distortion and hard clipping on overlapping sources.
pub(crate) const SOFT_LIMIT_CEIL: f32 = 26_027.7;
/// −4.0 dBFS soft-knee onset (`32767 * 10^(-4/20) ≈ 20674.0`): signals at or below this level
/// pass through linearly and bit-exactly.
pub(crate) const SOFT_LIMIT_KNEE: f32 = 20_674.0;
const SOFT_LIMIT_HEADROOM: f32 = SOFT_LIMIT_CEIL - SOFT_LIMIT_KNEE;

/// Smooth C¹ soft-knee limiter capping output at −2.0 dBFS (`±26028`) while staying bit-exact
/// below −4.0 dBFS (`±20674`).
pub(crate) fn soft_limit_minus_2dbfs(x: f32) -> i16 {
    if !x.is_finite() {
        return 0;
    }
    let ax = x.abs();
    let y = if ax <= SOFT_LIMIT_KNEE {
        x
    } else {
        let excess = (ax - SOFT_LIMIT_KNEE) / SOFT_LIMIT_HEADROOM;
        x.signum() * (SOFT_LIMIT_KNEE + SOFT_LIMIT_HEADROOM * excess.tanh())
    };
    saturate(y.round() as i32)
}

/// i32 mix bus to i16 with saturation (never wraps, never panics).
pub(crate) fn saturate(x: i32) -> i16 {
    x.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(samples: Vec<i16>) -> Arc<Clip> {
        Arc::new(Clip { samples })
    }

    /// Renders until idle (or `max` frames), mono; returns (signal, all ended, all stopped).
    fn run(m: &MixBus, max: usize, period: usize) -> (Vec<i16>, Vec<Ended>, Vec<SourceId>) {
        let mut out = Vec::new();
        let (mut ended, mut stopped) = (Vec::new(), Vec::new());
        let mut buf = vec![0i16; period];
        while out.len() < max {
            let r = m.render(&mut buf, 1);
            out.extend_from_slice(&buf);
            ended.extend(r.ended);
            stopped.extend(r.stopped);
            let pos = m.position();
            m.retire(pos);
            if !m.busy() {
                break;
            }
        }
        (out, ended, stopped)
    }

    #[test]
    fn clip_lands_on_requested_frame_and_ends_exactly() {
        let m = MixBus::new(48000, 1.0);
        let id = m.next_id();
        m.add_clip(id, clip(vec![1000; 4800]), 1, Duration::ZERO, Some(30_000));
        let (out, ended, _) = run(&m, 96000, 960);
        assert_eq!(out.iter().position(|&s| s != 0), Some(30_000));
        assert_eq!(out.iter().rposition(|&s| s != 0), Some(34_799));
        assert_eq!(
            ended,
            vec![Ended {
                id,
                start: 30_000,
                end: 34_800
            }]
        );
    }

    #[test]
    fn overlapping_clips_saturate() {
        let ceil = SOFT_LIMIT_CEIL.round() as i16;
        let m = MixBus::new(48000, 1.0);
        for v in [i16::MAX, i16::MAX, i16::MAX, i16::MIN] {
            let id = m.next_id();
            m.add_clip(id, clip(vec![v; 4800]), 1, Duration::ZERO, None);
        }
        let mut buf = vec![0i16; 480 * 2];
        let r = m.render(&mut buf, 2);
        assert!(r.active_audio);
        assert!(
            buf.iter().all(|&s| s >= ceil - 2 && s <= ceil),
            "expected -2 dBFS soft-limit near {ceil}, got {}",
            buf[0]
        );
        let m = MixBus::new(48000, 1.0);
        for _ in 0..3 {
            let id = m.next_id();
            m.add_clip(id, clip(vec![i16::MIN; 480]), 1, Duration::ZERO, None);
        }
        m.render(&mut buf, 2);
        assert!(
            buf.iter().all(|&s| s <= -ceil + 2 && s >= -ceil),
            "expected negative -2 dBFS soft-limit near -{ceil}, got {}",
            buf[0]
        );
        assert_eq!(saturate(i32::MIN), i16::MIN);
    }

    #[test]
    fn soft_limiter_preserves_linear_region_and_caps_at_minus_2_dbfs() {
        let ceil = SOFT_LIMIT_CEIL.round() as i16;
        for v in [-20_000, -10_000, -500, 0, 500, 10_000, 20_000] {
            assert_eq!(soft_limit_minus_2dbfs(v as f32), v, "linear at {v}");
        }
        // Monotonic and strictly bounded at -2 dBFS even under massive overload.
        let mut prev = 20_000i16;
        for v in [22_000, 26_000, 32_767, 65_535, 200_000] {
            let out = soft_limit_minus_2dbfs(v as f32);
            assert!(out >= prev && out <= ceil, "v={v} out={out} prev={prev}");
            prev = out;
        }
        assert_eq!(soft_limit_minus_2dbfs(f32::NAN), 0);
    }

    #[test]
    fn repeated_clip_with_gaps() {
        let m = MixBus::new(1000, 1.0);
        let id = m.next_id();
        m.add_clip(id, clip(vec![5; 100]), 3, Duration::from_millis(1000), None);
        let (out, ended, _) = run(&m, 100_000, 64);
        let on: Vec<usize> = out
            .windows(2)
            .enumerate()
            .filter(|(_, w)| w[0] == 0 && w[1] != 0)
            .map(|(i, _)| i + 1)
            .collect();
        assert_eq!(out[0], 5);
        assert_eq!(on, vec![1100, 2200]);
        assert_eq!(ended[0].end, 2300);
    }

    #[test]
    fn volume_scales_the_mix() {
        let m = MixBus::new(48000, 0.5);
        let id = m.next_id();
        m.add_clip(id, clip(vec![10000; 960]), 1, Duration::ZERO, None);
        let mut buf = vec![0i16; 960];
        m.render(&mut buf, 1);
        assert!(buf.iter().all(|&s| s == 5000));
        assert!((m.output_level().peak - 5000.0 / 32768.0).abs() < 1e-4);
    }

    #[test]
    fn stop_fades_and_reports_stopped_only() {
        let m = MixBus::new(48000, 1.0);
        let id = m.next_id();
        m.add_clip(id, clip(vec![16000; 48000]), 1, Duration::ZERO, None);
        let mut buf = vec![0i16; 960];
        m.render(&mut buf, 1);
        m.stop(id);
        let (out, ended, stopped) = run(&m, 48000, 960);
        assert!(ended.is_empty());
        assert_eq!(stopped, vec![id]);
        // The fade is 480 frames long, linear, starting from full level.
        let steps = std::iter::once(16000 - out[0] as i32)
            .chain(out.windows(2).map(|w| w[0] as i32 - w[1] as i32))
            .map(i32::abs)
            .max()
            .unwrap();
        assert!(steps < 3277, "step {steps}");
        assert!(out[480..].iter().all(|&s| s == 0));
    }

    #[test]
    fn stream_waits_for_50_ms_then_finishes_once() {
        let m = MixBus::new(48000, 1.0);
        let id = m.next_id();
        let sh = Arc::new(StreamShared::default());
        m.add_stream(id, sh.clone());
        lock(&sh.buf).data.extend(std::iter::repeat_n(100.0, 2000));
        let mut buf = vec![0i16; 960];
        let r = m.render(&mut buf, 1);
        assert!(
            buf.iter().all(|&s| s == 0) && r.ended.is_empty(),
            "under 50 ms"
        );
        lock(&sh.buf).data.extend(std::iter::repeat_n(100.0, 400));
        let r = m.render(&mut buf, 1);
        assert!(buf.iter().all(|&s| s == 100) && !r.starved);
        lock(&sh.buf).finished = true;
        let (out, ended, stopped) = run(&m, 48000, 960);
        assert_eq!(out.iter().filter(|&&s| s == 100).count(), 2400 - 960);
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].end - ended[0].start, 2400);
        assert!(stopped.is_empty());
    }

    #[test]
    fn finished_stream_without_data_ends_at_once() {
        let m = MixBus::new(48000, 1.0);
        let id = m.next_id();
        let sh = Arc::new(StreamShared::default());
        m.add_stream(id, sh.clone());
        lock(&sh.buf).finished = true;
        let mut buf = vec![0i16; 960];
        let r = m.render(&mut buf, 1);
        assert_eq!(r.ended.len(), 1);
        assert_eq!(r.ended[0].start, r.ended[0].end);
        assert!(m.is_active(id), "waits to leave the pcm");
        assert_eq!(m.retire(960), vec![id]);
        assert!(!m.is_active(id));
    }

    #[test]
    fn starved_stream_plays_silence_and_counts() {
        let m = MixBus::new(48000, 1.0);
        let id = m.next_id();
        let sh = Arc::new(StreamShared::default());
        m.add_stream(id, sh.clone());
        lock(&sh.buf).data.extend(std::iter::repeat_n(7.0, 4800));
        let mut buf = vec![0i16; 960];
        for _ in 0..5 {
            assert!(!m.render(&mut buf, 1).starved);
        }
        assert!(m.stream_starving(960));
        assert!(m.render(&mut buf, 1).starved);
        assert!(buf.iter().all(|&s| s == 0));
        assert!(m.is_active(id));
    }

    #[test]
    fn stream_gain_ramps_over_one_period() {
        let m = MixBus::new(48000, 1.0);
        let id = m.next_id();
        let sh = Arc::new(StreamShared::default());
        m.add_stream(id, sh.clone());
        lock(&sh.buf)
            .data
            .extend(std::iter::repeat_n(1000.0, 48000));
        let mut buf = vec![0i16; 960];
        m.render(&mut buf, 1);
        assert!(buf.iter().all(|&s| s == 1000));
        sh.gain.store(0.2f32.to_bits(), Ordering::Relaxed);
        m.render(&mut buf, 1);
        // Down smoothly: never a jump of more than a few steps, ending at the target.
        assert!(buf.windows(2).all(|w| (w[0] - w[1]).abs() <= 2), "no click");
        assert_eq!(buf[959], 200);
        m.render(&mut buf, 1);
        assert!(buf.iter().all(|&s| s == 200));
        sh.gain.store(1f32.to_bits(), Ordering::Relaxed);
        m.render(&mut buf, 1);
        assert_eq!(buf[959], 1000);
    }

    #[test]
    fn speaker_mute_silences_the_mix_without_changing_gain_or_the_qa_gate() {
        let m = MixBus::new(48_000, 0.5);
        let id = m.next_id();
        m.add_clip(id, clip(vec![12_000; 4_800]), 1, Duration::ZERO, None);
        let mut samples = [0; 960];
        m.set_speaker_muted(true);
        assert!(!m.render(&mut samples, 1).active_audio);
        assert!(samples.iter().all(|&s| s == 0));
        assert_eq!(m.volume(), 0.5);
        assert!(!m.is_silent_tap());

        m.set_silent_tap(true, 960);
        m.render(&mut samples, 1);
        assert_eq!(m.tap_snapshot().nonzero_frames, 0);
        m.set_speaker_muted(false);
        m.render(&mut samples, 1);
        assert!(samples.iter().all(|&s| s == 0));
        assert_eq!(m.tap_snapshot().nonzero_frames, 960);
    }

    #[test]
    fn silent_tap_zeros_hardware_output_captures_signal_and_purges_before_unmute() {
        let m = MixBus::new(48_000, 1.0);
        m.set_silent_tap(true, 48_000);
        assert!(m.is_silent_tap());

        let id = m.next_id();
        m.add_clip(id, clip(vec![12_000; 4_800]), 1, Duration::ZERO, None);
        let mut hw_buf = vec![999i16; 960 * 2];
        let r = m.render(&mut hw_buf, 2);
        assert!(
            hw_buf.iter().all(|&s| s == 0),
            "hardware PCM must be 100% digital zero while silent tap is active"
        );
        assert!(!r.active_audio, "physical speaker is silent so AEC stays idle");
        assert!(
            m.output_level().peak > 0.3,
            "UI wave meter still sees real internal signal"
        );
        let snap = m.tap_snapshot();
        assert_eq!(snap.total_frames, 960);
        assert_eq!(snap.nonzero_frames, 960);
        assert_eq!(m.tap_samples(10), vec![12_000; 10]);

        // Releasing silent tap while 3,840 samples remain MUST purge active voices first.
        m.set_silent_tap(false, 0);
        assert!(!m.is_silent_tap());
        assert_eq!(m.tap_snapshot().buffered_frames, 0);
        assert_eq!(lock(&m.tap).samples.capacity(), 0);
        assert!(!m.busy(), "active QA voices must be purged before unmuting");
        let mut after_buf = vec![999i16; 960 * 2];
        m.render(&mut after_buf, 2);
        assert!(
            after_buf.iter().all(|&s| s == 0),
            "zero leftover QA tail may leak after releasing silent tap"
        );
    }

    #[test]
    fn ultrasonic_respects_silent_tap_and_pauses_during_playback_reverb_tail() {
        let us = Arc::new(crate::ultrasonic::UltrasonicShared::new(
            crate::ultrasonic::UltrasonicConfig::default(),
            48_000,
        ));
        let m = MixBus::with_ultrasonic(48_000, 1.0, Some(us.clone()));

        // 1. Normal idle state: MixBus emits ultrasonic chirp without waking AEC or UI meter.
        let mut buf = vec![0i16; 960 * 2];
        let r = m.render(&mut buf, 2);
        assert!(
            buf.iter().any(|&s| s != 0),
            "expected ultrasonic chirp to mix into idle 48 kHz buffer"
        );
        assert!(
            !r.active_audio,
            "ultrasonic chirp must not trigger AEC active_audio"
        );
        assert_eq!(m.output_level().peak, 0.0, "UI meter must ignore ultrasonic");

        // 2. Triple-locked 0 dB silent_output invariant: bit-exact 0i16 + zero AudioTap contamination.
        m.set_silent_tap(true, 48_000);
        for _ in 0..15 {
            let mut silent_buf = vec![123i16; 960 * 2];
            let rs = m.render(&mut silent_buf, 2);
            assert!(
                silent_buf.iter().all(|&s| s == 0),
                "hardware output must be bit-exact 0i16 during silent_output"
            );
            assert!(!rs.active_audio);
        }
        let snap = m.tap_snapshot();
        assert_eq!(
            snap.nonzero_frames, 0,
            "AudioTap must not be contaminated by ultrasonic chirps"
        );
        m.set_silent_tap(false, 0);

        // 3. Playback pauses ultrasonic chirps during audio and for 450 ms AEC reverb tail.
        let id = m.next_id();
        m.add_clip(id, clip(vec![5_000; 960]), 1, Duration::ZERO, None);
        let mut play_buf = vec![0i16; 960 * 2];
        let rp = m.render(&mut play_buf, 2);
        assert!(rp.active_audio);
        // 22 silent 20 ms periods = 440 ms (< 450 ms reverb tail): chirps remain paused.
        for _ in 0..22 {
            let mut tail_buf = vec![99i16; 960 * 2];
            m.render(&mut tail_buf, 2);
            assert!(
                tail_buf.iter().all(|&s| s == 0),
                "chirps must stay paused during 450 ms reverb tail"
            );
        }
        // Advance past 450 ms tail -> next period resumes ultrasonic chirp cleanly.
        let mut after_tail = vec![0i16; 960 * 2];
        m.render(&mut after_tail, 2);
        let mut resumed = vec![0i16; 960 * 2];
        m.render(&mut resumed, 2);
        assert!(
            resumed.iter().any(|&s| s != 0),
            "chirps should resume after 450 ms reverb tail expires"
        );
    }

    #[test]
    fn alarm_rail_bypasses_speaker_mute_and_obeys_silent_tap_negative_control() {
        let m = MixBus::new(48_000, 0.5);
        m.set_rail_gain(AudioRail::Voice, 0.5);
        let voice_id = m.next_id();
        let media_id = m.next_id();
        m.add_clip_on_rail(
            voice_id,
            clip(vec![10_000; 960]),
            1,
            Duration::ZERO,
            None,
            AudioRail::Voice,
        );
        m.add_clip_on_rail(
            media_id,
            clip(vec![10_000; 960]),
            1,
            Duration::ZERO,
            None,
            AudioRail::Media,
        );
        let mut buf = vec![0i16; 960];
        let r = m.render(&mut buf, 1);
        assert!(r.active_audio);
        // 10_000 * 0.5 (Voice rail) * 0.5 (master) + 10_000 * 1.0 (Media rail) * 0.5 (master)
        // = 2_500 + 5_000 = 7_500.
        assert!(buf.iter().all(|&s| s == 7_500), "got {}", buf[0]);

        // Muting the speaker silences Voice/Media/Earcon, while AudioRail::Alarm still sounds.
        m.set_speaker_muted(true);
        let alarm_id = m.next_id();
        let media2_id = m.next_id();
        m.add_clip_on_rail(
            alarm_id,
            clip(vec![12_000; 960]),
            1,
            Duration::ZERO,
            None,
            AudioRail::Alarm,
        );
        m.add_clip_on_rail(
            media2_id,
            clip(vec![12_000; 960]),
            1,
            Duration::ZERO,
            None,
            AudioRail::Media,
        );
        let r2 = m.render(&mut buf, 1);
        assert!(r2.active_audio);
        assert!(buf.iter().all(|&s| s == 6_000), "expected alarm 6000, got {}", buf[0]);

        // Negative control: 0 dB QA `silent_output` MUST keep hardware PCM 100% digital zero even
        // for `AudioRail::Alarm`, while capturing the alarm waveform in AudioTap.
        m.set_silent_tap(true, 48_000);
        let alarm2_id = m.next_id();
        m.add_clip_on_rail(
            alarm2_id,
            clip(vec![12_000; 960]),
            1,
            Duration::ZERO,
            None,
            AudioRail::Alarm,
        );
        let mut hw = vec![999i16; 960];
        let r3 = m.render(&mut hw, 1);
        assert!(!r3.active_audio);
        assert!(hw.iter().all(|&s| s == 0), "alarm must never bypass QA 0 dB gate");
        assert_eq!(m.tap_samples(10), vec![6_000; 10]);
        m.set_silent_tap(false, 0);
    }

    #[test]
    fn logarithmic_fade_out_decays_to_zero_and_stops() {
        let m = MixBus::new(48_000, 1.0);
        let id = m.next_id();
        m.add_clip_on_rail(
            id,
            clip(vec![10_000; 48_000]),
            1,
            Duration::ZERO,
            None,
            AudioRail::Media,
        );
        m.fade_out_source(id, Duration::from_millis(200));
        let (out, ended, stopped) = run(&m, 48_000, 960);
        assert!(ended.is_empty());
        assert_eq!(stopped, vec![id]);
        // Starts at full amplitude, decays mid-fade (~-30 dBFS near midpoint = ~316), ends at 0.
        assert_eq!(out[0], 10_000);
        let mid = out[4_800].unsigned_abs();
        assert!(mid > 200 && mid < 450, "expected ~-30 dBFS midpoint, got {mid}");
        assert_eq!(out[9_599], 0);
        assert!(out[9_600..].iter().all(|&s| s == 0));
    }

    #[test]
    fn ambient_plays_continuously_and_30s_fade_ends_in_zero_db_tap_silence() {
        let m = MixBus::new(48_000, 1.0);
        m.set_silent_tap(true, 48_000 * 5);

        let id = m.next_id();
        m.add_ambient(id, AmbientKind::Rain);

        // Plays indefinitely with zero automatic 1-hour cutoff (verify 15 s continuous render).
        let mut hw = vec![999i16; 4_800];
        for _ in 0..150 {
            let r = m.render(&mut hw, 1);
            assert!(hw.iter().all(|&s| s == 0), "hardware buffer must stay 0 dB");
            assert!(!r.active_audio);
            assert!(r.ended.is_empty() && r.stopped.is_empty());
        }
        let mid_snap = m.tap_snapshot();
        assert!(mid_snap.nonzero_frames > 10_000, "tap captured active Rain audio");
        m.clear_tap();

        // Trigger 30 s logarithmic fade-out on AudioRail::Media under silent AudioTap.
        m.fade_out_source(id, Duration::from_secs(30));
        let mut stopped = Vec::new();
        let mut late_peak = 0i32;
        // 30 s at 48 kHz = 1_440_000 frames (300 chunks of 4_800 frames).
        for step in 0..305 {
            let r = m.render(&mut hw, 1);
            assert!(hw.iter().all(|&s| s == 0), "hardware buffer must stay 0 dB during fade");
            stopped.extend(r.stopped);
            let pos = m.position();
            m.retire(pos);
            if step == 298 {
                late_peak = m.tap_samples(4_800).iter().map(|&s| (s as i32).abs()).max().unwrap_or(0);
            }
        }
        assert_eq!(stopped, vec![id]);
        assert!(!m.busy(), "source must stop completely after 30 s fade");
        assert!(late_peak < 200, "late fade tail must be near -45..-60 dBFS, got {late_peak}");

        // Negative control: after stop completes, 2 more seconds yield exact 0i16 on AudioTap
        // with zero residual leak, chimes, or TTS tail.
        m.clear_tap();
        for _ in 0..20 {
            m.render(&mut hw, 1);
            assert!(hw.iter().all(|&s| s == 0));
        }
        let after_snap = m.tap_snapshot();
        assert_eq!(after_snap.nonzero_frames, 0, "must be pure digital silence post-fade");
        assert_eq!(after_snap.peak, 0.0);
        m.set_silent_tap(false, 0);
    }

    #[test]
    fn voice_output_rms_ignores_background_media_rail() {
        let m = MixBus::new(48_000, 1.0);
        let clip = Arc::new(Clip { samples: vec![8000; 960] });
        m.add_clip_on_rail(SourceId(1), Arc::clone(&clip), 1, Duration::ZERO, None, AudioRail::Media);
        let mut hw = vec![0i16; 960];
        m.render(&mut hw, 1);
        assert!(m.output_level().rms_dbfs > -20.0, "total output must reflect Media clip");
        assert!(
            m.voice_output_rms_dbfs() <= -119.0,
            "voice_output_rms_dbfs must ignore Media rail, got {}",
            m.voice_output_rms_dbfs()
        );
        assert!(
            m.non_media_output_rms_dbfs() <= -119.0,
            "non_media_output_rms_dbfs must ignore Media rail, got {}",
            m.non_media_output_rms_dbfs()
        );
        m.add_clip_on_rail(SourceId(2), Arc::clone(&clip), 1, Duration::ZERO, None, AudioRail::Earcon);
        m.render(&mut hw, 1);
        assert!(
            m.voice_output_rms_dbfs() <= -119.0,
            "voice_output_rms_dbfs must ignore Earcon rail, got {}",
            m.voice_output_rms_dbfs()
        );
        assert!(
            m.non_media_output_rms_dbfs() > -20.0,
            "non_media_output_rms_dbfs must reflect Earcon rail, got {}",
            m.non_media_output_rms_dbfs()
        );
        m.add_clip_on_rail(SourceId(3), clip, 1, Duration::ZERO, None, AudioRail::Voice);
        m.render(&mut hw, 1);
        assert!(
            m.voice_output_rms_dbfs() > -20.0,
            "voice_output_rms_dbfs must reflect Voice rail, got {}",
            m.voice_output_rms_dbfs()
        );
        assert!(
            m.non_media_output_rms_dbfs() > -20.0,
            "non_media_output_rms_dbfs must reflect Voice rail, got {}",
            m.non_media_output_rms_dbfs()
        );
    }

    #[test]
    fn layered_ambient_bed_and_foreground_sfx_preserves_minus_10db_ducking_and_zero_hw_audio() {
        let m = MixBus::new(48_000, 1.0);
        m.set_silent_tap(true, 48_000);

        // 1. Set a custom Media rail gain (simulating volume/sleep fade) and measure baseline RMS.
        m.set_rail_gain(AudioRail::Media, 0.5);
        let bed = Arc::new(Clip {
            samples: (0..960)
                .map(|i| ((i as f32 * 0.08).sin() * 6000.0) as i16)
                .collect(),
        });
        m.add_clip_on_rail(
            SourceId(1),
            Arc::clone(&bed),
            1,
            Duration::ZERO,
            None,
            AudioRail::Media,
        );
        let mut hw = vec![0i16; 960];
        m.render(&mut hw, 1);
        assert!(hw.iter().all(|&s| s == 0), "silent AudioTap must zero hardware PCM");
        let base_media_dbfs = m.output_level().rms_dbfs;

        // 2. Apply orthogonal -10 dB Media duck multiplier without overwriting rail_gain (stays 0.5!).
        const MINUS_10_DB: f32 = 0.316_227_76;
        m.set_media_duck_gain(MINUS_10_DB);
        assert!((m.rail_gain(AudioRail::Media) - 0.5).abs() < 1e-6);
        m.add_clip_on_rail(
            SourceId(2),
            Arc::clone(&bed),
            1,
            Duration::ZERO,
            None,
            AudioRail::Media,
        );
        m.render(&mut hw, 1);
        assert!(hw.iter().all(|&s| s == 0));
        let ducked_media_dbfs = m.output_level().rms_dbfs;
        let duck_delta = base_media_dbfs - ducked_media_dbfs;
        assert!(
            (duck_delta - 10.0).abs() < 0.35,
            "expected ~10 dB Media ducking, got {duck_delta:.2} dB (base={base_media_dbfs:.2}, ducked={ducked_media_dbfs:.2})"
        );
        // Clearing duck gain preserves the underlying 0.5 rail gain cleanly.
        m.set_media_duck_gain(1.0);
        assert!((m.rail_gain(AudioRail::Media) - 0.5).abs() < 1e-6);
        m.set_media_duck_gain(MINUS_10_DB);

        // 3. Mix ducked ambient bed (Media @ -10 dB) + foreground Sound Pack SFX (Earcon @ 0 dB).
        let sfx = Arc::new(Clip {
            samples: (0..960)
                .map(|i| ((i as f32 * 0.21).sin() * 14000.0) as i16)
                .collect(),
        });
        m.clear_tap();
        m.add_clip_on_rail(
            SourceId(3),
            bed,
            1,
            Duration::ZERO,
            None,
            AudioRail::Media,
        );
        m.add_clip_on_rail(
            SourceId(4),
            sfx,
            1,
            Duration::ZERO,
            None,
            AudioRail::Earcon,
        );
        m.render(&mut hw, 1);
        assert!(hw.iter().all(|&s| s == 0), "0 dB silent QA invariant violated");
        let snap = m.tap_snapshot();
        assert!(snap.nonzero_frames > 0, "mixed rails must reach AudioTap");
        assert!(snap.peak < 0.99, "layered mix must not hard-clip (peak={})", snap.peak);
        assert!(
            m.non_media_output_rms_dbfs() > ducked_media_dbfs + 6.0,
            "foreground Earcon SFX must stand clearly above ducked -10 dB ambient bed"
        );
        m.set_silent_tap(false, 0);
    }

    #[test]
    fn media_stream_starvation_and_recovery_avoid_hard_step_clicks() {
        let m = MixBus::new(48_000, 1.0);
        let id = m.next_id();
        let sh = Arc::new(StreamShared::default());
        m.add_stream_on_rail(id, sh.clone(), AudioRail::Media);

        // Provide 2400 (50 ms min_start) + 400 extra frames so period 3 suffers mid-period starvation
        // after starting cleanly.
        lock(&sh.buf)
            .data
            .extend(std::iter::repeat_n(12_000.0, 2400));
        let mut p1 = vec![0i16; 960];
        let mut p2 = vec![0i16; 960];
        let mut p3 = vec![0i16; 960];
        assert!(!m.render(&mut p1, 1).starved);
        assert!(!m.render(&mut p2, 1).starved);
        assert!(m.render(&mut p3, 1).starved, "period 3 only had 480 frames");

        // Startup ramp: starts softly (non-zero, far below 12000) and climbs smoothly to 12000.
        assert!(p1[0] > 0 && p1[0] < 200, "first sample should fade in smoothly: {}", p1[0]);
        assert_eq!(p1[239], 12_000);

        // Starvation onset tail fade: sample 479 must ramp down near 0 before the zero gap.
        assert_eq!(p3[479], 0, "starvation onset must taper down to 0");
        assert!(p3[480..].iter().all(|&s| s == 0));

        // Recovery after starvation: push new data and check zero hard-step jump.
        lock(&sh.buf)
            .data
            .extend(std::iter::repeat_n(12_000.0, 960));
        let mut p4 = vec![0i16; 960];
        assert!(!m.render(&mut p4, 1).starved);
        assert!(
            p4[0] > 0 && p4[0] < 200,
            "recovery after starvation must fade in without hard step: {}",
            p4[0]
        );
        assert_eq!(p4[239], 12_000);

        // Verify adjacent sample step delta across p1..p4 never jumps abruptly.
        let all: Vec<i16> = [p1, p2, p3, p4].concat();
        let max_step = all
            .windows(2)
            .map(|w| (w[0] as i32 - w[1] as i32).abs())
            .max()
            .unwrap();
        assert!(
            max_step <= 120,
            "stream start, starvation taper, and recovery max step must be smooth, got {max_step}"
        );
    }

    #[test]
    fn media_stream_exact_period_underrun_avoids_hard_step_click() {
        let m = MixBus::new(48_000, 1.0);
        let id = m.next_id();
        let sh = Arc::new(StreamShared::default());
        m.add_stream_on_rail(id, sh.clone(), AudioRail::Media);

        // Exact 3-period payload (3 * 960 = 2880 frames): period 3 drains the last sample without
        // mid-period starvation, and period 4 starts with zero frames.
        lock(&sh.buf).data.extend(std::iter::repeat_n(12_000.0, 2880));
        let mut p1 = vec![0i16; 960];
        let mut p2 = vec![0i16; 960];
        let mut p3 = vec![0i16; 960];
        let mut p4 = vec![0i16; 960];
        assert!(!m.render(&mut p1, 1).starved);
        assert!(!m.render(&mut p2, 1).starved);
        assert!(!m.render(&mut p3, 1).starved);
        assert!(m.render(&mut p4, 1).starved);
        assert_eq!(p4[127], 0, "exact-boundary starvation must taper cleanly to 0");

        lock(&sh.buf).data.extend(std::iter::repeat_n(12_000.0, 960));
        let mut p5 = vec![0i16; 960];
        assert!(!m.render(&mut p5, 1).starved);

        let all: Vec<i16> = [p1, p2, p3, p4, p5].concat();
        let max_step = all
            .windows(2)
            .map(|w| (w[0] as i32 - w[1] as i32).abs())
            .max()
            .unwrap();
        assert!(
            max_step <= 120,
            "exact-boundary underrun and recovery max step must be smooth, got {max_step}"
        );
    }

    #[test]
    fn voice_media_duck_gain_attenuates_all_media_smoothly_and_orthogonally() {
        let m = MixBus::new(48_000, 1.0);
        m.set_rail_gain(AudioRail::Media, 0.8);
        m.set_media_duck_gain(0.5);

        let tone = Arc::new(Clip {
            samples: vec![16_000i16; 960 * 4],
        });
        let voice = Arc::new(Clip {
            samples: vec![8_000i16; 960 * 4],
        });
        m.add_clip_on_rail(SourceId(1), Arc::clone(&tone), 1, Duration::ZERO, None, AudioRail::Media);
        m.add_clip_on_rail(SourceId(2), Arc::clone(&voice), 1, Duration::ZERO, None, AudioRail::Voice);

        let mut p1 = vec![0i16; 960];
        m.render(&mut p1, 1);
        // Media: 16000 * 0.8 * 0.5 = 6400; Voice: 8000 -> total 14400.
        assert!((p1[480] - 14_400).abs() <= 5, "unducked sum expected ~14400, got {}", p1[480]);

        // Engage -22 dB voice media duck (0.08): ramps smoothly across block 2 without clobbering
        // rail_gain(Media) or media_duck_gain, and leaves Voice untouched!
        m.set_voice_media_duck_gain(0.08);
        assert!((m.rail_gain(AudioRail::Media) - 0.8).abs() < 1e-6);
        assert!((m.media_duck_gain() - 0.5).abs() < 1e-6);
        let mut p2 = vec![0i16; 960];
        m.render(&mut p2, 1);
        let max_ramp_step = p2
            .windows(2)
            .map(|w| (w[0] as i32 - w[1] as i32).abs())
            .max()
            .unwrap();
        assert!(max_ramp_step <= 20, "voice duck ramp must be click-free, got step {max_ramp_step}");

        // Steady ducked block 3: Media = 6400 * 0.08 = 512; Voice = 8000 -> total 8512.
        let mut p3 = vec![0i16; 960];
        m.render(&mut p3, 1);
        assert!((p3[480] - 8_512).abs() <= 5, "ducked sum expected ~8512, got {}", p3[480]);

        // Releasing media_duck_gain (SFX done) must NEVER clobber voice_media_duck_gain (0.08).
        m.set_media_duck_gain(1.0);
        assert!((m.voice_media_duck_gain() - 0.08).abs() < 1e-6);

        // Releasing voice duck restores Media cleanly to 16000 * 0.8 = 12800 (+ 8000 Voice = 20800).
        m.set_voice_media_duck_gain(1.0);
        let mut p4 = vec![0i16; 960];
        m.render(&mut p4, 1);
        assert!((p4[959] - 20_800).abs() <= 20, "restored tail expected ~20800, got {}", p4[959]);
    }

    #[test]
    fn media_rail_enforces_single_active_media_owner_without_affecting_voice_alarm_or_earcon() {
        let m = Arc::new(MixBus::new(48_000, 1.0));
        let player = crate::player::Player::new(Arc::clone(&m));

        // Start Media A (stream), Voice TTS, Alarm, and Earcon simultaneously.
        let s1 = player.open_stream(crate::player::StreamFormat {
            rate: 48_000,
            width: 2,
            channels: 1,
        });
        let pcm_a: Vec<u8> = vec![10_000i16; 48_000]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        s1.push(&pcm_a).unwrap();

        let voice_id = m.next_id();
        m.add_clip_on_rail(
            voice_id,
            Arc::new(Clip {
                samples: vec![4_000i16; 9_600],
            }),
            1,
            Duration::ZERO,
            None,
            AudioRail::Voice,
        );
        let alarm_id = m.next_id();
        m.add_clip_on_rail(
            alarm_id,
            Arc::new(Clip {
                samples: vec![2_000i16; 9_600],
            }),
            1,
            Duration::ZERO,
            None,
            AudioRail::Alarm,
        );
        let earcon_id = m.next_id();
        m.add_clip_on_rail(
            earcon_id,
            Arc::new(Clip {
                samples: vec![1_000i16; 9_600],
            }),
            1,
            Duration::ZERO,
            None,
            AudioRail::Earcon,
        );

        let mut buf = vec![0i16; 960];
        let r0 = m.render(&mut buf, 1);
        assert!(r0.stopped.is_empty());
        assert!(m.is_active(s1.id()));

        // Starting Media B immediately initiates a 10 ms fade-out on Media A while leaving
        // Voice, Alarm, and Earcon untouched.
        let s2 = player.open_stream(crate::player::StreamFormat {
            rate: 48_000,
            width: 2,
            channels: 1,
        });
        let pcm_b: Vec<u8> = vec![5_000i16; 48_000]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        s2.push(&pcm_b).unwrap();

        let r1 = m.render(&mut buf, 1);
        assert!(
            r1.stopped.contains(&s1.id()),
            "Media A must stop within one 20 ms period (10 ms fade) once Media B starts"
        );
        assert!(!m.is_active(s1.id()));
        assert!(m.is_active(s2.id()));
        assert!(m.is_active(voice_id));
        assert!(m.is_active(alarm_id));
        assert!(m.is_active(earcon_id));
        // Evicted Media A stream is closed so lagging pushes cannot accumulate memory.
        assert!(s1.push(&[0u8; 64]).is_err());

        // Starting procedural Ambient (Media C) evicts Media B cleanly too.
        let amb_id = player.play_ambient(AmbientKind::Rain);
        let r2 = m.render(&mut buf, 1);
        assert!(r2.stopped.contains(&s2.id()));
        assert!(!m.is_active(s2.id()));
        assert!(m.is_active(amb_id));
        assert!(m.is_active(voice_id));
    }

    #[test]
    fn flushed_stream_preempted_or_stopped_retires_without_wedging() {
        let m = Arc::new(MixBus::new(48_000, 1.0));
        let player = crate::player::Player::new(Arc::clone(&m));
        let s1 = player.open_stream(crate::player::StreamFormat {
            rate: 48_000,
            width: 2,
            channels: 1,
        });
        let pcm: Vec<u8> = vec![4_000i16; 9_600]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        s1.push(&pcm).unwrap();

        let mut buf = vec![0i16; 960];
        let _ = m.render(&mut buf, 1);
        assert!(m.is_active(s1.id()));

        // Flush empties the queue and resets `*started = false` while `v.first` is already `Some`.
        s1.flush();

        // Preempting `s1` with a second Media stream must retire `s1` immediately rather than
        // wedging forever with `has_work() == true`.
        let s2 = player.open_stream(crate::player::StreamFormat {
            rate: 48_000,
            width: 2,
            channels: 1,
        });
        let r = m.render(&mut buf, 1);
        assert!(
            r.stopped.contains(&s1.id()),
            "flushed + preempted Media stream must stop cleanly: {r:?}"
        );
        assert!(!m.is_active(s1.id()));

        // Also prove flush + explicit bus.stop() on a Voice stream retires cleanly with has_work()==false.
        s2.abort();
        let _ = m.render(&mut buf, 1);
        let voice = player.open_voice_stream(crate::player::StreamFormat {
            rate: 48_000,
            width: 2,
            channels: 1,
        });
        voice.push(&pcm).unwrap();
        let _ = m.render(&mut buf, 1);
        voice.flush();
        m.stop(voice.id());
        let r_voice = m.render(&mut buf, 1);
        assert!(
            r_voice.stopped.contains(&voice.id()),
            "flushed + stopped Voice stream must stop cleanly: {r_voice:?}"
        );
        assert!(!m.is_active(voice.id()));
        assert!(!m.has_work());
    }
}
