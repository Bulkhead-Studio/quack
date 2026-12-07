// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Post-install pluggable wake-word model discovery and multi-slot resolution.
//!
//! Scans user-writable `<state_dir>/wakewords/`, system `/opt/home-companion/wakewords/`
//! (or `<character_dir>/../../wakewords/`), and explicitly configured paths for BOTH:
//! - `microWakeWord v2` (`<name>.json` + `<name>.tflite`)
//! - On-device enrolled or dropped-in `Rustpotter` (`<name>.quack-wake.json` + `<name>.rpw`,
//!   multi-cluster `<name>__v2.rpw`, or bare `<name>.rpw`)
//!
//! Supports up to [`wakeword::MAX_ACTIVE_WAKE_WORDS`] (4) concurrent active wake words/languages,
//! with declarative `[quack.wake]` / `[[quack.wake.models]]` overrides.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use quack_agent::state::WakeModelSummary;
use wakeword::{
    DetectorConfig, MAX_ACTIVE_WAKE_WORDS, QUACK_WAKE_SIDECAR_VERSION, WakeEngineKind,
    WakeModelMeta, WakeSensitivityLevel, WakeSlotSpec, inspect_mww_manifest,
    inspect_rustpotter_entry, rustpotter_sidecar_version,
};

use crate::config::QuackWakeCfg;

#[derive(Debug, Clone, PartialEq)]
pub struct WakeWordModelInfo {
    /// Stable lowercase identifier (filename stem, e.g. `"hey_quack"`, `"quack_he"`).
    pub id: String,
    /// Human-readable display phrase (e.g. `"Hey Quack"`, `"היי קוואק"`, `"Привет Квак"`).
    pub phrase: String,
    /// Primary model/manifest path (`.json` for microWakeWord v2, `.rpw` for Rustpotter).
    pub manifest_path: PathBuf,
    /// Pluggable engine kind (`MicroWakeWord` | `Rustpotter`).
    pub engine: WakeEngineKind,
    /// All cluster `.rpw` paths for multi-speaker Rustpotter wake words (empty for mWW).
    pub cluster_paths: Vec<PathBuf>,
    /// Optional ISO-639-1 spoken language hint (e.g. `"en"`, `"he"`, `"ru"`).
    pub language_hint: Option<String>,
    /// True if recorded on-device by the household.
    pub user_recorded: bool,
    /// Number of enrolled speaker clusters (`1..=3` for recorded Rustpotter, `0` for mWW).
    pub voice_clusters: usize,
    /// True for bundled/system read-only packs (cannot be deleted from touchscreen).
    pub read_only: bool,
    /// Optional per-model probability/similarity cutoff override from `[[quack.wake.models]]`.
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
        if matches!(
            self.engine,
            WakeEngineKind::OpenVocab | WakeEngineKind::WhisperWake
        ) {
            format!("{lang} · Instant · Any voice")
        } else if self.user_recorded {
            let voices = match self.voice_clusters {
                0 | 1 => "1 voice".to_string(),
                n => format!("{n} voices"),
            };
            format!("{lang} · Recorded · {voices}")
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
        return "Okay Quack".to_string();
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

/// Returns `true` if a discovered Rustpotter entry is a legacy v2 (or bare `.rpw`) model rather
/// than an explicit v3+ user-recorded override.
fn is_legacy_rustpotter_entry(model: &WakeWordModelInfo) -> bool {
    model.engine == WakeEngineKind::Rustpotter
        && rustpotter_sidecar_version(&model.manifest_path)
            .is_none_or(|ver| ver < QUACK_WAKE_SIDECAR_VERSION)
}

/// Legacy unrelated third-party wake-word IDs (test fixtures or inherited upstream HA models)
/// that must never auto-discover, default, display, or wake Project Quack.
pub fn is_legacy_unrelated_builtin_wake_id(id: &str) -> bool {
    matches!(
        id.trim().to_ascii_lowercase().as_str(),
        "okay_nabu" | "ok_nabu" | "hey_jarvis" | "hey_mycroft" | "alexa"
    )
}

fn scan_dir(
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

    // First pass: microWakeWord v2 manifests (*.json, excluding *.quack-wake.json sidecars).
    // When a built-in neural `hey_quack.tflite` is discovered alongside an older legacy v2
    // (or bare `.rpw`) recording in `<state_dir>/wakewords/`, prefer the neural model unless
    // the user explicitly recorded a v3+ override.
    for path in &paths {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.ends_with(".quack-wake.json") {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) == Some("json")
            && let Some(meta) = inspect_mww_manifest(path, read_only)
            && !is_legacy_unrelated_builtin_wake_id(&meta.id)
        {
            if seen.insert(meta.id.clone()) {
                out.push(WakeWordModelInfo::from_meta(meta));
            } else if is_multilingual_brand_wake_id(&meta.id)
                && let Some(slot) = out.iter_mut().find(|m| m.id == meta.id)
                && is_legacy_rustpotter_entry(slot)
            {
                *slot = WakeWordModelInfo::from_meta(meta);
            }
        }
    }

    // Second pass: Rustpotter sidecars (*.quack-wake.json) first so multi-cluster metadata wins,
    // then bare *.rpw drop-ins (skipping secondary cluster files like `<id>.c1.rpw`).
    for path in &paths {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.ends_with(".quack-wake.json")
            && let Some(meta) = inspect_rustpotter_entry(path, !read_only, read_only)
            && !(read_only && is_legacy_unrelated_builtin_wake_id(&meta.id))
            && seen.insert(meta.id.clone())
        {
            out.push(WakeWordModelInfo::from_meta(meta));
        }
    }
    for path in &paths {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let is_secondary_cluster = name
            .strip_suffix(".rpw")
            .and_then(|stem| stem.rsplit_once(".c"))
            .is_some_and(|(_, idx)| !idx.is_empty() && idx.chars().all(|c| c.is_ascii_digit()));
        if path.extension().and_then(|e| e.to_str()) == Some("rpw")
            && !is_secondary_cluster
            && let Some(meta) = inspect_rustpotter_entry(path, !read_only, read_only)
            && !(read_only && is_legacy_unrelated_builtin_wake_id(&meta.id))
            && seen.insert(meta.id.clone())
        {
            out.push(WakeWordModelInfo::from_meta(meta));
        }
    }
}

/// Discover all valid installed wake-word models (both `microWakeWord v2` `.tflite` and
/// `Rustpotter` `.rpw`). User drop-ins/recordings in `<state_dir>/wakewords/` take priority
/// over system models.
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

/// Discover all valid installed wake-word models and apply declarative `[[quack.wake.models]]`
/// entries and metadata overrides.
pub fn discover_wake_models_with_config(
    state_dir: &Path,
    character_dir: &Path,
    configured_model: &str,
    wake_cfg: &QuackWakeCfg,
) -> Vec<WakeWordModelInfo> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    // 1. User-writable drop-ins & on-device recordings (`<state_dir>/wakewords/`).
    scan_dir(&state_dir.join("wakewords"), false, &mut seen, &mut out);

    // 2. System/shipped wake word pack directory beside `characters/` (e.g. `/opt/quack/wakewords/`).
    if let Some(opt_root) = character_dir.parent().and_then(|p| p.parent()) {
        scan_dir(&opt_root.join("wakewords"), true, &mut seen, &mut out);
    }
    for system_dir in [
        Path::new("/opt/quack/wakewords"),
        Path::new("/opt/home-companion/wakewords"),
    ] {
        if system_dir.is_dir() {
            scan_dir(system_dir, true, &mut seen, &mut out);
        }
    }

    // 3. Explicit `[wake_word] model` path from `quack.toml`.
    if !configured_model.trim().is_empty() {
        let p = Path::new(configured_model.trim());
        if let Some(meta) = inspect_mww_manifest(p, true)
            .or_else(|| inspect_rustpotter_entry(p, false, true))
            && !is_legacy_unrelated_builtin_wake_id(&meta.id)
            && seen.insert(meta.id.clone())
        {
            out.push(WakeWordModelInfo::from_meta(meta));
        }
    }

    // 4. Declarative `[[quack.wake.models]]` additions & overrides.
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
            let p = Path::new(entry.path.trim());
            let mut meta = match entry.engine.trim().to_ascii_lowercase().as_str() {
                "rustpotter" => inspect_rustpotter_entry(p, true, false),
                "micro_wake_word" | "microwakeword" => inspect_mww_manifest(p, true),
                _ => inspect_mww_manifest(p, true)
                    .or_else(|| inspect_rustpotter_entry(p, true, false)),
            };
            if let Some(ref mut m) = meta {
                if !id.is_empty() {
                    m.id = id.clone();
                }
                if !entry.phrase.trim().is_empty() {
                    m.phrase = format_wake_phrase(&entry.phrase);
                }
                if !entry.language.trim().is_empty() && !is_multilingual_brand_wake_id(&m.id) {
                    m.language_hint = Some(entry.language.trim().to_ascii_lowercase());
                }
                let mut info = WakeWordModelInfo::from_meta(m.clone());
                info.cutoff_override = entry.cutoff;
                if seen.insert(info.id.clone()) {
                    by_id.insert(info.id.clone(), out.len());
                    out.push(info);
                }
            }
        }
    }

    // User-recorded models first (alphabetical), then built-in models (alphabetical).
    out.sort_by(|a, b| {
        b.user_recorded
            .cmp(&a.user_recorded)
            .then_with(|| a.phrase.to_ascii_lowercase().cmp(&b.phrase.to_ascii_lowercase()))
    });
    out
}

/// Applies the zero-training open-vocabulary (`ZIPA`) overlay onto discovered models using an
/// already-resolved `zipa_model` path (zero filesystem I/O when called from UI projection).
///
/// - When `custom_phrases` is non-empty, each valid typed phrase becomes an active `OpenVocab`
///   slot (any language/script, zero training).
/// - When `custom_phrases` is empty and ZIPA is installed, upgrades built-in `"hey_quack"` to
///   `OpenVocab` while keeping `microWakeWord` as automatic fallback whenever ZIPA is absent.
pub fn apply_open_vocab_overlay(
    discovered: &[WakeWordModelInfo],
    zipa_model: Option<&Path>,
    custom_phrases: &[String],
) -> Vec<WakeWordModelInfo> {
    let Some(zipa_path) = zipa_model else {
        return discovered.to_vec();
    };
    let mut out = discovered.to_vec();
    if !custom_phrases.is_empty() {
        let mut custom_entries = Vec::new();
        for raw in custom_phrases.iter().take(MAX_ACTIVE_WAKE_WORDS) {
            match wakeword::compile_phrase(raw) {
                Ok(cp) => {
                    out.retain(|m| !m.id.eq_ignore_ascii_case(&cp.id));
                    custom_entries.push(WakeWordModelInfo {
                        id: cp.id,
                        phrase: cp.phrase,
                        manifest_path: zipa_path.to_path_buf(),
                        engine: WakeEngineKind::OpenVocab,
                        cluster_paths: Vec::new(),
                        language_hint: cp.language_hint,
                        user_recorded: false,
                        voice_clusters: 0,
                        read_only: false,
                        cutoff_override: None,
                    });
                }
                Err(e) => {
                    log::warn!("ignoring invalid custom wake phrase {raw:?}: {e}");
                }
            }
        }
        custom_entries.extend(out);
        return custom_entries;
    }

    // Default upgrade: run `"Hey Quack"` through ZIPA open-vocab when installed.
    let upgraded = WakeWordModelInfo {
        id: "hey_quack".to_string(),
        phrase: "Hey Quack".to_string(),
        manifest_path: zipa_path.to_path_buf(),
        engine: WakeEngineKind::OpenVocab,
        cluster_paths: Vec::new(),
        language_hint: None,
        user_recorded: false,
        voice_clusters: 0,
        read_only: true,
        cutoff_override: None,
    };
    if let Some(existing) = out
        .iter_mut()
        .find(|m| is_multilingual_brand_wake_id(&m.id) && !m.user_recorded)
    {
        *existing = upgraded;
    } else if !out.iter().any(|m| is_multilingual_brand_wake_id(&m.id)) {
        out.insert(0, upgraded);
    }
    out
}

/// Overlays compiled `WhisperWake` (`12 MB MIT` `tiny-encoder.int8.onnx` + `.qwake` probes)
/// on top of discovered/open-vocab models whenever a matching probe exists in `pack`.
///
/// Priority per phrase:
/// 1. `WhisperWake` when `pack` contains a compiled `.qwake` probe (100% @ 0 FP, ~63 ms on A53)
/// 2. `OpenVocab` (`ZIPA` CTC) for arbitrary newly-typed phrases without a `.qwake` probe yet
/// 3. Built-in `microWakeWord` / user-recorded `Rustpotter` fallback when neither pack is present
pub fn apply_neural_wake_overlays(
    discovered: &[WakeWordModelInfo],
    whisper_pack: Option<&wakeword::WhisperWakePack>,
    zipa_model: Option<&Path>,
    custom_phrases: &[String],
) -> Vec<WakeWordModelInfo> {
    let mut out = apply_open_vocab_overlay(discovered, zipa_model, custom_phrases);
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

    // 1. Upgrade any non-user-recorded entry (including default "Hey Quack" and ZIPA slots)
    //    that has a compiled `.qwake` probe in `pack`.
    for m in &mut out {
        if m.user_recorded {
            continue;
        }
        if let Some(probe_path) = pack.find_probe_for(&m.id, &m.phrase) {
            m.engine = WakeEngineKind::WhisperWake;
            m.manifest_path = pack.encoder_path.clone();
            m.cluster_paths = make_cluster_paths(probe_path, &m.id);
        }
    }

    // 2. When `custom_phrases` is non-empty and ZIPA was absent, still activate any custom phrase
    //    that has a compiled `.qwake` probe in `pack`.
    if !custom_phrases.is_empty() && zipa_model.is_none() {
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
            if let Some(probe_path) = pack.find_probe_for(&slug, &trimmed)
                && let Ok(probe) = wakeword::WhisperPhraseProbe::load(&probe_path)
            {
                out.retain(|m| !m.id.eq_ignore_ascii_case(&probe.id));
                let id = probe.id.clone();
                custom_entries.push(WakeWordModelInfo {
                    id: id.clone(),
                    phrase: probe.phrase,
                    manifest_path: pack.encoder_path.clone(),
                    engine: WakeEngineKind::WhisperWake,
                    cluster_paths: make_cluster_paths(probe_path, &id),
                    language_hint: probe.language_hint,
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

    // 3. Ensure default "Hey Quack" upgrades to WhisperWake even when neither ZIPA nor a brand
    //    microWakeWord slot was present in `discovered`.
    if custom_phrases.is_empty()
        && !out
            .iter()
            .any(|m| is_multilingual_brand_wake_id(&m.id) && m.engine == WakeEngineKind::WhisperWake)
        && let Some(probe_path) = pack.find_probe_for("hey_quack", "Hey Quack")
    {
        let upgraded = WakeWordModelInfo {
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
        };
        if let Some(existing) = out
            .iter_mut()
            .find(|m| is_multilingual_brand_wake_id(&m.id) && !m.user_recorded)
        {
            *existing = upgraded;
        } else {
            out.insert(0, upgraded);
        }
    }

    out
}

/// Discover all installed wake models AND overlay zero-training open-vocabulary (`ZIPA`) phrases.
pub fn discover_wake_models_with_open_vocab(
    state_dir: &Path,
    character_dir: &Path,
    configured_model: &str,
    wake_cfg: &QuackWakeCfg,
    custom_phrases: &[String],
) -> Vec<WakeWordModelInfo> {
    let base = discover_wake_models_with_config(state_dir, character_dir, configured_model, wake_cfg);
    let zipa = wakeword::find_zipa_model(Some(state_dir), Some(character_dir));
    apply_open_vocab_overlay(&base, zipa.as_deref(), custom_phrases)
}

/// Resolves active wake models, honoring explicit `persisted_active` selections (from touch
/// toggles, enrollment save, or `wake.set_active`) first, and activating user-typed zero-training
/// `custom_phrases` whenever `persisted_active` is empty and the `OpenVocab` pack is installed.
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
    //    custom + recorded selections without silently shadowing them).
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
            }) && seen.insert(found.id.clone())
            {
                explicit.push(found.clone());
            }
        }
        if !explicit.is_empty() {
            return explicit;
        }
    }
    // 2. Otherwise, when user-typed custom phrases are set, activate their compiled OpenVocab slots.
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
                matches!(
                    m.engine,
                    WakeEngineKind::WhisperWake | WakeEngineKind::OpenVocab
                ) && (m.id.eq_ignore_ascii_case(&slug)
                    || m.phrase.eq_ignore_ascii_case(&needle))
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
        }) {
            return Some(found.clone());
        }
    }
    if !configured_model.trim().is_empty() {
        let p = Path::new(configured_model.trim());
        if let Some(found) = models.iter().find(|m| m.manifest_path == p) {
            return Some(found.clone());
        }
    }
    // Zero-setup default on fresh units: prefer built-in neural `"hey_quack"`, then any `"hey_quack"`.
    if let Some(found) = models
        .iter()
        .find(|m| is_multilingual_brand_wake_id(&m.id) && m.engine == WakeEngineKind::MicroWakeWord)
        .or_else(|| models.iter().find(|m| is_multilingual_brand_wake_id(&m.id)))
    {
        return Some(found.clone());
    }
    models.first().cloned()
}

/// Resolve up to `max_active` (capped to 1..=4) concurrently active wake words from:
/// 1. Persisted `active_wake_words` list in `settings.json`
/// 2. Legacy single `wake_word` setting in `settings.json`
/// 3. Configured `[quack.wake] active` defaults in `home-companion.toml`
/// 4. Configured `[wake_word] model` path
/// 5. First discovered installed wake model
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

/// Discover active local stop-word models (`microWakeWord v2` `.json` + `.tflite` and
/// `Rustpotter` `.rpw` / `.quack-wake.json`). User drop-ins take priority over the
/// standalone English model and optional language models.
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

    // Explicit comma-separated manifest / `.rpw` paths win verbatim.
    if !trimmed.is_empty() {
        for raw in trimmed.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let p = Path::new(raw);
            if let Some(meta) = inspect_mww_manifest(p, true)
                .or_else(|| inspect_rustpotter_entry(p, false, true))
            {
                if seen.insert(meta.id.clone()) {
                    out.push(WakeWordModelInfo::from_meta(meta));
                }
            } else {
                log::warn!(event = "stop_model_error"; "stop word {raw}: invalid manifest: skipped");
            }
        }
        return out;
    }

    // 1. User-writable multilingual drop-ins (`<state_dir>/stopwords/`, mWW or Rustpotter .rpw).
    scan_dir(&state_dir.join("stopwords"), false, &mut seen, &mut out);

    // Standalone system stop words. The current install can omit every character kit.
    for install_root in [
        characters_dir.parent(),
        character_dir.parent().and_then(Path::parent),
    ]
    .into_iter()
    .flatten()
    {
        scan_dir(&install_root.join("stopwords"), true, &mut seen, &mut out);
    }
    for system_dir in [
        Path::new("/opt/quack/stopwords"),
        Path::new("/opt/home-companion/stopwords"),
        Path::new("/usr/share/quack/stopwords"),
    ] {
        if system_dir.is_dir() {
            scan_dir(system_dir, true, &mut seen, &mut out);
        }
    }

    // Standalone source-tree fallback.
    let repo_characters = character::repo_characters();
    scan_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wakewords/en"),
        true,
        &mut seen,
        &mut out,
    );
    // Compatibility with older installations of optional language stop models.
    scan_dir(&character_dir.join("stopword"), true, &mut seen, &mut out);

    if !characters_dir.as_os_str().is_empty() {
        scan_dir(
            &characters_dir.join("alfred").join("stopword"),
            true,
            &mut seen,
            &mut out,
        );
    }

    scan_dir(&repo_characters.join("alfred/stopword"), true, &mut seen, &mut out);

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

    // Keep all user drop-ins (`!read_only`), all universal/English/multilingual built-ins, and
    // single-language built-ins (e.g. Italian `basta`) only when that language is configured.
    // Never load `snooze*` quick-phrase models into the stop-word manager.
    out.retain(|m| {
        if is_snooze_model_id(&m.id) {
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

/// Discover optional offline `"Snooze"` quick-phrase models (`snooze.json` + `snooze.tflite`, or
/// user-enrolled `snooze.rpw` / `.quack-wake.json`). Gracefully returns an empty `Vec` when absent.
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
        scan_dir(&state_dir.join(sub), false, &mut seen, &mut out);
    }

    for install_root in [
        characters_dir.parent(),
        character_dir.parent().and_then(Path::parent),
    ]
    .into_iter()
    .flatten()
    {
        for sub in ["quickphrases", "stopwords"] {
            scan_dir(&install_root.join(sub), true, &mut seen, &mut out);
        }
    }
    for system_dir in [
        Path::new("/opt/quack/quickphrases"),
        Path::new("/opt/quack/stopwords"),
        Path::new("/opt/home-companion/quickphrases"),
        Path::new("/usr/share/quack/quickphrases"),
    ] {
        if system_dir.is_dir() {
            scan_dir(system_dir, true, &mut seen, &mut out);
        }
    }

    for sub in ["quickword", "stopword", "wakeword"] {
        scan_dir(&character_dir.join(sub), true, &mut seen, &mut out);
    }
    if !characters_dir.as_os_str().is_empty() {
        scan_dir(
            &characters_dir.join("alfred").join("quickword"),
            true,
            &mut seen,
            &mut out,
        );
    }
    let repo_characters = character::repo_characters();
    scan_dir(&repo_characters.join("alfred/quickword"), true, &mut seen, &mut out);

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
        if !is_snooze_model_id(&m.id) {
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
    use wakeword::{WakewordRef, save_enrolled_wakeword};

    #[test]
    fn discovers_both_mww_and_rustpotter_and_resolves_four_slots() {
        let base = std::env::temp_dir().join(format!("quack-wake-models-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let state_dir = base.join("state");
        let char_dir = base.join("opt/characters/alfred");
        std::fs::create_dir_all(state_dir.join("wakewords")).unwrap();
        std::fs::create_dir_all(char_dir.join("wakeword")).unwrap();

        let write_pair = |dir: &Path, stem: &str, phrase: &str| {
            std::fs::write(dir.join(format!("{stem}.tflite")), b"dummy").unwrap();
            std::fs::write(
                dir.join(format!("{stem}.json")),
                format!(
                    r#"{{"type":"micro","wake_word":"{phrase}","model":"{stem}.tflite","version":2,"micro":{{"probability_cutoff":0.95,"sliding_window_size":5}}}}"#
                ),
            )
            .unwrap();
        };

        write_pair(&char_dir.join("wakeword"), "okay_alfred", "okay alfred");
        write_pair(&state_dir.join("wakewords"), "hey_quack", "Hey Quack");
        // Legacy unrelated third-party models must never discover, default, or wake Quack.
        write_pair(&state_dir.join("wakewords"), "okay_nabu", "Okay Nabu");
        write_pair(&state_dir.join("wakewords"), "hey_jarvis", "Hey Jarvis");
        write_pair(&state_dir.join("wakewords"), "hey_mycroft", "Hey Mycroft");
        write_pair(&state_dir.join("wakewords"), "alexa", "Alexa");

        // Save an enrolled Rustpotter .rpw + .quack-wake.json in state_dir/wakewords/
        let pcm: Vec<i16> = (0..12_800)
            .map(|i| (8000.0 * (2.0 * std::f32::consts::PI * 350.0 * i as f32 / 16000.0).sin()) as i16)
            .collect();
        let rpw =
            WakewordRef::build_from_pcm_takes("quack_he".into(), &[&pcm], Some(0.68), None, 16)
                .unwrap();
        save_enrolled_wakeword(
            &state_dir.join("wakewords"),
            "quack_he",
            "היי קוואק",
            Some("he".into()),
            &rpw,
            false,
            1_700_000_000,
        )
        .unwrap();

        let models = discover_wake_models(&state_dir, &char_dir, "");
        assert_eq!(models.len(), 2);
        assert!(models.iter().all(|model| model.id != "okay_alfred"));
        assert!(models.iter().all(|model| !is_legacy_unrelated_builtin_wake_id(&model.id)));
        let explicit_path = char_dir.join("wakeword/okay_alfred.json");
        let explicit = discover_wake_models(&state_dir, &char_dir, explicit_path.to_str().unwrap());
        assert!(explicit.iter().any(|model| model.manifest_path == explicit_path));
        // User-recorded appears first.
        assert_eq!(models[0].id, "quack_he");
        assert_eq!(models[0].engine, WakeEngineKind::Rustpotter);
        assert_eq!(models[0].language_hint.as_deref(), Some("he"));
        assert!(models[0].user_recorded);
        assert!(!models[0].read_only);

        let active = resolve_active_wake_models(
            &explicit,
            &[
                "okay_nabu".into(),
                "hey_quack".into(),
                "quack_he".into(),
                "okay_alfred".into(),
            ],
            None,
            &[],
            "",
            4,
        );
        assert_eq!(active.len(), 3);
        assert!(active.iter().all(|m| m.id != "okay_nabu"));
        assert_eq!(
            format_active_wake_summary(&active),
            format!("Hey Quack · {} +1", crate::ui::bidi::wrap_rtl_isolate("היי קוואק"))
        );
        assert_eq!(format_active_wake_summary(&[]), "No wake word");

        let resolved = resolve_wake_model(&models, Some("hey_quack"), "").unwrap();
        assert_eq!(resolved.id, "hey_quack");

        let cycled = next_wake_model(&models, "hey_quack").unwrap();
        assert_eq!(cycled.id, "quack_he");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn discovers_stop_models_across_non_alfred_characters_languages_and_rpw_dropins() {
        let base = std::env::temp_dir().join(format!("quack-stop-models-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let state_dir = base.join("state");
        let chars_dir = base.join("opt/characters");
        let bramble_dir = chars_dir.join("bramble");
        let alfred_stop = chars_dir.join("alfred/stopword");
        std::fs::create_dir_all(state_dir.join("stopwords")).unwrap();
        std::fs::create_dir_all(&bramble_dir).unwrap();
        std::fs::create_dir_all(&alfred_stop).unwrap();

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
        write_mww(&alfred_stop, "stop", "Stop", r#"["en"]"#);
        write_mww(&alfred_stop, "stop_alfred", "Stop", r#"["it","en"]"#);
        write_mww(&alfred_stop, "basta", "Basta", r#"["it"]"#);

        // 1. Non-Alfred character (`bramble`, no `stopword/` dir) still falls back to shared `alfred/stopword/`.
        //    Non-Italian household (`en`, `he`, `ru`) gets `stop` + `stop_alfred` and skips Italian `basta`.
        let en_he_ru = discover_stop_models(
            &state_dir,
            &bramble_dir,
            &chars_dir,
            "",
            &["en".into(), "he".into(), "ru".into()],
            "en",
            "en",
        );
        let ids: Vec<&str> = en_he_ru.iter().map(|m| m.id.as_str()).collect();
        assert!(ids.contains(&"stop"), "expected universal stop model: {ids:?}");
        assert!(
            ids.contains(&"stop_alfred"),
            "expected multilingual stop_alfred model: {ids:?}"
        );
        assert!(
            !ids.contains(&"basta"),
            "Italian-only basta should not load for en/he/ru household: {ids:?}"
        );

        // 2. Italian household includes `basta` automatically.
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

        // 3. User-dropped Rustpotter `.rpw` + sidecar in `<state_dir>/stopwords/` (e.g. Hebrew "עצור")
        //    loads alongside built-in mWW models regardless of language filter.
        let pcm: Vec<i16> = (0..12_800)
            .map(|i| (8000.0 * (2.0 * std::f32::consts::PI * 330.0 * i as f32 / 16000.0).sin()) as i16)
            .collect();
        let rpw =
            WakewordRef::build_from_pcm_takes("stop_he".into(), &[&pcm], Some(0.68), None, 16)
                .unwrap();
        save_enrolled_wakeword(
            &state_dir.join("stopwords"),
            "stop_he",
            "עצור",
            Some("he".into()),
            &rpw,
            false,
            1_700_000_000,
        )
        .unwrap();

        let with_dropin = discover_stop_models(
            &state_dir,
            &bramble_dir,
            &chars_dir,
            "",
            &["en".into()],
            "en",
            "en",
        );
        let he = with_dropin
            .iter()
            .find(|m| m.id == "stop_he")
            .expect("expected user Rustpotter stopword in <state_dir>/stopwords/");
        assert_eq!(he.engine, WakeEngineKind::Rustpotter);
        assert_eq!(he.language_hint.as_deref(), Some("he"));
        assert!(!he.read_only);

        // 4. Explicit `"off"` disables all stop-word models.
        assert!(
            discover_stop_models(&state_dir, &bramble_dir, &chars_dir, "off", &["en".into()], "en", "en")
                .is_empty()
        );

        // 5. Explicit comma-separated paths accept both mWW `.json` and Rustpotter `.quack-wake.json`.
        let explicit_cfg = format!(
            "{},{}",
            alfred_stop.join("stop.json").display(),
            state_dir.join("stopwords/stop_he.quack-wake.json").display()
        );
        let explicit = discover_stop_models(
            &state_dir,
            &bramble_dir,
            &chars_dir,
            &explicit_cfg,
            &["en".into()],
            "en",
            "en",
        );
        let explicit_ids: Vec<&str> = explicit.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(explicit_ids, vec!["stop", "stop_he"]);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn discovers_builtin_and_user_snooze_models_and_excludes_unrelated_wake_words() {
        let base = std::env::temp_dir().join(format!("quack-snooze-models-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let state_dir = base.join("state");
        let chars_dir = base.join("opt/characters");
        let char_dir = chars_dir.join("alfred");
        std::fs::create_dir_all(state_dir.join("wakewords")).unwrap();
        std::fs::create_dir_all(&char_dir).unwrap();

        // Unrelated wake/stop models must never populate the snooze slot.
        std::fs::write(state_dir.join("wakewords/hey_quack.tflite"), b"dummy").unwrap();
        std::fs::write(
            state_dir.join("wakewords/hey_quack.json"),
            r#"{"type":"micro","wake_word":"Hey Quack","model":"hey_quack.tflite","version":2,"micro":{"probability_cutoff":0.9,"sliding_window_size":5}}"#,
        )
        .unwrap();

        let builtin =
            discover_snooze_models(&state_dir, &char_dir, &chars_dir, &["en".into()], "en", "en");
        assert!(
            builtin.iter().all(|m| is_snooze_model_id(&m.id)),
            "unrelated wake models must never populate snooze slot: {builtin:?}"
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

        // User-enrolled `snooze.rpw` in `<state_dir>/wakewords/` overrides built-in cleanly.
        let pcm: Vec<i16> = (0..12_800)
            .map(|i| (8000.0 * (2.0 * std::f32::consts::PI * 360.0 * i as f32 / 16000.0).sin()) as i16)
            .collect();
        let rpw =
            WakewordRef::build_from_pcm_takes("snooze".into(), &[&pcm], Some(0.68), None, 16)
                .unwrap();
        save_enrolled_wakeword(
            &state_dir.join("wakewords"),
            "snooze",
            "Snooze",
            Some("en".into()),
            &rpw,
            false,
            1_700_000_000,
        )
        .unwrap();

        let found =
            discover_snooze_models(&state_dir, &char_dir, &chars_dir, &["en".into()], "en", "en");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "snooze");
        assert_eq!(found[0].engine, WakeEngineKind::Rustpotter);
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
    fn hey_quack_is_multilingual_prefers_builtin_mww_over_legacy_v2_rpw_and_preserves_v3_override() {
        let base = std::env::temp_dir().join(format!("quack-hey-quack-prec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let state_dir = base.join("state");
        let opt_root = base.join("opt");
        let char_dir = opt_root.join("characters/alfred");
        std::fs::create_dir_all(state_dir.join("wakewords")).unwrap();
        std::fs::create_dir_all(opt_root.join("wakewords")).unwrap();
        std::fs::create_dir_all(&char_dir).unwrap();

        // Built-in neural `hey_quack` in `opt/wakewords/` (even if single-language manifest).
        std::fs::write(opt_root.join("wakewords/hey_quack.tflite"), b"dummy").unwrap();
        std::fs::write(
            opt_root.join("wakewords/hey_quack.json"),
            r#"{"type":"micro","wake_word":"Hey Quack","model":"hey_quack.tflite","trained_languages":["en"],"version":2,"micro":{"probability_cutoff":0.9,"sliding_window_size":5}}"#,
        )
        .unwrap();

        // 1. Fresh unit with zero user recordings: built-in hey_quack is multilingual & default.
        let fresh = discover_wake_models(&state_dir, &char_dir, "");
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].id, "hey_quack");
        assert_eq!(fresh[0].engine, WakeEngineKind::MicroWakeWord);
        assert_eq!(fresh[0].language_hint, None);
        assert_eq!(fresh[0].household_subtitle(), "Multilingual · Built-in");
        let active = resolve_active_wake_models(&fresh, &[], None, &[], "", 4);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, "hey_quack");

        // 2. Legacy v2 recorded `hey_quack.rpw` in `<state_dir>/wakewords/` must yield to built-in mWW.
        let pcm: Vec<i16> = (0..12_800)
            .map(|i| (8000.0 * (2.0 * std::f32::consts::PI * 340.0 * i as f32 / 16000.0).sin()) as i16)
            .collect();
        let rpw =
            WakewordRef::build_from_pcm_takes("hey_quack".into(), &[&pcm], Some(0.55), Some(0.42), 16)
                .unwrap();
        rpw.save_to_file(&state_dir.join("wakewords/hey_quack.rpw")).unwrap();
        let v2_sidecar = wakeword::QuackWakeSidecar {
            version: 2,
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            engine: WakeEngineKind::Rustpotter,
            language_hint: Some("en".into()),
            clusters: vec!["hey_quack.rpw".into()],
            calibrated_threshold: 0.55,
            calibrated_avg_threshold: 0.42,
            created_unix: 1_700_000_000,
        };
        std::fs::write(
            state_dir.join("wakewords/hey_quack.quack-wake.json"),
            serde_json::to_string_pretty(&v2_sidecar).unwrap(),
        )
        .unwrap();

        let with_v2 = discover_wake_models(&state_dir, &char_dir, "");
        assert_eq!(with_v2.len(), 1);
        assert_eq!(
            with_v2[0].engine,
            WakeEngineKind::MicroWakeWord,
            "built-in microWakeWord hey_quack must win over legacy v2 Rustpotter recording"
        );
        assert_eq!(with_v2[0].language_hint, None);

        // 3. Explicit v3+ user-recorded `hey_quack` override IS preserved (and stays multilingual).
        save_enrolled_wakeword(
            &state_dir.join("wakewords"),
            "hey_quack",
            "Hey Quack",
            Some("en".into()),
            &rpw,
            false,
            1_700_000_100,
        )
        .unwrap();
        let with_v3 = discover_wake_models(&state_dir, &char_dir, "");
        assert_eq!(with_v3.len(), 1);
        assert_eq!(
            with_v3[0].engine,
            WakeEngineKind::Rustpotter,
            "explicit v3+ user-recorded hey_quack override must be preserved"
        );
        assert_eq!(with_v3[0].language_hint, None);
        assert_eq!(with_v3[0].household_subtitle(), "Multilingual · Recorded · 1 voice");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn open_vocab_overlay_upgrades_default_and_activates_custom_multilingual_phrases() {
        let base = std::env::temp_dir().join(format!(
            "quack-open-vocab-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let zipa_path = base.join("zipa/model.int8.onnx");
        std::fs::create_dir_all(zipa_path.parent().unwrap()).unwrap();
        std::fs::write(&zipa_path, b"stub").unwrap();

        let fallback = vec![WakeWordModelInfo {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            manifest_path: base.join("hey_quack.json"),
            engine: WakeEngineKind::MicroWakeWord,
            cluster_paths: Vec::new(),
            language_hint: None,
            user_recorded: false,
            voice_clusters: 0,
            read_only: true,
            cutoff_override: None,
        }];

        // 1. No ZIPA installed -> fallback untouched.
        let no_zipa = apply_open_vocab_overlay(&fallback, None, &["Computer".into()]);
        assert_eq!(no_zipa[0].engine, WakeEngineKind::MicroWakeWord);

        // 2. ZIPA installed, empty custom phrases -> auto-upgrades "Hey Quack" to OpenVocab.
        let default_ov = apply_open_vocab_overlay(&fallback, Some(&zipa_path), &[]);
        assert_eq!(default_ov[0].id, "hey_quack");
        assert_eq!(default_ov[0].engine, WakeEngineKind::OpenVocab);
        assert_eq!(
            default_ov[0].household_subtitle(),
            "Multilingual · Instant · Any voice"
        );

        // 3. Custom typed phrases in EN + HE + RU -> active immediately without training.
        let custom = vec![
            "Computer".to_string(),
            "שלום קוואק".to_string(),
            "Привет Квак".to_string(),
        ];
        let with_custom = apply_open_vocab_overlay(&fallback, Some(&zipa_path), &custom);
        let active = resolve_active_wake_models_with_custom(
            &with_custom,
            &custom,
            &[],
            None,
            &[],
            "",
            4,
        );
        assert_eq!(active.len(), 3);
        assert!(active.iter().all(|m| m.engine == WakeEngineKind::OpenVocab));
        assert_eq!(active[0].phrase, "Computer");
        assert_eq!(active[1].phrase, "שלום קוואק");
        assert_eq!(active[1].language_hint.as_deref(), Some("he"));
        assert_eq!(active[2].phrase, "Привет Квак");
        assert_eq!(active[2].language_hint.as_deref(), Some("ru"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn neural_wake_overlay_prefers_whisper_wake_with_zipa_fallback_for_uncompiled_custom() {
        let base = std::env::temp_dir().join(format!(
            "quack-whisper-overlay-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let zipa_path = base.join("zipa/model.int8.onnx");
        let wdir = base.join("whisper-wake");
        let presets = wdir.join("presets");
        let adapted = base.join("whisper-adapted");
        std::fs::create_dir_all(zipa_path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&presets).unwrap();
        std::fs::write(&zipa_path, b"stub").unwrap();
        let enc_path = wdir.join("tiny-encoder.int8.onnx");
        std::fs::write(&enc_path, b"stub").unwrap();

        let hq_probe = wakeword::WhisperPhraseProbe {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            language_hint: None,
            dims: 16,
            n_bins: 5,
            win_mel_frames: 100,
            threshold: 0.50,
            media_delta: 0.10,
            sens_delta: 0.25,
            bias: -0.20,
            weights: vec![0.1; 16],
        };
        hq_probe.save_atomic(&presets.join("hey_quack.qwake")).unwrap();
        let pack = wakeword::WhisperWakePack {
            dir: wdir,
            encoder_path: enc_path.clone(),
            neg_bank_path: None,
            presets_dir: presets,
            adapted_dir: Some(adapted.clone()),
        };
        let fallback = vec![WakeWordModelInfo {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            manifest_path: base.join("hey_quack.json"),
            engine: WakeEngineKind::MicroWakeWord,
            cluster_paths: Vec::new(),
            language_hint: None,
            user_recorded: false,
            voice_clusters: 0,
            read_only: true,
            cutoff_override: None,
        }];

        // 1. Default "Hey Quack" upgrades to WhisperWake (beats ZIPA & microWakeWord).
        let def = apply_neural_wake_overlays(&fallback, Some(&pack), Some(&zipa_path), &[]);
        assert_eq!(def[0].engine, WakeEngineKind::WhisperWake);
        assert_eq!(def[0].manifest_path, enc_path);
        assert_eq!(def[0].cluster_paths.len(), 2);
        assert_eq!(def[0].cluster_paths[1], adapted.join("hey_quack.qwake"));

        // 2. Uncompiled arbitrary custom phrase falls back seamlessly to ZIPA OpenVocab, while
        //    compiled "Hey Quack" still uses WhisperWake!
        let mixed = apply_neural_wake_overlays(
            &fallback,
            Some(&pack),
            Some(&zipa_path),
            &["Hey Quack".into(), "Banana Duck".into()],
        );
        let active = resolve_active_wake_models_with_custom(
            &mixed,
            &["Hey Quack".into(), "Banana Duck".into()],
            &[],
            None,
            &[],
            "",
            4,
        );
        assert_eq!(active.len(), 2);
        assert_eq!(active[0].engine, WakeEngineKind::WhisperWake);
        assert_eq!(active[1].engine, WakeEngineKind::OpenVocab);
        assert_eq!(active[1].phrase, "Banana Duck");

        let _ = std::fs::remove_dir_all(&base);
    }
}
