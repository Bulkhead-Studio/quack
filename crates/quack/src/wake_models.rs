// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Pluggable wake-word model discovery and multi-slot resolution.
//!
//! - **Primary wake words:** Strictly `WhisperWake` (`tiny-encoder.int8.onnx` + `.qwake` probes)
//!   discovered from user-enrolled `<state_dir>/wakewords/*.qwake` and shipped `WhisperWakePack`
//!   presets. Never falls back to `microWakeWord` for primary wake detection.
//! - **Offline stopwords & quick-phrases:** Strictly `microWakeWord v2` (`.json` + `.tflite`):
//!   `wakewords/en/stop.{json,tflite}`, `wakewords/stopwords/basta.{json,tflite}`, and
//!   `wakewords/quickphrases/snooze.{json,tflite}`.
//!
//! Supports up to [`wakeword::MAX_ACTIVE_WAKE_WORDS`] (4) concurrent active wake words/languages,
//! with declarative `[quack.wake]` / `[[quack.wake.models]]` overrides.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use quack_agent::state::WakeModelSummary;
use wakeword::{
    DetectorConfig, MAX_ACTIVE_WAKE_WORDS, WakeEngineKind, WakeModelMeta, WakeSensitivityLevel,
    WakeSlotSpec, WhisperWakePack, find_whisper_wake_pack, inspect_mww_manifest,
    inspect_qwake_entry,
};

use crate::config::QuackWakeCfg;

#[derive(Debug, Clone, PartialEq)]
pub struct WakeWordModelInfo {
    /// Stable lowercase identifier (e.g. `"hey_quack"`, `"quack_he"`, `"stop"`).
    pub id: String,
    /// Human-readable display phrase (e.g. `"Hey Quack"`, `"היי קוואק"`, `"Привет Квак"`).
    pub phrase: String,
    /// Primary artifact path (`tiny-encoder.int8.onnx` for WhisperWake; `.json` manifest for MWW stopwords/quick-phrases).
    pub manifest_path: PathBuf,
    /// Engine backend (`WhisperWake` for primary wake; `MicroWakeWord` strictly for stopwords/quick-phrases).
    pub engine: WakeEngineKind,
    /// Probe / persistence paths (`.qwake` base probe + optional adapted `.qwake` path for WhisperWake).
    pub cluster_paths: Vec<PathBuf>,
    /// Optional ISO-639-1 spoken language hint (e.g. `"en"`, `"he"`, `"ru"`).
    pub language_hint: Option<String>,
    /// True if enrolled on-device by the household.
    pub user_recorded: bool,
    /// Number of enrolled speaker voices (`1..=3` for on-device enrolled `.qwake`; `0` for presets/MWW).
    pub voice_clusters: usize,
    /// True for bundled/system read-only packs (cannot be deleted from touchscreen).
    pub read_only: bool,
    /// Optional per-model threshold override from `[[quack.wake.models]]`.
    pub cutoff_override: Option<f32>,
}

impl WakeWordModelInfo {
    fn from_meta(meta: WakeModelMeta) -> Self {
        let language_hint = if is_multilingual_brand_wake_id(&meta.id) {
            None
        } else {
            meta.language_hint
        };
        Self {
            id: meta.id,
            phrase: format_wake_phrase(&meta.phrase),
            manifest_path: meta.path,
            engine: meta.engine,
            cluster_paths: meta.cluster_paths,
            language_hint,
            user_recorded: meta.user_recorded,
            voice_clusters: meta.voice_clusters as usize,
            read_only: meta.read_only,
            cutoff_override: None,
        }
    }

    pub fn to_wake_meta(&self) -> WakeModelMeta {
        WakeModelMeta {
            id: self.id.clone(),
            phrase: self.phrase.clone(),
            engine: self.engine,
            path: self.manifest_path.clone(),
            cluster_paths: self.cluster_paths.clone(),
            language_hint: self.language_hint.clone(),
            user_recorded: self.user_recorded,
            voice_clusters: self.voice_clusters.min(u8::MAX as usize) as u8,
            read_only: self.read_only,
        }
    }

    pub fn to_slot_spec(
        &self,
        base_cfg: &DetectorConfig,
        sensitivity: WakeSensitivityLevel,
    ) -> WakeSlotSpec {
        let mut cfg = base_cfg.clone();
        if let Some(c) = self.cutoff_override {
            cfg.cutoff = Some(c);
        }
        WakeSlotSpec {
            meta: self.to_wake_meta(),
            detector_cfg: cfg,
            sensitivity,
        }
    }

    pub fn to_agent_summary(&self, active: bool) -> WakeModelSummary {
        WakeModelSummary {
            id: self.id.clone(),
            phrase: self.phrase.clone(),
            engine: self.engine.as_str().to_string(),
            language_hint: self.language_hint.clone(),
            active,
            user_recorded: self.user_recorded,
            voice_clusters: self.voice_clusters.min(u8::MAX as usize) as u8,
            read_only: self.read_only,
        }
    }

    /// Plain, household-friendly subtitle for Settings → Wake Words (zero protocol/DSP jargon).
    pub fn household_subtitle(&self) -> String {
        let lang = self
            .language_hint
            .as_deref()
            .map(language_label)
            .unwrap_or("Multilingual");
        if self.user_recorded {
            let voices = match self.voice_clusters {
                0 | 1 => "1 voice".to_string(),
                n => format!("{n} voices"),
            };
            format!("{lang} · Recorded · {voices}")
        } else if self.engine == WakeEngineKind::WhisperWake {
            format!("{lang} · Instant · Any voice")
        } else {
            format!("{lang} · Built-in")
        }
    }
}

pub fn language_label(code: &str) -> &'static str {
    let base = code.trim().to_ascii_lowercase();
    let base = base.split(['-', '_']).next().unwrap_or("");
    match base {
        "en" => "English",
        "he" | "iw" => "Hebrew",
        "ru" => "Russian",
        "it" => "Italian",
        "es" => "Spanish",
        "fr" => "French",
        "de" => "German",
        "pt" => "Portuguese",
        "ar" => "Arabic",
        "ja" => "Japanese",
        "zh" => "Chinese",
        "ko" => "Korean",
        _ => "Custom",
    }
}

/// Format raw manifest wake phrases nicely (`"okay alfred"` → `"Okay Alfred"`, preserving
/// already-capitalized phrases or non-Latin scripts like Hebrew/Cyrillic).
pub fn format_wake_phrase(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "Hey Quack".to_string();
    }
    if trimmed.chars().any(|c| c.is_uppercase()) {
        return trimmed.to_string();
    }
    trimmed
        .split_whitespace()
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Universal multilingual proper brand wake phrase IDs (`"Hey Quack"`) that are spoken before
/// English, Hebrew, Russian, etc. and must remain language-neutral (`language_hint: None`).
pub fn is_multilingual_brand_wake_id(id: &str) -> bool {
    id.trim().eq_ignore_ascii_case("hey_quack")
}

/// Legacy unrelated third-party wake-word IDs (test fixtures or inherited upstream HA models)
/// that must never auto-discover, default, display, or wake Project Quack.
pub fn is_legacy_unrelated_builtin_wake_id(id: &str) -> bool {
    matches!(
        id.trim().to_ascii_lowercase().as_str(),
        "okay_nabu" | "ok_nabu" | "hey_jarvis" | "hey_mycroft" | "alexa"
    )
}

/// Scans a directory strictly for `microWakeWord v2` (`.json` + `.tflite`) stop/quick-phrase models.
fn scan_mww_dir(
    dir: &Path,
    read_only: bool,
    seen: &mut HashSet<String>,
    out: &mut Vec<WakeWordModelInfo>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();

    for path in &paths {
        if path.extension().and_then(|e| e.to_str()) == Some("json")
            && let Some(meta) = inspect_mww_manifest(path, read_only)
            && !is_legacy_unrelated_builtin_wake_id(&meta.id)
            && seen.insert(meta.id.clone())
        {
            out.push(WakeWordModelInfo::from_meta(meta));
        }
    }
}

/// Scans a directory strictly for WhisperWake `.qwake` probes.
fn scan_qwake_dir(
    dir: &Path,
    encoder_path: &Path,
    adapted_dir: Option<&Path>,
    user_recorded: bool,
    read_only: bool,
    seen: &mut HashSet<String>,
    out: &mut Vec<WakeWordModelInfo>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();

    for path in &paths {
        if path.extension().and_then(|e| e.to_str()) == Some("qwake")
            && let Some(meta) =
                inspect_qwake_entry(path, encoder_path, adapted_dir, user_recorded, read_only)
            && !(read_only && is_legacy_unrelated_builtin_wake_id(&meta.id))
            && seen.insert(meta.id.clone())
        {
            out.push(WakeWordModelInfo::from_meta(meta));
        }
    }
}

/// Discover all valid installed primary wake-word models (strictly `WhisperWake` `.qwake` probes).
/// User-enrolled probes in `<state_dir>/wakewords/` take priority over shipped preset probes.
pub fn discover_wake_models(
    state_dir: &Path,
    character_dir: &Path,
    configured_model: &str,
) -> Vec<WakeWordModelInfo> {
    discover_wake_models_with_config(
        state_dir,
        character_dir,
        configured_model,
        &QuackWakeCfg::default(),
    )
}

/// Discover all valid installed primary `WhisperWake` models and apply declarative
/// `[[quack.wake.models]]` entries and metadata overrides. Never discovers or falls back to
/// `microWakeWord` for primary wake detection.
pub fn discover_wake_models_with_config(
    state_dir: &Path,
    character_dir: &Path,
    configured_model: &str,
    wake_cfg: &QuackWakeCfg,
) -> Vec<WakeWordModelInfo> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let pack = find_whisper_wake_pack(Some(state_dir), Some(character_dir));
    let adapted_dir = state_dir.join("wakewords/whisper-adapted");
    let encoder_path = pack
        .as_ref()
        .map(|p| p.encoder_path.clone())
        .unwrap_or_default();

    // 1. User-enrolled WhisperWake `.qwake` probes (`<state_dir>/wakewords/`).
    scan_qwake_dir(
        &state_dir.join("wakewords"),
        &encoder_path,
        Some(&adapted_dir),
        true,
        false,
        &mut seen,
        &mut out,
    );

    // 2. Shipped WhisperWake preset `.qwake` probes from the discovered pack.
    if let Some(ref p) = pack {
        scan_qwake_dir(
            &p.presets_dir,
            &p.encoder_path,
            p.adapted_dir.as_deref().or(Some(&adapted_dir)),
            false,
            true,
            &mut seen,
            &mut out,
        );
    }

    // 3. Explicit `[wake_word] model` path from `quack.toml` (only if it is a `.qwake` probe).
    if !configured_model.trim().is_empty() {
        let p = Path::new(configured_model.trim());
        if let Some(meta) = inspect_qwake_entry(p, &encoder_path, Some(&adapted_dir), false, true)
            && !is_legacy_unrelated_builtin_wake_id(&meta.id)
            && seen.insert(meta.id.clone())
        {
            out.push(WakeWordModelInfo::from_meta(meta));
        }
    }

    // 4. Declarative `[[quack.wake.models]]` additions & overrides (strictly WhisperWake `.qwake`).
    let mut by_id: HashMap<String, usize> = out
        .iter()
        .enumerate()
        .map(|(i, m)| (m.id.clone(), i))
        .collect();
    for entry in &wake_cfg.models {
        if entry.enabled == Some(false) {
            if !entry.id.trim().is_empty() {
                let id = entry.id.trim().to_ascii_lowercase();
                out.retain(|m| m.id != id);
                by_id = out
                    .iter()
                    .enumerate()
                    .map(|(i, m)| (m.id.clone(), i))
                    .collect();
            }
            continue;
        }
        let id = entry.id.trim().to_ascii_lowercase();
        if let Some(&idx) = by_id.get(&id) {
            let m = &mut out[idx];
            if !entry.phrase.trim().is_empty() {
                m.phrase = format_wake_phrase(&entry.phrase);
            }
            if !entry.language.trim().is_empty() && !is_multilingual_brand_wake_id(&m.id) {
                m.language_hint = Some(entry.language.trim().to_ascii_lowercase());
            }
            if entry.cutoff.is_some() {
                m.cutoff_override = entry.cutoff;
            }
        } else if !entry.path.trim().is_empty() {
            let eng = entry.engine.trim().to_ascii_lowercase();
            if !eng.is_empty() && eng != "whisper_wake" {
                continue;
            }
            let p = Path::new(entry.path.trim());
            if let Some(mut m) =
                inspect_qwake_entry(p, &encoder_path, Some(&adapted_dir), true, false)
            {
                if !id.is_empty() {
                    m.id = id.clone();
                }
                if !entry.phrase.trim().is_empty() {
                    m.phrase = format_wake_phrase(&entry.phrase);
                }
                if !entry.language.trim().is_empty() && !is_multilingual_brand_wake_id(&m.id) {
                    m.language_hint = Some(entry.language.trim().to_ascii_lowercase());
                }
                let mut info = WakeWordModelInfo::from_meta(m);
                info.cutoff_override = entry.cutoff;
                if seen.insert(info.id.clone()) {
                    by_id.insert(info.id.clone(), out.len());
                    out.push(info);
                }
            }
        }
    }

    // User-recorded probes first (alphabetical), then shipped presets (alphabetical).
    out.sort_by(|a, b| {
        b.user_recorded
            .cmp(&a.user_recorded)
            .then_with(|| a.phrase.to_ascii_lowercase().cmp(&b.phrase.to_ascii_lowercase()))
    });
    out
}

/// Overlays compiled `WhisperWake` (`12 MB MIT` `tiny-encoder.int8.onnx` + `.qwake` probes)
/// onto discovered primary wake models, binding encoder/adapted paths and activating any
/// configured custom phrases that have compiled `.qwake` probes.
pub fn apply_whisper_wake_overlay(
    discovered: &[WakeWordModelInfo],
    whisper_pack: Option<&WhisperWakePack>,
    custom_phrases: &[String],
) -> Vec<WakeWordModelInfo> {
    let mut out: Vec<WakeWordModelInfo> = discovered
        .iter()
        .filter(|m| m.engine == WakeEngineKind::WhisperWake)
        .cloned()
        .collect();
    let Some(pack) = whisper_pack else {
        return out;
    };

    let make_cluster_paths = |probe_path: PathBuf, id: &str| -> Vec<PathBuf> {
        let mut paths = vec![probe_path];
        if let Some(ref adapted_dir) = pack.adapted_dir {
            paths.push(adapted_dir.join(format!("{id}.qwake")));
        }
        paths
    };

    // 1. Bind encoder + adaptation persistence paths onto any discovered WhisperWake entries.
    for m in &mut out {
        if m.manifest_path.as_os_str().is_empty() {
            m.manifest_path = pack.encoder_path.clone();
        }
        if m.user_recorded {
            if let Some(base_probe) = m.cluster_paths.first().cloned() {
                m.manifest_path = pack.encoder_path.clone();
                if m.cluster_paths.len() < 2
                    && let Some(ref adapted_dir) = pack.adapted_dir
                {
                    m.cluster_paths = vec![base_probe, adapted_dir.join(format!("{}.qwake", m.id))];
                }
            }
            continue;
        }
        if let Some(probe_path) = pack.find_probe_for(&m.id, &m.phrase) {
            m.manifest_path = pack.encoder_path.clone();
            m.cluster_paths = make_cluster_paths(probe_path, &m.id);
        }
    }

    // 2. Include shipped presets from `pack` that are not already present (e.g. when `pack` was
    //    supplied explicitly in tests or refreshed after initial discovery).
    let mut existing_ids: HashSet<String> = out.iter().map(|m| m.id.clone()).collect();
    for (probe_path, probe) in pack.list_presets() {
        let id = probe.id.trim().to_ascii_lowercase();
        if id.is_empty() || is_legacy_unrelated_builtin_wake_id(&id) {
            continue;
        }
        if existing_ids.insert(id.clone()) {
            let language_hint = if is_multilingual_brand_wake_id(&id) {
                None
            } else {
                probe.language_hint
            };
            out.push(WakeWordModelInfo {
                id: id.clone(),
                phrase: format_wake_phrase(&probe.phrase),
                manifest_path: pack.encoder_path.clone(),
                engine: WakeEngineKind::WhisperWake,
                cluster_paths: make_cluster_paths(probe_path, &id),
                language_hint,
                user_recorded: false,
                voice_clusters: 0,
                read_only: true,
                cutoff_override: None,
            });
        }
    }

    // 3. When `custom_phrases` is non-empty, prioritize matching compiled `.qwake` probes.
    if !custom_phrases.is_empty() {
        let mut custom_entries = Vec::new();
        for raw in custom_phrases.iter().take(MAX_ACTIVE_WAKE_WORDS) {
            let trimmed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
            if trimmed.is_empty() {
                continue;
            }
            let slug = if trimmed.eq_ignore_ascii_case("hey quack") {
                "hey_quack".to_string()
            } else {
                wakeword::custom_phrase_id(&trimmed)
            };
            if let Some(idx) = out.iter().position(|m| {
                m.id.eq_ignore_ascii_case(&slug) || m.phrase.eq_ignore_ascii_case(&trimmed)
            }) {
                let entry = out.remove(idx);
                custom_entries.push(entry);
            } else if let Some(probe_path) = pack.find_probe_for(&slug, &trimmed)
                && let Ok(probe) = wakeword::WhisperPhraseProbe::load(&probe_path)
            {
                out.retain(|m| !m.id.eq_ignore_ascii_case(&probe.id));
                let id = probe.id.clone();
                let language_hint = if is_multilingual_brand_wake_id(&id) {
                    None
                } else {
                    probe.language_hint
                };
                custom_entries.push(WakeWordModelInfo {
                    id: id.clone(),
                    phrase: format_wake_phrase(&probe.phrase),
                    manifest_path: pack.encoder_path.clone(),
                    engine: WakeEngineKind::WhisperWake,
                    cluster_paths: make_cluster_paths(probe_path, &id),
                    language_hint,
                    user_recorded: false,
                    voice_clusters: 0,
                    read_only: false,
                    cutoff_override: None,
                });
            }
        }
        if !custom_entries.is_empty() {
            custom_entries.extend(out);
            out = custom_entries;
        }
    }

    // 4. Ensure default `"hey_quack"` appears first when present in `pack` and no custom phrases override it.
    if custom_phrases.is_empty()
        && !out.iter().any(|m| is_multilingual_brand_wake_id(&m.id))
        && let Some(probe_path) = pack.find_probe_for("hey_quack", "Hey Quack")
    {
        out.insert(
            0,
            WakeWordModelInfo {
                id: "hey_quack".to_string(),
                phrase: "Hey Quack".to_string(),
                manifest_path: pack.encoder_path.clone(),
                engine: WakeEngineKind::WhisperWake,
                cluster_paths: make_cluster_paths(probe_path, "hey_quack"),
                language_hint: None,
                user_recorded: false,
                voice_clusters: 0,
                read_only: true,
                cutoff_override: None,
            },
        );
    }

    out
}

/// Resolves active wake models, honoring explicit `persisted_active` selections (from touch
/// toggles, enrollment save, or `wake.set_active`) first, and activating configured
/// `custom_phrases` whenever `persisted_active` is empty.
#[allow(clippy::too_many_arguments)]
pub fn resolve_active_wake_models_with_custom(
    models: &[WakeWordModelInfo],
    custom_phrases: &[String],
    persisted_active: &[String],
    legacy_wake_word: Option<&str>,
    cfg_active: &[String],
    configured_model: &str,
    max_active: usize,
) -> Vec<WakeWordModelInfo> {
    let cap = max_active.clamp(1, MAX_ACTIVE_WAKE_WORDS);
    // 1. Honor explicit user-selected IDs (covers toggles, cycle, recorded enrollment, and mixed
    //    custom + preset selections without silently shadowing them).
    if !persisted_active.is_empty() {
        let mut explicit = Vec::new();
        let mut seen = HashSet::new();
        for raw in persisted_active {
            if explicit.len() >= cap {
                break;
            }
            let needle = raw.trim().to_ascii_lowercase();
            if needle.is_empty() {
                continue;
            }
            if let Some(found) = models.iter().find(|m| {
                m.id == needle
                    || m.phrase.to_ascii_lowercase() == needle
                    || m.manifest_path == Path::new(raw.trim())
                    || m.cluster_paths.first().is_some_and(|p| p == Path::new(raw.trim()))
            }) && seen.insert(found.id.clone())
            {
                explicit.push(found.clone());
            }
        }
        if !explicit.is_empty() {
            return explicit;
        }
    }
    // 2. Otherwise, when user-selected custom phrases are set, activate their WhisperWake slots.
    if !custom_phrases.is_empty() {
        let mut custom_active = Vec::new();
        let mut seen = HashSet::new();
        for raw in custom_phrases {
            if custom_active.len() >= cap {
                break;
            }
            let needle = raw.split_whitespace().collect::<Vec<_>>().join(" ");
            let slug = if needle.eq_ignore_ascii_case("hey quack") {
                "hey_quack".to_string()
            } else {
                wakeword::custom_phrase_id(&needle)
            };
            if let Some(found) = models.iter().find(|m| {
                m.engine == WakeEngineKind::WhisperWake
                    && (m.id.eq_ignore_ascii_case(&slug) || m.phrase.eq_ignore_ascii_case(&needle))
            }) && seen.insert(found.id.clone())
            {
                custom_active.push(found.clone());
            }
        }
        if !custom_active.is_empty() {
            return custom_active;
        }
    }
    resolve_active_wake_models(
        models,
        persisted_active,
        legacy_wake_word,
        cfg_active,
        configured_model,
        cap,
    )
}

/// Resolve the single primary active wake word (backward-compatible helper).
pub fn resolve_wake_model(
    models: &[WakeWordModelInfo],
    preferred: Option<&str>,
    configured_model: &str,
) -> Option<WakeWordModelInfo> {
    if let Some(pref) = preferred.map(str::trim).filter(|s| !s.is_empty()) {
        let needle = pref.to_ascii_lowercase();
        if let Some(found) = models.iter().find(|m| {
            m.id == needle
                || m.phrase.to_ascii_lowercase() == needle
                || m.manifest_path == Path::new(pref)
                || m.cluster_paths.first().is_some_and(|p| p == Path::new(pref))
        }) {
            return Some(found.clone());
        }
    }
    if !configured_model.trim().is_empty() {
        let p = Path::new(configured_model.trim());
        if let Some(found) = models
            .iter()
            .find(|m| m.manifest_path == p || m.cluster_paths.first().is_some_and(|c| c == p))
        {
            return Some(found.clone());
        }
    }
    // Zero-setup default on fresh units: prefer WhisperWake `"hey_quack"`.
    if let Some(found) = models
        .iter()
        .find(|m| is_multilingual_brand_wake_id(&m.id) && m.engine == WakeEngineKind::WhisperWake)
        .or_else(|| models.iter().find(|m| is_multilingual_brand_wake_id(&m.id)))
    {
        return Some(found.clone());
    }
    models.first().cloned()
}

/// Resolve up to `max_active` (capped to 1..=4) concurrently active wake words from:
/// 1. Persisted `active_wake_words` list in `settings.json`
/// 2. Legacy single `wake_word` setting in `settings.json`
/// 3. Configured `[quack.wake] active` defaults in `quack.toml`
/// 4. Configured `[wake_word] model` path
/// 5. First discovered installed WhisperWake model
pub fn resolve_active_wake_models(
    models: &[WakeWordModelInfo],
    persisted_active: &[String],
    legacy_wake_word: Option<&str>,
    cfg_active: &[String],
    configured_model: &str,
    max_active: usize,
) -> Vec<WakeWordModelInfo> {
    let cap = max_active.clamp(1, MAX_ACTIVE_WAKE_WORDS);
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    fn push_match(
        models: &[WakeWordModelInfo],
        out: &mut Vec<WakeWordModelInfo>,
        seen: &mut HashSet<String>,
        cap: usize,
        query: &str,
    ) {
        if out.len() >= cap {
            return;
        }
        let q = query.trim();
        if q.is_empty() {
            return;
        }
        let needle = q.to_ascii_lowercase();
        if let Some(found) = models.iter().find(|m| {
            m.id == needle
                || m.phrase.to_ascii_lowercase() == needle
                || m.manifest_path == Path::new(q)
                || m.cluster_paths.first().is_some_and(|p| p == Path::new(q))
        }) && seen.insert(found.id.clone())
        {
            out.push(found.clone());
        }
    }

    if !persisted_active.is_empty() {
        for id in persisted_active {
            push_match(models, &mut out, &mut seen, cap, id);
        }
    }
    if out.is_empty()
        && let Some(legacy) = legacy_wake_word
    {
        push_match(models, &mut out, &mut seen, cap, legacy);
    }
    if out.is_empty() && !cfg_active.is_empty() {
        for id in cfg_active {
            push_match(models, &mut out, &mut seen, cap, id);
        }
    }
    if out.is_empty()
        && let Some(fallback) = resolve_wake_model(models, None, configured_model)
    {
        out.push(fallback);
    }
    out
}

/// Compact summary label for the Settings card (`"Hey Quack · היי קוואק"` or `"... +1"`).
pub fn format_active_wake_summary(active: &[WakeWordModelInfo]) -> String {
    use crate::ui::bidi::wrap_rtl_isolate;
    match active.len() {
        0 => "No wake word".into(),
        1 => wrap_rtl_isolate(&active[0].phrase),
        2 => format!(
            "{} · {}",
            wrap_rtl_isolate(&active[0].phrase),
            wrap_rtl_isolate(&active[1].phrase)
        ),
        n => format!(
            "{} · {} +{}",
            wrap_rtl_isolate(&active[0].phrase),
            wrap_rtl_isolate(&active[1].phrase),
            n - 2
        ),
    }
}

/// Cycle to the next installed wake word model after `current_id` (wrapping around).
pub fn next_wake_model(
    models: &[WakeWordModelInfo],
    current_id: &str,
) -> Option<WakeWordModelInfo> {
    if models.is_empty() {
        return None;
    }
    let idx = models
        .iter()
        .position(|m| m.id.eq_ignore_ascii_case(current_id))
        .map(|i| (i + 1) % models.len())
        .unwrap_or(0);
    models.get(idx).cloned()
}

/// Normalize a locale tag (e.g. `"he-IL"`, `"it_IT"`) to its lowercase base ISO-639-1 code.
fn base_lang(tag: &str) -> Option<String> {
    let base = tag
        .trim()
        .to_ascii_lowercase()
        .split(['-', '_'])
        .next()
        .unwrap_or("")
        .to_string();
    match base.as_str() {
        "" => None,
        "iw" => Some("he".into()),
        _ => Some(base),
    }
}

/// Discover active offline `microWakeWord v2` stop-word models (`stop.{json,tflite}` and
/// optional language stopwords such as `basta.{json,tflite}`).
#[allow(clippy::too_many_arguments)]
pub fn discover_stop_models(
    state_dir: &Path,
    character_dir: &Path,
    characters_dir: &Path,
    configured_stop_model: &str,
    spoken_languages: &[String],
    ui_language: &str,
    character_language: &str,
) -> Vec<WakeWordModelInfo> {
    let trimmed = configured_stop_model.trim();
    if trimmed.eq_ignore_ascii_case("off") {
        return Vec::new();
    }

    let mut seen = HashSet::new();
    let mut out = Vec::new();

    // Explicit comma-separated MWW manifest paths win verbatim.
    if !trimmed.is_empty() {
        for raw in trimmed.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let p = Path::new(raw);
            if let Some(meta) = inspect_mww_manifest(p, true) {
                if seen.insert(meta.id.clone()) {
                    out.push(WakeWordModelInfo::from_meta(meta));
                }
            } else {
                log::warn!(event = "stop_model_error"; "stop word {raw}: invalid manifest: skipped");
            }
        }
        return out;
    }

    // 1. User-writable stopword drop-ins (`<state_dir>/stopwords/`, MWW `.json` + `.tflite`).
    scan_mww_dir(&state_dir.join("stopwords"), false, &mut seen, &mut out);

    // 2. Standalone system stop words.
    for install_root in [
        characters_dir.parent(),
        character_dir.parent().and_then(Path::parent),
    ]
    .into_iter()
    .flatten()
    {
        scan_mww_dir(&install_root.join("stopwords"), true, &mut seen, &mut out);
    }
    for system_dir in [
        Path::new("/opt/quack/stopwords"),
        Path::new("/opt/home-companion/stopwords"),
        Path::new("/usr/share/quack/stopwords"),
    ] {
        if system_dir.is_dir() {
            scan_mww_dir(system_dir, true, &mut seen, &mut out);
        }
    }

    // 3. Standalone source-tree fallback (`wakewords/en/stop.*`, `wakewords/stopwords/basta.*`).
    let repo_wakewords = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wakewords");
    scan_mww_dir(&repo_wakewords.join("en"), true, &mut seen, &mut out);
    scan_mww_dir(&repo_wakewords.join("stopwords"), true, &mut seen, &mut out);
    scan_mww_dir(&character_dir.join("stopword"), true, &mut seen, &mut out);

    if !characters_dir.as_os_str().is_empty() {
        scan_mww_dir(
            &characters_dir.join("alfred").join("stopword"),
            true,
            &mut seen,
            &mut out,
        );
    }

    let mut active_langs: HashSet<String> = spoken_languages
        .iter()
        .filter_map(|s| base_lang(s))
        .collect();
    if let Some(lang) = base_lang(ui_language) {
        active_langs.insert(lang);
    }
    if let Some(lang) = base_lang(character_language) {
        active_langs.insert(lang);
    }

    // Keep user drop-ins (`!read_only`), universal/English built-ins (`stop`), and
    // single-language built-ins (e.g. Italian `basta`) only when that language is configured.
    // Never load `snooze*` quick-phrase models into the stop-word manager.
    out.retain(|m| {
        if m.engine != WakeEngineKind::MicroWakeWord || is_snooze_model_id(&m.id) {
            return false;
        }
        if !m.read_only {
            return true;
        }
        match m.language_hint.as_deref().and_then(base_lang) {
            None => true,
            Some(ref lang) if lang == "en" => true,
            Some(ref lang) => active_langs.contains(lang),
        }
    });

    out
}

/// Returns `true` for quick-phrase IDs dedicated to ringing-timer snooze (`snooze`, `snooze_*`, `snooze-*`).
pub fn is_snooze_model_id(id: &str) -> bool {
    let lower = id.trim().to_ascii_lowercase();
    lower == "snooze" || lower.starts_with("snooze_") || lower.starts_with("snooze-")
}

/// Discover optional offline `"Snooze"` `microWakeWord v2` quick-phrase models
/// (`snooze.json` + `snooze.tflite`). Gracefully returns an empty `Vec` when absent.
pub fn discover_snooze_models(
    state_dir: &Path,
    character_dir: &Path,
    characters_dir: &Path,
    spoken_languages: &[String],
    ui_language: &str,
    character_language: &str,
) -> Vec<WakeWordModelInfo> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    for sub in ["quickphrases", "stopwords", "wakewords"] {
        scan_mww_dir(&state_dir.join(sub), false, &mut seen, &mut out);
    }

    for install_root in [
        characters_dir.parent(),
        character_dir.parent().and_then(Path::parent),
    ]
    .into_iter()
    .flatten()
    {
        for sub in ["quickphrases", "stopwords"] {
            scan_mww_dir(&install_root.join(sub), true, &mut seen, &mut out);
        }
    }
    for system_dir in [
        Path::new("/opt/quack/quickphrases"),
        Path::new("/opt/quack/stopwords"),
        Path::new("/opt/home-companion/quickphrases"),
        Path::new("/usr/share/quack/quickphrases"),
    ] {
        if system_dir.is_dir() {
            scan_mww_dir(system_dir, true, &mut seen, &mut out);
        }
    }

    for sub in ["quickword", "stopword", "wakeword"] {
        scan_mww_dir(&character_dir.join(sub), true, &mut seen, &mut out);
    }
    if !characters_dir.as_os_str().is_empty() {
        scan_mww_dir(
            &characters_dir.join("alfred").join("quickword"),
            true,
            &mut seen,
            &mut out,
        );
    }
    let repo_quickphrases =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wakewords/quickphrases");
    scan_mww_dir(&repo_quickphrases, true, &mut seen, &mut out);

    let mut active_langs: HashSet<String> = spoken_languages
        .iter()
        .filter_map(|s| base_lang(s))
        .collect();
    if let Some(lang) = base_lang(ui_language) {
        active_langs.insert(lang);
    }
    if let Some(lang) = base_lang(character_language) {
        active_langs.insert(lang);
    }

    out.retain(|m| {
        if m.engine != WakeEngineKind::MicroWakeWord || !is_snooze_model_id(&m.id) {
            return false;
        }
        if !m.read_only {
            return true;
        }
        match m.language_hint.as_deref().and_then(base_lang) {
            None => true,
            Some(ref lang) if lang == "en" => true,
            Some(ref lang) => active_langs.contains(lang),
        }
    });

    out
}

/// Build an optional [`wakeword::WakeManager`] for `"Snooze"` quick-phrase detection strictly during
/// ringing alarms/timers. Returns `None` gracefully if no `snooze` model is installed.
pub fn build_snooze_manager(
    state_dir: &Path,
    character_dir: &Path,
    characters_dir: &Path,
    spoken_languages: &[String],
    ui_language: &str,
    character_language: &str,
    base_detector_cfg: &DetectorConfig,
) -> Option<wakeword::WakeManager> {
    let models = discover_snooze_models(
        state_dir,
        character_dir,
        characters_dir,
        spoken_languages,
        ui_language,
        character_language,
    );
    if models.is_empty() {
        return None;
    }
    let mut cfg = base_detector_cfg.clone();
    cfg.cutoff = None;
    cfg.cooloff = cfg.cooloff.min(crate::STOP_WORD_COOLOFF);
    cfg.refractory = crate::STOP_WORD_REFRACTORY;
    let specs: Vec<WakeSlotSpec> = models
        .iter()
        .map(|m| m.to_slot_spec(&cfg, WakeSensitivityLevel::Normal))
        .collect();
    match wakeword::WakeManager::from_slots_with_limit(&specs, crate::STOP_WORD_REFRACTORY, 4) {
        Ok(mgr) if mgr.active_count() > 0 => Some(mgr),
        Ok(_) => None,
        Err(err) => {
            log::warn!(event = "snooze_model_error"; "snooze quick-phrase init failed: {err}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wakeword::{WhisperPhraseProbe, save_enrolled_qwake};

    fn dummy_probe(id: &str, phrase: &str, lang: Option<&str>) -> WhisperPhraseProbe {
        WhisperPhraseProbe {
            id: id.into(),
            phrase: phrase.into(),
            language_hint: lang.map(str::to_string),
            dims: 16,
            n_bins: 5,
            win_mel_frames: 100,
            threshold: 0.60,
            media_delta: 0.10,
            sens_delta: 0.25,
            bias: -0.25,
            weights: vec![0.1; 16],
        }
    }

    #[test]
    fn primary_discovery_uses_whisper_wake_only_and_never_falls_back_to_mww() {
        let base = std::env::temp_dir().join(format!("quack-wake-models-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let state_dir = base.join("state");
        let opt_root = base.join("opt");
        let char_dir = opt_root.join("characters/quack");
        let pack_dir = opt_root.join("wakewords/whisper-wake");
        let presets_dir = pack_dir.join("presets");
        std::fs::create_dir_all(state_dir.join("wakewords")).unwrap();
        std::fs::create_dir_all(&char_dir).unwrap();
        std::fs::create_dir_all(&presets_dir).unwrap();

        // Plant a legacy MWW model in state_dir/wakewords — primary discovery MUST ignore it!
        std::fs::write(state_dir.join("wakewords/legacy_mww.tflite"), b"dummy").unwrap();
        std::fs::write(
            state_dir.join("wakewords/legacy_mww.json"),
            r#"{"type":"micro","wake_word":"Legacy MWW","model":"legacy_mww.tflite","version":2,"micro":{"probability_cutoff":0.95,"sliding_window_size":5}}"#,
        )
        .unwrap();

        // Plant a WhisperWake pack with shipped presets and an enrolled user probe.
        let enc_path = pack_dir.join("tiny-encoder.int8.onnx");
        std::fs::write(&enc_path, b"encoder").unwrap();
        std::fs::write(pack_dir.join("neg_bank.qnb1"), b"bank").unwrap();
        dummy_probe("hey_quack", "Hey Quack", Some("en"))
            .save_atomic(&presets_dir.join("hey_quack.qwake"))
            .unwrap();
        dummy_probe("computer", "Computer", Some("en"))
            .save_atomic(&presets_dir.join("computer.qwake"))
            .unwrap();

        let he_probe = dummy_probe("quack_he", "היי קוואק", Some("he"));
        save_enrolled_qwake(&state_dir.join("wakewords"), &he_probe, &enc_path).unwrap();

        let models = discover_wake_models(&state_dir, &char_dir, "");
        assert!(
            models.iter().all(|m| m.engine == WakeEngineKind::WhisperWake),
            "primary wake discovery must return ONLY WhisperWake: {models:?}"
        );
        assert!(
            models.iter().all(|m| m.id != "legacy_mww"),
            "MWW models must never appear in primary wake discovery"
        );
        // User-recorded probe appears first.
        assert_eq!(models[0].id, "quack_he");
        assert!(models[0].user_recorded);
        assert!(!models[0].read_only);
        assert_eq!(models[0].language_hint.as_deref(), Some("he"));
        assert_eq!(models[0].household_subtitle(), "Hebrew · Recorded · 1 voice");

        let hq = models.iter().find(|m| m.id == "hey_quack").unwrap();
        assert_eq!(hq.language_hint, None, "hey_quack must stay multilingual");
        assert_eq!(hq.household_subtitle(), "Multilingual · Instant · Any voice");

        let active = resolve_active_wake_models(
            &models,
            &["hey_quack".into(), "quack_he".into(), "computer".into()],
            None,
            &[],
            "",
            4,
        );
        assert_eq!(active.len(), 3);
        assert_eq!(
            format_active_wake_summary(&active),
            format!(
                "Hey Quack · {} +1",
                crate::ui::bidi::wrap_rtl_isolate("היי קוואק")
            )
        );
        assert_eq!(format_active_wake_summary(&[]), "No wake word");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn discovers_stop_models_mww_only_across_languages() {
        let base = std::env::temp_dir().join(format!("quack-stop-models-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let state_dir = base.join("state");
        let chars_dir = base.join("opt/characters");
        let bramble_dir = chars_dir.join("bramble");
        let stop_dir = base.join("opt/stopwords");
        std::fs::create_dir_all(state_dir.join("stopwords")).unwrap();
        std::fs::create_dir_all(&bramble_dir).unwrap();
        std::fs::create_dir_all(&stop_dir).unwrap();

        let write_mww = |dir: &Path, stem: &str, phrase: &str, langs: &str| {
            std::fs::write(dir.join(format!("{stem}.tflite")), b"dummy").unwrap();
            std::fs::write(
                dir.join(format!("{stem}.json")),
                format!(
                    r#"{{"type":"micro","wake_word":"{phrase}","model":"{stem}.tflite","trained_languages":{langs},"version":2,"micro":{{"probability_cutoff":0.8,"sliding_window_size":10}}}}"#
                ),
            )
            .unwrap();
        };
        write_mww(&stop_dir, "stop", "Stop", r#"["en"]"#);
        write_mww(&stop_dir, "basta", "Basta", r#"["it"]"#);

        // Non-Italian household (`en`, `he`, `ru`) gets `stop` and skips Italian `basta`.
        let en_he_ru = discover_stop_models(
            &state_dir,
            &bramble_dir,
            &chars_dir,
            "",
            &["en".into(), "he".into(), "ru".into()],
            "en",
            "en",
        );
        assert!(en_he_ru.iter().all(|m| m.engine == WakeEngineKind::MicroWakeWord));
        let ids: Vec<&str> = en_he_ru.iter().map(|m| m.id.as_str()).collect();
        assert!(ids.contains(&"stop"), "expected universal stop model: {ids:?}");
        assert!(
            !ids.contains(&"basta"),
            "Italian-only basta should not load for en/he/ru household: {ids:?}"
        );

        // Italian household includes `basta` automatically.
        let it_models = discover_stop_models(
            &state_dir,
            &bramble_dir,
            &chars_dir,
            "",
            &["en".into(), "it".into()],
            "en",
            "",
        );
        let it_ids: Vec<&str> = it_models.iter().map(|m| m.id.as_str()).collect();
        assert!(it_ids.contains(&"basta"), "expected basta for Italian household: {it_ids:?}");

        // Explicit `"off"` disables all stop-word models.
        assert!(
            discover_stop_models(
                &state_dir,
                &bramble_dir,
                &chars_dir,
                "off",
                &["en".into()],
                "en",
                "en"
            )
            .is_empty()
        );

        // Explicit comma-separated MWW manifest path works verbatim.
        let explicit_cfg = stop_dir.join("stop.json").display().to_string();
        let explicit = discover_stop_models(
            &state_dir,
            &bramble_dir,
            &chars_dir,
            &explicit_cfg,
            &["en".into()],
            "en",
            "en",
        );
        assert_eq!(explicit.len(), 1);
        assert_eq!(explicit[0].id, "stop");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn discovers_builtin_mww_snooze_model_and_excludes_unrelated_models() {
        let base = std::env::temp_dir().join(format!("quack-snooze-models-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let state_dir = base.join("state");
        let chars_dir = base.join("opt/characters");
        let char_dir = chars_dir.join("quack");
        std::fs::create_dir_all(state_dir.join("wakewords")).unwrap();
        std::fs::create_dir_all(&char_dir).unwrap();

        let builtin =
            discover_snooze_models(&state_dir, &char_dir, &chars_dir, &["en".into()], "en", "en");
        assert!(
            builtin.iter().all(|m| is_snooze_model_id(&m.id)),
            "unrelated models must never populate snooze slot: {builtin:?}"
        );
        assert!(
            builtin
                .iter()
                .any(|m| m.id == "snooze" && m.engine == WakeEngineKind::MicroWakeWord && m.read_only),
            "expected built-in microWakeWord snooze model: {builtin:?}"
        );
        assert!(
            build_snooze_manager(
                &state_dir,
                &char_dir,
                &chars_dir,
                &["en".into()],
                "en",
                "en",
                &DetectorConfig::default()
            )
            .is_some()
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn whisper_wake_overlay_binds_presets_and_custom_phrases_without_mww_fallback() {
        let base = std::env::temp_dir().join(format!(
            "quack-whisper-overlay-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let wdir = base.join("whisper-wake");
        let presets = wdir.join("presets");
        let adapted = base.join("whisper-adapted");
        std::fs::create_dir_all(&presets).unwrap();
        let enc_path = wdir.join("tiny-encoder.int8.onnx");
        std::fs::write(&enc_path, b"stub").unwrap();

        dummy_probe("hey_quack", "Hey Quack", None)
            .save_atomic(&presets.join("hey_quack.qwake"))
            .unwrap();
        dummy_probe("computer", "Computer", Some("en"))
            .save_atomic(&presets.join("computer.qwake"))
            .unwrap();
        let pack = WhisperWakePack {
            dir: wdir,
            encoder_path: enc_path.clone(),
            neg_bank_path: None,
            presets_dir: presets,
            adapted_dir: Some(adapted.clone()),
        };

        // Any stray MWW entry passed in MUST be filtered out; WhisperWake pack populates presets.
        let stray_mww = vec![WakeWordModelInfo {
            id: "stray".into(),
            phrase: "Stray".into(),
            manifest_path: base.join("stray.json"),
            engine: WakeEngineKind::MicroWakeWord,
            cluster_paths: Vec::new(),
            language_hint: None,
            user_recorded: false,
            voice_clusters: 0,
            read_only: true,
            cutoff_override: None,
        }];
        let def = apply_whisper_wake_overlay(&stray_mww, Some(&pack), &[]);
        assert!(def.iter().all(|m| m.engine == WakeEngineKind::WhisperWake));
        assert!(def.iter().all(|m| m.id != "stray"));
        let hq = def.iter().find(|m| m.id == "hey_quack").unwrap();
        assert_eq!(hq.manifest_path, enc_path);
        assert_eq!(hq.cluster_paths.len(), 2);
        assert_eq!(hq.cluster_paths[1], adapted.join("hey_quack.qwake"));

        let active = resolve_active_wake_models_with_custom(
            &def,
            &["Hey Quack".into(), "Computer".into()],
            &[],
            None,
            &[],
            "",
            4,
        );
        assert_eq!(active.len(), 2);
        assert!(active.iter().all(|m| m.engine == WakeEngineKind::WhisperWake));
        assert_eq!(active[0].id, "hey_quack");
        assert_eq!(active[1].id, "computer");

        let _ = std::fs::remove_dir_all(&base);
    }
}
