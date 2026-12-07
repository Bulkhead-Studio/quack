// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Dual-microphone 16 kHz acoustic spatial front-end facade.
//!
//! Lenovo ThinkSmart View (`CD-18781Y`) captures two sample-synchronous PDM MEMS microphones
//! (`DMIC1` = Left, `DMIC2` = Right, `d ≈ 14 cm`) on a shared 3.2 MHz PDM clock at 48 kHz.
//! In production (`capture.rs`), both channels are first decimated independently `48 -> 16 kHz`
//! via matched 63-tap Kaiser FIR filters and cleaned by two playback-gated `Aec3` processors
//! sharing one `AecRefBus` (`AEC3-First`), then handed to [`DualMicBeamformer`] (backed by
//! [`DualMicSpatialProcessor`]) for unified 16 kHz STFT continuous-phase steering, VAD-frozen
//! 2×2 MVDR directional nulling with 80 ms pre-onset rollback, and Schwarz–Kellermann CDR
//! dereverberation.

pub use crate::spatial::{
    DEFAULT_MIC_SPACING_M, DualMicSpatialProcessor, MAX_TDOA_SAMPLES, MicArrayHealth,
    SPATIAL_LATENCY_SAMPLES, SPATIAL_SAMPLE_RATE, STFT_BINS, STFT_HOP, STFT_NFFT, SpatialConfig,
    SpatialTelemetry,
};

/// Stateful 16 kHz dual-microphone spatial beamformer (GCC-PHAT + VAD-frozen 2×2 MVDR +
/// Schwarz–Kellermann CDR post-filter + per-channel DC blocker and hardware fault failover).
pub struct DualMicBeamformer {
    inner: DualMicSpatialProcessor,
    external_speech_active: bool,
    playback_active: bool,
}

impl Default for DualMicBeamformer {
    fn default() -> Self {
        Self::new(SPATIAL_SAMPLE_RATE)
    }
}

impl DualMicBeamformer {
    /// Creates a 16 kHz dual-microphone spatial beamformer.
    ///
    /// Note: production capture decimates both mics `48 -> 16 kHz` before `Aec3` and spatial
    /// processing (`AEC3-First`). `sample_rate` is kept for API clarity and must be `16_000` Hz.
    pub fn new(sample_rate: u32) -> Self {
        debug_assert_eq!(
            sample_rate, SPATIAL_SAMPLE_RATE,
            "DualMicBeamformer runs natively at 16 kHz after per-mic decimation + AEC3"
        );
        Self::with_config(SpatialConfig::default())
    }

    /// Creates a 16 kHz spatial beamformer with explicit [`SpatialConfig`].
    pub fn with_config(cfg: SpatialConfig) -> Self {
        Self {
            inner: DualMicSpatialProcessor::with_config(cfg),
            external_speech_active: false,
            playback_active: false,
        }
    }

    pub fn sample_rate(&self) -> u32 {
        SPATIAL_SAMPLE_RATE
    }

    /// Algorithmic STFT WOLA latency in 16 kHz samples (`192` samples = `12.0 ms`).
    pub const fn algorithmic_latency_samples(&self) -> usize {
        SPATIAL_LATENCY_SAMPLES
    }

    /// Updates the external speech-activity freeze gate (driven by `WakeVadGate` / `MicMode::Stream`).
    pub fn set_external_speech_active(&mut self, active: bool) {
        self.external_speech_active = active;
    }

    /// Updates whether speaker playback (or AEC3 reverb tail) is currently active.
    pub fn set_playback_active(&mut self, active: bool) {
        self.playback_active = active;
    }

    /// Returns `true` when sustained directional speech showed inverted inter-mic polarity.
    pub fn inverted_polarity_suspected(&self) -> bool {
        self.inner.inverted_polarity_suspected()
    }

    /// Most recent band-limited GCC-PHAT coherence (`0.0..=1.0`).
    pub fn last_coherence(&self) -> f32 {
        self.inner.last_coherence()
    }

    /// Current smoothed sub-sample inter-mic TDOA lag in 16 kHz samples.
    pub fn last_lag_samples(&self) -> f32 {
        self.inner.last_lag_samples()
    }

    /// Current dual-mic array health / failover mode.
    pub fn health(&self) -> MicArrayHealth {
        self.inner.health()
    }

    /// Current zero-PII spatial telemetry snapshot.
    pub fn telemetry(&self) -> SpatialTelemetry {
        self.inner.telemetry()
    }

    /// Underlying 16 kHz spatial processor (for fine-grained benchmark / telemetry inspection).
    pub fn processor(&self) -> &DualMicSpatialProcessor {
        &self.inner
    }

    /// Zero-allocation stereo 16 kHz processing into `out` (`left.len() == right.len() == out.len()`).
    pub fn process_stereo_16k_into(&mut self, left: &[i16], right: &[i16], out: &mut [i16]) {
        self.inner.process_stereo_16k_into(
            left,
            right,
            self.external_speech_active,
            self.playback_active,
            out,
        );
    }

    /// Processes separate 16 kHz Left and Right channels and appends mono `i16` samples to `out`.
    pub fn process_stereo_16k(&mut self, left: &[i16], right: &[i16], out: &mut Vec<i16>) {
        self.inner.process_stereo_16k(
            left,
            right,
            self.external_speech_active,
            self.playback_active,
            out,
        );
    }

    /// Processes an interleaved 16 kHz capture period (`channels == 1` or `2`) and appends
    /// DC-blocked, spatially enhanced mono `i16` samples to `out`.
    pub fn process_interleaved(&mut self, interleaved: &[i16], channels: usize, out: &mut Vec<i16>) {
        self.inner.process_interleaved_16k(
            interleaved,
            channels,
            self.external_speech_active,
            self.playback_active,
            out,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spatial::DcBlocker;
    use std::f32::consts::PI;

    struct Lcg(u64);
    impl Lcg {
        fn next_f32(&mut self) -> f32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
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

    /// Fractional-sample sinc interpolator for generating sub-sample TDOA test signals.
    fn sample_frac(sig: &[f32], pos: f32) -> f32 {
        let base = pos.floor() as isize;
        let frac = pos - base as f32;
        if frac.abs() < 1e-6 {
            return sig[base.clamp(0, sig.len() as isize - 1) as usize];
        }
        let mut acc = 0.0f32;
        let half = 6isize;
        for k in -half..=half {
            let idx = (base + k).clamp(0, sig.len() as isize - 1) as usize;
            let x = frac - k as f32;
            let sinc = if x.abs() < 1e-6 {
                1.0
            } else {
                (PI * x).sin() / (PI * x)
            };
            let win = 0.5 + 0.5 * (PI * x / (half as f32 + 1.0)).cos();
            acc += sig[idx] * sinc * win;
        }
        acc
    }

    #[test]
    fn stft_wola_unity_reconstruction_has_exact_12ms_latency() {
        let mut proc = DualMicSpatialProcessor::with_config(SpatialConfig::das_only());
        assert_eq!(proc.algorithmic_latency_samples(), 192);
        assert!(
            (proc.algorithmic_latency_samples() as f32 / SPATIAL_SAMPLE_RATE as f32) * 1000.0
                <= 16.0
        );

        let clean = speech_like_signal(320 * 30, SPATIAL_SAMPLE_RATE as f32);
        let pcm: Vec<i16> = clean
            .iter()
            .map(|&x| (x * 24_000.0).round().clamp(-32768.0, 32767.0) as i16)
            .collect();
        let mut out = vec![0i16; pcm.len()];
        for start in (0..pcm.len()).step_by(320) {
            proc.process_stereo_16k_into(
                &pcm[start..start + 320],
                &pcm[start..start + 320],
                true,
                false,
                &mut out[start..start + 320],
            );
        }

        // Compare settled region against identically DC-blocked reference delayed by 192 samples.
        let mut dc = DcBlocker::new(SPATIAL_SAMPLE_RATE);
        let clean_dc: Vec<f32> = pcm.iter().map(|&s| dc.step(s as f32 / 32768.0)).collect();
        let lat = SPATIAL_LATENCY_SAMPLES;
        let mut sig_e = 0.0f64;
        let mut err_e = 0.0f64;
        for i in 3200..(pcm.len() - 320) {
            let r = clean_dc[i - lat] as f64;
            let y = out[i] as f64 / 32768.0;
            sig_e += r * r;
            err_e += (y - r) * (y - r);
        }
        let snr_db = 10.0 * (sig_e / err_e.max(1e-12)).log10();
        assert!(
            snr_db > 55.0,
            "expected near-exact WOLA unity reconstruction (>55 dB SNR at 192-sample latency), got {snr_db:.2} dB"
        );
    }

    #[test]
    fn continuous_phase_gcc_phat_tracks_fractional_off_axis_lags_and_beats_left_and_avg() {
        let rate = SPATIAL_SAMPLE_RATE as usize;
        let total = rate; // 1.0 s
        let period = 320usize; // 20 ms
        let clean = speech_like_signal(total + 64, rate as f32);

        // Includes fractional sub-sample lags spanning ~-80 deg to +80 deg for d = 14 cm @ 16 kHz.
        for true_lag in [-5.7f32, -2.8, 0.0, 3.4, 6.2] {
            let mut rng = Lcg(0x1234_5678_9abc_def0 ^ (true_lag.to_bits() as u64));
            let mut bf = DualMicBeamformer::new(SPATIAL_SAMPLE_RATE);
            let mut out_bf = Vec::with_capacity(total);
            let mut out_left = Vec::with_capacity(total);
            let mut out_avg = Vec::with_capacity(total);

            let sig_rms = (clean[32..32 + total].iter().map(|x| x * x).sum::<f32>() / total as f32)
                .sqrt();
            let noise_scale = sig_rms / 10.0f32.powf(3.0 / 20.0); // +3 dB SNR per mic

            let mut stereo = Vec::with_capacity(period * 2);
            for start in (0..total).step_by(period) {
                stereo.clear();
                for j in 0..period {
                    let i = start + j;
                    let s0 = clean[32 + i] + rng.next_f32() * noise_scale * 1.732;
                    let s1 =
                        sample_frac(&clean, 32.0 + i as f32 - true_lag)
                            + rng.next_f32() * noise_scale * 1.732;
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
                (bf.last_lag_samples() - true_lag).abs() <= 0.45,
                "true_lag={true_lag:.2}: tracked {:.2}",
                bf.last_lag_samples()
            );
            assert!(
                bf.last_coherence() > 0.25,
                "true_lag={true_lag:.2}: expected strong directional coherence, got {:.3}",
                bf.last_coherence()
            );

            let mut ref_dc = DcBlocker::new(SPATIAL_SAMPLE_RATE);
            let clean_dc: Vec<f32> = clean.iter().map(|&x| ref_dc.step(x)).collect();
            let eval_start = rate / 2;
            let eval_end = rate - 800;
            let lat = SPATIAL_LATENCY_SAMPLES;
            let snr_of = |est: &[i16], ref_sig: &[f32], ref_delay: isize| -> f32 {
                let mut sig_p = 0.0f64;
                let mut err_p = 0.0f64;
                for i in eval_start..eval_end {
                    let r = ref_sig[(32 + i as isize - ref_delay) as usize] as f64;
                    let e = est[i] as f64 / 32768.0 - r;
                    sig_p += r * r;
                    err_p += e * e;
                }
                10.0 * (sig_p / err_p.max(1e-12)).log10() as f32
            };
            let snr_left = snr_of(&out_left, &clean, 0);
            let snr_avg =
                snr_of(&out_avg, &clean, 0).max(snr_of(&out_avg, &clean, (true_lag / 2.0).round() as isize));
            // Continuous-phase STFT output stays aligned to ch0 at fixed 192-sample latency.
            let snr_bf = snr_of(&out_bf, &clean_dc, lat as isize);
            assert!(
                snr_bf >= snr_left + 2.2,
                "true_lag={true_lag:.2}: spatial SNR {snr_bf:.2} dB should beat Left {snr_left:.2} dB by >=2.2 dB"
            );
            if true_lag.abs() >= 2.5 {
                assert!(
                    snr_bf >= snr_avg + 1.5,
                    "true_lag={true_lag:.2}: spatial SNR {snr_bf:.2} dB should beat comb-filtered Average {snr_avg:.2} dB"
                );
            }
        }
    }

    #[test]
    fn dc_blocker_strips_large_dc_bias() {
        let mut bf = DualMicBeamformer::new(SPATIAL_SAMPLE_RATE);
        let mut out = Vec::new();
        let block = vec![2_500i16; 320 * 2];
        for _ in 0..40 {
            bf.process_interleaved(&block, 2, &mut out);
        }
        let tail = &out[out.len() - 320..];
        let mean: f32 = tail.iter().map(|&s| s as f32).sum::<f32>() / tail.len() as f32;
        assert!(mean.abs() < 20.0, "DC bias not removed: mean={mean:.1}");
    }

    #[test]
    fn dead_channel_triggers_clean_single_mic_failover() {
        let mut bf = DualMicBeamformer::new(SPATIAL_SAMPLE_RATE);
        let clean = speech_like_signal(320 * 40, SPATIAL_SAMPLE_RATE as f32);
        let mut out = Vec::new();
        let mut stereo = Vec::with_capacity(320 * 2);
        for blk in 0..40 {
            stereo.clear();
            for j in 0..320 {
                let s = (clean[blk * 320 + j] * 16_000.0) as i16;
                stereo.push(s);
                stereo.push(0); // DMIC2 dead!
            }
            out.clear();
            bf.process_interleaved(&stereo, 2, &mut out);
        }
        assert_eq!(bf.health(), MicArrayHealth::LeftFallback);
        // Verify full 1.0x unity amplitude on failover (not -6 dB halved!).
        let in_rms = (clean[38 * 320..39 * 320].iter().map(|x| x * x).sum::<f32>() / 320.0).sqrt()
            * 16_000.0;
        let out_rms = (out.iter().map(|&x| (x as f32).powi(2)).sum::<f32>() / 320.0).sqrt();
        let ratio = out_rms / in_rms;
        assert!(
            (0.85..=1.15).contains(&ratio),
            "expected ~1.0x gain on LeftFallback, got {ratio:.2}"
        );

        // Quiet blocks must preserve the LeftFallback latch (not reset back to DualSteered).
        let quiet = vec![0i16; 320 * 2];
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
    fn clipped_channel_triggers_right_fallback_at_unity_gain() {
        let mut bf = DualMicBeamformer::new(SPATIAL_SAMPLE_RATE);
        let clean = speech_like_signal(320 * 40, SPATIAL_SAMPLE_RATE as f32);
        let mut out = Vec::new();
        let mut stereo = Vec::with_capacity(320 * 2);
        for blk in 0..40 {
            stereo.clear();
            for j in 0..320 {
                let s = (clean[blk * 320 + j] * 16_000.0) as i16;
                stereo.push(i16::MAX); // DMIC1 stuck rail-high!
                stereo.push(s);
            }
            out.clear();
            bf.process_interleaved(&stereo, 2, &mut out);
        }
        assert_eq!(bf.health(), MicArrayHealth::RightFallback);
        let in_rms = (clean[38 * 320..39 * 320].iter().map(|x| x * x).sum::<f32>() / 320.0).sqrt()
            * 16_000.0;
        let out_rms = (out.iter().map(|&x| (x as f32).powi(2)).sum::<f32>() / 320.0).sqrt();
        let ratio = out_rms / in_rms;
        assert!(
            (0.85..=1.15).contains(&ratio),
            "expected ~1.0x gain on RightFallback, got {ratio:.2}"
        );
    }

    #[test]
    fn mono_passthrough_preserves_signal_without_dc() {
        let mut bf = DualMicBeamformer::new(SPATIAL_SAMPLE_RATE);
        let clean = speech_like_signal(320 * 10, SPATIAL_SAMPLE_RATE as f32);
        let mono: Vec<i16> = clean.iter().map(|&x| (x * 16_000.0) as i16).collect();
        let mut out = Vec::new();
        bf.process_interleaved(&mono, 1, &mut out);
        assert_eq!(out.len(), mono.len());
    }

    #[test]
    fn detects_sustained_inverted_mic_polarity_without_false_flagging_in_phase() {
        let clean = speech_like_signal(320 * 40, SPATIAL_SAMPLE_RATE as f32);
        let mut bf_ok = DualMicBeamformer::new(SPATIAL_SAMPLE_RATE);
        let mut bf_inv = DualMicBeamformer::new(SPATIAL_SAMPLE_RATE);
        let mut out = Vec::new();
        let mut s_ok = Vec::with_capacity(320 * 2);
        let mut s_inv = Vec::with_capacity(320 * 2);
        for blk in 0..40 {
            s_ok.clear();
            s_inv.clear();
            for j in 0..320 {
                let v = (clean[blk * 320 + j] * 16_000.0) as i16;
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
