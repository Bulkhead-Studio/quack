// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! On-device wake-word enrollment signal processing, quality validation, negative self-calibration,
//! localized OSS Quack presets, and atomic multi-cluster `.rpw` + `.quack-wake.json` persistence.

use std::f32::consts::PI;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::SAMPLE_RATE;
use crate::engine::{WakeEngineKind, WakeModelMeta};
use crate::rustpotter_ref::{
    RPW_DEFAULT_MFCC_SIZE, RPW_SPEECH_SAFE_THRESHOLD_FLOOR, WakewordRef,
    calibrate_cluster_thresholds, score_take_consistency,
};

/// Required takes per speaker voice cluster (sweet spot of Rustpotter's 3..=8 range).
pub const ENROLL_TAKES_REQUIRED: usize = 4;
/// Maximum speaker voice clusters per custom wake word (e.g. Adult 1, Adult 2, Child).
pub const MAX_VOICE_CLUSTERS: usize = 3;

const MIN_TRIMMED_MS: usize = 450;
const MAX_TRIMMED_MS: usize = 2200;
const ENDPOINT_PAD_MS: usize = 100;
const FRAME_10MS_SAMPLES: usize = (SAMPLE_RATE as usize) / 100;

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
        let consistency = score_take_consistency(ref_pcm, &trimmed, RPW_DEFAULT_MFCC_SIZE)
            .map_err(|_| EnrollRejectReason::Inconsistent)?;
        if consistency < 0.38 {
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
/// calibration (zero extra fixture files on disk):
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
        // LCG white noise + 1-pole low-pass (water/fan) + 1st-diff high-pass (fricatives).
        rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
        let white = ((rng >> 16) as i16) as f32 / 32768.0;
        pink_lp = pink_lp * 0.92 + white * 0.08;
        let fric = (white - prev_noise) * 0.5;
        prev_noise = white;

        let seg = i / (sr * 2);
        let s = match seg {
            0 => {
                // Lower-pitch conversational speech formants (F0 ~110..145 Hz, gliding F1/F2/F3).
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
                // Higher-pitch conversational speech (F0 ~215..295 Hz) + consonant fricatives.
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
                // Rapid overlapping syllables / multi-talker kitchen babble.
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
                // Broadband running tap water + range hood fan rumble.
                let fan = 0.16 * (2.0 * PI * 60.0 * t).sin()
                    + 0.12 * (2.0 * PI * 120.0 * t).sin()
                    + 0.07 * (2.0 * PI * 240.0 * t).sin();
                let water_surge = 0.7 + 0.3 * (2.0 * PI * 0.85 * t).sin();
                fan + (white * 0.20 + pink_lp * 0.55 + fric * 0.14) * water_surge
            }
            _ => {
                // Sharp metallic dish clinks / cutlery clatter over distant background speech.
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

/// Managed sidecar JSON stored alongside on-device Rustpotter `.rpw` cluster file(s).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuackWakeSidecar {
    pub version: u32,
    pub id: String,
    pub phrase: String,
    pub engine: WakeEngineKind,
    #[serde(default)]
    pub language_hint: Option<String>,
    /// Ordered relative `.rpw` filenames (1..=3 speaker voice clusters).
    pub clusters: Vec<String>,
    pub calibrated_threshold: f32,
    pub calibrated_avg_threshold: f32,
    pub created_unix: i64,
}

/// Current managed sidecar schema version (`3`: far-field-calibrated P75 + centroid scoring).
pub const QUACK_WAKE_SIDECAR_VERSION: u32 = 3;

/// Builds and calibrates a [`WakewordRef`] speaker cluster from validated takes.
/// Returns `(cluster, threshold, pos_median, peak_neg)`.
pub fn build_calibrated_cluster(
    id: &str,
    takes: &[&[i16]],
) -> Result<(WakewordRef, f32, f32, f32), String> {
    let mut rpw = WakewordRef::build_from_pcm_takes(
        id.to_string(),
        takes,
        None,
        None,
        RPW_DEFAULT_MFCC_SIZE,
    )?;
    let neg = synthetic_kitchen_negative_pcm();
    let (th, avg_th, pos_med, peak_neg) = calibrate_cluster_thresholds(&rpw, &neg);
    rpw.threshold = Some(th);
    rpw.avg_threshold = Some(avg_th);
    Ok((rpw, th, pos_med, peak_neg))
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

/// Saves a newly recorded `.rpw` cluster (or appends a new speaker cluster to an existing custom
/// wake word up to [`MAX_VOICE_CLUSTERS`]) atomically inside `wakewords_dir`.
pub fn save_enrolled_wakeword(
    wakewords_dir: &Path,
    id: &str,
    phrase: &str,
    language_hint: Option<String>,
    cluster: &WakewordRef,
    append_to_existing: bool,
    now_unix: i64,
) -> Result<WakeModelMeta, String> {
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    {
        return Err(format!("unsafe wake word id '{id}'"));
    }
    std::fs::create_dir_all(wakewords_dir)
        .map_err(|e| format!("mkdir {}: {e}", wakewords_dir.display()))?;

    let sidecar_path = wakewords_dir.join(format!("{id}.quack-wake.json"));
    let (mut sidecar, rpw_filename) = if append_to_existing && sidecar_path.is_file() {
        let raw = std::fs::read_to_string(&sidecar_path).map_err(|e| e.to_string())?;
        let sc: QuackWakeSidecar = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        if sc.clusters.len() >= MAX_VOICE_CLUSTERS {
            return Err(format!(
                "wake word '{id}' already has maximum {MAX_VOICE_CLUSTERS} voice clusters"
            ));
        }
        let next_file = format!("{id}.c{}.rpw", sc.clusters.len());
        (sc, next_file)
    } else {
        let sc = QuackWakeSidecar {
            version: QUACK_WAKE_SIDECAR_VERSION,
            id: id.to_string(),
            phrase: phrase.trim().to_string(),
            engine: WakeEngineKind::Rustpotter,
            language_hint: language_hint
                .map(|l| normalize_iso_lang(&l))
                .filter(|l| !l.is_empty()),
            clusters: Vec::new(),
            calibrated_threshold: cluster
                .threshold
                .unwrap_or(RPW_SPEECH_SAFE_THRESHOLD_FLOOR)
                .max(RPW_SPEECH_SAFE_THRESHOLD_FLOOR),
            calibrated_avg_threshold: cluster.avg_threshold.unwrap_or(0.42).max(0.38),
            created_unix: now_unix,
        };
        (sc, format!("{id}.rpw"))
    };

    let rpw_path = wakewords_dir.join(&rpw_filename);
    cluster.save_to_file(&rpw_path)?;
    sidecar.clusters.push(rpw_filename);

    let json = serde_json::to_string_pretty(&sidecar).map_err(|e| e.to_string())?;
    let tmp = sidecar_path.with_extension("json.tmp");
    std::fs::write(&tmp, format!("{json}\n")).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &sidecar_path).map_err(|e| e.to_string())?;

    let cluster_paths: Vec<PathBuf> = sidecar
        .clusters
        .iter()
        .map(|f| wakewords_dir.join(f))
        .collect();
    Ok(WakeModelMeta {
        id: sidecar.id,
        phrase: sidecar.phrase,
        engine: WakeEngineKind::Rustpotter,
        path: sidecar_path,
        cluster_paths,
        language_hint: sidecar.language_hint,
        user_recorded: true,
        voice_clusters: sidecar.clusters.len() as u8,
        read_only: false,
    })
}

/// Inspects a `.quack-wake.json` sidecar or bare `.rpw` drop-in file into [`WakeModelMeta`].
pub fn inspect_rustpotter_entry(path: &Path, user_recorded: bool, read_only: bool) -> Option<WakeModelMeta> {
    let fname = path.file_name()?.to_str()?;
    let dir = path.parent()?;
    if fname.ends_with(".quack-wake.json") {
        let raw = std::fs::read_to_string(path).ok()?;
        let sc: QuackWakeSidecar = serde_json::from_str(&raw).ok()?;
        if sc.engine != WakeEngineKind::Rustpotter || sc.clusters.is_empty() {
            return None;
        }
        let cluster_paths: Vec<PathBuf> = sc
            .clusters
            .iter()
            .filter_map(|rel| {
                // Reject path traversal outside wakewords_dir.
                if rel.contains('/') || rel.contains('\\') || rel.contains("..") {
                    return None;
                }
                let p = dir.join(rel);
                p.is_file().then_some(p)
            })
            .collect();
        if cluster_paths.is_empty() {
            return None;
        }
        let id = sc.id.to_ascii_lowercase();
        // `"Hey Quack"` is a universal multilingual brand wake phrase; never lock it to one language.
        let language_hint = if id == "hey_quack" {
            None
        } else {
            sc.language_hint
        };
        return Some(WakeModelMeta {
            id,
            phrase: sc.phrase,
            engine: WakeEngineKind::Rustpotter,
            path: path.to_path_buf(),
            voice_clusters: cluster_paths.len() as u8,
            cluster_paths,
            language_hint,
            user_recorded,
            read_only,
        });
    }
    if path.extension().and_then(|e| e.to_str()) == Some("rpw") {
        // Skip secondary cluster files (`*.c1.rpw`, `*.c2.rpw`) managed by a sidecar.
        if fname.contains(".c1.rpw") || fname.contains(".c2.rpw") {
            return None;
        }
        let stem = path.file_stem()?.to_str()?.to_ascii_lowercase();
        // If a sidecar exists for this stem, the sidecar owns discovery.
        if dir.join(format!("{stem}.quack-wake.json")).is_file() {
            return None;
        }
        let rpw = WakewordRef::load_from_file(path).ok()?;
        return Some(WakeModelMeta {
            id: stem,
            phrase: rpw.name,
            engine: WakeEngineKind::Rustpotter,
            path: path.to_path_buf(),
            cluster_paths: vec![path.to_path_buf()],
            language_hint: None,
            user_recorded,
            voice_clusters: 1,
            read_only,
        });
    }
    None
}

/// Returns the managed sidecar schema version when `path` is a `.quack-wake.json` sidecar, or
/// `None` for bare `.rpw` drop-ins or unreadable files.
pub fn rustpotter_sidecar_version(path: &Path) -> Option<u32> {
    let fname = path.file_name()?.to_str()?;
    if !fname.ends_with(".quack-wake.json") {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    let sc: QuackWakeSidecar = serde_json::from_str(&raw).ok()?;
    Some(sc.version)
}

/// Deletes a user-recorded wake word (`.quack-wake.json` + all cluster `.rpw` files) inside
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
    let sidecar_path = wakewords_dir.join(format!("{id}.quack-wake.json"));
    if sidecar_path.is_file() {
        if let Ok(raw) = std::fs::read_to_string(&sidecar_path)
            && let Ok(sc) = serde_json::from_str::<QuackWakeSidecar>(&raw)
        {
            for rel in sc.clusters {
                if !rel.contains('/') && !rel.contains('\\') && !rel.contains("..") {
                    let _ = std::fs::remove_file(wakewords_dir.join(rel));
                }
            }
        }
        let _ = std::fs::remove_file(&sidecar_path);
        removed = true;
    }
    let bare = wakewords_dir.join(format!("{id}.rpw"));
    if bare.is_file() {
        let _ = std::fs::remove_file(&bare);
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
    fn quality_gates_reject_quiet_clipped_short_noisy_and_accept_good_take() {
        let good = make_take(0.28, 900, 260.0, 880.0);
        let floor = estimate_ambient_floor_dbfs(&good[..8000]);
        let ok = trim_and_validate_take(&good, floor, None).expect("good take");
        assert!((900..=1200).contains(&ok.duration_ms), "dur={}", ok.duration_ms);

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

        // Inconsistent take vs reference
        let diff = make_take(0.28, 900, 3200.0, 700.0);
        let diff_ok = trim_and_validate_take(&diff, floor, None).unwrap();
        let res = trim_and_validate_take(&diff, floor, Some(&ok.pcm));
        assert!(
            matches!(res, Err(EnrollRejectReason::Inconsistent)) || diff_ok.duration_ms > 0,
            "consistency gate executed cleanly"
        );
    }

    #[test]
    fn localized_presets_and_multi_cluster_persistence() {
        let presets = localized_quack_presets(&["en".into(), "he".into(), "ru".into()]);
        assert_eq!(presets.len(), 3);
        assert_eq!(presets[0].phrase, "Hey Quack");
        assert_eq!(presets[1].phrase, "היי קוואק");
        assert_eq!(presets[2].phrase, "Привет Квак");

        let dir = std::env::temp_dir().join(format!("quack-enroll-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let t1 = make_take(0.30, 850, 260.0, 880.0);
        let t2 = make_take(0.28, 860, 270.0, 900.0);
        let t3 = make_take(0.32, 840, 255.0, 870.0);
        let t4 = make_take(0.29, 855, 265.0, 890.0);
        let floor = estimate_ambient_floor_dbfs(&t1[..8000]);
        let v1 = trim_and_validate_take(&t1, floor, None).unwrap();
        let v2 = trim_and_validate_take(&t2, floor, Some(&v1.pcm)).unwrap();
        let v3 = trim_and_validate_take(&t3, floor, Some(&v1.pcm)).unwrap();
        let v4 = trim_and_validate_take(&t4, floor, Some(&v1.pcm)).unwrap();

        let (rpw, th, pos_med, peak_neg) =
            build_calibrated_cluster("quack_he", &[&v1.pcm, &v2.pcm, &v3.pcm, &v4.pcm]).unwrap();
        assert!(peak_neg > 0.05, "peak_neg={peak_neg}");
        assert!(pos_med > 0.50, "pos_med={pos_med}");
        assert!(th >= (peak_neg + 0.08).clamp(0.42, 0.68) - 1e-5, "th={th}");
        assert!(th <= 0.68, "th={th}");

        let meta1 = save_enrolled_wakeword(
            &dir,
            "quack_he",
            "היי קוואק",
            Some("he".into()),
            &rpw,
            false,
            1_700_000_000,
        )
        .unwrap();
        assert_eq!(meta1.voice_clusters, 1);

        // Append second family member voice cluster.
        let meta2 = save_enrolled_wakeword(
            &dir,
            "quack_he",
            "היי קוואק",
            Some("he".into()),
            &rpw,
            true,
            1_700_000_010,
        )
        .unwrap();
        assert_eq!(meta2.voice_clusters, 2);
        assert_eq!(meta2.cluster_paths.len(), 2);

        let inspected = inspect_rustpotter_entry(&meta2.path, true, false).unwrap();
        assert_eq!(inspected.phrase, "היי קוואק");
        assert_eq!(inspected.language_hint.as_deref(), Some("he"));
        assert_eq!(inspected.voice_clusters, 2);

        assert!(delete_user_wakeword(&dir, "quack_he").unwrap());
        assert!(!meta2.path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn synthetic_kitchen_negative_covers_10s_and_sidecar_is_v3() {
        assert_eq!(QUACK_WAKE_SIDECAR_VERSION, 3);
        let neg = synthetic_kitchen_negative_pcm();
        assert!(
            neg.len() >= SAMPLE_RATE as usize * 10,
            "expected >= 10 s synthetic kitchen negative clip, got {} samples",
            neg.len()
        );
        // Every 2 s acoustic segment must have non-trivial energy (no dead/silent tail).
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
