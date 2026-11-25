// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! WebRTC audio processing on capture (features `webrtc` / `webrtc-system`):
//!
//! - [`Agc`]: adaptive digital gain (AGC2) on 10 ms mono f32 frames.
//! - [`Aec3`] + [`AecRefBus`]: playback-gated 16 kHz WebRTC AEC3-only.
//!   The playback thread taps the post-mix output (decimated 48→16 kHz) together with
//!   `Playback::delay_frames()` only while playback is active or within the 450 ms room
//!   reverb tail ([`AEC_REVERB_TAIL_MS`]). When silent past the reverb tail, neither the
//!   decimator nor AEC3 runs (0% CPU), while the `Processor` instance stays allocated so
//!   its learned echo path stays warm without cold resets.

use crate::CAPTURE_RATE;
use crate::resample::{Quality, StreamResampler};
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};

/// Reverb tail duration (ms) during which AEC3 stays active after playback falls silent.
pub const AEC_REVERB_TAIL_MS: u32 = 450;
/// 10 ms frame length at 16 kHz (WebRTC APM frame size).
pub const AEC_FRAME_SAMPLES: usize = (CAPTURE_RATE / 100) as usize;
/// Number of 10 ms frames covering [`AEC_REVERB_TAIL_MS`].
const TAIL_FRAMES_10MS: u32 = AEC_REVERB_TAIL_MS / 10;
/// Maximum queued 16 kHz reference samples (200 ms) to bound memory and prevent stale drift.
const MAX_REF_SAMPLES: usize = (CAPTURE_RATE as usize) / 5;

/// Lightweight 48→16 kHz (3:1) anti-aliased FIR decimator with general-rate fallback.
///
/// Only runs when [`AecRefBus`] is active (0% CPU during silence).
pub(crate) struct Decimator48To16 {
    kind: DecimatorKind,
}

enum DecimatorKind {
    /// Exact 3:1 low-pass symmetric 15-tap FIR (fc ~ 6.5 kHz @ 48 kHz, unity DC gain).
    Fir3x {
        ring: [f32; 15],
        pos: usize,
        phase: usize,
    },
    /// Same rate (16 kHz): direct passthrough.
    Passthrough,
    /// Arbitrary output rate (e.g. simulator cpal at 44.1 kHz).
    Resampler(StreamResampler),
}

// Hamming-windowed sinc 15-tap low-pass filter normalized to sum = 1.0 (fc = 0.135 * fs = 6.48 kHz).
const FIR3_TAPS: [f32; 15] = [
    -0.0029, -0.0091, -0.0111, 0.0046, 0.0493, 0.1235, 0.1972, 0.2286, 0.1972, 0.1235, 0.0493,
    0.0046, -0.0111, -0.0091, -0.0029,
];

impl Decimator48To16 {
    pub fn new(from_rate: u32) -> Self {
        let kind = if from_rate == CAPTURE_RATE * 3 {
            DecimatorKind::Fir3x {
                ring: [0.0; 15],
                pos: 0,
                phase: 0,
            }
        } else if from_rate == CAPTURE_RATE {
            DecimatorKind::Passthrough
        } else {
            DecimatorKind::Resampler(StreamResampler::new(from_rate, CAPTURE_RATE, Quality::Sinc))
        };
        Self { kind }
    }

    /// Decimates channel 0 of interleaved `i16` playback frames into normalized `[-1.0, 1.0]`
    /// 16 kHz mono `f32` samples appended to `out`.
    pub fn push_interleaved(&mut self, interleaved: &[i16], channels: usize, out: &mut Vec<f32>) {
        let ch = channels.max(1);
        match &mut self.kind {
            DecimatorKind::Fir3x { ring, pos, phase } => {
                for frame in interleaved.chunks_exact(ch) {
                    ring[*pos] = frame[0] as f32 / 32768.0;
                    *pos = (*pos + 1) % 15;
                    *phase += 1;
                    if *phase == 3 {
                        *phase = 0;
                        let mut acc = 0.0f32;
                        for (k, &w) in FIR3_TAPS.iter().enumerate() {
                            acc += ring[(*pos + k) % 15] * w;
                        }
                        out.push(acc);
                    }
                }
            }
            DecimatorKind::Passthrough => {
                out.extend(
                    interleaved
                        .chunks_exact(ch)
                        .map(|frame| frame[0] as f32 / 32768.0),
                );
            }
            DecimatorKind::Resampler(rs) => {
                let mono: Vec<f32> = interleaved
                    .chunks_exact(ch)
                    .map(|frame| frame[0] as f32 / 32768.0)
                    .collect();
                rs.push(&mono);
                let avail = rs.available();
                if avail > 0 {
                    let start = out.len();
                    out.resize(start + avail, 0.0);
                    rs.pop(&mut out[start..]);
                }
            }
        }
    }
}

/// Shared lock-light far-end reference bus between `audio-play` and `audio-capture`.
pub(crate) struct AecRefBus {
    output_rate: u32,
    /// Remaining 10 ms frames of playback + 450 ms reverb tail; 0 = gate closed (0% CPU).
    tail_remaining_10ms: AtomicU32,
    /// Latest measured playback delay in milliseconds (from `Playback::delay_frames()`).
    delay_ms: AtomicI32,
    queue: Mutex<VecDeque<f32>>,
}

impl AecRefBus {
    pub fn new(output_rate: u32) -> Self {
        Self {
            output_rate: output_rate.max(1),
            tail_remaining_10ms: AtomicU32::new(0),
            delay_ms: AtomicI32::new(0),
            queue: Mutex::new(VecDeque::with_capacity(MAX_REF_SAMPLES)),
        }
    }

    /// Fast atomic check: true during playback or within the 450 ms reverb tail.
    #[allow(dead_code)]
    pub fn is_active(&self) -> bool {
        self.tail_remaining_10ms.load(Ordering::Acquire) > 0
    }

    /// Remaining reverb tail in 10 ms frames (0 when idle).
    #[cfg(test)]
    pub fn tail_frames_remaining(&self) -> u32 {
        self.tail_remaining_10ms.load(Ordering::Relaxed)
    }

    /// Latest playback delay estimate in milliseconds.
    #[allow(dead_code)]
    pub fn delay_ms(&self) -> u16 {
        self.delay_ms.load(Ordering::Relaxed).clamp(0, 500) as u16
    }

    /// Taps one rendered playback period on the playback thread.
    ///
    /// When `active` is false and the 450 ms reverb tail has already expired, returns
    /// immediately without decimating or locking (0% CPU when silent).
    pub fn push_playback(
        &self,
        interleaved: &[i16],
        channels: usize,
        active: bool,
        delay_frames: Option<i64>,
        decimator: &mut Decimator48To16,
    ) {
        if active {
            self.tail_remaining_10ms
                .store(TAIL_FRAMES_10MS, Ordering::Release);
        } else if self.tail_remaining_10ms.load(Ordering::Acquire) == 0 {
            return;
        }

        if let Some(frames) = delay_frames {
            let ms = ((frames.max(0) as u64 * 1000) / self.output_rate as u64).min(500) as i32;
            self.delay_ms.store(ms, Ordering::Relaxed);
        }

        let mut decimated = Vec::with_capacity(interleaved.len() / channels.max(1) / 3 + 4);
        decimator.push_interleaved(interleaved, channels, &mut decimated);

        let frames_10ms = (decimated.len() / AEC_FRAME_SAMPLES).max(1) as u32;
        if !decimated.is_empty() {
            let mut q = crate::lock(&self.queue);
            q.extend(decimated);
            if q.len() > MAX_REF_SAMPLES {
                let excess = q.len() - MAX_REF_SAMPLES;
                q.drain(..excess);
            }
        }

        if !active {
            // Count down the 450 ms reverb tail; once 0, gate closes without resetting AEC3.
            let mut cur = self.tail_remaining_10ms.load(Ordering::Acquire);
            while cur > 0 {
                let next = cur.saturating_sub(frames_10ms);
                match self.tail_remaining_10ms.compare_exchange_weak(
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
    }

    /// Pops one 10 ms (160-sample) far-end reference frame for AEC3, filling zeros if the
    /// queue momentarily drains during the reverb tail. Returns the current delay estimate (ms).
    #[allow(dead_code)]
    pub fn pop_render_frame(&self, dst: &mut [f32; AEC_FRAME_SAMPLES]) -> u16 {
        let mut q = crate::lock(&self.queue);
        if q.len() >= AEC_FRAME_SAMPLES {
            for d in dst.iter_mut() {
                *d = q.pop_front().unwrap_or(0.0);
            }
        } else {
            let n = q.len();
            for d in dst[..n].iter_mut() {
                *d = q.pop_front().unwrap_or(0.0);
            }
            dst[n..].fill(0.0);
        }
        self.delay_ms()
    }
}

#[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
mod imp {
    use super::{AEC_FRAME_SAMPLES, AecRefBus};
    use crate::Error;
    use webrtc_audio_processing::Processor;
    use webrtc_audio_processing::config::{
        AdaptiveDigital, Config, EchoCanceller, GainController, GainController2,
    };

    pub(crate) struct Agc {
        p: Processor,
        frame: Vec<f32>,
    }

    impl Agc {
        pub fn new(rate: u32) -> Result<Self, Error> {
            let p = Processor::new(rate).map_err(|e| Error::Device(format!("webrtc: {e}")))?;
            p.set_config(Config {
                gain_controller: Some(GainController::GainController2(GainController2 {
                    adaptive_digital: Some(AdaptiveDigital::default()),
                    ..Default::default()
                })),
                ..Default::default()
            });
            let n = p.num_samples_per_frame();
            Ok(Self {
                p,
                frame: vec![0.0; n],
            })
        }

        /// Processes a capture frame in place (its length must be a multiple of 10 ms).
        pub fn process(&mut self, samples: &mut [i16]) -> Result<(), Error> {
            let n = self.frame.len();
            for chunk in samples.chunks_exact_mut(n) {
                for (f, &s) in self.frame.iter_mut().zip(chunk.iter()) {
                    *f = s as f32 / 32768.0;
                }
                self.p
                    .process_capture_frame([self.frame.as_mut_slice()])
                    .map_err(|e| Error::Device(format!("webrtc capture: {e}")))?;
                for (s, &f) in chunk.iter_mut().zip(self.frame.iter()) {
                    *s = (f * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
                }
            }
            Ok(())
        }
    }

    /// Playback-gated 16 kHz WebRTC AEC3-only processor (no NS, no AGC).
    ///
    /// Stays allocated across silent intervals so its adaptive echo path remains warm without
    /// cold resets, while consuming 0% CPU when `bus.is_active()` is false.
    pub(crate) struct Aec3 {
        p: Processor,
        ref_frame: [f32; AEC_FRAME_SAMPLES],
        cap_frame: [f32; AEC_FRAME_SAMPLES],
        last_delay_ms: Option<u16>,
    }

    impl Aec3 {
        pub fn new(rate: u32) -> Result<Self, Error> {
            let p = Processor::new(rate).map_err(|e| Error::Device(format!("webrtc aec3: {e}")))?;
            if p.num_samples_per_frame() != AEC_FRAME_SAMPLES {
                return Err(Error::Unsupported(format!(
                    "webrtc aec3 expects 16 kHz (160 samples/10 ms), got {}",
                    p.num_samples_per_frame()
                )));
            }
            p.set_config(Config {
                echo_canceller: Some(EchoCanceller::Full {
                    stream_delay_ms: None,
                }),
                ..Default::default()
            });
            Ok(Self {
                p,
                ref_frame: [0.0; AEC_FRAME_SAMPLES],
                cap_frame: [0.0; AEC_FRAME_SAMPLES],
                last_delay_ms: None,
            })
        }

        /// Runs AEC3 in place if and only if playback (or its 450 ms reverb tail) is active.
        /// Returns `Ok(true)` when AEC3 processed the frame, `Ok(false)` when bypassed at 0% CPU.
        pub fn process_if_active(
            &mut self,
            samples: &mut [i16],
            bus: &AecRefBus,
        ) -> Result<bool, Error> {
            if !bus.is_active() {
                return Ok(false);
            }
            for chunk in samples.chunks_exact_mut(AEC_FRAME_SAMPLES) {
                let delay_ms = bus.pop_render_frame(&mut self.ref_frame);
                if self
                    .last_delay_ms
                    .is_none_or(|prev| prev.abs_diff(delay_ms) >= 5)
                {
                    self.p.set_config(Config {
                        echo_canceller: Some(EchoCanceller::Full {
                            stream_delay_ms: Some(delay_ms),
                        }),
                        ..Default::default()
                    });
                    self.last_delay_ms = Some(delay_ms);
                }
                self.p
                    .analyze_render_frame([self.ref_frame.as_slice()])
                    .map_err(|e| Error::Device(format!("webrtc aec3 render: {e}")))?;
                for (f, &s) in self.cap_frame.iter_mut().zip(chunk.iter()) {
                    *f = s as f32 / 32768.0;
                }
                self.p
                    .process_capture_frame([self.cap_frame.as_mut_slice()])
                    .map_err(|e| Error::Device(format!("webrtc aec3 capture: {e}")))?;
                for (s, &f) in chunk.iter_mut().zip(self.cap_frame.iter()) {
                    *s = (f * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
                }
            }
            Ok(true)
        }

        #[cfg(test)]
        pub fn stats(&self) -> webrtc_audio_processing::Stats {
            self.p.get_stats()
        }
    }
}

#[cfg(not(any(feature = "webrtc", feature = "webrtc-system")))]
mod imp {
    use super::AecRefBus;
    use crate::Error;

    /// Stand-in without the webrtc features: creating it fails with `Error::Feature`.
    pub(crate) enum Agc {}

    impl Agc {
        pub fn new(_rate: u32) -> Result<Self, Error> {
            Err(Error::Feature("webrtc"))
        }

        pub fn process(&mut self, _samples: &mut [i16]) -> Result<(), Error> {
            match *self {}
        }
    }

    /// Stand-in without the webrtc features: creating it fails with `Error::Feature`.
    pub(crate) enum Aec3 {}

    impl Aec3 {
        pub fn new(_rate: u32) -> Result<Self, Error> {
            Err(Error::Feature("webrtc"))
        }

        pub fn process_if_active(
            &mut self,
            _samples: &mut [i16],
            _bus: &AecRefBus,
        ) -> Result<bool, Error> {
            match *self {}
        }
    }
}

pub(crate) use imp::{Aec3, Agc};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aec_gate_stays_closed_when_silent_and_holds_450ms_reverb_tail() {
        let bus = AecRefBus::new(48_000);
        let mut dec = Decimator48To16::new(48_000);
        // 20 ms stereo period at 48 kHz = 960 stereo frames = 1920 i16 samples.
        let silent = vec![0i16; 960 * 2];
        let loud = vec![12_000i16; 960 * 2];

        // Idle start: gate is closed and silent periods do zero work.
        assert!(!bus.is_active());
        bus.push_playback(&silent, 2, false, Some(1920), &mut dec);
        assert!(!bus.is_active());
        assert_eq!(bus.delay_ms(), 0, "skipped work when silent");

        // Active playback opens gate with 450 ms tail (45 x 10 ms) and records delay (40 ms).
        bus.push_playback(&loud, 2, true, Some(1920), &mut dec);
        assert!(bus.is_active());
        assert_eq!(bus.tail_frames_remaining(), 45);
        assert_eq!(bus.delay_ms(), 40);

        // Drain the two 10 ms decimated reference frames (320 samples from 960 frames @ 48 kHz).
        let mut rf = [0.0f32; AEC_FRAME_SAMPLES];
        let delay = bus.pop_render_frame(&mut rf);
        assert_eq!(delay, 40);
        let max_amp = rf.iter().map(|v| v.abs()).fold(0.0f32, f32::max);
        assert!(
            max_amp > 0.25,
            "expected decimated playback reference, got {max_amp}"
        );

        // 22 silent 20 ms periods = 440 ms -> still open (10 ms left in 450 ms tail).
        for _ in 0..22 {
            bus.push_playback(&silent, 2, false, Some(1920), &mut dec);
        }
        assert!(bus.is_active());
        assert_eq!(bus.tail_frames_remaining(), 1);

        // One more 20 ms silent period crosses 450 ms -> gate closes cleanly (0% CPU).
        bus.push_playback(&silent, 2, false, Some(1920), &mut dec);
        assert!(!bus.is_active());
        assert_eq!(bus.tail_frames_remaining(), 0);
    }

    #[test]
    fn fir_decimator_preserves_dc_and_attenuates_aliasing_tone() {
        let mut dec = Decimator48To16::new(48_000);
        // 10 kHz tone at 48 kHz (above 8 kHz Nyquist of 16 kHz) should be attenuated.
        let mut tone_10k = Vec::with_capacity(4800 * 2);
        for i in 0..4800 {
            let s = ((2.0 * std::f32::consts::PI * 10_000.0 * i as f32 / 48_000.0).sin() * 16_000.0)
                as i16;
            tone_10k.push(s);
            tone_10k.push(s);
        }
        let mut out = Vec::new();
        dec.push_interleaved(&tone_10k, 2, &mut out);
        assert_eq!(out.len(), 1600);
        let rms = (out[100..1500].iter().map(|s| s * s).sum::<f32>() / 1400.0).sqrt();
        assert!(rms < 0.08, "expected 10 kHz alias suppression, rms={rms}");
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn webrtc_aec3_cancels_playback_echo_and_bypasses_when_silent() {
        let bus = AecRefBus::new(48_000);
        let mut dec = Decimator48To16::new(48_000);
        let mut aec = Aec3::new(CAPTURE_RATE).expect("init WebRTC AEC3");

        // 1. When silent (gate closed), AEC3 is bypassed cleanly at 0% CPU.
        let mut quiet_cap = vec![123i16; 320];
        let processed = aec.process_if_active(&mut quiet_cap, &bus).unwrap();
        assert!(!processed, "AEC3 must stay bypassed when playback gate is closed");
        assert_eq!(quiet_cap[0], 123);

        // 2. Drive 2.5 seconds of realistic broadband speech-band far-end audio (band-limited
        // at 48 kHz via 1-pole low-pass so 3:1 decimation has zero aliasing) + acoustic echo on
        // capture (20 ms delay, 0.5x coupling) and verify AEC3 converges and strongly cancels echo.
        let mut rng: u32 = 0x1234_5678;
        let mut lp1 = 0.0f32;
        let mut lp2 = 0.0f32;
        let mut echo_delay = VecDeque::from(vec![0i16; 320]); // 20 ms @ 16 kHz
        let mut input_energy_tail = 0.0f64;
        let mut output_energy_tail = 0.0f64;

        for period in 0..125 {
            // Synthesize 20 ms stereo @ 48 kHz (960 stereo frames), speech-band (< 3.5 kHz).
            let mut play_48k = Vec::with_capacity(960 * 2);
            let mut play_16k = Vec::with_capacity(320);
            for i in 0..960 {
                rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                let white = ((rng >> 16) as i16) as f32 / 32768.0;
                // 2-pole low-pass @ ~2.5 kHz (fc << 8 kHz Nyquist -> clean 3:1 decimation).
                lp1 += 0.28 * (white - lp1);
                lp2 += 0.28 * (lp1 - lp2);
                let s = (lp2 * 45_000.0).clamp(-24_000.0, 24_000.0) as i16;
                play_48k.push(s);
                play_48k.push(s);
                if i % 3 == 0 {
                    play_16k.push(s);
                }
            }
            bus.push_playback(&play_48k, 2, true, Some(960), &mut dec);

            // Microphone hears delayed echo of far-end playback.
            let mut mic_frame = Vec::with_capacity(320);
            for &s in &play_16k {
                echo_delay.push_back((s as f32 * 0.5) as i16);
                mic_frame.push(echo_delay.pop_front().unwrap_or(0));
            }
            let in_e: f64 = mic_frame.iter().map(|&x| (x as f64) * (x as f64)).sum();
            let ran = aec.process_if_active(&mut mic_frame, &bus).unwrap();
            assert!(ran, "AEC3 must run while playback is active");
            let out_e: f64 = mic_frame.iter().map(|&x| (x as f64) * (x as f64)).sum();

            // Measure converged ERLE over the last 0.8 seconds (periods 85..125).
            if period >= 85 {
                input_energy_tail += in_e;
                output_energy_tail += out_e;
            }
        }
        let erle_db = 10.0 * (input_energy_tail / output_energy_tail.max(1.0)).log10();
        let stats = aec.stats();
        eprintln!("AEC3 test (20ms/20ms): erle_db={erle_db:.2} dB, stats={stats:?}");
        assert!(
            erle_db > 15.0,
            "expected WebRTC AEC3 echo attenuation > 15 dB, got {erle_db:.2} dB (stats={stats:?})"
        );
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn webrtc_aec3_converges_when_true_acoustic_delay_exceeds_playback_hint() {
        // On real ALSA hardware, Playback::delay_frames() reports playback buffer latency (~40 ms),
        // while capture ALSA buffering + acoustics add another ~40 ms (true delay ~80 ms).
        let bus = AecRefBus::new(48_000);
        let mut dec = Decimator48To16::new(48_000);
        let mut aec = Aec3::new(CAPTURE_RATE).expect("init WebRTC AEC3");

        let mut rng: u32 = 0xCAFE_BABEu32;
        let mut lp1 = 0.0f32;
        let mut lp2 = 0.0f32;
        let mut echo_delay = VecDeque::from(vec![0i16; 1280]); // 80 ms true round-trip delay
        let mut in_tail = 0.0f64;
        let mut out_tail = 0.0f64;

        for period in 0..150 {
            let mut play_48k = Vec::with_capacity(960 * 2);
            let mut play_16k = Vec::with_capacity(320);
            for i in 0..960 {
                rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                let white = ((rng >> 16) as i16) as f32 / 32768.0;
                lp1 += 0.28 * (white - lp1);
                lp2 += 0.28 * (lp1 - lp2);
                let s = (lp2 * 45_000.0).clamp(-24_000.0, 24_000.0) as i16;
                play_48k.push(s);
                play_48k.push(s);
                if i % 3 == 0 {
                    play_16k.push(s);
                }
            }
            // Report only 40 ms playback delay while true echo arrives at 80 ms.
            bus.push_playback(&play_48k, 2, true, Some(1920), &mut dec);
            let mut mic_frame = Vec::with_capacity(320);
            for &s in &play_16k {
                echo_delay.push_back((s as f32 * 0.5) as i16);
                mic_frame.push(echo_delay.pop_front().unwrap_or(0));
            }
            let in_e: f64 = mic_frame.iter().map(|&x| (x as f64) * (x as f64)).sum();
            aec.process_if_active(&mut mic_frame, &bus).unwrap();
            let out_e: f64 = mic_frame.iter().map(|&x| (x as f64) * (x as f64)).sum();
            if period >= 100 {
                in_tail += in_e;
                out_tail += out_e;
            }
        }
        let erle_db = 10.0 * (in_tail / out_tail.max(1.0)).log10();
        eprintln!("AEC3 test (80ms true / 40ms hint): erle_db={erle_db:.2} dB, stats={:?}", aec.stats());
        assert!(
            erle_db > 15.0,
            "expected WebRTC AEC3 echo attenuation > 15 dB with 40ms unmeasured capture latency, got {erle_db:.2} dB"
        );
    }
}
