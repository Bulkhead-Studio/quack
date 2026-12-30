// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! The capture thread: channel pick, re-chunking to 20 ms, optional AGC, level, recorder tap,
//! fan-out to the subscribers.

use crate::apm::{Aec3, AecRefBus, Agc};
use crate::backend::Capture;
use crate::beamform::DualMicBeamformer;
use crate::spatial::{
    MicArrayHealth, RAIL_CLIP_THRESHOLD, SpatialTelemetry, SpatialTurnWindow,
    dbfs_from_ms, sanitize_dbfs, sanitize_peak,
};
use crate::stats::{StatsShared, thread_cpu_seconds, try_realtime};
use crate::wav::pick_frame;
use crate::{
    AudioEvent, CaptureFrame, ChannelPick, EventSink, FRAME_SAMPLES, Level, Recorder,
    WakeCaptureFrame, lock,
};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SPATIAL_LOG_ACTIVE_INTERVAL: Duration = Duration::from_secs(5);
const SPATIAL_LOG_IDLE_INTERVAL: Duration = Duration::from_secs(60);

/// Rate-limits zero-PII `spatial_telemetry` logs to every 5 s when active (playback/AEC3,
/// external speech, non-`DualSteered` array health, or un-emitted clipping in the current
/// window), 60 s when idle (including steady directional fan/AC MVDR nulling in an idle room),
/// plus immediate emission on `MicArrayHealth` failover/recovery, `aec_active`, first finite
/// `aec_erle_db` in an active playback burst, or polarity latch. Rolls over peak/clipping
/// window accumulators cleanly on every emitted log line.
struct SpatialLogGate {
    last_emit: Option<Instant>,
    last_health: Option<MicArrayHealth>,
    last_aec_active: Option<bool>,
    last_polarity_inverted: Option<bool>,
    emitted_erle_in_burst: bool,
    window: Option<SpatialTurnWindow>,
    last_clips: [u64; 3],
}

impl SpatialLogGate {
    fn new() -> Self {
        Self {
            last_emit: None,
            last_health: None,
            last_aec_active: None,
            last_polarity_inverted: None,
            emitted_erle_in_burst: false,
            window: None,
            last_clips: [0; 3],
        }
    }

    #[cfg(test)]
    fn poll(
        &mut self,
        now: Instant,
        telem: &SpatialTelemetry,
        ext_speech: bool,
    ) -> Option<&'static str> {
        self.poll_with_window(now, telem, ext_speech)
            .map(|(reason, _)| reason)
    }

    fn poll_with_window(
        &mut self,
        now: Instant,
        telem: &SpatialTelemetry,
        ext_speech: bool,
    ) -> Option<(&'static str, SpatialTurnWindow)> {
        if let Some(win) = &mut self.window {
            win.observe(*telem);
        } else {
            let mut win = SpatialTurnWindow::from_telemetry(*telem);
            [win.start_cap_ch0_clip_samples, win.start_cap_ch1_clip_samples, win.start_post_clip_samples] =
                self.last_clips;
            self.window = Some(win);
        }
        let clips = [telem.cap_ch0_clip_samples, telem.cap_ch1_clip_samples, telem.post_clip_samples];
        if !telem.aec_active {
            self.emitted_erle_in_burst = false;
        }
        let has_finite_erle = telem.aec_erle_db.is_some_and(|v| v.is_finite());
        let active = telem.aec_active
            || ext_speech
            || telem.health != MicArrayHealth::DualSteered
            || clips != self.last_clips;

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

        let out = reason.map(|r| {
            self.last_emit = Some(now);
            if telem.aec_active && has_finite_erle {
                self.emitted_erle_in_burst = true;
            }
            self.last_clips = clips;
            let emitted_win = self.window.take().expect("observed a frame above");
            (r, emitted_win)
        });
        self.last_health = Some(telem.health);
        self.last_aec_active = Some(telem.aec_active);
        self.last_polarity_inverted = Some(telem.polarity_inverted);
        out
    }
}

#[inline]
fn round_dbfs_1(v: f32) -> f64 {
    (f64::from(sanitize_dbfs(v)) * 10.0).round() / 10.0
}

#[inline]
fn round_peak_3(v: f32) -> f64 {
    (f64::from(sanitize_peak(v)) * 1000.0).round() / 1000.0
}

#[inline]
fn round_imb_1(v: f32) -> f64 {
    let clamped = if v.is_finite() {
        v.clamp(0.0, 120.0)
    } else {
        0.0
    };
    (f64::from(clamped) * 10.0).round() / 10.0
}

fn log_spatial_telemetry_window(
    reason: &str,
    telem: &SpatialTelemetry,
    win: &SpatialTurnWindow,
) {
    let tdoa = (telem.tdoa_samples * 100.0).round() / 100.0;
    let coh = (telem.coherence * 1000.0).round() / 1000.0;
    let mvdr = (telem.mvdr_suppression_db * 100.0).round() / 100.0;
    let cdr = (telem.cdr_avg_gain * 1000.0).round() / 1000.0;
    let ch0_rms = round_dbfs_1(win.max_cap_ch0_rms_dbfs);
    let ch1_rms = round_dbfs_1(win.max_cap_ch1_rms_dbfs);
    let ch0_peak = round_peak_3(win.max_cap_ch0_peak);
    let ch1_peak = round_peak_3(win.max_cap_ch1_peak);
    let imb_db = round_imb_1(win.max_cap_imbalance_db);
    let out_rms = round_dbfs_1(win.max_out_rms_dbfs);
    let out_peak = round_peak_3(win.max_out_peak);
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
            rollbacks = telem.rollbacks,
            cap_ch0_rms_dbfs = ch0_rms,
            cap_ch1_rms_dbfs = ch1_rms,
            cap_ch0_peak = ch0_peak,
            cap_ch1_peak = ch1_peak,
            cap_imbalance_db = imb_db,
            out_rms_dbfs = out_rms,
            out_peak = out_peak,
            cap_ch0_clips = win.cap_ch0_clip_delta(),
            cap_ch1_clips = win.cap_ch1_clip_delta(),
            post_clips = win.post_clip_delta(),
            cap_ch0_clips_total = telem.cap_ch0_clip_samples,
            cap_ch1_clips_total = telem.cap_ch1_clip_samples,
            post_clips_total = telem.post_clip_samples;
            "spatial: reason={} health={} tdoa={:+.2} coh={:.3} mvdr={:.2} dB cdr={:.3} frozen={} aec={} aec_erle_db={:.2} dB pol_inv={} hops={} rollbacks={} cap_rms=[{:.1},{:.1}] dBFS cap_pk=[{:.3},{:.3}] imb={:.1} dB out={:.1} dBFS/{:.3} clips=[{},{},post:{}] total=[{},{},post:{}]",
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
            telem.rollbacks,
            ch0_rms,
            ch1_rms,
            ch0_peak,
            ch1_peak,
            imb_db,
            out_rms,
            out_peak,
            win.cap_ch0_clip_delta(),
            win.cap_ch1_clip_delta(),
            win.post_clip_delta(),
            telem.cap_ch0_clip_samples,
            telem.cap_ch1_clip_samples,
            telem.post_clip_samples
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
            rollbacks = telem.rollbacks,
            cap_ch0_rms_dbfs = ch0_rms,
            cap_ch1_rms_dbfs = ch1_rms,
            cap_ch0_peak = ch0_peak,
            cap_ch1_peak = ch1_peak,
            cap_imbalance_db = imb_db,
            out_rms_dbfs = out_rms,
            out_peak = out_peak,
            cap_ch0_clips = win.cap_ch0_clip_delta(),
            cap_ch1_clips = win.cap_ch1_clip_delta(),
            post_clips = win.post_clip_delta(),
            cap_ch0_clips_total = telem.cap_ch0_clip_samples,
            cap_ch1_clips_total = telem.cap_ch1_clip_samples,
            post_clips_total = telem.post_clip_samples;
            "spatial: reason={} health={} tdoa={:+.2} coh={:.3} mvdr={:.2} dB cdr={:.3} frozen={} aec={} aec_erle_db=none pol_inv={} hops={} rollbacks={} cap_rms=[{:.1},{:.1}] dBFS cap_pk=[{:.3},{:.3}] imb={:.1} dB out={:.1} dBFS/{:.3} clips=[{},{},post:{}] total=[{},{},post:{}]",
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
            telem.rollbacks,
            ch0_rms,
            ch1_rms,
            ch0_peak,
            ch1_peak,
            imb_db,
            out_rms,
            out_peak,
            win.cap_ch0_clip_delta(),
            win.cap_ch1_clip_delta(),
            win.post_clip_delta(),
            telem.cap_ch0_clip_samples,
            telem.cap_ch1_clip_samples,
            telem.post_clip_samples
        );
    }
}

struct SpatialCaptureState {
    latest: Option<SpatialTelemetry>,
    turn_window: Option<SpatialTurnWindow>,
    pending_start_rollbacks: Option<u64>,
    pending_start_clips: Option<(u64, u64, u64)>,
}

impl Default for SpatialCaptureState {
    fn default() -> Self {
        Self {
            latest: None,
            turn_window: None,
            pending_start_rollbacks: Some(0),
            pending_start_clips: Some((0, 0, 0)),
        }
    }
}

/// Incremented only on a non-silent render sent to AEC. Capture keeps the
/// same reference through reverb. A new listener cannot inherit that tail.
#[derive(Debug, Default)]
pub(crate) struct EchoMeter {
    rendered: AtomicU32,
    active: AtomicU32,
    // Render sequence and its last finite reading travel together.
    measured: AtomicU64,
}

impl EchoMeter {
    pub(crate) fn render(&self) {
        self.rendered.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn observe(&self, active: bool, db: Option<f32>) {
        if active {
            let rendered = self.rendered.load(Ordering::Acquire);
            self.active.store(rendered, Ordering::Release);
            if let Some(db) = db.filter(|x| x.is_finite()) {
                let packed = (u64::from(rendered) << 32) | u64::from(db.to_bits());
                self.measured.store(packed, Ordering::Release);
            }
        }
    }

    pub(crate) fn window(self: &Arc<Self>) -> EchoWindow {
        EchoWindow {
            source: self.clone(),
            start: self.rendered.load(Ordering::Acquire),
            frozen: None,
        }
    }
}

/// Only the final render period can contribute a delayed first estimate.
/// A new render changes the tag even when it has exactly the same amplitude.
pub struct EchoTail {
    source: Arc<EchoMeter>,
    reference: u32,
}

impl EchoTail {
    pub fn measurement(&self) -> Option<f32> {
        let sample = self.source.measured.load(Ordering::Acquire);
        ((sample >> 32) as u32 == self.reference).then(|| f32::from_bits(sample as u32))
    }
}

/// An independent observation of one playout interval. No capture or mixer
/// lock, audio samples, timestamps, or process-global "latest" fallback.
#[derive(Debug)]
pub struct EchoWindow {
    source: Arc<EchoMeter>,
    start: u32,
    frozen: Option<(bool, Option<f32>)>,
}

impl EchoWindow {
    /// Start a fresh owner after a drain or interruption. A sealed handle
    /// can never reopen while its provider is shutting down.
    pub fn reset(&mut self) {
        self.start = self.source.rendered.load(Ordering::Acquire);
        if self.frozen.is_some() {
            self.frozen = Some((false, None));
        }
    }

    pub fn tail(&self) -> Option<EchoTail> {
        let reference = self.source.rendered.load(Ordering::Acquire);
        (self.frozen.is_none() && reference != 0 && reference != self.start).then(|| EchoTail {
            source: self.source.clone(),
            reference,
        })
    }

    pub fn seal(&mut self) {
        self.frozen = Some(self.read());
    }

    /// Only render periods after the boundary belong to this window. A
    /// finite value can arrive in a later capture of the same reference.
    pub fn read(&self) -> (bool, Option<f32>) {
        if let Some(frozen) = self.frozen {
            return frozen;
        }
        let newer = |id: u32| id.wrapping_sub(self.start) as i32 > 0;
        let sample = self.source.measured.load(Ordering::Acquire);
        let db = newer((sample >> 32) as u32).then(|| f32::from_bits(sample as u32));
        let active = db.is_some() || newer(self.source.active.load(Ordering::Acquire));
        (active, db)
    }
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
    latest_aec_erle_packed: AtomicU64,
    /// True once WebRTC AEC3 has permanently converged on broadband playback (`>= 1.35 s`).
    aec_converged: AtomicBool,
    pub(crate) echo: Arc<EchoMeter>,
    /// File backend in non-real-time mode: wait (up to 1 s) for room instead of dropping.
    patient: bool,
}

impl CaptureShared {
    #[cfg(test)]
    pub fn new(patient: bool) -> Self {
        Self::with_echo(patient, Arc::default())
    }

    pub(crate) fn with_echo(patient: bool, echo: Arc<EchoMeter>) -> Self {
        Self {
            subscribers: Mutex::new(Vec::new()),
            wake_subscribers: Mutex::new(Vec::new()),
            wake_speech_active: Arc::new(AtomicBool::new(false)),
            spatial_state: Mutex::new(SpatialCaptureState::default()),
            latest_aec_erle_packed: AtomicU64::new(u64::from(f32::NAN.to_bits())),
            aec_converged: AtomicBool::new(false),
            echo,
            patient,
        }
    }

    fn observe_echo(&self, active: bool, erle_db: Option<f32>) {
        let finite = erle_db.filter(|db| db.is_finite());
        self.echo.observe(active, finite);
        // Single capture writer. Preserve the instantaneous stats API,
        // which must clear on idle even while a turn retains its estimate.
        let mut seq = (self.latest_aec_erle_packed.load(Ordering::Relaxed) >> 32) as u32;
        if finite.is_some() {
            seq = seq.wrapping_add(1).max(1);
        }
        let live = (u64::from(seq) << 32) | u64::from(finite.unwrap_or(f32::NAN).to_bits());
        self.latest_aec_erle_packed.store(live, Ordering::Release);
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

    fn set_aec_converged(&self, converged: bool) {
        self.aec_converged.store(converged, Ordering::Release);
    }

    pub fn is_aec_converged(&self) -> bool {
        self.aec_converged.load(Ordering::Acquire)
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
                if let Some((c0, c1, post)) = st.pending_start_clips.take() {
                    w.start_cap_ch0_clip_samples = c0;
                    w.start_cap_ch1_clip_samples = c1;
                    w.start_post_clip_samples = post;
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
        st.pending_start_clips = Some(st.latest.map_or((0, 0, 0), |t| {
            (
                t.cap_ch0_clip_samples,
                t.cap_ch1_clip_samples,
                t.post_clip_samples,
            )
        }));
    }

    pub fn take_spatial_turn_window(&self) -> Option<SpatialTurnWindow> {
        let mut st = lock(&self.spatial_state);
        let out = st.turn_window.take();
        st.pending_start_rollbacks = st.latest.map(|t| t.rollbacks);
        st.pending_start_clips = Some(st.latest.map_or((0, 0, 0), |t| {
            (
                t.cap_ch0_clip_samples,
                t.cap_ch1_clip_samples,
                t.post_clip_samples,
            )
        }));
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

    fn replace(&mut self, frame: &mut [i16]) -> bool {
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
            return false;
        }
        for x in frame.iter_mut() {
            *x = self.pending.pop_front().unwrap_or(0);
        }
        if self.pending.is_empty() {
            log::info!("capture: injection over, the microphone again");
        }
        true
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

/// Bit-packed queue tracking raw per-channel rail clipping (`>= 32_760`) and raw sample peaks
/// aligned with `FRAME_SAMPLES * ratio` raw input frames per 20 ms 16 kHz output frame.
struct RawClipQueue {
    bits: std::collections::VecDeque<u8>,
    peaks: std::collections::VecDeque<(u16, u16)>,
    max_backlog: usize,
}

impl RawClipQueue {
    fn new(raw_per_frame: usize) -> Self {
        let max_backlog = raw_per_frame.max(FRAME_SAMPLES) * 16;
        Self {
            bits: std::collections::VecDeque::with_capacity(max_backlog),
            peaks: std::collections::VecDeque::with_capacity(max_backlog),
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
            let drop_n = total - self.max_backlog;
            self.bits.drain(..drop_n);
            self.peaks.drain(..drop_n);
        }
        for f in interleaved[skip * channels..].chunks_exact(channels) {
            let a0 = f[0].unsigned_abs();
            let a1 = f[1].unsigned_abs();
            let b0 = u8::from(a0 >= RAIL_CLIP_THRESHOLD);
            let b1 = u8::from(a1 >= RAIL_CLIP_THRESHOLD);
            self.bits.push_back(b0 | (b1 << 1));
            self.peaks.push_back((a0, a1));
        }
    }

    #[cfg(test)]
    fn take_counts(&mut self, max_frames: usize) -> (usize, usize, usize) {
        let (c0, c1, take, _, _) = self.take_counts_and_peaks(max_frames);
        (c0, c1, take)
    }

    fn take_counts_and_peaks(&mut self, max_frames: usize) -> (usize, usize, usize, u16, u16) {
        let take = self.bits.len().min(max_frames);
        let mut c0 = 0usize;
        let mut c1 = 0usize;
        let mut p0 = 0u16;
        let mut p1 = 0u16;
        for (b, (a0, a1)) in self.bits.drain(..take).zip(self.peaks.drain(..take)) {
            c0 += usize::from(b & 1);
            c1 += usize::from((b >> 1) & 1);
            if a0 > p0 {
                p0 = a0;
            }
            if a1 > p1 {
                p1 = a1;
            }
        }
        (c0, c1, take, p0, p1)
    }
}

#[derive(Debug, Clone, Copy)]
struct ChannelMeasure {
    rms_dbfs: f32,
    peak_u16: u16,
    peak_norm: f32,
    clips: usize,
}

/// Computes DC-stripped AC RMS (dBFS), raw sample peak, and rail-clip count in one pass.
#[inline]
fn measure_channel_ac(samples: &[i16]) -> ChannelMeasure {
    if samples.is_empty() {
        return ChannelMeasure {
            rms_dbfs: -120.0,
            peak_u16: 0,
            peak_norm: 0.0,
            clips: 0,
        };
    }
    let mut sum = 0.0f64;
    let mut sum_sq = 0.0f64;
    let mut peak = 0u16;
    let mut clips = 0usize;
    for &s in samples {
        let a = s.unsigned_abs();
        if a >= RAIL_CLIP_THRESHOLD {
            clips += 1;
        }
        if a > peak {
            peak = a;
        }
        let f = s as f64 / 32768.0;
        sum += f;
        sum_sq += f * f;
    }
    let n = samples.len() as f64;
    let mean = sum / n;
    let ac_ms = (sum_sq / n - mean * mean).max(0.0);
    ChannelMeasure {
        rms_dbfs: dbfs_from_ms(ac_ms),
        peak_u16: peak,
        peak_norm: (peak as f32 / 32768.0).min(1.0),
        clips,
    }
}

#[inline]
fn count_rail_clips(samples: &[i16]) -> u64 {
    let mut clips = 0u64;
    for &s in samples {
        if s.unsigned_abs() >= RAIL_CLIP_THRESHOLD {
            clips += 1;
        }
    }
    clips
}

struct PreparedFrame {
    pre_agc_samples: Option<Arc<[i16]>>,
    pre_agc_level: Level,
    post_level: Level,
    post_clips: u64,
}

/// Runs optional WebRTC AGC2 in-place and returns pre/post levels and unified post-processing
/// rail-clipping count (`max(pre_agc_clips, post_agc_clips)` so neither spatial WOLA clipping
/// attenuated by AGC2's limiter nor AGC2 overdrive clipping can be hidden or double-counted).
fn prepare_output_frame(
    samples: &mut [i16],
    agc: &mut Option<Agc>,
) -> Result<PreparedFrame, crate::Error> {
    let pre_clips = count_rail_clips(samples);
    let (pre_agc_samples, pre_agc_level) = if agc.is_some() {
        let pre: Arc<[i16]> = Arc::from(&*samples);
        let lvl = Level::of(&pre);
        (Some(pre), lvl)
    } else {
        (None, Level::default())
    };
    let post_clips = if let Some(agc_proc) = agc.as_mut() {
        agc_proc.process(samples)?;
        pre_clips.max(count_rail_clips(samples))
    } else {
        pre_clips
    };
    let post_level = Level::of(samples);
    Ok(PreparedFrame {
        pre_agc_samples,
        pre_agc_level,
        post_level,
        post_clips,
    })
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
    let mut linear_right = false;
    let mut cap_ch0_clip_total = 0u64;
    let mut cap_ch1_clip_total = 0u64;
    let mut post_clip_total = 0u64;

    let mut fan_out_prepared = |samples: &[i16],
                                prep: PreparedFrame,
                                over_playback: Option<crate::OverPlayback>,
                                coherence: f32,
                                tdoa_samples: f32,
                                mvdr_suppression_db: f32| {
        let level = prep.post_level;
        if let Some(r) = recorder {
            r.tap(samples);
        }
        let samples_arc: Arc<[i16]> = Arc::from(samples);
        let frame = CaptureFrame {
            samples: Arc::clone(&samples_arc),
            index,
            level,
        };
        let (pre_agc_samples, pre_agc_level) = match prep.pre_agc_samples {
            Some(pre) => (pre, prep.pre_agc_level),
            None => (samples_arc, level),
        };
        let wake_frame = WakeCaptureFrame {
            pre_agc_samples,
            pre_agc_level,
            over_playback,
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

                // Measure true pre-AEC3 per-channel capture AC RMS, peaks, and rail clipping
                // before AEC3 mutates `frame_l`/`frame_r` in place.
                let cap0 = measure_channel_ac(&frame_l);
                let cap1 = measure_channel_ac(&frame_r);
                let (cap0_peak, cap1_peak, cap0_clips, cap1_clips, raw_note) = if dec_l.is_some() {
                    let (raw_c0, raw_c1, raw_take, raw_p0, raw_p1) =
                        raw_clips.take_counts_and_peaks(raw_per_frame);
                    let p0 = (raw_p0.max(cap0.peak_u16) as f32 / 32768.0).min(1.0);
                    let p1 = (raw_p1.max(cap1.peak_u16) as f32 / 32768.0).min(1.0);
                    (
                        p0,
                        p1,
                        raw_c0.max(cap0.clips),
                        raw_c1.max(cap1.clips),
                        (raw_take > 0).then_some((raw_c0, raw_c1, raw_take)),
                    )
                } else {
                    (cap0.peak_norm, cap1.peak_norm, cap0.clips, cap1.clips, None)
                };
                cap_ch0_clip_total = cap_ch0_clip_total.saturating_add(cap0_clips as u64);
                cap_ch1_clip_total = cap_ch1_clip_total.saturating_add(cap1_clips as u64);

                // 2. Per-mic 16 kHz playback-gated AEC3 sharing one AecRefBus (0% CPU when idle).
                let mut over_playback = None;
                let (aec_active, aec_erle_db, aec_conv) = if let Some((aec_l, aec_r_opt, bus)) = cfg.aec.as_mut() {
                    if let Some(aec_r) = aec_r_opt.as_mut() {
                        let active = Aec3::process_stereo_if_active(aec_l, aec_r, &mut frame_l, &mut frame_r, bus)?;
                        over_playback = Aec3::stereo_over_playback(aec_l, aec_r, bf.health(), &mut linear_right);
                        let erle = active.then(|| Aec3::combine_erle_db(aec_l.erle_db(), aec_r.erle_db())).flatten();
                        stats.record_aec_shadow(crate::stats::AecShadowStats::combine(aec_l.shadow_stats(), aec_r.shadow_stats()));
                        (active, erle, aec_l.is_converged() && aec_r.is_converged())
                    } else {
                        let active = aec_l.process_if_active(&mut frame_l, bus)?;
                        over_playback = aec_l.over_playback();
                        stats.record_aec_shadow(aec_l.shadow_stats());
                        (active, if active { aec_l.erle_db() } else { None }, aec_l.is_converged())
                    }
                } else { (false, None, false) };
                shared.set_aec_converged(aec_conv);
                shared.observe_echo(aec_active, aec_erle_db);

                // 3. Unified 16 kHz STFT spatial front-end (GCC-PHAT + VAD-frozen MVDR + CDR).
                if let Some((c0, c1, take)) = raw_note {
                    bf.note_raw_clip_counts(c0, c1, take);
                }
                let ext_speech = shared.wake_speech_active.load(Ordering::Acquire);
                bf.set_external_speech_active(ext_speech);
                bf.set_playback_active(aec_active);
                bf.process_stereo_16k_into(&frame_l, &frame_r, &mut out_frame);
                if inject.as_mut().is_some_and(|i| i.replace(&mut out_frame)) {
                    over_playback = None;
                }

                // 4. Optional WebRTC AGC2 runs before recording spatial telemetry so post-AGC2
                //    clipping and output levels are visible in `spatial_telemetry` & turn windows,
                //    while `record_spatial` still completes strictly before subscriber fan-out.
                let prep = prepare_output_frame(&mut out_frame, &mut cfg.agc)?;
                post_clip_total = post_clip_total.saturating_add(prep.post_clips);

                let mut telem = bf.telemetry();
                telem.aec_erle_db = aec_erle_db;
                telem.cap_ch0_rms_dbfs = cap0.rms_dbfs;
                telem.cap_ch1_rms_dbfs = cap1.rms_dbfs;
                telem.cap_ch0_peak = cap0_peak;
                telem.cap_ch1_peak = cap1_peak;
                telem.out_rms_dbfs = prep.post_level.rms_dbfs;
                telem.out_peak = prep.post_level.peak;
                telem.cap_ch0_clip_samples = cap_ch0_clip_total;
                telem.cap_ch1_clip_samples = cap_ch1_clip_total;
                telem.post_clip_samples = post_clip_total;
                shared.record_spatial(telem);
                if let Some((reason, win)) =
                    spatial_log.poll_with_window(Instant::now(), &telem, ext_speech)
                {
                    log_spatial_telemetry_window(reason, &telem, &win);
                }
                fan_out_prepared(&out_frame, prep, over_playback, telem.coherence, telem.tdoa_samples, telem.mvdr_suppression_db);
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
                let mut over_playback = None;
                let (aec_active, aec_erle_db, aec_conv) = if let Some((aec_l, _, bus)) = cfg.aec.as_mut() {
                    let active = aec_l.process_if_active(&mut samples, bus)?;
                    over_playback = aec_l.over_playback();
                    stats.record_aec_shadow(aec_l.shadow_stats());
                    (active, if active { aec_l.erle_db() } else { None }, aec_l.is_converged())
                } else { (false, None, false) };
                shared.set_aec_converged(aec_conv);
                shared.observe_echo(aec_active, aec_erle_db);
                if let Some(dc) = mono_dc.as_mut() {
                    for s in &mut samples {
                        let y = dc.step(*s as f32 / 32768.0);
                        *s = (y * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
                    }
                }
                let prep = prepare_output_frame(&mut samples, &mut cfg.agc)?;
                fan_out_prepared(&samples, prep, over_playback, 1.0, 0.0, 0.0);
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
        let frame = CaptureFrame {
            samples: vec![0i16; FRAME_SAMPLES].into(),
            index: 0,
            level: Level::default(),
        };
        let wf = WakeCaptureFrame {
            coherence: 0.9,
            tdoa_samples: 2.75,
            mvdr_suppression_db: 11.4,
            speech_gate: Some(shared.wake_speech_active_flag()),
            ..frame.into()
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
            ..SpatialTelemetry::default()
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
            ..SpatialTelemetry::default()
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
            ..SpatialTelemetry::default()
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
        let init_peaks_cap = q.peaks.capacity();
        assert!(init_cap >= 15_360, "init_cap={init_cap}");
        assert!(init_peaks_cap >= 15_360, "init_peaks_cap={init_peaks_cap}");

        let mut period_200ms = vec![100i16; 9_600 * 2];
        period_200ms[9_599 * 2] = 32_767;
        period_200ms[9_599 * 2 + 1] = -24_000;
        q.push_interleaved(&period_200ms, 2);
        assert_eq!(q.bits.capacity(), init_cap, "reallocated on first 200 ms period");
        assert_eq!(
            q.peaks.capacity(),
            init_peaks_cap,
            "peaks reallocated on first 200 ms period"
        );

        // Second 200 ms period exceeds 15,360 total; bounded drain before push prevents growth.
        q.push_interleaved(&period_200ms, 2);
        assert_eq!(q.bits.capacity(), init_cap, "reallocated on second 200 ms period");
        assert_eq!(
            q.peaks.capacity(),
            init_peaks_cap,
            "peaks reallocated on second 200 ms period"
        );
        assert!(q.bits.len() <= 15_360);
        assert_eq!(q.peaks.len(), q.bits.len());

        // Extreme burst (> max_backlog) also never reallocates and preserves peaks.
        let burst = vec![-32_768i16; 20_000 * 2];
        q.push_interleaved(&burst, 2);
        assert_eq!(q.bits.capacity(), init_cap, "reallocated on oversized burst");
        assert_eq!(
            q.peaks.capacity(),
            init_peaks_cap,
            "peaks reallocated on oversized burst"
        );
        assert_eq!(q.bits.len(), 15_360);
        assert_eq!(q.peaks.len(), 15_360);
        let (c0, c1, take, p0, p1) = q.take_counts_and_peaks(960);
        assert_eq!((c0, c1, take, p0, p1), (960, 960, 960, 32_768, 32_768));
    }

    #[test]
    fn echo_windows_keep_short_bursts_distinct_from_idle_and_unconverged_frames() {
        let capture = CaptureShared::new(false);
        capture.echo.render();
        capture.observe_echo(true, Some(10.0));
        let mut first = capture.echo.window();
        assert_eq!(first.read(), (false, None));
        capture.echo.render();
        capture.observe_echo(true, Some(11.97));
        let mut second = capture.echo.window();
        capture.observe_echo(false, None);
        assert_eq!(capture.latest_aec_erle_db(), None);
        assert_eq!(first.read(), (true, Some(11.97)));
        assert_eq!(second.read(), (false, None));
        // AEC is active for 450 ms after the final real render.
        capture.observe_echo(true, Some(12.5));
        assert_eq!(first.read(), (true, Some(12.5)));
        assert_eq!(second.read(), (false, None));
        first.seal();
        capture.echo.render();
        capture.observe_echo(true, Some(f32::NAN));
        assert_eq!(second.read(), (true, None));
        capture.observe_echo(true, Some(11.97));
        capture.observe_echo(true, None);
        assert_eq!(second.read(), (true, Some(11.97)));
        assert_eq!(first.read(), (true, Some(12.5)));
        first.reset();
        second.reset();
        capture.echo.render();
        capture.observe_echo(true, Some(11.97));
        assert_eq!(second.read(), (true, Some(11.97)));
        assert_eq!(first.read(), (false, None));
    }

    // The null backend paces both real threads but discards the physical output.
    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn echo_windows_share_the_actual_mixer_and_ignore_reverb_without_new_playback() {
        for (channels, pick) in [(1, ChannelPick::Left), (2, ChannelPick::Beamform)] {
            let cfg = crate::AudioConfig {
                backend: crate::Backend::Null,
                capture_channels: channels,
                capture_channel: pick,
                aec: true,
                volume: 1.0,
                realtime: false,
                ..Default::default()
            };
            let audio = crate::Audio::start(&cfg, Box::new(|_| {})).unwrap();
            let player = audio.player();
            let frames = audio.subscribe(16);
            let first = player.echo_window();
            assert_eq!(first.read(), (false, None));
            let samples = (0..16_000)
                .map(|i| (i % 32 * 200 - 3100) as i16)
                .collect::<Vec<_>>();
            let id = player.play(&crate::Clip::from_pcm(&samples, 48_000).unwrap());
            let deadline = Instant::now() + Duration::from_secs(4);
            while player.is_active(id) && Instant::now() < deadline {
                let _ = frames.recv_timeout(Duration::from_millis(30));
            }
            assert!(!player.is_active(id));
            assert!(
                first.read().0,
                "missing echo activity on {channels} channels"
            );
            let later = audio.player().echo_window();
            for _ in 0..6 {
                frames.recv_timeout(Duration::from_secs(1)).unwrap();
            }
            assert_eq!(later.read(), (false, None), "reverb moved to a quiet turn");
            audio.stop();
        }
    }

    #[test]
    fn capture_shared_latest_aec_erle_filters_non_finite_and_clears_on_idle() {
        let shared = CaptureShared::new(false);
        assert_eq!(shared.latest_aec_erle_db(), None);

        shared.observe_echo(true, Some(f32::NAN));
        assert_eq!(shared.latest_aec_erle_db(), None);

        shared.observe_echo(true, Some(f32::INFINITY));
        assert_eq!(shared.latest_aec_erle_db(), None);

        shared.observe_echo(true, Some(15.25));
        assert_eq!(shared.latest_aec_erle_db(), Some(15.25));
        let (seq1, val1) = shared.latest_aec_erle_db_with_seq();
        assert_eq!(val1, Some(15.25));
        assert!(seq1 >= 1);

        shared.observe_echo(false, None);
        assert_eq!(shared.latest_aec_erle_db(), None);
        let (seq2, val2) = shared.latest_aec_erle_db_with_seq();
        assert_eq!(seq2, seq1);
        assert_eq!(val2, None);

        shared.observe_echo(true, Some(16.0));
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
        log_spatial_telemetry_window("aec_erle_ready", &active, &SpatialTurnWindow::from_telemetry(active));
        log_spatial_telemetry_window("idle_heartbeat", &idle, &SpatialTurnWindow::from_telemetry(idle));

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
        for key in [
            "cap_ch0_rms_dbfs",
            "cap_ch1_rms_dbfs",
            "cap_ch0_peak",
            "cap_ch1_peak",
            "cap_imbalance_db",
            "out_rms_dbfs",
            "out_peak",
            "cap_ch0_clips",
            "cap_ch1_clips",
            "post_clips",
            "cap_ch0_clips_total",
            "cap_ch1_clips_total",
            "post_clips_total",
        ] {
            assert!(
                entries[0].kvs.iter().any(|(k, _)| k == key)
                    && entries[1].kvs.iter().any(|(k, _)| k == key),
                "spatial_telemetry log must carry structured acoustic key `{key}`"
            );
        }
    }

    #[test]
    fn spatial_log_gate_rolls_over_peaks_and_clip_deltas_across_heartbeats() {
        let mut gate = SpatialLogGate::new();
        let t0 = Instant::now();
        let quiet = SpatialTelemetry {
            cap_ch0_rms_dbfs: -58.0,
            cap_ch1_rms_dbfs: -58.5,
            cap_ch0_peak: 0.01,
            cap_ch1_peak: 0.01,
            out_rms_dbfs: -60.0,
            out_peak: 0.008,
            ..SpatialTelemetry::default()
        };

        let (r0, w0) = gate
            .poll_with_window(t0, &quiet, false)
            .expect("first idle heartbeat");
        assert_eq!(r0, "idle_heartbeat");
        assert_eq!(w0.cap_ch0_clip_delta(), 0);
        assert_eq!(w0.cap_ch1_clip_delta(), 0);
        assert_eq!(w0.post_clip_delta(), 0);
        assert_eq!(w0.max_cap_imbalance_db, 0.0);

        // Transient burst at t0 + 1 s clips ch0 & post-processing with 14 dB imbalance, then
        // settles back to quiet before the 5 s active heartbeat fires.
        let burst = SpatialTelemetry {
            cap_ch0_rms_dbfs: -10.0,
            cap_ch1_rms_dbfs: -24.0,
            cap_ch0_peak: 1.0,
            cap_ch1_peak: 0.25,
            out_rms_dbfs: -6.0,
            out_peak: 1.0,
            cap_ch0_clip_samples: 42,
            cap_ch1_clip_samples: 0,
            post_clip_samples: 19,
            ..quiet
        };
        assert!(gate.poll_with_window(t0 + Duration::from_secs(1), &burst, false).is_none());

        let settled = SpatialTelemetry {
            cap_ch0_clip_samples: 42,
            cap_ch1_clip_samples: 0,
            post_clip_samples: 19,
            ..quiet
        };
        assert!(gate.poll_with_window(t0 + Duration::from_secs(4), &settled, false).is_none());
        let (r1, w1) = gate
            .poll_with_window(t0 + Duration::from_secs(5), &settled, false)
            .expect("clipping in window must accelerate cadence to bounded 5 s active_heartbeat");
        assert_eq!(r1, "active_heartbeat");
        assert_eq!(w1.cap_ch0_clip_delta(), 42);
        assert_eq!(w1.cap_ch1_clip_delta(), 0);
        assert_eq!(w1.post_clip_delta(), 19);
        assert!((w1.max_cap_ch0_peak - 1.0).abs() < 1e-6);
        assert!((w1.max_out_peak - 1.0).abs() < 1e-6);
        assert!((w1.max_cap_imbalance_db - 14.0).abs() < 1e-4);

        // After clean rollover, no new clips -> returns to quiet 60 s idle_heartbeat cadence and
        // reports zero deltas and quiet peaks (never leaking prior burst's peak or clip delta).
        assert!(gate.poll_with_window(t0 + Duration::from_secs(10), &settled, false).is_none());
        assert!(gate.poll_with_window(t0 + Duration::from_secs(64), &settled, false).is_none());
        let (r2, w2) = gate
            .poll_with_window(t0 + Duration::from_secs(65), &settled, false)
            .expect("quiet post-rollover window must resume 60 s idle_heartbeat");
        assert_eq!(r2, "idle_heartbeat");
        assert_eq!(w2.cap_ch0_clip_delta(), 0);
        assert_eq!(w2.cap_ch1_clip_delta(), 0);
        assert_eq!(w2.post_clip_delta(), 0);
        assert!(w2.max_cap_ch0_peak < 0.02);
        assert!(w2.max_out_peak < 0.02);
        assert_eq!(w2.max_cap_imbalance_db, 0.0);
    }

    struct VecCapture {
        samples: Vec<i16>,
        pos: usize,
        channels: usize,
        period: usize,
        rate: u32,
        stop: Arc<AtomicBool>,
    }

    impl Capture for VecCapture {
        fn channels(&self) -> usize {
            self.channels
        }
        fn period_frames(&self) -> usize {
            self.period
        }
        fn sample_rate(&self) -> u32 {
            self.rate
        }
        fn read(&mut self, buf: &mut [i16]) -> std::io::Result<()> {
            let n = buf.len().min(self.samples.len().saturating_sub(self.pos));
            buf[..n].copy_from_slice(&self.samples[self.pos..self.pos + n]);
            buf[n..].fill(0);
            self.pos += n;
            if self.pos >= self.samples.len() {
                self.stop.store(true, Ordering::Release);
            }
            Ok(())
        }
        fn xruns(&self) -> crate::backend::Xruns {
            crate::backend::Xruns::default()
        }
    }

    fn run_production_capture_loop(
        interleaved: Vec<i16>,
        rate: u32,
        period_frames: usize,
        aec: Option<(Aec3, Option<Aec3>, Arc<AecRefBus>)>,
        agc: Option<Agc>,
    ) -> (SpatialTelemetry, SpatialTurnWindow, Vec<WakeCaptureFrame>) {
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(CaptureShared::new(false));
        let rx = shared.subscribe_wake(256);
        let stats = Arc::new(StatsShared::new());
        let events: EventSink = Arc::new(|_| {});
        let mut be = VecCapture {
            samples: interleaved,
            pos: 0,
            channels: 2,
            period: period_frames,
            rate,
            stop: Arc::clone(&stop),
        };
        let mut cfg = CapThreadCfg {
            pick: ChannelPick::Beamform,
            agc,
            aec,
            ultrasonic: None,
            realtime_prio: false,
        };
        capture_loop(&mut be, &shared, &mut cfg, None, &stats, &stop, &events)
            .expect("capture_loop must succeed on deterministic synthetic buffer");
        let frames: Vec<WakeCaptureFrame> = rx.try_iter().collect();
        let latest = shared
            .latest_spatial()
            .expect("stereo Beamform must record spatial telemetry");
        let win = shared
            .take_spatial_turn_window()
            .expect("stereo Beamform must record spatial turn window");
        (latest, win, frames)
    }

    #[test]
    fn capture_loop_production_path_covers_quiet_48k_nyquist_clip_dual_clip_imbalance_and_noise() {
        use std::f32::consts::PI;

        // 1. Quiet 48 kHz stereo room: zero clips, low RMS/peaks, zero imbalance.
        let quiet48 = vec![0i16; 960 * 2 * 15];
        let (ql, qw, qframes) = run_production_capture_loop(quiet48, 48_000, 960, None, None);
        assert_eq!(qframes.len(), 15);
        assert_eq!(ql.health, MicArrayHealth::DualSteered);
        assert_eq!(qw.cap_ch0_clip_delta(), 0);
        assert_eq!(qw.cap_ch1_clip_delta(), 0);
        assert_eq!(qw.post_clip_delta(), 0);
        assert_eq!(qw.max_cap_ch0_rms_dbfs, -120.0);
        assert_eq!(qw.max_cap_ch1_rms_dbfs, -120.0);
        assert_eq!(qw.max_cap_imbalance_db, 0.0);

        // 2. 48 kHz Nyquist alternating rail fault on DMIC1 + clean 700 Hz speech on DMIC2:
        //    must capture raw 48 kHz clips & peak >= 0.999 AND failover to RightFallback despite
        //    63-tap Kaiser FIR attenuation!
        let mut nyq48 = Vec::with_capacity(960 * 2 * 40);
        for n in 0..(960 * 40) {
            let s0 = if n % 2 == 0 { 32_767i16 } else { -32_768i16 };
            let s1 = ((2.0 * PI * 700.0 * n as f32 / 48_000.0).sin() * 8_000.0) as i16;
            nyq48.push(s0);
            nyq48.push(s1);
        }
        let (nl, nw, _) = run_production_capture_loop(nyq48, 48_000, 960, None, None);
        assert_eq!(nl.health, MicArrayHealth::RightFallback);
        assert!(nw.failover_any);
        assert!(nw.cap_ch0_clip_delta() >= 960 * 35, "ch0 raw 48k clips={}", nw.cap_ch0_clip_delta());
        assert_eq!(nw.cap_ch1_clip_delta(), 0);
        assert!(nw.max_cap_ch0_peak >= 0.999);
        assert!(nw.max_cap_ch1_peak < 0.35);

        // 3. 16 kHz dual-channel overload clipping (starting on frame 0!):
        //    frame-0 turn-window baseline ensures delta == total (no lost frame-0 clips).
        let mut clip16 = Vec::with_capacity(320 * 2 * 10);
        for n in 0..(320 * 10) {
            let v = (2.0 * (2.0 * PI * 600.0 * n as f32 / 16_000.0).sin() * 32_768.0)
                .round()
                .clamp(-32768.0, 32767.0) as i16;
            clip16.push(v);
            clip16.push(v);
        }
        let (cl, cw, _) = run_production_capture_loop(clip16, 16_000, 320, None, None);
        assert_eq!(cl.health, MicArrayHealth::DualSteered);
        assert_eq!(cw.cap_ch0_clip_delta(), cl.cap_ch0_clip_samples);
        assert_eq!(cw.cap_ch1_clip_delta(), cl.cap_ch1_clip_samples);
        assert!(cw.cap_ch0_clip_delta() > 500 && cw.cap_ch1_clip_delta() > 500);
        assert!(cw.max_cap_ch0_peak >= 0.999 && cw.max_cap_ch1_peak >= 0.999);

        // 4. 16 kHz 15 dB mic imbalance (healthy DualSteered, zero clipping):
        let mut imb16 = Vec::with_capacity(320 * 2 * 15);
        let atten = 10.0f32.powf(-15.0 / 20.0);
        for n in 0..(320 * 15) {
            let s = (2.0 * PI * 800.0 * n as f32 / 16_000.0).sin() * 9_000.0;
            imb16.push(s.round() as i16);
            imb16.push((s * atten).round() as i16);
        }
        let (il, iw, _) = run_production_capture_loop(imb16, 16_000, 320, None, None);
        assert_eq!(il.health, MicArrayHealth::DualSteered);
        assert!((14.0..=16.0).contains(&iw.max_cap_imbalance_db), "imb={}", iw.max_cap_imbalance_db);
        assert_eq!(iw.cap_ch0_clip_delta(), 0);
        assert_eq!(iw.cap_ch1_clip_delta(), 0);
        assert_eq!(iw.post_clip_delta(), 0);
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn capture_loop_preserves_pre_aec3_clipping_and_tracks_post_agc2_levels() {
        use crate::apm::Decimator48To16;
        use crate::virtual_room::{VirtualSpatialKitchen, db_to_linear, synth_speech_band_16k};

        let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
        let n = FRAME_SAMPLES * 30;
        let far_16k = synth_speech_band_16k(n, 0xAEC3_0001, 0.70);
        let mut far_48k = Vec::with_capacity(n * 3 * 2);
        for &s in &far_16k {
            for _ in 0..3 {
                far_48k.push(s);
                far_48k.push(s);
            }
        }
        let (echo_l, echo_r) = kitchen.render_asymmetric_speaker_echo(&far_16k, 250, 0xAEC3_0002);
        let near_16k = synth_speech_band_16k(n, 0xAEC3_0003, 0.35);

        // 1. Unclipped playback + near-talk negative control through real WebRTC AEC3 + AGC2.
        let bus = Arc::new(AecRefBus::new(48_000));
        let mut dec = Decimator48To16::new(48_000);
        bus.push_playback(&far_48k[..FRAME_SAMPLES * 3 * 2], 2, true, Some(1920), &mut dec);
        let mut clean_interleaved = Vec::with_capacity(n * 2);
        for i in 0..n {
            let nl = near_16k[i] as f32 / 32_768.0 * 0.4;
            let l = ((echo_l[i] * 0.4 + nl) * 32_768.0)
                .round()
                .clamp(-32768.0, 32767.0) as i16;
            let r = ((echo_r[i] * 0.4 + nl) * 32_768.0)
                .round()
                .clamp(-32768.0, 32767.0) as i16;
            clean_interleaved.push(l);
            clean_interleaved.push(r);
        }
        let aec_l = Aec3::new(crate::CAPTURE_RATE).expect("aec_l");
        let aec_r = Aec3::new(crate::CAPTURE_RATE).expect("aec_r");
        let agc = Agc::new(crate::CAPTURE_RATE).expect("agc");
        let (cl, cw, frames) = run_production_capture_loop(
            clean_interleaved,
            16_000,
            FRAME_SAMPLES,
            Some((aec_l, Some(aec_r), Arc::clone(&bus))),
            Some(agc),
        );
        assert!(cw.aec_active_any, "playback must activate AEC3 in telemetry");
        assert_eq!(cw.cap_ch0_clip_delta(), 0);
        assert_eq!(cw.cap_ch1_clip_delta(), 0);
        assert!(cl.out_rms_dbfs.is_finite() && cl.out_peak.is_finite());
        let last_f = frames.last().expect("emitted wake frame");
        let over = last_f.over_playback.as_ref().expect("the wake model needs the unsuppressed signal");
        assert!(over.linear.len() == FRAME_SAMPLES && over.playback.len() == FRAME_SAMPLES);
        assert!((cl.out_peak - last_f.frame.level.peak).abs() < 1e-4, "telemetry must match the emitted frame");

        // 2. Clipped playback + loud near-talk: pre-AEC3 capture clipping must stay recorded
        //    even while real WebRTC AEC3 actively suppresses the frame before spatial DSP.
        let bus2 = Arc::new(AecRefBus::new(48_000));
        let mut dec2 = Decimator48To16::new(48_000);
        bus2.push_playback(&far_48k[..FRAME_SAMPLES * 3 * 2], 2, true, Some(1920), &mut dec2);
        let mut clipped_interleaved = Vec::with_capacity(n * 2);
        let gain = db_to_linear(12.0);
        for i in 0..n {
            let s = ((echo_l[i] + near_16k[i] as f32 / 32_768.0) * gain * 32_768.0)
                .round()
                .clamp(-32768.0, 32767.0) as i16;
            clipped_interleaved.push(s);
            clipped_interleaved.push(s);
        }
        let aec_l2 = Aec3::new(crate::CAPTURE_RATE).expect("aec_l2");
        let aec_r2 = Aec3::new(crate::CAPTURE_RATE).expect("aec_r2");
        let (_, cw2, _) = run_production_capture_loop(
            clipped_interleaved,
            16_000,
            FRAME_SAMPLES,
            Some((aec_l2, Some(aec_r2), bus2)),
            None,
        );
        assert!(cw2.aec_active_any);
        assert!(cw2.cap_ch0_clip_delta() > 0 && cw2.cap_ch1_clip_delta() > 0);
        assert!(cw2.max_cap_ch0_peak >= 0.999 && cw2.max_cap_ch1_peak >= 0.999);
    }
}
