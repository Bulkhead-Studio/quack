// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Post-install microWakeWord v2 model discovery and runtime hot-swap helpers.
//!
//! Scans user-writable `<state_dir>/wakewords/`, system `/opt/home-companion/wakewords/`
//! (or `<character_dir>/../../wakewords/`), and `<character_dir>/wakeword/` so households can
//! drop any microWakeWord v2 `<name>.json` + `<name>.tflite` pair post-install and switch
//! wake words live on-device in Settings or via voice/MCP without rebuilding.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeWordModelInfo {
    /// Stable lowercase identifier (filename stem, e.g. `"okay_nabu"`, `"hey_jarvis"`).
    pub id: String,
    /// Human-readable display phrase (e.g. `"Okay Nabu"`, `"Hey Jarvis"`, `"Okay Alfred"`).
    pub phrase: String,
    /// Absolute/resolved path to the `.json` microWakeWord manifest on disk.
    pub manifest_path: PathBuf,
}

/// Format raw manifest wake phrases nicely (`"okay alfred"` → `"Okay Alfred"`, preserving
/// already-capitalized phrases like `"Okay Nabu"` or `"Hey Jarvis"`).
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

fn parse_manifest(path: &Path) -> Option<WakeWordModelInfo> {
    if path.extension().and_then(|e| e.to_str()) != Some("json") {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    if v.get("type").and_then(|t| t.as_str()) != Some("micro") {
        return None;
    }
    let model_file = v.get("model").and_then(|m| m.as_str())?;
    let tflite_path = path.parent()?.join(model_file);
    if !tflite_path.is_file() {
        return None;
    }
    let id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())?;
    let phrase_raw = v.get("wake_word").and_then(|w| w.as_str()).unwrap_or(&id);
    Some(WakeWordModelInfo {
        id,
        phrase: format_wake_phrase(phrase_raw),
        manifest_path: path.to_path_buf(),
    })
}

fn scan_dir(dir: &Path, seen: &mut HashSet<String>, out: &mut Vec<WakeWordModelInfo>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
        .collect();
    paths.sort();
    for path in paths {
        if let Some(info) = parse_manifest(&path)
            && seen.insert(info.id.clone())
        {
            out.push(info);
        }
    }
}

/// Discover all valid installed microWakeWord v2 models (user drop-ins take priority over
/// system models, which take priority over the character's default wake word).
pub fn discover_wake_models(
    state_dir: &Path,
    character_dir: &Path,
    configured_model: &str,
) -> Vec<WakeWordModelInfo> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    // 1. Post-install user drop-in directory (`<state_dir>/wakewords/`).
    scan_dir(&state_dir.join("wakewords"), &mut seen, &mut out);

    // 2. System/shipped wake word pack directory beside `characters/` (e.g. `/opt/home-companion/wakewords/`).
    if let Some(opt_root) = character_dir.parent().and_then(|p| p.parent()) {
        scan_dir(&opt_root.join("wakewords"), &mut seen, &mut out);
    }
    let system_dir = Path::new("/opt/home-companion/wakewords");
    if system_dir.is_dir() {
        scan_dir(system_dir, &mut seen, &mut out);
    }

    // 3. Explicit `[wake_word] model` path from `home-companion.toml`.
    if !configured_model.trim().is_empty() {
        let p = Path::new(configured_model.trim());
        if let Some(info) = parse_manifest(p)
            && seen.insert(info.id.clone())
        {
            out.push(info);
        }
    }

    // 4. Character's built-in default wakeword directory.
    scan_dir(&character_dir.join("wakeword"), &mut seen, &mut out);

    out.sort_by(|a, b| a.phrase.to_ascii_lowercase().cmp(&b.phrase.to_ascii_lowercase()));
    out
}

/// Resolve the active wake word model from persisted preference (ID, phrase, or path),
/// falling back to `[wake_word] model` and then the first discovered model.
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
    models.first().cloned()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_and_resolves_post_install_wake_models() {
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
        write_pair(&state_dir.join("wakewords"), "okay_quack", "okay quack");

        let models = discover_wake_models(&state_dir, &char_dir, "");
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].phrase, "Okay Alfred");
        assert_eq!(models[1].phrase, "Okay Quack");

        let resolved = resolve_wake_model(&models, Some("okay_quack"), "").unwrap();
        assert_eq!(resolved.id, "okay_quack");
        assert_eq!(resolved.phrase, "Okay Quack");

        let cycled = next_wake_model(&models, "okay_quack").unwrap();
        assert_eq!(cycled.id, "okay_alfred");

        let _ = std::fs::remove_dir_all(&base);
    }
}
