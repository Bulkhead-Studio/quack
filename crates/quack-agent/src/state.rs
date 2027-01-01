// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Persistent appliance state, layout validation, timers, Sounds catalog, and optional Home adapter.
//!
//! Uses Quack's 4-word vocabulary: **App**, **Tool**, **Pack**, **Integration**.
//! All settings mutations are revision-checked (`expected_revision`) and pushed onto a
//! persisted atomic undo stack so `settings.undo` survives restarts.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Supported clock faces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockFace {
    Flip,
    MintLight,
    Analog,
    Night,
}

impl ClockFace {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Flip => "flip",
            Self::MintLight => "mint_light",
            Self::Analog => "analog",
            Self::Night => "night",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "flip" => Some(Self::Flip),
            "mint_light" | "mint" | "minimal" => Some(Self::MintLight),
            "analog" => Some(Self::Analog),
            "night" => Some(Self::Night),
            _ => None,
        }
    }
}

/// Curated Quack OS v3 color palettes (`citrus` default, `alabaster`, `lagoon`)
/// plus legacy v1 accent presets preserved so existing persisted device state
/// and backups deserialize cleanly without migration breakage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccentPreset {
    #[default]
    Citrus,
    Alabaster,
    Lagoon,
    // Legacy v1 presets retained for persisted JSON and backup compatibility.
    Ivory,
    Sage,
    Glacier,
    Amber,
    Terracotta,
}

impl AccentPreset {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Citrus => "citrus",
            Self::Alabaster => "alabaster",
            Self::Lagoon => "lagoon",
            Self::Ivory => "ivory",
            Self::Sage => "sage",
            Self::Glacier => "glacier",
            Self::Amber => "amber",
            Self::Terracotta => "terracotta",
        }
    }

    /// Resolve any v3 palette or legacy persisted preset into its canonical Quack OS v3
    /// palette identifier (`"citrus"`, `"alabaster"`, or `"lagoon"`).
    /// Dark-background legacy presets stay on dark v3 palettes so existing appliances
    /// never unexpectedly flip to light-mode `alabaster` on upgrade.
    pub fn palette_id(&self) -> &'static str {
        match self {
            Self::Alabaster => "alabaster",
            Self::Lagoon | Self::Sage | Self::Glacier => "lagoon",
            Self::Citrus | Self::Ivory | Self::Amber | Self::Terracotta => "citrus",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "citrus" => Some(Self::Citrus),
            "alabaster" => Some(Self::Alabaster),
            "lagoon" => Some(Self::Lagoon),
            "ivory" => Some(Self::Ivory),
            "sage" => Some(Self::Sage),
            "glacier" => Some(Self::Glacier),
            "amber" => Some(Self::Amber),
            "terracotta" => Some(Self::Terracotta),
            _ => None,
        }
    }
}

/// Supported Apps launcher presentations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LauncherMode {
    Carousel,
    Watch,
    Grid,
}

impl LauncherMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Carousel => "carousel",
            Self::Watch => "watch",
            Self::Grid => "grid",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "carousel" => Some(Self::Carousel),
            "watch" => Some(Self::Watch),
            "grid" => Some(Self::Grid),
            _ => None,
        }
    }
}

/// Runtime language and locale configuration (`[quack.locale]`).
///
/// Public OSS default is English-only; households configure additional spoken languages
/// (e.g. `["en", "he", "ru"]`) at runtime in `home-companion.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocaleConfig {
    /// Primary UI language tag (e.g. `"en"`, `"he"`, `"ru"`).
    pub ui_language: String,
    /// Spoken languages the voice companion should understand and reply in.
    pub spoken_languages: Vec<String>,
    /// When true, follow the user's detected spoken language across turns and Sound Pack titles.
    pub follow_spoken_language: bool,
}

impl Default for LocaleConfig {
    fn default() -> Self {
        Self {
            ui_language: "en".to_string(),
            spoken_languages: vec!["en".to_string()],
            follow_spoken_language: true,
        }
    }
}

/// Maximum number of household spoken languages derived or unioned automatically.
pub const MAX_SPOKEN_LANGUAGES: usize = 4;

/// UI language codes with supported display/toast translations in the repository.
pub const SUPPORTED_UI_LANGUAGES: &[&str] = &["en", "he", "ru", "it"];

impl LocaleConfig {
    /// Normalize language tags (trimmed, lowercase, deduplicated, non-empty fallbacks).
    pub fn normalized(&self) -> Self {
        let ui = normalize_lang_tag(&self.ui_language);
        let ui_language = if ui.is_empty() { "en".to_string() } else { ui };
        let mut spoken_languages = Vec::new();
        for raw in &self.spoken_languages {
            if spoken_languages.len() >= MAX_SPOKEN_LANGUAGES {
                break;
            }
            let tag = normalize_lang_tag(raw);
            if !tag.is_empty() && !spoken_languages.contains(&tag) {
                spoken_languages.push(tag);
            }
        }
        if spoken_languages.is_empty() {
            spoken_languages.push(ui_language.clone());
        }
        Self {
            ui_language,
            spoken_languages,
            follow_spoken_language: self.follow_spoken_language,
        }
    }

    /// True when the locale is still at the unconfigured stock single-English default.
    pub fn is_stock_default(&self) -> bool {
        let norm = self.normalized();
        norm.ui_language == "en"
            && norm.spoken_languages.len() == 1
            && norm.spoken_languages[0] == "en"
    }

    /// Seed an unconfigured locale from the first Owner device's preferred languages.
    ///
    /// - `ui_language`: first normalized tag with a supported UI translation, else `"en"`.
    /// - `spoken_languages`: normalized unique tags in preference order, capped at [`MAX_SPOKEN_LANGUAGES`]
    ///   (falling back to `[ui_language]` when no valid tags are provided).
    pub fn seed_from_owner_languages(&self, raw_languages: &[String]) -> Self {
        let spoken = normalize_lang_list(raw_languages);
        if spoken.is_empty() {
            return self.normalized();
        }
        let ui_language = spoken
            .iter()
            .find(|code| is_supported_ui_language(code))
            .cloned()
            .unwrap_or_else(|| "en".to_string());
        Self {
            ui_language,
            spoken_languages: spoken,
            follow_spoken_language: self.follow_spoken_language,
        }
    }

    /// Union normalized preferred languages from an additional paired device into `spoken_languages`
    /// without altering `ui_language`, reordering existing entries, or removing configured languages.
    pub fn union_spoken_languages(&self, raw_languages: &[String]) -> Self {
        let mut out = self.normalized();
        for raw in raw_languages {
            if out.spoken_languages.len() >= MAX_SPOKEN_LANGUAGES {
                break;
            }
            let tag = normalize_lang_tag(raw);
            if !tag.is_empty() && !out.spoken_languages.contains(&tag) {
                out.spoken_languages.push(tag);
            }
        }
        out
    }

    /// Human-readable display names for configured spoken languages (for dynamic prompt assembly).
    pub fn spoken_language_display_names(&self) -> Vec<String> {
        self.normalized()
            .spoken_languages
            .into_iter()
            .map(|code| language_display_name(&code))
            .collect()
    }
}

/// Normalize a BCP-47 / ISO-639 language tag to canonical lowercase 2–3 ASCII alpha base form
/// (e.g. `"he-IL"` -> `"he"`, `"iw"` -> `"he"`, `"zh-Hans"` -> `"zh"`).
/// Returns an empty string for invalid tags.
pub fn normalize_lang_tag(lang: &str) -> String {
    let trimmed = lang.trim().to_ascii_lowercase();
    let base = trimmed
        .split(['-', '_'])
        .next()
        .unwrap_or("")
        .trim();
    if !(2..=3).contains(&base.len()) || !base.bytes().all(|b| b.is_ascii_alphabetic()) {
        return String::new();
    }
    match base {
        "iw" => "he".to_string(),
        "in" => "id".to_string(),
        "ji" => "yi".to_string(),
        other => other.to_string(),
    }
}

/// Normalize, deduplicate (preserving preference order), and cap a sequence of language tags at
/// [`MAX_SPOKEN_LANGUAGES`].
pub fn normalize_lang_list<I, S>(langs: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out = Vec::new();
    for raw in langs {
        if out.len() >= MAX_SPOKEN_LANGUAGES {
            break;
        }
        let tag = normalize_lang_tag(raw.as_ref());
        if !tag.is_empty() && !out.contains(&tag) {
            out.push(tag);
        }
    }
    out
}

/// Whether `code` has a supported UI locale translation.
pub fn is_supported_ui_language(code: &str) -> bool {
    let norm = normalize_lang_tag(code);
    !norm.is_empty() && SUPPORTED_UI_LANGUAGES.contains(&norm.as_str())
}

/// Suggest an unambiguous local spoken language `(iso_code, display_label)` from an IANA timezone
/// for single-language browsers (e.g. mobile Safari reporting only `["en-US"]` in `Asia/Jerusalem`).
pub fn suggested_region_language(time_zone: &str) -> Option<(&'static str, &'static str)> {
    match time_zone.trim() {
        "Asia/Jerusalem" | "Asia/Tel_Aviv" | "Israel" => Some(("he", "Hebrew")),
        "Europe/Rome" | "Europe/Vatican" | "Europe/San_Marino" => Some(("it", "Italian")),
        "Asia/Tokyo" | "Japan" => Some(("ja", "Japanese")),
        "Asia/Seoul" | "ROK" => Some(("ko", "Korean")),
        "Europe/Paris" => Some(("fr", "French")),
        "Europe/Berlin" | "Europe/Vienna" => Some(("de", "German")),
        "Europe/Madrid"
        | "Atlantic/Canary"
        | "America/Mexico_City"
        | "America/Bogota"
        | "America/Lima"
        | "America/Santiago"
        | "America/Argentina/Buenos_Aires" => Some(("es", "Spanish")),
        "Europe/Moscow"
        | "Europe/Samara"
        | "Asia/Yekaterinburg"
        | "Asia/Novosibirsk"
        | "Asia/Vladivostok" => Some(("ru", "Russian")),
        "Europe/Kyiv" | "Europe/Kiev" => Some(("uk", "Ukrainian")),
        "Europe/Warsaw" => Some(("pl", "Polish")),
        "Europe/Amsterdam" => Some(("nl", "Dutch")),
        "Europe/Stockholm" => Some(("sv", "Swedish")),
        "Europe/Oslo" => Some(("no", "Norwegian")),
        "Europe/Copenhagen" => Some(("da", "Danish")),
        "Europe/Helsinki" => Some(("fi", "Finnish")),
        "Europe/Athens" => Some(("el", "Greek")),
        "Europe/Lisbon" | "America/Sao_Paulo" => Some(("pt", "Portuguese")),
        "Europe/Istanbul" | "Asia/Istanbul" => Some(("tr", "Turkish")),
        "Europe/Prague" => Some(("cs", "Czech")),
        "Europe/Budapest" => Some(("hu", "Hungarian")),
        "Europe/Bucharest" => Some(("ro", "Romanian")),
        "Asia/Shanghai" | "Asia/Taipei" | "Asia/Chongqing" => Some(("zh", "Chinese")),
        "Asia/Bangkok" => Some(("th", "Thai")),
        "Asia/Ho_Chi_Minh" | "Asia/Saigon" => Some(("vi", "Vietnamese")),
        "Asia/Jakarta" => Some(("id", "Indonesian")),
        "Asia/Riyadh" | "Asia/Dubai" | "Africa/Cairo" => Some(("ar", "Arabic")),
        "Asia/Kolkata" | "Asia/Calcutta" => Some(("hi", "Hindi")),
        _ => None,
    }
}

/// Human-readable language label for standard ISO-639-1 codes.
pub fn language_display_name(code: &str) -> String {
    match normalize_lang_tag(code).as_str() {
        "en" => "English".to_string(),
        "he" | "iw" => "Hebrew (עברית)".to_string(),
        "ru" => "Russian (Русский)".to_string(),
        "es" => "Spanish (Español)".to_string(),
        "fr" => "French (Français)".to_string(),
        "de" => "German (Deutsch)".to_string(),
        "it" => "Italian (Italiano)".to_string(),
        "pt" => "Portuguese (Português)".to_string(),
        "ar" => "Arabic (العربية)".to_string(),
        "ja" => "Japanese (日本語)".to_string(),
        "zh" => "Chinese (中文)".to_string(),
        "ko" => "Korean (한국어)".to_string(),
        other if !other.is_empty() => other.to_string(),
        _ => "English".to_string(),
    }
}

/// Household Focus mode. Sleep also enables the dim, still clock.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FocusMode {
    #[default]
    Off,
    DoNotDisturb,
    Sleep,
}

impl FocusMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::DoNotDisturb => "do_not_disturb",
            Self::Sleep => "sleep",
        }
    }

    pub fn from_str_loose(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().replace([' ', '-'], "_").as_str() {
            "off" | "none" => Some(Self::Off),
            "do_not_disturb" | "dnd" => Some(Self::DoNotDisturb),
            "sleep" | "night" | "bedtime" => Some(Self::Sleep),
            _ => None,
        }
    }

    pub fn is_quiet(self) -> bool {
        self != Self::Off
    }

    pub fn is_sleep(self) -> bool {
        self == Self::Sleep
    }

    fn with_patch(self, focus_mode: Option<Self>, night_mode: Option<bool>) -> Self {
        focus_mode.unwrap_or(match night_mode {
            Some(true) => Self::Sleep,
            Some(false) if self.is_sleep() => Self::Off,
            _ => self,
        })
    }
}

/// Display orientation policy (`auto` follows the hardware accelerometer; `landscape` / `portrait`
/// lock the active stance).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrientationMode {
    #[default]
    Auto,
    Landscape,
    Portrait,
}

impl OrientationMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Landscape => "landscape",
            Self::Portrait => "portrait",
        }
    }

    pub fn from_str_loose(raw: &str) -> Option<Self> {
        match raw
            .trim()
            .to_ascii_lowercase()
            .replace([' ', '-'], "_")
            .as_str()
        {
            "auto" | "automatic" | "unlocked" => Some(Self::Auto),
            "landscape" | "horizontal" | "lock_landscape" | "locked_landscape" => {
                Some(Self::Landscape)
            }
            "portrait" | "vertical" | "lock_portrait" | "locked_portrait" => Some(Self::Portrait),
            _ => None,
        }
    }
}

/// Live runtime display orientation telemetry exposed by `display.orientation_get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayOrientationSnapshot {
    pub active_stance: String,
    pub rotation_deg: u16,
    pub viewport: [u32; 2],
    pub sensor_available: bool,
}

impl Default for DisplayOrientationSnapshot {
    fn default() -> Self {
        Self {
            active_stance: "landscape".to_string(),
            rotation_deg: 270,
            viewport: [1280, 800],
            sensor_available: false,
        }
    }
}

/// Hard cap on simultaneously active wake words / languages.
pub const MAX_ACTIVE_WAKE_WORDS: usize = 4;

/// Validates, trims, and deduplicates up to [`MAX_ACTIVE_WAKE_WORDS`] zero-training text wake phrases.
pub fn normalize_custom_wake_phrases(raw: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for entry in raw {
        let clean = entry.split_whitespace().collect::<Vec<_>>().join(" ");
        if clean.is_empty() {
            continue;
        }
        let n = clean.chars().count();
        if n < 2 {
            return Err(format!(
                "custom wake phrase '{clean}' is too short (minimum 2 characters)"
            ));
        }
        if n > 48 {
            return Err(format!(
                "custom wake phrase is too long ({n} > 48 characters)"
            ));
        }
        if !clean.chars().any(char::is_alphabetic) {
            return Err(format!(
                "custom wake phrase '{clean}' must include spoken letters"
            ));
        }
        if seen.insert(clean.to_lowercase()) {
            out.push(clean);
        }
        if out.len() > MAX_ACTIVE_WAKE_WORDS {
            return Err(format!(
                "up to {MAX_ACTIVE_WAKE_WORDS} custom wake phrases can be active at once"
            ));
        }
    }
    Ok(out)
}

/// Summary of one discovered wake-word model surfaced by `wake.list` and Settings UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeModelSummary {
    pub id: String,
    pub phrase: String,
    pub engine: String,
    #[serde(default)]
    pub language_hint: Option<String>,
    pub active: bool,
    pub user_recorded: bool,
    pub voice_clusters: u8,
    pub read_only: bool,
}

/// Live snapshot of an on-device wake-word enrollment session (`wake.enroll_status`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WakeEnrollSnapshot {
    pub active: bool,
    /// `"idle" | "choose_preset" | "recording" | "testing" | "saving" | "done" | "error"`
    pub stage: String,
    pub id: String,
    pub phrase: String,
    #[serde(default)]
    pub language_hint: Option<String>,
    pub take_index: u8,
    pub takes_required: u8,
    pub voice_cluster: u8,
    pub heard_count: u32,
    pub level: f32,
    pub prompt: String,
    pub hint: String,
    pub can_add_voice: bool,
    pub can_save: bool,
    #[serde(default)]
    pub error: Option<String>,
}

/// Narrow backend trait connecting `quack-agent` `wake.*` tools to `home-companion`.
pub trait WakeToolBackend: Send + Sync {
    fn list_models(&self, active_ids: &[String]) -> Vec<WakeModelSummary>;
    fn enroll_start(
        &self,
        phrase: Option<String>,
        language_hint: Option<String>,
        append_to_id: Option<String>,
    ) -> Result<WakeEnrollSnapshot, String>;
    fn enroll_status(&self) -> WakeEnrollSnapshot;
    fn enroll_cancel(&self) -> WakeEnrollSnapshot;
    fn delete_model(&self, id: &str) -> Result<bool, String>;
    /// Validates custom open-vocabulary text phrases against the appliance's G2P compiler,
    /// slot cap, and installed open-vocab pack availability before saving.
    fn validate_custom_phrases(&self, _phrases: &[String]) -> Result<(), String> {
        Ok(())
    }
}

/// Public summary of an on-device alarm exposed via `alarm.*` tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlarmSummary {
    pub id: u32,
    pub hour: u8,
    pub minute: u8,
    pub days: u8,
    pub on: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default)]
    pub sunrise_mins: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<String>,
}

/// Every supplied selector must describe the same alarm. Selection runs under
/// the owning store's lock or on the core event loop, in the mutation itself.
#[derive(Debug, Clone)]
pub struct AlarmTarget {
    selectors: Vec<AlarmSelector>,
    toggled: Option<AlarmToggles>,
}

pub(crate) type AlarmToggles = std::sync::Arc<Mutex<BTreeSet<u32>>>;

#[derive(Debug, Clone)]
enum AlarmSelector {
    Id(u32),
    Time(u8, u8),
    Label(String),
}

impl AlarmTarget {
    pub(crate) fn time(raw: &str) -> Result<(u8, u8), String> {
        let raw = raw.trim().to_ascii_lowercase();
        let (clock, pm) = match raw.strip_suffix("am") {
            Some(t) => (t, Some(false)),
            None => raw
                .strip_suffix("pm")
                .map_or((raw.as_str(), None), |t| (t, Some(true))),
        };
        let (h, m) = clock.split_once(':').ok_or("expected alarm time HH:MM")?;
        let hour = h.trim().parse::<u8>().map_err(|_| "invalid alarm hour")?;
        let minute = m.trim().parse::<u8>().map_err(|_| "invalid alarm minute")?;
        let hour = match pm {
            Some(pm) if (1..=12).contains(&hour) => hour % 12 + if pm { 12 } else { 0 },
            None if hour < 24 => hour,
            _ => return Err("invalid alarm hour".into()),
        };
        if minute >= 60 {
            return Err("invalid alarm minute".into());
        }
        Ok((hour, minute))
    }

    pub fn parse(args: &Value) -> Result<Self, String> {
        let mut selectors = Vec::new();
        for key in ["id", "time", "label"] {
            let Some(value) = args.get(key) else { continue };
            if key == "id"
                && let Some(id) = value.as_u64()
            {
                selectors.push(AlarmSelector::Id(
                    u32::try_from(id).map_err(|_| "invalid alarm ID")?,
                ));
                continue;
            }
            let text = value
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("invalid alarm selector")?;
            // The granular ID slot also accepts a time or a label. Explicit
            // labels such as "1" are always labels, even when an ID exists.
            selectors.push(if key == "id" && text.bytes().all(|b| b.is_ascii_digit()) {
                AlarmSelector::Id(text.parse().map_err(|_| "invalid alarm ID")?)
            } else if key == "time" || (key == "id" && text.contains(':')) {
                let (h, m) = Self::time(text)?;
                AlarmSelector::Time(h, m)
            } else {
                AlarmSelector::Label(text.to_lowercase())
            });
        }
        if selectors.is_empty() {
            return Err("alarm requires id, time, or label".into());
        }
        let toggled = crate::voice_memory::CURRENT_REQUEST
            .try_with(|r| r.alarm_toggles.clone())
            .ok();
        Ok(Self { selectors, toggled })
    }

    /// Call under the mutation lock, after resolving all selectors. A retry
    /// can name the same alarm by label, time or ID, even in a parallel batch.
    pub fn repeat_toggle(&self, id: u32) -> bool {
        let duplicate = self
            .toggled
            .as_ref()
            .is_some_and(|seen| !seen.lock().unwrap().insert(id));
        if duplicate {
            log::info!(event = "quack_alarm_toggle_retry"; "Kept the previously toggled alarm state");
        }
        duplicate
    }

    pub fn unique_index(&self, alarms: impl Iterator<Item = AlarmSummary>) -> Result<usize, String> {
        let mut matches = alarms.enumerate().filter(|(_, alarm)| {
            self.selectors.iter().all(|key| match key {
                AlarmSelector::Id(id) => alarm.id == *id,
                AlarmSelector::Time(h, m) => (alarm.hour, alarm.minute) == (*h, *m),
                AlarmSelector::Label(label) => alarm
                    .label
                    .as_deref()
                    .is_some_and(|s| s.trim().to_lowercase() == *label),
            })
        });
        let (index, _) = matches.next().ok_or("no alarm matches that request")?;
        if matches.next().is_some() {
            log::info!(event = "quack_alarm_ambiguous"; "Declined a change matching multiple alarms");
            return Err("multiple alarms match. Ask which alarm to change.".into());
        }
        Ok(index)
    }
}

/// Narrow backend trait connecting `quack-agent` `alarm.*` tools to `quack` core alarms.
pub trait AlarmToolBackend: Send + Sync {
    fn list_alarms(&self) -> Vec<AlarmSummary>;
    fn set_alarm(
        &self,
        hour: u8,
        minute: u8,
        days: u8,
        label: Option<String>,
        sunrise_mins: u8,
        tone: Option<String>,
    ) -> Result<AlarmSummary, String>;
    fn toggle_alarm(
        &self,
        target: AlarmTarget,
        enabled: Option<bool>,
    ) -> Result<AlarmSummary, String>;
    fn cancel_alarm(&self, target: AlarmTarget) -> Result<AlarmSummary, String>;
}

fn default_wake_sensitivity() -> String {
    "normal".to_string()
}

/// Normalize a wake sensitivity string (`"less" | "normal" | "more"`).
pub fn normalize_wake_sensitivity(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "less" | "low" => Some("less"),
        "normal" | "medium" | "default" => Some("normal"),
        "more" | "high" => Some("more"),
        _ => None,
    }
}

/// Persisted device settings with monotonic revision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceSettings {
    pub revision: u64,
    pub volume: u8,
    pub brightness: u8,
    pub night_mode: bool,
    #[serde(default)]
    pub focus_mode: FocusMode,
    pub speech_pace: f32,
    pub clock_face: ClockFace,
    #[serde(default)]
    pub accent: AccentPreset,
    pub launcher: LauncherMode,
    #[serde(default = "default_character_id")]
    pub active_character_id: String,
    /// Dedicated Assistant Lead voice character ID (persists across group / presence mode).
    /// `None` follows `active_character_id`.
    #[serde(default)]
    pub lead_character_id: Option<String>,
    #[serde(default)]
    pub disabled_characters: BTreeSet<String>,
    pub character_visible: bool,
    #[serde(default = "default_true")]
    pub presence_auto_sync: bool,
    #[serde(default)]
    pub custom_family_group: Vec<String>,
    /// Character IDs in back-to-front stage order.
    #[serde(default)]
    pub character_order: Vec<String>,
    /// Per-character measurements which override installation defaults.
    #[serde(default)]
    pub character_heights_cm: BTreeMap<String, u16>,
    pub muted: bool,
    pub active_app: String,
    pub rtl_enabled: bool,
    pub clock_scale: f32,
    #[serde(default)]
    pub orientation_mode: OrientationMode,
    #[serde(default)]
    pub locale: LocaleConfig,
    /// True once `locale` has been explicitly configured via TOML sync or `settings.patch`.
    #[serde(default)]
    pub locale_explicit: bool,
    /// Legacy single wake word model ID or manifest path override. Kept for backward compat.
    #[serde(default)]
    pub wake_word: Option<String>,
    /// Up to 4 simultaneously active wake word IDs. Empty falls back to `wake_word` / config.
    #[serde(default)]
    pub active_wake_words: Vec<String>,
    /// Up to 4 user-typed open-vocabulary wake phrases (any script/language, zero training).
    #[serde(default)]
    pub custom_wake_phrases: Vec<String>,
    /// Household wake sensitivity (`"less" | "normal" | "more"`).
    #[serde(default = "default_wake_sensitivity")]
    pub wake_sensitivity: String,
    /// Play a soft audible chime on hands-free wake-word detection (on by default;
    /// suppressed automatically in Do Not Disturb and Sleep Focus).
    #[serde(default = "default_true")]
    pub wake_chime: bool,
    /// True once `wake_chime` was explicitly toggled via `settings.patch`, so
    /// `[quack.wake].wake_chime` in `quack.toml` acts as the install default until overridden.
    #[serde(default)]
    pub wake_chime_explicit: bool,
    /// Play a soft cue when a voice response takes a moment.
    #[serde(default = "default_true")]
    pub thinking_chime: bool,
    /// Play a closing cue when Quack stops listening for a follow-up.
    #[serde(default)]
    pub conversation_end_chime: bool,
    #[serde(default)]
    pub screensaver_enabled: bool,
    #[serde(default = "default_screensaver_idle_seconds")]
    pub screensaver_idle_seconds: u32,
    #[serde(default = "default_screensaver_slide_seconds")]
    pub screensaver_slide_seconds: u32,
    #[serde(default = "default_screensaver_style")]
    pub screensaver_style: String,
    #[serde(default = "default_screensaver_album_mix")]
    pub screensaver_album_mix: String,
    #[serde(default = "default_true")]
    pub screensaver_show_clock: bool,
    #[serde(default = "default_true")]
    pub screensaver_show_caption: bool,
    #[serde(default = "default_true")]
    pub screensaver_on_this_day: bool,
    /// Built-in VCNL4200 wave-to-wake and room/near approach wake.
    #[serde(default = "default_true")]
    pub presence_auto_wake: bool,
    /// Opt-in auto soft-sleep (`backlight = 0`) when the room is dark or empty.
    #[serde(default)]
    pub presence_dark_sleep: bool,
    /// Close hand-wave gestures to snooze ringing timers and alarms.
    #[serde(default = "default_true")]
    pub presence_wave_gestures: bool,
    /// Opt-in pulsed FMCW ultrasonic approach sensing (off by default for pet safety).
    #[serde(default)]
    pub presence_ultrasonic: bool,
    /// Pause ultrasonic sensing automatically when only a pet helper is home.
    #[serde(default = "default_true")]
    pub presence_ultrasonic_pet_pause: bool,
    /// Seconds of empty/idle time before auto soft-sleep triggers (`30..=3600`).
    #[serde(default = "default_presence_empty_sleep_secs")]
    pub presence_empty_sleep_secs: u32,
    /// Enable silent First-Sight Morning Weather ambient reveals.
    #[serde(default = "default_true")]
    pub morning_weather_enabled: bool,
    /// Inclusive local start hour (`0..=23`) for Morning Weather ambient reveals.
    #[serde(default = "default_morning_weather_start_hour")]
    pub morning_weather_start_hour: u8,
    /// Exclusive local end hour (`0..=23`) for Morning Weather ambient reveals.
    #[serde(default = "default_morning_weather_end_hour")]
    pub morning_weather_end_hour: u8,
    /// Auto-dismiss dwell duration in seconds (`5..=180`) for Morning Weather reveals.
    #[serde(default = "default_morning_weather_dwell_secs")]
    pub morning_weather_dwell_secs: u32,
    /// Persistent user-selected Home weather location display name.
    #[serde(default)]
    pub weather_location_name: Option<String>,
    /// Persistent user-selected Home weather latitude (`-90.0..=90.0`).
    #[serde(default)]
    pub weather_latitude: Option<f64>,
    /// Persistent user-selected Home weather longitude (`-180.0..=180.0`).
    #[serde(default)]
    pub weather_longitude: Option<f64>,
    /// Persistent weather unit preference (`Some(true)` = °F, `Some(false)` = °C).
    #[serde(default)]
    pub weather_fahrenheit: Option<bool>,
    /// Optional user-configured monthly API credit budget cap in USD (e.g. `10.0`).
    #[serde(default)]
    pub monthly_budget_usd: Option<f64>,
    /// Billing-cycle reset day of month (`1..=28`, default `1`).
    #[serde(default = "default_budget_reset_day")]
    pub budget_reset_day: u8,
    /// Preferred live voice provider (`"auto" | "gemini" | "openai_codex" | "xai_grok"`, default `"auto"`).
    #[serde(default = "default_voice_provider")]
    pub voice_provider: String,
    /// Per-display setting. Never inherited from voice or synchronized across rooms.
    #[serde(default)]
    pub image_provider: crate::cloud_media::ImageProviderChoice,
    /// Whether `voice_provider` was explicitly chosen via Companion / `settings.patch` (including `"auto"`).
    #[serde(default)]
    pub voice_provider_explicit: bool,
    /// Preferred ChatGPT Live voice name (`"sol"`, `"arbor"`, `"breeze"`, etc., default `"sol"`).
    #[serde(default = "default_codex_voice")]
    pub codex_voice: String,
    /// Whether `codex_voice` was explicitly chosen via Phone Companion / settings patch (so
    /// `quack.toml` `[quack.voice].codex_voice` wins until the user explicitly overrides it).
    #[serde(default)]
    pub codex_voice_explicit: bool,
    /// Preferred Grok Voice name (`"ara"`, `"eve"`, `"rex"`, `"sal"`, `"leo"`, default `"ara"`).
    #[serde(default = "default_xai_voice")]
    pub xai_voice: String,
    /// Whether `xai_voice` was explicitly chosen via Phone Companion / settings patch (so
    /// `quack.toml` `[quack.voice].xai_voice` wins until the user explicitly overrides it).
    #[serde(default)]
    pub xai_voice_explicit: bool,
    /// Explicit per-display overrides of Home defaults (`"palette"`, `"clock_face"`,
    /// `"screensaver"`, `"voice_provider"`). Empty means this display follows all Home defaults.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub home_overrides: BTreeSet<String>,
}

/// Canonical keys supported in `DeviceSettings.home_overrides`.
pub const HOME_OVERRIDE_KEYS: &[&str] = &["palette", "clock_face", "screensaver", "voice_provider"];

fn default_budget_reset_day() -> u8 {
    crate::api_usage::DEFAULT_BUDGET_RESET_DAY
}

fn default_voice_provider() -> String {
    "auto".to_string()
}

fn default_codex_voice() -> String {
    crate::voice_openai_codex::DEFAULT_CODEX_LIVE_VOICE.to_string()
}

fn default_xai_voice() -> String {
    crate::voice_xai_grok::DEFAULT_XAI_LIVE_VOICE.to_string()
}

fn default_character_id() -> String {
    "alfred".to_string()
}

fn default_screensaver_idle_seconds() -> u32 {
    60
}

fn default_screensaver_slide_seconds() -> u32 {
    18
}

fn default_screensaver_style() -> String {
    "memories".to_string()
}

fn default_screensaver_album_mix() -> String {
    "alternate".to_string()
}

fn default_presence_empty_sleep_secs() -> u32 {
    300
}

fn default_morning_weather_start_hour() -> u8 {
    5
}

fn default_morning_weather_end_hour() -> u8 {
    11
}

fn default_morning_weather_dwell_secs() -> u32 {
    25
}

impl Default for DeviceSettings {
    fn default() -> Self {
        Self {
            revision: 1,
            volume: 65,
            brightness: 80,
            night_mode: false,
            focus_mode: FocusMode::Off,
            speech_pace: 1.0,
            clock_face: ClockFace::MintLight,
            accent: AccentPreset::default(),
            launcher: LauncherMode::Grid,
            active_character_id: default_character_id(),
            lead_character_id: None,
            disabled_characters: BTreeSet::new(),
            character_visible: false, // Alfred off by default on pure #000000 black
            presence_auto_sync: true,
            custom_family_group: Vec::new(),
            character_order: Vec::new(),
            character_heights_cm: BTreeMap::new(),
            muted: false,
            active_app: "clock".to_string(),
            rtl_enabled: true,
            clock_scale: 1.0,
            orientation_mode: OrientationMode::Auto,
            locale: LocaleConfig::default(),
            locale_explicit: false,
            wake_word: None,
            active_wake_words: Vec::new(),
            custom_wake_phrases: Vec::new(),
            wake_sensitivity: default_wake_sensitivity(),
            wake_chime: true,
            wake_chime_explicit: false,
            thinking_chime: true,
            conversation_end_chime: false,
            screensaver_enabled: false,
            screensaver_idle_seconds: default_screensaver_idle_seconds(),
            screensaver_slide_seconds: default_screensaver_slide_seconds(),
            screensaver_style: default_screensaver_style(),
            screensaver_album_mix: default_screensaver_album_mix(),
            screensaver_show_clock: true,
            screensaver_show_caption: true,
            screensaver_on_this_day: true,
            presence_auto_wake: true,
            presence_dark_sleep: false,
            presence_wave_gestures: true,
            presence_ultrasonic: false,
            presence_ultrasonic_pet_pause: true,
            presence_empty_sleep_secs: default_presence_empty_sleep_secs(),
            morning_weather_enabled: true,
            morning_weather_start_hour: default_morning_weather_start_hour(),
            morning_weather_end_hour: default_morning_weather_end_hour(),
            morning_weather_dwell_secs: default_morning_weather_dwell_secs(),
            weather_location_name: None,
            weather_latitude: None,
            weather_longitude: None,
            weather_fahrenheit: None,
            monthly_budget_usd: None,
            budget_reset_day: default_budget_reset_day(),
            voice_provider: default_voice_provider(),
            image_provider: Default::default(),
            voice_provider_explicit: false,
            codex_voice: default_codex_voice(),
            codex_voice_explicit: false,
            xai_voice: default_xai_voice(),
            xai_voice_explicit: false,
            home_overrides: BTreeSet::new(),
        }
    }
}

/// Patch payload for `settings.patch`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SettingsPatch {
    pub expected_revision: Option<u64>,
    pub volume: Option<u8>,
    pub brightness: Option<u8>,
    pub night_mode: Option<bool>,
    pub focus_mode: Option<FocusMode>,
    pub speech_pace: Option<f32>,
    pub clock_face: Option<ClockFace>,
    pub accent: Option<AccentPreset>,
    pub launcher: Option<LauncherMode>,
    pub active_character_id: Option<String>,
    /// Set dedicated Assistant Lead voice character ID; empty string `""` reverts to following `active_character_id`.
    pub lead_character_id: Option<String>,
    pub disabled_characters: Option<BTreeSet<String>>,
    pub character_visible: Option<bool>,
    pub presence_auto_sync: Option<bool>,
    pub custom_family_group: Option<Vec<String>>,
    #[serde(default)]
    pub character_order: Option<Vec<String>>,
    #[serde(default)]
    pub character_order_move: Option<(String, i32)>,
    /// Merge the supplied measurements. Null removes an override.
    pub character_heights_cm: Option<BTreeMap<String, Option<u16>>>,
    pub family_group_member: Option<(String, bool)>,
    pub muted: Option<bool>,
    pub rtl_enabled: Option<bool>,
    pub clock_scale: Option<f32>,
    pub orientation_mode: Option<OrientationMode>,
    pub locale: Option<LocaleConfig>,
    /// Set wake word model ID/path; empty string `""` resets to default.
    pub wake_word: Option<String>,
    /// Replace active concurrent wake words (up to 4 IDs).
    pub active_wake_words: Option<Vec<String>>,
    /// Replace user-typed open-vocabulary wake phrases (up to 4 arbitrary phrases, any language).
    pub custom_wake_phrases: Option<Vec<String>>,
    /// Set wake sensitivity (`"less" | "normal" | "more"`).
    pub wake_sensitivity: Option<String>,
    /// Toggle the soft audible wake chime on hands-free wake-word detection.
    pub wake_chime: Option<bool>,
    pub thinking_chime: Option<bool>,
    pub conversation_end_chime: Option<bool>,
    pub screensaver_enabled: Option<bool>,
    pub screensaver_idle_seconds: Option<u32>,
    pub screensaver_slide_seconds: Option<u32>,
    pub screensaver_style: Option<String>,
    pub screensaver_album_mix: Option<String>,
    pub screensaver_show_clock: Option<bool>,
    pub screensaver_show_caption: Option<bool>,
    pub screensaver_on_this_day: Option<bool>,
    pub presence_auto_wake: Option<bool>,
    pub presence_dark_sleep: Option<bool>,
    pub presence_wave_gestures: Option<bool>,
    pub presence_ultrasonic: Option<bool>,
    pub presence_ultrasonic_pet_pause: Option<bool>,
    pub presence_empty_sleep_secs: Option<u32>,
    pub morning_weather_enabled: Option<bool>,
    pub morning_weather_start_hour: Option<u8>,
    pub morning_weather_end_hour: Option<u8>,
    pub morning_weather_dwell_secs: Option<u32>,
    pub weather_location_name: Option<String>,
    pub weather_latitude: Option<f64>,
    pub weather_longitude: Option<f64>,
    pub weather_fahrenheit: Option<bool>,
    pub weather_location_clear: Option<bool>,
    pub monthly_budget_usd: Option<f64>,
    pub monthly_budget_clear: Option<bool>,
    pub budget_reset_day: Option<u8>,
    /// Live voice provider routing (`"auto" | "gemini" | "openai_codex" | "xai_grok"`).
    pub voice_provider: Option<String>,
    pub image_provider: Option<crate::cloud_media::ImageProviderChoice>,
    /// Preferred ChatGPT Live voice (`"sol"`, `"arbor"`, `"breeze"`, etc.).
    pub codex_voice: Option<String>,
    /// Preferred Grok Voice (`"ara"`, `"eve"`, `"rex"`, `"sal"`, `"leo"`).
    pub xai_voice: Option<String>,
    /// Replace per-display Home override keys (`"palette"`, `"clock_face"`, `"screensaver"`, `"voice_provider"`).
    pub home_overrides: Option<BTreeSet<String>>,
}

/// Declarative layout proposal validated by `layout.preview` and committed by `layout.apply`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayoutProposal {
    pub clock_face: ClockFace,
    pub launcher: LauncherMode,
    pub character_visible: bool,
    #[serde(default = "default_clock_scale")]
    pub clock_scale: f32,
    #[serde(default)]
    pub night_mode: Option<bool>,
    pub focus_mode: Option<FocusMode>,
    #[serde(default = "default_true")]
    pub rtl_ready: bool,
    #[serde(default = "default_true")]
    pub include_stop_control: bool,
    #[serde(default = "default_true")]
    pub include_talk_control: bool,
}

fn default_clock_scale() -> f32 {
    1.0
}

fn default_true() -> bool {
    true
}

// Installation settings and legacy pack controls remain available to maintenance tools.
pub(crate) const MAINTENANCE_SETTINGS: &[&str] = &[
    "active_character_id",
    "lead_character_id",
    "disabled_characters",
    "character_visible",
    "presence_auto_sync",
    "custom_family_group",
    "character_order",
    "character_order_move",
    "character_heights_cm",
    "family_group_member",
    "orientation_mode",
];

pub(crate) fn retired_character_app(app: &str) -> bool {
    ["characters", "character-library", "library"]
        .iter()
        .any(|id| app.trim().eq_ignore_ascii_case(id))
}

impl DeviceSettings {
    /// Dedicated Assistant Lead voice character ID (falls back to `active_character_id` when unset).
    pub fn effective_lead_character_id(&self) -> &str {
        self.lead_character_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.active_character_id.as_str())
    }
}

/// Resolve the effective live voice provider for telemetry (`ai_config.voice_runtime.effective_voice_provider`).
///
/// Explicit non-`"auto"` routing always resolves to the chosen provider. When set to `"auto"`,
/// prefers a currently active runtime provider if present, otherwise mirrors live candidate
/// precedence (`local_realtime` -> `local_modular` -> `xai_grok` -> `openai_codex` -> `gemini` -> `"auto"`).
pub fn resolve_effective_voice_provider(
    settings: &DeviceSettings,
    ai_config: &crate::ai_config::RuntimeAiConfig,
    saved_auth: &crate::ai_auth_store::PersistedAiAuth,
    active_provider: Option<&str>,
) -> String {
    let pref = settings.voice_provider.trim().to_ascii_lowercase();
    if !pref.is_empty() && pref != "auto" {
        return pref;
    }
    if let Some(active) = active_provider.map(str::trim).filter(|s| !s.is_empty()) {
        return active.to_ascii_lowercase();
    }
    if ai_config.has_local_realtime() {
        return "local_realtime".to_string();
    }
    if ai_config.has_local_modular() {
        return "local_modular".to_string();
    }
    if saved_auth.providers.contains_key("xai_oauth") {
        return "xai_grok".to_string();
    }
    if saved_auth.providers.contains_key("openai_codex") {
        return "openai_codex".to_string();
    }
    if saved_auth.providers.contains_key("gemini")
        || std::env::var("GEMINI_API_KEY")
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
    {
        return "gemini".to_string();
    }
    "auto".to_string()
}

/// Canonical voice routing & credential readiness evaluated on-device so MCP, Web Companion,
/// and native iOS agree on whether the active voice route can actually connect.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoiceReadiness {
    pub voice_provider: String,
    pub voice_provider_explicit: bool,
    pub effective_voice_provider: String,
    pub following_home_voice: bool,
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unready_reason: Option<String>,
    pub has_local_realtime: bool,
    pub has_local_modular: bool,
}

/// Evaluate whether this display's selected voice provider has local credentials/endpoints ready.
pub fn evaluate_voice_readiness(
    settings: &DeviceSettings,
    ai_config: &crate::ai_config::RuntimeAiConfig,
    saved_auth: &crate::ai_auth_store::PersistedAiAuth,
    active_provider: Option<&str>,
) -> VoiceReadiness {
    let has_local_realtime = ai_config.has_local_realtime();
    let has_local_modular = ai_config.has_local_modular();
    let has_openai_codex = saved_auth.providers.contains_key("openai_codex");
    let has_xai_oauth = saved_auth.providers.contains_key("xai_oauth");
    let has_gemini = saved_auth.providers.contains_key("gemini")
        || std::env::var("GEMINI_API_KEY")
            .ok()
            .is_some_and(|v| !v.trim().is_empty());

    let pref = {
        let trimmed = settings.voice_provider.trim().to_ascii_lowercase();
        if trimmed.is_empty() {
            "auto".to_string()
        } else {
            trimmed
        }
    };
    let effective_voice_provider =
        resolve_effective_voice_provider(settings, ai_config, saved_auth, active_provider);
    let following_home_voice = !settings.home_overrides.contains("voice_provider");

    let (ready, unready_reason) = match pref.as_str() {
        "local_realtime" => (
            has_local_realtime,
            (!has_local_realtime).then(|| "local_realtime_not_configured".to_string()),
        ),
        "local_modular" => (
            has_local_modular,
            (!has_local_modular).then(|| "local_modular_not_configured".to_string()),
        ),
        "openai_codex" => (
            has_openai_codex,
            (!has_openai_codex).then(|| "openai_codex_not_connected".to_string()),
        ),
        "xai_grok" => (
            has_xai_oauth,
            (!has_xai_oauth).then(|| "xai_oauth_not_connected".to_string()),
        ),
        "gemini" => (
            has_gemini,
            (!has_gemini).then(|| "gemini_not_connected".to_string()),
        ),
        "auto" => {
            let any_ready = has_local_realtime
                || has_local_modular
                || has_openai_codex
                || has_xai_oauth
                || has_gemini;
            (
                any_ready,
                (!any_ready).then(|| "no_voice_provider_configured".to_string()),
            )
        }
        _ => (false, Some("unknown_voice_provider".to_string())),
    };

    VoiceReadiness {
        voice_provider: pref,
        voice_provider_explicit: settings.voice_provider_explicit,
        effective_voice_provider,
        following_home_voice,
        ready,
        unready_reason,
        has_local_realtime,
        has_local_modular,
    }
}

/// Keeps `custom_family_group` and `disabled_characters` disjoint so a character explicitly
/// selected for display can never be silently hidden by a stale `disabled_characters` entry.
fn sanitize_character_selection(settings: &mut DeviceSettings) {
    for id in &settings.custom_family_group {
        settings.disabled_characters.remove(id);
    }
    if settings.character_visible
        && !settings.active_character_id.is_empty()
        && settings.custom_family_group.is_empty()
    {
        settings
            .disabled_characters
            .remove(&settings.active_character_id);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayoutValidation {
    pub valid: bool,
    pub checks: Vec<String>,
    pub errors: Vec<String>,
    pub stage_background: String,
    pub preview_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedSettings {
    current: DeviceSettings,
    undo_stack: Vec<DeviceSettings>,
}

/// Revisioned settings store with atomic disk persistence and undo history.
pub struct SettingsStore {
    path: PathBuf,
    inner: Mutex<PersistedSettings>,
    writes: Mutex<()>,
    staged_preview: Mutex<Option<(String, LayoutProposal)>>,
    app_open_seq: AtomicU64,
}

fn migrate_focus(settings: &mut Value) {
    if let Some(fields) = settings.as_object_mut() {
        let sleep = match fields.get("focus_mode") {
            Some(mode) => mode.as_str() == Some("sleep"),
            None => {
                let sleep = fields.get("night_mode").and_then(Value::as_bool) == Some(true);
                fields.insert("focus_mode".into(), json!(if sleep { "sleep" } else { "off" }));
                sleep
            }
        };
        fields.insert("night_mode".into(), json!(sleep));
    }
}

fn load_persisted_settings_file(path: &Path) -> Result<PersistedSettings, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut json: Value =
        serde_json::from_str(&raw).map_err(|e| format!("parse {}: {e}", path.display()))?;
    if let Some(current) = json.get_mut("current") {
        migrate_focus(current);
    }
    if let Some(history) = json.get_mut("undo_stack").and_then(Value::as_array_mut) {
        history.iter_mut().for_each(migrate_focus);
    }
    let mut persisted: PersistedSettings =
        serde_json::from_value(json).map_err(|e| format!("parse {}: {e}", path.display()))?;
    for settings in std::iter::once(&mut persisted.current).chain(&mut persisted.undo_stack) {
        sanitize_character_selection(settings);
        if retired_character_app(&settings.active_app) {
            settings.active_app = "clock".into();
        }
        settings.budget_reset_day = settings.budget_reset_day.clamp(1, 28);
        if let Some(cap) = settings.monthly_budget_usd {
            settings.monthly_budget_usd =
                crate::api_usage::validate_monthly_budget_usd(Some(cap)).ok().flatten();
        }
        settings.voice_provider =
            crate::voice_openai_codex::VoiceProviderPreference::parse(&settings.voice_provider)
                .unwrap_or_default()
                .as_str()
                .to_string();
        if settings.voice_provider != default_voice_provider() {
            settings.voice_provider_explicit = true;
        }
        settings.codex_voice =
            crate::voice_openai_codex::resolve_chatgpt_live_voice(&settings.codex_voice)
                .to_string();
        if settings.codex_voice != crate::voice_openai_codex::DEFAULT_CODEX_LIVE_VOICE {
            settings.codex_voice_explicit = true;
        }
        settings.xai_voice =
            crate::voice_xai_grok::resolve_xai_live_voice(&settings.xai_voice).to_string();
        if settings.xai_voice != crate::voice_xai_grok::DEFAULT_XAI_LIVE_VOICE {
            settings.xai_voice_explicit = true;
        }
        settings.home_overrides = settings
            .home_overrides
            .iter()
            .filter_map(|raw| {
                let norm = raw.trim().to_ascii_lowercase();
                HOME_OVERRIDE_KEYS
                    .iter()
                    .find(|k| **k == norm)
                    .map(|k| (*k).to_string())
            })
            .collect();
    }
    Ok(persisted)
}

impl SettingsStore {
    /// Reads persisted settings from `dir/settings.json` (falling back to `.bak` and defaults)
    /// without creating directories or writing/rotating any files on disk.
    ///
    /// INVARIANT: Read-only CLI helpers (`quack check-config`, `preflight-json`, `wake-test`)
    /// MUST call `load_readonly` so running them as `root` can never clobber `quack:quack`
    /// ownership on `/var/lib/quack/settings.json`.
    pub fn load_readonly(dir: &Path) -> DeviceSettings {
        let path = dir.join("settings.json");
        let bak_path = crate::backup::backup_sidecar_path(&path).ok();
        if path.exists() {
            match load_persisted_settings_file(&path) {
                Ok(p) => return p.current,
                Err(primary_err) => {
                    tracing::warn!(error = %primary_err, "settings.json unreadable; checking .bak fallback");
                    if let Some(Ok(bak)) = bak_path
                        .as_deref()
                        .filter(|p| p.exists())
                        .map(load_persisted_settings_file)
                    {
                        return bak.current;
                    }
                }
            }
        } else if let Some(Ok(bak)) = bak_path
            .as_deref()
            .filter(|p| p.exists())
            .map(load_persisted_settings_file)
        {
            return bak.current;
        }
        DeviceSettings::default()
    }

    pub fn open(dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("create settings dir: {e}"))?;
        let path = dir.join("settings.json");
        let bak_path = crate::backup::backup_sidecar_path(&path).ok();
        let (persisted, loaded_from_primary) = if path.exists() {
            match load_persisted_settings_file(&path) {
                Ok(p) => (p, true),
                Err(primary_err) => {
                    tracing::warn!(error = %primary_err, "settings.json unreadable; checking .bak fallback");
                    let recovered = match bak_path
                        .as_deref()
                        .filter(|p| p.exists())
                        .map(load_persisted_settings_file)
                    {
                        Some(Ok(bak)) => bak,
                        Some(Err(bak_err)) => {
                            tracing::warn!(error = %bak_err, "settings.json.bak also unreadable; falling back to defaults");
                            PersistedSettings {
                                current: DeviceSettings::default(),
                                undo_stack: Vec::new(),
                            }
                        }
                        None => PersistedSettings {
                            current: DeviceSettings::default(),
                            undo_stack: Vec::new(),
                        },
                    };
                    (recovered, false)
                }
            }
        } else if let Some(Ok(bak)) = bak_path.as_deref().filter(|p| p.exists()).map(load_persisted_settings_file) {
            (bak, false)
        } else {
            (
                PersistedSettings {
                    current: DeviceSettings::default(),
                    undo_stack: Vec::new(),
                },
                false,
            )
        };
        let store = Self {
            path,
            inner: Mutex::new(persisted),
            writes: Mutex::new(()),
            staged_preview: Mutex::new(None),
            app_open_seq: AtomicU64::new(0),
        };
        if !loaded_from_primary {
            store.persist(&store.inner.lock().unwrap())?;
        }
        Ok(store)
    }

    fn persist(&self, settings: &PersistedSettings) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(settings).map_err(|e| e.to_string())?;
        crate::backup::write_file_atomic_durable_with_bak(&self.path, &bytes, 0o600)
            .map_err(|e| format!("persist settings: {e}"))
    }

    fn update(
        &self,
        change: impl FnOnce(&mut PersistedSettings) -> Result<(), String>,
    ) -> Result<DeviceSettings, String> {
        // Serialize writes from HA, touch, voice, and MCP. UI readers can keep using
        // the committed state during disk I/O, including when a write fails.
        let _write = self.writes.lock().unwrap();
        let mut next = self.inner.lock().unwrap().clone();
        change(&mut next)?;
        self.persist(&next)?;
        let current = next.current.clone();
        *self.inner.lock().unwrap() = next;
        Ok(current)
    }

    pub fn get(&self) -> DeviceSettings {
        self.inner.lock().unwrap().current.clone()
    }

    /// Synchronously executes `f` while holding the settings mutex only when Focus Mode is not
    /// `Sleep`, preventing a concurrent transition into Sleep mode from interleaving between
    /// authorization and outbound transport enqueueing.
    pub fn with_awake_lock<R>(&self, f: impl FnOnce() -> R) -> Option<R> {
        let guard = self.inner.lock().unwrap();
        if guard.current.focus_mode.is_sleep() {
            return None;
        }
        Some(f())
    }

    pub fn undo_depth(&self) -> usize {
        self.inner.lock().unwrap().undo_stack.len()
    }

    pub fn patch(&self, patch: SettingsPatch) -> Result<DeviceSettings, String> {
        self.update(|g| {
            if let Some(expected) = patch.expected_revision
                && expected != g.current.revision
            {
                return Err(format!(
                    "revision mismatch: expected {expected}, current is {}",
                    g.current.revision
                ));
            }
            if let Some(vol) = patch.volume
                && vol > 100
            {
                return Err("volume must be within 0..=100".into());
            }
            if let Some(b) = patch.brightness
                && b > 100
            {
                return Err("brightness must be within 0..=100".into());
            }
            if let Some(pace) = patch.speech_pace
                && !(0.5..=2.0).contains(&pace)
            {
                return Err("speech_pace must be within 0.5..=2.0".into());
            }
            if let Some(scale) = patch.clock_scale
                && !(0.75..=1.5).contains(&scale)
            {
                return Err("clock_scale must be within 0.75..=1.5 to prevent 1280x800 overflow".into());
            }
            if let Some(hour) = patch.morning_weather_start_hour
                && hour > 23
            {
                return Err("morning_weather_start_hour must be within 0..=23".into());
            }
            if let Some(hour) = patch.morning_weather_end_hour
                && hour > 23
            {
                return Err("morning_weather_end_hour must be within 0..=23".into());
            }
            if let Some(dwell) = patch.morning_weather_dwell_secs
                && !(5..=180).contains(&dwell)
            {
                return Err("morning_weather_dwell_secs must be within 5..=180".into());
            }
            if let Some(lat) = patch.weather_latitude
                && (!lat.is_finite() || !(-90.0..=90.0).contains(&lat))
            {
                return Err("weather_latitude must be within -90.0..=90.0".into());
            }
            if let Some(lon) = patch.weather_longitude
                && (!lon.is_finite() || !(-180.0..=180.0).contains(&lon))
            {
                return Err("weather_longitude must be within -180.0..=180.0".into());
            }
            let validated_monthly_budget = match patch.monthly_budget_usd {
                Some(v) => crate::api_usage::validate_monthly_budget_usd(Some(v))?,
                None => None,
            };
            let validated_budget_reset_day = match patch.budget_reset_day {
                Some(day) => Some(crate::api_usage::validate_budget_reset_day(day)?),
                None => None,
            };
            let validated_voice_provider = match patch.voice_provider {
                Some(raw) => {
                    let parsed =
                        crate::voice_openai_codex::VoiceProviderPreference::parse(&raw)
                            .ok_or_else(|| {
                                "voice_provider must be auto, local_realtime, local_modular, gemini, openai_codex, or xai_grok"
                                    .to_string()
                            })?;
                    Some(parsed.as_str().to_string())
                }
                None => None,
            };
            let validated_codex_voice = match patch.codex_voice {
                Some(raw) => {
                    let trimmed = raw.trim();
                    let matched = crate::voice_openai_codex::CHATGPT_LIVE_VOICES
                        .iter()
                        .find(|v| v.eq_ignore_ascii_case(trimmed))
                        .copied()
                        .ok_or_else(|| {
                            format!(
                                "codex_voice must be one of: {}",
                                crate::voice_openai_codex::CHATGPT_LIVE_VOICES.join(", ")
                            )
                        })?;
                    Some(matched.to_string())
                }
                None => None,
            };
            let validated_xai_voice = match patch.xai_voice {
                Some(raw) => {
                    let trimmed = raw.trim();
                    let matched = crate::voice_xai_grok::GROK_LIVE_VOICES
                        .iter()
                        .find(|v| v.eq_ignore_ascii_case(trimmed))
                        .copied()
                        .ok_or_else(|| {
                            format!(
                                "xai_voice must be one of: {}",
                                crate::voice_xai_grok::GROK_LIVE_VOICES.join(", ")
                            )
                        })?;
                    Some(matched.to_string())
                }
                None => None,
            };
            let validated_home_overrides = match patch.home_overrides {
                Some(raw_set) => {
                    let mut clean = BTreeSet::new();
                    for raw in raw_set {
                        let norm = raw.trim().to_ascii_lowercase();
                        let Some(canon) = HOME_OVERRIDE_KEYS.iter().find(|k| **k == norm) else {
                            return Err(format!(
                                "home_overrides entries must be in: {}",
                                HOME_OVERRIDE_KEYS.join(", ")
                            ));
                        };
                        clean.insert((*canon).to_string());
                    }
                    Some(clean)
                }
                None => None,
            };
            let validated_screensaver_style = match patch.screensaver_style {
                Some(s) => {
                    let norm = s.trim().to_ascii_lowercase();
                    if !matches!(norm.as_str(), "memories" | "diptych" | "classic") {
                        return Err("screensaver_style must be memories, diptych, or classic".into());
                    }
                    Some(norm)
                }
                None => None,
            };
            let validated_screensaver_album_mix = match patch.screensaver_album_mix {
                Some(s) => {
                    let norm = s.trim().to_ascii_lowercase();
                    if !matches!(norm.as_str(), "alternate" | "shuffle") {
                        return Err("screensaver_album_mix must be alternate or shuffle".into());
                    }
                    Some(norm)
                }
                None => None,
            };

            let prev = g.current.clone();
            g.undo_stack.push(prev);
            if g.undo_stack.len() > 32 {
                g.undo_stack.remove(0);
            }
            let cur = &mut g.current;
            if let Some(v) = patch.volume {
                cur.volume = v;
            }
            if let Some(v) = patch.brightness {
                cur.brightness = v;
            }
            cur.focus_mode = cur.focus_mode.with_patch(patch.focus_mode, patch.night_mode);
            cur.night_mode = cur.focus_mode.is_sleep();
            if let Some(v) = patch.speech_pace {
                cur.speech_pace = v;
            }
            if let Some(v) = patch.clock_face {
                cur.clock_face = v;
            }
            if let Some(v) = patch.accent {
                cur.accent = v;
            }
            if let Some(v) = patch.launcher {
                cur.launcher = v;
            }
            let had_explicit_group = patch.custom_family_group.is_some();
            let had_member_toggle = patch.family_group_member.is_some();
            if let Some(v) = patch.active_character_id {
                cur.disabled_characters.remove(&v);
                cur.active_character_id = v.clone();
                if !cur.presence_auto_sync && !had_explicit_group && !had_member_toggle {
                    cur.custom_family_group = vec![v];
                }
            }
            if let Some(v) = patch.lead_character_id {
                let trimmed = v.trim();
                cur.lead_character_id = (!trimmed.is_empty()).then(|| trimmed.to_string());
            }
            if let Some(v) = patch.disabled_characters {
                cur.disabled_characters = v;
                cur.custom_family_group
                    .retain(|id| !cur.disabled_characters.contains(id));
            }
            if let Some(v) = patch.character_visible {
                cur.character_visible = v;
            }
            if let Some(v) = patch.presence_auto_sync {
                let switching_to_manual = cur.presence_auto_sync && !v;
                cur.presence_auto_sync = v;
                if switching_to_manual
                    && !had_explicit_group
                    && !had_member_toggle
                    && cur.custom_family_group.is_empty()
                    && cur.character_visible
                    && !cur.active_character_id.is_empty()
                    && !cur.disabled_characters.contains(&cur.active_character_id)
                {
                    cur.custom_family_group.push(cur.active_character_id.clone());
                }
            }
            if let Some(v) = patch.custom_family_group {
                for id in &v {
                    cur.disabled_characters.remove(id);
                }
                cur.custom_family_group = v;
            }
            if let Some((id, included)) = patch.family_group_member {
                if included {
                    cur.disabled_characters.remove(&id);
                    if !cur.presence_auto_sync
                        && cur.custom_family_group.is_empty()
                        && cur.character_visible
                        && !cur.active_character_id.is_empty()
                        && cur.active_character_id != id
                        && !cur.disabled_characters.contains(&cur.active_character_id)
                    {
                        cur.custom_family_group.push(cur.active_character_id.clone());
                    }
                    if !cur.custom_family_group.contains(&id) {
                        cur.custom_family_group.push(id.clone());
                    }
                    if !cur.presence_auto_sync {
                        cur.character_visible = true;
                        if cur.custom_family_group.len() == 1 {
                            cur.active_character_id = id;
                        }
                    }
                } else {
                    if !cur.presence_auto_sync
                        && cur.custom_family_group.is_empty()
                        && cur.active_character_id == id
                    {
                        cur.character_visible = false;
                    } else {
                        cur.custom_family_group.retain(|member| member != &id);
                        if !cur.presence_auto_sync {
                            if cur.custom_family_group.len() == 1 {
                                cur.active_character_id = cur.custom_family_group[0].clone();
                            } else if cur.custom_family_group.is_empty() {
                                cur.character_visible = false;
                            }
                        }
                    }
                }
            }
            if let Some(order) = patch.character_order {
                cur.character_order.clear();
                for id in order {
                    let id = id.trim();
                    if !id.is_empty() && !cur.character_order.iter().any(|existing| existing == id)
                    {
                        cur.character_order.push(id.to_owned());
                    }
                }
            }
            if let Some((id, delta)) = patch.character_order_move {
                let id = id.trim();
                let order = &mut cur.character_order;
                let index = order
                    .iter()
                    .position(|existing| existing == id)
                    .or_else(|| {
                        let active = cur.active_character_id == id
                            || cur.custom_family_group.iter().any(|member| member == id);
                        if !id.is_empty() && active && !cur.disabled_characters.contains(id) {
                            order.push(id.to_owned());
                            Some(order.len() - 1)
                        } else {
                            None
                        }
                    });
                if let Some(index) = index {
                    let target = index
                        .saturating_add_signed(delta as isize)
                        .min(order.len() - 1);
                    let member = order.remove(index);
                    order.insert(target, member);
                }
            }
            if let Some(heights) = patch.character_heights_cm {
                for (id, height) in heights {
                    let id = id.trim().to_ascii_lowercase();
                    if id.is_empty() {
                        return Err("character height requires an id".into());
                    }
                    match height {
                        Some(cm @ 1..=999) => {
                            cur.character_heights_cm.insert(id, cm);
                        }
                        Some(_) => return Err("character height must be 1–999 cm".into()),
                        None => { cur.character_heights_cm.remove(&id); }
                    }
                }
            }
            if let Some(v) = patch.muted {
                cur.muted = v;
            }
            if let Some(v) = patch.rtl_enabled {
                cur.rtl_enabled = v;
            }
            if let Some(v) = patch.clock_scale {
                cur.clock_scale = v;
            }
            if let Some(v) = patch.orientation_mode {
                cur.orientation_mode = v;
            }
            if let Some(v) = patch.locale {
                cur.locale = v.normalized();
                cur.locale_explicit = true;
            }
            if let Some(v) = patch.wake_word {
                let trimmed = v.trim();
                cur.wake_word = (!trimmed.is_empty()).then(|| trimmed.to_string());
                if let Some(id) = cur.wake_word.clone() {
                    cur.active_wake_words = vec![id];
                } else {
                    cur.active_wake_words.clear();
                }
            }
            if let Some(ids) = patch.active_wake_words {
                let mut deduped = Vec::new();
                for raw in ids {
                    let clean = raw.trim().to_ascii_lowercase();
                    if !clean.is_empty() && !deduped.contains(&clean) {
                        deduped.push(clean);
                    }
                }
                if deduped.len() > MAX_ACTIVE_WAKE_WORDS {
                    return Err(format!(
                        "up to {MAX_ACTIVE_WAKE_WORDS} wake words can be active at once"
                    ));
                }
                cur.wake_word = deduped.first().cloned();
                cur.active_wake_words = deduped;
            }
            if let Some(phrases) = patch.custom_wake_phrases {
                cur.custom_wake_phrases = normalize_custom_wake_phrases(&phrases)?;
            }
            if let Some(sens) = patch.wake_sensitivity {
                let norm = normalize_wake_sensitivity(&sens)
                    .ok_or_else(|| format!("invalid wake_sensitivity '{sens}' (expected less, normal, or more)"))?;
                cur.wake_sensitivity = norm.to_string();
            }
            if let Some(v) = patch.wake_chime {
                cur.wake_chime = v;
                cur.wake_chime_explicit = true;
            }
            if let Some(v) = patch.thinking_chime {
                cur.thinking_chime = v;
            }
            if let Some(v) = patch.conversation_end_chime {
                cur.conversation_end_chime = v;
            }
            if let Some(v) = patch.screensaver_enabled {
                cur.screensaver_enabled = v;
            }
            if let Some(v) = patch.screensaver_idle_seconds {
                cur.screensaver_idle_seconds = v.clamp(0, 3600);
            }
            if let Some(v) = patch.screensaver_slide_seconds {
                cur.screensaver_slide_seconds = v.clamp(5, 300);
            }
            if let Some(v) = validated_screensaver_style {
                cur.screensaver_style = v;
            }
            if let Some(v) = validated_screensaver_album_mix {
                cur.screensaver_album_mix = v;
            }
            if let Some(v) = patch.screensaver_show_clock {
                cur.screensaver_show_clock = v;
            }
            if let Some(v) = patch.screensaver_show_caption {
                cur.screensaver_show_caption = v;
            }
            if let Some(v) = patch.screensaver_on_this_day {
                cur.screensaver_on_this_day = v;
            }
            if let Some(v) = patch.presence_auto_wake {
                cur.presence_auto_wake = v;
            }
            if let Some(v) = patch.presence_dark_sleep {
                cur.presence_dark_sleep = v;
            }
            if let Some(v) = patch.presence_wave_gestures {
                cur.presence_wave_gestures = v;
            }
            if let Some(v) = patch.presence_ultrasonic {
                cur.presence_ultrasonic = v;
            }
            if let Some(v) = patch.presence_ultrasonic_pet_pause {
                cur.presence_ultrasonic_pet_pause = v;
            }
            if let Some(v) = patch.presence_empty_sleep_secs {
                cur.presence_empty_sleep_secs = v.clamp(30, 3600);
            }
            if let Some(v) = patch.morning_weather_enabled {
                cur.morning_weather_enabled = v;
            }
            if let Some(v) = patch.morning_weather_start_hour {
                cur.morning_weather_start_hour = v;
            }
            if let Some(v) = patch.morning_weather_end_hour {
                cur.morning_weather_end_hour = v;
            }
            if let Some(v) = patch.morning_weather_dwell_secs {
                cur.morning_weather_dwell_secs = v;
            }
            if patch.weather_location_clear == Some(true) {
                cur.weather_location_name = None;
                cur.weather_latitude = None;
                cur.weather_longitude = None;
                cur.weather_fahrenheit = None;
            } else {
                if let Some(name) = patch.weather_location_name {
                    let clean = name.trim();
                    cur.weather_location_name = (!clean.is_empty()).then(|| clean.to_string());
                }
                if let Some(lat) = patch.weather_latitude {
                    cur.weather_latitude = Some(lat);
                }
                if let Some(lon) = patch.weather_longitude {
                    cur.weather_longitude = Some(lon);
                }
                if let Some(f) = patch.weather_fahrenheit {
                    cur.weather_fahrenheit = Some(f);
                }
            }
            if patch.monthly_budget_clear == Some(true) {
                cur.monthly_budget_usd = None;
            } else if let Some(budget) = validated_monthly_budget {
                cur.monthly_budget_usd = Some(budget);
            }
            if let Some(day) = validated_budget_reset_day {
                cur.budget_reset_day = day;
            }
            if let Some(provider) = patch.image_provider {
                cur.image_provider = provider;
            }
            if let Some(provider) = validated_voice_provider {
                cur.voice_provider = provider;
                cur.voice_provider_explicit = true;
            }
            if let Some(voice) = validated_codex_voice {
                cur.codex_voice = voice;
                cur.codex_voice_explicit = true;
            }
            if let Some(voice) = validated_xai_voice {
                cur.xai_voice = voice;
                cur.xai_voice_explicit = true;
            }
            if let Some(overrides) = validated_home_overrides {
                cur.home_overrides = overrides;
            }
            cur.revision += 1;
            Ok(())
        })
    }

    pub fn app_open_seq(&self) -> u64 {
        self.app_open_seq.load(Ordering::Acquire)
    }

    /// Seed or union household languages from a newly paired companion device.
    ///
    /// - When `is_owner` is true, `locale` was not explicitly configured, and `locale` is still
    ///   at the stock single-English default (`ui_language == "en" && spoken_languages == ["en"]`),
    ///   seeds both `ui_language` (first supported UI locale, fallback `"en"`) and `spoken_languages`.
    /// - Otherwise (additional family members or explicitly configured households), unions new
    ///   normalized tags into `spoken_languages` up to [`MAX_SPOKEN_LANGUAGES`] while preserving
    ///   existing `ui_language`, existing order, and all configured languages.
    pub fn apply_paired_device_locale(
        &self,
        raw_languages: &[String],
        is_owner: bool,
    ) -> Result<DeviceSettings, String> {
        let normalized = normalize_lang_list(raw_languages);
        if normalized.is_empty() {
            return Ok(self.get());
        }
        let _write = self.writes.lock().unwrap();
        let mut next = self.inner.lock().unwrap().clone();
        let cur_norm = next.current.locale.normalized();
        let next_locale =
            if is_owner && !next.current.locale_explicit && cur_norm.is_stock_default() {
                cur_norm.seed_from_owner_languages(&normalized)
            } else {
                cur_norm.union_spoken_languages(&normalized)
            };
        if next_locale == cur_norm {
            return Ok(next.current);
        }
        next.current.locale = next_locale;
        next.current.revision += 1;
        self.persist(&next)?;
        let current = next.current.clone();
        *self.inner.lock().unwrap() = next;
        Ok(current)
    }

    pub fn set_active_app(&self, app: &str) -> Result<DeviceSettings, String> {
        if retired_character_app(app) {
            return Err("the character library has been retired".into());
        }
        let settings = self.update(|g| {
            g.current.active_app = app.to_string();
            Ok(())
        })?;
        self.app_open_seq.fetch_add(1, Ordering::Release);
        Ok(settings)
    }

    /// Synchronize an observed UI route change (e.g. direct touch navigation on the Slint shell)
    /// into `active_app` in memory WITHOUT bumping `app_open_seq` or writing to flash.
    /// Returns `true` when `active_app` changed.
    pub fn sync_observed_active_app(&self, app: &str) -> bool {
        let trimmed = app.trim();
        if trimmed.is_empty() || retired_character_app(trimmed) {
            return false;
        }
        let mut guard = self.inner.lock().unwrap();
        if guard.current.active_app == trimmed {
            return false;
        }
        guard.current.active_app = trimmed.to_string();
        true
    }

    /// Seed `wake_chime` from static config (`quack.toml`) in memory when the user has not yet
    /// explicitly toggled it via `settings.patch` (zero flash write, zero revision bump).
    pub fn seed_wake_chime_default(&self, enabled: bool) {
        let mut guard = self.inner.lock().unwrap();
        if !guard.current.wake_chime_explicit {
            guard.current.wake_chime = enabled;
        }
    }

    /// Execute `f` against the live `DeviceSettings` while holding `self.inner` so no concurrent
    /// route or focus-mode change (`sync_observed_active_app`, `set_active_app`, `patch`) can
    /// interleave before `f` completes. `f` must be synchronous and non-blocking.
    pub fn with_locked<R>(&self, f: impl FnOnce(&DeviceSettings) -> R) -> R {
        let guard = self.inner.lock().unwrap();
        f(&guard.current)
    }

    pub fn undo(&self) -> Result<DeviceSettings, String> {
        self.undo_with_maintenance_access(true)
    }

    pub(crate) fn undo_with_maintenance_access(&self, maintainer: bool) -> Result<DeviceSettings, String> {
        self.update(|g| {
            let Some(mut previous) = g.undo_stack.pop() else {
                return Err("nothing to undo".into());
            };
            if !maintainer {
                let current = json!(g.current);
                let previous = json!(previous);
                if MAINTENANCE_SETTINGS.iter().any(|key| current.get(*key) != previous.get(*key)) {
                    return Err("restoring installation or pack settings requires a maintainer".into());
                }
            }
            // Preserve the owner's budget and provider choices across all undo requests.
            previous.monthly_budget_usd = g.current.monthly_budget_usd;
            previous.budget_reset_day = g.current.budget_reset_day;
            previous.image_provider = g.current.image_provider;
            previous.voice_provider = g.current.voice_provider.clone();
            previous.voice_provider_explicit = g.current.voice_provider_explicit;
            previous.codex_voice = g.current.codex_voice.clone();
            previous.codex_voice_explicit = g.current.codex_voice_explicit;
            previous.xai_voice = g.current.xai_voice.clone();
            previous.xai_voice_explicit = g.current.xai_voice_explicit;
            previous.home_overrides = g.current.home_overrides.clone();
            // Preserve monotonic revision counter while restoring all other settings values.
            previous.revision = g.current.revision + 1;
            g.current = previous;
            Ok(())
        })
    }

    /// Validate a declarative layout proposal for 1280x800 display bounds, RTL, night legibility,
    /// and required controls.
    pub fn validate_layout(&self, proposal: &LayoutProposal) -> LayoutValidation {
        let mut checks = Vec::new();
        let mut errors = Vec::new();

        // 1. Overflow check for 1280x800 panel (especially with stage-left character taking 1/3 width).
        let max_scale = if proposal.character_visible { 1.35 } else { 1.50 };
        if (0.75..=max_scale).contains(&proposal.clock_scale) {
            checks.push(format!(
                "overflow: ok (clock_scale {:.2} within 0.75..={:.2} for 1280x800)",
                proposal.clock_scale, max_scale
            ));
        } else {
            errors.push(format!(
                "overflow: clock_scale {:.2} exceeds safe bound {:.2} (character_visible={})",
                proposal.clock_scale, max_scale, proposal.character_visible
            ));
        }

        // 2. RTL support check (EN/HE/RU appliance requirement).
        if proposal.rtl_ready {
            checks.push("rtl: ok (bidirectional mirroring enabled)".into());
        } else {
            errors.push("rtl: layout must support RTL mirroring for Hebrew".into());
        }

        // 3. Night legibility check (motion subsides to still; mint_light disallowed if night_mode forced).
        let night = self
            .get()
            .focus_mode
            .with_patch(proposal.focus_mode, proposal.night_mode)
            .is_sleep();
        if night && proposal.clock_face == ClockFace::MintLight {
            errors.push(
                "night_legibility: mint_light face is too bright when night_mode is active; use night or flip"
                    .into(),
            );
        } else {
            checks.push("night_legibility: ok (obsidian contrast verified)".into());
        }

        // 4. Required controls check (Stop + Talk must remain reachable).
        if proposal.include_stop_control && proposal.include_talk_control {
            checks.push("required_controls: ok (Stop and Talk present)".into());
        } else {
            errors.push("required_controls: Stop and Talk controls must remain accessible".into());
        }

        let stage_background = if proposal.character_visible {
            "#03050d".to_string()
        } else {
            "#000000".to_string()
        };

        let valid = errors.is_empty();
        LayoutValidation {
            valid,
            checks,
            errors,
            stage_background,
            preview_id: None,
        }
    }

    pub fn preview_layout(&self, proposal: LayoutProposal) -> LayoutValidation {
        let mut validation = self.validate_layout(&proposal);
        if validation.valid {
            let preview_id = format!("preview-{}", uuid::Uuid::new_v4());
            *self.staged_preview.lock().unwrap() = Some((preview_id.clone(), proposal));
            validation.preview_id = Some(preview_id);
        }
        validation
    }

    pub fn apply_layout(
        &self,
        preview_id: Option<&str>,
        direct_proposal: Option<LayoutProposal>,
        expected_revision: Option<u64>,
    ) -> Result<(DeviceSettings, LayoutValidation), String> {
        self.apply_layout_with_pack_access(preview_id, direct_proposal, expected_revision, true)
    }

    pub(crate) fn apply_layout_with_pack_access(
        &self,
        preview_id: Option<&str>,
        direct_proposal: Option<LayoutProposal>,
        expected_revision: Option<u64>,
        allow_pack_settings: bool,
    ) -> Result<(DeviceSettings, LayoutValidation), String> {
        let proposal = if let Some(p) = direct_proposal {
            p
        } else if let Some(pid) = preview_id {
            let staged = self.staged_preview.lock().unwrap();
            match staged.as_ref() {
                Some((id, p)) if id == pid => p.clone(),
                _ => return Err(format!("layout preview '{pid}' not found")),
            }
        } else {
            let staged = self.staged_preview.lock().unwrap();
            match staged.as_ref() {
                Some((_, p)) => p.clone(),
                None => return Err("no staged layout preview and no proposal provided".into()),
            }
        };

        if proposal.character_visible && !allow_pack_settings {
            return Err("applying a character layout requires a maintainer".into());
        }
        let validation = self.validate_layout(&proposal);
        if !validation.valid {
            return Err(format!(
                "layout validation failed: {}",
                validation.errors.join("; ")
            ));
        }

        let updated = self.patch(SettingsPatch {
            expected_revision,
            clock_face: Some(proposal.clock_face),
            launcher: Some(proposal.launcher),
            character_visible: allow_pack_settings.then_some(proposal.character_visible),
            clock_scale: Some(proposal.clock_scale),
            night_mode: proposal.night_mode,
            focus_mode: proposal.focus_mode,
            ..Default::default()
        })?;
        *self.staged_preview.lock().unwrap() = None;
        Ok((updated, validation))
    }
}

/// A local on-device timer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalTimer {
    pub id: String,
    pub label: String,
    pub duration_secs: u64,
    pub created_at: DateTime<Utc>,
    pub fires_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_remaining_secs: Option<u64>,
}

impl LocalTimer {
    /// Seconds remaining until this timer fires (or preserved frozen seconds while paused).
    pub fn remaining_secs(&self) -> u64 {
        if let Some(paused) = self.paused_remaining_secs {
            return paused;
        }
        let delta = self.fires_at.signed_duration_since(Utc::now()).num_seconds();
        delta.max(0) as u64
    }

    pub fn is_paused(&self) -> bool {
        self.paused_remaining_secs.is_some()
    }
}

/// Filename inside `data_dir` for persisted agent/voice timers (distinct from `timers.json`).
pub const AGENT_TIMERS_FILENAME: &str = "agent-timers.json";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PersistedAgentTimers {
    #[serde(default)]
    next_id: u64,
    #[serde(default)]
    timers: Vec<LocalTimer>,
}

#[derive(Default)]
struct TimerStoreInner {
    timers: BTreeMap<String, LocalTimer>,
    next_id: u64,
}

fn persist_timer_store(path: &Path, inner: &TimerStoreInner) -> Result<(), String> {
    let payload = PersistedAgentTimers {
        next_id: inner.next_id,
        timers: inner.timers.values().cloned().collect(),
    };
    let bytes = serde_json::to_vec_pretty(&payload)
        .map_err(|e| format!("serialize agent timers: {e}"))?;
    crate::backup::write_file_atomic_durable(path, &bytes, 0o600)
        .map_err(|e| format!("persist agent timers: {e}"))
}

/// Local on-device timer store (works completely offline, zero HA/cloud required).
#[derive(Default)]
pub struct TimerStore {
    inner: Mutex<TimerStoreInner>,
    storage_path: Option<PathBuf>,
}

impl TimerStore {
    /// Open a persistent `TimerStore` backed by `<state_dir>/agent-timers.json`, pruning overdue timers.
    pub fn open(state_dir: &Path) -> Self {
        Self::open_at(state_dir, Utc::now())
    }

    /// Deterministic version of [`Self::open`] anchored at `now`.
    pub fn open_at(state_dir: &Path, now: DateTime<Utc>) -> Self {
        let storage_path = state_dir.join(AGENT_TIMERS_FILENAME);
        let mut inner = TimerStoreInner::default();
        let mut pruned_on_load = false;

        match std::fs::symlink_metadata(&storage_path) {
            Ok(meta) if meta.file_type().is_file() => match std::fs::read(&storage_path) {
                Ok(bytes) => match serde_json::from_slice::<PersistedAgentTimers>(&bytes) {
                    Ok(persisted) => {
                        let max_suffix = persisted
                            .timers
                            .iter()
                            .filter_map(|t| t.id.strip_prefix("timer-")?.parse::<u64>().ok())
                            .max()
                            .unwrap_or(0);
                        inner.next_id = persisted.next_id.max(max_suffix);
                        let raw_count = persisted.timers.len();
                        for timer in persisted.timers {
                            if !timer.id.trim().is_empty()
                                && (timer.paused_remaining_secs.is_some() || timer.fires_at > now)
                            {
                                inner.timers.insert(timer.id.clone(), timer);
                            }
                        }
                        pruned_on_load = inner.timers.len() < raw_count;
                    }
                    Err(err) => {
                        tracing::warn!(
                            path = %storage_path.display(),
                            error = %err,
                            "unreadable agent-timers.json; starting with empty TimerStore"
                        );
                    }
                },
                Err(err) => {
                    tracing::warn!(
                        path = %storage_path.display(),
                        error = %err,
                        "failed reading agent-timers.json; starting with empty TimerStore"
                    );
                }
            },
            Ok(_) => {
                tracing::warn!(
                    path = %storage_path.display(),
                    "ignoring non-regular agent-timers.json; starting with empty TimerStore"
                );
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(
                    path = %storage_path.display(),
                    error = %err,
                    "failed inspecting agent-timers.json; starting with empty TimerStore"
                );
            }
        }

        if pruned_on_load && let Err(err) = persist_timer_store(&storage_path, &inner) {
            tracing::warn!(
                path = %storage_path.display(),
                error = %err,
                "failed rewriting pruned agent-timers.json"
            );
        }

        Self {
            inner: Mutex::new(inner),
            storage_path: Some(storage_path),
        }
    }

    pub fn set(&self, duration_secs: u64, label: Option<String>) -> Result<LocalTimer, String> {
        self.set_at(duration_secs, label, Utc::now())
    }

    /// Create a local timer anchored at a Unix timestamp (seconds), avoiding `chrono` imports for callers.
    pub fn set_at_unix(
        &self,
        duration_secs: u64,
        label: Option<String>,
        created_unix_secs: i64,
    ) -> Result<LocalTimer, String> {
        let ts = DateTime::from_timestamp(created_unix_secs, 0)
            .ok_or_else(|| format!("invalid unix timestamp {created_unix_secs}"))?;
        self.set_at(duration_secs, label, ts)
    }

    /// Create a local timer anchored at `now` (used by [`Self::set`] and deterministic tests).
    pub fn set_at(
        &self,
        duration_secs: u64,
        label: Option<String>,
        now: DateTime<Utc>,
    ) -> Result<LocalTimer, String> {
        if duration_secs == 0 || duration_secs > 86_400 {
            return Err("duration_secs must be between 1 and 86400".into());
        }
        let mut inner = self.inner.lock().unwrap();
        let next_num = inner.next_id + 1;
        let id = format!("timer-{next_num}");
        let fires_at = now + chrono::Duration::seconds(duration_secs as i64);
        let timer = LocalTimer {
            id: id.clone(),
            label: label
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("Timer {next_num}")),
            duration_secs,
            created_at: now,
            fires_at,
            paused_remaining_secs: None,
        };
        inner.next_id = next_num;
        inner.timers.insert(id.clone(), timer.clone());
        if let Some(ref path) = self.storage_path
            && let Err(err) = persist_timer_store(path, &inner)
        {
            inner.timers.remove(&id);
            inner.next_id = next_num - 1;
            return Err(err);
        }
        Ok(timer)
    }

    pub fn list(&self) -> Vec<LocalTimer> {
        self.inner.lock().unwrap().timers.values().cloned().collect()
    }

    /// Drain all timers whose `fires_at <= Utc::now()`, ordered soonest-due first.
    pub fn take_due(&self) -> Vec<LocalTimer> {
        self.take_due_at(Utc::now())
    }

    /// Drain all active (non-paused) timers whose `fires_at <= now`, ordered soonest-due first.
    pub fn take_due_at(&self, now: DateTime<Utc>) -> Vec<LocalTimer> {
        let mut inner = self.inner.lock().unwrap();
        let due_ids: Vec<String> = inner
            .timers
            .iter()
            .filter(|(_, t)| t.paused_remaining_secs.is_none() && t.fires_at <= now)
            .map(|(id, _)| id.clone())
            .collect();
        if due_ids.is_empty() {
            return Vec::new();
        }
        let mut due = Vec::with_capacity(due_ids.len());
        for id in due_ids {
            if let Some(t) = inner.timers.remove(&id) {
                due.push(t);
            }
        }
        due.sort_by_key(|t| t.fires_at);
        if let Some(ref path) = self.storage_path
            && let Err(err) = persist_timer_store(path, &inner)
        {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed persisting agent timers after draining due entries"
            );
        }
        due
    }

    /// True while any active timer is within its final `window_secs` seconds (strictly before firing).
    pub fn in_final_seconds(&self, window_secs: u64) -> bool {
        self.in_final_seconds_at(Utc::now(), window_secs)
    }

    /// Deterministic version of [`Self::in_final_seconds`].
    pub fn in_final_seconds_at(&self, now: DateTime<Utc>, window_secs: u64) -> bool {
        let max_ms = (window_secs as i64).saturating_mul(1_000);
        self.inner.lock().unwrap().timers.values().any(|t| {
            if t.paused_remaining_secs.is_some() {
                return false;
            }
            let left_ms = t.fires_at.signed_duration_since(now).num_milliseconds();
            left_ms > 0 && left_ms <= max_ms
        })
    }

    pub(crate) fn resolve_id(&self, id_or_label: &str) -> Result<String, String> {
        Self::resolve_key_locked(&self.inner.lock().unwrap(), id_or_label)
    }

    fn resolve_key_locked(inner: &TimerStoreInner, id_or_label: &str) -> Result<String, String> {
        if inner.timers.contains_key(id_or_label) {
            return Ok(id_or_label.to_string());
        }
        // A delayed control may name a timer that already fired. Never
        // reinterpret an issued identifier as a different timer's label.
        let needle = id_or_label.trim().to_lowercase();
        if needle
            .strip_prefix("timer-")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        {
            return Err("timer not found".to_string());
        }
        let mut matches = inner
            .timers
            .iter()
            .filter(|(_, t)| t.label.trim().to_lowercase() == needle);
        let (id, _) = matches.next().ok_or_else(|| "timer not found".to_string())?;
        if matches.next().is_some() {
            return Err("ambiguous timer label, use a timer ID".to_string());
        }
        Ok(id.clone())
    }

    pub fn pause(&self, id_or_label: &str) -> Result<LocalTimer, String> {
        self.pause_at(id_or_label, Utc::now())
    }

    pub fn pause_at(&self, id_or_label: &str, now: DateTime<Utc>) -> Result<LocalTimer, String> {
        let mut inner = self.inner.lock().unwrap();
        let key = Self::resolve_key_locked(&inner, id_or_label)?;
        let prev = inner.timers.get(&key).cloned().unwrap();
        let updated = {
            let t = inner.timers.get_mut(&key).unwrap();
            if t.paused_remaining_secs.is_none() {
                let rem = t.fires_at.signed_duration_since(now).num_seconds().max(1) as u64;
                t.paused_remaining_secs = Some(rem);
            }
            t.clone()
        };
        if let Some(ref path) = self.storage_path
            && let Err(err) = persist_timer_store(path, &inner)
        {
            inner.timers.insert(key, prev);
            return Err(err);
        }
        Ok(updated)
    }

    pub fn resume(&self, id_or_label: &str) -> Result<LocalTimer, String> {
        self.resume_at(id_or_label, Utc::now())
    }

    pub fn resume_at(&self, id_or_label: &str, now: DateTime<Utc>) -> Result<LocalTimer, String> {
        let mut inner = self.inner.lock().unwrap();
        let key = Self::resolve_key_locked(&inner, id_or_label)?;
        let prev = inner.timers.get(&key).cloned().unwrap();
        let updated = {
            let t = inner.timers.get_mut(&key).unwrap();
            if let Some(rem) = t.paused_remaining_secs.take() {
                t.fires_at = now + chrono::Duration::seconds(rem.max(1) as i64);
            }
            t.clone()
        };
        if let Some(ref path) = self.storage_path
            && let Err(err) = persist_timer_store(path, &inner)
        {
            inner.timers.insert(key, prev);
            return Err(err);
        }
        Ok(updated)
    }

    pub fn add_seconds(&self, id_or_label: &str, delta_secs: u64) -> Result<LocalTimer, String> {
        self.add_seconds_at(id_or_label, delta_secs, Utc::now())
    }

    pub fn add_seconds_at(
        &self,
        id_or_label: &str,
        delta_secs: u64,
        now: DateTime<Utc>,
    ) -> Result<LocalTimer, String> {
        if delta_secs == 0 || delta_secs > 86_400 {
            return Err("add_secs delta must be between 1 and 86400".into());
        }
        let mut inner = self.inner.lock().unwrap();
        let key = Self::resolve_key_locked(&inner, id_or_label)?;
        let prev = inner.timers.get(&key).cloned().unwrap();
        let updated = {
            let t = inner.timers.get_mut(&key).unwrap();
            if let Some(rem) = t.paused_remaining_secs {
                let next_rem = rem.saturating_add(delta_secs).min(86_400);
                t.paused_remaining_secs = Some(next_rem);
                t.duration_secs = t.duration_secs.saturating_add(delta_secs).min(86_400);
            } else {
                let cur_rem = t.fires_at.signed_duration_since(now).num_seconds().max(0) as u64;
                let capped = cur_rem.saturating_add(delta_secs).min(86_400);
                t.fires_at = now + chrono::Duration::seconds(capped as i64);
                t.duration_secs = t.duration_secs.saturating_add(delta_secs).min(86_400);
            }
            t.clone()
        };
        if let Some(ref path) = self.storage_path
            && let Err(err) = persist_timer_store(path, &inner)
        {
            inner.timers.insert(key, prev);
            return Err(err);
        }
        Ok(updated)
    }

    pub fn cancel(&self, id_or_label: &str) -> Result<LocalTimer, String> {
        let mut inner = self.inner.lock().unwrap();
        let key = Self::resolve_key_locked(&inner, id_or_label)?;
        let removed = inner.timers.remove(&key).unwrap();
        if let Some(ref path) = self.storage_path
            && let Err(err) = persist_timer_store(path, &inner)
        {
            inner.timers.insert(key, removed);
            return Err(err);
        }
        Ok(removed)
    }
}

pub const DEFAULT_SOUND_FOCAL: [f32; 2] = [0.5, 0.25];

pub fn normalize_sound_focal(focal: Option<[f32; 2]>) -> [f32; 2] {
    let coords = focal.unwrap_or(DEFAULT_SOUND_FOCAL);
    std::array::from_fn(|i| {
        if coords[i].is_finite() {
            coords[i].clamp(0.0, 1.0)
        } else {
            DEFAULT_SOUND_FOCAL[i]
        }
    })
}

fn default_sound_focal_y() -> f32 {
    DEFAULT_SOUND_FOCAL[1]
}

/// Default normalized focal coordinate (`0.5` = center).
pub fn default_focal_coord() -> f32 {
    0.5
}

/// Default portrait framing mode (`"cover"` = full-bleed focal pan; `"matte"` = full-width hero over ambient backdrop).
pub fn default_portrait_mode() -> String {
    "cover".to_string()
}

/// Normalize a portrait framing mode tag (`"matte"` or `"cover"`).
pub fn normalize_portrait_mode(mode: &str) -> String {
    if mode.trim().eq_ignore_ascii_case("matte") {
        "matte".to_string()
    } else {
        "cover".to_string()
    }
}

/// Clamp a normalized focal coordinate to `[0.0, 1.0]`, falling back to `0.5` for NaN/Inf.
pub fn normalize_focal_coord(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.5
    }
}

/// One visual image asset belonging to a Sound Pack (multi-photo support).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SoundImage {
    #[serde(default)]
    pub id: String,
    #[serde(alias = "file")]
    pub path: String,
    #[serde(default)]
    pub thumb_path: Option<String>,
    #[serde(default)]
    pub caption: Option<String>,
    /// Optional short 1–3 word specific breed/species/subtype name for this photo when more
    /// specific than the pack subject (e.g. `"Golden Retriever"`, `"Barn Owl"`, `"Grand Piano"`).
    #[serde(default)]
    pub variant_label: Option<String>,
    #[serde(default)]
    pub generated: bool,
    #[serde(default, alias = "source")]
    pub provenance: Option<String>,
    #[serde(default = "default_focal_coord")]
    pub focal_x: f32,
    #[serde(default = "default_sound_focal_y")]
    pub focal_y: f32,
    #[serde(default = "default_portrait_mode")]
    pub portrait_mode: String,
}

impl SoundImage {
    pub fn new(id: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            path: path.into(),
            thumb_path: None,
            caption: None,
            variant_label: None,
            generated: false,
            provenance: None,
            focal_x: 0.5,
            focal_y: default_sound_focal_y(),
            portrait_mode: default_portrait_mode(),
        }
    }

    pub fn normalize_framing(&mut self) {
        [self.focal_x, self.focal_y] = normalize_sound_focal(Some([self.focal_x, self.focal_y]));
        self.portrait_mode = normalize_portrait_mode(&self.portrait_mode);
    }
}

/// One audio take belonging to a Sound Pack (multi-take support).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundTake {
    #[serde(default)]
    pub id: String,
    #[serde(alias = "file")]
    pub path: String,
    /// Optional localized human-readable variation labels (e.g. `en -> "Mallard call"`).
    /// NEVER falls back to internal IDs like `"duck-take-1"` or `"lion-take-1"`.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub image_id: Option<String>,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub generated: bool,
    #[serde(default, alias = "source")]
    pub provenance: Option<String>,
}

// An optional note should never force an otherwise localized card into English.
fn local_note(note: &str, lang: &str) -> bool {
    match lang {
        "he" => note.chars().any(|c| ('א'..='ת').contains(&c)),
        "ru" => note.chars().any(|c| ('А'..='я').contains(&c)),
        _ => !note.is_empty(),
    }
}

/// Only repair legacy gaps for a known complete subject. Never overwrite
/// a supplied Hebrew title, infer a species from the picture, or show a
/// synonym list as a caption.
fn restore_hebrew_title(titles: &mut BTreeMap<String, String>, subject: &str, id: &str) {
    if titles.get("he").is_some_and(|name| local_note(name, "he")) {
        return;
    }
    let english = titles.get("en").map(String::as_str).unwrap_or_default();
    let known = [english, subject, id].into_iter().find_map(|key| {
        let (_, aliases, _) =
            crate::pack_index::multilingual_aliases_for(&key.replace(['-', '_'], " "));
        aliases.split(',').next().map(str::trim)
            .filter(|s| !s.is_empty()).map(str::to_owned)
    });
    if let Some(name) = known {
        titles.insert("he".into(), name);
    }
}

impl SoundTake {
    pub fn new(id: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            path: path.into(),
            labels: BTreeMap::new(),
            image_id: None,
            duration_ms: 0,
            generated: false,
            provenance: None,
        }
    }

    /// Return a localized human-readable subtitle for this take, or `""` if none exists.
    /// Deliberately NEVER returns raw `self.id` (e.g. `"duck-take-1"`).
    pub fn label_for_lang(&self, lang: &str) -> String {
        let base = normalize_lang_tag(lang);
        self.labels.get(&base).map(|s| s.trim())
            .filter(|s| local_note(s, &base)).unwrap_or_default().to_string()
    }
}

/// Unified Sound Pack v2 TOML manifest (`<packs_dir>/<id>/pack.toml`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoundPackTomlManifest {
    #[serde(default = "default_pack_schema_v2")]
    pub schema_version: u32,
    #[serde(default, alias = "canonical_id")]
    pub id: String,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub titles: BTreeMap<String, String>,
    #[serde(default)]
    pub aliases: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub qualifier: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub thumb: Option<String>,
    #[serde(default)]
    pub thumb_sha256: Option<String>,
    #[serde(default)]
    pub generated: bool,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default, alias = "photos")]
    pub images: Vec<SoundImage>,
    #[serde(default, deserialize_with = "read_disk_takes")]
    pub takes: Vec<SoundTake>,
}

// Stock manifests split attribution into source and source_url. Preserve
// both in the same provenance format used by newly installed recordings.
fn read_disk_takes<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<SoundTake>, D::Error> {
    #[derive(Deserialize)]
    struct DiskTake {
        #[serde(flatten)]
        take: SoundTake,
        source_url: Option<String>,
    }
    Ok(Vec::<DiskTake>::deserialize(deserializer)?
        .into_iter()
        .map(|mut row| {
            if let Some(url) = row.source_url.filter(|url| !url.trim().is_empty()) {
                row.take.provenance = Some(match row.take.provenance {
                    Some(source) => format!("{source}:{url}"),
                    None => url,
                });
            }
            row.take
        })
        .collect())
}

fn default_pack_schema_v2() -> u32 {
    2
}

/// The 7 clean user-facing UI categories for Sound Packs.
pub const VALID_PACK_CATEGORIES: [&str; 7] = [
    "animals",
    "vehicles",
    "instruments",
    "nature",
    "everyday",
    "fantasy",
    "scenes",
];

/// Map any legacy 13-bucket catalog category or free-form label into one of the 7 clean UI domains.
pub fn try_normalize_pack_category(raw: &str) -> Option<&'static str> {
    let low = raw.trim().to_ascii_lowercase();
    match low.as_str() {
        "animals" | "animal" | "pets" | "pet" | "farm" | "safari" | "birds" | "bird"
        | "ocean" | "forest" | "wildlife" | "reptiles_insects" | "insects" | "reptiles" => {
            Some("animals")
        }
        "vehicles" | "vehicle" | "transport" | "transportation" | "machines" | "construction"
        | "aircraft" | "emergency" => Some("vehicles"),
        "instruments" | "instrument" | "music" | "musical" => Some("instruments"),
        "nature" | "weather" | "water" | "ambient" | "elements" | "environment" => Some("nature"),
        "everyday" | "household" | "home" | "tools" | "tool" | "objects" | "object"
        | "kitchen" | "human" | "people" | "fun" | "people_fun" => Some("everyday"),
        "fantasy" | "mythical" | "dinosaurs" | "dinosaur" | "sci-fi" | "scifi" | "magic"
        | "monsters" | "fictional" | "creatures" => Some("fantasy"),
        "scenes" | "scene" | "story" | "stories" | "soundscape" | "soundscapes" | "world_scenes"
        | "remix" => Some("scenes"),
        _ => None,
    }
}

/// Map any legacy 13-bucket catalog category or free-form label into one of the 7 clean UI domains,
/// defaulting to `"everyday"` for unrecognized labels.
pub fn normalize_pack_category(raw: &str) -> &'static str {
    try_normalize_pack_category(raw).unwrap_or("everyday")
}

/// An installed Sound Pack entry in the local catalog.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SoundPackEntry {
    /// Default framing for the pack thumbnail and photos without an override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focal: Option<[f32; 2]>,
    pub id: String,
    pub subject: String,
    pub title: String,
    /// Localized display titles keyed by ISO-639-1 tag (e.g. `"en"`, `"he"`, `"ru"`).
    #[serde(default)]
    pub titles: BTreeMap<String, String>,
    /// Normalized 7-domain UI category (`animals`, `vehicles`, `instruments`, `nature`, `everyday`, `fantasy`, `scenes`).
    #[serde(default)]
    pub category: Option<String>,
    /// Free-form descriptive & legacy habitat tags (e.g. `"farm"`, `"safari"`, `"dinosaur"`).
    #[serde(default)]
    pub tags: Vec<String>,
    pub qualifier: Option<String>,
    pub generated: bool,
    pub pinned: bool,
    pub visual_path: String,
    /// Multi-photo gallery for this Pack (index 0 mirrors `visual_path`).
    #[serde(default)]
    pub images: Vec<SoundImage>,
    /// Multi-take audio recordings for this Pack.
    #[serde(default)]
    pub takes: Vec<SoundTake>,
}

/// Format secondary spoken-language titles alongside `primary_title` (e.g. `"ברווז · Утка"`
/// when UI language is English and `spoken_languages = ["en", "he", "ru"]`).
/// Returns `""` for single-language setups and never exposes raw take IDs.
pub fn multilingual_subtitle(
    titles: &BTreeMap<String, String>,
    primary_title: &str,
    spoken_languages: &[String],
    extra_subtitle: &str,
) -> String {
    let primary_norm = primary_title.trim().to_lowercase();
    let mut parts: Vec<String> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    if !primary_norm.is_empty() {
        seen.push(primary_norm);
    }
    for lang in spoken_languages {
        let code = normalize_lang_tag(lang);
        if let Some(raw) = titles.get(&code) {
            let trimmed = raw.trim();
            let norm = trimmed.to_lowercase();
            if !trimmed.is_empty() && !seen.contains(&norm) {
                seen.push(norm);
                parts.push(trimmed.to_string());
            }
        }
    }
    let extra = extra_subtitle.trim();
    if !extra.is_empty() && !seen.contains(&extra.to_lowercase()) {
        parts.push(extra.to_string());
    }
    parts.join(" · ")
}

impl SoundPackEntry {
    /// A caption is never a search alias. Only a reviewed, explicitly named
    /// pair can supply a second localized name for an exact subtype jump.
    pub(crate) fn variant_names<'a>(&'a self, image: &'a SoundImage) -> impl Iterator<Item = &'a str> {
        let name = image.variant_label.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let he = name.and_then(|_| {
            if !image.id.starts_with("reviewed-")
                || !self.tags.iter().any(|t| t == "companion-reviewed")
            {
                return None;
            }
            self.takes.iter()
                .find(|t| t.id.starts_with("reviewed-") && t.image_id.as_ref() == Some(&image.id))?
                .labels.get("he").map(String::as_str)
                .filter(|s| crate::voice::spoken_variant_label_for_lang(s, "he"))
        });
        name.into_iter().chain(he)
    }

    /// Resolve the best display title for `lang` (e.g. `"Duck"` / `"ברווז"` / `"Утка"`),
    /// with graceful fallback to `"en"`, legacy `self.title`, and `self.subject`.
    pub fn title_for_lang(&self, lang: &str) -> String {
        let base = normalize_lang_tag(lang);
        if let Some(t) = self.titles.get(&base).filter(|s| !s.trim().is_empty()) {
            return t.trim().to_string();
        }
        if let Some(t) = self.titles.get("en").filter(|s| !s.trim().is_empty()) {
            return t.trim().to_string();
        }
        if !self.title.trim().is_empty() {
            return self.title.trim().to_string();
        }
        self.subject.trim().to_string()
    }

    /// Return a clean localized subtitle for the given take, or `""` if no meaningful
    /// variation label exists. NEVER exposes raw `take_id` like `"lion-take-1"` or `"duck-take-1"`.
    pub fn subtitle_for_take(&self, take_index: usize, lang: &str) -> String {
        if let Some(take) = self.takes.get(take_index) {
            let lbl = take.label_for_lang(lang);
            if !lbl.is_empty() {
                return lbl;
            }
        }
        self.qualifier
            .as_deref()
            .map(str::trim)
            .filter(|q| local_note(q, &normalize_lang_tag(lang)))
            .unwrap_or("")
            .to_string()
    }

    /// Resolve the visual path for `image_index`, falling back to `self.visual_path`.
    pub fn visual_path_for_index(&self, image_index: usize) -> &str {
        self.images
            .get(image_index)
            .map(|img| img.path.as_str())
            .filter(|p| !p.is_empty())
            .unwrap_or(&self.visual_path)
    }

    /// Resolve the audio file path for `take_index`, if configured.
    pub fn take_audio_path(&self, take_index: usize) -> Option<&str> {
        self.takes
            .get(take_index)
            .map(|t| t.path.as_str())
            .filter(|p| !p.is_empty())
    }

    /// Return true iff this Pack's primary visual file and at least one playable audio file
    /// actually exist on disk (no phantom entries).
    pub fn has_media_on_disk(&self) -> bool {
        let visual_ok = Path::new(&self.visual_path).is_file()
            || self.images.iter().any(|img| Path::new(&img.path).is_file());
        if !visual_ok {
            return false;
        }
        if !self.takes.is_empty() {
            return self.takes.iter().any(crate::sound_source::allowed);
        }
        let Some(dir) = Path::new(&self.visual_path).parent() else {
            return false;
        };
        !discover_disk_takes(dir, &self.id, self.generated).is_empty()
    }

    /// Parse a Sound Pack directory from disk (`pack.toml` v2 preferred, with fallback to
    /// `manifest.json` / `pack.json` and on-disk media discovery). Returns `Err` if real
    /// visual or audio files are missing on disk.
    pub fn from_pack_dir(dir: &Path) -> Result<Self, String> {
        if !dir.is_dir() {
            return Err(format!("pack directory '{}' does not exist", dir.display()));
        }
        let dir_id = dir
            .file_name()
            .and_then(|n| n.to_str())
            .map(String::from)
            .ok_or_else(|| format!("invalid pack directory name '{}'", dir.display()))?;

        let resolve_rel = |p: &str| -> Option<String> { resolve_contained_pack_file(dir, p) };

        // 1. Prefer Sound Pack v2 `pack.toml`.
        let toml_path = dir.join("pack.toml");
        if toml_path.is_file() {
            let raw = std::fs::read_to_string(&toml_path)
                .map_err(|e| format!("read {}: {e}", toml_path.display()))?;
            let parsed: SoundPackTomlManifest = toml::from_str(&raw)
                .map_err(|e| format!("parse {}: {e}", toml_path.display()))?;
            let id = if parsed.id.trim().is_empty() {
                dir_id.clone()
            } else {
                parsed.id.clone()
            };
            let subject = if parsed.subject.trim().is_empty() {
                id.replace(['-', '_'], " ")
            } else {
                parsed.subject.clone()
            };
            let mut titles = parsed.titles;
            let title = if !parsed.title.trim().is_empty() {
                parsed.title.clone()
            } else if let Some(en) = titles.get("en").filter(|s| !s.trim().is_empty()) {
                en.clone()
            } else {
                subject.clone()
            };
            titles.entry("en".into()).or_insert_with(|| title.clone());
            restore_hebrew_title(&mut titles, &subject, &id);
            let top_thumb = parsed
                .thumb
                .as_deref()
                .and_then(resolve_rel);

            let mut images: Vec<SoundImage> = parsed
                .images
                .into_iter()
                .enumerate()
                .filter_map(|(idx, mut img)| {
                    if img.id.trim().is_empty() {
                        img.id = format!("{id}-img-{}", idx + 1);
                    }
                    img.path = resolve_rel(&img.path)?;
                    img.thumb_path = img
                        .thumb_path
                        .and_then(|tp| resolve_rel(&tp))
                        .or_else(|| (idx == 0).then(|| top_thumb.clone()).flatten());
                    img.normalize_framing();
                    Some(img)
                })
                .collect();
            let reviewed = parsed.tags.iter().any(|t| t == "companion-reviewed");
            if images.is_empty() && !reviewed {
                images = discover_disk_images(dir, &id, parsed.generated);
            }

            let declared = !parsed.takes.is_empty();
            let mut takes: Vec<SoundTake> = parsed
                .takes
                .into_iter()
                .enumerate()
                .filter_map(|(idx, mut take)| {
                    if take.id.trim().is_empty() {
                        take.id = format!("{id}-take-{}", idx + 1);
                    }
                    take.path = resolve_rel(&take.path)?;
                    Some(take)
                })
                .collect();
            if !declared {
                takes = discover_disk_takes(dir, &id, parsed.generated);
            } else {
                // A duplicate row without attribution must not re-enable
                // the same file that another row identifies as speech.
                let rejected: std::collections::HashSet<_> = takes
                    .iter()
                    .filter(|take| !crate::sound_source::allowed(take))
                    .filter_map(|take| std::fs::canonicalize(&take.path).ok())
                    .collect();
                if !rejected.is_empty() {
                    takes.retain(|take| {
                        std::fs::canonicalize(&take.path)
                            .is_ok_and(|path| !rejected.contains(&path))
                    });
                }
            }
            if reviewed {
                // A missing or rejected asset invalidates only its own pair.
                // Never substitute a neighboring recording or photograph.
                let has_stock_photo = images.iter().any(|i| !i.id.starts_with("reviewed-"));
                takes.retain(|t| {
                    if !t.id.starts_with("reviewed-") {
                        return has_stock_photo;
                    }
                    images.iter().any(|img| t.image_id.as_ref() == Some(&img.id))
                });
                let has_stock_audio = takes.iter().any(|t| !t.id.starts_with("reviewed-"));
                images.retain(|img| {
                    if !img.id.starts_with("reviewed-") {
                        return has_stock_audio;
                    }
                    takes.iter().any(|t| t.image_id.as_ref() == Some(&img.id))
                });
            }
            let visual_path = images
                .first()
                .map(|img| img.path.clone())
                .ok_or_else(|| format!("pack '{}' missing visual asset on disk", id))?;
            if takes.is_empty() {
                return Err(format!("pack '{}' missing audio asset on disk", id));
            }
            let raw_cat = parsed.category.as_deref().unwrap_or("");
            let category = if raw_cat.trim().is_empty() {
                None
            } else {
                Some(normalize_pack_category(raw_cat).to_string())
            };
            let mut tags = parsed.tags;
            let raw_cat_trimmed = raw_cat.trim().to_ascii_lowercase();
            if !raw_cat_trimmed.is_empty()
                && category.as_deref() != Some(raw_cat_trimmed.as_str())
                && !tags.iter().any(|t| t.eq_ignore_ascii_case(&raw_cat_trimmed))
            {
                tags.push(raw_cat_trimmed);
            }
            let mut entry = Self {
                focal: None,
                id,
                subject,
                title,
                titles,
                category,
                tags,
                qualifier: parsed.qualifier.filter(|q| !q.trim().is_empty()),
                generated: parsed.generated,
                pinned: parsed.pinned,
                visual_path,
                images,
                takes,
            };
            crate::sounds_pipeline::SoundPackMeta::from_toml(&raw).apply_installed(&mut entry);
            return Ok(entry);
        }

        // 2. Fallback to `manifest.json` or legacy `pack.json`.
        let meta: Option<Value> = [dir.join("manifest.json"), dir.join("pack.json")]
            .into_iter()
            .find(|p| p.is_file())
            .map(|p| {
                let raw = std::fs::read_to_string(p).map_err(|_| "unreadable pack manifest")?;
                serde_json::from_str(&raw).map_err(|_| "invalid pack manifest")
            })
            .transpose()?;

        let id = meta
            .as_ref()
            .and_then(|m| m.get("id").and_then(Value::as_str))
            .filter(|s| !s.trim().is_empty())
            .map(String::from)
            .unwrap_or(dir_id);
        let subject = meta
            .as_ref()
            .and_then(|m| m.get("subject").and_then(Value::as_str))
            .filter(|s| !s.trim().is_empty())
            .map(String::from)
            .unwrap_or_else(|| id.replace('-', " "));
        let title = meta
            .as_ref()
            .and_then(|m| m.get("title").and_then(Value::as_str))
            .filter(|s| !s.trim().is_empty())
            .map(String::from)
            .unwrap_or_else(|| subject.clone());
        let mut titles = BTreeMap::new();
        if let Some(obj) = meta
            .as_ref()
            .and_then(|m| m.get("titles").and_then(Value::as_object))
        {
            for (k, v) in obj {
                if let Some(s) = v.as_str().filter(|s| !s.trim().is_empty()) {
                    titles.insert(normalize_lang_tag(k), s.trim().to_string());
                }
            }
        }
        titles.entry("en".into()).or_insert_with(|| title.clone());
        restore_hebrew_title(&mut titles, &subject, &id);
        let qualifier = meta
            .as_ref()
            .and_then(|m| m.get("qualifier").and_then(Value::as_str))
            .filter(|s| !s.trim().is_empty())
            .map(String::from);
        let generated = meta
            .as_ref()
            .and_then(|m| m.get("generated").and_then(Value::as_bool))
            .unwrap_or(false);
        let pinned = meta
            .as_ref()
            .and_then(|m| m.get("pinned").and_then(Value::as_bool))
            .unwrap_or(false);

        let mut images = Vec::new();
        if let Some(vf) = meta
            .as_ref()
            .and_then(|m| m.get("visual_file").and_then(Value::as_str))
            && let Some(vp) = resolve_rel(vf)
        {
            let mut img = SoundImage::new(format!("{id}-img-1"), vp);
            img.generated = generated;
            img.thumb_path = meta
                .as_ref()
                .and_then(|m| m.get("thumb_file").and_then(Value::as_str))
                .and_then(resolve_rel);
            images.push(img);
        }
        for disk_img in discover_disk_images(dir, &id, generated) {
            if !images.iter().any(|i| i.path == disk_img.path) {
                images.push(disk_img);
            }
        }
        let visual_path = images
            .first()
            .map(|i| i.path.clone())
            .ok_or_else(|| format!("pack '{}' missing visual asset on disk", id))?;

        let legacy_source = meta.as_ref().and_then(|m| m["provenance_audio"].as_str());
        if legacy_source.is_some_and(crate::sound_source::pronunciation) {
            return Err("pack audio is a spoken recording".into());
        }
        let takes = if let Some(af) = meta.as_ref().and_then(|m| m["audio_file"].as_str()) {
            let path = resolve_rel(af).ok_or("missing declared audio file")?;
            let mut take = SoundTake::new(format!("{id}-take-1"), path);
            take.generated = generated;
            take.provenance = legacy_source.map(String::from);
            vec![take]
                .into_iter()
                .filter(crate::sound_source::allowed)
                .collect()
        } else {
            discover_disk_takes(dir, &id, generated)
        };
        if takes.is_empty() {
            return Err(format!("pack '{}' missing audio asset on disk", id));
        }

        let raw_cat = meta
            .as_ref()
            .and_then(|m| m.get("category").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let category = raw_cat.map(|c| normalize_pack_category(c).to_string());
        let mut tags: Vec<String> = meta
            .as_ref()
            .and_then(|m| m.get("tags").and_then(Value::as_array))
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        if let Some(rc) = raw_cat {
            let low = rc.to_ascii_lowercase();
            if category.as_deref() != Some(low.as_str())
                && !tags.iter().any(|t| t.eq_ignore_ascii_case(&low))
            {
                tags.push(low);
            }
        }
        Ok(Self {
            focal: None,
            id,
            subject,
            title,
            titles,
            category,
            tags,
            qualifier,
            generated,
            pinned,
            visual_path,
            images,
            takes,
        })
    }
}

fn is_contained_pack_file(canonical_dir: &Path, candidate: &Path) -> bool {
    if !candidate.is_file() {
        return false;
    }
    let Ok(canonical_file) = std::fs::canonicalize(candidate) else {
        return false;
    };
    canonical_file.starts_with(canonical_dir)
}

/// Resolve a relative asset path inside `dir`, rejecting empty strings, absolute paths,
/// parent traversal (`..`), and symlinks whose canonical target escapes `dir`.
fn resolve_contained_pack_file(dir: &Path, raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let rel = Path::new(trimmed);
    if rel.is_absolute()
        || rel.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        return None;
    }
    let canonical_dir = std::fs::canonicalize(dir).ok()?;
    let candidate = dir.join(rel);
    if !is_contained_pack_file(&canonical_dir, &candidate) {
        return None;
    }
    Some(candidate.display().to_string())
}

fn discover_disk_images(dir: &Path, id: &str, generated: bool) -> Vec<SoundImage> {
    let Ok(canonical_dir) = std::fs::canonicalize(dir) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for name in ["visual.webp", "visual.jpg", "visual.jpeg", "visual.png"] {
        let p = dir.join(name);
        if is_contained_pack_file(&canonical_dir, &p) {
            paths.push(p);
        }
    }
    for sub in [dir.to_path_buf(), dir.join("images")] {
        if let Ok(rd) = std::fs::read_dir(&sub) {
            let mut extra: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    is_contained_pack_file(&canonical_dir, p)
                        && p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| !n.starts_with("thumb.") && !n.starts_with('.'))
                        && p.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
                            ext.eq_ignore_ascii_case("jpg")
                                || ext.eq_ignore_ascii_case("jpeg")
                                || ext.eq_ignore_ascii_case("webp")
                                || ext.eq_ignore_ascii_case("png")
                        })
                })
                .collect();
            extra.sort();
            for p in extra {
                if !paths.contains(&p) {
                    paths.push(p);
                }
            }
        }
    }
    let thumb = ["thumb.jpg", "thumb.webp", "thumb.png"]
        .into_iter()
        .map(|n| dir.join(n))
        .find(|p| is_contained_pack_file(&canonical_dir, p))
        .map(|p| p.display().to_string());
    paths
        .into_iter()
        .enumerate()
        .map(|(idx, p)| {
            let mut img = SoundImage::new(format!("{id}-img-{}", idx + 1), p.display().to_string());
            img.thumb_path = thumb.clone();
            img.generated = generated;
            img
        })
        .collect()
}

fn discover_disk_takes(dir: &Path, id: &str, generated: bool) -> Vec<SoundTake> {
    let Ok(canonical_dir) = std::fs::canonicalize(dir) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for sub in [dir.to_path_buf(), dir.join("takes")] {
        if let Ok(rd) = std::fs::read_dir(&sub) {
            let mut found: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    is_contained_pack_file(&canonical_dir, p)
                        && p.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
                            ext.eq_ignore_ascii_case("wav")
                                || ext.eq_ignore_ascii_case("ogg")
                                || ext.eq_ignore_ascii_case("opus")
                        })
                })
                .collect();
            found.sort();
            for p in found {
                if !paths.contains(&p) {
                    paths.push(p);
                }
            }
        }
    }
    paths
        .into_iter()
        .enumerate()
        .map(|(idx, p)| {
            let stem = p
                .file_stem()
                .and_then(|s| s.to_str())
                .map(String::from)
                .unwrap_or_else(|| format!("{id}-take-{}", idx + 1));
            let mut t = SoundTake::new(stem, p.display().to_string());
            t.generated = generated;
            t
        })
        .filter(crate::sound_source::allowed)
        .collect()
}

/// Active Sounds stage presentation state (tracks frame-before-audio readiness and RAM hygiene).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveSoundPresentation {
    pub presentation_id: u64,
    pub pack_id: String,
    pub subject: String,
    pub title: String,
    /// Retain the spoken language for touch actions, independent of UI locale.
    #[serde(default)]
    pub lang: String,
    /// Localized display titles for the active Pack (`en`, `he`, `ru`, ...).
    #[serde(default)]
    pub titles: BTreeMap<String, String>,
    /// Optional localized, explicitly reviewed name for this exact pair.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_title: Option<String>,
    /// Clean localized variation subtitle (empty unless a meaningful variation exists;
    /// NEVER raw `take_id` like `"duck-take-1"` or `"lion-take-1"`).
    #[serde(default)]
    pub subtitle: String,
    /// Normalized 7-domain UI category for the active Pack (`animals`, `vehicles`, ...).
    #[serde(default)]
    pub category: Option<String>,
    /// Optional specific breed/species/subtype for the active photo (e.g. `"Labrador"`, `"Barn Owl"`).
    #[serde(default)]
    pub variant_label: Option<String>,
    /// Optional layered continuous ambient soundscape running beneath foreground SFX at `-10 dB`.
    #[serde(default)]
    pub ambient_bed: Option<String>,
    pub take_id: String,
    pub take_index: usize,
    #[serde(default)]
    pub take_count: usize,
    #[serde(default)]
    pub audio_path: String,
    pub visual_path: String,
    /// Per-image provenance snapshotted from the exact `SoundImage` at presentation commit time
    /// so Screen Eyes never pairs a presentation path with a stale catalog index lookup.
    #[serde(default)]
    pub image_provenance: Option<String>,
    #[serde(default = "default_focal_coord")]
    pub focal_x: f32,
    #[serde(default = "default_sound_focal_y")]
    pub focal_y: f32,
    #[serde(default = "default_portrait_mode")]
    pub portrait_mode: String,
    #[serde(default)]
    pub image_index: usize,
    #[serde(default)]
    pub image_count: usize,
    /// Surface to restore on `sounds.close` (`"sounds"` when opened from Grid Library,
    /// `"clock"` when opened from Clock/Voice).
    #[serde(default = "default_parent_surface")]
    pub parent_surface: String,
    pub first_frame_ready: bool,
    pub audio_started_after_frame: bool,
    pub playing: bool,
    /// True when conversational barge-in or follow-up stopped the audio clip while keeping
    /// the visual presentation on screen until superseded or explicitly closed.
    #[serde(default)]
    pub audio_stopped: bool,
    pub generated: bool,
    pub active_decoded_bytes: usize,
    pub previous_dropped: bool,
    pub preloaded_packs_count: usize,
}

fn default_parent_surface() -> String {
    "clock".to_string()
}

impl ActiveSoundPresentation {
    pub fn title_for_lang(&self, lang: &str) -> String {
        let base = normalize_lang_tag(lang);
        if let Some(t) = self.titles.get(&base).filter(|s| !s.trim().is_empty()) {
            return t.trim().to_string();
        }
        if let Some(t) = self.titles.get("en").filter(|s| !s.trim().is_empty()) {
            return t.trim().to_string();
        }
        self.title.clone()
    }
}

/// Single-active-Pack decoded RAM slot (never preloads inactive Packs; dropped on switch/stop).
#[derive(Debug, Default)]
struct ActiveDecodedBuffer {
    pack_id: Option<String>,
    visual_bytes: Vec<u8>,
    audio_bytes: Vec<u8>,
}

impl ActiveDecodedBuffer {
    fn total_bytes(&self) -> usize {
        self.visual_bytes.len() + self.audio_bytes.len()
    }

    fn clear(&mut self) -> bool {
        let had_data =
            self.pack_id.is_some() || !self.visual_bytes.is_empty() || !self.audio_bytes.is_empty();
        self.pack_id = None;
        self.visual_bytes.clear();
        self.visual_bytes.shrink_to_fit();
        self.audio_bytes.clear();
        self.audio_bytes.shrink_to_fit();
        had_data
    }
}

/// Filename inside `state_dir` for persisted per-pack last-played image/take indices.
pub const SOUNDS_PLAY_HISTORY_FILENAME: &str = "sounds-play-history.json";

const MAX_PERSISTED_PLAY_HISTORY_PACKS: usize = 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct PersistedPackLastPlay {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_image: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_take: Option<usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedSoundsPlayHistory {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    packs: BTreeMap<String, PersistedPackLastPlay>,
}

fn load_persisted_play_history(
    path: &Path,
) -> std::collections::HashMap<String, PackShuffleState> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return std::collections::HashMap::new();
    };
    let persisted = match serde_json::from_str::<PersistedSoundsPlayHistory>(&raw) {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!(
                event = "sounds_play_history_corrupt",
                error = %err,
                "ignoring unreadable sounds play history"
            );
            return std::collections::HashMap::new();
        }
    };
    let mut history = std::collections::HashMap::with_capacity(persisted.packs.len());
    for (pack_id, rec) in persisted
        .packs
        .into_iter()
        .take(MAX_PERSISTED_PLAY_HISTORY_PACKS)
    {
        if rec.last_image.is_some() || rec.last_take.is_some() {
            history.insert(
                pack_id,
                PackShuffleState {
                    known_images: 0,
                    known_takes: 0,
                    last_image: rec.last_image,
                    last_take: rec.last_take,
                    image_ring: Vec::new(),
                    take_ring: Vec::new(),
                    subtype_plays: 0,
                },
            );
        }
    }
    history
}

fn write_persisted_play_history(
    path: &Path,
    packs: BTreeMap<String, PersistedPackLastPlay>,
) -> Result<(), String> {
    let payload = PersistedSoundsPlayHistory { version: 1, packs };
    let bytes = serde_json::to_vec(&payload)
        .map_err(|e| format!("serialize sounds play history: {e}"))?;
    crate::backup::write_file_atomic_durable(path, &bytes, 0o600)
        .map_err(|e| format!("persist sounds play history: {e}"))
}

/// Per-pack non-repeating shuffle rings for multi-photo and multi-take Sound Packs.
#[derive(Debug, Default)]
struct PackShuffleState {
    known_images: usize,
    known_takes: usize,
    last_image: Option<usize>,
    last_take: Option<usize>,
    image_ring: Vec<usize>,
    take_ring: Vec<usize>,
    subtype_plays: u8,
}

fn shuffle_indices(indices: &mut [usize]) {
    if indices.len() <= 1 {
        return;
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seed = u128::from_le_bytes(*uuid::Uuid::new_v4().as_bytes());
    let now_nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut state = (seed as u64)
        ^ ((seed >> 64) as u64)
        ^ (now_nanos as u64)
        ^ ((now_nanos >> 64) as u64)
        ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    // SplitMix64 finalizer so low bits are uniformly distributed before Fisher-Yates.
    state = (state ^ (state >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    state = (state ^ (state >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    state ^= state >> 31;
    if state == 0 {
        state = 0xA076_1D64_78BD_642F;
    }
    for i in (1..indices.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let j = (state as usize) % (i + 1);
        indices.swap(i, j);
    }
}

fn sync_ring_len(ring: &mut Vec<usize>, known_count: &mut usize, count: usize) {
    if count <= 1 {
        ring.clear();
        *known_count = count;
        return;
    }
    if *known_count != count {
        if *known_count > 0 && count > *known_count {
            ring.retain(|&idx| idx < count);
            let mut added: Vec<usize> = (*known_count..count)
                .filter(|idx| !ring.contains(idx))
                .collect();
            shuffle_indices(&mut added);
            ring.extend(added);
        } else {
            ring.clear();
        }
        *known_count = count;
    } else {
        ring.retain(|&idx| idx < count);
    }
}

fn next_from_ring(
    ring: &mut Vec<usize>,
    known_count: &mut usize,
    last: Option<usize>,
    count: usize,
) -> usize {
    if count <= 1 {
        ring.clear();
        *known_count = count;
        return 0;
    }
    sync_ring_len(ring, known_count, count);
    if ring.is_empty() {
        // Shuffle the full `0..count` range even on the very first play (`last.is_none()`)
        // so fresh catalogs and restarts never deterministically repeat index 0.
        *ring = (0..count).collect();
        shuffle_indices(ring);
        if let Some(prev) = last
            && ring.last() == Some(&prev)
            && ring.len() > 1
        {
            let last_pos = ring.len() - 1;
            ring.swap(0, last_pos);
        }
    } else if let Some(prev) = last
        && ring.last() == Some(&prev)
    {
        if let Some(alt_pos) = ring.iter().position(|&idx| idx != prev) {
            let last_pos = ring.len() - 1;
            ring.swap(alt_pos, last_pos);
        } else {
            // Only the previous index remained in the ring; start a fresh cycle excluding it.
            *ring = (0..count).collect();
            shuffle_indices(ring);
            if ring.last() == Some(&prev) && ring.len() > 1 {
                let last_pos = ring.len() - 1;
                ring.swap(0, last_pos);
            }
        }
    }
    ring.pop().unwrap_or(0)
}

/// Local Sounds Pack catalog + playback state machine (100% silent metadata/decode tracking).
pub struct SoundsCatalog {
    packs: Mutex<BTreeMap<String, SoundPackEntry>>,
    packs_revision: AtomicU64,
    active: Mutex<Option<ActiveSoundPresentation>>,
    decoded_ram: Mutex<ActiveDecodedBuffer>,
    play_history: Mutex<std::collections::HashMap<String, PackShuffleState>>,
    has_history_path: std::sync::atomic::AtomicBool,
    history_path: Mutex<Option<PathBuf>>,
}

impl SoundsCatalog {
    /// Create an empty catalog (used when populating strictly from real on-disk packs).
    pub fn empty() -> Self {
        Self {
            packs: Mutex::new(BTreeMap::new()),
            packs_revision: AtomicU64::new(0),
            active: Mutex::new(None),
            decoded_ram: Mutex::new(ActiveDecodedBuffer::default()),
            play_history: Mutex::new(std::collections::HashMap::new()),
            has_history_path: std::sync::atomic::AtomicBool::new(false),
            history_path: Mutex::new(None),
        }
    }

    /// Create an empty catalog backed by persisted play history under `state_dir` so restarts
    /// never repeat the last played take/photo for multi-variation packs.
    pub fn open_empty(state_dir: &Path) -> Self {
        Self::empty().with_history_dir(state_dir)
    }

    /// Create a default-pack catalog backed by persisted play history under `state_dir`.
    pub fn open_with_default_packs(state_dir: &Path) -> Self {
        Self::with_default_packs().with_history_dir(state_dir)
    }

    /// Attach a state directory for atomic `0600` persistence of per-pack last-played indices.
    pub fn with_history_dir(self, state_dir: &Path) -> Self {
        self.set_history_dir(state_dir);
        self
    }

    /// Configure (or update) the play-history persistence directory and load any saved last-play
    /// indices for packs not yet played in this process.
    pub fn set_history_dir(&self, state_dir: &Path) {
        let path = state_dir.join(SOUNDS_PLAY_HISTORY_FILENAME);
        let loaded = load_persisted_play_history(&path);
        if !loaded.is_empty() {
            let mut history = self.play_history.lock().unwrap();
            for (pack_id, state) in loaded {
                history.entry(pack_id).or_insert(state);
            }
        }
        *self.history_path.lock().unwrap() = Some(path);
        self.has_history_path.store(true, Ordering::Release);
    }

    fn snapshot_persisted_history(
        history: &std::collections::HashMap<String, PackShuffleState>,
    ) -> BTreeMap<String, PersistedPackLastPlay> {
        let mut out = BTreeMap::new();
        for (pack_id, state) in history {
            if out.len() >= MAX_PERSISTED_PLAY_HISTORY_PACKS {
                break;
            }
            if state.last_image.is_some() || state.last_take.is_some() {
                out.insert(
                    pack_id.clone(),
                    PersistedPackLastPlay {
                        last_image: state.last_image,
                        last_take: state.last_take,
                    },
                );
            }
        }
        out
    }

    fn persist_play_history(&self, snapshot: BTreeMap<String, PersistedPackLastPlay>) {
        let guard = self.history_path.lock().unwrap();
        if let Some(ref path) = *guard
            && let Err(err) = write_persisted_play_history(path, snapshot)
        {
            tracing::warn!(
                event = "sounds_play_history_persist_failed",
                error = %err,
                "failed to persist sounds play history"
            );
        }
    }

    pub fn with_default_packs() -> Self {
        let mut packs = BTreeMap::new();
        for (id, subject, title, cat, tags_raw, titles_kv, takes) in [
            (
                "duck",
                "duck",
                "Duck",
                "animals",
                &["bird", "farm", "water"][..],
                [("en", "Duck"), ("he", "ברווז"), ("ru", "Утка")],
                vec![("duck-take-1", None), ("duck-mallard-call", Some("Mallard call"))],
            ),
            (
                "dump-truck",
                "dump truck",
                "Dump truck",
                "vehicles",
                &["construction", "truck"][..],
                [("en", "Dump truck"), ("he", "משאית עפר"), ("ru", "Самосвал")],
                vec![("dump-truck-take-1", None)],
            ),
            (
                "jet",
                "jet",
                "Jet plane",
                "vehicles",
                &["aircraft", "aviation"][..],
                [("en", "Jet plane"), ("he", "מטוס סילון"), ("ru", "Самолёт")],
                vec![("jet-take-1", None)],
            ),
            (
                "hammer",
                "hammer",
                "Hammer on a nail",
                "everyday",
                &["tool", "workshop"][..],
                [("en", "Hammer on a nail"), ("he", "פטיש ומסמר"), ("ru", "Молоток")],
                vec![("hammer-take-1", None)],
            ),
            (
                "lion",
                "lion",
                "Lion",
                "animals",
                &["safari", "big cat", "roar"][..],
                [("en", "Lion"), ("he", "אריה"), ("ru", "Лев")],
                vec![("lion-roar-1", None), ("lion-roar-2", None)],
            ),
        ] {
            let titles: BTreeMap<String, String> = titles_kv
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            let visual_path = format!("packs/{id}/visual.jpg");
            let images = vec![SoundImage::new(format!("{id}-img-1"), visual_path.clone())];
            let takes: Vec<SoundTake> = takes
                .into_iter()
                .map(|(tid, en_lbl)| {
                    let mut t = SoundTake::new(tid, format!("packs/{id}/{tid}.wav"));
                    if let Some(lbl) = en_lbl {
                        t.labels.insert("en".into(), lbl.into());
                    }
                    t
                })
                .collect();
            packs.insert(
                id.to_string(),
                SoundPackEntry {
                    focal: None,
                    id: id.to_string(),
                    subject: subject.to_string(),
                    title: title.to_string(),
                    titles,
                    category: Some(cat.to_string()),
                    tags: tags_raw.iter().map(|s| (*s).to_string()).collect(),
                    qualifier: None,
                    generated: false,
                    pinned: id == "duck" || id == "dump-truck",
                    visual_path,
                    images,
                    takes,
                },
            );
        }
        Self {
            packs: Mutex::new(packs),
            packs_revision: AtomicU64::new(0),
            active: Mutex::new(None),
            decoded_ram: Mutex::new(ActiveDecodedBuffer::default()),
            play_history: Mutex::new(std::collections::HashMap::new()),
            has_history_path: std::sync::atomic::AtomicBool::new(false),
            history_path: Mutex::new(None),
        }
    }

    pub fn register_pack(&self, pack: SoundPackEntry) {
        let mut packs = self.packs.lock().unwrap();
        packs.insert(pack.id.clone(), pack);
        self.packs_revision.fetch_add(1, Ordering::Release);
    }

    pub fn remove_pack(&self, pack_id: &str) {
        let mut packs = self.packs.lock().unwrap();
        if packs.remove(pack_id).is_some() {
            self.packs_revision.fetch_add(1, Ordering::Release);
        }
    }

    /// Cheap change detection for views of the installed library.
    pub fn packs_revision(&self) -> u64 {
        self.packs_revision.load(Ordering::Acquire)
    }

    pub fn is_pack_pinned(&self, pack_id: &str) -> bool {
        self.packs.lock().unwrap().get(pack_id).is_some_and(|pack| pack.pinned)
    }

    pub fn get_pack(&self, pack_id: &str) -> Option<SoundPackEntry> {
        self.packs.lock().unwrap().get(pack_id).cloned()
    }

    pub fn list_packs(&self) -> Vec<SoundPackEntry> {
        self.packs.lock().unwrap().values().cloned().collect()
    }

    pub fn active_decoded_bytes(&self) -> usize {
        self.decoded_ram.lock().unwrap().total_bytes()
    }

    pub fn active_decoded_pack_id(&self) -> Option<String> {
        self.decoded_ram.lock().unwrap().pack_id.clone()
    }

    pub fn preloaded_packs_count(&self) -> usize {
        0 // Strict RAM hygiene: never preload inactive Packs
    }

    fn find_pack_unqualified_locked(
        packs: &BTreeMap<String, SoundPackEntry>,
        query: &str,
    ) -> Option<SoundPackEntry> {
        let norm = normalize_subject(query);
        if norm.is_empty() {
            return None;
        }
        let matches_pack = |p: &SoundPackEntry| {
            p.id == norm
                || normalize_subject(&p.subject) == norm
                || normalize_subject(&p.title) == norm
                || p.titles
                    .values()
                    .any(|t| normalize_subject(t) == norm)
        };
        // Prefer unqualified canonical packs first, then any exact match.
        packs
            .values()
            .find(|p| p.qualifier.as_deref().is_none_or(|q| q.trim().is_empty()) && matches_pack(p))
            .or_else(|| packs.values().find(|p| matches_pack(p)))
            .cloned()
    }

    /// Resolve a Sound Pack using strict exact matching with qualifier-to-alias fallback:
    /// 1. Exact `(subject, qualifier)` match
    /// 2. If `qualifier` is non-empty: exact match on `qualifier` alone (e.g. `("chicken", Some("rooster"))` -> `rooster`),
    ///    then combined `"subject qualifier"` and `"qualifier subject"`
    /// 3. Fallback to exact unqualified `subject` match before declaring a cache miss.
    pub fn find_pack_exact(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Option<SoundPackEntry> {
        let norm_sub = normalize_subject(subject);
        let norm_qual = qualifier.map(normalize_subject).filter(|q| !q.is_empty());
        let packs = self.packs.lock().unwrap();
        if let Some(ref q) = norm_qual {
            // (1) Exact (subject, qualifier) match.
            if let Some(p) = packs.values().find(|p| {
                (p.id == norm_sub
                    || normalize_subject(&p.subject) == norm_sub
                    || normalize_subject(&p.title) == norm_sub
                    || p.titles.values().any(|t| normalize_subject(t) == norm_sub))
                    && p.qualifier.as_deref().map(normalize_subject).as_deref() == Some(q.as_str())
            }) {
                return Some(p.clone());
            }
            // (2a) Qualifier alone matches an existing canonical pack (e.g. qualifier="rooster").
            if let Some(p) = Self::find_pack_unqualified_locked(&packs, q) {
                return Some(p);
            }
            // (2b) Combined "subject qualifier" / "qualifier subject".
            if !norm_sub.is_empty() {
                let fwd = format!("{norm_sub}-{q}");
                if let Some(p) = Self::find_pack_unqualified_locked(&packs, &fwd) {
                    return Some(p);
                }
                let rev = format!("{q}-{norm_sub}");
                if let Some(p) = Self::find_pack_unqualified_locked(&packs, &rev) {
                    return Some(p);
                }
            }
            // (3) Fallback to exact unqualified subject match.
            return Self::find_pack_unqualified_locked(&packs, subject);
        }
        Self::find_pack_unqualified_locked(&packs, subject)
    }

    pub fn find_pack(&self, subject: &str, qualifier: Option<&str>) -> Option<SoundPackEntry> {
        self.find_pack_exact(subject, qualifier)
    }

    /// Match a specific `SoundImage.variant_label` across installed unqualified packs
    /// (e.g. `"Golden Retriever"` inside `"dog"`) so `sounds.play` can immediately open that
    /// exact photo index without letting a qualified pack hijack unqualified queries.
    pub fn find_pack_by_variant_label(&self, query: &str) -> Option<(SoundPackEntry, usize)> {
        let q = normalize_subject(query);
        if q.is_empty() {
            return None;
        }
        let packs = self.packs.lock().unwrap();
        for pack in packs.values() {
            if pack
                .qualifier
                .as_deref()
                .is_some_and(|pq| !pq.trim().is_empty())
            {
                continue;
            }
            for (idx, img) in pack.images.iter().enumerate() {
                if pack.variant_names(img).any(|label| normalize_subject(label) == q) {
                    return Some((pack.clone(), idx));
                }
            }
        }
        None
    }

    pub(crate) fn select_indices_for_play(&self, pack: &SoundPackEntry) -> (usize, usize) {
        self.select_pair(pack, None, None)
    }

    pub(crate) fn select_indices_for_different(
        &self,
        pack: &SoundPackEntry,
        prev_image: usize,
        prev_take: usize,
    ) -> (usize, usize) {
        self.select_pair(pack, Some((prev_image, prev_take)), None)
    }

    fn select_pair(
        &self,
        pack: &SoundPackEntry,
        previous: Option<(usize, usize)>,
        forced: Option<usize>,
    ) -> (usize, usize) {
        let take_count = pack.takes.len().max(1);
        let mut history = self.play_history.lock().unwrap();
        let state = history.entry(pack.id.clone()).or_default();
        let (prev_image, prev_take) = previous
            .map(|(image, take)| (Some(image), Some(take)))
            .unwrap_or((state.last_image, state.last_take));
        let forced = forced.filter(|&i| i < pack.images.len());
        // A reviewed photo is inseparable from its recording, including when
        // a child asks for that exact subtype before the shuffle reaches it.
        let exact = forced.and_then(|index| {
            let img = &pack.images[index];
            pack.takes.iter().position(|t| t.image_id.as_ref() == Some(&img.id))
                .or_else(|| {
                    // A photo-only stock variant must never borrow a newly
                    // reviewed recording from a different pair.
                    pack.takes.iter().any(|t| t.id.starts_with("reviewed-"))
                        .then(|| pack.takes.iter().position(|t| !t.id.starts_with("reviewed-"))).flatten()
                })
        });
        let take_idx = if let Some(idx) = exact {
            state.take_ring.retain(|&n| n != idx);
            idx
        } else {
            next_from_ring(&mut state.take_ring, &mut state.known_takes, prev_take, take_count)
        };
        let take = pack.takes.get(take_idx);
        // Companion appends pairs after the original gallery. Only original
        // photos may rotate independently on unpaired legacy recordings.
        let image_count = pack.images.iter().position(|i| i.id.starts_with("reviewed-"))
            .unwrap_or(pack.images.len()).max(1);
        let linked = take.filter(|t| take_count > 1 || t.id.starts_with("reviewed-"))
            .and_then(|t| t.image_id.as_ref())
            .and_then(|id| pack.images.iter().position(|img| &img.id == id))
            .filter(|&idx| image_count <= 1 || prev_image != Some(idx) || pack.images[idx].id.starts_with("reviewed-"));
        let image_idx = if let Some(idx) = forced.or(linked) {
            sync_ring_len(&mut state.image_ring, &mut state.known_images, image_count);
            state.image_ring.retain(|&v| v != idx);
            idx
        } else {
            next_from_ring(&mut state.image_ring, &mut state.known_images, prev_image, image_count)
        };
        state.last_take = Some(take_idx);
        state.last_image = Some(image_idx);
        let snapshot = self.has_history_path.load(Ordering::Acquire)
            .then(|| Self::snapshot_persisted_history(&history));
        drop(history);
        if let Some(snapshot) = snapshot {
            self.persist_play_history(snapshot);
        }
        (image_idx, take_idx)
    }

    // The parent must have identified this exact photo and recording as a
    // named subtype. Captions, stock image labels and filenames never qualify.
    fn reviewed_title(&self, pack: &SoundPackEntry, image: usize, take: usize,
                      lang: &str, requested: bool) -> Option<String> {
        let t = pack.takes.get(take)?;
        let img = pack.images.get(image)?;
        if !t.id.starts_with("reviewed-") || t.image_id.as_deref() != Some(img.id.as_str())
            || img.variant_label.is_none() || !pack.tags.iter().any(|tag| tag == "companion-reviewed")
        {
            return None;
        }
        let title = t.label_for_lang(lang);
        if !crate::voice::spoken_variant_label_for_lang(&title, lang) {
            return None;
        }
        if !requested {
            let mut history = self.play_history.lock().unwrap();
            let state = history.entry(pack.id.clone()).or_default();
            state.subtype_plays = (state.subtype_plays + 1) % 3;
            if state.subtype_plays != 2 { return None; }
        }
        Some(title)
    }

    /// Play a specific local pack by canonical ID with frame-before-audio readiness and
    /// strict single-active-Pack RAM residency (drops any previous Pack's decoded buffers).
    ///
    /// When `strict_disk` is true, refuses to fabricate dummy bytes if visual or audio files
    /// are missing on disk and returns `Err("pack media files missing on disk")`.
    pub fn play_pack_entry_with_options(
        &self,
        presentation_id: u64,
        pack: SoundPackEntry,
        lang: &str,
        parent_surface: &str,
        strict_disk: bool,
    ) -> Result<ActiveSoundPresentation, String> {
        self.play_pack_entry_with_image(
            presentation_id,
            pack,
            lang,
            parent_surface,
            strict_disk,
            None,
        )
    }

    /// Play a specific local pack, optionally jumping directly to `forced_image_index`
    /// (used for `variant_label` breed/subtype jumps and live image remix crossfades).
    pub fn play_pack_entry_with_image(
        &self,
        presentation_id: u64,
        pack: SoundPackEntry,
        lang: &str,
        parent_surface: &str,
        strict_disk: bool,
        forced_image_index: Option<usize>,
    ) -> Result<ActiveSoundPresentation, String> {
        self.play_pack_entry_with_image_if(
            presentation_id,
            pack,
            lang,
            parent_surface,
            strict_disk,
            forced_image_index,
            || true,
        )
        .map(|opt| opt.expect("unconditional play_pack_entry_with_image always commits"))
    }

    /// Atomically commit a sound presentation ONLY if `allow_commit()` still returns `true`
    /// while holding the presentation & RAM locks (zero TOCTOU between fence check and install).
    #[allow(clippy::too_many_arguments)]
    pub fn play_pack_entry_with_image_if(
        &self,
        presentation_id: u64,
        pack: SoundPackEntry,
        lang: &str,
        parent_surface: &str,
        strict_disk: bool,
        forced_image_index: Option<usize>,
        allow_commit: impl FnOnce() -> bool,
    ) -> Result<Option<ActiveSoundPresentation>, String> {
        let (image_idx, take_idx) = match forced_image_index {
            Some(index) => self.select_pair(&pack, None, Some(index)),
            None => self.select_indices_for_play(&pack),
        };
        let visual_path_str = pack.visual_path_for_index(image_idx).to_string();
        let visual_path_obj = Path::new(&visual_path_str);
        let visual_disk = std::fs::read(visual_path_obj).ok();

        // Never substitute a sibling (possibly a rejected pronunciation)
        // when a declared take disappears between selection and playback.
        let take_audio_disk = if pack.takes.is_empty() {
            visual_path_obj.parent().and_then(|dir| {
                discover_disk_takes(dir, &pack.id, pack.generated)
                    .into_iter()
                    .next()
            })
        } else {
            pack.takes.get(take_idx).cloned()
        }
        .filter(|t| {
            !t.provenance
                .as_deref()
                .is_some_and(crate::sound_source::pronunciation)
        })
        .and_then(|take| {
            let bytes = crate::sounds_pipeline::read_sound_effect(Path::new(&take.path)).ok()?;
            Some((take.path, bytes))
        });

        // Never fabricate phantom bytes when strict disk verification is enabled OR when
        // the pack points to an absolute filesystem path whose files are missing!
        let must_exist_on_disk = strict_disk || visual_path_obj.is_absolute();
        let (visual_bytes, audio_path, audio_bytes) = match (visual_disk, take_audio_disk) {
            (Some(vb), Some((ap, ab))) => (vb, ap, ab),
            _ if must_exist_on_disk => {
                return Err(format!(
                    "pack '{}' media files missing on disk ({})",
                    pack.id, visual_path_str
                ));
            }
            (vb, ab) => {
                // In-memory unit-test stub (relative `packs/...` path when `strict_disk == false`).
                let (ap, abytes) = ab.unwrap_or_else(|| {
                    (
                        pack.take_audio_path(take_idx).unwrap_or("").to_string(),
                        vec![0u8; 2048],
                    )
                });
                (vb.unwrap_or_else(|| vec![1u8; 4096]), ap, abytes)
            }
        };

        let take_id = pack
            .takes
            .get(take_idx)
            .map(|t| t.id.clone())
            .unwrap_or_else(|| format!("{}-take-{}", pack.id, take_idx + 1));
        let title = pack.title_for_lang(lang);
        let subtitle = pack.subtitle_for_take(take_idx, lang);
        let image_count = pack.images.len().max(1);
        let take_count = pack.takes.len().max(1);
        let parent = if parent_surface.trim().is_empty() {
            "clock".to_string()
        } else {
            parent_surface.trim().to_string()
        };

        let (focal_x, focal_y, portrait_mode, variant_label, image_provenance) = pack
            .images
            .get(image_idx)
            .map(|img| {
                let [x, y] = normalize_sound_focal(Some([img.focal_x, img.focal_y]));
                (
                    x, y,
                    normalize_portrait_mode(&img.portrait_mode),
                    img.variant_label
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from),
                    img.provenance
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from),
                )
            })
            .unwrap_or_else(|| {
                let [x, y] = normalize_sound_focal(pack.focal);
                (x, y, default_portrait_mode(), None, None)
            });

        let mut ram = self.decoded_ram.lock().unwrap();
        let mut active = self.active.lock().unwrap();
        if !allow_commit() {
            return Ok(None);
        }
        let previous_dropped = ram.clear();
        ram.pack_id = Some(pack.id.clone());
        ram.visual_bytes = visual_bytes;
        ram.audio_bytes = audio_bytes;
        let active_decoded_bytes = ram.total_bytes();

        let pres = ActiveSoundPresentation {
            reviewed_title: self.reviewed_title(&pack, image_idx, take_idx, lang, forced_image_index.is_some()),
            presentation_id,
            pack_id: pack.id,
            subject: pack.subject,
            title,
            lang: normalize_lang_tag(lang),
            titles: pack.titles,
            subtitle,
            category: pack.category,
            variant_label,
            ambient_bed: None,
            take_id,
            take_index: take_idx,
            take_count,
            audio_path,
            visual_path: visual_path_str,
            image_provenance,
            focal_x,
            focal_y,
            portrait_mode,
            image_index: image_idx,
            image_count,
            parent_surface: parent,
            first_frame_ready: true,
            audio_started_after_frame: true,
            playing: true,
            audio_stopped: false,
            generated: pack.generated,
            active_decoded_bytes,
            previous_dropped,
            preloaded_packs_count: 0,
        };
        *active = Some(pres.clone());
        drop(active);
        drop(ram);
        Ok(Some(pres))
    }

    /// Play a specific local pack by canonical ID (backward-compatible helper for tests).
    pub fn play_pack_entry(
        &self,
        presentation_id: u64,
        pack: SoundPackEntry,
    ) -> ActiveSoundPresentation {
        self.play_pack_entry_with_options(presentation_id, pack, "en", "clock", false)
            .expect("in-memory play_pack_entry")
    }

    /// Play a cached pack with explicit frame-before-audio readiness invariant.
    pub fn play(
        &self,
        presentation_id: u64,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Option<ActiveSoundPresentation> {
        let pack = self.find_pack(subject, qualifier)?;
        self.play_pack_entry_with_options(presentation_id, pack, "en", "clock", false)
            .ok()
    }

    /// Replay the exact same take and visual.
    ///
    /// Always advances `presentation_id` (to `max(presentation_id, previous + 1)`) so the
    /// UI/audio driver — which re-triggers WAV playback whenever the active presentation id
    /// changes — plays the take again on every "Again". Callers pass a fresh id from
    /// `SessionManager::begin_presentation()` to keep the fencing counter monotonic.
    pub fn replay(&self, presentation_id: u64) -> Result<ActiveSoundPresentation, String> {
        let mut active = self.active.lock().unwrap();
        let Some(pres) = active.as_mut() else {
            return Err("no active sound presentation to replay".into());
        };
        if Path::new(&pres.audio_path).is_absolute()
            && !self
                .packs
                .lock()
                .unwrap()
                .get(&pres.pack_id)
                .is_some_and(|p| {
                    p.takes
                        .iter()
                        .any(|t| t.path == pres.audio_path && crate::sound_source::allowed(t))
                })
        {
            return Err("previous recording no longer available".into());
        }
        pres.presentation_id = next_presentation_id(pres.presentation_id, presentation_id);
        pres.first_frame_ready = true;
        pres.audio_started_after_frame = true;
        pres.playing = true;
        pres.audio_stopped = false;
        Ok(pres.clone())
    }

    /// Keep the subject on screen and advance to a genuinely different `(take, image)` pair
    /// (or indicate creation needed when `takes.len() <= 1` or `force_new == true`).
    pub fn different_with_options(
        &self,
        presentation_id: u64,
        force_new: bool,
        lang: &str,
    ) -> Result<(ActiveSoundPresentation, bool), String> {
        let mut active = self.active.lock().unwrap();
        let Some(pres) = active.as_mut() else {
            return Err("no active sound presentation for alternate take".into());
        };
        let packs = self.packs.lock().unwrap();
        let Some(pack) = packs.get(&pres.pack_id) else {
            return Err("active pack no longer exists".into());
        };
        let needs_create = force_new || pack.takes.len() <= 1;
        if pack.takes.len() > 1 && !force_new {
            let prev_take = pres.take_index;
            let prev_image = pres.image_index;
            let (next_image, next_take) =
                self.select_indices_for_different(pack, prev_image, prev_take);
            debug_assert_ne!(next_take, prev_take);
            let take = &pack.takes[next_take];
            if Path::new(&take.path).is_absolute() && !crate::sound_source::allowed(take) {
                return Err("alternate recording no longer available".into());
            }
            pres.reviewed_title = self.reviewed_title(pack, next_image, next_take, lang, false);
            pres.take_index = next_take;
            pres.take_id = take.id.clone();
            pres.audio_path = take.path.clone();
            pres.subtitle = pack.subtitle_for_take(pres.take_index, lang);
            pres.image_index = next_image;
            if let Some(img) = pack.images.get(pres.image_index) {
                pres.visual_path = img.path.clone();
            } else {
                pres.visual_path = pack.visual_path_for_index(pres.image_index).to_string();
            }
            pres.take_count = pack.takes.len().max(1);
            pres.image_count = pack.images.len().max(1);
            if let Some(img) = pack.images.get(pres.image_index) {
                [pres.focal_x, pres.focal_y] = normalize_sound_focal(Some([img.focal_x, img.focal_y]));
                pres.portrait_mode = normalize_portrait_mode(&img.portrait_mode);
                pres.variant_label = img
                    .variant_label
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                pres.image_provenance = img
                    .provenance
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
            }
            pres.lang = normalize_lang_tag(lang);
            pres.title = pack.title_for_lang(lang);
            pres.titles = pack.titles.clone();
            pres.presentation_id = next_presentation_id(pres.presentation_id, presentation_id);
            pres.first_frame_ready = true;
            pres.audio_started_after_frame = true;
            pres.playing = true;
            pres.audio_stopped = false;
        } else {
            // Single-take pack (or forced new take): do NOT advance `presentation_id` and do NOT
            // rebind `image_provenance` while `pres.visual_path` remains unchanged (prevents pairing
            // an old visual path with a replaced catalog entry's provenance).
            pres.take_count = pack.takes.len().max(1);
            pres.image_count = pack.images.len().max(1);
            if let Some(img) = pack.images.get(pres.image_index) {
                [pres.focal_x, pres.focal_y] = normalize_sound_focal(Some([img.focal_x, img.focal_y]));
                pres.portrait_mode = normalize_portrait_mode(&img.portrait_mode);
                pres.variant_label = img
                    .variant_label
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
            }
            pres.lang = normalize_lang_tag(lang);
            pres.title = pack.title_for_lang(lang);
            pres.titles = pack.titles.clone();
        }
        Ok((pres.clone(), needs_create))
    }

    /// Advance to a different take, or leave the current presentation in place
    /// and report that there is no alternative.
    pub fn different(
        &self,
        presentation_id: u64,
    ) -> Result<(ActiveSoundPresentation, bool), String> {
        self.different_with_options(presentation_id, false, "en")
    }

    /// Return `true` iff `presentation_id` is currently the active Sound Pack presentation.
    pub fn is_active_presentation(&self, presentation_id: u64) -> bool {
        self.active
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|p| p.presentation_id == presentation_id && p.playing)
    }

    /// Attach or clear an optional layered ambient soundscape bed (`-10 dB` on `AudioRail::Media`)
    /// for the currently active Sound Pack presentation.
    pub fn set_active_ambient_bed(&self, presentation_id: u64, bed: Option<String>) -> bool {
        let mut active = self.active.lock().unwrap();
        if let Some(pres) = active.as_mut()
            && pres.presentation_id == presentation_id
        {
            pres.ambient_bed = bed
                .map(|b| b.trim().to_string())
                .filter(|b| !b.is_empty());
            return true;
        }
        false
    }

    /// Stop active Sound Pack audio (e.g., on voice barge-in) while keeping the full-bleed
    /// visual presentation on screen until superseded by another animal or explicitly closed.
    pub fn stop_audio(&self) -> bool {
        self.stop_audio_matching_presentation(None)
    }

    /// Stop audio only for the named presentation while leaving its visual presentation active.
    pub fn stop_audio_for_presentation(&self, presentation_id: u64) -> bool {
        self.stop_audio_matching_presentation(Some(presentation_id))
    }

    fn stop_audio_matching_presentation(&self, presentation_id: Option<u64>) -> bool {
        let mut active = self.active.lock().unwrap();
        if let Some(pres) = active.as_mut()
            && presentation_id.is_none_or(|id| pres.presentation_id == id)
        {
            let was_playing = pres.playing && !pres.audio_stopped;
            pres.audio_stopped = true;
            return was_playing;
        }
        false
    }

    /// Stop playback and immediately drop active decoded visual/PCM buffers from RAM.
    pub fn stop(&self) -> bool {
        self.stop_matching_presentation(None)
    }

    /// Cancel only the named playback, leaving a newer selection untouched.
    pub fn stop_presentation(&self, presentation_id: u64) -> bool {
        self.stop_matching_presentation(Some(presentation_id))
    }

    fn stop_matching_presentation(&self, presentation_id: Option<u64>) -> bool {
        let mut decoded_ram = self.decoded_ram.lock().unwrap();
        let mut active = self.active.lock().unwrap();
        if let Some(pres) = active.as_mut()
            && presentation_id.is_none_or(|id| pres.presentation_id == id)
        {
            let was_playing = pres.playing;
            pres.playing = false;
            pres.audio_stopped = true;
            pres.active_decoded_bytes = 0;
            pres.previous_dropped = decoded_ram.clear();
            return was_playing;
        }
        if presentation_id.is_none() {
            decoded_ram.clear();
        }
        false
    }

    /// Close the active Sound overlay cleanly, dropping decoded RAM buffers and returning
    /// `(was_playing, parent_surface)` so the caller returns to `"sounds"` when opened from
    /// the Sounds Grid Library (never kicking out to Clock).
    pub fn close(&self) -> (bool, String) {
        let _ = self.decoded_ram.lock().unwrap().clear();
        let mut active = self.active.lock().unwrap();
        match active.take() {
            Some(pres) => (pres.playing, pres.parent_surface),
            None => (false, "sounds".to_string()),
        }
    }

    pub fn active(&self) -> Option<ActiveSoundPresentation> {
        self.active.lock().unwrap().clone()
    }
}

/// Strictly increasing presentation id: the caller's fresh id, never `<= previous`.
fn next_presentation_id(previous: u64, requested: u64) -> u64 {
    requested.max(previous.saturating_add(1))
}

pub fn normalize_subject(s: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in s.trim().to_lowercase().chars() {
        if ch.is_alphanumeric() {
            out.push(ch);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

/// Optional Home Integration entity model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HomeEntity {
    pub entity_id: String,
    pub domain: String,
    pub friendly_name: String,
    pub device_class: String,
    pub state: String,
    pub attributes: Value,
}

/// Trait abstracting Home Assistant (mock/read-only adapter in tests; never mutates real HA).
pub trait HomeAdapter: Send + Sync {
    fn list_entities(&self) -> Vec<HomeEntity>;
    fn get_entity(&self, entity_id: &str) -> Option<HomeEntity>;
    fn try_list_entities(&self) -> Result<Vec<HomeEntity>, String> {
        Ok(self.list_entities())
    }
    fn try_get_entity(&self, entity_id: &str) -> Result<Option<HomeEntity>, String> {
        Ok(self.get_entity(entity_id))
    }
    /// Optional background area/room enrichment hook (fills `attributes["area_name"]` in place).
    /// Implementations should cache room mappings and degrade gracefully when unavailable.
    fn enrich_areas_in_place(&self, _entities: &mut [HomeEntity]) {}
    fn set_entity(&self, entity_id: &str, action: &str, params: &Value) -> Result<HomeEntity, String>;
    fn activate_scene(&self, scene_id: &str) -> Result<HomeEntity, String>;
}

/// Safe in-memory mock Home Assistant adapter using RFC 5737 / `.example` placeholders.
pub struct MockHomeAdapter {
    pub base_url: String,
    entities: Mutex<BTreeMap<String, HomeEntity>>,
}

impl MockHomeAdapter {
    pub fn sample_household() -> Self {
        let mut map = BTreeMap::new();
        for (entity_id, name, device_class, state) in [
            ("light.kitchen", "Kitchen Light", "", "on"),
            ("light.living_room", "Living Room Light", "", "off"),
            ("cover.living_room_shutter", "Living Room Shutter", "shutter", "open"),
            ("cover.garage", "Garage Door", "garage", "closed"),
            ("lock.front_door", "Front Door Lock", "", "locked"),
            ("alarm_control_panel.home", "Home Alarm", "", "armed_home"),
            ("valve.garden_water", "Garden Water Valve", "water", "closed"),
            ("scene.movie_night", "Movie Night", "", "ready"),
        ] {
            let domain = entity_id.split('.').next().unwrap_or("").to_string();
            map.insert(
                entity_id.to_string(),
                HomeEntity {
                    entity_id: entity_id.to_string(),
                    domain,
                    friendly_name: name.to_string(),
                    device_class: device_class.to_string(),
                    state: state.to_string(),
                    attributes: json!({ "source": "mock_ha" }),
                },
            );
        }
        Self {
            base_url: "http://ha.example:8123".to_string(),
            entities: Mutex::new(map),
        }
    }

    /// Construct a mock adapter pre-populated with custom entities (useful for unit tests).
    pub fn with_entities(entities: impl IntoIterator<Item = HomeEntity>) -> Self {
        let mut map = BTreeMap::new();
        for ent in entities {
            map.insert(ent.entity_id.clone(), ent);
        }
        Self {
            base_url: "http://ha.example:8123".to_string(),
            entities: Mutex::new(map),
        }
    }

    /// Insert or replace one mock entity in place.
    pub fn upsert_entity(&self, entity: HomeEntity) {
        self.entities
            .lock()
            .unwrap()
            .insert(entity.entity_id.clone(), entity);
    }
}

fn mock_clamped_u64(val: &Value, min: u64, max: u64) -> Option<u64> {
    if let Some(u) = val.as_u64() {
        Some(u.clamp(min, max))
    } else if let Some(i) = val.as_i64() {
        if i <= 0 {
            Some(min)
        } else {
            Some((i as u64).clamp(min, max))
        }
    } else if let Some(f) = val.as_f64().filter(|f| f.is_finite()) {
        Some(f.round().clamp(min as f64, max as f64) as u64)
    } else {
        None
    }
}

fn mock_non_empty_str(params: &Value, key: &str) -> Option<String> {
    let s = params.get(key).and_then(Value::as_str)?.trim();
    if s.is_empty() {
        None
    } else {
        Some(s.chars().take(32).collect())
    }
}

impl HomeAdapter for MockHomeAdapter {
    fn list_entities(&self) -> Vec<HomeEntity> {
        self.entities.lock().unwrap().values().cloned().collect()
    }

    fn get_entity(&self, entity_id: &str) -> Option<HomeEntity> {
        self.entities.lock().unwrap().get(entity_id).cloned()
    }

    fn set_entity(
        &self,
        entity_id: &str,
        action: &str,
        params: &Value,
    ) -> Result<HomeEntity, String> {
        let mut map = self.entities.lock().unwrap();
        let Some(entity) = map.get_mut(entity_id) else {
            return Err(format!("entity '{entity_id}' not found"));
        };
        let norm = action.trim().to_ascii_lowercase();
        if !entity.attributes.is_object() {
            entity.attributes = json!({});
        }

        match entity.domain.as_str() {
            "climate" => match norm.as_str() {
                "set_hvac_mode" => {
                    let mode = mock_non_empty_str(params, "hvac_mode")
                        .ok_or_else(|| "set_hvac_mode requires non-empty hvac_mode".to_string())?;
                    entity.state = mode.clone();
                    entity.attributes["hvac_action"] = json!(if mode == "off" { "off" } else { "idle" });
                }
                "set_temperature" => {
                    let raw = params
                        .get("temperature")
                        .and_then(Value::as_f64)
                        .filter(|t| t.is_finite())
                        .ok_or_else(|| "set_temperature requires finite temperature".to_string())?;
                    let rounded = (raw.clamp(5.0, 40.0) * 2.0).round() / 2.0;
                    entity.attributes["temperature"] = json!(rounded);
                    if let Some(mode) = mock_non_empty_str(params, "hvac_mode") {
                        entity.state = mode;
                    }
                }
                "set_fan_mode" => {
                    let mode = mock_non_empty_str(params, "fan_mode")
                        .ok_or_else(|| "set_fan_mode requires non-empty fan_mode".to_string())?;
                    entity.attributes["fan_mode"] = json!(mode);
                }
                "set_swing_mode" => {
                    let mode = mock_non_empty_str(params, "swing_mode")
                        .ok_or_else(|| "set_swing_mode requires non-empty swing_mode".to_string())?;
                    entity.attributes["swing_mode"] = json!(mode);
                }
                "off" | "turn_off" => {
                    entity.state = "off".to_string();
                    entity.attributes["hvac_action"] = json!("off");
                }
                "on" | "turn_on" => {
                    let next_mode = mock_non_empty_str(params, "hvac_mode").unwrap_or_else(|| {
                        if entity.state != "off" {
                            entity.state.clone()
                        } else {
                            entity
                                .attributes
                                .get("hvac_modes")
                                .and_then(Value::as_array)
                                .and_then(|arr| {
                                    arr.iter()
                                        .filter_map(Value::as_str)
                                        .find(|m| *m != "off")
                                        .map(String::from)
                                })
                                .unwrap_or_else(|| "auto".to_string())
                        }
                    });
                    entity.state = next_mode;
                    entity.attributes["hvac_action"] = json!("idle");
                }
                "toggle" => {
                    if entity.state == "off" {
                        let next_mode = entity
                            .attributes
                            .get("hvac_modes")
                            .and_then(Value::as_array)
                            .and_then(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .find(|m| *m != "off")
                                    .map(String::from)
                            })
                            .unwrap_or_else(|| "auto".to_string());
                        entity.state = next_mode;
                        entity.attributes["hvac_action"] = json!("idle");
                    } else {
                        entity.state = "off".to_string();
                        entity.attributes["hvac_action"] = json!("off");
                    }
                }
                other => {
                    entity.state = other.to_string();
                }
            },
            "light" => {
                let new_state = match norm.as_str() {
                    "on" | "turn_on" => "on",
                    "off" | "turn_off" => "off",
                    "toggle" => {
                        if entity.state == "on" {
                            "off"
                        } else {
                            "on"
                        }
                    }
                    other => other,
                };
                entity.state = new_state.to_string();
                if let Some(brightness) = params
                    .get("brightness_pct")
                    .and_then(|v| mock_clamped_u64(v, 0, 100))
                {
                    entity.attributes["brightness_pct"] = json!(brightness);
                }
                if let Some(kelvin) = params
                    .get("color_temp_kelvin")
                    .and_then(|v| mock_clamped_u64(v, 1500, 10000))
                {
                    if let Some(obj) = entity.attributes.as_object_mut() {
                        obj.remove("rgb_color");
                    }
                    entity.attributes["color_temp_kelvin"] = json!(kelvin);
                } else if let Some(arr) = params.get("rgb_color").and_then(Value::as_array) {
                    if arr.len() == 3 {
                        let rgb: Option<Vec<u64>> =
                            arr.iter().map(|v| mock_clamped_u64(v, 0, 255)).collect();
                        if let Some(rgb) = rgb {
                            if let Some(obj) = entity.attributes.as_object_mut() {
                                obj.remove("color_temp_kelvin");
                            }
                            entity.attributes["rgb_color"] = json!(rgb);
                        }
                    }
                }
            }
            "fan" => match norm.as_str() {
                "set_fan_mode" => {
                    let mode = mock_non_empty_str(params, "fan_mode")
                        .ok_or_else(|| "set_fan_mode requires non-empty fan_mode".to_string())?;
                    entity.attributes["preset_mode"] = json!(mode);
                }
                "set_percentage" => {
                    let pct = params
                        .get("percentage")
                        .and_then(|v| mock_clamped_u64(v, 0, 100))
                        .ok_or_else(|| "set_percentage requires percentage".to_string())?;
                    entity.attributes["percentage"] = json!(pct);
                    entity.state = if pct == 0 { "off" } else { "on" }.to_string();
                }
                "off" | "turn_off" => {
                    entity.state = "off".to_string();
                    entity.attributes["percentage"] = json!(0);
                }
                "on" | "turn_on" => {
                    entity.state = "on".to_string();
                    if let Some(pct) = params
                        .get("percentage")
                        .and_then(|v| mock_clamped_u64(v, 0, 100))
                    {
                        entity.attributes["percentage"] = json!(pct);
                        if pct == 0 {
                            entity.state = "off".to_string();
                        }
                    } else if entity
                        .attributes
                        .get("percentage")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        == 0
                    {
                        entity.attributes["percentage"] = json!(50);
                    }
                }
                "toggle" => {
                    if entity.state == "on" {
                        entity.state = "off".to_string();
                    } else {
                        entity.state = "on".to_string();
                        if entity
                            .attributes
                            .get("percentage")
                            .and_then(Value::as_u64)
                            .unwrap_or(0)
                            == 0
                        {
                            entity.attributes["percentage"] = json!(50);
                        }
                    }
                }
                other => {
                    entity.state = other.to_string();
                }
            },
            "cover" => match norm.as_str() {
                "set_position" | "set_cover_position" => {
                    let pos = params
                        .get("position")
                        .and_then(|v| mock_clamped_u64(v, 0, 100))
                        .ok_or_else(|| "set_position requires position".to_string())?;
                    entity.attributes["current_position"] = json!(pos);
                    entity.state = if pos == 0 { "closed" } else { "open" }.to_string();
                }
                "open" | "open_cover" | "on" => {
                    entity.state = "open".to_string();
                    entity.attributes["current_position"] = json!(100);
                }
                "close" | "close_cover" | "off" => {
                    entity.state = "closed".to_string();
                    entity.attributes["current_position"] = json!(0);
                }
                "stop" | "stop_cover" => {
                    if entity.state != "open" && entity.state != "closed" {
                        let pos = entity
                            .attributes
                            .get("current_position")
                            .and_then(Value::as_u64)
                            .unwrap_or(50);
                        entity.state = if pos == 0 { "closed" } else { "open" }.to_string();
                    }
                }
                "toggle" => {
                    if entity.state == "closed" {
                        entity.state = "open".to_string();
                        entity.attributes["current_position"] = json!(100);
                    } else {
                        entity.state = "closed".to_string();
                        entity.attributes["current_position"] = json!(0);
                    }
                }
                other => {
                    entity.state = other.to_string();
                }
            },
            _ => {
                let new_state = match norm.as_str() {
                    "on" | "turn_on" => "on",
                    "off" | "turn_off" => "off",
                    "toggle" => {
                        if entity.state == "on" {
                            "off"
                        } else {
                            "on"
                        }
                    }
                    "open" | "open_cover" | "open_valve" => "open",
                    "close" | "close_cover" | "close_valve" => "closed",
                    other => other,
                };
                entity.state = new_state.to_string();
                if let Some(brightness) = params
                    .get("brightness_pct")
                    .and_then(|v| mock_clamped_u64(v, 0, 100))
                {
                    entity.attributes["brightness_pct"] = json!(brightness);
                }
            }
        }
        Ok(entity.clone())
    }

    fn activate_scene(&self, scene_id: &str) -> Result<HomeEntity, String> {
        let mut map = self.entities.lock().unwrap();
        let Some(entity) = map.get_mut(scene_id) else {
            return Err(format!("scene '{scene_id}' not found"));
        };
        entity.state = "active".to_string();
        Ok(entity.clone())
    }
}

/// Available v0 Apps list — hides `home` when Home Integration is not configured.
pub fn available_apps(home_configured: bool) -> Vec<&'static str> {
    let mut apps = vec!["clock", "sounds"];
    if home_configured {
        apps.push("home");
    }
    apps.extend([
        "youtube",
        "airplay",
        "photos",
        "weather",
        "play",
        "settings",
        "timers",
        "apps",
    ]);
    apps
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn legacy_character_routes_reopen_and_undo_to_clock() {
        let dir = tempdir().unwrap();
        let legacy = DeviceSettings {
            active_app: "characters".into(),
            character_visible: true,
            volume: 42,
            ..Default::default()
        };
        let previous = DeviceSettings {
            active_app: "character-library".into(),
            volume: 24,
            ..legacy.clone()
        };
        std::fs::write(
            dir.path().join("settings.json"),
            json!({"current": legacy, "undo_stack": [previous]}).to_string(),
        )
        .unwrap();
        let store = SettingsStore::open(dir.path()).unwrap();
        assert_eq!(store.get().active_app, "clock");
        assert_eq!(store.get().volume, 42);
        assert!(store.get().character_visible);
        assert!(store.set_active_app("library").is_err());
        let previous = store.undo().unwrap();
        assert_eq!(previous.active_app, "clock");
        assert_eq!(previous.volume, 24);
    }

    #[test]
    fn legacy_focus_migrates_current_and_undo_and_mirrors_night() {
        let dir = tempdir().unwrap();
        let mut old = serde_json::to_value(DeviceSettings::default()).unwrap();
        old.as_object_mut().unwrap().remove("focus_mode");
        old["night_mode"] = json!(true);
        std::fs::write(
            dir.path().join("settings.json"),
            serde_json::to_vec(&json!({"current": old, "undo_stack": [old]})).unwrap(),
        ).unwrap();

        let store = SettingsStore::open(dir.path()).unwrap();
        assert_eq!(store.get().focus_mode, FocusMode::Sleep);
        assert_eq!(store.undo().unwrap().focus_mode, FocusMode::Sleep);
        let patch = |focus_mode, night_mode| {
            let updated = store.patch(SettingsPatch { focus_mode, night_mode, ..Default::default() }).unwrap();
            assert_eq!(updated.night_mode, updated.focus_mode.is_sleep());
            updated.focus_mode
        };
        assert_eq!(patch(None, Some(false)), FocusMode::Off);
        assert_eq!(patch(Some(FocusMode::DoNotDisturb), Some(true)), FocusMode::DoNotDisturb);
        assert_eq!(patch(None, Some(false)), FocusMode::DoNotDisturb);
        assert_eq!(patch(None, Some(true)), FocusMode::Sleep);
        assert_eq!(SettingsStore::open(dir.path()).unwrap().get().focus_mode, FocusMode::Sleep);
    }

    #[test]
    fn failed_focus_write_leaves_current_and_undo_intact() {
        let dir = tempdir().unwrap();
        let store = SettingsStore::open(dir.path()).unwrap();
        std::fs::create_dir(dir.path().join("settings.json.bak")).unwrap();

        assert!(store.patch(SettingsPatch {
            focus_mode: Some(FocusMode::Sleep),
            ..Default::default()
        }).is_err());
        assert_eq!(store.get(), DeviceSettings::default());
        assert_eq!(store.undo_depth(), 0);
    }

    #[test]
    fn character_height_overrides_merge_persist_and_reset() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(dir.path()).unwrap();
        for (id, cm) in [("atlas", 180), ("nova", 155)] {
            store.patch(SettingsPatch {
                character_heights_cm: Some(BTreeMap::from([(id.into(), Some(cm))])),
                ..Default::default()
            }).unwrap();
        }
        let reopened = SettingsStore::open(dir.path()).unwrap();
        assert_eq!(reopened.get().character_heights_cm["atlas"], 180);
        assert_eq!(reopened.get().character_heights_cm["nova"], 155);
        assert!(reopened.patch(SettingsPatch {
            character_heights_cm: Some(BTreeMap::from([("nova".into(), Some(0))])),
            ..Default::default()
        }).is_err());
        reopened.patch(SettingsPatch {
            character_heights_cm: Some(BTreeMap::from([("nova".into(), None)])),
            ..Default::default()
        }).unwrap();
        assert!(!reopened.get().character_heights_cm.contains_key("nova"));
    }

    #[test]
    fn character_order_defaults_empty_and_persists_with_move_and_undo() {
        let dir = tempfile::tempdir().unwrap();
        let mut old = serde_json::to_value(DeviceSettings::default()).unwrap();
        old.as_object_mut().unwrap().remove("character_order");
        assert!(
            serde_json::from_value::<DeviceSettings>(old)
                .unwrap()
                .character_order
                .is_empty()
        );
        let store = SettingsStore::open(dir.path()).unwrap();
        store
            .patch(SettingsPatch {
                character_order: Some([" atlas ", "", "nova", "atlas"].map(String::from).to_vec()),
                ..Default::default()
            })
            .unwrap();
        let store = SettingsStore::open(dir.path()).unwrap();
        assert_eq!(store.get().character_order, ["atlas", "nova"]);
        for (delta, expected) in [
            (-1, ["nova", "atlas"]),
            (-1, ["nova", "atlas"]),
            (1, ["atlas", "nova"]),
            (1, ["atlas", "nova"]),
            (-1, ["nova", "atlas"]),
        ] {
            store
                .patch(SettingsPatch {
                    character_order_move: Some(("nova".into(), delta)),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(store.get().character_order, expected);
        }
        assert_eq!(store.undo().unwrap().character_order, ["atlas", "nova"]);
    }

    #[test]
    fn presence_settings_default_for_old_state_and_persist_selection() {
        let dir = tempfile::tempdir().unwrap();
        let mut old = serde_json::to_value(DeviceSettings::default()).unwrap();
        let old_settings = old.as_object_mut().unwrap();
        old_settings.remove("presence_auto_sync");
        old_settings.remove("custom_family_group");
        std::fs::write(
            dir.path().join("settings.json"),
            serde_json::to_vec(&serde_json::json!({"current": old, "undo_stack": []})).unwrap(),
        )
        .unwrap();

        let store = SettingsStore::open(dir.path()).unwrap();
        assert!(store.get().presence_auto_sync);
        assert!(store.get().custom_family_group.is_empty());
        store.patch(SettingsPatch {
            presence_auto_sync: Some(false),
            family_group_member: Some(("alex".into(), true)),
            ..Default::default()
        }).unwrap();
        store.patch(SettingsPatch {
            family_group_member: Some(("kid".into(), true)),
            ..Default::default()
        }).unwrap();
        drop(store);

        let store = SettingsStore::open(dir.path()).unwrap();
        assert!(!store.get().presence_auto_sync);
        assert_eq!(store.get().custom_family_group, ["alex", "kid"]);
        store.patch(SettingsPatch {
            family_group_member: Some(("alex".into(), false)),
            ..Default::default()
        }).unwrap();
        assert_eq!(store.get().custom_family_group, ["kid"]);
        assert_eq!(store.undo().unwrap().custom_family_group, ["alex", "kid"]);
    }

    #[test]
    fn manual_multi_select_seeds_active_character_and_toggles_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(dir.path()).unwrap();
        store
            .patch(SettingsPatch {
                active_character_id: Some("atlas".into()),
                character_visible: Some(true),
                presence_auto_sync: Some(false),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(store.get().custom_family_group, ["atlas"]);

        // Adding a 2nd character forms a 2-member Family Gathering immediately.
        store
            .patch(SettingsPatch {
                family_group_member: Some(("pip".into(), true)),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(store.get().custom_family_group, ["atlas", "pip"]);
        assert!(store.get().character_visible);

        // Removing the 1st leaves 1 member and updates active_character_id.
        store
            .patch(SettingsPatch {
                family_group_member: Some(("atlas".into(), false)),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(store.get().custom_family_group, ["pip"]);
        assert_eq!(store.get().active_character_id, "pip");
        assert!(store.get().character_visible);

        // Removing the last member hides the stage cleanly.
        store
            .patch(SettingsPatch {
                family_group_member: Some(("pip".into(), false)),
                ..Default::default()
            })
            .unwrap();
        assert!(store.get().custom_family_group.is_empty());
        assert!(!store.get().character_visible);

        // Wake word setting persists and clears cleanly.
        store
            .patch(SettingsPatch {
                wake_word: Some("hey_quack".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(store.get().wake_word.as_deref(), Some("hey_quack"));
        store
            .patch(SettingsPatch {
                wake_word: Some(String::new()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(store.get().wake_word, None);
    }

    #[test]
    fn settings_revision_conflict_and_persistent_undo() {
        let dir = tempdir().unwrap();
        let store = SettingsStore::open(dir.path()).unwrap();
        assert_eq!(store.get().revision, 1);

        let updated = store
            .patch(SettingsPatch {
                expected_revision: Some(1),
                volume: Some(42),
                clock_face: Some(ClockFace::Night),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(updated.revision, 2);
        assert_eq!(updated.volume, 42);
        assert_eq!(updated.clock_face, ClockFace::Night);

        // Stale revision rejected.
        let err = store
            .patch(SettingsPatch {
                expected_revision: Some(1),
                volume: Some(90),
                ..Default::default()
            })
            .unwrap_err();
        assert!(err.contains("revision mismatch"));

        // Re-open from disk and verify undo survives restart.
        let reopened = SettingsStore::open(dir.path()).unwrap();
        let undone = reopened.undo().unwrap();
        assert_eq!(undone.volume, 65);
        assert_eq!(undone.clock_face, ClockFace::MintLight);
        assert_eq!(undone.revision, 3);
    }

    #[test]
    fn accent_preset_default_compat_patch_and_undo() {
        assert_eq!(AccentPreset::default(), AccentPreset::Citrus);
        assert_eq!(AccentPreset::parse("  CITRUS "), Some(AccentPreset::Citrus));
        assert_eq!(AccentPreset::parse("alabaster"), Some(AccentPreset::Alabaster));
        assert_eq!(AccentPreset::parse("Lagoon"), Some(AccentPreset::Lagoon));
        assert_eq!(AccentPreset::parse("ivory"), Some(AccentPreset::Ivory));
        assert_eq!(AccentPreset::parse("  SAGE "), Some(AccentPreset::Sage));
        assert_eq!(AccentPreset::parse("glacier"), Some(AccentPreset::Glacier));
        assert_eq!(AccentPreset::parse("amber"), Some(AccentPreset::Amber));
        assert_eq!(AccentPreset::parse("terracotta"), Some(AccentPreset::Terracotta));
        assert_eq!(AccentPreset::parse("neon"), None);
        assert_eq!(AccentPreset::Citrus.as_str(), "citrus");
        assert_eq!(AccentPreset::Alabaster.as_str(), "alabaster");
        assert_eq!(AccentPreset::Lagoon.as_str(), "lagoon");
        assert_eq!(AccentPreset::Terracotta.as_str(), "terracotta");

        // Canonical Quack OS v3 palette resolution preserves dark-on-dark for legacy presets.
        assert_eq!(AccentPreset::Citrus.palette_id(), "citrus");
        assert_eq!(AccentPreset::Alabaster.palette_id(), "alabaster");
        assert_eq!(AccentPreset::Lagoon.palette_id(), "lagoon");
        assert_eq!(AccentPreset::Ivory.palette_id(), "citrus");
        assert_eq!(AccentPreset::Amber.palette_id(), "citrus");
        assert_eq!(AccentPreset::Terracotta.palette_id(), "citrus");
        assert_eq!(AccentPreset::Sage.palette_id(), "lagoon");
        assert_eq!(AccentPreset::Glacier.palette_id(), "lagoon");

        // Existing persisted JSON without an `accent` field defaults to Citrus.
        let mut raw = serde_json::to_value(DeviceSettings::default()).unwrap();
        raw.as_object_mut().unwrap().remove("accent");
        let compat: DeviceSettings = serde_json::from_value(raw).unwrap();
        assert_eq!(compat.accent, AccentPreset::Citrus);

        // Legacy persisted JSON values still deserialize cleanly without error.
        for (raw_name, expected) in [
            ("ivory", AccentPreset::Ivory),
            ("sage", AccentPreset::Sage),
            ("glacier", AccentPreset::Glacier),
            ("amber", AccentPreset::Amber),
            ("terracotta", AccentPreset::Terracotta),
        ] {
            let mut val = serde_json::to_value(DeviceSettings::default()).unwrap();
            val["accent"] = serde_json::json!(raw_name);
            let loaded: DeviceSettings = serde_json::from_value(val).unwrap();
            assert_eq!(loaded.accent, expected);
        }

        let dir = tempdir().unwrap();
        let store = SettingsStore::open(dir.path()).unwrap();
        assert_eq!(store.get().accent, AccentPreset::Citrus);

        let updated = store
            .patch(SettingsPatch {
                accent: Some(AccentPreset::Alabaster),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(updated.accent, AccentPreset::Alabaster);

        let reopened = SettingsStore::open(dir.path()).unwrap();
        assert_eq!(reopened.get().accent, AccentPreset::Alabaster);
        let undone = reopened.undo().unwrap();
        assert_eq!(undone.accent, AccentPreset::Citrus);
    }

    #[test]
    fn sounds_play_replay_and_different_always_advance_presentation_id() {
        let sounds = SoundsCatalog::with_default_packs();
        assert!(sounds.replay(1).is_err(), "replay without active presentation");
        assert!(sounds.different(1).is_err(), "different without active presentation");

        // play: takes the caller's presentation id.
        let p1 = sounds.play(1, "duck", None).unwrap();
        assert_eq!(p1.presentation_id, 1);
        assert!(
            matches!(p1.take_id.as_str(), "duck-take-1" | "duck-mallard-call"),
            "unexpected duck take {}",
            p1.take_id
        );
        assert!(p1.playing);

        // replay: same take, new presentation id (driver re-triggers WAV playback).
        let p2 = sounds.replay(2).unwrap();
        assert_eq!(p2.presentation_id, 2);
        assert_eq!(p2.take_id, p1.take_id);
        assert!(p2.playing);

        // replay after stop: playing again with a fresh id.
        assert!(sounds.stop());
        let p3 = sounds.replay(3).unwrap();
        assert_eq!(p3.presentation_id, 3);
        assert!(p3.playing);

        // A stale/duplicate caller id still strictly advances.
        let p4 = sounds.replay(3).unwrap();
        assert_eq!(p4.presentation_id, 4);

        // different: alternate take + new presentation id.
        let (p5, needs_create) = sounds.different(5).unwrap();
        assert!(!needs_create);
        assert_eq!(p5.presentation_id, 5);
        assert_ne!(p5.take_id, p1.take_id);
        let (p6, _) = sounds.different(6).unwrap();
        assert_eq!(p6.presentation_id, 6);
        assert_eq!(p6.take_id, p1.take_id);

        // Single-take pack: needs_create, and must NOT advance presentation_id (never silently replay same clip).
        let p7 = sounds.play(7, "jet", None).unwrap();
        assert_eq!(p7.presentation_id, 7);
        let (p8, needs_create) = sounds.different(8).unwrap();
        assert!(needs_create);
        assert_eq!(p8.presentation_id, 7);
        assert_eq!(p8.take_id, "jet-take-1");
        assert!(p8.playing);
        assert_eq!(sounds.active().unwrap().presentation_id, 7);

        // stop_audio / stop_audio_for_presentation stop audio while keeping playing=true for visual hold.
        assert!(!sounds.stop_audio_for_presentation(999));
        assert!(sounds.stop_audio_for_presentation(7));
        assert!(!sounds.stop_audio(), "subsequent stop_audio reports already stopped");
        let held = sounds.active().unwrap();
        assert!(held.playing, "visual presentation must remain active after barge-in audio stop");
        assert!(held.audio_stopped);

        // replay and close reset/clear cleanly.
        let replayed = sounds.replay(9).unwrap();
        assert!(!replayed.audio_stopped);
        assert!(replayed.playing);
        assert!(sounds.close().0);
        assert!(sounds.active().is_none());
    }

    #[test]
    fn find_pack_exact_resolves_qualifier_canonical_and_hebrew_aliases() {
        let catalog = SoundsCatalog::empty();
        catalog.register_pack(SoundPackEntry {
            id: "chicken".into(),
            subject: "chicken".into(),
            title: "Chicken".into(),
            titles: BTreeMap::from([
                ("en".into(), "Chicken".into()),
                ("he".into(), "תרנגולת".into()),
            ]),
            qualifier: None,
            visual_path: "packs/chicken/cover.jpg".into(),
            images: vec![],
            takes: vec![SoundTake {
                id: "chicken-take-1".into(),
                path: "packs/chicken/take1.ogg".into(),
                labels: BTreeMap::new(),
                duration_ms: 1200,
                generated: false,
                provenance: None,
                image_id: None,
            }],
            generated: false,
            pinned: false,
            ..Default::default()
        });
        catalog.register_pack(SoundPackEntry {
            id: "rooster".into(),
            subject: "rooster".into(),
            title: "Rooster".into(),
            titles: BTreeMap::from([
                ("en".into(), "Rooster".into()),
                ("he".into(), "תרנגול".into()),
            ]),
            qualifier: None,
            visual_path: "packs/rooster/cover.jpg".into(),
            images: vec![],
            takes: vec![
                SoundTake {
                    id: "rooster-take-1".into(),
                    path: "packs/rooster/take1.ogg".into(),
                    labels: BTreeMap::new(),
                    duration_ms: 1200,
                    generated: false,
                    provenance: None,
                    image_id: None,
                },
                SoundTake {
                    id: "rooster-take-2".into(),
                    path: "packs/rooster/take2.ogg".into(),
                    labels: BTreeMap::new(),
                    duration_ms: 1400,
                    generated: false,
                    provenance: None,
                    image_id: None,
                },
            ],
            generated: false,
            pinned: false,
            ..Default::default()
        });

        // Qualifier matches canonical pack: ("chicken", Some("rooster")) -> rooster!
        let hit = catalog
            .find_pack_exact("chicken", Some("rooster"))
            .expect("should resolve qualifier 'rooster' to canonical rooster pack");
        assert_eq!(hit.id, "rooster");

        // Hebrew title/alias lookup: "תרנגול" -> rooster, "תרנגולת" -> chicken.
        assert_eq!(catalog.find_pack_exact("תרנגול", None).unwrap().id, "rooster");
        assert_eq!(catalog.find_pack_exact("תרנגולת", None).unwrap().id, "chicken");

        // Unmatched qualifier falls back to exact subject match before cache miss.
        assert_eq!(
            catalog.find_pack_exact("chicken", Some("barnyard")).unwrap().id,
            "chicken"
        );
    }

    #[test]
    fn layout_validation_checks_overflow_rtl_night_and_controls() {
        let dir = tempdir().unwrap();
        let store = SettingsStore::open(dir.path()).unwrap();
        let bad = LayoutProposal {
            clock_face: ClockFace::MintLight,
            launcher: LauncherMode::Watch,
            character_visible: true,
            clock_scale: 1.45, // overflows when character_visible=true (max 1.35)
            night_mode: Some(true),
            focus_mode: None,
            rtl_ready: false,
            include_stop_control: false,
            include_talk_control: true,
        };
        let res = store.preview_layout(bad);
        assert!(!res.valid);
        assert_eq!(res.errors.len(), 4);

        let good = LayoutProposal {
            clock_face: ClockFace::Flip,
            launcher: LauncherMode::Watch,
            character_visible: true,
            clock_scale: 1.2,
            night_mode: Some(false),
            focus_mode: None,
            rtl_ready: true,
            include_stop_control: true,
            include_talk_control: true,
        };
        let res = store.preview_layout(good);
        assert!(res.valid);
        assert_eq!(res.stage_background, "#03050d");
        let pid = res.preview_id.unwrap();
        let (applied, _) = store.apply_layout(Some(&pid), None, Some(1)).unwrap();
        assert_eq!(applied.launcher, LauncherMode::Watch);
        assert!(applied.character_visible);
    }

    #[test]
    fn audio_source_never_rediscovers_rejected_takes() {
        let root = tempdir().unwrap();
        let dir = root.path();
        for path in ["visual.jpg", "audio.wav", "other.wav"] {
            std::fs::write(dir.join(path), b"fixture").unwrap();
        }
        let bad =
            "openverse:https://upload.wikimedia.org/wikipedia/commons/d/db/Nl-grijze_marmot.ogg";
        let manifest = format!(
            r#"
id = "marmot"
[[images]]
path = "visual.jpg"
[[takes]]
path = "audio.wav"
source = "openverse"
source_url = "{bad}"
"#
        );
        let load = || SoundPackEntry::from_pack_dir(dir);
        std::fs::write(dir.join("pack.toml"), &manifest).unwrap();
        assert!(load().is_err());
        let mixed = format!(
            "{manifest}[[takes]]\npath = \"./audio.wav\"\n[[takes]]\npath = \"other.wav\"\n"
        );
        std::fs::write(dir.join("pack.toml"), mixed).unwrap();
        let pack = load().unwrap();
        assert_eq!(pack.takes.len(), 1);
        assert!(pack.takes[0].path.ends_with("other.wav"));
        std::fs::remove_file(dir.join("other.wav")).unwrap();
        assert!(load().is_err());
        std::fs::remove_file(dir.join("pack.toml")).unwrap();
        let old = serde_json::json!({"id":"marmot","visual_file":"visual.jpg","audio_file":"audio.wav","provenance_audio":bad});
        std::fs::write(dir.join("manifest.json"), old.to_string()).unwrap();
        assert!(load().is_err());
    }

    #[test]
    fn sound_pack_v2_titles_strict_disk_multi_photo_take_and_close() {
        let dir = tempdir().unwrap();
        let pack_dir = dir.path().join("duck");
        std::fs::create_dir_all(&pack_dir).unwrap();
        std::fs::write(pack_dir.join("visual.jpg"), b"img-1-bytes").unwrap();
        std::fs::write(pack_dir.join("visual-2.jpg"), b"img-2-bytes").unwrap();
        std::fs::write(pack_dir.join("take-1.wav"), b"wav-1-bytes").unwrap();
        std::fs::write(pack_dir.join("take-2.wav"), b"wav-2-bytes").unwrap();
        std::fs::write(
            pack_dir.join("pack.toml"),
            r#"
schema_version = 2
id = "duck"
subject = "duck"
title = "Duck"
pinned = true

[titles]
en = "Duck"
he = "ברווז"
ru = "Утка"

[[images]]
id = "duck-img-1"
path = "visual.jpg"

[[images]]
id = "duck-img-2"
path = "visual-2.jpg"

[[takes]]
id = "duck-take-1"
path = "take-1.wav"
image_id = "duck-img-1"

[[takes]]
id = "duck-take-2"
path = "take-2.wav"
image_id = "duck-img-2"
"#,
        )
        .unwrap();

        let entry = SoundPackEntry::from_pack_dir(&pack_dir).unwrap();
        assert_eq!(entry.title_for_lang("en"), "Duck");
        assert_eq!(entry.title_for_lang("he"), "ברווז");
        assert_eq!(entry.title_for_lang("ru"), "Утка");
        assert_eq!(entry.subtitle_for_take(0, "en"), "");
        assert_eq!(entry.images.len(), 2);
        assert_eq!(entry.takes.len(), 2);

        let cat = SoundsCatalog::empty();
        cat.register_pack(entry.clone());
        let p1 = cat
            .play_pack_entry_with_options(1, entry, "he", "sounds", true)
            .unwrap();
        assert_eq!(p1.title, "ברווז");
        assert_eq!(p1.subtitle, "", "must NEVER expose raw take_id as subtitle");
        assert_eq!(p1.parent_surface, "sounds");
        assert!(p1.image_index < 2);

        let (p2, needs_create) = cat.different_with_options(2, false, "he").unwrap();
        assert!(!needs_create);
        assert_ne!(p2.take_id, p1.take_id);
        assert_ne!(p2.image_index, p1.image_index);
        assert_ne!(p2.visual_path, p1.visual_path);

        let (was_playing, parent) = cat.close();
        assert!(was_playing);
        assert_eq!(parent, "sounds");
        assert!(cat.active().is_none());
        assert_eq!(cat.active_decoded_bytes(), 0);

        // Missing media on disk MUST error under strict_disk (never fabricate phantom bytes!).
        let missing = SoundPackEntry {
            id: "ghost".into(),
            subject: "ghost".into(),
            title: "Ghost".into(),
            titles: BTreeMap::new(),
            qualifier: None,
            generated: false,
            pinned: false,
            visual_path: dir.path().join("ghost/visual.jpg").display().to_string(),
            images: vec![],
            takes: vec![],
            ..Default::default()
        };
        assert!(
            cat.play_pack_entry_with_options(3, missing, "en", "clock", true)
                .is_err()
        );
    }

    #[test]
    fn selected_character_in_custom_group_clears_disabled_and_heals_persisted_state() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(dir.path()).unwrap();
        // Simulate corrupted pre-fix persisted state where a selected group member is also disabled.
        let mut stale = store.get();
        stale.presence_auto_sync = false;
        stale.character_visible = true;
        stale.active_character_id = "kid".into();
        stale.custom_family_group = vec!["kid".into(), "adult-a".into(), "adult-b".into()];
        stale.disabled_characters = BTreeSet::from(["kid".into()]);
        std::fs::write(
            dir.path().join("settings.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "current": stale,
                "undo_stack": [],
            }))
            .unwrap(),
        )
        .unwrap();

        let reopened = SettingsStore::open(dir.path()).unwrap();
        let healed = reopened.get();
        assert!(!healed.disabled_characters.contains("kid"));
        assert_eq!(healed.custom_family_group, vec!["kid", "adult-a", "adult-b"]);

        // Disabling a character must also remove it from custom_family_group.
        let after_disable = reopened
            .patch(SettingsPatch {
                disabled_characters: Some(BTreeSet::from(["kid".into()])),
                ..Default::default()
            })
            .unwrap();
        assert!(after_disable.disabled_characters.contains("kid"));
        assert!(!after_disable.custom_family_group.contains(&"kid".to_string()));

        // Selecting that character again clears it from disabled_characters.
        let after_select = reopened
            .patch(SettingsPatch {
                active_character_id: Some("kid".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(!after_select.disabled_characters.contains("kid"));
        assert_eq!(after_select.custom_family_group, vec!["kid"]);
    }

    #[test]
    fn multilingual_subtitle_formats_secondary_spoken_languages() {
        let titles = BTreeMap::from([
            ("en".into(), "Duck".into()),
            ("he".into(), "ברווז".into()),
            ("ru".into(), "Утка".into()),
        ]);
        assert_eq!(
            multilingual_subtitle(
                &titles,
                "Duck",
                &["en".into(), "he".into(), "ru".into()],
                ""
            ),
            "ברווז · Утка"
        );
        assert_eq!(
            multilingual_subtitle(&titles, "Duck", &["en".into()], ""),
            ""
        );
        assert_eq!(
            multilingual_subtitle(
                &titles,
                "ברווז",
                &["he".into(), "en".into(), "ru".into()],
                ""
            ),
            "Duck · Утка"
        );
    }

    #[test]
    fn mock_home_adapter_mutates_climate_light_fan_and_cover_realistically() {
        let mock = MockHomeAdapter::sample_household();
        mock.upsert_entity(HomeEntity {
            entity_id: "climate.living_room".into(),
            domain: "climate".into(),
            friendly_name: "Living Room AC".into(),
            device_class: String::new(),
            state: "off".into(),
            attributes: json!({
                "temperature": 22.0,
                "hvac_modes": ["off", "cool", "heat"],
                "fan_mode": "auto",
                "swing_mode": "off"
            }),
        });
        mock.upsert_entity(HomeEntity {
            entity_id: "fan.bedroom".into(),
            domain: "fan".into(),
            friendly_name: "Bedroom Fan".into(),
            device_class: String::new(),
            state: "off".into(),
            attributes: json!({ "percentage": 0 }),
        });

        let c = mock.set_entity("climate.living_room", "toggle", &json!({})).unwrap();
        assert_eq!(c.state, "cool");
        let c = mock.set_entity("climate.living_room", "set_temperature", &json!({ "temperature": 24.3 })).unwrap();
        assert_eq!(c.attributes["temperature"], 24.5);
        let c = mock.set_entity("climate.living_room", "set_fan_mode", &json!({ "fan_mode": "medium" })).unwrap();
        assert_eq!(c.attributes["fan_mode"], "medium");
        let c = mock.set_entity("climate.living_room", "set_swing_mode", &json!({ "swing_mode": "both" })).unwrap();
        assert_eq!(c.attributes["swing_mode"], "both");
        let c = mock.set_entity("climate.living_room", "off", &json!({})).unwrap();
        assert_eq!(c.state, "off");

        let l = mock.set_entity("light.kitchen", "on", &json!({ "brightness_pct": 120, "color_temp_kelvin": 3000 })).unwrap();
        assert_eq!(l.attributes["brightness_pct"], 100);
        assert_eq!(l.attributes["color_temp_kelvin"], 3000);
        let l = mock.set_entity("light.kitchen", "on", &json!({ "rgb_color": [10, 20, 300] })).unwrap();
        assert_eq!(l.attributes["rgb_color"], json!([10, 20, 255]));
        assert!(l.attributes.get("color_temp_kelvin").is_none());

        let f = mock.set_entity("fan.bedroom", "set_percentage", &json!({ "percentage": 50 })).unwrap();
        assert_eq!(f.state, "on");
        assert_eq!(f.attributes["percentage"], 50);
        let f = mock.set_entity("fan.bedroom", "set_percentage", &json!({ "percentage": 0 })).unwrap();
        assert_eq!(f.state, "off");
        let f = mock.set_entity("fan.bedroom", "set_fan_mode", &json!({ "fan_mode": "nature" })).unwrap();
        assert_eq!(f.attributes["preset_mode"], "nature");

        let cov = mock.set_entity("cover.living_room_shutter", "set_position", &json!({ "position": 35 })).unwrap();
        assert_eq!(cov.state, "open");
        assert_eq!(cov.attributes["current_position"], 35);
        let cov = mock.set_entity("cover.living_room_shutter", "close", &json!({})).unwrap();
        assert_eq!(cov.state, "closed");
        assert_eq!(cov.attributes["current_position"], 0);
        let cov = mock.set_entity("cover.living_room_shutter", "stop", &json!({})).unwrap();
        assert_eq!(cov.state, "closed");
    }

    #[test]
    fn sound_pack_from_dir_rejects_traversal_absolute_and_escaping_symlink() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let outside_img = outside.join("secret.png");
        let outside_wav = outside.join("secret.wav");
        std::fs::write(&outside_img, b"secret-png").unwrap();
        std::fs::write(&outside_wav, b"secret-wav").unwrap();

        // 1. Relative parent traversal (`../secret.png`) in pack.toml
        let pack_rel = dir.path().join("pack-rel");
        std::fs::create_dir_all(&pack_rel).unwrap();
        std::fs::write(pack_rel.join("take.wav"), b"wav").unwrap();
        std::fs::write(
            pack_rel.join("pack.toml"),
            r#"
schema_version = 2
id = "pack-rel"
subject = "pack rel"
[[images]]
id = "img-1"
path = "../outside/secret.png"
[[takes]]
id = "take-1"
path = "take.wav"
"#,
        )
        .unwrap();
        assert!(SoundPackEntry::from_pack_dir(&pack_rel).is_err());

        // 2. Absolute path (`/etc/passwd`) in manifest.json
        let pack_abs = dir.path().join("pack-abs");
        std::fs::create_dir_all(&pack_abs).unwrap();
        std::fs::write(pack_abs.join("take.wav"), b"wav").unwrap();
        std::fs::write(
            pack_abs.join("manifest.json"),
            serde_json::json!({
                "id": "pack-abs",
                "subject": "pack abs",
                "visual_file": "/etc/passwd",
                "audio_file": "take.wav",
            })
            .to_string(),
        )
        .unwrap();
        assert!(SoundPackEntry::from_pack_dir(&pack_abs).is_err());

        // 3. Symlink inside pack_dir pointing outside pack_dir
        #[cfg(unix)]
        {
            let pack_sym = dir.path().join("pack-sym");
            std::fs::create_dir_all(&pack_sym).unwrap();
            std::fs::write(pack_sym.join("take.wav"), b"wav").unwrap();
            std::os::unix::fs::symlink(&outside_img, pack_sym.join("visual.png")).unwrap();
            std::fs::write(
                pack_sym.join("pack.toml"),
                r#"
schema_version = 2
id = "pack-sym"
subject = "pack sym"
[[images]]
id = "img-1"
path = "visual.png"
[[takes]]
id = "take-1"
path = "take.wav"
"#,
            )
            .unwrap();
            assert!(SoundPackEntry::from_pack_dir(&pack_sym).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn settings_json_persisted_with_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let store = SettingsStore::open(dir.path()).unwrap();
        store
            .patch(SettingsPatch {
                volume: Some(42),
                ..Default::default()
            })
            .unwrap();
        let mode = std::fs::metadata(dir.path().join("settings.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "settings.json must be mode 0600, got {mode:o}");
    }

    #[test]
    fn corrupt_primary_settings_recovers_from_bak() {
        let dir = tempdir().unwrap();
        let store = SettingsStore::open(dir.path()).unwrap();
        store
            .patch(SettingsPatch {
                volume: Some(33),
                ..Default::default()
            })
            .unwrap();
        store
            .patch(SettingsPatch {
                volume: Some(77),
                ..Default::default()
            })
            .unwrap();
        drop(store);

        // Corrupt primary settings.json; .bak still holds the prior good state (volume = 33).
        std::fs::write(dir.path().join("settings.json"), b"{corrupt-json").unwrap();
        let recovered = SettingsStore::open(dir.path()).unwrap();
        assert_eq!(recovered.get().volume, 33);
    }

    #[test]
    fn load_readonly_never_creates_or_rewrites_settings_files() {
        let dir = tempdir().unwrap();
        let missing_dir = dir.path().join("does-not-exist");
        let defaults = SettingsStore::load_readonly(&missing_dir);
        assert_eq!(defaults.volume, DeviceSettings::default().volume);
        assert!(
            !missing_dir.exists(),
            "load_readonly must not create missing state directories"
        );

        let store = SettingsStore::open(dir.path()).unwrap();
        store
            .patch(SettingsPatch {
                volume: Some(61),
                wake_sensitivity: Some("high".into()),
                ..Default::default()
            })
            .unwrap();
        drop(store);

        let settings_path = dir.path().join("settings.json");
        let before_bytes = std::fs::read(&settings_path).unwrap();
        let before_meta = std::fs::metadata(&settings_path).unwrap();
        let loaded = SettingsStore::load_readonly(dir.path());
        assert_eq!(loaded.volume, 61);
        assert_eq!(loaded.wake_sensitivity, "more");
        let after_bytes = std::fs::read(&settings_path).unwrap();
        let after_meta = std::fs::metadata(&settings_path).unwrap();
        assert_eq!(before_bytes, after_bytes);
        assert_eq!(before_meta.modified().unwrap(), after_meta.modified().unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                before_meta.ino(),
                after_meta.ino(),
                "load_readonly must not replace settings.json inode (prevents root check-config ownership clobber)"
            );
        }
    }

    #[test]
    fn home_overrides_defaults_empty_patches_and_rejects_unknown_keys() {
        let dir = tempdir().unwrap();
        let store = SettingsStore::open(dir.path()).unwrap();
        assert!(store.get().home_overrides.is_empty());

        let updated = store
            .patch(SettingsPatch {
                home_overrides: Some(
                    ["Palette", "screensaver", "voice_provider"]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                ),
                ..Default::default()
            })
            .unwrap();
        assert!(updated.home_overrides.contains("palette"));
        assert!(updated.home_overrides.contains("screensaver"));
        assert!(updated.home_overrides.contains("voice_provider"));
        assert!(!updated.home_overrides.contains("clock_face"));

        let err = store
            .patch(SettingsPatch {
                home_overrides: Some(["unknown_key".to_string()].into_iter().collect()),
                ..Default::default()
            })
            .unwrap_err();
        assert!(err.contains("home_overrides"));
    }

    #[test]
    fn auto_presence_settings_backwards_compat_patch_clamp_and_undo() {
        let dir = tempdir().unwrap();
        let mut legacy = serde_json::to_value(DeviceSettings::default()).unwrap();
        let legacy_obj = legacy.as_object_mut().unwrap();
        for key in [
            "presence_auto_wake",
            "presence_dark_sleep",
            "presence_wave_gestures",
            "presence_ultrasonic",
            "presence_ultrasonic_pet_pause",
            "presence_empty_sleep_secs",
        ] {
            legacy_obj.remove(key);
        }
        std::fs::write(
            dir.path().join("settings.json"),
            serde_json::to_vec(&serde_json::json!({ "current": legacy, "undo_stack": [] })).unwrap(),
        )
        .unwrap();

        let store = SettingsStore::open(dir.path()).unwrap();
        let defaults = store.get();
        assert!(defaults.presence_auto_wake);
        assert!(!defaults.presence_dark_sleep);
        assert!(defaults.presence_wave_gestures);
        assert!(!defaults.presence_ultrasonic);
        assert!(defaults.presence_ultrasonic_pet_pause);
        assert_eq!(defaults.presence_empty_sleep_secs, 300);

        // Patch all fields and clamp below minimum (< 30 -> 30).
        let updated = store
            .patch(SettingsPatch {
                presence_auto_wake: Some(false),
                presence_dark_sleep: Some(true),
                presence_wave_gestures: Some(false),
                presence_ultrasonic: Some(true),
                presence_ultrasonic_pet_pause: Some(false),
                presence_empty_sleep_secs: Some(5),
                ..Default::default()
            })
            .unwrap();
        assert!(!updated.presence_auto_wake);
        assert!(updated.presence_dark_sleep);
        assert!(!updated.presence_wave_gestures);
        assert!(updated.presence_ultrasonic);
        assert!(!updated.presence_ultrasonic_pet_pause);
        assert_eq!(updated.presence_empty_sleep_secs, 30);

        // Clamp above maximum (> 3600 -> 3600) and verify persistence across reopen.
        let clamped_high = store
            .patch(SettingsPatch {
                presence_empty_sleep_secs: Some(99_999),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(clamped_high.presence_empty_sleep_secs, 3600);
        drop(store);

        let reopened = SettingsStore::open(dir.path()).unwrap();
        assert_eq!(reopened.get().presence_empty_sleep_secs, 3600);
        assert!(reopened.get().presence_ultrasonic);

        // Undo twice restores original legacy defaults.
        let after_first_undo = reopened.undo().unwrap();
        assert_eq!(after_first_undo.presence_empty_sleep_secs, 30);
        let after_second_undo = reopened.undo().unwrap();
        assert!(after_second_undo.presence_auto_wake);
        assert!(!after_second_undo.presence_dark_sleep);
        assert!(after_second_undo.presence_wave_gestures);
        assert!(!after_second_undo.presence_ultrasonic);
        assert!(after_second_undo.presence_ultrasonic_pet_pause);
        assert_eq!(after_second_undo.presence_empty_sleep_secs, 300);
    }

    #[test]
    fn morning_weather_settings_backwards_compat_bounds_and_undo() {
        let dir = tempdir().unwrap();
        let mut legacy = serde_json::to_value(DeviceSettings::default()).unwrap();
        let legacy_obj = legacy.as_object_mut().unwrap();
        for key in [
            "morning_weather_enabled",
            "morning_weather_start_hour",
            "morning_weather_end_hour",
            "morning_weather_dwell_secs",
        ] {
            legacy_obj.remove(key);
        }
        std::fs::write(
            dir.path().join("settings.json"),
            serde_json::to_vec(&serde_json::json!({ "current": legacy, "undo_stack": [] })).unwrap(),
        )
        .unwrap();

        let store = SettingsStore::open(dir.path()).unwrap();
        let defaults = store.get();
        assert!(defaults.morning_weather_enabled);
        assert_eq!(defaults.morning_weather_start_hour, 5);
        assert_eq!(defaults.morning_weather_end_hour, 11);
        assert_eq!(defaults.morning_weather_dwell_secs, 25);

        assert!(store
            .patch(SettingsPatch {
                morning_weather_start_hour: Some(24),
                ..Default::default()
            })
            .is_err());
        assert!(store
            .patch(SettingsPatch {
                morning_weather_end_hour: Some(24),
                ..Default::default()
            })
            .is_err());
        assert!(store
            .patch(SettingsPatch {
                morning_weather_dwell_secs: Some(4),
                ..Default::default()
            })
            .is_err());
        assert!(store
            .patch(SettingsPatch {
                morning_weather_dwell_secs: Some(181),
                ..Default::default()
            })
            .is_err());

        let updated = store
            .patch(SettingsPatch {
                morning_weather_enabled: Some(false),
                morning_weather_start_hour: Some(6),
                morning_weather_end_hour: Some(10),
                morning_weather_dwell_secs: Some(45),
                ..Default::default()
            })
            .unwrap();
        assert!(!updated.morning_weather_enabled);
        assert_eq!(updated.morning_weather_start_hour, 6);
        assert_eq!(updated.morning_weather_end_hour, 10);
        assert_eq!(updated.morning_weather_dwell_secs, 45);

        let undone = store.undo().unwrap();
        assert!(undone.morning_weather_enabled);
        assert_eq!(undone.morning_weather_start_hour, 5);
        assert_eq!(undone.morning_weather_end_hour, 11);
        assert_eq!(undone.morning_weather_dwell_secs, 25);
    }

    #[test]
    fn weather_location_settings_patch_validates_bounds_clears_and_undoes() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(dir.path()).unwrap();
        assert!(store.get().weather_location_name.is_none());
        assert!(store.get().weather_latitude.is_none());
        assert!(store.get().weather_longitude.is_none());
        assert!(store.get().weather_fahrenheit.is_none());

        assert!(store
            .patch(SettingsPatch {
                weather_latitude: Some(95.0),
                ..Default::default()
            })
            .is_err());
        assert!(store
            .patch(SettingsPatch {
                weather_longitude: Some(-185.0),
                ..Default::default()
            })
            .is_err());
        assert!(store
            .patch(SettingsPatch {
                weather_latitude: Some(f64::NAN),
                ..Default::default()
            })
            .is_err());

        let pinned = store
            .patch(SettingsPatch {
                weather_location_name: Some("Tokyo, Japan".into()),
                weather_latitude: Some(35.6895),
                weather_longitude: Some(139.6917),
                weather_fahrenheit: Some(false),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(pinned.weather_location_name.as_deref(), Some("Tokyo, Japan"));
        assert_eq!(pinned.weather_latitude, Some(35.6895));
        assert_eq!(pinned.weather_longitude, Some(139.6917));
        assert_eq!(pinned.weather_fahrenheit, Some(false));

        let cleared = store
            .patch(SettingsPatch {
                weather_location_clear: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert!(cleared.weather_location_name.is_none());
        assert!(cleared.weather_latitude.is_none());
        assert!(cleared.weather_longitude.is_none());
        assert!(cleared.weather_fahrenheit.is_none());

        let undone = store.undo().unwrap();
        assert_eq!(undone.weather_location_name.as_deref(), Some("Tokyo, Japan"));
        assert_eq!(undone.weather_latitude, Some(35.6895));
    }

    #[test]
    fn dedicated_lead_character_persists_across_group_and_supports_undo() {
        let dir = tempdir().unwrap();
        let store = SettingsStore::open(&dir.path().join("settings.json")).unwrap();
        assert_eq!(store.get().effective_lead_character_id(), "alfred");

        // Build a 2-character manual group; active_character_id starts as "bramble".
        let grouped = store
            .patch(SettingsPatch {
                presence_auto_sync: Some(false),
                active_character_id: Some("bramble".into()),
                custom_family_group: Some(vec!["bramble".into(), "tumble".into()]),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(grouped.effective_lead_character_id(), "bramble");
        assert_eq!(grouped.custom_family_group, vec!["bramble", "tumble"]);

        // Pin Dedicated Assistant Lead to "alfred" (not even on stage) without collapsing group.
        let pinned = store
            .patch(SettingsPatch {
                lead_character_id: Some("alfred".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(pinned.lead_character_id.as_deref(), Some("alfred"));
        assert_eq!(pinned.effective_lead_character_id(), "alfred");
        assert_eq!(pinned.custom_family_group, vec!["bramble", "tumble"]);

        // Clearing via empty string reverts to active_character_id.
        let cleared = store
            .patch(SettingsPatch {
                lead_character_id: Some(String::new()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(cleared.lead_character_id, None);
        assert_eq!(cleared.effective_lead_character_id(), "bramble");

        let undone = store.undo().unwrap();
        assert_eq!(undone.lead_character_id.as_deref(), Some("alfred"));
        assert_eq!(undone.effective_lead_character_id(), "alfred");
    }

    #[test]
    fn timer_store_drains_due_timers_and_detects_final_seconds() {
        let store = TimerStore::default();
        let t0 = Utc::now();
        let pasta = store.set_at(30, Some("Pasta".into()), t0).unwrap();
        let tea = store.set_at(10, Some("Tea".into()), t0).unwrap();

        // At t0 + 5s: tea has 5s left (in 10s final window), none due yet.
        let t5 = t0 + chrono::Duration::seconds(5);
        assert!(store.in_final_seconds_at(t5, 10));
        assert!(store.take_due_at(t5).is_empty());
        assert_eq!(store.list().len(), 2);

        // At t0 + 10s: tea is due and drained; pasta still has 20s left (not in 10s final window).
        let t10 = t0 + chrono::Duration::seconds(10);
        let due = store.take_due_at(t10);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, tea.id);
        assert_eq!(due[0].label, "Tea");
        assert!(!store.in_final_seconds_at(t10, 10));
        assert_eq!(store.list().len(), 1);

        // Second drain at same timestamp does not double-fire.
        assert!(store.take_due_at(t10).is_empty());

        // At t0 + 25s: pasta enters final 10s window; at t0 + 35s: pasta drains.
        let t25 = t0 + chrono::Duration::seconds(25);
        assert!(store.in_final_seconds_at(t25, 10));
        let due2 = store.take_due_at(t0 + chrono::Duration::seconds(35));
        assert_eq!(due2.len(), 1);
        assert_eq!(due2[0].id, pasta.id);
        assert!(store.list().is_empty());
    }

    #[test]
    fn timer_store_persists_atomically_prunes_overdue_and_preserves_monotonic_next_id() {
        let dir = tempdir().unwrap();
        let t0 = DateTime::from_timestamp(1_765_000_000, 0).unwrap();
        let store = TimerStore::open_at(dir.path(), t0);

        let tea = store.set_at(10, Some("Tea".into()), t0).unwrap();
        let pasta = store.set_at(120, Some("Pasta".into()), t0).unwrap();
        let eggs = store.set_at(300, Some("Eggs".into()), t0).unwrap();
        assert_eq!(tea.id, "timer-1");
        assert_eq!(pasta.id, "timer-2");
        assert_eq!(eggs.id, "timer-3");

        let persisted_path = dir.path().join(AGENT_TIMERS_FILENAME);
        assert!(persisted_path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&persisted_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "agent-timers.json must be 0600");
        }

        // Cancel tea before reopen.
        store.cancel(&tea.id).unwrap();
        drop(store);

        // Reopen at t0 + 5s: Pasta and Eggs survive with exact fires_at and label; next_id stays monotonic.
        let reopened = TimerStore::open_at(dir.path(), t0 + chrono::Duration::seconds(5));
        let listed = reopened.list();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, pasta.id);
        assert_eq!(listed[0].label, "Pasta");
        assert_eq!(listed[0].fires_at, pasta.fires_at);
        assert_eq!(listed[1].id, eggs.id);
        assert_eq!(listed[1].label, "Eggs");
        assert_eq!(listed[1].fires_at, eggs.fires_at);

        let bread = reopened.set_at(600, Some("Bread".into()), t0).unwrap();
        assert_eq!(bread.id, "timer-4");
        drop(reopened);

        // Reopen at t0 + 125s: Pasta (fires_at = t0 + 120s) is overdue and pruned; Eggs & Bread survive.
        let pruned_store = TimerStore::open_at(dir.path(), t0 + chrono::Duration::seconds(125));
        let after_prune = pruned_store.list();
        assert_eq!(after_prune.len(), 2);
        assert_eq!(after_prune[0].id, eggs.id);
        assert_eq!(after_prune[1].id, bread.id);

        // Monotonic next_id persists even after pruning/draining.
        let soup = pruned_store.set_at(900, Some("Soup".into()), t0).unwrap();
        assert_eq!(soup.id, "timer-5");

        // Draining due timers updates disk so reopening at a later time does not resurrect them.
        let due = pruned_store.take_due_at(t0 + chrono::Duration::seconds(1_000));
        assert_eq!(due.len(), 3);
        drop(pruned_store);

        let empty_reopen = TimerStore::open_at(dir.path(), t0 + chrono::Duration::seconds(1_005));
        assert!(empty_reopen.list().is_empty());
        let after_drain = empty_reopen.set_at(30, Some("Final".into()), t0).unwrap();
        assert_eq!(after_drain.id, "timer-6");
    }

    #[test]
    fn timer_store_never_retargets_a_stale_id_or_an_ambiguous_label() {
        let store = TimerStore::default();
        let old = store.set(120, None).unwrap();
        store.cancel(&old.id).unwrap();
        let other = store.set(180, Some(old.id.clone())).unwrap();
        assert!(store.pause(&old.id).is_err());
        assert!(store.add_seconds(&old.id, 30).is_err());
        assert!(store.cancel(&old.id).is_err());
        assert_eq!(store.list()[0].duration_secs, 180);
        assert!(!store.list()[0].is_paused());
        store.pause(&other.id).unwrap();
        assert!(store.resume(&old.id).is_err());
        assert!(store.list()[0].is_paused());
        store.cancel(&other.id).unwrap();
        let first = store.set(120, Some("Tea".into())).unwrap();
        let second = store.set(180, Some(" tea ".into())).unwrap();
        assert!(store.cancel("tea").is_err());
        assert_eq!(store.list().len(), 2);
        store.cancel(&first.id).unwrap();
        assert_eq!(store.cancel("Tea").unwrap().id, second.id);
    }

    #[test]
    fn timer_store_pause_resume_and_add_seconds_persist_and_bounds() {
        let dir = tempdir().unwrap();
        let t0 = DateTime::from_timestamp(1_765_000_000, 0).unwrap();
        let store = TimerStore::open_at(dir.path(), t0);

        let pasta = store.set_at(60, Some("Pasta".into()), t0).unwrap();
        // Pause at t0 + 20s -> 40s frozen remaining.
        let t20 = t0 + chrono::Duration::seconds(20);
        let paused = store.pause_at("Pasta", t20).unwrap();
        assert!(paused.is_paused());
        assert_eq!(paused.paused_remaining_secs, Some(40));

        // Even well past original deadline (t0 + 120s), paused timer is NOT drained and survives reopen.
        let t120 = t0 + chrono::Duration::seconds(120);
        assert!(store.take_due_at(t120).is_empty());
        assert!(!store.in_final_seconds_at(t120, 10));
        drop(store);

        let reopened = TimerStore::open_at(dir.path(), t120);
        let listed = reopened.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, pasta.id);
        assert!(listed[0].is_paused());
        assert_eq!(listed[0].remaining_secs(), 40);

        // Add 30s while paused -> 70s remaining; validate 0 and >86400 rejected.
        assert!(reopened.add_seconds_at(&pasta.id, 0, t120).is_err());
        assert!(reopened.add_seconds_at(&pasta.id, 86_401, t120).is_err());
        let extended = reopened.add_seconds_at("pasta", 30, t120).unwrap();
        assert_eq!(extended.paused_remaining_secs, Some(70));
        assert_eq!(extended.remaining_secs(), 70);

        // Resume at t120 -> fires at t120 + 70s.
        let resumed = reopened.resume_at(&pasta.id, t120).unwrap();
        assert!(!resumed.is_paused());
        assert!(reopened.take_due_at(t120 + chrono::Duration::seconds(69)).is_empty());

        // Add 20s while running at t120 + 69s (1s left + 20s = 21s -> fires at t120 + 90s).
        let running_extended = reopened
            .add_seconds_at(&pasta.id, 20, t120 + chrono::Duration::seconds(69))
            .unwrap();
        assert!(!running_extended.is_paused());
        assert!(reopened.take_due_at(t120 + chrono::Duration::seconds(89)).is_empty());
        let due = reopened.take_due_at(t120 + chrono::Duration::seconds(90));
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, pasta.id);
    }

    #[test]
    fn normalize_lang_tag_and_list_handle_aliases_regions_invalid_and_cap() {
        assert_eq!(normalize_lang_tag("iw"), "he");
        assert_eq!(normalize_lang_tag("iw-IL"), "he");
        assert_eq!(normalize_lang_tag("en-US"), "en");
        assert_eq!(normalize_lang_tag("he_IL"), "he");
        assert_eq!(normalize_lang_tag("zh-Hans-CN"), "zh");
        assert_eq!(normalize_lang_tag("yue-HK"), "yue");
        assert_eq!(normalize_lang_tag("in-ID"), "id");
        assert_eq!(normalize_lang_tag("ji"), "yi");

        // Invalid tags rejected cleanly.
        assert_eq!(normalize_lang_tag(""), "");
        assert_eq!(normalize_lang_tag("*"), "");
        assert_eq!(normalize_lang_tag("x"), "");
        assert_eq!(normalize_lang_tag("123"), "");
        assert_eq!(normalize_lang_tag("english"), "");
        assert_eq!(normalize_lang_tag("en1-US"), "");

        // Deduplicates in preference order and caps at MAX_SPOKEN_LANGUAGES (4).
        let list = normalize_lang_list([
            "en-IL",
            "iw-IL",
            "he-IL",
            "ru-RU",
            "invalid!",
            "zh-Hans",
            "fr-FR",
            "de-DE",
        ]);
        assert_eq!(list, vec!["en", "he", "ru", "zh"]);
    }

    #[test]
    fn suggested_region_language_maps_unambiguous_zones_and_skips_ambiguous() {
        assert_eq!(suggested_region_language("Asia/Jerusalem"), Some(("he", "Hebrew")));
        assert_eq!(suggested_region_language("Asia/Tel_Aviv"), Some(("he", "Hebrew")));
        assert_eq!(suggested_region_language("Europe/Rome"), Some(("it", "Italian")));
        assert_eq!(suggested_region_language("Asia/Tokyo"), Some(("ja", "Japanese")));
        assert_eq!(suggested_region_language("Asia/Seoul"), Some(("ko", "Korean")));
        assert_eq!(suggested_region_language("Europe/Paris"), Some(("fr", "French")));
        assert_eq!(suggested_region_language("Europe/Berlin"), Some(("de", "German")));
        assert_eq!(suggested_region_language("Europe/Madrid"), Some(("es", "Spanish")));

        // Negative controls: English-primary, UTC, unknown, or empty return None.
        assert_eq!(suggested_region_language("America/New_York"), None);
        assert_eq!(suggested_region_language("Europe/London"), None);
        assert_eq!(suggested_region_language("UTC"), None);
        assert_eq!(suggested_region_language(""), None);
    }

    #[test]
    fn pairing_locale_owner_seed_and_family_union_preserve_order_ui_and_explicit_overrides() {
        let dir = tempdir().unwrap();
        let store = SettingsStore::open(dir.path()).unwrap();
        assert!(store.get().locale.is_stock_default());
        assert!(!store.get().locale_explicit);

        // 1. Owner QR pair with ["en-IL", "he-IL"] seeds spoken_languages: ["en", "he"].
        let after_owner = store
            .apply_paired_device_locale(&["en-IL".into(), "he-IL".into()], true)
            .unwrap();
        assert_eq!(after_owner.locale.ui_language, "en");
        assert_eq!(after_owner.locale.spoken_languages, vec!["en", "he"]);
        assert!(!after_owner.locale_explicit);

        // 2. Spouse pairs with ["ru-RU", "he-IL"] -> unions into ["en", "he", "ru"], keeps ui_language.
        let after_spouse = store
            .apply_paired_device_locale(&["ru-RU".into(), "he-IL".into()], false)
            .unwrap();
        assert_eq!(after_spouse.locale.ui_language, "en");
        assert_eq!(after_spouse.locale.spoken_languages, vec!["en", "he", "ru"]);

        // 3. Re-pairing with already-present languages is idempotent and does not bump revision.
        let rev_before = after_spouse.revision;
        let idempotent = store
            .apply_paired_device_locale(&["he-IL".into(), "ru-RU".into()], false)
            .unwrap();
        assert_eq!(idempotent.revision, rev_before);
        assert_eq!(idempotent.locale.spoken_languages, vec!["en", "he", "ru"]);

        // 4. Third device caps union at 4 total languages.
        let after_third = store
            .apply_paired_device_locale(&["fr-FR".into(), "de-DE".into()], false)
            .unwrap();
        assert_eq!(
            after_third.locale.spoken_languages,
            vec!["en", "he", "ru", "fr"]
        );

        // Persisted across reopen.
        let reopened = SettingsStore::open(dir.path()).unwrap();
        assert_eq!(
            reopened.get().locale.spoken_languages,
            vec!["en", "he", "ru", "fr"]
        );

        // 5. Fresh store: Owner pairing with supported non-English UI primary ("iw-IL" -> "he").
        let dir2 = tempdir().unwrap();
        let store2 = SettingsStore::open(dir2.path()).unwrap();
        let seeded_he = store2
            .apply_paired_device_locale(&["iw-IL".into(), "en-US".into()], true)
            .unwrap();
        assert_eq!(seeded_he.locale.ui_language, "he");
        assert_eq!(seeded_he.locale.spoken_languages, vec!["he", "en"]);

        // 6. Fresh store: Owner pairing with unsupported UI language falls back ui_language to "en".
        let dir3 = tempdir().unwrap();
        let store3 = SettingsStore::open(dir3.path()).unwrap();
        let seeded_ja = store3
            .apply_paired_device_locale(&["ja-JP".into()], true)
            .unwrap();
        assert_eq!(seeded_ja.locale.ui_language, "en");
        assert_eq!(seeded_ja.locale.spoken_languages, vec!["ja"]);

        // 7. Explicit override via settings.patch prevents Owner seed from clobbering ui_language.
        let dir4 = tempdir().unwrap();
        let store4 = SettingsStore::open(dir4.path()).unwrap();
        let patched = store4
            .patch(SettingsPatch {
                locale: Some(LocaleConfig {
                    ui_language: "en".into(),
                    spoken_languages: vec!["en".into()],
                    follow_spoken_language: true,
                }),
                ..Default::default()
            })
            .unwrap();
        assert!(patched.locale_explicit);
        let after_explicit_owner = store4
            .apply_paired_device_locale(&["he-IL".into(), "ru-RU".into()], true)
            .unwrap();
        assert_eq!(
            after_explicit_owner.locale.ui_language, "en",
            "explicitly configured ui_language must not be overwritten"
        );
        assert_eq!(
            after_explicit_owner.locale.spoken_languages,
            vec!["en", "he", "ru"]
        );

        // 8. Legacy settings.json without locale_explicit deserializes cleanly with false.
        let mut legacy = serde_json::to_value(DeviceSettings::default()).unwrap();
        legacy.as_object_mut().unwrap().remove("locale_explicit");
        let parsed: DeviceSettings = serde_json::from_value(legacy).unwrap();
        assert!(!parsed.locale_explicit);
    }

    #[test]
    fn cat_and_multivariation_packs_shuffle_without_immediate_repeats() {
        use std::collections::BTreeSet;

        let dir = tempdir().unwrap();
        let pack_dir = dir.path().join("cat");
        std::fs::create_dir_all(&pack_dir).unwrap();
        for idx in 1..=3 {
            std::fs::write(pack_dir.join(format!("visual-{idx}.jpg")), format!("img-{idx}")).unwrap();
            std::fs::write(pack_dir.join(format!("take-{idx}.wav")), format!("wav-{idx}")).unwrap();
        }
        std::fs::write(
            pack_dir.join("pack.toml"),
            r#"
schema_version = 2
id = "cat"
subject = "cat"
title = "Cat"

[titles]
en = "Cat"
he = "חתול"
ru = "Кот"

[[images]]
id = "cat-img-1"
path = "visual-1.jpg"

[[images]]
id = "cat-img-2"
path = "visual-2.jpg"

[[images]]
id = "cat-img-3"
path = "visual-3.jpg"

[[takes]]
id = "cat-take-1"
path = "take-1.wav"

[[takes]]
id = "cat-take-2"
path = "take-2.wav"

[[takes]]
id = "cat-take-3"
path = "take-3.wav"
"#,
        )
        .unwrap();

        let entry = SoundPackEntry::from_pack_dir(&pack_dir).unwrap();
        assert_eq!(entry.images.len(), 3);
        assert_eq!(entry.takes.len(), 3);

        let catalog = SoundsCatalog::empty();
        catalog.register_pack(entry.clone());

        // 3 consecutive `sounds.play` calls must visit all 3 photos & all 3 takes without repeats.
        let mut first_cycle_imgs = BTreeSet::new();
        let mut first_cycle_takes = BTreeSet::new();
        let mut prev_img = None;
        let mut prev_take = None;
        for pid in 1..=6u64 {
            let pres = catalog.play(pid, "cat", None).expect("cat plays");
            assert_ne!(
                Some(pres.image_index),
                prev_img,
                "photo index repeated back-to-back on play {pid}"
            );
            assert_ne!(
                Some(pres.take_index),
                prev_take,
                "take index repeated back-to-back on play {pid}"
            );
            if pid <= 3 {
                first_cycle_imgs.insert(pres.image_index);
                first_cycle_takes.insert(pres.take_index);
            }
            prev_img = Some(pres.image_index);
            prev_take = Some(pres.take_index);
        }
        // Full second cycle wraps cleanly without immediate repeats and still visits all 3
        // photos & takes across plays 4..=6.
        assert_eq!(first_cycle_imgs.len(), 3, "3 plays must visit all 3 cat photos");
        assert_eq!(first_cycle_takes.len(), 3, "3 plays must visit all 3 cat takes");

        // `different_with_options` after a fresh `play` must step cleanly across unseen variations.
        let fresh = SoundsCatalog::empty();
        fresh.register_pack(entry.clone());
        let p1 = fresh
            .play_pack_entry_with_options(10, entry.clone(), "en", "sounds", true)
            .unwrap();
        let (p2, needs_create_2) = fresh.different_with_options(11, false, "en").unwrap();
        assert!(!needs_create_2);
        assert_ne!(p2.take_index, p1.take_index);
        assert_ne!(p2.image_index, p1.image_index);
        let (p3, needs_create_3) = fresh.different_with_options(12, false, "en").unwrap();
        assert!(!needs_create_3);
        let seen_takes = BTreeSet::from([p1.take_index, p2.take_index, p3.take_index]);
        let seen_imgs = BTreeSet::from([p1.image_index, p2.image_index, p3.image_index]);
        assert_eq!(seen_takes.len(), 3, "play + 2 different calls must cover all 3 takes");
        assert_eq!(seen_imgs.len(), 3, "play + 2 different calls must cover all 3 photos");

        // First play AND consecutive playback order both vary randomly across independent
        // fresh catalogs (never hardcoded to index 0 after restart!).
        let mut first_imgs = BTreeSet::new();
        let mut first_takes = BTreeSet::new();
        let mut second_imgs = BTreeSet::new();
        let mut second_takes = BTreeSet::new();
        for trial in 0..32u64 {
            let restarted = SoundsCatalog::empty();
            let first = restarted
                .play_pack_entry_with_options(trial * 2 + 1, entry.clone(), "en", "clock", true)
                .unwrap();
            let second = restarted
                .play_pack_entry_with_options(trial * 2 + 2, entry.clone(), "en", "clock", true)
                .unwrap();
            assert_ne!(
                second.image_index, first.image_index,
                "second play must not repeat first play photo"
            );
            assert_ne!(
                second.take_index, first.take_index,
                "second play must not repeat first play take"
            );
            first_imgs.insert(first.image_index);
            first_takes.insert(first.take_index);
            second_imgs.insert(second.image_index);
            second_takes.insert(second.take_index);
        }
        assert!(
            first_imgs.len() > 1 && first_takes.len() > 1,
            "first play across fresh catalogs must vary randomly instead of always picking index 0"
        );
        assert!(
            second_imgs.len() > 1 && second_takes.len() > 1,
            "consecutive plays must shuffle unseen photo/take order instead of fixed cycling"
        );
    }

    #[test]
    fn sounds_catalog_persists_last_play_and_never_repeats_across_restarts() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let pack_dir = dir.path().join("cat");
        std::fs::create_dir_all(&pack_dir).unwrap();
        for name in ["visual-1.jpg", "visual-2.jpg", "take-1.wav", "take-2.wav"] {
            std::fs::write(pack_dir.join(name), name.as_bytes()).unwrap();
        }
        std::fs::write(
            pack_dir.join("pack.toml"),
            r#"
schema_version = 2
id = "cat"
subject = "cat"
title = "Cat"

[[images]]
id = "cat-img-1"
path = "visual-1.jpg"

[[images]]
id = "cat-img-2"
path = "visual-2.jpg"

[[takes]]
id = "cat-take-1"
path = "take-1.wav"

[[takes]]
id = "cat-take-2"
path = "take-2.wav"
"#,
        )
        .unwrap();
        let cat_entry = SoundPackEntry::from_pack_dir(&pack_dir).unwrap();

        let mut prev_img: Option<usize> = None;
        let mut prev_take: Option<usize> = None;
        for restart in 0..12u64 {
            let catalog = SoundsCatalog::open_empty(&state_dir);
            catalog.register_pack(cat_entry.clone());
            let pres = catalog
                .play_pack_entry_with_options(restart + 1, cat_entry.clone(), "en", "clock", true)
                .unwrap();
            if let Some(last_img) = prev_img {
                assert_ne!(
                    pres.image_index, last_img,
                    "restart {restart} repeated persisted cat photo index"
                );
            }
            if let Some(last_take) = prev_take {
                assert_ne!(
                    pres.take_index, last_take,
                    "restart {restart} repeated persisted cat take index"
                );
            }
            prev_img = Some(pres.image_index);
            prev_take = Some(pres.take_index);
        }

        let history_file = state_dir.join(SOUNDS_PLAY_HISTORY_FILENAME);
        assert!(history_file.is_file(), "sounds play history file must exist");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&history_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "history file must use 0600 permissions");
        }

        // Corrupt history JSON degrades cleanly without breaking playback.
        std::fs::write(&history_file, b"{corrupt json").unwrap();
        let recovered = SoundsCatalog::open_empty(&state_dir);
        let p = recovered
            .play_pack_entry_with_options(99, cat_entry, "en", "clock", true)
            .unwrap();
        assert!(p.image_index < 2 && p.take_index < 2);

        // Single-take / single-image pack stays at (0, 0) across restarts without error.
        let single_dir = dir.path().join("jet");
        std::fs::create_dir_all(&single_dir).unwrap();
        std::fs::write(single_dir.join("visual.jpg"), b"img").unwrap();
        std::fs::write(single_dir.join("take-1.wav"), b"wav").unwrap();
        std::fs::write(
            single_dir.join("pack.toml"),
            "schema_version = 2\nid = \"jet\"\nsubject = \"jet\"\ntitle = \"Jet\"\n[[images]]\nid = \"jet-img-1\"\npath = \"visual.jpg\"\n[[takes]]\nid = \"jet-take-1\"\npath = \"take-1.wav\"\n",
        )
        .unwrap();
        let single_entry = SoundPackEntry::from_pack_dir(&single_dir).unwrap();
        let p_single = recovered
            .play_pack_entry_with_options(100, single_entry.clone(), "en", "clock", true)
            .unwrap();
        assert_eq!((p_single.image_index, p_single.take_index), (0, 0));
        let restarted_single = SoundsCatalog::open_empty(&state_dir);
        let p_single_2 = restarted_single
            .play_pack_entry_with_options(101, single_entry, "en", "clock", true)
            .unwrap();
        assert_eq!((p_single_2.image_index, p_single_2.take_index), (0, 0));
    }

    #[test]
    fn voice_feedback_settings_load_legacy_defaults_and_persist_independently() {
        let mut legacy = serde_json::to_value(DeviceSettings::default()).unwrap();
        legacy.as_object_mut().unwrap().remove("thinking_chime");
        legacy.as_object_mut().unwrap().remove("conversation_end_chime");
        let parsed: DeviceSettings = serde_json::from_value(legacy).unwrap();
        assert!(parsed.thinking_chime);
        assert!(!parsed.conversation_end_chime);

        let dir = tempdir().unwrap();
        let store = SettingsStore::open(dir.path()).unwrap();
        let patched = store
            .patch(SettingsPatch {
                thinking_chime: Some(false),
                ..Default::default()
            })
            .unwrap();
        assert!(!patched.thinking_chime);
        assert!(!patched.conversation_end_chime);
        store
            .patch(SettingsPatch {
                conversation_end_chime: Some(true),
                ..Default::default()
            })
            .unwrap();
        let reloaded = SettingsStore::open(dir.path()).unwrap();
        let current = reloaded.get();
        assert!(!current.thinking_chime);
        assert!(current.conversation_end_chime);
        assert!(current.wake_chime);
        assert!(!current.wake_chime_explicit);
        let undone = reloaded.undo().unwrap();
        assert!(!undone.thinking_chime);
        assert!(!undone.conversation_end_chime);
        assert!(reloaded.undo().unwrap().thinking_chime);
    }

    #[test]
    fn wake_chime_defaults_on_persists_undoes_and_respects_seed_until_explicit() {
        let dir = tempdir().unwrap();
        let store = SettingsStore::open(dir.path()).unwrap();
        assert!(store.get().wake_chime);
        assert!(!store.get().wake_chime_explicit);

        // Un-overridden setting honors static config seed without bumping revision.
        let rev_before = store.get().revision;
        store.seed_wake_chime_default(false);
        assert!(!store.get().wake_chime);
        assert_eq!(store.get().revision, rev_before);

        // Explicit patch persists, marks explicit, and ignores later seed defaults.
        let patched = store
            .patch(SettingsPatch {
                wake_chime: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert!(patched.wake_chime);
        assert!(patched.wake_chime_explicit);
        store.seed_wake_chime_default(false);
        assert!(store.get().wake_chime);

        // Reloading from disk preserves explicit toggle.
        let reloaded = SettingsStore::open(dir.path()).unwrap();
        assert!(reloaded.get().wake_chime);
        assert!(reloaded.get().wake_chime_explicit);

        // Toggling OFF then undoing restores ON.
        reloaded
            .patch(SettingsPatch {
                wake_chime: Some(false),
                ..Default::default()
            })
            .unwrap();
        assert!(!reloaded.get().wake_chime);
        let undone = reloaded.undo().unwrap();
        assert!(undone.wake_chime);

        // Legacy settings.json without wake_chime deserializes to wake_chime = true.
        let mut legacy = serde_json::to_value(DeviceSettings::default()).unwrap();
        legacy.as_object_mut().unwrap().remove("wake_chime");
        legacy.as_object_mut().unwrap().remove("wake_chime_explicit");
        let parsed: DeviceSettings = serde_json::from_value(legacy).unwrap();
        assert!(parsed.wake_chime);
        assert!(!parsed.wake_chime_explicit);
    }
}
