// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Dynamic family Character Pack catalog (`characters/<id>/character.toml`).
//!
//! Matches Home Companion's exact `characters/<id>/character.toml` + `poses/` + `animations/`
//! Pack format. Enforces single-active-character RAM hygiene (never preloads inactive
//! characters; explicitly evicts the previous character's in-memory pose/sheet buffer on switch)
//! and keeps characters OFF by default on pure `#000000` obsidian black until enabled.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// Parsed `#rrggbb` color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RgbHex {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl RgbHex {
    pub fn parse(s: &str) -> Option<Self> {
        let hex = s
            .trim()
            .strip_prefix('#')
            .filter(|h| h.len() == 6 && h.is_ascii())?;
        let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
        let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
        let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
        Some(Self { r, g, b })
    }

    pub fn to_hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }
}

/// Metadata for one installed Character Pack discovered under `characters/<id>/character.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CharacterPack {
    pub id: String,
    pub name: String,
    pub background: String,
    pub background_rgb: RgbHex,
    pub wake_word: String,
    pub voices: Vec<String>,
    pub poses_count: usize,
    pub animations_count: usize,
    #[serde(default)]
    pub has_rig: bool,
    pub thumb_path: Option<String>,
    pub dir: PathBuf,
}

/// Stage height defaults and supported ranges, in centimeters.
#[derive(Debug, Clone, Copy)]
pub struct HeightProfile {
    pub min_cm: u16,
    pub default_cm: u16,
    pub max_cm: u16,
}

pub fn height_profile(role: &str) -> Option<HeightProfile> {
    let (min_cm, default_cm, max_cm) = match role {
        "adult" | "guest" => (140, 180, 210),
        "child" => (50, 72, 150),
        "pet" => (25, 105, 160),
        "extra" => (100, 195, 280),
        _ => return None,
    };
    Some(HeightProfile { min_cm, default_cm, max_cm })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CharacterPresence {
    pub role: String,
    pub height_cm: u16,
}

impl CharacterPresence {
    pub fn new(role: &str, height_cm: Option<u16>) -> Result<Self, String> {
        let role = role.trim().to_ascii_lowercase();
        let profile = height_profile(&role).ok_or("role must be adult, child, pet, or extra")?;
        let cm = height_cm.unwrap_or(profile.default_cm);
        if !(profile.min_cm..=profile.max_cm).contains(&cm) {
            return Err(format!("height for {role} must be {}–{} cm", profile.min_cm, profile.max_cm));
        }
        Ok(Self { role, height_cm: cm })
    }
}

/// Summary entry returned by `character.list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CharacterListItem {
    pub id: String,
    pub name: String,
    pub background: String,
    pub poses_count: usize,
    pub animations_count: usize,
    #[serde(default)]
    pub has_rig: bool,
    #[serde(default)]
    pub has_persona: bool,
    #[serde(default)]
    pub voices: Vec<String>,
    #[serde(default)]
    pub resolved_voice: String,
    pub thumb_path: Option<String>,
    pub enabled: bool,
    pub active: bool,
    #[serde(default)]
    pub is_lead: bool,
    pub visible: bool,
}

/// Result returned when switching the active character via `character.set`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CharacterSwitchResult {
    pub id: String,
    pub name: String,
    pub background: String,
    pub effective_stage_background: String,
    pub visible: bool,
    pub evicted_previous_id: Option<String>,
    pub ram_evicted: bool,
    pub loaded_ram_bytes: usize,
}

#[derive(Debug, Deserialize)]
struct RawCharacterToml {
    format: u32,
    id: String,
    name: String,
    #[serde(default)]
    wake_word: String,
    #[serde(default)]
    colors: BTreeMap<String, String>,
    #[serde(default)]
    animations: BTreeMap<String, toml::Value>,
    #[serde(default)]
    voice: RawVoice,
}

#[derive(Debug, Default, Deserialize)]
struct RawVoice {
    #[serde(default)]
    prefer: Vec<String>,
}

/// In-memory active character buffer (strictly single-character RAM residency).
#[derive(Debug, Default)]
struct ActiveCharacterRam {
    loaded_id: Option<String>,
    decoded_bytes: Vec<u8>,
}

/// Scans `characters_dir` for valid Home Companion Character Packs and manages runtime switching.
pub struct CharacterCatalog {
    characters_dir: PathBuf,
    packs: Mutex<BTreeMap<String, CharacterPack>>,
    ram: Mutex<ActiveCharacterRam>,
}

impl CharacterCatalog {
    /// Resolve character packs relative to the current working directory.
    pub fn default_dir() -> PathBuf {
        let local = PathBuf::from("characters");
        if local.is_dir() {
            return local;
        }
        // Cargo integration tests run from the package directory.
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../characters")
    }

    pub fn scan(characters_dir: impl Into<PathBuf>) -> Self {
        let characters_dir = characters_dir.into();
        let packs = scan_characters_dir(&characters_dir);
        Self {
            characters_dir,
            packs: Mutex::new(packs),
            ram: Mutex::new(ActiveCharacterRam::default()),
        }
    }

    /// Rescan `characters_dir` on disk to pick up newly added family Character Packs at runtime.
    pub fn refresh(&self) {
        let scanned = scan_characters_dir(&self.characters_dir);
        *self.packs.lock().unwrap() = scanned;
    }

    pub fn characters_dir(&self) -> &Path {
        &self.characters_dir
    }

    pub fn get(&self, id: &str) -> Option<CharacterPack> {
        self.packs.lock().unwrap().get(id).cloned()
    }

    pub(crate) fn resolve_story_guest(
        &self,
        reference: &str,
        disabled: &BTreeSet<String>,
    ) -> Option<CharacterPack> {
        let packs = self.packs.lock().unwrap();
        if let Some(pack) = packs.get(reference) {
            return (!disabled.contains(&pack.id)).then(|| pack.clone());
        }
        let name = reference.to_lowercase();
        let mut matching = packs.values().filter(|pack| {
            !disabled.contains(&pack.id) && pack.name.trim().to_lowercase() == name
        });
        let pack = matching.next()?;
        matching.next().is_none().then(|| pack.clone())
    }

    pub fn list(
        &self,
        active_id: &str,
        visible: bool,
        disabled: &BTreeSet<String>,
    ) -> Vec<CharacterListItem> {
        self.list_with_lead(active_id, active_id, visible, disabled)
    }

    pub fn list_with_lead(
        &self,
        active_id: &str,
        lead_id: &str,
        visible: bool,
        disabled: &BTreeSet<String>,
    ) -> Vec<CharacterListItem> {
        self.packs
            .lock()
            .unwrap()
            .values()
            .map(|p| {
                let resolved_voice = match_voice_preference(
                    &p.voices,
                    crate::voice::GEMINI_LIVE_VOICES,
                    crate::voice::DEFAULT_GEMINI_LIVE_VOICE,
                );
                let has_persona =
                    p.dir.join("persona.md").is_file() || p.dir.join("persona.en.md").is_file();
                CharacterListItem {
                    id: p.id.clone(),
                    name: p.name.clone(),
                    background: p.background.clone(),
                    poses_count: p.poses_count,
                    animations_count: p.animations_count,
                    has_rig: p.has_rig,
                    has_persona,
                    voices: p.voices.clone(),
                    resolved_voice,
                    thumb_path: p.thumb_path.clone(),
                    enabled: !disabled.contains(&p.id),
                    active: p.id == active_id,
                    is_lead: p.id == lead_id,
                    visible: visible && p.id == active_id,
                }
            })
            .collect()
    }

    /// Load a character pack's spoken persona brief (`persona.md`, falling back to legacy
    /// `persona.en.md`), stripping HTML license comments and bounding size for prompt safety.
    pub fn load_persona(&self, id: &str) -> Option<String> {
        let dir = self.get(id)?.dir;
        let raw = std::fs::read_to_string(dir.join("persona.md"))
            .or_else(|_| std::fs::read_to_string(dir.join("persona.en.md")))
            .ok()?;
        let cleaned = raw
            .lines()
            .filter(|l| !l.trim_start().starts_with("<!--"))
            .collect::<Vec<_>>()
            .join("\n");
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(trimmed.chars().take(2048).collect())
    }

    /// Pick the first preferred voice from `character.toml` (`[voice] prefer`) that matches
    /// the active voice provider's `supported` voice catalog (case-insensitive), falling back
    /// to `fallback`.
    pub fn resolve_voice(&self, id: &str, supported: &[&str], fallback: &str) -> String {
        let Some(pack) = self.get(id) else {
            return fallback.to_string();
        };
        match_voice_preference(&pack.voices, supported, fallback)
    }

    /// IDs of all installed characters that are currently enabled for rotation.
    pub fn enabled_ids(&self, disabled: &BTreeSet<String>) -> Vec<String> {
        self.packs
            .lock()
            .unwrap()
            .keys()
            .filter(|id| !disabled.contains(*id))
            .cloned()
            .collect()
    }

    /// Effective stage background: pure `#000000` when character is OFF, else the active
    /// character Pack's `[colors].background` (e.g. `#03050d` for Alfred).
    pub fn effective_stage_background(&self, active_id: &str, visible: bool) -> String {
        if !visible {
            return "#000000".to_string();
        }
        self.get(active_id)
            .map(|p| p.background)
            .unwrap_or_else(|| "#03050d".to_string())
    }

    /// Switch active character at runtime, explicitly evicting any previous character's RAM buffer.
    /// When `visible == false`, also drops decoded RAM buffers so hidden characters use 0 bytes.
    pub fn activate(&self, target_id: &str, visible: bool) -> Result<CharacterSwitchResult, String> {
        let Some(pack) = self.get(target_id) else {
            return Err(format!(
                "character pack '{target_id}' not found in {}",
                self.characters_dir.display()
            ));
        };

        let mut ram = self.ram.lock().unwrap();
        let evicted_previous_id = match ram.loaded_id.as_deref() {
            Some(prev) if prev != pack.id || !visible => {
                let prev_owned = prev.to_string();
                ram.decoded_bytes.clear();
                ram.decoded_bytes.shrink_to_fit();
                ram.loaded_id = None;
                Some(prev_owned)
            }
            _ => None,
        };

        if visible {
            // Load ONLY the active character's idle pose bytes into the single-character RAM slot.
            let idle_path = pack.dir.join("poses").join("idle.png");
            let bytes = std::fs::read(&idle_path).unwrap_or_default();
            ram.loaded_id = Some(pack.id.clone());
            ram.decoded_bytes = bytes;
        }

        let loaded_ram_bytes = ram.decoded_bytes.len();
        let effective_stage_background = if visible {
            pack.background.clone()
        } else {
            "#000000".to_string()
        };

        Ok(CharacterSwitchResult {
            id: pack.id,
            name: pack.name,
            background: pack.background,
            effective_stage_background,
            visible,
            evicted_previous_id,
            ram_evicted: true,
            loaded_ram_bytes,
        })
    }

    /// Explicitly evict any loaded character buffer (e.g. when toggled off or rolled back).
    pub fn evict_ram(&self) -> Option<String> {
        let mut ram = self.ram.lock().unwrap();
        let prev = ram.loaded_id.take();
        ram.decoded_bytes.clear();
        ram.decoded_bytes.shrink_to_fit();
        prev
    }

    pub fn loaded_ram_bytes(&self) -> usize {
        self.ram.lock().unwrap().decoded_bytes.len()
    }

    pub fn loaded_character_id(&self) -> Option<String> {
        self.ram.lock().unwrap().loaded_id.clone()
    }
}

fn scan_characters_dir(root: &Path) -> BTreeMap<String, CharacterPack> {
    let mut out = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return out;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        if let Ok(pack) = parse_character_pack(&dir) {
            out.insert(pack.id.clone(), pack);
        }
    }
    out
}

/// Parse and validate one `characters/<id>/character.toml` Pack directory.
pub fn parse_character_pack(dir: &Path) -> Result<CharacterPack, String> {
    let toml_path = dir.join("character.toml");
    let raw_str = std::fs::read_to_string(&toml_path)
        .map_err(|e| format!("read {}: {e}", toml_path.display()))?;
    let raw: RawCharacterToml =
        toml::from_str(&raw_str).map_err(|e| format!("parse {}: {e}", toml_path.display()))?;

    if raw.format != 1 {
        return Err(format!("unsupported character format {}", raw.format));
    }
    let dir_name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if raw.id != dir_name || raw.id.is_empty() {
        return Err(format!(
            "character id '{}' does not match directory '{}'",
            raw.id, dir_name
        ));
    }
    if raw.name.trim().is_empty() {
        return Err("character name is empty".into());
    }
    let bg_str = raw
        .colors
        .get("background")
        .map(String::as_str)
        .unwrap_or("#000000");
    let bg_rgb = RgbHex::parse(bg_str)
        .ok_or_else(|| format!("invalid colors.background '{bg_str}'"))?;

    let poses_dir = dir.join("poses");
    let mut poses_count = 0usize;
    if let Ok(entries) = std::fs::read_dir(&poses_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("png") || e.eq_ignore_ascii_case("webp"))
            {
                poses_count += 1;
            }
        }
    }
    if poses_count == 0 {
        return Err(format!("no pose images found in {}", poses_dir.display()));
    }

    let thumb_path = ["thumb.jpg", "thumb.png"]
        .iter()
        .map(|f| dir.join(f))
        .find(|p| p.is_file())
        .map(|p| p.display().to_string());

    let rig_path = dir.join("rig.json");
    let has_rig = rig_path.is_file();
    let animations_count = if !raw.animations.is_empty() {
        raw.animations.len()
    } else if has_rig {
        count_rig_clips(&rig_path)
    } else {
        0
    };

    Ok(CharacterPack {
        id: raw.id,
        name: raw.name,
        background: bg_rgb.to_hex(),
        background_rgb: bg_rgb,
        wake_word: raw.wake_word,
        voices: raw.voice.prefer,
        poses_count,
        animations_count,
        has_rig,
        thumb_path,
        dir: dir.to_path_buf(),
    })
}

fn match_voice_preference(prefer: &[String], supported: &[&str], fallback: &str) -> String {
    for want in prefer {
        let want = want.trim();
        if want.is_empty() {
            continue;
        }
        if let Some(canon) = supported.iter().find(|s| s.eq_ignore_ascii_case(want)) {
            return (*canon).to_string();
        }
    }
    fallback.to_string()
}

fn count_rig_clips(rig_path: &Path) -> usize {
    let Ok(meta) = std::fs::symlink_metadata(rig_path) else {
        return 0;
    };
    if !meta.is_file() || meta.len() > 256 * 1024 {
        return 0;
    }
    let Ok(bytes) = std::fs::read(rig_path) else {
        return 0;
    };
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return 0;
    };
    val.get("clips")
        .and_then(|c| c.as_object())
        .map_or(0, |m| m.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sounds_pipeline::encode_solid_png;
    use tempfile::tempdir;

    #[test]
    fn scans_real_alfred_and_custom_family_character_packs() {
        let dir = tempdir().unwrap();

        // Create Alfred-compatible Pack (#03050d) and Family Pack (#000000).
        for (id, name, bg) in [
            ("alfred", "Alfred", "#03050d"),
            ("maya", "Maya", "#000000"),
        ] {
            let cdir = dir.path().join(id);
            std::fs::create_dir_all(cdir.join("poses")).unwrap();
            std::fs::write(
                cdir.join("character.toml"),
                format!(
                    "format = 1\nid = \"{id}\"\nname = \"{name}\"\nwake_word = \"Hey {name}\"\n\n[colors]\nbackground = \"{bg}\"\nidle = \"#5a6e8c\"\n"
                ),
            )
            .unwrap();
            let png = encode_solid_png(64, 64, [3, 5, 13]).unwrap();
            std::fs::write(cdir.join("poses/idle.png"), &png).unwrap();
            std::fs::write(cdir.join("poses/speaking.png"), &png).unwrap();
        }

        let catalog = CharacterCatalog::scan(dir.path());
        let list = catalog.list("alfred", false, &BTreeSet::new());
        assert_eq!(list.len(), 2);
        assert!(list.iter().all(|c| c.enabled));
        // Off by default -> pure #000000 stage background and 0 loaded RAM bytes.
        assert_eq!(catalog.effective_stage_background("alfred", false), "#000000");
        assert_eq!(catalog.loaded_ram_bytes(), 0);

        let r1 = catalog.activate("alfred", true).unwrap();
        assert_eq!(r1.background, "#03050d");
        assert_eq!(r1.effective_stage_background, "#03050d");
        assert!(r1.loaded_ram_bytes > 0);
        assert_eq!(r1.evicted_previous_id, None);

        // Switching to Maya evicts Alfred from RAM immediately.
        let r2 = catalog.activate("maya", true).unwrap();
        assert_eq!(r2.id, "maya");
        assert_eq!(r2.background, "#000000");
        assert_eq!(r2.evicted_previous_id.as_deref(), Some("alfred"));
        assert!(r2.ram_evicted);
        assert_eq!(catalog.loaded_character_id().as_deref(), Some("maya"));
    }

    #[test]
    fn detects_rig_json_and_counts_clips_with_safe_fallback() {
        let dir = tempdir().unwrap();
        let pack_dir = dir.path().join("hero");
        std::fs::create_dir_all(pack_dir.join("poses")).unwrap();
        std::fs::write(
            pack_dir.join("character.toml"),
            "format = 1\nid = \"hero\"\nname = \"Hero\"\n[colors]\nbackground = \"#000000\"\n",
        )
        .unwrap();
        let png = encode_solid_png(32, 32, [0, 0, 0]).unwrap();
        std::fs::write(pack_dir.join("poses/idle.png"), &png).unwrap();

        // Valid rig.json with 2 clips and empty TOML [animations].
        std::fs::write(
            pack_dir.join("rig.json"),
            r#"{"version":1,"id":"hero","clips":{"idle":{},"speaking":{}}}"#,
        )
        .unwrap();
        let pack = parse_character_pack(&pack_dir).unwrap();
        assert!(pack.has_rig);
        assert_eq!(pack.animations_count, 2);

        // Corrupt rig.json still sets has_rig = true and falls back animations_count to 0.
        std::fs::write(pack_dir.join("rig.json"), "{invalid json").unwrap();
        let pack_corrupt = parse_character_pack(&pack_dir).unwrap();
        assert!(pack_corrupt.has_rig);
        assert_eq!(pack_corrupt.animations_count, 0);
    }

    #[test]
    fn loads_persona_md_with_legacy_fallback_and_resolves_voice_preferences() {
        let dir = tempdir().unwrap();
        let png = encode_solid_png(32, 32, [3, 5, 13]).unwrap();

        let modern = dir.path().join("bramble");
        std::fs::create_dir_all(modern.join("poses")).unwrap();
        std::fs::write(modern.join("poses/idle.png"), &png).unwrap();
        std::fs::write(
            modern.join("character.toml"),
            "format = 1\nid = \"bramble\"\nname = \"Bramble\"\n[colors]\nbackground = \"#03050d\"\n[voice]\nprefer = [\"onyx\", \"charon\", \"orus\"]\n",
        )
        .unwrap();
        std::fs::write(
            modern.join("persona.md"),
            "<!-- SPDX-License-Identifier: CC0-1.0 -->\nYou are Bramble, a gentle woodland storyteller.\n",
        )
        .unwrap();
        std::fs::write(modern.join("persona.en.md"), "Legacy fallback should not win.").unwrap();

        let legacy = dir.path().join("legacy");
        std::fs::create_dir_all(legacy.join("poses")).unwrap();
        std::fs::write(legacy.join("poses/idle.png"), &png).unwrap();
        std::fs::write(
            legacy.join("character.toml"),
            "format = 1\nid = \"legacy\"\nname = \"Legacy\"\n[colors]\nbackground = \"#03050d\"\n[voice]\nprefer = [\"unknown_voice\"]\n",
        )
        .unwrap();
        std::fs::write(
            legacy.join("persona.en.md"),
            "<!-- SPDX-License-Identifier: CC0-1.0 -->\nYou are Legacy.\n",
        )
        .unwrap();

        let catalog = CharacterCatalog::scan(dir.path());
        assert_eq!(
            catalog.load_persona("bramble").as_deref(),
            Some("You are Bramble, a gentle woodland storyteller.")
        );
        assert_eq!(
            catalog.load_persona("legacy").as_deref(),
            Some("You are Legacy.")
        );
        assert_eq!(
            catalog.resolve_voice("bramble", crate::voice::GEMINI_LIVE_VOICES, "Puck"),
            "Charon"
        );
        assert_eq!(
            catalog.resolve_voice("bramble", crate::voice::OPENAI_REALTIME_VOICES, "alloy"),
            "onyx"
        );
        assert_eq!(
            catalog.resolve_voice("legacy", crate::voice::GEMINI_LIVE_VOICES, "Puck"),
            "Puck"
        );

        let listed = catalog.list_with_lead("legacy", "bramble", true, &BTreeSet::new());
        let bramble_item = listed.iter().find(|i| i.id == "bramble").unwrap();
        assert!(bramble_item.is_lead);
        assert!(!bramble_item.active);
        assert!(bramble_item.has_persona);
        assert_eq!(bramble_item.resolved_voice, "Charon");
    }
}
