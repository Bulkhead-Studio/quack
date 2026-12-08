// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! On-device WhisperWake wake-word enrollment: quality validation, Whisper-mel consistency check,
//! MAP logistic `.qwake` probe compilation against `NegativeEmbeddingBank`, localized OSS Quack
//! presets, and atomic `<state_dir>/wakewords/<id>.qwake` persistence.

use std::f32::consts::PI;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::SAMPLE_RATE;
use crate::engine::{WakeEngineKind, WakeModelMeta};
use crate::whisper_wake::{
    ADAPT_NEG_BANK_MIN_MARGIN, NegativeEmbeddingBank, WHISPER_N_MELS, WHISPER_PYRAMID_BINS,
    WHISPER_WAKE_WINDOW_SAMPLES, WHISPER_WIN_MEL_FRAMES, WhisperMelExtractor, WhisperPhraseProbe,
    WhisperWakePack, WhisperWakeSyncEvaluator, solve_map_logreg,
};

/// Required takes per speaker voice enrollment pass.
pub const ENROLL_TAKES_REQUIRED: usize = 4;
/// Maximum household speaker voices folded into one custom `.qwake` probe (`+ Voice`).
pub const MAX_VOICE_CLUSTERS: usize = 3;

const MIN_TRIMMED_MS: usize = 450;
const MAX_TRIMMED_MS: usize = 2200;
const ENDPOINT_PAD_MS: usize = 100;
const FRAME_10MS_SAMPLES: usize = (SAMPLE_RATE as usize) / 100;
const CONSISTENCY_BINS: usize = 5;
const MIN_MEL_CONSISTENCY: f32 = 0.38;

/// Localized 1-tap Quack wake-word preset shown in Step 1 of the enrollment wizard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeEnrollPreset {
    pub language_code: String,
    pub language_label: String,
    pub phrase: String,
}

/// Returns up to 3 localized Quack presets matching the household's `[quack.locale] spoken_languages`
/// (clean public OSS ISO-639-1 lookup table; callers append a `"Custom"` option in UI).
pub fn localized_quack_presets(spoken_languages: &[String]) -> Vec<WakeEnrollPreset> {
    let mut out = Vec::new();
    let mut seen = Vec::new();
    for raw in spoken_languages {
        let code = normalize_iso_lang(raw);
        if code.is_empty() || seen.contains(&code) {
            continue;
        }
        seen.push(code.clone());
        out.push(preset_for_language(&code));
        if out.len() >= 3 {
            break;
        }
    }
    if out.is_empty() {
        out.push(preset_for_language("en"));
    }
    out
}

pub fn normalize_iso_lang(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .split(['-', '_'])
        .next()
        .unwrap_or("")
        .to_string()
}

pub fn preset_for_language(code: &str) -> WakeEnrollPreset {
    let (label, phrase) = match code {
        "en" => ("English", "Hey Quack"),
        "he" | "iw" => ("עברית", "היי קוואק"),
        "ru" => ("Русский", "Привет Квак"),
        "es" => ("Español", "Oye Quack"),
        "fr" => ("Français", "Dis Quack"),
        "de" => ("Deutsch", "Hey Quack"),
        "it" => ("Italiano", "Ehi Quack"),
        "pt" => ("Português", "Ei Quack"),
        "ar" => ("العربية", "هاي كواك"),
        "ja" => ("日本語", "ヘイクワック"),
        "zh" => ("中文", "你好 Quack"),
        "ko" => ("한국어", "헤이 쾃"),
        _ => ("Custom", "Hey Quack"),
    };
    WakeEnrollPreset {
        language_code: if code == "iw" { "he" } else { code }.to_string(),
        language_label: label.to_string(),
        phrase: phrase.to_string(),
    }
}

/// Deterministic enrollment take rejection reasons (each maps to a calm, jargon-free hint).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnrollRejectReason {
    TooQuiet,
    Clipped,
    TooShort,
    TooLong,
    RoomTooNoisy,
    Inconsistent,
}

impl EnrollRejectReason {
    pub fn user_hint(self) -> &'static str {
        match self {
            Self::TooQuiet => "A bit quiet — try speaking a little closer",
            Self::Clipped => "A little loud — step back slightly",
            Self::TooShort => "Try a short 2–3 word phrase (about 1 second)",
            Self::TooLong => "A little long — try saying it a bit quicker",
            Self::RoomTooNoisy => "Room is noisy right now — pause audio if you can",
            Self::Inconsistent => "That sounded different — let's redo this take",
        }
    }
}

/// Result of validating and endpoint-trimming one recorded take.
#[derive(Debug, Clone)]
pub struct ValidatedTake {
    pub pcm: Vec<i16>,
    pub duration_ms: usize,
    pub active_rms_dbfs: f32,
    pub snr_db: f32,
}

fn frame_rms_dbfs(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return -120.0;
    }
    let sum: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
    let rms = (sum / samples.len() as f64).sqrt() / 32768.0;
    if rms <= 1e-6 {
        -120.0
    } else {
        (20.0 * rms.log10()) as f32
    }
}

/// Measures ambient room noise floor in dBFS from pre-speech samples (clamped to `-80..-10`).
pub fn estimate_ambient_floor_dbfs(samples: &[i16]) -> f32 {
    if samples.len() < FRAME_10MS_SAMPLES {
        return -60.0;
    }
    let mut vals: Vec<f32> = samples
        .chunks_exact(FRAME_10MS_SAMPLES)
        .map(frame_rms_dbfs)
        .collect();
    vals.sort_by(|a, b| a.total_cmp(b));
    // 25th percentile resists brief clicks while tracking steady room hum.
    vals[vals.len() / 4].clamp(-80.0, -10.0)
}

/// Volume-invariant 5-bin temporal Whisper log-mel profile cosine similarity between two takes.
fn score_take_consistency_mel(ref_pcm: &[i16], cand_pcm: &[i16]) -> Option<f32> {
    let ext = WhisperMelExtractor::new();
    let (t_ref, mel_ref) = ext.extract_pcm(ref_pcm);
    let (t_cand, mel_cand) = ext.extract_pcm(cand_pcm);
    if t_ref < 6 || t_cand < 6 {
        return None;
    }
    let dur_ratio = (t_ref.min(t_cand) as f32) / (t_ref.max(t_cand) as f32);
    if dur_ratio < 0.45 {
        return Some(0.0);
    }
    let pool = |mel: &[f32], t_even: usize| -> Vec<f32> {
        let mut v = vec![0.0f32; CONSISTENCY_BINS * WHISPER_N_MELS];
        for b in 0..CONSISTENCY_BINS {
            let i0 = (b * t_even) / CONSISTENCY_BINS;
            let i1 = (((b + 1) * t_even) / CONSISTENCY_BINS)
                .max(i0 + 1)
                .min(t_even);
            let inv = 1.0 / ((i1 - i0) as f32);
            for m in 0..WHISPER_N_MELS {
                let mut acc = 0.0f32;
                let row = m * t_even;
                for t in i0..i1 {
                    acc += mel[row + t];
                }
                v[b * WHISPER_N_MELS + m] = acc * inv;
            }
        }
        let mean = v.iter().copied().sum::<f32>() / (v.len() as f32);
        for x in &mut v {
            *x -= mean;
        }
        let norm = v.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>().sqrt() as f32;
        if norm > 1e-6 {
            for x in &mut v {
                *x /= norm;
            }
        }
        v
    };
    let a = pool(&mel_ref, t_ref);
    let b = pool(&mel_cand, t_cand);
    let dot: f64 = a
        .iter()
        .zip(b.iter())
        .map(|(&x, &y)| (x as f64) * (y as f64))
        .sum();
    Some(dot as f32)
}

/// Trims leading/trailing silence (100 ms pad) and enforces all 5 enrollment quality gates.
pub fn trim_and_validate_take(
    raw_pcm: &[i16],
    ambient_floor_dbfs: f32,
    reference_take: Option<&[i16]>,
) -> Result<ValidatedTake, EnrollRejectReason> {
    if ambient_floor_dbfs > -30.0 {
        return Err(EnrollRejectReason::RoomTooNoisy);
    }
    if raw_pcm.len() < FRAME_10MS_SAMPLES * 10 {
        return Err(EnrollRejectReason::TooShort);
    }

    // Clipping gate: >= 48 samples (3 ms) at near full-scale.
    let clipped_samples = raw_pcm.iter().filter(|&&s| s.unsigned_abs() >= 32_400).count();
    if clipped_samples >= 48 {
        return Err(EnrollRejectReason::Clipped);
    }

    let frame_levels: Vec<f32> = raw_pcm
        .chunks_exact(FRAME_10MS_SAMPLES)
        .map(frame_rms_dbfs)
        .collect();
    let peak_frame_db = frame_levels
        .iter()
        .copied()
        .fold(-120.0f32, f32::max);
    let snr_db = peak_frame_db - ambient_floor_dbfs;
    if peak_frame_db < -34.0 || snr_db < 10.0 {
        return Err(EnrollRejectReason::TooQuiet);
    }

    // Energy endpoint detection: active region above max(floor + 10 dB, peak - 18 dB).
    let onset_db = (ambient_floor_dbfs + 10.0).max(peak_frame_db - 18.0);
    let first = frame_levels
        .iter()
        .position(|&db| db >= onset_db)
        .ok_or(EnrollRejectReason::TooQuiet)?;
    let last = frame_levels
        .iter()
        .rposition(|&db| db >= onset_db)
        .ok_or(EnrollRejectReason::TooQuiet)?;

    let speech_ms = (last - first + 1) * 10;
    if speech_ms < MIN_TRIMMED_MS {
        return Err(EnrollRejectReason::TooShort);
    }
    if speech_ms > MAX_TRIMMED_MS {
        return Err(EnrollRejectReason::TooLong);
    }

    let pad_frames = ENDPOINT_PAD_MS / 10;
    let start_frame = first.saturating_sub(pad_frames);
    let end_frame = (last + 1 + pad_frames).min(frame_levels.len());
    let trimmed = raw_pcm[start_frame * FRAME_10MS_SAMPLES..end_frame * FRAME_10MS_SAMPLES].to_vec();
    let active_rms_dbfs = frame_rms_dbfs(
        &raw_pcm[first * FRAME_10MS_SAMPLES..(last + 1) * FRAME_10MS_SAMPLES],
    );
    if active_rms_dbfs < -38.0 {
        return Err(EnrollRejectReason::TooQuiet);
    }

    if let Some(ref_pcm) = reference_take {
        let consistency = score_take_consistency_mel(ref_pcm, &trimmed)
            .ok_or(EnrollRejectReason::Inconsistent)?;
        if consistency < MIN_MEL_CONSISTENCY {
            return Err(EnrollRejectReason::Inconsistent);
        }
    }

    Ok(ValidatedTake {
        duration_ms: (trimmed.len() * 1000) / SAMPLE_RATE as usize,
        pcm: trimmed,
        active_rms_dbfs,
        snr_db,
    })
}

/// Deterministic ~10 s synthetic multi-condition speech/kitchen negative clip for on-device
/// calibration and QA (zero extra fixture files on disk):
/// - 0..2 s: lower-pitch conversational speech formants
/// - 2..4 s: higher-pitch conversational speech formants + fricatives
/// - 4..6 s: rapid multi-talker overlapping syllables / kitchen babble
/// - 6..8 s: broadband running faucet water + range-hood fan rumble
/// - 8..10 s: sharp metallic dish clinks + cutlery clatter over distant speech
pub fn synthetic_kitchen_negative_pcm() -> Vec<i16> {
    let sr = SAMPLE_RATE as usize;
    let total = sr * 10;
    let mut out = Vec::with_capacity(total);
    let mut rng: u32 = 0x51A7_9E3D;
    let mut pink_lp = 0.0f32;
    let mut prev_noise = 0.0f32;
    let mut ph_a = 0.0f32;
    let mut ph_b = 0.0f32;
    let mut ph_f1 = 0.0f32;
    let mut ph_f2 = 0.0f32;
    let mut ph_f3 = 0.0f32;
    let inv_sr = 1.0 / SAMPLE_RATE as f32;

    for i in 0..total {
        let t = i as f32 * inv_sr;
        rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
        let white = ((rng >> 16) as i16) as f32 / 32768.0;
        pink_lp = pink_lp * 0.92 + white * 0.08;
        let fric = (white - prev_noise) * 0.5;
        prev_noise = white;

        let seg = i / (sr * 2);
        let s = match seg {
            0 => {
                let f0 = 125.0 + 18.0 * (2.0 * PI * 1.1 * t).sin();
                let f1 = 520.0 + 210.0 * (2.0 * PI * 2.3 * t).sin();
                let f2 = 1480.0 + 520.0 * (2.0 * PI * 1.7 * t).cos();
                let f3 = 2550.0 + 220.0 * (2.0 * PI * 0.9 * t).sin();
                ph_a += 2.0 * PI * f0 * inv_sr;
                ph_f1 += 2.0 * PI * f1 * inv_sr;
                ph_f2 += 2.0 * PI * f2 * inv_sr;
                ph_f3 += 2.0 * PI * f3 * inv_sr;
                let syl =
                    ((2.0 * PI * 3.8 * t).sin() + 0.35 * (2.0 * PI * 5.7 * t).sin()).max(0.0);
                let voice = 0.30 * ph_a.sin()
                    + 0.28 * ph_f1.sin()
                    + 0.22 * ph_f2.sin()
                    + 0.12 * ph_f3.sin();
                voice * syl * 0.42 + pink_lp * 0.12 + white * 0.03
            }
            1 => {
                let f0 = 255.0 + 38.0 * (2.0 * PI * 1.4 * t).sin();
                let f1 = 680.0 + 240.0 * (2.0 * PI * 2.9 * t).cos();
                let f2 = 1920.0 + 580.0 * (2.0 * PI * 2.1 * t).sin();
                let f3 = 3050.0 + 280.0 * (2.0 * PI * 1.3 * t).cos();
                ph_a += 2.0 * PI * f0 * inv_sr;
                ph_f1 += 2.0 * PI * f1 * inv_sr;
                ph_f2 += 2.0 * PI * f2 * inv_sr;
                ph_f3 += 2.0 * PI * f3 * inv_sr;
                let syl = (2.0 * PI * 4.3 * t).sin().max(0.0);
                let fric_gate = if (i % 3_680) < 420 { 1.0 } else { 0.0 };
                let voice = 0.28 * ph_a.sin()
                    + 0.26 * ph_f1.sin()
                    + 0.22 * ph_f2.sin()
                    + 0.14 * ph_f3.sin();
                voice * syl * 0.40 + fric * fric_gate * 0.22 + white * 0.03
            }
            2 => {
                let f0_a = 140.0 + 25.0 * (2.0 * PI * 2.2 * t).sin();
                let f0_b = 235.0 + 35.0 * (2.0 * PI * 2.7 * t).cos();
                let f1 = 610.0 + 260.0 * (2.0 * PI * 4.1 * t).sin();
                let f2 = 1680.0 + 640.0 * (2.0 * PI * 3.3 * t).cos();
                ph_a += 2.0 * PI * f0_a * inv_sr;
                ph_b += 2.0 * PI * f0_b * inv_sr;
                ph_f1 += 2.0 * PI * f1 * inv_sr;
                ph_f2 += 2.0 * PI * f2 * inv_sr;
                let syl_a = (2.0 * PI * 5.3 * t).sin().max(0.0);
                let syl_b = (2.0 * PI * 6.7 * t + 1.1).sin().max(0.0);
                let talk_a = (0.35 * ph_a.sin() + 0.30 * ph_f1.sin()) * syl_a;
                let talk_b = (0.32 * ph_b.sin() + 0.28 * ph_f2.sin()) * syl_b;
                (talk_a + talk_b) * 0.45 + fric * 0.08 + pink_lp * 0.14
            }
            3 => {
                let fan = 0.16 * (2.0 * PI * 60.0 * t).sin()
                    + 0.12 * (2.0 * PI * 120.0 * t).sin()
                    + 0.07 * (2.0 * PI * 240.0 * t).sin();
                let water_surge = 0.7 + 0.3 * (2.0 * PI * 0.85 * t).sin();
                fan + (white * 0.20 + pink_lp * 0.55 + fric * 0.14) * water_surge
            }
            _ => {
                let clink_pos = i % 6_400;
                let clink_env = if clink_pos < 960 {
                    (-(clink_pos as f32) / 190.0).exp()
                } else {
                    0.0
                };
                let clink_alt = (i / 6_400) % 2;
                let (c1, c2) = if clink_alt == 0 {
                    (2650.0, 4150.0)
                } else {
                    (3350.0, 5400.0)
                };
                let clink = clink_env
                    * (0.42 * (2.0 * PI * c1 * t).sin() + 0.28 * (2.0 * PI * c2 * t).sin());
                let bg_f0 = 175.0 + 22.0 * (2.0 * PI * 1.6 * t).sin();
                ph_a += 2.0 * PI * bg_f0 * inv_sr;
                ph_f1 += 2.0 * PI * (580.0 + 180.0 * (2.0 * PI * 2.5 * t).sin()) * inv_sr;
                let bg_syl = (2.0 * PI * 3.9 * t).sin().max(0.0);
                let bg = (0.26 * ph_a.sin() + 0.24 * ph_f1.sin()) * bg_syl * 0.28;
                clink + bg + white * 0.06
            }
        };
        out.push((s.clamp(-0.92, 0.92) * 32767.0) as i16);
    }
    out
}

/// Sanitizes a phrase or requested slug into a safe lowercase ASCII filename stem.
pub fn sanitize_wake_id(phrase: &str, language_hint: Option<&str>, existing_ids: &[String]) -> String {
    let ascii: String = phrase
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let collapsed: String = ascii
        .split('_')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("_");
    let base = if collapsed.len() >= 2 {
        collapsed
    } else {
        match language_hint.map(normalize_iso_lang).as_deref() {
            Some(lang) if !lang.is_empty() => format!("quack_{lang}"),
            _ => "quack_custom".to_string(),
        }
    };
    if !existing_ids.iter().any(|e| e.eq_ignore_ascii_case(&base)) {
        return base;
    }
    for n in 2..=99 {
        let cand = format!("{base}_{n}");
        if !existing_ids.iter().any(|e| e.eq_ignore_ascii_case(&cand)) {
            return cand;
        }
    }
    format!("{base}_custom")
}

fn validate_safe_wake_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    {
        return Err(format!("unsafe wake word id '{id}'"));
    }
    Ok(())
}

/// Compiles or refines a [`WhisperPhraseProbe`] directly from extracted temporal-pyramid
/// embeddings against `hard_neg_embs` and `neg_bank` using convex MAP logistic regression.
///
/// Returns `(probe, positive_median_score, negative_ceiling_score)`.
#[allow(clippy::too_many_arguments)]
pub fn compile_probe_from_embeddings(
    id: &str,
    phrase: &str,
    language_hint: Option<String>,
    pos_embs: &[Vec<f32>],
    hard_neg_embs: &[Vec<f32>],
    neg_bank: Option<&NegativeEmbeddingBank>,
    existing_probe: Option<&WhisperPhraseProbe>,
) -> Result<(WhisperPhraseProbe, f32, f32), String> {
    validate_safe_wake_id(id)?;
    let first = pos_embs
        .first()
        .ok_or_else(|| "no positive embeddings extracted from enrollment takes".to_string())?;
    let dims = first.len();
    if dims == 0 || pos_embs.iter().any(|e| e.len() != dims) {
        return Err("inconsistent positive embedding dimensions".into());
    }

    let (w_prior, b_prior, solve_thr, pos_weight, hard_neg_weight, neg_bank_weight, lam, max_iters) =
        if let Some(prev) = existing_probe.filter(|p| p.dims == dims) {
            (
                prev.weights.clone(),
                prev.bias,
                prev.threshold,
                4.0,
                8.0,
                80.0,
                10.0,
                45,
            )
        } else {
            (vec![0.0f32; dims], -2.0f32, 0.0f32, 6.0, 8.0, 50.0, 15.0, 50)
        };

    let (weights, bias) = solve_map_logreg(
        dims,
        &w_prior,
        b_prior,
        solve_thr,
        pos_embs,
        pos_weight,
        hard_neg_embs,
        hard_neg_weight,
        neg_bank,
        neg_bank_weight,
        lam,
        max_iters,
    )?;

    let score_vec = |x: &[f32]| -> f32 {
        let mut acc = bias as f64;
        for (&w, &v) in weights.iter().zip(x.iter()) {
            acc += (w as f64) * (v as f64);
        }
        acc as f32
    };

    let mut pos_scores: Vec<f32> = pos_embs.iter().map(|e| score_vec(e)).collect();
    pos_scores.sort_by(|a, b| a.total_cmp(b));
    let pos_med = pos_scores[pos_scores.len() / 2];

    let bank_max = neg_bank.map_or(f32::NEG_INFINITY, |nb| nb.max_score(&weights, bias));
    let hard_max = hard_neg_embs
        .iter()
        .filter(|e| e.len() == dims)
        .map(|e| score_vec(e))
        .fold(f32::NEG_INFINITY, f32::max);
    let neg_ceil = bank_max.max(hard_max);

    let threshold = if neg_ceil.is_finite() {
        let sep = pos_med - neg_ceil;
        if sep < 0.25 {
            return Err(
                "phrase sounded too similar to background speech — try a distinct 2–3 word phrase"
                    .into(),
            );
        }
        let min_safe = neg_ceil + ADAPT_NEG_BANK_MIN_MARGIN;
        let upper = (pos_med - 0.25).max(neg_ceil + 0.20);
        let midpoint = neg_ceil + 0.40 * sep;
        if upper >= min_safe {
            midpoint.clamp(min_safe, upper)
        } else {
            upper
        }
    } else {
        (pos_med - 0.35).max(0.25)
    };

    let normalized_lang = if id.eq_ignore_ascii_case("hey_quack") {
        None
    } else {
        language_hint
            .map(|l| normalize_iso_lang(&l))
            .filter(|l| !l.is_empty())
    };
    let probe = WhisperPhraseProbe {
        id: id.to_string(),
        phrase: phrase.trim().to_string(),
        language_hint: normalized_lang,
        dims,
        n_bins: WHISPER_PYRAMID_BINS,
        win_mel_frames: WHISPER_WIN_MEL_FRAMES,
        threshold,
        media_delta: 0.10,
        sens_delta: 0.25,
        bias,
        weights,
    };
    Ok((probe, pos_med, neg_ceil))
}

/// Encodes validated PCM takes through the installed `WhisperWakePack` encoder
/// (`extract_pyramid_windows` + `NegativeEmbeddingBank` + `solve_map_logreg`) to compile a
/// calibrated `.qwake` probe. Temporary padded PCM buffers are zeroed before returning.
pub fn compile_enrolled_qwake(
    id: &str,
    phrase: &str,
    language_hint: Option<String>,
    takes: &[&[i16]],
    pack: &WhisperWakePack,
    existing_probe: Option<&WhisperPhraseProbe>,
) -> Result<(WhisperPhraseProbe, f32, f32), String> {
    validate_safe_wake_id(id)?;
    if takes.is_empty() {
        return Err("no enrollment takes provided".into());
    }
    let mut eval = WhisperWakeSyncEvaluator::open(&pack.encoder_path, None, 4)?;
    let mut pos_embs: Vec<Vec<f32>> = Vec::new();
    let pad = 1_600usize; // 100 ms lead/trail silence matching live streaming alignment
    for take in takes {
        let mut padded = Vec::with_capacity(take.len() + 2 * pad);
        padded.resize(pad, 0);
        padded.extend_from_slice(take);
        padded.resize(padded.len() + pad, 0);
        let windows = eval.extract_embeddings(&padded);
        for s in &mut padded {
            *s = 0;
        }
        let windows = windows?;
        for (_, _, emb) in windows.into_iter().take(3) {
            pos_embs.push(emb);
        }
    }
    if pos_embs.is_empty() {
        return Err("could not extract Whisper embeddings from takes".into());
    }

    let neg_bank = pack
        .neg_bank_path
        .as_deref()
        .and_then(|p| NegativeEmbeddingBank::load(p).ok());

    let kitchen = synthetic_kitchen_negative_pcm();
    let mut hard_neg_embs: Vec<Vec<f32>> = Vec::new();
    for chunk in kitchen.chunks(WHISPER_WAKE_WINDOW_SAMPLES) {
        if chunk.len() >= 8_000
            && let Ok(wins) = eval.extract_embeddings(chunk)
        {
            for (_, _, emb) in wins {
                hard_neg_embs.push(emb);
            }
        }
    }

    compile_probe_from_embeddings(
        id,
        phrase,
        language_hint,
        &pos_embs,
        &hard_neg_embs,
        neg_bank.as_ref(),
        existing_probe,
    )
}

/// Atomically writes a checksummed `QWK1` `.qwake` probe to `path` via [`WhisperPhraseProbe::to_bytes`].
pub fn write_qwake(path: &Path, probe: &WhisperPhraseProbe) -> Result<(), String> {
    probe.save_atomic(path)
}

/// Atomically persists an enrolled WhisperWake `.qwake` probe to `<wakewords_dir>/<id>.qwake`,
/// clears any stale online-adapted override for `id`, and returns its [`WakeModelMeta`].
pub fn save_enrolled_qwake(
    wakewords_dir: &Path,
    probe: &WhisperPhraseProbe,
    encoder_path: &Path,
) -> Result<WakeModelMeta, String> {
    validate_safe_wake_id(&probe.id)?;
    std::fs::create_dir_all(wakewords_dir)
        .map_err(|e| format!("mkdir {}: {e}", wakewords_dir.display()))?;

    let qwake_path = wakewords_dir.join(format!("{}.qwake", probe.id));
    write_qwake(&qwake_path, probe)?;

    let adapted_dir = wakewords_dir.join("whisper-adapted");
    let adapted_path = adapted_dir.join(format!("{}.qwake", probe.id));
    if adapted_path.is_file() {
        let _ = std::fs::remove_file(&adapted_path);
    }

    let language_hint = if probe.id.eq_ignore_ascii_case("hey_quack") {
        None
    } else {
        probe.language_hint.clone()
    };
    Ok(WakeModelMeta {
        id: probe.id.clone(),
        phrase: probe.phrase.clone(),
        engine: WakeEngineKind::WhisperWake,
        path: encoder_path.to_path_buf(),
        cluster_paths: vec![qwake_path, adapted_path],
        language_hint,
        user_recorded: true,
        voice_clusters: 1,
        read_only: false,
    })
}

/// Inspects a checksummed `.qwake` WhisperWake probe into [`WakeModelMeta`].
pub fn inspect_qwake_entry(
    path: &Path,
    encoder_path: &Path,
    adapted_dir: Option<&Path>,
    user_recorded: bool,
    read_only: bool,
) -> Option<WakeModelMeta> {
    if path.extension().and_then(|e| e.to_str()) != Some("qwake") {
        return None;
    }
    let probe = WhisperPhraseProbe::load(path).ok()?;
    let id = {
        let raw = probe.id.trim().to_ascii_lowercase();
        if raw.is_empty() {
            path.file_stem()?.to_str()?.to_ascii_lowercase()
        } else {
            raw
        }
    };
    let language_hint = if id == "hey_quack" {
        None
    } else {
        probe.language_hint
    };
    let mut cluster_paths = vec![path.to_path_buf()];
    if let Some(ad) = adapted_dir {
        cluster_paths.push(ad.join(format!("{id}.qwake")));
    }
    Some(WakeModelMeta {
        id,
        phrase: probe.phrase,
        engine: WakeEngineKind::WhisperWake,
        path: encoder_path.to_path_buf(),
        cluster_paths,
        language_hint,
        user_recorded,
        voice_clusters: if user_recorded { 1 } else { 0 },
        read_only,
    })
}

/// Deletes a user-recorded WhisperWake probe (`<id>.qwake` + any adapted override) inside
/// `wakewords_dir`. Refuses any unsafe ID or path traversal.
pub fn delete_user_wakeword(wakewords_dir: &Path, id: &str) -> Result<bool, String> {
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    {
        return Err(format!("invalid wake word id '{id}'"));
    }
    let mut removed = false;
    let qwake_path = wakewords_dir.join(format!("{id}.qwake"));
    if qwake_path.is_file() {
        let _ = std::fs::remove_file(&qwake_path);
        removed = true;
    }
    let adapted_path = wakewords_dir.join("whisper-adapted").join(format!("{id}.qwake"));
    if adapted_path.is_file() {
        let _ = std::fs::remove_file(&adapted_path);
        removed = true;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_take(amp: f32, speech_ms: usize, freq0: f32, freq1: f32) -> Vec<i16> {
        let pad = SAMPLE_RATE as usize / 2; // 500 ms quiet lead & trail
        let n = (SAMPLE_RATE as usize * speech_ms) / 1000;
        let mut out = vec![8i16; pad];
        let mut phase = 0.0f32;
        for i in 0..n {
            let t = i as f32 / n as f32;
            let f = freq0 + (freq1 - freq0) * t;
            phase += 2.0 * PI * f / SAMPLE_RATE as f32;
            let s = (phase.sin() + 0.35 * (2.1 * phase).sin()) * 0.7 * amp;
            out.push((s * 32767.0).clamp(-32767.0, 32767.0) as i16);
        }
        out.extend(std::iter::repeat_n(8i16, pad));
        out
    }

    #[test]
    fn quality_gates_reject_quiet_clipped_short_noisy_inconsistent_and_accept_good_take() {
        let good = make_take(0.28, 900, 260.0, 880.0);
        let floor = estimate_ambient_floor_dbfs(&good[..8000]);
        let ok = trim_and_validate_take(&good, floor, None).expect("good take");
        assert!((900..=1200).contains(&ok.duration_ms), "dur={}", ok.duration_ms);

        // Matching take passes Whisper-mel consistency gate.
        let matching = make_take(0.25, 880, 268.0, 895.0);
        assert!(trim_and_validate_take(&matching, floor, Some(&ok.pcm)).is_ok());

        // Too quiet
        let quiet = make_take(0.005, 900, 260.0, 880.0);
        assert_eq!(
            trim_and_validate_take(&quiet, floor, None).unwrap_err(),
            EnrollRejectReason::TooQuiet
        );

        // Clipped
        let mut clipped = good.clone();
        for s in &mut clipped[9000..9200] {
            *s = 32767;
        }
        assert_eq!(
            trim_and_validate_take(&clipped, floor, None).unwrap_err(),
            EnrollRejectReason::Clipped
        );

        // Too short (< 450 ms)
        let short = make_take(0.28, 250, 260.0, 880.0);
        assert_eq!(
            trim_and_validate_take(&short, floor, None).unwrap_err(),
            EnrollRejectReason::TooShort
        );

        // Room too noisy
        assert_eq!(
            trim_and_validate_take(&good, -25.0, None).unwrap_err(),
            EnrollRejectReason::RoomTooNoisy
        );

        // Inconsistent take vs reference (completely inverted frequency sweep)
        let diff = make_take(0.28, 900, 3200.0, 700.0);
        assert_eq!(
            trim_and_validate_take(&diff, floor, Some(&ok.pcm)).unwrap_err(),
            EnrollRejectReason::Inconsistent
        );
    }

    #[test]
    fn localized_presets_and_qwake_enrollment_persistence() {
        let presets = localized_quack_presets(&["en".into(), "he".into(), "ru".into()]);
        assert_eq!(presets.len(), 3);
        assert_eq!(presets[0].phrase, "Hey Quack");
        assert_eq!(presets[1].phrase, "היי קוואק");
        assert_eq!(presets[2].phrase, "Привет Квак");

        let dir = std::env::temp_dir().join(format!("quack-enroll-qwake-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dims = 64;
        let norm = |mut v: Vec<f32>| -> Vec<f32> {
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            for x in &mut v {
                *x /= n + 1e-8;
            }
            v
        };
        let neg_rows: Vec<Vec<f32>> = (10..50)
            .map(|k| {
                let mut v = vec![0.0f32; dims];
                v[k] = 1.0;
                v
            })
            .collect();
        let bank = NegativeEmbeddingBank::from_embeddings(&neg_rows).unwrap();
        let speaker1: Vec<Vec<f32>> = (0..4)
            .map(|k| {
                let mut v = vec![0.0f32; dims];
                v[0] = 0.70 + 0.02 * k as f32;
                v[1] = 0.65 - 0.02 * k as f32;
                v[2] = 0.25;
                norm(v)
            })
            .collect();

        let (probe1, pos_med1, neg_ceil1) = compile_probe_from_embeddings(
            "quack_he",
            "היי קוואק",
            Some("he".into()),
            &speaker1,
            &[],
            Some(&bank),
            None,
        )
        .unwrap();
        assert!(pos_med1 > probe1.threshold, "pos_med={pos_med1} thr={}", probe1.threshold);
        assert!(
            neg_ceil1 + ADAPT_NEG_BANK_MIN_MARGIN - 1e-3 <= probe1.threshold,
            "neg_ceil={neg_ceil1} thr={}",
            probe1.threshold
        );

        let enc_path = dir.join("whisper-wake/tiny-encoder.int8.onnx");
        let meta1 = save_enrolled_qwake(&dir, &probe1, &enc_path).unwrap();
        assert_eq!(meta1.engine, WakeEngineKind::WhisperWake);
        assert_eq!(meta1.voice_clusters, 1);
        assert!(dir.join("quack_he.qwake").is_file());

        // Fold a second household speaker (+ Voice) onto the existing probe.
        let speaker2: Vec<Vec<f32>> = (0..4)
            .map(|k| {
                let mut v = vec![0.0f32; dims];
                v[0] = 0.55 + 0.02 * k as f32;
                v[1] = 0.45;
                v[3] = 0.68;
                norm(v)
            })
            .collect();
        let (probe2, _, _) = compile_probe_from_embeddings(
            "quack_he",
            "היי קוואק",
            Some("he".into()),
            &speaker2,
            &[],
            Some(&bank),
            Some(&probe1),
        )
        .unwrap();
        assert!(probe2.score_embedding(&speaker1[0]) > probe2.threshold);
        assert!(probe2.score_embedding(&speaker2[0]) > probe2.threshold);
        assert!(bank.max_score(&probe2.weights, probe2.bias) < probe2.threshold);

        let _ = save_enrolled_qwake(&dir, &probe2, &enc_path).unwrap();
        let inspected = inspect_qwake_entry(
            &dir.join("quack_he.qwake"),
            &enc_path,
            Some(&dir.join("whisper-adapted")),
            true,
            false,
        )
        .unwrap();
        assert_eq!(inspected.id, "quack_he");
        assert_eq!(inspected.phrase, "היי קוואק");
        assert_eq!(inspected.language_hint.as_deref(), Some("he"));
        assert_eq!(inspected.engine, WakeEngineKind::WhisperWake);

        assert!(delete_user_wakeword(&dir, "quack_he").unwrap());
        assert!(!dir.join("quack_he.qwake").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn synthetic_kitchen_negative_covers_10s() {
        let neg = synthetic_kitchen_negative_pcm();
        assert!(
            neg.len() >= SAMPLE_RATE as usize * 10,
            "expected >= 10 s synthetic kitchen negative clip, got {} samples",
            neg.len()
        );
        let seg_len = SAMPLE_RATE as usize * 2;
        for (idx, seg) in neg.chunks_exact(seg_len).enumerate() {
            let db = frame_rms_dbfs(seg);
            assert!(
                db > -32.0 && db < -4.0,
                "segment {idx} RMS out of realistic range: {db:.1} dBFS"
            );
        }
    }
}
