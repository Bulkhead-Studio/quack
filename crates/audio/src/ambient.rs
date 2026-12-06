// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Procedural zero-disk 48 kHz ambient soundscape synthesis and equal-power gapless loop buffers.
//!
//! Built cleanly for overnight/household sleep soundscapes without compressed short CDN loop seams
//! or hardcoded 1-hour cutoffs: [`AmbientSynth`] generates endless non-repeating noise/soundscapes,
//! and [`GaplessLoopClip`] crossfades arbitrary decoded PCM buffers across their wrap boundary with
//! a 500 ms equal-power `cos/sin` overlap splice.

use crate::player::Clip;
use crate::resample::resample_clip;
use crate::{Error, OUTPUT_RATE};
use std::f32::consts::{FRAC_PI_2, TAU};
use std::sync::Arc;

/// Built-in zero-disk ambient soundscape presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AmbientKind {
    WhiteNoise,
    PinkNoise,
    BrownNoise,
    Rain,
    Ocean,
    Fan,
    Fireplace,
}

impl AmbientKind {
    pub const ALL: [Self; 7] = [
        Self::WhiteNoise,
        Self::PinkNoise,
        Self::BrownNoise,
        Self::Rain,
        Self::Ocean,
        Self::Fan,
        Self::Fireplace,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            Self::WhiteNoise => "white_noise",
            Self::PinkNoise => "pink_noise",
            Self::BrownNoise => "brown_noise",
            Self::Rain => "rain",
            Self::Ocean => "ocean",
            Self::Fan => "fan",
            Self::Fireplace => "fireplace",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::WhiteNoise => "White Noise",
            Self::PinkNoise => "Pink Noise",
            Self::BrownNoise => "Brown Noise",
            Self::Rain => "Rain",
            Self::Ocean => "Ocean Waves",
            Self::Fan => "Fan",
            Self::Fireplace => "Fireplace",
        }
    }

    /// Match EN/HE/RU queries or canonical IDs into an [`AmbientKind`].
    pub fn from_str_fuzzy(query: &str) -> Option<Self> {
        let lower = query.trim().to_lowercase();
        if lower.is_empty() {
            return None;
        }
        if let Some(exact) = Self::ALL
            .iter()
            .copied()
            .find(|k| k.id() == lower || k.label().eq_ignore_ascii_case(&lower))
        {
            return Some(exact);
        }
        if lower.contains("pink") || lower.contains("ורוד") || lower.contains("розов") {
            return Some(Self::PinkNoise);
        }
        if lower.contains("brown")
            || lower.contains("brownian")
            || lower.contains("red noise")
            || lower.contains("חום")
            || lower.contains("коричнев")
        {
            return Some(Self::BrownNoise);
        }
        if lower.contains("white") || lower.contains("לבן") || lower.contains("бел") {
            return Some(Self::WhiteNoise);
        }
        if lower.contains("rain")
            || lower.contains("thunder")
            || lower.contains("storm")
            || lower.contains("גשם")
            || lower.contains("רעם")
            || lower.contains("дожд")
            || lower.contains("гром")
            || lower.contains("ливень")
        {
            return Some(Self::Rain);
        }
        if lower.contains("ocean")
            || lower.contains("wave")
            || lower.contains("surf")
            || lower.contains("sea")
            || lower.contains("אוקיינוס")
            || lower.contains("גלים")
            || lower.contains("ים")
            || lower.contains("океан")
            || lower.contains("волн")
            || lower.contains("мор")
        {
            return Some(Self::Ocean);
        }
        if lower.contains("fan")
            || lower.contains("מאוורר")
            || lower.contains("вентилятор")
        {
            return Some(Self::Fan);
        }
        if lower.contains("fireplace")
            || lower.contains("campfire")
            || lower.contains("hearth")
            || lower.contains("fire")
            || lower.contains("אח")
            || lower.contains("מדור")
            || lower.contains("камин")
            || lower.contains("кост")
            || lower.contains("огон")
        {
            return Some(Self::Fireplace);
        }
        if lower.contains("noise")
            || lower.contains("ambient")
            || lower.contains("sleep sound")
            || lower.contains("רעש")
            || lower.contains("шум")
        {
            return Some(Self::BrownNoise);
        }
        None
    }
}

/// Real-time endless procedural generator yielding mono float samples in i16 scale (`-32768..32767`).
#[derive(Debug, Clone)]
pub struct AmbientSynth {
    kind: AmbientKind,
    rate: f32,
    rng: u64,
    // Paul Kellet 7-stage pink-noise filter state
    b0: f32,
    b1: f32,
    b2: f32,
    b3: f32,
    b4: f32,
    b5: f32,
    b6: f32,
    // Brown leaky integrator + simple one-pole smoothers
    brown: f32,
    lp_hi: f32,
    lp_lo: f32,
    // Prime-ratio LFO phases (radians)
    phase1: f32,
    phase2: f32,
    // Fireplace crackle / droplet transient state
    crackle_env: f32,
    crackle_lp: f32,
    // Soft click-free fade-in
    attack_done: usize,
    attack_len: usize,
}

impl AmbientSynth {
    pub fn new(kind: AmbientKind, sample_rate: u32) -> Self {
        let rate = sample_rate.max(8_000) as f32;
        let seed = 0x9E37_79B9_7F4A_7C15u64
            ^ ((kind as u64 + 1).wrapping_mul(0xBF58_476D_1CE4_E5B9));
        Self {
            kind,
            rate,
            rng: seed.max(1),
            b0: 0.0,
            b1: 0.0,
            b2: 0.0,
            b3: 0.0,
            b4: 0.0,
            b5: 0.0,
            b6: 0.0,
            brown: 0.0,
            lp_hi: 0.0,
            lp_lo: 0.0,
            phase1: 0.0,
            phase2: 0.0,
            crackle_env: 0.0,
            crackle_lp: 0.0,
            attack_done: 0,
            attack_len: (rate * 0.25) as usize,
        }
    }

    pub const fn kind(&self) -> AmbientKind {
        self.kind
    }

    #[inline]
    fn next_u32(&mut self) -> u32 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        (x >> 32) as u32
    }

    #[inline]
    fn next_unit(&mut self) -> f32 {
        // [0.0, 1.0)
        (self.next_u32() as f32) * (1.0 / 4_294_967_296.0)
    }

    #[inline]
    fn next_bipolar(&mut self) -> f32 {
        self.next_unit() * 2.0 - 1.0
    }

    #[inline]
    fn pink_sample(&mut self, w: f32) -> f32 {
        self.b0 = 0.99886 * self.b0 + w * 0.0555179;
        self.b1 = 0.99332 * self.b1 + w * 0.0750759;
        self.b2 = 0.96900 * self.b2 + w * 0.1538520;
        self.b3 = 0.86650 * self.b3 + w * 0.3104856;
        self.b4 = 0.55000 * self.b4 + w * 0.5329522;
        self.b5 = -0.7616 * self.b5 - w * 0.0168980;
        let pink =
            (self.b0 + self.b1 + self.b2 + self.b3 + self.b4 + self.b5 + self.b6 + w * 0.5362)
                * 0.11;
        self.b6 = w * 0.115926;
        pink
    }

    /// Fill `out` with continuous non-repeating samples in i16 scale.
    pub fn fill(&mut self, out: &mut [f32]) {
        // Scaled around -18..-16 dBFS (~3_800..4_500 counts peak RMS) for calm sleep backgrounds.
        const TARGET_SCALE: f32 = 4_800.0;
        let inv_rate = 1.0 / self.rate;
        let crackle_decay = (-inv_rate / 0.012).exp();

        for s in out.iter_mut() {
            let w = self.next_bipolar();
            let raw = match self.kind {
                AmbientKind::WhiteNoise => {
                    // Gentle 10 kHz LPF prevents harsh tweeter sizzle at 48 kHz.
                    self.lp_hi = self.lp_hi + 0.62 * (w * 0.45 - self.lp_hi);
                    self.lp_hi
                }
                AmbientKind::PinkNoise => self.pink_sample(w) * 1.15,
                AmbientKind::BrownNoise => {
                    self.brown = ((self.brown + w * 0.028) * 0.996).clamp(-1.5, 1.5);
                    self.brown * 0.85
                }
                AmbientKind::Rain => {
                    let pink = self.pink_sample(w);
                    self.lp_lo = self.lp_lo + 0.08 * (pink - self.lp_lo);
                    let detail = pink - self.lp_lo * 0.4;
                    // Two prime-ratio slow swells (~7.7 s & ~11.2 s) -> non-repeating gusts.
                    self.phase1 = (self.phase1 + TAU * 0.13 * inv_rate).rem_euclid(TAU);
                    self.phase2 = (self.phase2 + TAU * 0.089 * inv_rate).rem_euclid(TAU);
                    let mod_env =
                        0.82 + 0.11 * self.phase1.sin() + 0.07 * self.phase2.sin();
                    // Occasional gentle patter droplets.
                    if self.next_unit() < 0.00045 {
                        self.crackle_env = (self.crackle_env + 0.22).min(0.45);
                    }
                    self.crackle_env *= crackle_decay;
                    detail * mod_env * 1.15 + w * self.crackle_env * 0.25
                }
                AmbientKind::Ocean => {
                    let pink = self.pink_sample(w);
                    self.brown = ((self.brown + w * 0.024) * 0.995).clamp(-1.4, 1.4);
                    // Prime surf swell (~9.1 s and ~14.1 s) shaping both depth and foam hiss.
                    self.phase1 = (self.phase1 + TAU * 0.11 * inv_rate).rem_euclid(TAU);
                    self.phase2 = (self.phase2 + TAU * 0.071 * inv_rate).rem_euclid(TAU);
                    let surf = ((self.phase1.sin() * 0.6 + self.phase2.sin() * 0.4) * 0.5 + 0.5)
                        .powf(1.5);
                    self.lp_hi += 0.22 * (pink - self.lp_hi);
                    self.brown * 0.55 + self.lp_hi * (0.28 + 0.85 * surf)
                }
                AmbientKind::Fan => {
                    let pink = self.pink_sample(w);
                    self.brown = ((self.brown + w * 0.020) * 0.994).clamp(-1.2, 1.2);
                    self.lp_lo += 0.05 * (pink - self.lp_lo);
                    self.phase1 = (self.phase1 + TAU * 0.17 * inv_rate).rem_euclid(TAU);
                    let blade = 0.95 + 0.05 * self.phase1.sin();
                    (self.brown * 0.55 + self.lp_lo * 0.65) * blade
                }
                AmbientKind::Fireplace => {
                    self.brown = ((self.brown + w * 0.022) * 0.994).clamp(-1.3, 1.3);
                    if self.next_unit() < 0.00028 {
                        self.crackle_env = (self.crackle_env + 0.55).min(0.8);
                    }
                    self.crackle_env *= crackle_decay;
                    self.crackle_lp += 0.35 * (w - self.crackle_lp);
                    self.brown * 0.72 + self.crackle_lp * self.crackle_env * 0.55
                }
            };

            let attack = if self.attack_done < self.attack_len {
                self.attack_done += 1;
                self.attack_done as f32 / self.attack_len.max(1) as f32
            } else {
                1.0
            };
            let scaled = (raw * TARGET_SCALE * attack).clamp(-16_000.0, 16_000.0);
            *s = if scaled.is_finite() { scaled } else { 0.0 };
        }
    }
}

/// Decoded PCM clip folded with a 500 ms equal-power `cos/sin` overlap crossfade so repeating
/// loops wrap without audible dips or boundary clicks.
#[derive(Debug, Clone)]
pub struct GaplessLoopClip {
    samples: Arc<[f32]>,
}

impl GaplessLoopClip {
    /// Fold `clip` (assumed at [`OUTPUT_RATE`], resampled to `sample_rate` if needed) with an
    /// equal-power overlap of up to 500 ms across tail->head.
    pub fn from_clip(clip: &Clip, sample_rate: u32) -> Result<Arc<Self>, Error> {
        if clip.samples.is_empty() {
            return Err(Error::Unsupported("ambient loop clip cannot be empty".into()));
        }
        let target_rate = sample_rate.max(1);
        let resampled;
        let mono: &[i16] = if target_rate == OUTPUT_RATE {
            &clip.samples
        } else {
            resampled = resample_clip(&clip.samples, OUTPUT_RATE, target_rate);
            &resampled
        };
        let raw: Vec<f32> = mono.iter().map(|&v| v as f32).collect();
        let fade = (target_rate as usize / 2).min(raw.len() / 3);
        let looped = if fade < 2 {
            raw
        } else {
            let loop_len = raw.len() - fade;
            let mut out = raw[..loop_len].to_vec();
            let denom = (fade - 1).max(1) as f32;
            for (i, slot) in out[..fade].iter_mut().enumerate() {
                let theta = FRAC_PI_2 * (i as f32 / denom);
                *slot = raw[loop_len + i] * theta.cos() + raw[i] * theta.sin();
            }
            out
        };
        Ok(Arc::new(Self {
            samples: Arc::from(looped),
        }))
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    pub fn samples(&self) -> &[f32] {
        &self.samples
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_ambient_presets_generate_finite_calm_levels_and_match_multilingual_queries() {
        assert_eq!(AmbientKind::from_str_fuzzy("play rain sounds"), Some(AmbientKind::Rain));
        assert_eq!(AmbientKind::from_str_fuzzy("רעש חום"), Some(AmbientKind::BrownNoise));
        assert_eq!(AmbientKind::from_str_fuzzy("белый шум"), Some(AmbientKind::WhiteNoise));
        assert_eq!(AmbientKind::from_str_fuzzy("океан"), Some(AmbientKind::Ocean));
        assert_eq!(AmbientKind::from_str_fuzzy("מאוורר"), Some(AmbientKind::Fan));
        assert_eq!(AmbientKind::from_str_fuzzy("fireplace"), Some(AmbientKind::Fireplace));
        assert_eq!(AmbientKind::from_str_fuzzy("pink noise"), Some(AmbientKind::PinkNoise));

        for kind in AmbientKind::ALL {
            let mut synth = AmbientSynth::new(kind, 48_000);
            let mut buf = vec![0.0f32; 48_000 * 2]; // 2 seconds continuous
            synth.fill(&mut buf);
            assert!(buf.iter().all(|s| s.is_finite() && s.abs() <= 16_000.0));
            let rms = (buf.iter().map(|&s| (s as f64).powi(2)).sum::<f64>() / buf.len() as f64)
                .sqrt();
            assert!(
                rms > 150.0 && rms < 6_000.0,
                "{:?} RMS {rms:.1} out of calm band",
                kind
            );
        }
    }

    #[test]
    fn gapless_loop_clip_equal_power_splice_preserves_continuity_and_energy() {
        // Generate 3 seconds of uncorrelated pink-like noise so cos^2 + sin^2 = 1 preserves RMS.
        let mut synth = AmbientSynth::new(AmbientKind::PinkNoise, OUTPUT_RATE);
        let mut raw = vec![0.0f32; OUTPUT_RATE as usize * 3];
        synth.fill(&mut raw);
        let pcm: Vec<i16> = raw.iter().map(|s| s.round() as i16).collect();
        let clip = Arc::new(Clip { samples: pcm });

        let loop_clip = GaplessLoopClip::from_clip(&clip, OUTPUT_RATE).unwrap();
        assert_eq!(loop_clip.len(), OUTPUT_RATE as usize * 3 - 24_000);

        let seam = &loop_clip.samples()[..24_000];
        let body = &loop_clip.samples()[48_000..72_000];
        let rms = |xs: &[f32]| {
            (xs.iter().map(|&s| (s as f64).powi(2)).sum::<f64>() / xs.len() as f64).sqrt()
        };
        let seam_rms = rms(seam);
        let body_rms = rms(body);
        let diff_ratio = (seam_rms - body_rms).abs() / body_rms.max(1.0);
        assert!(
            diff_ratio < 0.20,
            "equal-power splice must preserve RMS without dip/bump (seam={seam_rms:.1}, body={body_rms:.1})"
        );
    }
}
