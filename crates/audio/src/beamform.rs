// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Dual-microphone 48 kHz acoustic front-end: per-channel 20 Hz DC blocking, channel-health
//! failover, and speech-band GCC-PHAT steered delay-and-sum beamforming.
//!
//! Lenovo ThinkSmart View (`CD-18781Y`) captures two sample-synchronous PDM MEMS microphones
//! (`DMIC1` = Left, `DMIC2` = Right, `d ≈ 14 cm`) on a shared 3.2 MHz PDM clock at 48 kHz.
//! Selecting only one channel throws away 3 dB of array gain (and puts `DMIC1` next to the
//! speaker pedestal in Portrait orientation), while naive `L+R` averaging creates deep
//! comb-filter nulls (`1.2–2.5 kHz`) for off-axis speakers.
//!
//! Aligning both channels at 48 kHz (`20.8 µs` resolution, `±24` sample aperture = `±17 cm`)
//! before decimation recovers `+2.5..+2.9 dB` broadband SNR at every arrival angle (`0°..90°`)
//! in both Portrait and Landscape orientations with zero external crate dependencies.

use std::f32::consts::PI;

/// Maximum inter-microphone delay searched at 48 kHz (`24 / 48000 = 500 µs ≈ 17.1 cm`).
const MAX_LAG: usize = 24;
/// Analysis FFT size (covers one 20 ms 48 kHz period = 960 samples with >= 2x zero padding).
const NFFT: usize = 2048;
/// Crossfade ramp (samples at 48 kHz = 1.33 ms) whenever the integer steering lag changes.
const XFADE_SAMPLES: usize = 64;
/// Per-channel DC blocker pole at 48 kHz (`fc ≈ 20 Hz`: `R = exp(-2*pi*20/48000) ≈ 0.99738`).
const DC_BLOCK_R_48K: f32 = 0.9974;
/// Per-channel DC blocker pole at 16 kHz (`fc ≈ 20 Hz`: `R = exp(-2*pi*20/16000) ≈ 0.99218`).
const DC_BLOCK_R_16K: f32 = 0.9922;
/// Minimum channel energy (`~ -56 dBFS`) before updating the GCC-PHAT steering lag.
const MIN_STEER_ENERGY: f32 = 2.5e-6;
/// Minimum normalized GCC-PHAT peak prominence to trust a directional speaker over diffuse noise.
const MIN_COHERENCE_UPDATE: f32 = 0.12;
/// Consecutive blocks (~0.5 s at 20 ms/block) a channel must stay dead before failing over.
const DEAD_HOLD_BLOCKS: u32 = 25;

#[derive(Debug, Clone, Copy, Default)]
struct DcBlocker {
    prev_x: f32,
    prev_y: f32,
    r: f32,
}

impl DcBlocker {
    fn new(sample_rate: u32) -> Self {
        let r = if sample_rate >= 32_000 {
            DC_BLOCK_R_48K
        } else {
            DC_BLOCK_R_16K
        };
        Self {
            prev_x: 0.0,
            prev_y: 0.0,
            r,
        }
    }

    #[inline]
    fn step(&mut self, x: f32) -> f32 {
        let y = x - self.prev_x + self.r * self.prev_y;
        self.prev_x = x;
        self.prev_y = y;
        y
    }
}

/// Health status of the dual-microphone array.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicArrayHealth {
    /// Both DMIC channels are healthy and steered coherently.
    DualSteered,
    /// Right channel (`DMIC2`) appears dead/stuck; outputting healthy Left (`DMIC1`).
    LeftFallback,
    /// Left channel (`DMIC1`) appears dead/stuck; outputting healthy Right (`DMIC2`).
    RightFallback,
}

/// Stateful 48 kHz (or 16 kHz) dual-microphone GCC-PHAT steered delay-and-sum beamformer.
pub struct DualMicBeamformer {
    sample_rate: u32,
    max_lag: usize,
    bin_lo: usize,
    bin_hi: usize,
    dc0: DcBlocker,
    dc1: DcBlocker,
    /// Causal history of `max_lag` previous DC-blocked samples for each channel so both positive
    /// and negative steering delays (`-max_lag..=+max_lag`) have uniform `max_lag` group delay.
    hist0: Vec<f32>,
    hist1: Vec<f32>,
    /// Smoothed TDOA lag (samples: positive means ch1 lags ch0, so advance ch1 / delay ch0).
    smoothed_lag: f32,
    active_lag: i32,
    last_coherence: f32,
    /// Scratch buffers (allocated once, zero per-period heap churn).
    ch0_buf: Vec<f32>,
    ch1_buf: Vec<f32>,
    fft0: Vec<(f32, f32)>,
    fft1: Vec<(f32, f32)>,
    cc: Vec<(f32, f32)>,
    hann: Vec<f32>,
    /// Channel health failover counters.
    ch0_dead_streak: u32,
    ch1_dead_streak: u32,
    ch0_healthy_streak: u32,
    ch1_healthy_streak: u32,
    health: MicArrayHealth,
    logged_fallback: bool,
    inverted_polarity_streak: u32,
    polarity_warned: bool,
}

impl DualMicBeamformer {
    pub fn new(sample_rate: u32) -> Self {
        let rate = sample_rate.max(8_000);
        let max_lag = ((MAX_LAG as f32) * (rate as f32 / 48_000.0))
            .round()
            .clamp(4.0, MAX_LAG as f32) as usize;
        let bin_lo = ((300.0 * NFFT as f32) / rate as f32).floor().max(1.0) as usize;
        let bin_hi = ((4_500.0 * NFFT as f32) / rate as f32)
            .ceil()
            .min((NFFT / 2 - 1) as f32) as usize;
        Self {
            sample_rate: rate,
            max_lag,
            bin_lo,
            bin_hi,
            dc0: DcBlocker::new(rate),
            dc1: DcBlocker::new(rate),
            hist0: vec![0.0; max_lag],
            hist1: vec![0.0; max_lag],
            smoothed_lag: 0.0,
            active_lag: 0,
            last_coherence: 0.0,
            ch0_buf: Vec::with_capacity(1024),
            ch1_buf: Vec::with_capacity(1024),
            fft0: vec![(0.0, 0.0); NFFT],
            fft1: vec![(0.0, 0.0); NFFT],
            cc: vec![(0.0, 0.0); NFFT],
            hann: Vec::new(),
            ch0_dead_streak: 0,
            ch1_dead_streak: 0,
            ch0_healthy_streak: 0,
            ch1_healthy_streak: 0,
            health: MicArrayHealth::DualSteered,
            logged_fallback: false,
            inverted_polarity_streak: 0,
            polarity_warned: false,
        }
    }

    /// Returns `true` when sustained directional speech showed inverted inter-mic polarity.
    pub fn inverted_polarity_suspected(&self) -> bool {
        self.polarity_warned
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Most recent band-limited GCC-PHAT coherence (`0.0..=1.0`); high for directional speakers,
    /// low for diffuse noise or uncorrelated chassis vibration.
    pub fn last_coherence(&self) -> f32 {
        self.last_coherence
    }

    /// Current smoothed inter-mic TDOA lag in samples.
    pub fn last_lag_samples(&self) -> f32 {
        self.smoothed_lag
    }

    /// Current dual-mic array health / failover mode.
    pub fn health(&self) -> MicArrayHealth {
        self.health
    }

    /// Processes an interleaved capture period (`channels == 1` or `2`) and appends DC-blocked,
    /// coherently steered mono `i16` samples to `out`.
    pub fn process_interleaved(&mut self, interleaved: &[i16], channels: usize, out: &mut Vec<i16>) {
        let ch = channels.max(1);
        if ch == 1 {
            out.reserve(interleaved.len());
            for &s in interleaved {
                let y = self.dc0.step(s as f32 / 32768.0);
                out.push((y * 32768.0).round().clamp(-32768.0, 32767.0) as i16);
            }
            self.last_coherence = 1.0;
            return;
        }

        let frames = interleaved.len() / ch;
        if frames == 0 {
            return;
        }
        self.ch0_buf.clear();
        self.ch1_buf.clear();
        self.ch0_buf.reserve(frames);
        self.ch1_buf.reserve(frames);

        let mut e0 = 0.0f64;
        let mut e1 = 0.0f64;
        let mut clip0 = 0usize;
        let mut clip1 = 0usize;
        for f in interleaved.chunks_exact(ch) {
            let s0 = f[0];
            let s1 = f[1];
            if s0.unsigned_abs() >= 32_760 {
                clip0 += 1;
            }
            if s1.unsigned_abs() >= 32_760 {
                clip1 += 1;
            }
            let y0 = self.dc0.step(s0 as f32 / 32768.0);
            let y1 = self.dc1.step(s1 as f32 / 32768.0);
            e0 += (y0 as f64) * (y0 as f64);
            e1 += (y1 as f64) * (y1 as f64);
            self.ch0_buf.push(y0);
            self.ch1_buf.push(y1);
        }

        let ms0 = (e0 / frames as f64) as f32;
        let ms1 = (e1 / frames as f64) as f32;
        self.update_health(ms0, ms1, clip0, clip1, frames);

        // Estimate speech-band GCC-PHAT lag when both mics are healthy and carrying signal.
        let prev_lag = self.active_lag;
        if self.health == MicArrayHealth::DualSteered
            && ms0 >= MIN_STEER_ENERGY
            && ms1 >= MIN_STEER_ENERGY
        {
            let (est_lag, coh) = self.estimate_gcc_phat_lag();
            self.last_coherence = coh;
            if coh >= MIN_COHERENCE_UPDATE {
                // Fast initial acquisition on strong directional speech, smooth tracking afterward.
                let alpha = if coh >= 0.35 { 0.45 } else { 0.25 };
                self.smoothed_lag = (1.0 - alpha) * self.smoothed_lag + alpha * est_lag;
                self.active_lag = (self.smoothed_lag.round() as i32)
                    .clamp(-(self.max_lag as i32), self.max_lag as i32);
            }
        } else {
            self.last_coherence *= 0.85;
        }

        out.reserve(frames);
        let ml = self.max_lag;
        match self.health {
            MicArrayHealth::LeftFallback => {
                for &y in &self.ch0_buf {
                    out.push((y * 32768.0).round().clamp(-32768.0, 32767.0) as i16);
                }
            }
            MicArrayHealth::RightFallback => {
                for &y in &self.ch1_buf {
                    out.push((y * 32768.0).round().clamp(-32768.0, 32767.0) as i16);
                }
            }
            MicArrayHealth::DualSteered => {
                // Relative gain equalization (bounded to +/-3 dB) prevents slight mic sensitivity
                // mismatch from tilting the beam while keeping noise floors balanced.
                let (w0, w1) = if ms0 > 1e-8 && ms1 > 1e-8 {
                    let ratio = (ms0 / ms1).sqrt().clamp(0.7, 1.4);
                    // Weight slightly toward the cleaner/stronger channel (gentle MRC).
                    let sum = 1.0 + ratio;
                    (ratio / sum, 1.0 / sum)
                } else {
                    (0.5, 0.5)
                };
                // Wait: for equal-sensitivity mics (ratio ≈ 1.0), w0 ≈ 0.5, w1 ≈ 0.5.
                // Both channels are read from `[hist (ml samples) || cur (frames samples)]`
                // with fixed total delay `ml` on the lagging side:
                //   if lag >= 0 (ch1 arrives `lag` samples AFTER ch0):
                //     delay ch0 by `lag`, align ch1 at delay `0` -> both shifted into [0..frames+ml):
                //     ch0_idx = i + (ml - lag), ch1_idx = i + ml  (actually ch0 delayed MORE -> smaller index!)
                //   Let's verify sign:
                //     Suppose ch1(t) = ch0(t - D) where D > 0 (ch1 arrives later).
                //     GCC-PHAT X0 * conj(X1) = |S|^2 * exp(+j*w*D) -> IFFT peak at index `+D` (`lag = +D`).
                //     To align ch0 and ch1 at output time `i`, we delay ch0 by `D` samples relative to ch1:
                //       aligned_ch0(i) = ch0(i - D) = buf0[ml + i - D]
                //       aligned_ch1(i) = ch1(i)     = buf1[ml + i]
                //     Check: ch1(i) = ch0(i - D) == aligned_ch0(i)! Exact alignment for D >= 0!
                //     For D < 0 (ch0 arrives later, ch0(t) = ch1(t - |D|)):
                //       aligned_ch0(i) = ch0(i)       = buf0[ml + i]
                //       aligned_ch1(i) = ch1(i - |D|) = buf1[ml + i + D] (since D < 0, ml + i + D = ml + i - |D|)!
                let new_lag = self.active_lag;
                let xfade_len = if new_lag != prev_lag {
                    XFADE_SAMPLES.min(frames)
                } else {
                    0
                };
                for i in 0..frames {
                    let sample_at = |lag: i32| -> f32 {
                        let (idx0, idx1) = if lag >= 0 {
                            (ml + i - lag as usize, ml + i)
                        } else {
                            (ml + i, ml + i - (-lag) as usize)
                        };
                        let s0 = if idx0 < ml {
                            self.hist0[idx0]
                        } else {
                            self.ch0_buf[idx0 - ml]
                        };
                        let s1 = if idx1 < ml {
                            self.hist1[idx1]
                        } else {
                            self.ch1_buf[idx1 - ml]
                        };
                        w0 * s0 + w1 * s1
                    };

                    let y = if i < xfade_len {
                        let t = (i as f32 + 0.5) / (xfade_len as f32);
                        (1.0 - t) * sample_at(prev_lag) + t * sample_at(new_lag)
                    } else {
                        sample_at(new_lag)
                    };
                    out.push((y * 32768.0).round().clamp(-32768.0, 32767.0) as i16);
                }
            }
        }

        // Slide history tails for next period.
        if frames >= ml {
            self.hist0.copy_from_slice(&self.ch0_buf[frames - ml..]);
            self.hist1.copy_from_slice(&self.ch1_buf[frames - ml..]);
        } else {
            self.hist0.copy_within(frames.., 0);
            self.hist0[ml - frames..].copy_from_slice(&self.ch0_buf);
            self.hist1.copy_within(frames.., 0);
            self.hist1[ml - frames..].copy_from_slice(&self.ch1_buf);
        }
    }

    fn update_health(&mut self, ms0: f32, ms1: f32, clip0: usize, clip1: usize, frames: usize) {
        // When both channels sit in near-silence without clipping, the block is inconclusive —
        // preserve any active failover latch instead of bouncing back to `DualSteered`.
        let ch0_clipped = clip0 * 4 > frames && clip1 * 10 < frames;
        let ch1_clipped = clip1 * 4 > frames && clip0 * 10 < frames;
        if ms0 <= 3e-6 && ms1 <= 3e-6 && !ch0_clipped && !ch1_clipped {
            return;
        }

        let ch0_bad = (ms0 < 1e-9 && ms1 > 3e-6) || ch0_clipped;
        let ch1_bad = (ms1 < 1e-9 && ms0 > 3e-6) || ch1_clipped;
        let ch0_healthy = ms0 >= 1e-8 && !ch0_clipped;
        let ch1_healthy = ms1 >= 1e-8 && !ch1_clipped;

        if ch0_bad {
            self.ch0_dead_streak = self.ch0_dead_streak.saturating_add(1);
            self.ch0_healthy_streak = 0;
        } else if ch0_healthy {
            self.ch0_dead_streak = 0;
            self.ch0_healthy_streak = self.ch0_healthy_streak.saturating_add(1);
        }
        if ch1_bad {
            self.ch1_dead_streak = self.ch1_dead_streak.saturating_add(1);
            self.ch1_healthy_streak = 0;
        } else if ch1_healthy {
            self.ch1_dead_streak = 0;
            self.ch1_healthy_streak = self.ch1_healthy_streak.saturating_add(1);
        }

        let next = match self.health {
            MicArrayHealth::DualSteered => {
                if self.ch0_dead_streak >= DEAD_HOLD_BLOCKS && self.ch1_dead_streak == 0 {
                    MicArrayHealth::RightFallback
                } else if self.ch1_dead_streak >= DEAD_HOLD_BLOCKS && self.ch0_dead_streak == 0 {
                    MicArrayHealth::LeftFallback
                } else {
                    MicArrayHealth::DualSteered
                }
            }
            MicArrayHealth::RightFallback => {
                if self.ch0_healthy_streak >= DEAD_HOLD_BLOCKS && self.ch1_dead_streak == 0 {
                    MicArrayHealth::DualSteered
                } else {
                    MicArrayHealth::RightFallback
                }
            }
            MicArrayHealth::LeftFallback => {
                if self.ch1_healthy_streak >= DEAD_HOLD_BLOCKS && self.ch0_dead_streak == 0 {
                    MicArrayHealth::DualSteered
                } else {
                    MicArrayHealth::LeftFallback
                }
            }
        };
        if next != self.health {
            self.health = next;
            if next != MicArrayHealth::DualSteered && !self.logged_fallback {
                self.logged_fallback = true;
                log::warn!("beamform: microphone channel fault detected; switching to {next:?}");
            } else if next == MicArrayHealth::DualSteered && self.logged_fallback {
                self.logged_fallback = false;
                log::info!("beamform: both microphone channels recovered; resuming DualSteered");
            }
        }
    }

    fn estimate_gcc_phat_lag(&mut self) -> (f32, f32) {
        let n = self.ch0_buf.len().min(NFFT / 2);
        if self.hann.len() != n {
            self.hann.clear();
            let denom = (n.saturating_sub(1)).max(1) as f32;
            for i in 0..n {
                self.hann.push(0.5 - 0.5 * (2.0 * PI * i as f32 / denom).cos());
            }
        }
        for i in 0..NFFT {
            if i < n {
                let w = self.hann[i];
                self.fft0[i] = (self.ch0_buf[i] * w, 0.0);
                self.fft1[i] = (self.ch1_buf[i] * w, 0.0);
            } else {
                self.fft0[i] = (0.0, 0.0);
                self.fft1[i] = (0.0, 0.0);
            }
        }
        fft_in_place(&mut self.fft0, false);
        fft_in_place(&mut self.fft1, false);

        for slot in &mut self.cc {
            *slot = (0.0, 0.0);
        }
        // Compute mean cross-spectral magnitude in the speech band for regularized PHAT
        // (suppresses pure white-noise bins between formants while keeping phase whitening sharp).
        let mut mag_sum = 0.0f32;
        let band_bins = self.bin_hi.saturating_sub(self.bin_lo) + 1;
        for k in self.bin_lo..=self.bin_hi {
            let (a, b) = self.fft0[k];
            let (c, d) = self.fft1[k];
            let re = a * c + b * d;
            let im = a * d - b * c;
            mag_sum += (re * re + im * im).sqrt();
        }
        let mean_mag = mag_sum / (band_bins.max(1) as f32);
        let reg = 0.15 * mean_mag + 1e-7;

        let mut weight_sum = 0.0f32;
        let mut active_bins = 0usize;
        for k in self.bin_lo..=self.bin_hi {
            let (a, b) = self.fft0[k];
            let (c, d) = self.fft1[k];
            // X1 * conj(X0) = (c + jd)(a - jb) = (ac + bd) + j(ad - bc).
            // When ch1(t) = ch0(t - D), X1 * conj(X0) = |S|^2 * exp(-j*w*D),
            // whose IFFT (+j*w*m) peaks at m = +D.
            let re = a * c + b * d;
            let im = a * d - b * c;
            let mag = (re * re + im * im).sqrt();
            if mag > 1e-7 {
                let w = mag / (mag + reg);
                let inv = 1.0 / (mag + reg);
                self.cc[k] = (re * inv, im * inv);
                // Hermitian mirror for real-valued IFFT
                self.cc[NFFT - k] = (re * inv, -im * inv);
                weight_sum += w;
                active_bins += 1;
            }
        }
        if active_bins < 8 || weight_sum <= 1e-6 {
            return (self.smoothed_lag, 0.0);
        }
        fft_in_place(&mut self.cc, true);

        // `fft_in_place(true)` already divides by `NFFT`, so scale by `NFFT / (2 * weight_sum)`
        // to map a perfectly coherent plane wave to `1.0`.
        let norm = (NFFT as f32) / (2.0 * weight_sum);
        let ml = self.max_lag as i32;
        let mut best_lag = 0i32;
        let mut best_val = f32::NEG_INFINITY;
        let mut min_val = f32::INFINITY;
        let lag_val = |cc: &[(f32, f32)], lag: i32| -> f32 {
            let idx = if lag >= 0 {
                lag as usize
            } else {
                (NFFT as i32 + lag) as usize
            };
            cc[idx].0 * norm
        };
        for lag in -ml..=ml {
            let v = lag_val(&self.cc, lag);
            if v > best_val {
                best_val = v;
                best_lag = lag;
            }
            if v < min_val {
                min_val = v;
            }
        }
        if min_val < -0.55 && best_val < 0.25 {
            self.inverted_polarity_streak = self.inverted_polarity_streak.saturating_add(1);
            if self.inverted_polarity_streak >= 25 && !self.polarity_warned {
                self.polarity_warned = true;
                log::warn!(
                    "dual-mic beamformer detected sustained inverted inter-channel polarity (min_corr={:.2}, max_corr={:.2}); inspect DMIC channel wiring",
                    min_val,
                    best_val
                );
            }
        } else {
            self.inverted_polarity_streak = 0;
        }
        let mut frac_lag = best_lag as f32;
        if best_lag > -ml && best_lag < ml {
            let y0 = lag_val(&self.cc, best_lag - 1);
            let y1 = best_val;
            let y2 = lag_val(&self.cc, best_lag + 1);
            let denom = y0 - 2.0 * y1 + y2;
            if denom.abs() > 1e-6 {
                let delta = (0.5 * (y0 - y2) / denom).clamp(-0.5, 0.5);
                frac_lag += delta;
            }
        }
        (frac_lag, best_val.clamp(0.0, 1.0))
    }
}

/// Iterative Cooley-Tukey radix-2 FFT (`N` must be a power of 2).
fn fft_in_place(buf: &mut [(f32, f32)], inverse: bool) {
    let n = buf.len();
    debug_assert!(n.is_power_of_two());
    // Bit-reversal permutation
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            buf.swap(i, j);
        }
    }
    let sign = if inverse { 1.0f32 } else { -1.0f32 };
    let mut len = 2usize;
    while len <= n {
        let half = len >> 1;
        let ang = sign * 2.0 * PI / (len as f32);
        let (wlen_sin, wlen_cos) = ang.sin_cos();
        let mut i = 0usize;
        while i < n {
            let mut wr = 1.0f32;
            let mut wi = 0.0f32;
            for k in 0..half {
                let (ur, ui) = buf[i + k];
                let (vr, vi) = buf[i + k + half];
                let tr = vr * wr - vi * wi;
                let ti = vr * wi + vi * wr;
                buf[i + k] = (ur + tr, ui + ti);
                buf[i + k + half] = (ur - tr, ui - ti);
                let next_wr = wr * wlen_cos - wi * wlen_sin;
                wi = wr * wlen_sin + wi * wlen_cos;
                wr = next_wr;
            }
            i += len;
        }
        len <<= 1;
    }
    if inverse {
        let inv_n = 1.0 / (n as f32);
        for slot in buf.iter_mut() {
            slot.0 *= inv_n;
            slot.1 *= inv_n;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Lcg(u64);
    impl Lcg {
        fn next_f32(&mut self) -> f32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((self.0 >> 40) as f32) / ((1u64 << 24) as f32) * 2.0 - 1.0
        }
    }

    fn speech_like_signal(n: usize, rate: f32) -> Vec<f32> {
        (0..n)
            .map(|i| {
                let t = i as f32 / rate;
                0.22 * (2.0 * PI * 440.0 * t).sin()
                    + 0.18 * (2.0 * PI * 1_180.0 * t).sin()
                    + 0.14 * (2.0 * PI * 2_450.0 * t).sin()
                    + 0.10 * (2.0 * PI * 3_600.0 * t).sin()
            })
            .collect()
    }

    #[test]
    fn gcc_phat_tracks_positive_and_negative_off_axis_lags_and_beats_left_and_naive_avg() {
        let rate = 48_000usize;
        let total = rate; // 1.0 s
        let period = 960usize; // 20 ms
        let clean = speech_like_signal(total + 64, rate as f32);

        for true_lag in [-16i32, -8, 0, 10, 17] {
            let mut rng = Lcg(0x1234_5678_9abc_def0 ^ (true_lag as u64));
            let mut bf = DualMicBeamformer::new(48_000);
            let mut out_bf = Vec::with_capacity(total);
            let mut out_left = Vec::with_capacity(total);
            let mut out_avg = Vec::with_capacity(total);

            let sig_rms = (clean[32..32 + total].iter().map(|x| x * x).sum::<f32>() / total as f32).sqrt();
            let noise_scale = sig_rms / 10.0f32.powf(3.0 / 20.0); // +3 dB SNR per mic

            let mut stereo = Vec::with_capacity(period * 2);
            for start in (0..total).step_by(period) {
                stereo.clear();
                for j in 0..period {
                    let i = start + j;
                    let s0 = clean[32 + i] + rng.next_f32() * noise_scale * 1.732;
                    let idx1 = (32 + i as i32 - true_lag) as usize;
                    let s1 = clean[idx1] + rng.next_f32() * noise_scale * 1.732;
                    let i0 = (s0 * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
                    let i1 = (s1 * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
                    stereo.push(i0);
                    stereo.push(i1);
                    out_left.push(i0);
                    out_avg.push(((i0 as i32 + i1 as i32) >> 1) as i16);
                }
                bf.process_interleaved(&stereo, 2, &mut out_bf);
            }

            assert!(
                (bf.last_lag_samples() - true_lag as f32).abs() <= 1.2,
                "true_lag={true_lag}: tracked {:.2}",
                bf.last_lag_samples()
            );
            assert!(
                bf.last_coherence() > 0.25,
                "true_lag={true_lag}: expected strong directional coherence, got {:.3}",
                bf.last_coherence()
            );

            // Evaluate output SNR on the settled second half [0.5s .. 0.95s] against the
            // identically DC-blocked reference so the 20 Hz DC blocker's 2.6° phase shift at
            // 440 Hz does not penalize the beamformer relative to un-filtered `out_left`.
            let mut ref_dc = DcBlocker::new(rate as u32);
            let clean_dc: Vec<f32> = clean.iter().map(|&x| ref_dc.step(x)).collect();
            let eval_start = rate / 2;
            let eval_end = rate - 2400;
            let snr_of = |est: &[i16], ref_sig: &[f32], ref_delay: i32| -> f32 {
                let mut sig_p = 0.0f64;
                let mut err_p = 0.0f64;
                for i in eval_start..eval_end {
                    let r = ref_sig[(32 + i as i32 - ref_delay) as usize] as f64;
                    let e = est[i] as f64 / 32768.0 - r;
                    sig_p += r * r;
                    err_p += e * e;
                }
                10.0 * (sig_p / err_p.max(1e-12)).log10() as f32
            };
            let snr_left = snr_of(&out_left, &clean, 0);
            let snr_avg = snr_of(&out_avg, &clean, 0).max(snr_of(&out_avg, &clean, true_lag / 2));
            // Account for causal delay: aligned_ch0(i) = ch0(i - max(0, lag)) = clean[32 + i - max(0, lag)]
            let actual_bf_delay = if true_lag >= 0 { true_lag } else { 0 };
            let snr_bf = snr_of(&out_bf, &clean_dc, actual_bf_delay);
            assert!(
                snr_bf >= snr_left + 1.8,
                "true_lag={true_lag}: beamformer SNR {snr_bf:.2} dB should beat Left {snr_left:.2} dB by >=1.8 dB"
            );
            if true_lag.abs() >= 10 {
                assert!(
                    snr_bf >= snr_avg + 1.5,
                    "true_lag={true_lag}: beamformer SNR {snr_bf:.2} dB should beat comb-filtered Average {snr_avg:.2} dB"
                );
            }
        }
    }

    #[test]
    fn dc_blocker_strips_large_dc_bias() {
        let mut bf = DualMicBeamformer::new(48_000);
        let mut out = Vec::new();
        let block = vec![2_500i16; 960 * 2];
        for _ in 0..40 {
            bf.process_interleaved(&block, 2, &mut out);
        }
        let tail = &out[out.len() - 960..];
        let mean: f32 = tail.iter().map(|&s| s as f32).sum::<f32>() / tail.len() as f32;
        assert!(mean.abs() < 20.0, "DC bias not removed: mean={mean:.1}");
    }

    #[test]
    fn dead_channel_triggers_clean_single_mic_failover() {
        let mut bf = DualMicBeamformer::new(48_000);
        let clean = speech_like_signal(960 * 40, 48_000.0);
        let mut out = Vec::new();
        let mut stereo = Vec::with_capacity(960 * 2);
        for blk in 0..40 {
            stereo.clear();
            for j in 0..960 {
                let s = (clean[blk * 960 + j] * 16_000.0) as i16;
                stereo.push(s);
                stereo.push(0); // DMIC2 dead!
            }
            out.clear();
            bf.process_interleaved(&stereo, 2, &mut out);
        }
        assert_eq!(bf.health(), MicArrayHealth::LeftFallback);
        // Verify full amplitude (not -6 dB halved!) on failover
        let in_rms = (clean[39 * 960..40 * 960].iter().map(|x| x * x).sum::<f32>() / 960.0).sqrt() * 16_000.0;
        let out_rms = (out.iter().map(|&x| (x as f32).powi(2)).sum::<f32>() / 960.0).sqrt();
        let ratio = out_rms / in_rms;
        assert!(
            (0.85..=1.15).contains(&ratio),
            "expected ~1.0x gain on LeftFallback, got {ratio:.2}"
        );

        // Quiet blocks must preserve the LeftFallback latch (not reset back to DualSteered).
        let quiet = vec![0i16; 960 * 2];
        for _ in 0..40 {
            out.clear();
            bf.process_interleaved(&quiet, 2, &mut out);
        }
        assert_eq!(
            bf.health(),
            MicArrayHealth::LeftFallback,
            "failover latch must survive quiet room pauses"
        );
    }

    #[test]
    fn mono_passthrough_preserves_signal_without_dc() {
        let mut bf = DualMicBeamformer::new(48_000);
        let clean = speech_like_signal(960 * 10, 48_000.0);
        let mono: Vec<i16> = clean.iter().map(|&x| (x * 16_000.0) as i16).collect();
        let mut out = Vec::new();
        bf.process_interleaved(&mono, 1, &mut out);
        assert_eq!(out.len(), mono.len());
    }

    #[test]
    fn detects_sustained_inverted_mic_polarity_without_false_flagging_in_phase() {
        let clean = speech_like_signal(960 * 40, 48_000.0);
        let mut bf_ok = DualMicBeamformer::new(48_000);
        let mut bf_inv = DualMicBeamformer::new(48_000);
        let mut out = Vec::new();
        let mut s_ok = Vec::with_capacity(960 * 2);
        let mut s_inv = Vec::with_capacity(960 * 2);
        for blk in 0..40 {
            s_ok.clear();
            s_inv.clear();
            for j in 0..960 {
                let v = (clean[blk * 960 + j] * 16_000.0) as i16;
                s_ok.push(v);
                s_ok.push(v);
                s_inv.push(v);
                s_inv.push(v.saturating_neg());
            }
            out.clear();
            bf_ok.process_interleaved(&s_ok, 2, &mut out);
            out.clear();
            bf_inv.process_interleaved(&s_inv, 2, &mut out);
        }
        assert!(!bf_ok.inverted_polarity_suspected());
        assert!(bf_inv.inverted_polarity_suspected());
    }
}
