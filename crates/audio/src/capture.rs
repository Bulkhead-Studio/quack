// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! The capture thread: channel pick, re-chunking to 20 ms, optional AGC, level, recorder tap,
//! fan-out to the subscribers.

use crate::apm::{Aec3, AecRefBus, Agc};
use crate::backend::Capture;
use crate::beamform::DualMicBeamformer;
use crate::spatial::{MicArrayHealth, SpatialTelemetry, SpatialTurnWindow};
use crate::stats::{StatsShared, thread_cpu_seconds, try_realtime};
use crate::wav::pick_frame;
use crate::{
    AudioEvent, CaptureFrame, ChannelPick, EventSink, FRAME_SAMPLES, Level, Recorder,
    WakeCaptureFrame, lock,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SPATIAL_LOG_ACTIVE_INTERVAL: Duration = Duration::from_secs(5);
const SPATIAL_LOG_IDLE_INTERVAL: Duration = Duration::from_secs(60);

/// Rate-limits zero-PII `spatial_telemetry` logs to every 5 s when active (playback/AEC3,
/// external speech, or non-`DualSteered` array health), 60 s when idle (including steady
/// directional fan/AC MVDR nulling in an idle room), plus immediate emission on
/// `MicArrayHealth` failover/recovery, `aec_active`, first finite `aec_erle_db` in an active
/// playback burst, or polarity latch.
struct SpatialLogGate {
    last_emit: Option<Instant>,
    last_health: Option<MicArrayHealth>,
    last_aec_active: Option<bool>,
    last_polarity_inverted: Option<bool>,
    emitted_erle_in_burst: bool,
}

impl SpatialLogGate {
    fn new() -> Self {
        Self {
            last_emit: None,
            last_health: None,
            last_aec_active: None,
            last_polarity_inverted: None,
            emitted_erle_in_burst: false,
        }
    }

    fn poll(
        &mut self,
        now: Instant,
        telem: &SpatialTelemetry,
        ext_speech: bool,
    ) -> Option<&'static str> {
        if !telem.aec_active {
            self.emitted_erle_in_burst = false;
        }
        let has_finite_erle = telem.aec_erle_db.is_some_and(|v| v.is_finite());
        let active = telem.aec_active || ext_speech || telem.health != MicArrayHealth::DualSteered;

        let reason = if self
            .last_polarity_inverted
            .is_some_and(|prev| prev != telem.polarity_inverted)
        {
            Some("polarity_corrected")
        } else if self.last_health.is_some_and(|prev| prev != telem.health) {
            Some("health_change")
        } else if self
            .last_aec_active
            .is_some_and(|prev| prev != telem.aec_active)
        {
            Some(if telem.aec_active {
                "aec_start"
            } else {
                "aec_end"
            })
        } else if telem.aec_active && has_finite_erle && !self.emitted_erle_in_burst {
            Some("aec_erle_ready")
        } else {
            let interval = if active {
                SPATIAL_LOG_ACTIVE_INTERVAL
            } else {
                SPATIAL_LOG_IDLE_INTERVAL
            };
            let due = self
                .last_emit
                .is_none_or(|t| now.saturating_duration_since(t) >= interval);
            due.then_some(if active {
                "active_heartbeat"
            } else {
                "idle_heartbeat"
            })
        };

        if reason.is_some() {
            self.last_emit = Some(now);
            if telem.aec_active && has_finite_erle {
                self.emitted_erle_in_burst = true;
            }
        }
        self.last_health = Some(telem.health);
        self.last_aec_active = Some(telem.aec_active);
        self.last_polarity_inverted = Some(telem.polarity_inverted);
        reason
    }
}

fn log_spatial_telemetry(reason: &str, telem: &SpatialTelemetry) {
    let tdoa = (telem.tdoa_samples * 100.0).round() / 100.0;
    let coh = (telem.coherence * 1000.0).round() / 1000.0;
    let mvdr = (telem.mvdr_suppression_db * 100.0).round() / 100.0;
    let cdr = (telem.cdr_avg_gain * 1000.0).round() / 1000.0;
    if let Some(erle) = telem.aec_erle_db.filter(|v| v.is_finite()) {
        let erle_rounded = (f64::from(erle) * 100.0).round() / 100.0;
        log::info!(
            event = "spatial_telemetry",
            reason = reason,
            health = telem.health.as_str(),
            tdoa_samples = tdoa,
            coherence = coh,
            mvdr_suppression_db = mvdr,
            cdr_avg_gain = cdr,
            noise_frozen = telem.noise_frozen,
            aec_active = telem.aec_active,
            aec_erle_db = erle_rounded,
            polarity_inverted = telem.polarity_inverted,
            noise_hops = telem.noise_hops,
            rollbacks = telem.rollbacks;
            "spatial: reason={} health={} tdoa={:+.2} coh={:.3} mvdr={:.2} dB cdr={:.3} frozen={} aec={} aec_erle_db={:.2} dB pol_inv={} hops={} rollbacks={}",
            reason,
            telem.health.as_str(),
            telem.tdoa_samples,
            telem.coherence,
            telem.mvdr_suppression_db,
            telem.cdr_avg_gain,
            telem.noise_frozen,
            telem.aec_active,
            erle,
            telem.polarity_inverted,
            telem.noise_hops,
            telem.rollbacks
        );
    } else {
        log::info!(
            event = "spatial_telemetry",
            reason = reason,
            health = telem.health.as_str(),
            tdoa_samples = tdoa,
            coherence = coh,
            mvdr_suppression_db = mvdr,
            cdr_avg_gain = cdr,
            noise_frozen = telem.noise_frozen,
            aec_active = telem.aec_active,
            polarity_inverted = telem.polarity_inverted,
            noise_hops = telem.noise_hops,
            rollbacks = telem.rollbacks;
            "spatial: reason={} health={} tdoa={:+.2} coh={:.3} mvdr={:.2} dB cdr={:.3} frozen={} aec={} aec_erle_db=none pol_inv={} hops={} rollbacks={}",
            reason,
            telem.health.as_str(),
            telem.tdoa_samples,
            telem.coherence,
            telem.mvdr_suppression_db,
            telem.cdr_avg_gain,
            telem.noise_frozen,
            telem.aec_active,
            telem.polarity_inverted,
            telem.noise_hops,
            telem.rollbacks
        );
    }
}

#[derive(Default)]
struct SpatialCaptureState {
    latest: Option<SpatialTelemetry>,
    turn_window: Option<SpatialTurnWindow>,
    pending_start_rollbacks: Option<u64>,
}

pub(crate) struct CaptureShared {
    subscribers: Mutex<Vec<SyncSender<CaptureFrame>>>,
    wake_subscribers: Mutex<Vec<SyncSender<WakeCaptureFrame>>>,
    /// Lock-free speech-activity gate driven by `WakeVadGate` / `MicMode::Stream` (or
    /// `Audio::set_wake_speech_active`) to freeze MVDR noise-covariance updates on speech.
    wake_speech_active: Arc<AtomicBool>,
    /// Latest spatial telemetry + bounded per-turn rollup window (stereo Beamform only).
    spatial_state: Mutex<SpatialCaptureState>,
    /// Lock-free packed `(seq: u32 << 32) | (erle_f32_bits: u32)` for WebRTC AEC3 ERLE in dB
    /// (`NaN` bits when AEC3 is idle or unconverged). Packing sequence + value into one `AtomicU64`
    /// guarantees readers never observe a torn `(old_seq, new_val)` pair across turn boundaries.
    latest_aec_erle_packed: std::sync::atomic::AtomicU64,
    /// File backend in non-real-time mode: wait (up to 1 s) for room instead of dropping.
    patient: bool,
}

impl CaptureShared {
    pub fn new(patient: bool) -> Self {
        Self {
            subscribers: Mutex::new(Vec::new()),
            wake_subscribers: Mutex::new(Vec::new()),
            wake_speech_active: Arc::new(AtomicBool::new(false)),
            spatial_state: Mutex::new(SpatialCaptureState::default()),
            latest_aec_erle_packed: std::sync::atomic::AtomicU64::new(u64::from(f32::NAN.to_bits())),
            patient,
        }
    }

    pub fn set_latest_aec_erle_db(&self, erle_db: Option<f32>) {
        let finite = erle_db.filter(|v| v.is_finite());
        let bits = finite.map_or(f32::NAN.to_bits(), f32::to_bits);
        let mut cur = self.latest_aec_erle_packed.load(Ordering::Acquire);
        loop {
            let cur_seq = (cur >> 32) as u32;
            let next_seq = if finite.is_some() {
                let s = cur_seq.wrapping_add(1);
                if s == 0 { 1 } else { s }
            } else {
                cur_seq
            };
            let next = (u64::from(next_seq) << 32) | u64::from(bits);
            match self.latest_aec_erle_packed.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }

    pub fn latest_aec_erle_db(&self) -> Option<f32> {
        self.latest_aec_erle_db_with_seq().1
    }

    pub fn latest_aec_erle_db_with_seq(&self) -> (u64, Option<f32>) {
        let packed = self.latest_aec_erle_packed.load(Ordering::Acquire);
        let seq = u64::from((packed >> 32) as u32);
        let v = f32::from_bits(packed as u32);
        (seq, v.is_finite().then_some(v))
    }

    pub fn record_spatial(&self, telem: SpatialTelemetry) {
        let mut st = lock(&self.spatial_state);
        st.latest = Some(telem);
        match &mut st.turn_window {
            Some(w) => w.observe(telem),
            None => {
                let mut w = SpatialTurnWindow::from_telemetry(telem);
                if let Some(base_rollbacks) = st.pending_start_rollbacks.take() {
                    w.start_rollbacks = base_rollbacks;
                }
                st.turn_window = Some(w);
            }
        }
    }

    pub fn latest_spatial(&self) -> Option<SpatialTelemetry> {
        lock(&self.spatial_state).latest
    }

    pub fn reset_spatial_turn_window(&self) {
        let mut st = lock(&self.spatial_state);
        st.turn_window = None;
        st.pending_start_rollbacks = st.latest.map(|t| t.rollbacks);
    }

    pub fn take_spatial_turn_window(&self) -> Option<SpatialTurnWindow> {
        let mut st = lock(&self.spatial_state);
        let out = st.turn_window.take();
        st.pending_start_rollbacks = st.latest.map(|t| t.rollbacks);
        out
    }

    pub fn set_wake_speech_active(&self, active: bool) {
        self.wake_speech_active.store(active, Ordering::Release);
    }

    pub fn wake_speech_active_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.wake_speech_active)
    }

    pub fn subscribe(&self, capacity: usize) -> Receiver<CaptureFrame> {
        let (tx, rx) = sync_channel(capacity);
        lock(&self.subscribers).push(tx);
        rx
    }

    pub fn subscribe_wake(&self, capacity: usize) -> Receiver<WakeCaptureFrame> {
        let (tx, rx) = sync_channel(capacity);
        lock(&self.wake_subscribers).push(tx);
        rx
    }

    /// Sends to every subscriber; returns how many frames were dropped.
    fn fan_out(&self, wake_frame: &WakeCaptureFrame, stop: &AtomicBool) -> u64 {
        let frame = &wake_frame.frame;
        if self.patient && frame.index == 0 {
            // Deterministic mode: the first frame waits (up to 1 s) for a subscriber, so a
            // test that subscribes right after `start` sees the capture from its first sample.
            let deadline = Instant::now() + Duration::from_secs(1);
            while lock(&self.subscribers).is_empty()
                && lock(&self.wake_subscribers).is_empty()
                && Instant::now() < deadline
                && !stop.load(Ordering::Relaxed)
            {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let mut dropped = 0;
        {
            let mut subs = lock(&self.subscribers);
            subs.retain(|tx| {
                let mut item = frame.clone();
                let deadline = Instant::now() + Duration::from_secs(1);
                loop {
                    match tx.try_send(item) {
                        Ok(()) => return true,
                        Err(TrySendError::Disconnected(_)) => return false,
                        Err(TrySendError::Full(back)) => {
                            if !self.patient
                                || Instant::now() >= deadline
                                || stop.load(Ordering::Relaxed)
                            {
                                dropped += 1;
                                return true;
                            }
                            item = back;
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    }
                }
            });
        }
        {
            let mut wsubs = lock(&self.wake_subscribers);
            wsubs.retain(|tx| {
                let mut item = wake_frame.clone();
                let deadline = Instant::now() + Duration::from_secs(1);
                loop {
                    match tx.try_send(item) {
                        Ok(()) => return true,
                        Err(TrySendError::Disconnected(_)) => return false,
                        Err(TrySendError::Full(back)) => {
                            if !self.patient
                                || Instant::now() >= deadline
                                || stop.load(Ordering::Relaxed)
                            {
                                dropped += 1;
                                return true;
                            }
                            item = back;
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    }
                }
            });
        }
        dropped
    }
}

/// Development only: with `QUACK_INJECT_DIR` (or legacy `HOME_COMPANION_INJECT_DIR`) set, a 16 kHz WAV dropped there as
/// `inject.wav` replaces the microphone, frame by frame at the card's pace, then the file is
/// removed and the microphone comes back. It lets recorded voices drive the running body (the
/// wake word, the reflexes, Home Assistant) for trials without a person in the room.
struct Injector {
    path: std::path::PathBuf,
    pending: std::collections::VecDeque<i16>,
    checked: Instant,
}

impl Injector {
    fn from_env() -> Option<Injector> {
        let dir = std::env::var_os("QUACK_INJECT_DIR")
            .or_else(|| std::env::var_os("HOME_COMPANION_INJECT_DIR"))?;
        let path = std::path::PathBuf::from(dir).join("inject.wav");
        log::warn!("capture: test injection on, from {}", path.display());
        Some(Injector {
            path,
            pending: Default::default(),
            checked: Instant::now(),
        })
    }

    fn replace(&mut self, frame: &mut [i16]) {
        if self.pending.is_empty() && self.checked.elapsed() >= Duration::from_millis(100) {
            self.checked = Instant::now();
            if self.path.exists() {
                match crate::wav::read_mono_16k(&self.path, ChannelPick::Left) {
                    Ok(v) => {
                        log::info!(
                            "capture: injecting {:.2} s from {}",
                            v.len() as f64 / 16_000.0,
                            self.path.display()
                        );
                        self.pending.extend(v);
                    }
                    Err(e) => log::warn!("capture: {}: {e}", self.path.display()),
                }
                let _ = std::fs::remove_file(&self.path);
            }
        }
        if self.pending.is_empty() {
            return;
        }
        for x in frame.iter_mut() {
            *x = self.pending.pop_front().unwrap_or(0);
        }
        if self.pending.is_empty() {
            log::info!("capture: injection over, the microphone again");
        }
    }
}

pub(crate) struct CapThreadCfg {
    pub pick: ChannelPick,
    pub agc: Option<Agc>,
    /// `(aec_left, optional aec_right for dual-mic pre-beamform AEC3, shared render ref bus)`.
    pub aec: Option<(Aec3, Option<Aec3>, Arc<AecRefBus>)>,
    pub ultrasonic: Option<Arc<crate::ultrasonic::UltrasonicShared>>,
    pub realtime_prio: bool,
}

pub(crate) fn capture_thread(
    mut be: Box<dyn Capture>,
    shared: Arc<CaptureShared>,
    mut cfg: CapThreadCfg,
    recorder: Option<Recorder>,
    stats: Arc<StatsShared>,
    stop: Arc<AtomicBool>,
    events: EventSink,
) {
    if cfg.realtime_prio {
        try_realtime("audio-capture");
    }
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        capture_loop(
            &mut *be,
            &shared,
            &mut cfg,
            recorder.as_ref(),
            &stats,
            &stop,
            &events,
        )
    }));
    stats.capture_cpu_s.set(thread_cpu_seconds());
    let err = match res {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(format!("capture: {e}")),
        Err(_) => Some("capture thread panicked".to_string()),
    };
    if let Some(e) = err {
        log::error!("{e}");
        events(AudioEvent::Error(e));
    }
}

/// Turns periods of interleaved capture into 20 ms mono frames.
pub(crate) struct Rechunker {
    pick: ChannelPick,
    acc: Vec<i16>,
}

impl Rechunker {
    pub fn new(pick: ChannelPick) -> Self {
        Self {
            pick,
            acc: Vec::with_capacity(FRAME_SAMPLES * 4),
        }
    }

    pub fn push(&mut self, interleaved: &[i16], channels: usize) {
        let channels = channels.max(1);
        self.acc.extend(
            interleaved
                .chunks_exact(channels)
                .map(|f| pick_frame(f, self.pick)),
        );
    }

    /// The next complete frame, if any.
    pub fn next_frame(&mut self) -> Option<Vec<i16>> {
        (self.acc.len() >= FRAME_SAMPLES).then(|| self.acc.drain(..FRAME_SAMPLES).collect())
    }
}

/// Bit-packed queue tracking raw per-channel rail clipping (`>= 32_760`) aligned with
/// `FRAME_SAMPLES * ratio` raw input frames per 20 ms 16 kHz output frame.
struct RawClipQueue {
    bits: std::collections::VecDeque<u8>,
    max_backlog: usize,
}

impl RawClipQueue {
    fn new(raw_per_frame: usize) -> Self {
        let max_backlog = raw_per_frame.max(FRAME_SAMPLES) * 16;
        Self {
            bits: std::collections::VecDeque::with_capacity(max_backlog),
            max_backlog,
        }
    }

    fn push_interleaved(&mut self, interleaved: &[i16], channels: usize) {
        if channels < 2 {
            return;
        }
        let incoming = interleaved.len() / channels;
        let skip = incoming.saturating_sub(self.max_backlog);
        let keep = incoming - skip;
        let total = self.bits.len() + keep;
        if total > self.max_backlog {
            self.bits.drain(..(total - self.max_backlog));
        }
        for f in interleaved[skip * channels..].chunks_exact(channels) {
            let b0 = u8::from(f[0].unsigned_abs() >= 32_760);
            let b1 = u8::from(f[1].unsigned_abs() >= 32_760);
            self.bits.push_back(b0 | (b1 << 1));
        }
    }

    fn take_counts(&mut self, max_frames: usize) -> (usize, usize, usize) {
        let take = self.bits.len().min(max_frames);
        let mut c0 = 0usize;
        let mut c1 = 0usize;
        for b in self.bits.drain(..take) {
            c0 += usize::from(b & 1);
            c1 += usize::from((b >> 1) & 1);
        }
        (c0, c1, take)
    }
}

fn capture_loop(
    be: &mut dyn Capture,
    shared: &CaptureShared,
    cfg: &mut CapThreadCfg,
    recorder: Option<&Recorder>,
    stats: &StatsShared,
    stop: &AtomicBool,
    events: &EventSink,
) -> Result<(), crate::Error> {
    let ch = be.channels();
    let cap_rate = be.sample_rate();
    let mut buf = vec![0i16; be.period_frames() * ch];
    let stereo_beamform = ch == 2 && cfg.pick == ChannelPick::Beamform;
    let mono_beamform = ch == 1 && cfg.pick == ChannelPick::Beamform;

    let mut dec_l = (cap_rate != crate::CAPTURE_RATE)
        .then(|| crate::apm::Decimator48To16::new(cap_rate));
    let mut dec_r = (stereo_beamform && cap_rate != crate::CAPTURE_RATE)
        .then(|| crate::apm::Decimator48To16::new(cap_rate));
    let mut beamformer = stereo_beamform.then(|| DualMicBeamformer::new(crate::CAPTURE_RATE));
    let mut mono_dc = mono_beamform.then(|| crate::spatial::DcBlocker::new(crate::CAPTURE_RATE));

    let mut chunks = Rechunker::new(if dec_l.is_some() {
        ChannelPick::Left
    } else {
        cfg.pick
    });
    let mut acc_l: Vec<i16> = Vec::with_capacity(FRAME_SAMPLES * 4);
    let mut acc_r: Vec<i16> = Vec::with_capacity(FRAME_SAMPLES * 4);
    let mut frame_l = [0i16; FRAME_SAMPLES];
    let mut frame_r = [0i16; FRAME_SAMPLES];
    let mut out_frame = [0i16; FRAME_SAMPLES];
    let raw_per_frame =
        ((FRAME_SAMPLES * cap_rate as usize) / crate::CAPTURE_RATE as usize).max(FRAME_SAMPLES);
    let mut raw_clips = RawClipQueue::new(raw_per_frame);
    let mut picked_raw = Vec::new();
    let mut dec_f32 = Vec::new();
    let mut dec_i16 = Vec::new();
    let mut index = 0u64;
    let mut dropped_total = 0u64;
    let mut reported_dropped = 0u64;
    let mut last_drop_event = Instant::now() - Duration::from_secs(10);
    let mut last_overruns = 0u64;
    let mut inject = Injector::from_env();
    let mut spatial_log = SpatialLogGate::new();

    let mut emit_frame = |samples: &mut [i16],
                          coherence: f32,
                          tdoa_samples: f32,
                          mvdr_suppression_db: f32,
                          agc: &mut Option<Agc>|
     -> Result<(), crate::Error> {
        let (pre_agc_samples, pre_agc_level) = if agc.is_some() {
            let pre: Arc<[i16]> = Arc::from(&*samples);
            let lvl = Level::of(&pre);
            (Some(pre), lvl)
        } else {
            (None, Level::default())
        };
        if let Some(agc_proc) = agc.as_mut() {
            agc_proc.process(samples)?;
        }
        let level = Level::of(samples);
        if let Some(r) = recorder {
            r.tap(samples);
        }
        let samples_arc: Arc<[i16]> = Arc::from(&*samples);
        let frame = CaptureFrame {
            samples: Arc::clone(&samples_arc),
            index,
            level,
        };
        let wake_frame = WakeCaptureFrame {
            pre_agc_samples: pre_agc_samples.unwrap_or(samples_arc),
            pre_agc_level: if agc.is_some() { pre_agc_level } else { level },
            coherence,
            tdoa_samples,
            mvdr_suppression_db,
            speech_gate: Some(shared.wake_speech_active_flag()),
            frame,
        };
        index += 1;
        dropped_total += shared.fan_out(&wake_frame, stop);
        stats.capture_frames.store(index, Ordering::Relaxed);
        stats
            .capture_dropped
            .store(dropped_total, Ordering::Relaxed);
        if dropped_total > reported_dropped && last_drop_event.elapsed() >= Duration::from_secs(1) {
            reported_dropped = dropped_total;
            last_drop_event = Instant::now();
            log::warn!("capture: subscriber queue full, {dropped_total} frames dropped so far");
            events(AudioEvent::CaptureDropped {
                total: dropped_total,
            });
        }
        if index % 25 == 0 {
            stats.capture_cpu_s.set(thread_cpu_seconds());
        }
        Ok(())
    };

    while !stop.load(Ordering::Relaxed) {
        be.read(&mut buf)?;
        // Raw 48 kHz 2-ch ultrasonic sonar tap stays strictly untouched before decimation.
        if cap_rate == crate::OUTPUT_RATE
            && let Some(us) = cfg.ultrasonic.as_ref()
        {
            us.process_capture_48k(&buf, ch);
        }

        if let Some(bf) = beamformer.as_mut() {
            // AEC3-First dual-mic pipeline:
            // 1. Track raw pre-FIR rail clipping per exact 20 ms window (so Nyquist rail
            //    oscillations attenuated by the 63-tap Kaiser FIR still trigger single-mic
            //    failover without bleeding across adjacent 20 ms frames) and decimate DMIC1
            //    and DMIC2 independently 48 -> 16 kHz.
            if dec_l.is_some() {
                raw_clips.push_interleaved(&buf, ch);
            }
            if let (Some(dl), Some(dr)) = (dec_l.as_mut(), dec_r.as_mut()) {
                dl.push_interleaved_channel_i16(&buf, ch, 0, &mut acc_l);
                dr.push_interleaved_channel_i16(&buf, ch, 1, &mut acc_r);
            } else {
                for f in buf.chunks_exact(ch) {
                    acc_l.push(f[0]);
                    acc_r.push(f[1]);
                }
            }
            while acc_l.len() >= FRAME_SAMPLES && acc_r.len() >= FRAME_SAMPLES {
                frame_l.copy_from_slice(&acc_l[..FRAME_SAMPLES]);
                frame_r.copy_from_slice(&acc_r[..FRAME_SAMPLES]);
                acc_l.drain(..FRAME_SAMPLES);
                acc_r.drain(..FRAME_SAMPLES);

                // 2. Per-mic 16 kHz playback-gated AEC3 sharing one AecRefBus (0% CPU when idle).
                let (aec_active, aec_erle_db) = if let Some((aec_l, aec_r_opt, bus)) = cfg.aec.as_mut() {
                    if let Some(aec_r) = aec_r_opt.as_mut() {
                        let active = Aec3::process_stereo_if_active(
                            aec_l,
                            aec_r,
                            &mut frame_l,
                            &mut frame_r,
                            bus,
                        )?;
                        let erle = if active {
                            Aec3::combine_erle_db(aec_l.erle_db(), aec_r.erle_db())
                        } else {
                            None
                        };
                        (active, erle)
                    } else {
                        let active = aec_l.process_if_active(&mut frame_l, bus)?;
                        let erle = if active { aec_l.erle_db() } else { None };
                        (active, erle)
                    }
                } else {
                    (false, None)
                };
                shared.set_latest_aec_erle_db(aec_erle_db);

                // 3. Unified 16 kHz STFT spatial front-end (GCC-PHAT + VAD-frozen MVDR + CDR).
                if dec_l.is_some() {
                    let (c0, c1, take) = raw_clips.take_counts(raw_per_frame);
                    if take > 0 {
                        bf.note_raw_clip_counts(c0, c1, take);
                    }
                }
                let ext_speech = shared.wake_speech_active.load(Ordering::Acquire);
                bf.set_external_speech_active(ext_speech);
                bf.set_playback_active(aec_active);
                bf.process_stereo_16k_into(&frame_l, &frame_r, &mut out_frame);
                if let Some(i) = inject.as_mut() {
                    i.replace(&mut out_frame);
                }
                let mut telem = bf.telemetry();
                telem.aec_erle_db = aec_erle_db;
                shared.record_spatial(telem);
                if let Some(reason) = spatial_log.poll(Instant::now(), &telem, ext_speech) {
                    log_spatial_telemetry(reason, &telem);
                }
                emit_frame(
                    &mut out_frame,
                    telem.coherence,
                    telem.tdoa_samples,
                    telem.mvdr_suppression_db,
                    &mut cfg.agc,
                )?;
            }
        } else {
            if let Some(dec) = dec_l.as_mut() {
                picked_raw.clear();
                picked_raw.extend(buf.chunks_exact(ch.max(1)).map(|f| pick_frame(f, cfg.pick)));
                dec_f32.clear();
                dec.push_interleaved(&picked_raw, 1, &mut dec_f32);
                dec_i16.clear();
                dec_i16.extend(
                    dec_f32
                        .iter()
                        .map(|&s| (s * 32768.0).round().clamp(-32768.0, 32767.0) as i16),
                );
                chunks.push(&dec_i16, 1);
            } else {
                chunks.push(&buf, ch);
            }
            while let Some(mut samples) = chunks.next_frame() {
                if let Some(i) = inject.as_mut() {
                    i.replace(&mut samples);
                }
                let aec_erle_db = if let Some((aec_l, _, bus)) = cfg.aec.as_mut() {
                    if aec_l.process_if_active(&mut samples, bus)? {
                        aec_l.erle_db()
                    } else {
                        None
                    }
                } else {
                    None
                };
                shared.set_latest_aec_erle_db(aec_erle_db);
                if let Some(dc) = mono_dc.as_mut() {
                    for s in &mut samples {
                        let y = dc.step(*s as f32 / 32768.0);
                        *s = (y * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
                    }
                }
                emit_frame(&mut samples, 1.0, 0.0, 0.0, &mut cfg.agc)?;
            }
        }
        let xr = be.xruns();
        stats.overruns.store(xr.overruns, Ordering::Relaxed);
        stats.cap_recoveries.store(xr.recoveries, Ordering::Relaxed);
        if xr.overruns > last_overruns {
            last_overruns = xr.overruns;
            log::warn!("capture: overrun (total {})", xr.overruns);
            events(AudioEvent::Overrun { total: xr.overruns });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rechunks_any_period_to_320() {
        let mut r = Rechunker::new(ChannelPick::Right);
        let mut got = Vec::new();
        for p in 0..10 {
            let period: Vec<i16> = (0..347 * 2).map(|i| (p * 1000 + i) as i16).collect();
            r.push(&period, 2);
            while let Some(f) = r.next_frame() {
                got.push(f);
            }
        }
        assert_eq!(got.len(), 3470 / 320);
        assert!(got.iter().all(|f| f.len() == 320));
        assert_eq!(got[0][0], 1);
        // Frame 1 starts at sample 320; sample 347 is the first of period 1 (right = odd index).
        assert_eq!(got[1][27], 1001);
    }

    #[test]
    fn capture_shared_speech_gate_round_trips_through_wake_frame() {
        let shared = CaptureShared::new(false);
        assert!(!shared.wake_speech_active.load(Ordering::Acquire));

        let rx = shared.subscribe_wake(4);
        let stop = AtomicBool::new(false);
        let samples: Arc<[i16]> = vec![0i16; FRAME_SAMPLES].into();
        let wf = WakeCaptureFrame {
            frame: CaptureFrame {
                samples: Arc::clone(&samples),
                index: 0,
                level: Level::default(),
            },
            pre_agc_samples: samples,
            pre_agc_level: Level::default(),
            coherence: 0.9,
            tdoa_samples: 2.75,
            mvdr_suppression_db: 11.4,
            speech_gate: Some(shared.wake_speech_active_flag()),
        };
        assert_eq!(shared.fan_out(&wf, &stop), 0);

        let recv = rx.recv().unwrap();
        assert!((recv.tdoa_samples - 2.75).abs() < 1e-6);
        assert!((recv.mvdr_suppression_db - 11.4).abs() < 1e-6);
        recv.set_speech_active(true);
        assert!(shared.wake_speech_active.load(Ordering::Acquire));
        shared.set_wake_speech_active(false);
        assert!(!shared.wake_speech_active.load(Ordering::Acquire));
    }

    #[test]
    fn raw_clip_queue_attributes_exact_20ms_windows_across_30ms_and_40ms_periods() {
        const RAW_20MS: usize = FRAME_SAMPLES * 3; // 960 stereo frames at 48 kHz

        // 1. 40 ms period: 960 clean frames followed by 960 rail-clipped ch0 frames must report
        //    0/960 on frame 0 and 960/960 on frame 1 (never 50% on both).
        let mut q40 = RawClipQueue::new(RAW_20MS);
        let mut period40 = Vec::with_capacity(RAW_20MS * 2 * 2);
        for _ in 0..RAW_20MS {
            period40.extend_from_slice(&[100, 100]);
        }
        for _ in 0..RAW_20MS {
            period40.extend_from_slice(&[32_767, 100]);
        }
        q40.push_interleaved(&period40, 2);
        assert_eq!(q40.take_counts(RAW_20MS), (0, 0, RAW_20MS));
        assert_eq!(q40.take_counts(RAW_20MS), (RAW_20MS, 0, RAW_20MS));
        assert_eq!(q40.take_counts(RAW_20MS), (0, 0, 0));

        // 2. 30 ms periods: period 0 has 960 clean + 480 clipped ch0; period 1 has 1440 clean.
        //    Exact 20 ms attribution: frame 0 -> 0/960, frame 1 -> 480/960, frame 2 -> 0/960.
        let mut q30 = RawClipQueue::new(RAW_20MS);
        let mut p0 = Vec::with_capacity(1440 * 2);
        for _ in 0..960 {
            p0.extend_from_slice(&[100, 100]);
        }
        for _ in 0..480 {
            p0.extend_from_slice(&[-32_768, 100]);
        }
        q30.push_interleaved(&p0, 2);
        assert_eq!(q30.take_counts(RAW_20MS), (0, 0, RAW_20MS));

        let p1 = vec![100i16; 1440 * 2];
        q30.push_interleaved(&p1, 2);
        assert_eq!(q30.take_counts(RAW_20MS), (480, 0, RAW_20MS));
        assert_eq!(q30.take_counts(RAW_20MS), (0, 0, RAW_20MS));
        assert_eq!(q30.take_counts(RAW_20MS), (0, 0, 0));
    }

    #[test]
    fn spatial_log_gate_enforces_active_idle_intervals_and_immediate_transitions() {
        let mut gate = SpatialLogGate::new();
        let t0 = Instant::now();
        let idle = SpatialTelemetry {
            coherence: 0.12,
            tdoa_samples: 0.0,
            mvdr_suppression_db: 0.4,
            cdr_avg_gain: 0.62,
            noise_frozen: false,
            health: MicArrayHealth::DualSteered,
            noise_hops: 50,
            rollbacks: 0,
            aec_active: false,
            aec_erle_db: None,
            polarity_inverted: false,
        };

        assert_eq!(gate.poll(t0, &idle, false), Some("idle_heartbeat"));
        assert_eq!(gate.poll(t0 + Duration::from_secs(10), &idle, false), None);
        assert_eq!(gate.poll(t0 + Duration::from_secs(59), &idle, false), None);
        assert_eq!(
            gate.poll(t0 + Duration::from_secs(60), &idle, false),
            Some("idle_heartbeat")
        );

        let t1 = t0 + Duration::from_secs(61);
        let mut aec_on = idle;
        aec_on.aec_active = true;
        assert_eq!(gate.poll(t1, &aec_on, false), Some("aec_start"));
        // First finite ERLE during active playback triggers a one-shot `aec_erle_ready` emit.
        let mut aec_erle = aec_on;
        aec_erle.aec_erle_db = Some(14.25);
        assert_eq!(
            gate.poll(t1 + Duration::from_secs(1), &aec_erle, false),
            Some("aec_erle_ready")
        );
        // Subsequent finite ERLE frames within the same burst obey the 5 s active heartbeat.
        assert_eq!(gate.poll(t1 + Duration::from_secs(4), &aec_erle, false), None);
        assert_eq!(
            gate.poll(t1 + Duration::from_secs(6), &aec_erle, false),
            Some("active_heartbeat")
        );

        let mut health_flip = aec_erle;
        health_flip.health = MicArrayHealth::RightFallback;
        assert_eq!(
            gate.poll(t1 + Duration::from_secs(7), &health_flip, false),
            Some("health_change")
        );

        let mut aec_off = health_flip;
        aec_off.aec_active = false;
        aec_off.aec_erle_db = None;
        assert_eq!(
            gate.poll(t1 + Duration::from_secs(8), &aec_off, false),
            Some("aec_end")
        );

        let mut pol_inv = aec_off;
        pol_inv.polarity_inverted = true;
        assert_eq!(
            gate.poll(t1 + Duration::from_secs(9), &pol_inv, false),
            Some("polarity_corrected")
        );
    }

    #[test]
    fn spatial_log_gate_keeps_idle_mvdr_suppression_on_60s_idle_heartbeat() {
        let mut gate = SpatialLogGate::new();
        let t0 = Instant::now();
        // Idle DualSteered room with steady directional fan/AC MVDR suppression (>= 2.0 dB)
        // must stay on the 60 s `idle_heartbeat` cadence rather than spamming `active_heartbeat`.
        let idle_mvdr = SpatialTelemetry {
            coherence: 0.72,
            tdoa_samples: 0.0,
            mvdr_suppression_db: 2.2,
            cdr_avg_gain: 0.58,
            noise_frozen: false,
            health: MicArrayHealth::DualSteered,
            noise_hops: 500,
            rollbacks: 0,
            aec_active: false,
            aec_erle_db: None,
            polarity_inverted: false,
        };

        assert_eq!(gate.poll(t0, &idle_mvdr, false), Some("idle_heartbeat"));
        assert_eq!(
            gate.poll(t0 + Duration::from_secs(5), &idle_mvdr, false),
            None
        );
        assert_eq!(
            gate.poll(t0 + Duration::from_secs(10), &idle_mvdr, false),
            None
        );
        assert_eq!(
            gate.poll(t0 + Duration::from_secs(59), &idle_mvdr, false),
            None
        );
        assert_eq!(
            gate.poll(t0 + Duration::from_secs(60), &idle_mvdr, false),
            Some("idle_heartbeat")
        );

        // External speech still accelerates to the 5 s `active_heartbeat` cadence.
        assert_eq!(
            gate.poll(t0 + Duration::from_secs(64), &idle_mvdr, true),
            None
        );
        assert_eq!(
            gate.poll(t0 + Duration::from_secs(65), &idle_mvdr, true),
            Some("active_heartbeat")
        );
        // Returning to idle resumes the 60 s cadence even with higher steady MVDR suppression.
        let mut idle_strong_mvdr = idle_mvdr;
        idle_strong_mvdr.mvdr_suppression_db = 8.5;
        assert_eq!(
            gate.poll(t0 + Duration::from_secs(75), &idle_strong_mvdr, false),
            None
        );
        assert_eq!(
            gate.poll(t0 + Duration::from_secs(124), &idle_strong_mvdr, false),
            None
        );
        assert_eq!(
            gate.poll(t0 + Duration::from_secs(125), &idle_strong_mvdr, false),
            Some("idle_heartbeat")
        );

        // Degraded array health still transitions immediately and logs at the 5 s active cadence.
        let mut degraded = idle_mvdr;
        degraded.health = MicArrayHealth::LeftFallback;
        assert_eq!(
            gate.poll(t0 + Duration::from_secs(126), &degraded, false),
            Some("health_change")
        );
        assert_eq!(
            gate.poll(t0 + Duration::from_secs(130), &degraded, false),
            None
        );
        assert_eq!(
            gate.poll(t0 + Duration::from_secs(131), &degraded, false),
            Some("active_heartbeat")
        );
    }

    #[test]
    fn spatial_turn_window_tracks_rollups_and_resets_cleanly_across_turns() {
        let shared = CaptureShared::new(false);
        assert!(shared.take_spatial_turn_window().is_none());

        let base = SpatialTelemetry {
            coherence: 0.25,
            tdoa_samples: 0.0,
            mvdr_suppression_db: 1.5,
            cdr_avg_gain: 0.72,
            noise_frozen: false,
            health: MicArrayHealth::DualSteered,
            noise_hops: 40,
            rollbacks: 2,
            aec_active: false,
            aec_erle_db: None,
            polarity_inverted: false,
        };
        shared.record_spatial(base);
        shared.reset_spatial_turn_window();

        let mut peak_speech = base;
        peak_speech.coherence = 0.91;
        peak_speech.tdoa_samples = -4.25;
        peak_speech.mvdr_suppression_db = 14.8;
        peak_speech.cdr_avg_gain = 0.36;
        peak_speech.noise_frozen = true;
        peak_speech.rollbacks = 4;
        peak_speech.aec_active = true;
        peak_speech.aec_erle_db = Some(13.75);
        shared.record_spatial(peak_speech);

        let mut failover = base;
        failover.health = MicArrayHealth::RightFallback;
        shared.record_spatial(failover);

        // Turn settled back to quiet idle before TurnTrace completion.
        let mut quiet_end = base;
        quiet_end.rollbacks = 4;
        shared.record_spatial(quiet_end);

        let w1 = shared
            .take_spatial_turn_window()
            .expect("expected active spatial turn window");
        assert_eq!(w1.latest, quiet_end);
        assert!((w1.peak_mvdr_suppression_db - 14.8).abs() < 1e-5);
        assert!((w1.peak_coherence - 0.91).abs() < 1e-5);
        assert!((w1.tdoa_at_peak_coherence + 4.25).abs() < 1e-5);
        assert!((w1.min_cdr_gain - 0.36).abs() < 1e-5);
        assert!(w1.aec_active_any);
        assert!(
            w1.aec_erle_db.is_some_and(|v| (v - 13.75).abs() < 1e-5),
            "turn window must retain finite aec_erle_db even after settling to quiet idle"
        );
        assert!(w1.failover_any);
        assert_eq!(w1.start_rollbacks, 2);
        assert_eq!(w1.rollbacks_delta(), 2);

        // Taking again with no newly recorded frame returns None (never re-seeds from latest).
        assert!(shared.take_spatial_turn_window().is_none());

        // Barge-in / new-turn reset immediately after dirty telemetry must not inherit prior
        // turn's peak suppression, AEC flag, or failover while preserving rollback delta.
        shared.record_spatial(failover);
        let dirty_peak = SpatialTelemetry {
            aec_active: true,
            rollbacks: 4,
            ..peak_speech
        };
        shared.record_spatial(dirty_peak);
        shared.reset_spatial_turn_window();

        let mut next_turn = base;
        next_turn.rollbacks = 5;
        shared.record_spatial(next_turn);
        let w2 = shared
            .take_spatial_turn_window()
            .expect("expected isolated second turn window");
        assert!((w2.peak_mvdr_suppression_db - 1.5).abs() < 1e-5);
        assert!((w2.peak_coherence - 0.25).abs() < 1e-5);
        assert!(!w2.aec_active_any);
        assert!(!w2.failover_any);
        assert_eq!(w2.start_rollbacks, 4);
        assert_eq!(w2.rollbacks_delta(), 1);
    }

    #[test]
    fn raw_clip_queue_never_reallocates_on_200ms_48khz_period() {
        // Largest supported period at 48 kHz: 200 ms = 9,600 stereo frames (`raw_per_frame = 960`,
        // `max_backlog = 15_360`). Initial capacity must absorb multiple 200 ms periods and even
        // oversized bursts without ever reallocating the underlying VecDeque buffer.
        let mut q = RawClipQueue::new(FRAME_SAMPLES * 3);
        let init_cap = q.bits.capacity();
        assert!(init_cap >= 15_360, "init_cap={init_cap}");

        let mut period_200ms = vec![100i16; 9_600 * 2];
        period_200ms[9_599 * 2] = 32_767;
        q.push_interleaved(&period_200ms, 2);
        assert_eq!(q.bits.capacity(), init_cap, "reallocated on first 200 ms period");

        // Second 200 ms period exceeds 15,360 total; bounded drain before push prevents growth.
        q.push_interleaved(&period_200ms, 2);
        assert_eq!(q.bits.capacity(), init_cap, "reallocated on second 200 ms period");
        assert!(q.bits.len() <= 15_360);

        // Extreme burst (> max_backlog) also never reallocates.
        let burst = vec![-32_768i16; 20_000 * 2];
        q.push_interleaved(&burst, 2);
        assert_eq!(q.bits.capacity(), init_cap, "reallocated on oversized burst");
        assert_eq!(q.bits.len(), 15_360);
    }

    #[test]
    fn capture_shared_latest_aec_erle_filters_non_finite_and_clears_on_idle() {
        let shared = CaptureShared::new(false);
        assert_eq!(shared.latest_aec_erle_db(), None);

        shared.set_latest_aec_erle_db(Some(f32::NAN));
        assert_eq!(shared.latest_aec_erle_db(), None);

        shared.set_latest_aec_erle_db(Some(f32::INFINITY));
        assert_eq!(shared.latest_aec_erle_db(), None);

        shared.set_latest_aec_erle_db(Some(15.25));
        assert_eq!(shared.latest_aec_erle_db(), Some(15.25));
        let (seq1, val1) = shared.latest_aec_erle_db_with_seq();
        assert_eq!(val1, Some(15.25));
        assert!(seq1 >= 1);

        shared.set_latest_aec_erle_db(None);
        assert_eq!(shared.latest_aec_erle_db(), None);
        let (seq2, val2) = shared.latest_aec_erle_db_with_seq();
        assert_eq!(seq2, seq1);
        assert_eq!(val2, None);

        shared.set_latest_aec_erle_db(Some(16.0));
        let (seq3, val3) = shared.latest_aec_erle_db_with_seq();
        assert_eq!(val3, Some(16.0));
        assert_eq!(seq3, seq1 + 1);
    }

    #[test]
    fn spatial_telemetry_log_emits_aec_erle_db_only_when_finite() {
        use std::sync::{Mutex as StdMutex, OnceLock};

        #[derive(Debug, Clone)]
        struct Entry {
            msg: String,
            kvs: Vec<(String, String)>,
        }

        struct KvCollect(Vec<(String, String)>);
        impl<'kvs> log::kv::VisitSource<'kvs> for KvCollect {
            fn visit_pair(
                &mut self,
                key: log::kv::Key<'kvs>,
                value: log::kv::Value<'kvs>,
            ) -> Result<(), log::kv::Error> {
                self.0.push((key.as_str().to_string(), value.to_string()));
                Ok(())
            }
        }

        struct SpatialLogger;
        static LOGS: OnceLock<StdMutex<Vec<Entry>>> = OnceLock::new();
        static LOGGER: SpatialLogger = SpatialLogger;

        impl log::Log for SpatialLogger {
            fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
                metadata.level() <= log::Level::Info
            }
            fn log(&self, record: &log::Record<'_>) {
                if !self.enabled(record.metadata()) {
                    return;
                }
                let mut c = KvCollect(Vec::new());
                let _ = record.key_values().visit(&mut c);
                let store = LOGS.get_or_init(|| StdMutex::new(Vec::new()));
                if let Ok(mut g) = store.lock() {
                    g.push(Entry {
                        msg: record.args().to_string(),
                        kvs: c.0,
                    });
                }
            }
            fn flush(&self) {}
        }

        let _ = log::set_logger(&LOGGER);
        log::set_max_level(log::LevelFilter::Info);
        let store = LOGS.get_or_init(|| StdMutex::new(Vec::new()));
        store.lock().unwrap().clear();

        let active = SpatialTelemetry {
            aec_active: true,
            aec_erle_db: Some(14.37),
            ..SpatialTelemetry::default()
        };
        let idle = SpatialTelemetry {
            aec_active: false,
            aec_erle_db: None,
            ..SpatialTelemetry::default()
        };
        log_spatial_telemetry("aec_erle_ready", &active);
        log_spatial_telemetry("idle_heartbeat", &idle);

        let entries: Vec<Entry> = store
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.kvs.iter().any(|(k, v)| k == "event" && v == "spatial_telemetry"))
            .cloned()
            .collect();
        assert_eq!(entries.len(), 2, "expected 2 spatial_telemetry logs: {entries:?}");
        assert!(
            entries[0]
                .kvs
                .iter()
                .any(|(k, v)| k == "aec_erle_db" && v == "14.37"),
            "active spatial log must carry structured aec_erle_db=14.37, got {:?}",
            entries[0].kvs
        );
        assert!(
            entries[0].msg.contains("aec_erle_db=14.37 dB"),
            "active spatial message must contain aec_erle_db=14.37 dB: {}",
            entries[0].msg
        );
        assert!(
            !entries[1].kvs.iter().any(|(k, _)| k == "aec_erle_db"),
            "idle spatial log must not emit a bogus numeric aec_erle_db kv, got {:?}",
            entries[1].kvs
        );
        assert!(
            entries[1].msg.contains("aec_erle_db=none"),
            "idle spatial message must report aec_erle_db=none: {}",
            entries[1].msg
        );
    }
}
