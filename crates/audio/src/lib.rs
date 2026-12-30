// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! One owner of the speaker and the microphone.
//!
//! [`Audio::start`] opens the playback and capture devices and runs two threads:
//!
//! - `audio-play` owns the playback pcm (kept open, writing silence when idle, as decided in
//!   M0: the device's amplifier loses the start of a sound after a reopen). Every period it
//!   mixes every active source (cues, the timer bell, answer streams resampled with rubato)
//!   into one bus, applies the volume and writes it. [`AudioEvent::Finished`] is sent when a
//!   source's last sample has left the pcm.
//! - `audio-capture` reads the microphones, picks a channel, optionally runs WebRTC AGC2,
//!   measures the level, feeds the debug recorder and hands 20 ms frames of 16 kHz mono to
//!   every subscriber. It never blocks on a slow subscriber: a full queue drops the frame.
//!
//! Backends: ALSA (the device), cpal (the simulator), null (silence, real-time paced) and file
//! (WAV in, WAV out; tests and CI). There is no mixer-control code in this crate: the volume
//! is a software gain on the mix, the card's controls are never touched.

#[cfg(any(feature = "webrtc", feature = "webrtc-system", test))]
mod aec_shadow;
pub mod ambient;
mod apm;
mod backend;
pub mod beamform;
pub mod board_profile;
mod capture;
pub mod cues;
pub mod meter;
mod mixer;
mod ogg;
mod player;
pub mod probe;
mod recorder;
mod resample;
pub mod spatial;
mod stats;
pub mod ultrasonic;
pub mod vad;
pub mod virtual_room;
pub mod wav;

pub use ambient::{AmbientKind, AmbientSynth, GaplessLoopClip};
pub use apm::{
    AEC_FRAME_SAMPLES, AEC_REVERB_TAIL_MS, Aec3, AecRefBus, AecStats, Agc, Decimator48To16,
};
pub use beamform::{
    DualMicBeamformer, DualMicSpatialProcessor, MicArrayHealth, SPATIAL_LATENCY_SAMPLES,
    SpatialConfig, SpatialTelemetry, SpatialTurnWindow,
};
pub use board_profile::{
    BoardAcousticProfile, CalibrationStatus, MeasuredCalibration, RoomPresetSpec,
    SpeakerChannelCoupling, read_htf_wav,
};
pub use capture::{EchoTail, EchoWindow};
pub use mixer::{AudioRail, TapStats};
pub use player::{Clip, Player, Stream, StreamFormat, VOICE_STREAM_MAX_QUEUED};
pub use recorder::Recorder;
pub use stats::{Stats, process_cpu_seconds};
pub use ultrasonic::{
    RoomEchoSimulator, SubbandProbeResult, UltrasonicConfig, UltrasonicObservation,
    UltrasonicProbeReport,
};
pub use vad::{
    NeuralVad, VAD_FRAME_MS, VAD_FRAME_SAMPLES, VAD_SAMPLE_RATE, VadConfig, VadFrameUpdate,
};
pub use virtual_room::{
    Downmixer48To16, VirtualAcousticRoom, VirtualRoomProfile, VirtualSpatialKitchen,
    double_talk_correlation_and_retention, downmix_48k_stereo_to_16k_mono, erle_db,
    synth_broadband_jet_16k, synth_speech_band_16k,
};

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Capture rate of every [`CaptureFrame`].
pub const CAPTURE_RATE: u32 = 16_000;
/// Playback rate of the device (the cpal backend may run at another rate: [`Audio::output_rate`]).
pub const OUTPUT_RATE: u32 = 48_000;
/// Playback channels of the device.
pub const OUTPUT_CHANNELS: u16 = 2;
/// Length of a capture frame: 320 samples at 16 kHz.
pub const FRAME_MS: u32 = 20;
/// Samples in a capture frame.
pub const FRAME_SAMPLES: usize = (CAPTURE_RATE * FRAME_MS / 1000) as usize;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Device(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("media stream preempted by another media source")]
    StreamPreempted,
    #[error("built without feature {0}")]
    Feature(&'static str),
}

#[derive(Debug, Clone)]
pub enum Backend {
    /// Linux, feature `alsa`.
    Alsa,
    /// Feature `cpal` (the simulator).
    Cpal,
    /// No devices, real-time paced; capture is silence.
    Null,
    /// Tests and CI: capture from a 16 kHz WAV (mono or 2 ch; silence after its end), playback
    /// to a stereo WAV at [`OUTPUT_RATE`]. `realtime = false` runs as fast as there is
    /// something to play and paces idle periods like a card; the capture never runs ahead of
    /// the playback, so the two timelines stay aligned (see the README).
    File {
        capture: Option<PathBuf>,
        playback: Option<PathBuf>,
        realtime: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelPick {
    Left,
    Right,
    Average,
    /// Dual-microphone GCC-PHAT steered delay-and-sum beamformer with DC blocker and dead-mic
    /// failover (falls back to DC-blocked mono when `capture_channels == 1`).
    Beamform,
}

/// Default maximum total bytes retained on disk/tmpfs by the dev wake recorder (`4 MiB`).
pub const DEFAULT_RECORDER_MAX_TOTAL_BYTES: u64 = 4 * 1024 * 1024;

/// The dev-only debug utterance & wake-sample recorder (off by default, local-only, never uploaded).
#[derive(Debug, Clone)]
pub struct RecorderConfig {
    pub dir: PathBuf,
    /// Files kept; the oldest beyond this are deleted after every recording.
    pub keep: usize,
    /// Audio from before [`Recorder::start`] included at the start of each file.
    pub pre_roll_ms: u32,
    /// The last this many ms before [`Recorder::start`] / [`Recorder::begin_wake_capture`]
    /// retained in RAM (`0` = none): captures what triggered the wake word.
    pub wake_context_ms: u32,
    /// Dev wake capture: when `true` (default), confirmed conversations are dropped in RAM
    /// without ever touching disk; only false/aborted wakes (`rejected_fp`, `dead_air`, `stopped`)
    /// are written.
    pub false_wake_only: bool,
    /// Hard cap on post-wake audio buffered per wake clip in milliseconds (default `2500` ms).
    pub max_post_wake_ms: u32,
    /// Hard total byte ceiling across all files in `dir` (default `4 MiB`; `0` = unlimited).
    pub max_total_bytes: u64,
    /// Optional Unix epoch seconds expiry TTL; once passed, capture auto-disables and clears RAM buffers.
    pub enabled_until_unix: Option<u64>,
}

impl Default for RecorderConfig {
    fn default() -> Self {
        Self {
            dir: PathBuf::from("/run/quack/dev-wake"),
            keep: 20,
            pre_roll_ms: 0,
            wake_context_ms: 3000,
            false_wake_only: true,
            max_post_wake_ms: 2500,
            max_total_bytes: DEFAULT_RECORDER_MAX_TOTAL_BYTES,
            enabled_until_unix: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AudioConfig {
    pub backend: Backend,
    /// ALSA "hw:0,0" / cpal device name, "" = default.
    pub playback_device: String,
    /// ALSA "hw:0,1" / cpal device name, "" = default.
    pub capture_device: String,
    /// 2 on the device, 1 on a laptop.
    pub capture_channels: u16,
    pub capture_channel: ChannelPick,
    /// ALSA period (and file/null period); capture frames are always 20 ms.
    pub period_ms: u32,
    /// true: write silence when idle (decided in M0); false: close after `idle_close`.
    pub keep_open: bool,
    pub idle_close: Duration,
    /// WebRTC AGC2 (features `webrtc` / `webrtc-system`); `Error::Feature` without them.
    pub agc: bool,
    /// Playback-gated 16 kHz WebRTC AEC3-only (features `webrtc` / `webrtc-system`);
    /// active only during playback + 450 ms reverb tail (0% CPU when silent).
    pub aec: bool,
    /// Try SCHED_FIFO 10 on the playback thread; a refusal is logged, not fatal.
    pub realtime: bool,
    /// Software gain on the mix, 0.0..=1.0 (1.0 = 0 dB).
    pub volume: f32,
    pub recorder: Option<RecorderConfig>,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            backend: if cfg!(target_os = "linux") {
                Backend::Alsa
            } else {
                Backend::Cpal
            },
            playback_device: "hw:0,0".into(),
            capture_device: "hw:0,1".into(),
            capture_channels: 2,
            capture_channel: ChannelPick::Left,
            period_ms: 20,
            keep_open: true,
            idle_close: Duration::from_secs(30),
            agc: false,
            aec: false,
            realtime: true,
            volume: 0.8,
            recorder: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Level {
    /// RMS in dBFS (-120 for digital silence).
    pub rms_dbfs: f32,
    /// Peak, 0..1 of full scale.
    pub peak: f32,
}

impl Level {
    /// Level of i16 samples.
    pub fn of(samples: &[i16]) -> Level {
        if samples.is_empty() {
            return Level {
                rms_dbfs: -120.0,
                peak: 0.0,
            };
        }
        let mut sum = 0f64;
        let mut peak = 0i32;
        for &s in samples {
            sum += (s as f64) * (s as f64);
            peak = peak.max((s as i32).abs());
        }
        Level {
            rms_dbfs: stats::dbfs(sum, samples.len() as u64) as f32,
            peak: (peak as f32 / 32768.0).min(1.0),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CaptureFrame {
    /// 320 mono samples at 16 kHz, after channel pick and AGC.
    pub samples: Arc<[i16]>,
    /// Frame counter since start.
    pub index: u64,
    pub level: Level,
}

/// Extended capture frame for the wake-word pipeline: carries the standard post-AGC
/// [`CaptureFrame`] (for pre-roll / uplink handoff) alongside the clean post-AEC3,
/// post-spatial-front-end, **pre-AGC2** 16 kHz audio and zero-PII spatial telemetry.
#[derive(Debug, Clone)]
pub struct WakeCaptureFrame {
    pub frame: CaptureFrame,
    /// Post-AEC3, post-spatial-front-end, pre-AGC2 16 kHz mono samples (320 samples = 20 ms).
    pub pre_agc_samples: Arc<[i16]>,
    pub pre_agc_level: Level,
    /// What only the wake model hears; `None` while the echo canceller is idle. Levels and speech
    /// gating stay on `pre_agc_samples`.
    pub over_playback: Option<OverPlayback>,
    /// Band-limited GCC-PHAT inter-mic directional coherence (`0.0..=1.0`).
    pub coherence: f32,
    /// Smoothed sub-sample inter-mic TDOA lag in 16 kHz samples (`-8.0..=+8.0`).
    pub tdoa_samples: f32,
    /// Estimated broadband MVDR directional noise suppression over DAS in dB (`>= 0.0`).
    pub mvdr_suppression_db: f32,
    /// Optional lock-free feedback flag shared with the capture thread's spatial front-end so
    /// wake-thread VAD (`WakeVadGate` / `MicMode::Stream`) can freeze MVDR covariance updates.
    pub speech_gate: Option<Arc<AtomicBool>>,
}

/// The same 20 ms for the wake model while Quack itself is playing.
#[derive(Debug, Clone)]
pub struct OverPlayback {
    /// The capture with the playback subtracted but nothing suppressed: AEC3's suppressor erases
    /// parts of "Hey Quack" over music.
    pub linear: Arc<[i16]>,
    /// The playback, so that Quack's own speaker saying "Hey Quack" can be told from a person.
    pub playback: Arc<[i16]>,
}

/// A capture without an echo canceller, a second microphone or AGC: one signal serves every reader.
impl From<CaptureFrame> for WakeCaptureFrame {
    fn from(frame: CaptureFrame) -> Self {
        Self {
            pre_agc_samples: Arc::clone(&frame.samples),
            pre_agc_level: frame.level,
            over_playback: None,
            coherence: 1.0,
            tdoa_samples: 0.0,
            mvdr_suppression_db: 0.0,
            speech_gate: None,
            frame,
        }
    }
}

impl WakeCaptureFrame {
    /// Updates the capture spatial front-end's speech-freeze gate (no-op when unbound).
    pub fn set_speech_active(&self, active: bool) {
        if let Some(gate) = &self.speech_gate {
            gate.store(active, Ordering::Release);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SourceId(pub u64);

#[derive(Debug, Clone)]
pub enum AudioEvent {
    /// The source's last sample has left the pcm (Wyoming `played` goes to HA after this).
    /// Sent exactly once per source, never after `Stopped`.
    Finished(SourceId),
    /// The source was stopped ([`Player::stop`]) and its fade is over.
    Stopped(SourceId),
    Underrun {
        total: u64,
    },
    Overrun {
        total: u64,
    },
    /// A subscriber's queue was full (rate-limited to one event per second).
    CaptureDropped {
        total: u64,
    },
    /// An audio thread died: the core logs it and exits 2 so systemd restarts it.
    Error(String),
}

pub(crate) type EventSink = Arc<dyn Fn(AudioEvent) + Send + Sync + 'static>;

/// The running audio subsystem.
pub struct Audio {
    mixer: Arc<mixer::MixBus>,
    capture: Arc<capture::CaptureShared>,
    recorder: Option<Recorder>,
    stats: Arc<stats::StatsShared>,
    ultrasonic: Option<Arc<ultrasonic::UltrasonicShared>>,
    capture_rate: u32,
    stop: Arc<AtomicBool>,
    threads: Vec<(std::thread::JoinHandle<()>, Receiver<()>)>,
    output_rate: u32,
    // Keeps the cpal streams alive (dropped on stop).
    _keep: Option<Box<dyn std::any::Any + Send>>,
}

impl Audio {
    /// Opens the devices and starts the threads.
    pub fn start(
        cfg: &AudioConfig,
        on_event: Box<dyn Fn(AudioEvent) + Send + Sync + 'static>,
    ) -> Result<Audio, Error> {
        Self::start_with_ultrasonic(cfg, None, on_event)
    }

    /// Opens the devices and starts the threads, optionally enabling the 48 kHz
    /// pulsed FMCW ultrasonic sonar emitter and receiver.
    ///
    /// Automatically falls back to 16 kHz capture without failing startup if the
    /// hardware refuses 48 kHz capture.
    pub fn start_with_ultrasonic(
        cfg: &AudioConfig,
        ultrasonic: Option<UltrasonicConfig>,
        on_event: Box<dyn Fn(AudioEvent) + Send + Sync + 'static>,
    ) -> Result<Audio, Error> {
        let events: EventSink = Arc::from(on_event);
        if !(1..=2).contains(&cfg.capture_channels) {
            return Err(Error::Unsupported(format!(
                "capture_channels = {} (1 or 2)",
                cfg.capture_channels
            )));
        }
        let agc = if cfg.agc {
            Some(apm::Agc::new(CAPTURE_RATE)?)
        } else {
            None
        };
        let aec_proc = if cfg.aec {
            let aec_l = apm::Aec3::new(CAPTURE_RATE)?;
            let aec_r = if cfg.capture_channels == 2 && cfg.capture_channel == ChannelPick::Beamform
            {
                Some(apm::Aec3::new(CAPTURE_RATE)?)
            } else {
                None
            };
            Some((aec_l, aec_r))
        } else {
            None
        };
        let stop = Arc::new(AtomicBool::new(false));
        let opened = backend::open_with_capture_rate(cfg, ultrasonic.is_some(), stop.clone())?;
        let output_rate = opened.output_rate;
        let capture_rate = opened.capture.sample_rate();
        let actual_capture_channels = opened.capture.channels();
        let aec_mode = if aec_proc.is_none() {
            "off"
        } else if actual_capture_channels == 2 && matches!(&aec_proc, Some((_, Some(_)))) {
            "dual_pre_beamform"
        } else {
            "mono"
        };
        let spatial_frontend =
            if actual_capture_channels == 2 && cfg.capture_channel == ChannelPick::Beamform {
                if spatial::SpatialConfig::default().cdr_enabled {
                    "stft_mvdr_cdr_256"
                } else {
                    "stft_mvdr_256"
                }
            } else {
                "passthrough"
            };
        let spatial_latency_ms = if spatial_frontend != "passthrough" {
            16.0
        } else {
            0.0
        };
        let ultrasonic_shared = ultrasonic
            .map(|ucfg| Arc::new(ultrasonic::UltrasonicShared::new(ucfg, capture_rate)));
        let aec_bus = aec_proc
            .as_ref()
            .map(|_| Arc::new(apm::AecRefBus::new(output_rate)));
        let stats = Arc::new(stats::StatsShared::new());
        let volume = cfg.volume.clamp(0.0, 1.0);
        let mixer = Arc::new(mixer::MixBus::with_ultrasonic(
            output_rate,
            volume,
            ultrasonic_shared.clone(),
        ));
        let recorder = cfg.recorder.clone().map(Recorder::new);
        let capture = Arc::new(capture::CaptureShared::with_echo(
            !opened.realtime,
            mixer.echo.clone(),
        ));

        let mut threads = Vec::new();
        {
            let (done_tx, done_rx) = sync_channel(1);
            let pcfg = player::PlayThreadCfg {
                keep_open: cfg.keep_open,
                idle_close: cfg.idle_close,
                realtime_prio: cfg.realtime,
                realtime_pacing: opened.realtime,
            };
            let (m, s, st, ev, bus) = (
                mixer.clone(),
                stats.clone(),
                stop.clone(),
                events.clone(),
                aec_bus.clone(),
            );
            let be = opened.playback;
            let h = std::thread::Builder::new()
                .name("audio-play".into())
                .spawn(move || {
                    player::playback_thread(be, m, pcfg, bus, s, st, ev);
                    let _ = done_tx.send(());
                })?;
            threads.push((h, done_rx));
        }
        {
            let (done_tx, done_rx) = sync_channel(1);
            let ccfg = capture::CapThreadCfg {
                pick: cfg.capture_channel,
                agc,
                aec: aec_proc.zip(aec_bus).map(|((l, r), b)| (l, r, b)),
                ultrasonic: ultrasonic_shared.clone(),
                realtime_prio: cfg.realtime,
            };
            let (c, s, st, ev, rec) = (
                capture.clone(),
                stats.clone(),
                stop.clone(),
                events.clone(),
                recorder.clone(),
            );
            let be = opened.capture;
            let h = std::thread::Builder::new()
                .name("audio-capture".into())
                .spawn(move || {
                    capture::capture_thread(be, c, ccfg, rec, s, st, ev);
                    let _ = done_tx.send(());
                })?;
            threads.push((h, done_rx));
        }
        let (backend_kind, started_desc) =
            started_backend_summary(&cfg.backend, &opened.description);
        log::info!(
            event = "audio_started",
            backend = backend_kind,
            aec_mode = aec_mode,
            spatial_frontend = spatial_frontend,
            spatial_latency_ms = spatial_latency_ms;
            "audio: started ({}), output {} Hz, capture {} Hz {} ch -> {:?}, agc {}, aec {} ({}), spatial {} ({:.1} ms), keep_open {}, ultrasonic {}",
            started_desc,
            output_rate,
            capture_rate,
            actual_capture_channels,
            cfg.capture_channel,
            cfg.agc,
            cfg.aec,
            aec_mode,
            spatial_frontend,
            spatial_latency_ms,
            cfg.keep_open,
            ultrasonic_shared.is_some()
        );
        Ok(Audio {
            mixer,
            capture,
            recorder,
            stats,
            ultrasonic: ultrasonic_shared,
            capture_rate,
            stop,
            threads,
            output_rate,
            _keep: opened.keep,
        })
    }

    /// Enables or pauses ultrasonic chirp emission and detection at runtime.
    pub fn set_ultrasonic_active(&self, active: bool) {
        if let Some(us) = &self.ultrasonic {
            us.set_active(active);
        }
    }

    /// Latest ultrasonic presence observation (`None` when started without ultrasonic).
    pub fn ultrasonic_observation(&self) -> Option<UltrasonicObservation> {
        self.ultrasonic.as_ref().map(|us| us.observation())
    }

    /// Actual capture rate opened (`48_000` when 48 kHz capture succeeded, else `16_000`).
    pub fn ultrasonic_capture_rate(&self) -> u32 {
        self.capture_rate
    }

    pub(crate) fn reconfigure_ultrasonic(&self, cfg: UltrasonicConfig) {
        if let Some(us) = &self.ultrasonic {
            us.reconfigure(cfg);
        }
    }

    pub fn player(&self) -> Player {
        Player::new(self.mixer.clone())
    }

    /// A bounded queue of capture frames. A full queue drops the frame and counts
    /// `CaptureDropped` (the audio thread never blocks; with the file backend in
    /// non-real-time mode it waits up to 1 s for room instead, to stay deterministic).
    pub fn subscribe(&self, capacity_frames: usize) -> Receiver<CaptureFrame> {
        self.capture.subscribe(capacity_frames.max(1))
    }

    /// Subscribes to [`WakeCaptureFrame`]s carrying both the standard post-AGC [`CaptureFrame`]
    /// and the clean post-AEC3 pre-AGC2 samples + zero-PII spatial telemetry.
    pub fn subscribe_wake(&self, capacity_frames: usize) -> Receiver<WakeCaptureFrame> {
        self.capture.subscribe_wake(capacity_frames.max(1))
    }

    /// Notifies the capture spatial front-end whether household speech is currently active
    /// (e.g. from `WakeVadGate` or `MicMode::Stream`) so MVDR noise-covariance adaptation freezes
    /// immediately and triggers 80 ms pre-onset rollback.
    pub fn set_wake_speech_active(&self, active: bool) {
        self.capture.set_wake_speech_active(active);
    }

    /// Lock-free handle to the capture spatial front-end's speech-freeze gate.
    pub fn wake_speech_active_flag(&self) -> Arc<AtomicBool> {
        self.capture.wake_speech_active_flag()
    }

    /// Latest zero-PII spatial front-end telemetry snapshot (`None` unless stereo Beamform is active).
    pub fn spatial_telemetry(&self) -> Option<SpatialTelemetry> {
        self.capture.latest_spatial()
    }

    /// Latest finite WebRTC AEC3 Echo Return Loss Enhancement in dB (`None` when AEC3 is idle or
    /// has not produced a finite ERLE measurement).
    pub fn latest_aec_erle_db(&self) -> Option<f32> {
        self.capture.latest_aec_erle_db()
    }

    /// Latest finite WebRTC AEC3 ERLE together with its monotonic publication sequence so callers
    /// can consume each published capture sample at most once.
    pub fn latest_aec_erle_db_with_seq(&self) -> (u64, Option<f32>) {
        self.capture.latest_aec_erle_db_with_seq()
    }

    /// True once WebRTC AEC3 has permanently converged on broadband playback (`>= 1.35 s`).
    pub fn is_aec_converged(&self) -> bool {
        self.capture.is_aec_converged()
    }

    /// Resets the bounded per-turn spatial rollup window at voice turn onset.
    pub fn reset_spatial_turn_window(&self) {
        self.capture.reset_spatial_turn_window();
    }

    /// Captures and resets the bounded per-turn spatial rollup window on voice turn completion.
    pub fn take_spatial_turn_window(&self) -> Option<SpatialTurnWindow> {
        self.capture.take_spatial_turn_window()
    }

    pub fn recorder(&self) -> Option<Recorder> {
        self.recorder.clone()
    }

    pub fn stats(&self) -> Stats {
        self.stats.snapshot()
    }

    /// The mixer's rate: [`OUTPUT_RATE`] except with cpal on a device that runs at another rate.
    pub fn output_rate(&self) -> u32 {
        self.output_rate
    }

    /// Stops the threads and closes the devices; blocks at most 500 ms. Sources still playing
    /// get no `Finished`.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.mixer.wake();
        drop(self._keep.take());
        let deadline = Instant::now() + Duration::from_millis(500);
        for (h, done) in self.threads.drain(..) {
            let left = deadline.saturating_duration_since(Instant::now());
            if done.recv_timeout(left).is_ok() {
                let _ = h.join();
            } else {
                log::warn!(
                    "audio: thread {} did not stop within 500 ms, detached",
                    h.thread().name().unwrap_or("?")
                );
            }
        }
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        if !self.threads.is_empty() {
            self.shutdown();
        }
    }
}

fn started_backend_summary<'a>(
    backend: &Backend,
    description: &'a str,
) -> (&'static str, &'a str) {
    match backend {
        Backend::Alsa => ("alsa", description),
        Backend::Cpal => ("cpal", description),
        Backend::Null => ("null", description),
        Backend::File { .. } => ("file", "file"),
    }
}

/// Locks a mutex, recovering the data of a poisoned one (an audio thread must not die
/// because another one panicked while holding a lock).
pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_started_redacts_file_backend_paths() {
        let file_backend = Backend::File {
            capture: Some(PathBuf::from("/tmp/private/user/capture.wav")),
            playback: Some(PathBuf::from("/tmp/private/user/playback.wav")),
            realtime: false,
        };
        let (kind, desc) = started_backend_summary(
            &file_backend,
            "file in /tmp/private/user/capture.wav (16000 Hz) out /tmp/private/user/playback.wav",
        );
        assert_eq!(kind, "file");
        assert_eq!(desc, "file");
        assert!(!desc.contains("/tmp/"));
        assert_eq!(started_backend_summary(&Backend::Alsa, "alsa hw:0"), ("alsa", "alsa hw:0"));
    }
}
