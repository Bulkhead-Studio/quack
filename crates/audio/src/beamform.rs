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
    SpatialTelemetry, SpatialTurnWindow,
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

    /// Algorithmic STFT WOLA + hop-buffer latency in 16 kHz samples (`256` samples = `16.0 ms`).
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

    /// Records raw pre-decimation (e.g. 48 kHz) per-channel rail-clipping counts before the
    /// 63-tap Kaiser FIR so alternating Nyquist rail faults still trigger single-mic failover.
    pub fn note_raw_clip_counts(&mut self, clip0: usize, clip1: usize, frames: usize) {
        self.inner.note_raw_clip_counts(clip0, clip1, frames);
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
    fn stft_wola_unity_reconstruction_has_exact_16ms_chunk_invariant_latency() {
        let mut proc = DualMicSpatialProcessor::with_config(SpatialConfig::das_only());
        assert_eq!(proc.algorithmic_latency_samples(), 256);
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

        // Compare settled region against identically DC-blocked reference delayed by 256 samples.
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
            "expected near-exact WOLA unity reconstruction (>55 dB SNR at 256-sample latency), got {snr_db:.2} dB"
        );

        // Bit-for-bit chunk invariance across arbitrary call sizes (1, 17, 64, 160, 320, 513)
        // in both planar and interleaved entry points, with zero midstream latency shift.
        let sample_len = 4096usize;
        let mut interleaved = Vec::with_capacity(sample_len * 2);
        for &s in &pcm[..sample_len] {
            interleaved.push(s);
            interleaved.push(s);
        }
        let mut ref_out = vec![0i16; sample_len];
        DualMicSpatialProcessor::with_config(SpatialConfig::default()).process_stereo_16k_into(
            &pcm[..sample_len],
            &pcm[..sample_len],
            false,
            false,
            &mut ref_out,
        );
        for chunk in [1usize, 17, 64, 160, 320, 513] {
            let mut p_planar = DualMicSpatialProcessor::with_config(SpatialConfig::default());
            let mut p_inter = DualMicSpatialProcessor::with_config(SpatialConfig::default());
            let mut out_planar = vec![0i16; sample_len];
            let mut out_inter = Vec::with_capacity(sample_len);
            let mut off = 0usize;
            while off < sample_len {
                let end = (off + chunk).min(sample_len);
                p_planar.process_stereo_16k_into(
                    &pcm[off..end],
                    &pcm[off..end],
                    false,
                    false,
                    &mut out_planar[off..end],
                );
                p_inter.process_interleaved_16k(
                    &interleaved[off * 2..end * 2],
                    2,
                    false,
                    false,
                    &mut out_inter,
                );
                off = end;
            }
            assert_eq!(
                out_planar, ref_out,
                "planar chunk={chunk} diverged from whole-buffer streaming"
            );
            assert_eq!(
                out_inter, ref_out,
                "interleaved chunk={chunk} diverged from whole-buffer streaming"
            );
        }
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
            // Continuous-phase STFT output stays aligned to ch0 at fixed 256-sample latency.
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

    #[test]
    fn failover_switches_directly_between_right_and_left_fallback_when_active_mic_dies() {
        let mut bf = DualMicBeamformer::new(SPATIAL_SAMPLE_RATE);
        let tone: Vec<i16> = (0..320 * 40)
            .map(|i| ((2.0 * PI * 750.0 * i as f32 / 16_000.0).sin() * 6_000.0) as i16)
            .collect();
        let mut out = Vec::new();
        let mut stereo = Vec::with_capacity(640);

        // 1. Left clipped -> enters RightFallback.
        for chunk in tone.chunks_exact(320) {
            stereo.clear();
            for &s in chunk {
                stereo.push(32_767);
                stereo.push(s);
            }
            bf.process_interleaved(&stereo, 2, &mut out);
        }
        assert_eq!(bf.health(), MicArrayHealth::RightFallback);

        // 2. Left recovers healthy while Right goes dead -> must switch directly to LeftFallback
        //    instead of staying stuck outputting digital silence from dead Right.
        out.clear();
        for chunk in tone.chunks_exact(320) {
            stereo.clear();
            for &s in chunk {
                stereo.push(s);
                stereo.push(0);
            }
            bf.process_interleaved(&stereo, 2, &mut out);
        }
        assert_eq!(bf.health(), MicArrayHealth::LeftFallback);
        let tail = &out[out.len() - 320 * 5..];
        let rms = (tail.iter().map(|&s| (s as f64) * (s as f64)).sum::<f64>() / tail.len() as f64)
            .sqrt();
        assert!(
            rms > 3_500.0,
            "expected healthy Left audio after RightFallback -> LeftFallback switch, got rms={rms:.1}"
        );
    }

    #[test]
    fn step_on_range_hood_unparks_from_appliance_and_cdr_bypasses_immediately_on_playback() {
        use crate::virtual_room::VirtualSpatialKitchen;

        let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
        let sr = SPATIAL_SAMPLE_RATE as usize;
        // Exercise explicit opt-in CDR playback bypass alongside default MVDR un-parking.
        let mut proc = DualMicSpatialProcessor::with_config(SpatialConfig {
            cdr_enabled: true,
            ..SpatialConfig::default()
        });

        // 1. 1.0 s quiet room floor (-60 dBFS), then 5.0 s sudden -32 dBFS range hood at -55°.
        let mut rng = Lcg(0x57E9_0001);
        let quiet_l: Vec<i16> = (0..sr).map(|_| (rng.next_f32() * 55.0) as i16).collect();
        let quiet_r: Vec<i16> = (0..sr).map(|_| (rng.next_f32() * 55.0) as i16).collect();
        let hood_mono = kitchen.synth_range_hood(sr * 5, 0x57E9_0002, 0.025);
        let (hood_l_f, hood_r_f) = kitchen.place_point_source(&hood_mono, -55.0);
        let to_i16 = |xs: &[f32]| -> Vec<i16> {
            xs.iter()
                .map(|&x| (x * 32768.0).round().clamp(-32768.0, 32767.0) as i16)
                .collect()
        };
        let hood_l = to_i16(&hood_l_f);
        let hood_r = to_i16(&hood_r_f);

        let mut frame_out = [0i16; 320];
        for (l, r) in quiet_l.chunks_exact(320).zip(quiet_r.chunks_exact(320)) {
            proc.process_stereo_16k_into(l, r, false, false, &mut frame_out);
        }
        let mut hood_out_tail = Vec::new();
        for (idx, (l, r)) in hood_l
            .chunks_exact(320)
            .zip(hood_r.chunks_exact(320))
            .enumerate()
        {
            proc.process_stereo_16k_into(l, r, false, false, &mut frame_out);
            if idx >= 175 {
                hood_out_tail.extend_from_slice(&frame_out);
            }
        }
        let telem_before_pb = proc.telemetry();
        let in_tail = &hood_l[175 * 320..];
        let rms = |xs: &[i16]| {
            (xs.iter().map(|&s| (s as f64) * (s as f64)).sum::<f64>() / xs.len() as f64).sqrt()
        };
        let rej_db = 20.0 * (rms(in_tail) / rms(&hood_out_tail).max(1.0)).log10();
        assert!(
            telem_before_pb.tdoa_samples.abs() < 0.5,
            "step-on range hood must un-park from appliance direction back to broadside (0.0), got lag={:.3}",
            telem_before_pb.tdoa_samples
        );
        assert!(
            rej_db >= 6.0,
            "expected >= 6 dB stationary rejection after step-on hood reacquisition, got {rej_db:.2} dB"
        );
        assert!(
            telem_before_pb.cdr_avg_gain < 0.85,
            "expected active CDR attenuation before playback starts, got {:.3}",
            telem_before_pb.cdr_avg_gain
        );

        // 2. First 64-sample hop with playback_active=true must snap CDR immediately to unity 1.0.
        let mut hop_out = [0i16; 64];
        proc.process_stereo_16k_into(&hood_l[..64], &hood_r[..64], false, true, &mut hop_out);
        assert!(
            (proc.telemetry().cdr_avg_gain - 1.0).abs() < 1e-4,
            "CDR must snap to exact 1.0 unity on the very first playback hop, got {:.4}",
            proc.telemetry().cdr_avg_gain
        );
    }

    #[test]
    fn rollback_restores_hop_count_and_invalidates_stale_speech_contaminated_ring() {
        let mut proc = DualMicSpatialProcessor::with_config(SpatialConfig {
            internal_onset_guard: false,
            ..SpatialConfig::default()
        });
        let noise: Vec<i16> = (0..64)
            .map(|i| ((2.0 * PI * 500.0 * i as f32 / 16_000.0).sin() * 400.0) as i16)
            .collect();
        let speech: Vec<i16> = (0..64)
            .map(|i| ((2.0 * PI * 900.0 * i as f32 / 16_000.0).sin() * 14_000.0) as i16)
            .collect();
        let mut out = [0i16; 64];

        // Learn 30 noise-only hops (120 ms), then 10 speech-contaminated hops before external VAD fires.
        for _ in 0..30 {
            proc.process_stereo_16k_into(&noise, &noise, false, false, &mut out);
        }
        assert_eq!(proc.noise_hops_learned(), 30);
        for _ in 0..10 {
            proc.process_stereo_16k_into(&speech, &speech, false, false, &mut out);
        }
        assert_eq!(proc.noise_hops_learned(), 40);

        // Onset 1 -> rolls back 20 hops (40 -> 20) and invalidates newer contaminated slots.
        proc.process_stereo_16k_into(&speech, &speech, true, false, &mut out);
        assert_eq!(proc.rollback_count(), 1);
        assert_eq!(proc.noise_hops_learned(), 20);

        // Brief 1-hop gap then Onset 2 -> must NOT restore any discarded >21 hop speech snapshot.
        proc.process_stereo_16k_into(&noise, &noise, false, false, &mut out);
        assert_eq!(proc.noise_hops_learned(), 21);
        proc.process_stereo_16k_into(&speech, &speech, true, false, &mut out);
        assert_eq!(proc.rollback_count(), 2);
        assert!(
            proc.noise_hops_learned() <= 20,
            "second onset must not restore discarded speech-contaminated ring slots, got hops={}",
            proc.noise_hops_learned()
        );
    }

    #[test]
    fn nonfinite_spatial_config_sanitizes_without_panic_or_nan() {
        for cdr_enabled in [true, false] {
            let mut proc = DualMicSpatialProcessor::with_config(SpatialConfig {
                mic_spacing_m: f32::NAN,
                mvdr_enabled: true,
                cdr_enabled,
                cdr_g_min: f32::INFINITY,
                cdr_mu: f32::NEG_INFINITY,
                wng_min_db: f32::NAN,
                internal_onset_guard: true,
            });
            let tone: Vec<i16> = (0..320)
                .map(|i| ((2.0 * PI * 800.0 * i as f32 / 16_000.0).sin() * 8_000.0) as i16)
                .collect();
            let mut out = [0i16; 320];
            for _ in 0..10 {
                proc.process_stereo_16k_into(&tone, &tone, false, false, &mut out);
            }
            let t = proc.telemetry();
            assert!(
                t.coherence.is_finite()
                    && t.tdoa_samples.is_finite()
                    && t.mvdr_suppression_db.is_finite()
                    && t.cdr_avg_gain.is_finite(),
                "telemetry must stay 100% finite for non-finite SpatialConfig (cdr_enabled={cdr_enabled}): {t:?}"
            );
        }
    }

    #[test]
    fn narrowband_inverted_polarity_triggers_warning_and_refuses_sidelobe_steering() {
        let mut bf_ok = DualMicBeamformer::new(SPATIAL_SAMPLE_RATE);
        let mut bf_inv = DualMicBeamformer::new(SPATIAL_SAMPLE_RATE);
        let mut out = Vec::new();
        let mut s_ok = Vec::with_capacity(640);
        let mut s_inv = Vec::with_capacity(640);

        // 8-bin narrowband signal (bins 16..=23 = 1000..1437.5 Hz at 62.5 Hz/bin).
        for blk in 0..40 {
            s_ok.clear();
            s_inv.clear();
            for j in 0..320 {
                let n = (blk * 320 + j) as f32;
                let mut v = 0.0f32;
                for k in 16..=23 {
                    v += (2.0 * PI * (k as f32 * 62.5) * n / 16_000.0 + k as f32 * 0.37).sin();
                }
                let sample = (v * 1_800.0).round().clamp(-32768.0, 32767.0) as i16;
                s_ok.push(sample);
                s_ok.push(sample);
                s_inv.push(sample);
                s_inv.push(sample.saturating_neg());
            }
            out.clear();
            bf_ok.process_interleaved(&s_ok, 2, &mut out);
            out.clear();
            bf_inv.process_interleaved(&s_inv, 2, &mut out);
        }
        assert!(
            !bf_ok.inverted_polarity_suspected(),
            "in-phase 8-bin narrowband speech must not false-trigger polarity warning"
        );
        assert!(
            bf_inv.inverted_polarity_suspected(),
            "inverted 8-bin narrowband speech must trigger polarity warning"
        );
        assert!(
            bf_inv.last_lag_samples().abs() < 0.1,
            "inverted narrowband signal must not steer onto its positive sidelobe, got lag={:.2}",
            bf_inv.last_lag_samples()
        );
    }

    #[test]
    fn raw_48k_nyquist_rail_clip_triggers_failover_despite_fir_attenuation() {
        use crate::apm::Decimator48To16;

        let mut dec_l = Decimator48To16::new(48_000);
        let mut dec_r = Decimator48To16::new(48_000);
        let mut bf = DualMicBeamformer::new(SPATIAL_SAMPLE_RATE);
        let mut acc_l = Vec::new();
        let mut acc_r = Vec::new();
        let mut out = [0i16; 320];

        // 48 kHz stereo: DMIC1 stuck oscillating at Nyquist (+32767 / -32768 -> heavily attenuated
        // by 63-tap Kaiser FIR!), DMIC2 carries healthy 700 Hz speech tone.
        let mut buf48 = vec![0i16; 960 * 2];
        for period in 0..40 {
            let mut raw_c0 = 0usize;
            let mut raw_c1 = 0usize;
            for i in 0..960 {
                let n = period * 960 + i;
                let s0 = if n % 2 == 0 { 32_767i16 } else { -32_768i16 };
                let s1 = ((2.0 * PI * 700.0 * n as f32 / 48_000.0).sin() * 8_000.0) as i16;
                if s0.unsigned_abs() >= 32_760 {
                    raw_c0 += 1;
                }
                if s1.unsigned_abs() >= 32_760 {
                    raw_c1 += 1;
                }
                buf48[i * 2] = s0;
                buf48[i * 2 + 1] = s1;
            }
            dec_l.push_interleaved_channel_i16(&buf48, 2, 0, &mut acc_l);
            dec_r.push_interleaved_channel_i16(&buf48, 2, 1, &mut acc_r);
            while acc_l.len() >= 320 && acc_r.len() >= 320 {
                bf.note_raw_clip_counts(raw_c0, raw_c1, 960);
                bf.process_stereo_16k_into(&acc_l[..320], &acc_r[..320], &mut out);
                acc_l.drain(..320);
                acc_r.drain(..320);
            }
        }
        assert_eq!(
            bf.health(),
            MicArrayHealth::RightFallback,
            "raw 48 kHz Nyquist alternating rail failure on DMIC1 must trigger RightFallback even after FIR attenuation"
        );
    }

    #[test]
    fn sudden_directional_noise_reacquire_never_locks_raw_steering_onto_hood() {
        use crate::virtual_room::VirtualSpatialKitchen;

        let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
        let mut bf = DualMicBeamformer::new(SPATIAL_SAMPLE_RATE);
        let mut lcg_quiet_l = Lcg(0xAA01_0001);
        let mut lcg_quiet_r = Lcg(0xBB02_0002);
        let mut left = [0i16; 320];
        let mut right = [0i16; 320];
        let mut out = [0i16; 320];

        bf.set_external_speech_active(false);
        bf.set_playback_active(false);

        // 1. 1.0 s (50 frames) of quiet ambient room noise.
        for _ in 0..50 {
            for i in 0..320 {
                left[i] = (lcg_quiet_l.next_f32() * 55.0) as i16;
                right[i] = (lcg_quiet_r.next_f32() * 55.0) as i16;
            }
            bf.process_stereo_16k_into(&left, &right, &mut out);
        }

        // 2. Sudden loud stationary directional range hood at -55° for 3.0 s (150 frames =
        //    750 hops > 375 STATIONARY_REACQUIRE_HOPS) with zero human speech.
        let sr = SPATIAL_SAMPLE_RATE as usize;
        let hood_mono = kitchen.synth_range_hood(sr * 3, 0xCC03_0003, 0.08);
        let (hood_l_f, hood_r_f) = kitchen.place_point_source(&hood_mono, -55.0);
        let mut saw_reacquire_reset = false;
        let mut min_hops_post_reacquire = u32::MAX;
        let mut post_reacquire_blocks = 0usize;
        for blk in 0..150 {
            let base = blk * 320;
            for i in 0..320 {
                left[i] = (hood_l_f[base + i] * 32_768.0).round().clamp(-32768.0, 32767.0) as i16;
                right[i] = (hood_r_f[base + i] * 32_768.0).round().clamp(-32768.0, 32767.0) as i16;
            }
            bf.process_stereo_16k_into(&left, &right, &mut out);
            let hops = bf.processor().noise_hops_learned();
            // After 1.5 s (blk >= 75), stationary reacquisition resets `noise_hops_learned` and
            // must hold `smoothed_lag` at broadside across the entire 20-hop MVDR relearn window
            // AND steady state afterward.
            if blk >= 74 && hops < 50 {
                saw_reacquire_reset = true;
            }
            if saw_reacquire_reset {
                min_hops_post_reacquire = min_hops_post_reacquire.min(hops);
                post_reacquire_blocks += 1;
                assert!(
                    bf.last_lag_samples().abs() < 0.25,
                    "stationary directional hood reacquisition must never lock raw steering onto hood at blk {blk} (hops={hops}), got lag={:.2}",
                    bf.last_lag_samples()
                );
            }
        }
        assert!(
            saw_reacquire_reset && min_hops_post_reacquire < 20 && post_reacquire_blocks >= 25,
            "expected stationary reacquisition window (hops < 20) followed by MVDR steady state; min_hops={min_hops_post_reacquire}, blocks={post_reacquire_blocks}"
        );
    }

    #[test]
    fn playback_steering_with_trained_hood_rejects_inverted_polarity_sidelobe() {
        let mut bf = DualMicBeamformer::new(SPATIAL_SAMPLE_RATE);
        let mut lcg_hood = Lcg(0xDD04_0004);
        let delay = 5usize;
        let hood_seq: Vec<f32> = (0..(20 * 320 + delay)).map(|_| lcg_hood.next_f32()).collect();
        let mut left = [0i16; 320];
        let mut right = [0i16; 320];
        let mut out = [0i16; 320];

        // 1. Train directional range hood (`noise_is_directional = true`) for 400 ms.
        bf.set_external_speech_active(false);
        bf.set_playback_active(false);
        for blk in 0..20 {
            let base = blk * 320;
            for i in 0..320 {
                left[i] = (hood_seq[base + i + delay] * 1_200.0).clamp(-32768.0, 32767.0) as i16;
                right[i] = (hood_seq[base + i] * 1_200.0).clamp(-32768.0, 32767.0) as i16;
            }
            bf.process_stereo_16k_into(&left, &right, &mut out);
        }

        // 2. Active playback + speech (`estimate_gcc_phat_512(false, true)`) with 8-bin
        //    inverted-polarity narrowband speech must refuse positive sidelobes (`±6.5`).
        bf.set_external_speech_active(true);
        bf.set_playback_active(true);
        for blk in 0..25 {
            for j in 0..320 {
                let n = (blk * 320 + j) as f32;
                let mut v = 0.0f32;
                for k in 16..=23 {
                    v += (2.0 * PI * (k as f32 * 62.5) * n / 16_000.0 + k as f32 * 0.37).sin();
                }
                let s = (v * 1_800.0).round().clamp(-32768.0, 32767.0) as i16;
                left[j] = s;
                right[j] = s.saturating_neg();
            }
            bf.process_stereo_16k_into(&left, &right, &mut out);
            assert!(
                bf.last_lag_samples().abs() < 0.1,
                "playback steering must reject inverted-polarity positive sidelobe at blk {blk}, got lag={:.2}",
                bf.last_lag_samples()
            );
        }
    }

    #[test]
    fn normal_mvdr_speech_steering_with_trained_hood_rejects_inverted_polarity_sidelobe() {
        let mut bf = DualMicBeamformer::new(SPATIAL_SAMPLE_RATE);
        let delay = 5usize;
        let mut lcg_hood = Lcg(0x1337_5AFE_9999_AAAA);
        let hood_seq: Vec<f32> = (0..(20 * 320 + delay)).map(|_| lcg_hood.next_f32()).collect();
        let mut left = [0i16; 320];
        let mut right = [0i16; 320];
        let mut out = [0i16; 320];

        bf.set_external_speech_active(false);
        bf.set_playback_active(false);
        for blk in 0..20 {
            let base = blk * 320;
            for i in 0..320 {
                left[i] = (hood_seq[base + i + delay] * 1_200.0).clamp(-32768.0, 32767.0) as i16;
                right[i] = (hood_seq[base + i] * 1_200.0).clamp(-32768.0, 32767.0) as i16;
            }
            bf.process_stereo_16k_into(&left, &right, &mut out);
        }

        // Normal non-playback MVDR speech steering (`subtract_noise=true, exclude_noise=true`).
        bf.set_external_speech_active(true);
        bf.set_playback_active(false);
        for blk in 0..25 {
            for j in 0..320 {
                let n = (blk * 320 + j) as f32;
                let mut v = 0.0f32;
                for k in 16..=23 {
                    v += (2.0 * PI * (k as f32 * 62.5) * n / 16_000.0 + k as f32 * 0.37).sin();
                }
                let s = (v * 2_400.0).round().clamp(-32768.0, 32767.0) as i16;
                left[j] = s;
                right[j] = s.saturating_neg();
            }
            bf.process_stereo_16k_into(&left, &right, &mut out);
            assert!(
                bf.last_lag_samples().abs() < 0.1,
                "normal MVDR steering must reject inverted-polarity positive sidelobe at blk {blk}, got lag={:.2}",
                bf.last_lag_samples()
            );
        }
    }
}
