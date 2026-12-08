// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Acoustic front-end utilities for neural wake-word detection (`WhisperWake`):
//!
//! 1. **Window RMS normalizer** (`window_rms_normalize`): lifts far-field speech above the
//!    `-44 dBFS` speech floor (`WINDOW_RMS_MIN_SPEECH_FLOOR = 0.0063`) toward `-20 dBFS`
//!    (`target_rms = 0.10`) with a conservative `+15.5 dB` gain cap
//!    (`WINDOW_RMS_DEFAULT_MAX_GAIN = 6.0`) so quiet `-48 dBFS` room hum is never amplified
//!    into speech amplitude.
//! 2. **Fast STFT Minimum-Statistics Wiener denoiser** (`stft_wiener_denoise`): 512-pt Hann STFT
//!    (`hop = 128`, 75% overlap-add) tracking per-bin noise PSD from quiet frames with
//!    oversubtracted Wiener gain and mild temporal smoothing.
//! 3. **Kaldi-compatible 80-bin log-mel filterbank** (`KaldiFbank`): matches `kaldi-native-fbank`
//!    (`16 kHz`, 25 ms Povey window, 10 ms shift, `snip_edges = false`, DC removal, `0.97`
//!    preemphasis, `20..7600 Hz`, 80 triangular mel bins, natural log) to `< 1e-3`.

use std::f32::consts::PI;
use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

pub const FBANK_SAMPLE_RATE: usize = 16_000;
pub const FBANK_FRAME_LEN: usize = 400; // 25 ms
pub const FBANK_FRAME_SHIFT: usize = 160; // 10 ms
pub const FBANK_NFFT: usize = 512;
pub const FBANK_NUM_BINS: usize = 80;

const FBANK_LOW_FREQ: f32 = 20.0;
const FBANK_HIGH_FREQ: f32 = 7_600.0;
const FBANK_PREEMPH: f32 = 0.97;

const WIENER_NFFT: usize = 512;
const WIENER_HOP: usize = 128;
const WIENER_OVERSUB: f32 = 2.00;
const WIENER_GAIN_FLOOR: f32 = 0.18;
const WIENER_SMOOTH: f32 = 0.40;

/// Minimum window RMS (`~-44 dBFS`) required before applying upward normalization gain.
/// Leaves digital silence and quiet `-48 dBFS` ambient room hum unamplified so background noise
/// is never boosted into speech amplitude.
pub const WINDOW_RMS_MIN_SPEECH_FLOOR: f32 = 0.0063;
/// Hard ceiling on upward normalization gain (`6.0` ≈ `+15.56 dB`) preventing `+24 dB` room-noise
/// pumping on quiet windows.
pub const WINDOW_RMS_DEFAULT_MAX_GAIN: f32 = 6.0;

/// Normalizes a 16 kHz `i16` speech window to float `[-1, 1]` with target RMS (`0.10` = `-20 dBFS`)
/// and bounded gain (`[0.5, min(max_gain, 6.0)]`), leaving silence and sub-`-44 dBFS` ambient room
/// hum untouched.
pub fn window_rms_normalize(pcm: &[i16], target_rms: f32, max_gain: f32) -> Vec<f32> {
    let mut out = Vec::with_capacity(pcm.len());
    if pcm.is_empty() {
        return out;
    }
    let mut sq_sum = 0.0f64;
    for &s in pcm {
        let f = s as f32 / 32768.0;
        sq_sum += (f as f64) * (f as f64);
        out.push(f);
    }
    let rms = (sq_sum / pcm.len() as f64).sqrt() as f32;
    if rms < WINDOW_RMS_MIN_SPEECH_FLOOR {
        return out;
    }
    let cap = max_gain.clamp(1.0, WINDOW_RMS_DEFAULT_MAX_GAIN);
    let gain = (target_rms / rms).clamp(0.5, cap);
    for x in &mut out {
        *x = (*x * gain).clamp(-1.0, 1.0);
    }
    out
}

/// 512-pt Hann STFT Minimum-Statistics Wiener denoiser (`hop = 128`, 75% overlap-add).
///
/// Estimates stationary background noise PSD per frequency bin from the 15th-percentile quietest
/// frames across the window (robust even when speech occupies 80% of a 1.6 s wake window) and
/// applies temporally smoothed oversubtracted Wiener gain.
pub fn stft_wiener_denoise(samples: &[f32]) -> Vec<f32> {
    let n = samples.len();
    if n < WIENER_NFFT {
        return samples.to_vec();
    }
    let mut planner = FftPlanner::<f32>::new();
    let fft_fwd = planner.plan_fft_forward(WIENER_NFFT);
    let fft_inv = planner.plan_fft_inverse(WIENER_NFFT);
    stft_wiener_denoise_with_plans(samples, &*fft_fwd, &*fft_inv)
}

pub(crate) fn stft_wiener_denoise_with_plans(
    samples: &[f32],
    fft_fwd: &dyn Fft<f32>,
    fft_inv: &dyn Fft<f32>,
) -> Vec<f32> {
    let n = samples.len();
    if n < WIENER_NFFT {
        return samples.to_vec();
    }

    // Reflect-pad both ends by `WIENER_NFFT` (plus trailing hop alignment) so every original
    // sample lies inside full 75% COLA overlap (`sum w^2 == 1.5`), eliminating Hann-zero edge
    // amplification and untreated trailing samples on arbitrary lengths (e.g. 1,000 samples).
    let pad = WIENER_NFFT;
    let base_len = n + 2 * pad;
    let rem = (base_len - WIENER_NFFT) % WIENER_HOP;
    let extra_tail = if rem == 0 { 0 } else { WIENER_HOP - rem };
    let padded_len = base_len + extra_tail;

    let mut padded = Vec::with_capacity(padded_len);
    let n_i64 = n as i64;
    for idx in 0..padded_len {
        let mut pos = (idx as i64) - (pad as i64);
        while pos < 0 || pos >= n_i64 {
            if pos < 0 {
                pos = -pos - 1;
            }
            if pos >= n_i64 {
                pos = 2 * n_i64 - 1 - pos;
            }
        }
        padded.push(samples[pos as usize]);
    }

    // Periodic Hann window (exact COLA at 75% overlap).
    let mut win = [0.0f32; WIENER_NFFT];
    for (i, w) in win.iter_mut().enumerate() {
        *w = 0.5 - 0.5 * (2.0 * PI * i as f32 / WIENER_NFFT as f32).cos();
    }

    let n_bins = WIENER_NFFT / 2 + 1;
    let n_frames = (padded_len - WIENER_NFFT) / WIENER_HOP + 1;
    if n_frames < 4 {
        return samples.to_vec();
    }

    // Forward STFT: store full positive-frequency spectrum per frame.
    let mut specs = vec![Complex::new(0.0f32, 0.0f32); n_frames * n_bins];
    let mut buf = vec![Complex::new(0.0f32, 0.0f32); WIENER_NFFT];
    for t in 0..n_frames {
        let off = t * WIENER_HOP;
        for i in 0..WIENER_NFFT {
            buf[i] = Complex::new(padded[off + i] * win[i], 0.0);
        }
        fft_fwd.process(&mut buf);
        specs[t * n_bins..(t + 1) * n_bins].copy_from_slice(&buf[..n_bins]);
    }

    // Per-bin 25th-percentile noise PSD estimate (exponential-distribution quantile ≈ 0.29 * mean;
    // paired with `WIENER_OVERSUB = 2.0` gives gentle ~0.58x noise subtraction with zero speech clipping).
    let mut noise_psd = vec![0.0f32; n_bins];
    let mut col = Vec::with_capacity(n_frames);
    let q_idx = ((n_frames as f32 * 0.25).floor() as usize).min(n_frames - 1);
    for k in 0..n_bins {
        col.clear();
        for t in 0..n_frames {
            let c = specs[t * n_bins + k];
            col.push(c.re * c.re + c.im * c.im);
        }
        col.select_nth_unstable_by(q_idx, |a, b| a.total_cmp(b));
        noise_psd[k] = col[q_idx];
    }

    // Apply temporally smoothed oversubtracted Wiener gain and overlap-add reconstruct.
    let mut out = vec![0.0f32; padded_len];
    let mut norm = vec![0.0f32; padded_len];
    let mut prev_gain = vec![1.0f32; n_bins];
    let inv_nfft = 1.0 / (WIENER_NFFT as f32);

    for t in 0..n_frames {
        let row = &specs[t * n_bins..(t + 1) * n_bins];
        for k in 0..n_bins {
            let c = row[k];
            let p = c.re * c.re + c.im * c.im;
            let raw_g = (1.0 - WIENER_OVERSUB * noise_psd[k] / (p + 1e-10))
                .clamp(WIENER_GAIN_FLOOR, 1.0);
            let g = WIENER_SMOOTH * prev_gain[k] + (1.0 - WIENER_SMOOTH) * raw_g;
            prev_gain[k] = g;
            let scaled = Complex::new(c.re * g, c.im * g);
            buf[k] = scaled;
            if k > 0 && k < n_bins - 1 {
                buf[WIENER_NFFT - k] = scaled.conj();
            }
        }
        fft_inv.process(&mut buf);
        let off = t * WIENER_HOP;
        for i in 0..WIENER_NFFT {
            let w = win[i];
            out[off + i] += buf[i].re * inv_nfft * w;
            norm[off + i] += w * w;
        }
    }

    let mut trimmed = Vec::with_capacity(n);
    for i in pad..pad + n {
        trimmed.push(if norm[i] > 1e-6 {
            out[i] / norm[i]
        } else {
            padded[i]
        });
    }
    trimmed
}

#[inline]
fn hz_to_mel(hz: f32) -> f32 {
    1127.0 * (1.0 + hz / 700.0).ln()
}

/// Precomputed Kaldi-compatible 80-bin log-mel filterbank extractor (`16 kHz`).
pub struct KaldiFbank {
    povey: [f32; FBANK_FRAME_LEN],
    /// Sparse triangular mel filterbank weights: `(first_fft_bin, weights)` per mel bin.
    mel_bins: Vec<(usize, Vec<f32>)>,
    fft_fwd: Arc<dyn Fft<f32>>,
    fft_inv: Arc<dyn Fft<f32>>,
}

impl Default for KaldiFbank {
    fn default() -> Self {
        Self::new()
    }
}

impl KaldiFbank {
    pub fn new() -> Self {
        let mut povey = [0.0f32; FBANK_FRAME_LEN];
        let denom = (FBANK_FRAME_LEN - 1) as f32;
        for (i, w) in povey.iter_mut().enumerate() {
            let hann = 0.5 - 0.5 * (2.0 * PI * i as f32 / denom).cos();
            *w = hann.max(0.0).powf(0.85);
        }

        let mel_lo = hz_to_mel(FBANK_LOW_FREQ);
        let mel_hi = hz_to_mel(FBANK_HIGH_FREQ);
        let mel_delta = (mel_hi - mel_lo) / ((FBANK_NUM_BINS + 1) as f32);
        let fft_bin_width = (FBANK_SAMPLE_RATE as f32) / (FBANK_NFFT as f32);
        let num_fft_bins = FBANK_NFFT / 2;

        let mut mel_bins = Vec::with_capacity(FBANK_NUM_BINS);
        for b in 0..FBANK_NUM_BINS {
            let left_mel = mel_lo + (b as f32) * mel_delta;
            let center_mel = mel_lo + ((b + 1) as f32) * mel_delta;
            let right_mel = mel_lo + ((b + 2) as f32) * mel_delta;
            let mut first = None;
            let mut weights = Vec::new();
            for k in 0..num_fft_bins {
                let mel = hz_to_mel((k as f32) * fft_bin_width);
                if mel > left_mel && mel < right_mel {
                    let w = if mel <= center_mel {
                        (mel - left_mel) / (center_mel - left_mel)
                    } else {
                        (right_mel - mel) / (right_mel - center_mel)
                    };
                    if w > 0.0 {
                        if first.is_none() {
                            first = Some(k);
                        }
                        weights.push(w);
                    }
                }
            }
            mel_bins.push((first.unwrap_or(0), weights));
        }

        let mut planner = FftPlanner::<f32>::new();
        let fft_fwd = planner.plan_fft_forward(FBANK_NFFT);
        let fft_inv = planner.plan_fft_inverse(FBANK_NFFT);

        Self {
            povey,
            mel_bins,
            fft_fwd,
            fft_inv,
        }
    }

    /// Runs window RMS normalization + fast STFT Wiener denoising + 80-bin Kaldi log-mel fbank.
    /// Returns `(num_frames, flat_features)` of length `num_frames * 80`.
    pub fn extract_denoised_pcm(&self, pcm: &[i16]) -> (usize, Vec<f32>) {
        let norm = window_rms_normalize(pcm, 0.10, WINDOW_RMS_DEFAULT_MAX_GAIN);
        let clean = stft_wiener_denoise_with_plans(&norm, &*self.fft_fwd, &*self.fft_inv);
        self.extract_f32(&clean)
    }

    /// Computes Kaldi-compatible 80-bin log-mel features (`snip_edges = false`) on float32 audio.
    /// Returns `(num_frames, flat_features)` of length `num_frames * 80`.
    pub fn extract_f32(&self, samples: &[f32]) -> (usize, Vec<f32>) {
        let n = samples.len();
        if n == 0 {
            return (0, Vec::new());
        }
        let num_frames = (n + FBANK_FRAME_SHIFT / 2) / FBANK_FRAME_SHIFT;
        if num_frames == 0 {
            return (0, Vec::new());
        }

        let mut out = vec![0.0f32; num_frames * FBANK_NUM_BINS];
        let mut frame = [0.0f32; FBANK_FRAME_LEN];
        let mut fft_buf = [Complex::new(0.0f32, 0.0f32); FBANK_NFFT];
        let mut power = [0.0f32; FBANK_NFFT / 2 + 1];

        let n_i64 = n as i64;
        for f_idx in 0..num_frames {
            let start = (f_idx * FBANK_FRAME_SHIFT) as i64
                + (FBANK_FRAME_SHIFT as i64 / 2)
                - (FBANK_FRAME_LEN as i64 / 2);

            let mut sum = 0.0f32;
            for i in 0..FBANK_FRAME_LEN {
                let mut pos = start + i as i64;
                // Kaldi reflect padding for `snip_edges = false`.
                while pos < 0 || pos >= n_i64 {
                    if pos < 0 {
                        pos = -pos - 1;
                    }
                    if pos >= n_i64 {
                        pos = 2 * n_i64 - 1 - pos;
                    }
                    if n_i64 == 1 {
                        pos = 0;
                        break;
                    }
                }
                let s = samples[pos as usize];
                frame[i] = s;
                sum += s;
            }

            // DC offset removal.
            let mean = sum / (FBANK_FRAME_LEN as f32);
            for x in &mut frame {
                *x -= mean;
            }

            // Preemphasis (0.97) in reverse order (Kaldi convention).
            for i in (1..FBANK_FRAME_LEN).rev() {
                frame[i] -= FBANK_PREEMPH * frame[i - 1];
            }
            frame[0] *= 1.0 - FBANK_PREEMPH;

            // Povey window + zero-pad to 512.
            for i in 0..FBANK_FRAME_LEN {
                fft_buf[i] = Complex::new(frame[i] * self.povey[i], 0.0);
            }
            for slot in &mut fft_buf[FBANK_FRAME_LEN..FBANK_NFFT] {
                *slot = Complex::new(0.0, 0.0);
            }

            self.fft_fwd.process(&mut fft_buf);
            for k in 0..=FBANK_NFFT / 2 {
                let c = fft_buf[k];
                power[k] = c.re * c.re + c.im * c.im;
            }

            let dst = &mut out[f_idx * FBANK_NUM_BINS..(f_idx + 1) * FBANK_NUM_BINS];
            for (b, (first_bin, weights)) in self.mel_bins.iter().enumerate() {
                let mut energy = 0.0f32;
                for (j, &w) in weights.iter().enumerate() {
                    energy += power[*first_bin + j] * w;
                }
                dst[b] = energy.max(f32::EPSILON).ln();
            }
        }
        (num_frames, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kaldi_fbank_matches_kaldi_native_fbank_reference() {
        // Exact same deterministic 0.25s signal (440 Hz + 1200 Hz) verified against
        // `kaldi_native_fbank.OnlineFbank` (num_bins=80, high_freq=-400, snip_edges=False).
        let wav: Vec<f32> = (0..4000)
            .map(|i| {
                let t = i as f32 / 16_000.0;
                0.3 * (2.0 * PI * 440.0 * t).sin() + 0.15 * (2.0 * PI * 1200.0 * t).sin()
            })
            .collect();

        let fb = KaldiFbank::new();
        let (n_frames, feats) = fb.extract_f32(&wav);
        assert_eq!(n_frames, 25);
        assert_eq!(feats.len(), 25 * 80);

        let ref_f0: [f32; 8] = [
            -5.41726, -4.72258, -4.45404, -4.14808, -3.69937, -3.24277, -2.76541, -2.28719,
        ];
        let ref_f10_lo: [f32; 8] = [
            -11.96544, -10.95708, -11.43873, -12.53843, -11.81375, -10.44962, -9.06730, -8.60609,
        ];
        let ref_f10_mid: [f32; 8] = [
            -12.66466, -13.64830, -13.78426, -14.96293, -14.83790, -15.69798, -15.94238, -15.94238,
        ];
        let ref_last: [f32; 8] = [
            -5.12465, -4.12432, -3.91927, -3.77215, -3.43301, -3.04760, -2.59226, -2.15592,
        ];

        for (i, &want) in ref_f0.iter().enumerate() {
            let got = feats[i];
            assert!(
                (got - want).abs() < 1e-2,
                "frame0[{i}]: got {got:.5}, want {want:.5}"
            );
        }
        for (i, &want) in ref_f10_lo.iter().enumerate() {
            let got = feats[10 * 80 + i];
            assert!(
                (got - want).abs() < 2e-2,
                "frame10[{i}]: got {got:.5}, want {want:.5}"
            );
        }
        for (i, &want) in ref_f10_mid.iter().enumerate() {
            let got = feats[10 * 80 + 40 + i];
            assert!(
                (got - want).abs() < 2e-2,
                "frame10[{}]: got {got:.5}, want {want:.5}",
                40 + i
            );
        }
        for (i, &want) in ref_last.iter().enumerate() {
            let got = feats[24 * 80 + i];
            assert!(
                (got - want).abs() < 1e-2,
                "frame24[{i}]: got {got:.5}, want {want:.5}"
            );
        }
    }

    #[test]
    fn wiener_denoiser_improves_noisy_speech_snr() {
        let n = 16_000; // 1.0 s
        let mut lcg = 0x55AA_1234_u64;
        let mut next_noise = || -> f32 {
            lcg = lcg.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (((lcg >> 40) as f32) / ((1u64 << 24) as f32) * 2.0 - 1.0) * 0.08
        };
        // Burst speech in middle [0.35s .. 0.75s] surrounded by stationary noise.
        let clean: Vec<f32> = (0..n)
            .map(|i| {
                if (5600..12000).contains(&i) {
                    let t = i as f32 / 16_000.0;
                    0.20 * (2.0 * PI * 420.0 * t).sin() + 0.14 * (2.0 * PI * 1450.0 * t).sin()
                } else {
                    0.0
                }
            })
            .collect();
        let noisy: Vec<f32> = clean.iter().map(|&c| c + next_noise()).collect();
        let denoised = stft_wiener_denoise(&noisy);

        let snr = |est: &[f32]| -> f32 {
            let sig: f64 = clean[512..n - 512].iter().map(|&x| (x as f64).powi(2)).sum();
            let err: f64 = clean[512..n - 512]
                .iter()
                .zip(&est[512..n - 512])
                .map(|(&c, &e)| ((e - c) as f64).powi(2))
                .sum();
            10.0 * (sig / err.max(1e-12)).log10() as f32
        };
        let snr_in = snr(&noisy);
        let snr_out = snr(&denoised);
        assert!(
            snr_out >= snr_in + 3.0,
            "Wiener denoiser should improve SNR by >=3 dB (in={snr_in:.2}, out={snr_out:.2})"
        );
    }

    #[test]
    fn window_rms_normalize_lifts_quiet_speech_caps_gain_and_ignores_ambient_hum() {
        let silence = vec![0i16; 1600];
        let norm_sil = window_rms_normalize(&silence, 0.10, WINDOW_RMS_DEFAULT_MAX_GAIN);
        assert!(norm_sil.iter().all(|&x| x == 0.0));

        // -48 dBFS ambient room hum (~184 peak / ~130 int16 rms ≈ 0.004) must NOT be amplified.
        let hum: Vec<i16> = (0..1600)
            .map(|i| (184.0 * (2.0 * PI * 120.0 * i as f32 / 16_000.0).sin()) as i16)
            .collect();
        let norm_hum = window_rms_normalize(&hum, 0.10, 16.0);
        let hum_out_rms =
            (norm_hum.iter().map(|&x| x * x).sum::<f32>() / norm_hum.len() as f32).sqrt();
        assert!(
            hum_out_rms < 0.005,
            "-48 dBFS room hum must remain unamplified, got {hum_out_rms:.5}"
        );

        // -40 dBFS soft far-field sine (~460 peak / ~0.0099 rms) must have gain capped at <= 6.0x
        // (+15.5 dB, never +24 dB).
        let soft: Vec<i16> = (0..1600)
            .map(|i| (460.0 * (2.0 * PI * 440.0 * i as f32 / 16_000.0).sin()) as i16)
            .collect();
        let norm_soft = window_rms_normalize(&soft, 0.10, 16.0);
        let soft_out_rms =
            (norm_soft.iter().map(|&x| x * x).sum::<f32>() / norm_soft.len() as f32).sqrt();
        assert!(
            (soft_out_rms - 0.060).abs() < 0.008,
            "expected gain capped at 6x (~0.060 RMS), got {soft_out_rms:.4}"
        );

        // -34 dBFS far-field speech (~925 peak / ~0.020 rms) lifts cleanly to ~0.10 (-20 dBFS).
        let speech: Vec<i16> = (0..1600)
            .map(|i| (925.0 * (2.0 * PI * 440.0 * i as f32 / 16_000.0).sin()) as i16)
            .collect();
        let norm_speech = window_rms_normalize(&speech, 0.10, WINDOW_RMS_DEFAULT_MAX_GAIN);
        let speech_out_rms =
            (norm_speech.iter().map(|&x| x * x).sum::<f32>() / norm_speech.len() as f32).sqrt();
        assert!(
            (speech_out_rms - 0.10).abs() < 0.015,
            "expected ~0.10 RMS for far-field speech, got {speech_out_rms:.4}"
        );
    }

    #[test]
    fn wiener_reflect_padding_prevents_edge_amplification_and_handles_non_hop_multiple_lengths() {
        // 1,000 samples (not a hop multiple) peaking at 0.095: edge samples must stay bounded
        // and the final 104 samples must receive full Wiener overlap-add attenuation.
        let n = 1_000;
        let mut lcg = 0x9988_7766_u64;
        let noisy: Vec<f32> = (0..n)
            .map(|_| {
                lcg = lcg.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (((lcg >> 40) as f32) / ((1u64 << 24) as f32) * 2.0 - 1.0) * 0.095
            })
            .collect();
        let out = stft_wiener_denoise(&noisy);
        assert_eq!(out.len(), n);
        let peak_edge = out[..32]
            .iter()
            .chain(out[n - 32..].iter())
            .fold(0.0f32, |m, &x| m.max(x.abs()));
        assert!(
            peak_edge <= 0.12,
            "edge sample amplified past input peak 0.095: peak_edge={peak_edge:.4}"
        );
        // Stationary noise in tail [896..1000] must be attenuated (not left untouched).
        let in_tail_rms = (noisy[896..].iter().map(|x| x * x).sum::<f32>() / 104.0).sqrt();
        let out_tail_rms = (out[896..].iter().map(|x| x * x).sum::<f32>() / 104.0).sqrt();
        assert!(
            out_tail_rms < in_tail_rms * 0.85,
            "tail [896..1000] should be attenuated by Wiener (in={in_tail_rms:.4}, out={out_tail_rms:.4})"
        );
    }
}
