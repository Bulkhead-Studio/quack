// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Built-in Tier 0/1 Mint HTML/JS mini-game templates, `sounds_bridge`, and Creative HTML sanitizer.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::pack_index::PackSearchHit;
use crate::policy::{check_family_safe, sanitize_text};

/// Hard cap (128 KiB) on any rendered or creative HTML Canvas payload.
pub const MAX_CANVAS_HTML_BYTES: usize = 128 * 1024;

/// Strict offline sandbox CSP enforced on every Canvas document (Tier 0, 1, and 2).
pub const CANVAS_CSP: &str = "default-src 'none'; base-uri 'none'; form-action 'none'; object-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src 'self' data: quack-asset:; media-src 'self' data: quack-asset:; font-src 'self' data: quack-asset:;";

/// Shared Quiet Hardware obsidian-and-ivory stylesheet embedded into every Canvas document.
pub const QUACK_BASE_CSS: &str = include_str!("../assets/canvas/quack-base.css");

/// Shared `window.quack` bidirectional bridge shim embedded into every Canvas document.
pub const QUACK_BRIDGE_JS: &str = include_str!("../assets/canvas/quack-bridge.js");

const CHOICE_QUIZ_TEMPLATE_HTML: &str = include_str!("../assets/canvas/choice-quiz.html");
const MEMORY_GRID_TEMPLATE_HTML: &str = include_str!("../assets/canvas/memory-grid.html");
const SPOTLIGHT_STORY_TEMPLATE_HTML: &str = include_str!("../assets/canvas/spotlight-story.html");
const COOKING_GUIDE_TEMPLATE_HTML: &str = include_str!("../assets/canvas/cooking-guide.html");

/// Supported pre-tested offline Mint HTML mini-game templates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TemplateKind {
    ChoiceQuiz,
    MemoryGrid,
    SpotlightStory,
    CookingGuide,
}

impl TemplateKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChoiceQuiz => "choice_quiz",
            Self::MemoryGrid => "memory_grid",
            Self::SpotlightStory => "spotlight_story",
            Self::CookingGuide => "cooking_guide",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "choice_quiz" | "choice-quiz" | "quiz" | "sounds_quiz" => Some(Self::ChoiceQuiz),
            "memory_grid" | "memory-grid" | "memory" | "matching" => Some(Self::MemoryGrid),
            "spotlight_story" | "spotlight-story" | "story" | "storytime" => {
                Some(Self::SpotlightStory)
            }
            "cooking_guide" | "cooking-guide" | "cooking" | "recipe" => Some(Self::CookingGuide),
            _ => None,
        }
    }
}

/// Structured command entry published in a Canvas manifest so voice can steer via `canvas.interact`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanvasCommandSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Value>,
}

/// One tappable choice option inside a `choice_quiz` round.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChoiceOption {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub sublabel: String,
    #[serde(default)]
    pub emoji: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_cue: Option<String>,
}

/// One round inside a `choice_quiz` pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuizRound {
    pub id: String,
    pub prompt: String,
    #[serde(default)]
    pub hint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_cue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_uri: Option<String>,
    pub choices: Vec<ChoiceOption>,
    pub correct_choice_id: String,
}

/// Structured payload for `choice-quiz.html`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChoiceQuizPack {
    pub title: String,
    #[serde(default)]
    pub subtitle: String,
    #[serde(default = "default_lang")]
    pub lang: String,
    #[serde(default = "default_age_band")]
    pub age_band: String,
    #[serde(default = "default_co_host")]
    pub host_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub character_id: Option<String>,
    pub rounds: Vec<QuizRound>,
}

/// One matching pair inside a `memory_grid` pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryPair {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub emoji: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_cue: Option<String>,
}

/// Structured payload for `memory-grid.html`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryGridPack {
    pub title: String,
    #[serde(default)]
    pub subtitle: String,
    #[serde(default = "default_lang")]
    pub lang: String,
    #[serde(default = "default_age_band")]
    pub age_band: String,
    #[serde(default = "default_sfx_only")]
    pub host_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub character_id: Option<String>,
    pub pairs: Vec<MemoryPair>,
}

/// One branching option inside a `spotlight_story` scene.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoryChoice {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub emoji: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_scene_id: Option<String>,
}

/// One illustrated scene inside a `spotlight_story` pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoryScene {
    pub id: String,
    pub heading: String,
    pub body: String,
    #[serde(default)]
    pub emoji: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_cue: Option<String>,
    #[serde(default)]
    pub choices: Vec<StoryChoice>,
}

/// The locally installed guest and artwork selected for a single story session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoryCameo {
    pub id: String,
    pub name: String,
    pub image_uri: String,
}

impl StoryCameo {
    /// Give the guest a part in the opening and in either of the child's choices.
    pub(crate) fn illustrate(&self, story: &mut SpotlightStoryPack) {
        let name = &self.name;
        for scene in &mut story.scenes {
            let line = match (story.lang.as_str(), scene.id.as_str()) {
                ("he", "start") => format!("ליד הקנים, {name} מחכה לברווזון כדי לצאת איתו להרפתקה. לאן ילכו יחד?"),
                ("he", "pond") => format!("{name} מראה לברווזון איך לקפוץ מעל המים מעלֶה לעלה, בקצב של הצפרדע."),
                ("he", "meadow") => format!("{name} מצביע על פרפר כחול, שמוביל את הברווזון אל ראש הגבעה."),
                ("ru", "start") => format!("{name} ждёт утёнка у камышей, чтобы отправиться в поход вместе. Куда они пойдут?"),
                ("ru", "pond") => format!("{name} показывает утёнку дорогу по кувшинкам, а лягушка отбивает весёлый ритм."),
                ("ru", "meadow") => format!("{name} замечает синюю бабочку, и она ведёт утёнка на вершину холма."),
                (_, "start") => format!("{name} meets the little duck by the reeds, ready to explore together. Where should they go?"),
                (_, "pond") => format!("{name} shows the little duck how to hop from leaf to leaf while a frog taps out a playful rhythm."),
                (_, "meadow") => format!("{name} spots a bright blue butterfly that leads the little duck up the hill."),
                _ => continue,
            };
            scene.body = line;
            scene.image_uri = Some(self.image_uri.clone());
        }
    }
}

/// Structured payload for `spotlight-story.html`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpotlightStoryPack {
    pub title: String,
    #[serde(default)]
    pub subtitle: String,
    #[serde(default = "default_lang")]
    pub lang: String,
    #[serde(default = "default_age_band")]
    pub age_band: String,
    #[serde(default = "default_voice_primary")]
    pub host_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub character_id: Option<String>,
    pub scenes: Vec<StoryScene>,
}

/// One step inside a kitchen `cooking_guide` pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookingStep {
    pub id: String,
    pub heading: String,
    pub body: String,
    #[serde(default)]
    pub emoji: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timer_secs: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timer_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_cue: Option<String>,
}

/// Structured kitchen recipe/step pack for `cooking-guide.html`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookingGuidePack {
    pub title: String,
    #[serde(default)]
    pub subtitle: String,
    #[serde(default = "default_lang")]
    pub lang: String,
    #[serde(default = "default_age_band")]
    pub age_band: String,
    #[serde(default = "default_co_host")]
    pub host_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub character_id: Option<String>,
    #[serde(default)]
    pub ingredients: Vec<String>,
    pub steps: Vec<CookingStep>,
}

/// Unified tagged Fast-Path payload rendered into one of Quack's pre-tested Mint HTML templates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "template_kind", rename_all = "snake_case")]
pub enum FastPackPayload {
    ChoiceQuiz(ChoiceQuizPack),
    MemoryGrid(MemoryGridPack),
    SpotlightStory(SpotlightStoryPack),
    CookingGuide(CookingGuidePack),
}

impl FastPackPayload {
    pub fn template_kind(&self) -> TemplateKind {
        match self {
            Self::ChoiceQuiz(_) => TemplateKind::ChoiceQuiz,
            Self::MemoryGrid(_) => TemplateKind::MemoryGrid,
            Self::SpotlightStory(_) => TemplateKind::SpotlightStory,
            Self::CookingGuide(_) => TemplateKind::CookingGuide,
        }
    }

    pub fn title(&self) -> &str {
        match self {
            Self::ChoiceQuiz(p) => &p.title,
            Self::MemoryGrid(p) => &p.title,
            Self::SpotlightStory(p) => &p.title,
            Self::CookingGuide(p) => &p.title,
        }
    }

    pub fn set_title(&mut self, title: String) {
        match self {
            Self::ChoiceQuiz(p) => p.title = title,
            Self::MemoryGrid(p) => p.title = title,
            Self::SpotlightStory(p) => p.title = title,
            Self::CookingGuide(p) => p.title = title,
        }
    }

    pub fn subtitle(&self) -> &str {
        match self {
            Self::ChoiceQuiz(p) => &p.subtitle,
            Self::MemoryGrid(p) => &p.subtitle,
            Self::SpotlightStory(p) => &p.subtitle,
            Self::CookingGuide(p) => &p.subtitle,
        }
    }

    pub fn lang(&self) -> &str {
        match self {
            Self::ChoiceQuiz(p) => &p.lang,
            Self::MemoryGrid(p) => &p.lang,
            Self::SpotlightStory(p) => &p.lang,
            Self::CookingGuide(p) => &p.lang,
        }
    }

    pub fn host_mode(&self) -> &str {
        match self {
            Self::ChoiceQuiz(p) => &p.host_mode,
            Self::MemoryGrid(p) => &p.host_mode,
            Self::SpotlightStory(p) => &p.host_mode,
            Self::CookingGuide(p) => &p.host_mode,
        }
    }

    pub fn character_id(&self) -> Option<&str> {
        match self {
            Self::ChoiceQuiz(p) => p.character_id.as_deref(),
            Self::MemoryGrid(p) => p.character_id.as_deref(),
            Self::SpotlightStory(p) => p.character_id.as_deref(),
            Self::CookingGuide(p) => p.character_id.as_deref(),
        }
    }

    pub fn set_character_id(&mut self, character_id: Option<String>) {
        match self {
            Self::ChoiceQuiz(p) => p.character_id = character_id,
            Self::MemoryGrid(p) => p.character_id = character_id,
            Self::SpotlightStory(p) => p.character_id = character_id,
            Self::CookingGuide(p) => p.character_id = character_id,
        }
    }

    pub fn total_steps(&self) -> u32 {
        match self {
            Self::ChoiceQuiz(p) => p.rounds.len() as u32,
            Self::MemoryGrid(p) => p.pairs.len() as u32,
            Self::SpotlightStory(p) => p.scenes.len() as u32,
            Self::CookingGuide(p) => p.steps.len() as u32,
        }
    }

    pub fn default_commands(&self) -> Vec<CanvasCommandSpec> {
        match self {
            Self::ChoiceQuiz(_) => vec![
                CanvasCommandSpec {
                    name: "select_answer".into(),
                    description: "Select a quiz choice by id or 0-based index.".into(),
                    args: Some(serde_json::json!({ "id": "string", "index": "integer" })),
                },
                CanvasCommandSpec {
                    name: "next_round".into(),
                    description: "Advance to the next quiz round.".into(),
                    args: None,
                },
                CanvasCommandSpec {
                    name: "show_hint".into(),
                    description: "Reveal the gentle hint for the current round.".into(),
                    args: None,
                },
                CanvasCommandSpec {
                    name: "replay_sound".into(),
                    description: "Replay the current round's sound cue.".into(),
                    args: None,
                },
                CanvasCommandSpec {
                    name: "restart".into(),
                    description: "Restart the quiz from round 1.".into(),
                    args: None,
                },
            ],
            Self::MemoryGrid(_) => vec![
                CanvasCommandSpec {
                    name: "flip_card".into(),
                    description: "Flip a card by 0-based index or pair id.".into(),
                    args: Some(serde_json::json!({ "index": "integer", "id": "string" })),
                },
                CanvasCommandSpec {
                    name: "hint_pair".into(),
                    description: "Briefly highlight one unmatched pair.".into(),
                    args: None,
                },
                CanvasCommandSpec {
                    name: "restart".into(),
                    description: "Deal a fresh shuffled board.".into(),
                    args: None,
                },
            ],
            Self::SpotlightStory(_) => vec![
                CanvasCommandSpec {
                    name: "choose_branch".into(),
                    description: "Pick a story choice by choice_id or index.".into(),
                    args: Some(serde_json::json!({ "choice_id": "string", "index": "integer" })),
                },
                CanvasCommandSpec {
                    name: "advance".into(),
                    description: "Continue to the next scene.".into(),
                    args: None,
                },
                CanvasCommandSpec {
                    name: "restart".into(),
                    description: "Start the story from the beginning.".into(),
                    args: None,
                },
            ],
            Self::CookingGuide(_) => vec![
                CanvasCommandSpec {
                    name: "next_step".into(),
                    description: "Advance to the next cooking step.".into(),
                    args: None,
                },
                CanvasCommandSpec {
                    name: "prev_step".into(),
                    description: "Return to the previous cooking step.".into(),
                    args: None,
                },
                CanvasCommandSpec {
                    name: "goto_step".into(),
                    description: "Jump to a specific cooking step by 0-based index, 1-based step, or id.".into(),
                    args: Some(serde_json::json!({ "index": "integer", "step": "integer", "id": "string" })),
                },
                CanvasCommandSpec {
                    name: "toggle_ingredients".into(),
                    description: "Show or hide the ingredients checklist drawer.".into(),
                    args: None,
                },
                CanvasCommandSpec {
                    name: "start_timer".into(),
                    description: "Start the timer attached to the current step.".into(),
                    args: None,
                },
                CanvasCommandSpec {
                    name: "restart".into(),
                    description: "Restart the recipe from step 1.".into(),
                    args: None,
                },
            ],
        }
    }
}

/// Creative-Path (Tier 2) HTML Canvas payload produced by a System-2 coding LLM.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreativeCanvasPayload {
    pub title: String,
    #[serde(default)]
    pub narration_summary: String,
    #[serde(default = "default_lang")]
    pub lang: String,
    #[serde(default)]
    pub commands: Vec<CanvasCommandSpec>,
    pub html: String,
}

fn default_lang() -> String {
    "en".to_string()
}

fn default_age_band() -> String {
    "early".to_string()
}

fn default_co_host() -> String {
    "co_host".to_string()
}

fn default_sfx_only() -> String {
    "sfx_only".to_string()
}

fn default_voice_primary() -> String {
    "voice_primary".to_string()
}

/// Normalize language code into one of Quack's primary supported canvas locales (`en`, `he`, `ru`).
pub fn normalize_canvas_lang(lang: &str) -> &'static str {
    match lang.trim().to_ascii_lowercase().split(['-', '_']).next() {
        Some("he") | Some("iw") => "he",
        Some("ru") => "ru",
        _ => "en",
    }
}

/// Validate a read-only `quack-asset://` URI. Only `sounds/`, `characters/`, and `canvas/`
/// scopes with clean path segments are permitted; external or traversal URIs are rejected.
pub fn validate_asset_uri(uri: &str) -> Result<(), String> {
    let trimmed = uri.trim();
    if trimmed.is_empty() || trimmed.len() > 256 {
        return Err("asset URI must be 1..=256 characters".into());
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("asset URI must not contain whitespace or control characters".into());
    }
    let lower = trimmed.to_ascii_lowercase();
    for forbidden in ["http://", "https://", "javascript:", "file://", "data:", "vbscript:"] {
        if lower.starts_with(forbidden) {
            return Err(format!("forbidden URI scheme in asset URI: {forbidden}"));
        }
    }
    let rest = trimmed
        .strip_prefix("quack-asset://")
        .ok_or_else(|| "asset URI must use quack-asset:// scheme".to_string())?;
    if rest.contains("..")
        || rest.contains('\\')
        || rest.contains('?')
        || rest.contains('#')
        || rest.contains("//")
    {
        return Err("asset URI contains disallowed path characters".into());
    }
    let allowed_scope = rest.starts_with("sounds/")
        || rest.starts_with("characters/")
        || rest.starts_with("canvas/");
    if !allowed_scope {
        return Err("asset URI scope must be sounds/, characters/, or canvas/".into());
    }
    let segments: Vec<&str> = rest.split('/').collect();
    if segments.len() < 2 || segments.len() > 5 {
        return Err("asset URI must have 2..=5 path segments".into());
    }
    for seg in &segments {
        if seg.is_empty()
            || *seg == "."
            || *seg == ".."
            || !seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(format!("invalid asset URI segment '{seg}'"));
        }
    }
    Ok(())
}

/// Validate a safe audio cue identifier (`tap`, `correct`, `wrong`, `flip`, `cheer`, `win`,
/// `tick`, `whoosh`, or `sound:<slug>`).
pub fn validate_audio_cue(cue: &str) -> Result<(), String> {
    let trimmed = cue.trim();
    if trimmed.is_empty() || trimmed.len() > 80 {
        return Err("audio cue must be 1..=80 characters".into());
    }
    if matches!(
        trimmed,
        "tap" | "correct" | "wrong" | "flip" | "cheer" | "win" | "tick" | "whoosh"
    ) {
        return Ok(());
    }
    if let Some(slug) = trimmed.strip_prefix("sound:") {
        if is_safe_slug(slug, 64) {
            return Ok(());
        }
    }
    Err(format!("unsupported or unsafe audio cue '{trimmed}'"))
}

pub fn is_safe_slug(raw: &str, max_len: usize) -> bool {
    if raw.is_empty() || raw.len() > max_len || raw != raw.trim() {
        return false;
    }
    raw.bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        && raw.as_bytes()[0].is_ascii_alphanumeric()
}

fn validate_text_field(field: &str, value: &str, min_chars: usize, max_chars: usize) -> Result<(), String> {
    if value.chars().any(|c| c == '\0' || (c.is_control() && c != '\n' && c != '\t')) {
        return Err(format!("{field} contains disallowed control characters"));
    }
    let count = value.trim().chars().count();
    if count < min_chars {
        return Err(format!("{field} must not be empty"));
    }
    if count > max_chars {
        return Err(format!("{field} exceeds max length of {max_chars} chars"));
    }
    if let Err(cat) = check_family_safe(value) {
        return Err(format!(
            "quack.policy.family_unsafe: {field} blocked by family-safe policy ({cat})"
        ));
    }
    Ok(())
}

fn validate_common_meta(
    title: &str,
    subtitle: &str,
    lang: &str,
    age_band: &str,
    host_mode: &str,
    character_id: Option<&str>,
) -> Result<(), String> {
    validate_text_field("title", title, 1, 120)?;
    if !subtitle.trim().is_empty() {
        validate_text_field("subtitle", subtitle, 1, 200)?;
    }
    if !matches!(lang, "en" | "he" | "ru") {
        return Err(format!("unsupported canvas lang '{lang}' (expected en|he|ru)"));
    }
    if !matches!(age_band, "toddler" | "early" | "older") {
        return Err(format!(
            "unsupported age_band '{age_band}' (expected toddler|early|older)"
        ));
    }
    if !matches!(host_mode, "sfx_only" | "co_host" | "voice_primary") {
        return Err(format!(
            "unsupported host_mode '{host_mode}' (expected sfx_only|co_host|voice_primary)"
        ));
    }
    if let Some(cid) = character_id {
        if !is_safe_slug(cid, 48) {
            return Err(format!("invalid character_id slug '{cid}'"));
        }
    }
    Ok(())
}

fn validate_emoji_field(field: &str, emoji: &str) -> Result<(), String> {
    if emoji.chars().count() > 12 {
        return Err(format!("{field} too long"));
    }
    if emoji
        .chars()
        .any(|c| c.is_control() || matches!(c, '<' | '>' | '&' | '"' | '\''))
    {
        return Err(format!("{field} contains disallowed characters"));
    }
    Ok(())
}

/// Deterministically validate a Tier 0/1 [`FastPackPayload`] for structural bounds, safe asset URIs,
/// and household family-safety policy before rendering or caching.
pub fn validate_fast_pack(payload: &FastPackPayload) -> Result<(), String> {
    match payload {
        FastPackPayload::ChoiceQuiz(quiz) => {
            validate_common_meta(
                &quiz.title,
                &quiz.subtitle,
                &quiz.lang,
                &quiz.age_band,
                &quiz.host_mode,
                quiz.character_id.as_deref(),
            )?;
            if quiz.rounds.is_empty() || quiz.rounds.len() > 12 {
                return Err("choice_quiz requires 1..=12 rounds".into());
            }
            let mut seen_rounds = HashSet::new();
            for (idx, round) in quiz.rounds.iter().enumerate() {
                if !is_safe_slug(&round.id, 64) || !seen_rounds.insert(round.id.as_str()) {
                    return Err(format!("round[{idx}] has invalid or duplicate id '{}'", round.id));
                }
                validate_text_field(&format!("round[{idx}].prompt"), &round.prompt, 1, 240)?;
                if !round.hint.trim().is_empty() {
                    validate_text_field(&format!("round[{idx}].hint"), &round.hint, 1, 240)?;
                }
                if let Some(ref uri) = round.image_uri {
                    validate_asset_uri(uri)?;
                }
                if let Some(ref cue) = round.audio_cue {
                    validate_audio_cue(cue)?;
                }
                if round.choices.len() < 2 || round.choices.len() > 6 {
                    return Err(format!("round[{idx}] requires 2..=6 choices"));
                }
                let mut seen_choices = HashSet::new();
                for (cidx, ch) in round.choices.iter().enumerate() {
                    if !is_safe_slug(&ch.id, 64) || !seen_choices.insert(ch.id.as_str()) {
                        return Err(format!(
                            "round[{idx}].choices[{cidx}] has invalid or duplicate id '{}'",
                            ch.id
                        ));
                    }
                    validate_text_field(
                        &format!("round[{idx}].choices[{cidx}].label"),
                        &ch.label,
                        1,
                        80,
                    )?;
                    if !ch.sublabel.trim().is_empty() {
                        validate_text_field(
                            &format!("round[{idx}].choices[{cidx}].sublabel"),
                            &ch.sublabel,
                            1,
                            100,
                        )?;
                    }
                    validate_emoji_field(
                        &format!("round[{idx}].choices[{cidx}].emoji"),
                        &ch.emoji,
                    )?;
                    if let Some(ref uri) = ch.image_uri {
                        validate_asset_uri(uri)?;
                    }
                    if let Some(ref cue) = ch.audio_cue {
                        validate_audio_cue(cue)?;
                    }
                }
                if !seen_choices.contains(round.correct_choice_id.as_str()) {
                    return Err(format!(
                        "round[{idx}].correct_choice_id '{}' does not match any choice",
                        round.correct_choice_id
                    ));
                }
            }
            Ok(())
        }
        FastPackPayload::MemoryGrid(mem) => {
            validate_common_meta(
                &mem.title,
                &mem.subtitle,
                &mem.lang,
                &mem.age_band,
                &mem.host_mode,
                mem.character_id.as_deref(),
            )?;
            if mem.pairs.len() < 2 || mem.pairs.len() > 8 {
                return Err("memory_grid requires 2..=8 pairs (4..=16 cards)".into());
            }
            let mut seen = HashSet::new();
            for (idx, pair) in mem.pairs.iter().enumerate() {
                if !is_safe_slug(&pair.id, 64) || !seen.insert(pair.id.as_str()) {
                    return Err(format!("pairs[{idx}] has invalid or duplicate id '{}'", pair.id));
                }
                validate_text_field(&format!("pairs[{idx}].label"), &pair.label, 1, 60)?;
                validate_emoji_field(&format!("pairs[{idx}].emoji"), &pair.emoji)?;
                if let Some(ref uri) = pair.image_uri {
                    validate_asset_uri(uri)?;
                }
                if let Some(ref cue) = pair.audio_cue {
                    validate_audio_cue(cue)?;
                }
            }
            Ok(())
        }
        FastPackPayload::SpotlightStory(story) => {
            validate_common_meta(
                &story.title,
                &story.subtitle,
                &story.lang,
                &story.age_band,
                &story.host_mode,
                story.character_id.as_deref(),
            )?;
            if story.scenes.is_empty() || story.scenes.len() > 12 {
                return Err("spotlight_story requires 1..=12 scenes".into());
            }
            let mut scene_ids = HashSet::new();
            for (idx, scene) in story.scenes.iter().enumerate() {
                if !is_safe_slug(&scene.id, 64) || !scene_ids.insert(scene.id.as_str()) {
                    return Err(format!("scenes[{idx}] has invalid or duplicate id '{}'", scene.id));
                }
            }
            for (idx, scene) in story.scenes.iter().enumerate() {
                validate_text_field(&format!("scenes[{idx}].heading"), &scene.heading, 1, 120)?;
                validate_text_field(&format!("scenes[{idx}].body"), &scene.body, 1, 600)?;
                validate_emoji_field(&format!("scenes[{idx}].emoji"), &scene.emoji)?;
                if let Some(ref uri) = scene.image_uri {
                    validate_asset_uri(uri)?;
                }
                if let Some(ref cue) = scene.audio_cue {
                    validate_audio_cue(cue)?;
                }
                if scene.choices.len() > 4 {
                    return Err(format!("scenes[{idx}] allows at most 4 choices"));
                }
                let mut seen_ch = HashSet::new();
                for (cidx, ch) in scene.choices.iter().enumerate() {
                    if !is_safe_slug(&ch.id, 64) || !seen_ch.insert(ch.id.as_str()) {
                        return Err(format!(
                            "scenes[{idx}].choices[{cidx}] has invalid or duplicate id '{}'",
                            ch.id
                        ));
                    }
                    validate_text_field(
                        &format!("scenes[{idx}].choices[{cidx}].label"),
                        &ch.label,
                        1,
                        80,
                    )?;
                    if let Some(ref target) = ch.next_scene_id {
                        if !scene_ids.contains(target.as_str()) {
                            return Err(format!(
                                "scenes[{idx}].choices[{cidx}].next_scene_id '{target}' does not exist"
                            ));
                        }
                    }
                }
            }
            Ok(())
        }
        FastPackPayload::CookingGuide(cook) => {
            validate_common_meta(
                &cook.title,
                &cook.subtitle,
                &cook.lang,
                &cook.age_band,
                &cook.host_mode,
                cook.character_id.as_deref(),
            )?;
            if cook.ingredients.len() > 30 {
                return Err("cooking_guide allows at most 30 ingredients".into());
            }
            for (idx, ing) in cook.ingredients.iter().enumerate() {
                validate_text_field(&format!("ingredients[{idx}]"), ing, 1, 120)?;
            }
            if cook.steps.is_empty() || cook.steps.len() > 24 {
                return Err("cooking_guide requires 1..=24 steps".into());
            }
            let mut step_ids = HashSet::new();
            for (idx, step) in cook.steps.iter().enumerate() {
                if !is_safe_slug(&step.id, 64) || !step_ids.insert(step.id.as_str()) {
                    return Err(format!("steps[{idx}] has invalid or duplicate id '{}'", step.id));
                }
                validate_text_field(&format!("steps[{idx}].heading"), &step.heading, 1, 120)?;
                validate_text_field(&format!("steps[{idx}].body"), &step.body, 1, 600)?;
                validate_emoji_field(&format!("steps[{idx}].emoji"), &step.emoji)?;
                if let Some(secs) = step.timer_secs
                    && (secs == 0 || secs > 86_400)
                {
                    return Err(format!("steps[{idx}].timer_secs must be 1..=86400"));
                }
                if let Some(ref lbl) = step.timer_label {
                    validate_text_field(&format!("steps[{idx}].timer_label"), lbl, 1, 80)?;
                }
                if let Some(ref uri) = step.image_uri {
                    validate_asset_uri(uri)?;
                }
                if let Some(ref cue) = step.audio_cue {
                    validate_audio_cue(cue)?;
                }
            }
            Ok(())
        }
    }
}

/// Escape serialized JSON for safe embedding inside an inline HTML `<script>` block.
pub fn escape_json_for_inline_script(json: &str) -> String {
    let mut out = String::with_capacity(json.len() + 16);
    for ch in json.chars() {
        match ch {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            other => out.push(other),
        }
    }
    out
}

/// Escape plain text for HTML text/attribute contexts.
pub fn escape_html_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// Render a validated [`FastPackPayload`] into a self-contained CSP-sandboxed Mint HTML document.
pub fn render_template_html(payload: &FastPackPayload) -> Result<String, String> {
    validate_fast_pack(payload)?;
    let template = match payload.template_kind() {
        TemplateKind::ChoiceQuiz => CHOICE_QUIZ_TEMPLATE_HTML,
        TemplateKind::MemoryGrid => MEMORY_GRID_TEMPLATE_HTML,
        TemplateKind::SpotlightStory => SPOTLIGHT_STORY_TEMPLATE_HTML,
        TemplateKind::CookingGuide => COOKING_GUIDE_TEMPLATE_HTML,
    };
    let raw_json = serde_json::to_string(payload).map_err(|e| format!("serialize pack: {e}"))?;
    let safe_json = escape_json_for_inline_script(&raw_json);
    let lang = payload.lang();
    let dir = if lang == "he" { "rtl" } else { "ltr" };
    let html = template
        .replace("{{LANG}}", lang)
        .replace("{{DIR}}", dir)
        .replace("{{TITLE}}", &escape_html_text(payload.title()))
        .replace("{{CSP}}", CANVAS_CSP)
        .replace("{{BASE_CSS}}", QUACK_BASE_CSS)
        .replace("{{BRIDGE_JS}}", QUACK_BRIDGE_JS)
        .replace("{{PACK_JSON}}", &safe_json);

    if html.len() > MAX_CANVAS_HTML_BYTES {
        return Err(format!(
            "rendered template HTML exceeds {} byte cap ({} bytes)",
            MAX_CANVAS_HTML_BYTES,
            html.len()
        ));
    }
    Ok(html)
}

/// Strip dangerous `<base ...>` and `<meta ... http-equiv="refresh" ...>` tags case-insensitively.
fn strip_dangerous_head_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let bytes = html.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let rest = &html[i..];
            let lower_prefix: String = rest
                .chars()
                .take(12)
                .collect::<String>()
                .to_ascii_lowercase();
            let is_base = lower_prefix.starts_with("<base ")
                || lower_prefix.starts_with("<base>")
                || lower_prefix.starts_with("<base/")
                || lower_prefix.starts_with("<base\t")
                || lower_prefix.starts_with("<base\n");
            let is_meta = lower_prefix.starts_with("<meta ")
                || lower_prefix.starts_with("<meta\t")
                || lower_prefix.starts_with("<meta\n");
            if is_base || is_meta {
                if let Some(end_rel) = rest.find('>') {
                    let tag = &rest[..=end_rel];
                    let tag_lower = tag.to_ascii_lowercase();
                    let strip_meta = is_meta
                        && (tag_lower.contains("refresh")
                            || tag_lower.contains("content-security-policy"));
                    if is_base || strip_meta {
                        i += end_rel + 1;
                        continue;
                    }
                }
            }
        }
        let ch = html[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn extract_visible_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => {
                in_tag = true;
                out.push(' ');
            }
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

fn validate_embedded_asset_uris(html: &str) -> Result<(), String> {
    let lower = html.to_ascii_lowercase();
    let mut offset = 0usize;
    while let Some(rel) = lower[offset..].find("quack-asset://") {
        let start = offset + rel;
        let candidate_slice = &html[start..];
        let end_rel = candidate_slice
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | ')' | '<' | '>' | ';' | ',' | '`')
            })
            .unwrap_or(candidate_slice.len());
        let uri = &candidate_slice[..end_rel];
        validate_asset_uri(uri)?;
        offset = start + end_rel.max(1);
    }
    Ok(())
}

/// Sanitize, policy-check, and wrap a Tier 2 Creative HTML Canvas artifact inside Quack's strict
/// offline CSP + Mint tokens + `window.quack` bridge.
pub fn sanitize_and_wrap_creative_html(payload: &CreativeCanvasPayload) -> Result<String, String> {
    let title = sanitize_text(&payload.title, 120);
    validate_text_field("title", &title, 1, 120)?;
    if !payload.narration_summary.trim().is_empty() {
        validate_text_field("narration_summary", &payload.narration_summary, 1, 600)?;
    }
    if payload.html.trim().is_empty() {
        return Err("creative canvas html must not be empty".into());
    }
    if payload.html.len() > MAX_CANVAS_HTML_BYTES {
        return Err(format!(
            "creative canvas html exceeds {} byte cap ({} bytes)",
            MAX_CANVAS_HTML_BYTES,
            payload.html.len()
        ));
    }
    if payload.html.contains('\0') {
        return Err("creative canvas html contains NUL bytes".into());
    }

    let cleaned = strip_dangerous_head_tags(&payload.html);
    let lower = cleaned.to_ascii_lowercase();

    for forbidden in [
        "http://",
        "https://",
        "ws://",
        "wss://",
        "ftp://",
        "file://",
        "javascript:",
        "vbscript:",
        "src=\"//",
        "src='//",
        "href=\"//",
        "href='//",
        "url(//",
        "url(\"//",
        "url('//",
        "<iframe",
        "<object",
        "<embed",
        "<applet",
        "fetch(",
        "xmlhttprequest",
        "eventsource",
        "websocket(",
    ] {
        if lower.contains(forbidden) {
            return Err(format!(
                "creative canvas rejected forbidden reference '{forbidden}'"
            ));
        }
    }

    validate_embedded_asset_uris(&cleaned)?;

    let visible = extract_visible_text(&cleaned);
    if let Err(cat) = check_family_safe(&visible) {
        return Err(format!(
            "quack.policy.family_unsafe: creative canvas text blocked ({cat})"
        ));
    }
    if let Err(cat) = check_family_safe(&cleaned) {
        return Err(format!(
            "quack.policy.family_unsafe: creative canvas content blocked ({cat})"
        ));
    }

    let lang = normalize_canvas_lang(&payload.lang);
    let dir = if lang == "he" { "rtl" } else { "ltr" };

    // Extract inner body if a complete HTML document was returned so we never nest <html>.
    let inner_fragment = extract_body_or_fragment(&cleaned);
    let wrapped = format!(
        "<!DOCTYPE html>\n\
<html lang=\"{lang}\" dir=\"{dir}\">\n\
<head>\n\
  <meta charset=\"utf-8\">\n\
  <meta name=\"viewport\" content=\"width=device-width, initial-scale=1.0, maximum-scale=1.0, user-scalable=no\">\n\
  <meta http-equiv=\"Content-Security-Policy\" content=\"{csp}\">\n\
  <title>{title}</title>\n\
  <style>{css}</style>\n\
</head>\n\
<body>\n\
  <script>{bridge}</script>\n\
  {body}\n\
</body>\n\
</html>\n",
        lang = lang,
        dir = dir,
        csp = CANVAS_CSP,
        title = escape_html_text(&title),
        css = QUACK_BASE_CSS,
        bridge = QUACK_BRIDGE_JS,
        body = inner_fragment,
    );

    if wrapped.len() > MAX_CANVAS_HTML_BYTES {
        return Err(format!(
            "wrapped creative canvas exceeds {} byte cap ({} bytes)",
            MAX_CANVAS_HTML_BYTES,
            wrapped.len()
        ));
    }
    Ok(wrapped)
}

fn extract_body_or_fragment(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    if let Some(body_start_tag) = lower.find("<body") {
        if let Some(tag_end_rel) = lower[body_start_tag..].find('>') {
            let content_start = body_start_tag + tag_end_rel + 1;
            let content_end = lower[content_start..]
                .rfind("</body>")
                .map(|r| content_start + r)
                .unwrap_or(html.len());
            // Preserve inline <style> blocks that appeared inside <head>.
            let mut styles = String::new();
            let head_slice = &html[..body_start_tag];
            let head_lower = &lower[..body_start_tag];
            let mut cursor = 0;
            while let Some(s_rel) = head_lower[cursor..].find("<style") {
                let s_abs = cursor + s_rel;
                if let Some(e_rel) = head_lower[s_abs..].find("</style>") {
                    let e_abs = s_abs + e_rel + "</style>".len();
                    styles.push_str(&head_slice[s_abs..e_abs]);
                    styles.push('\n');
                    cursor = e_abs;
                } else {
                    break;
                }
            }
            return format!("{styles}{}", &html[content_start..content_end]);
        }
    }
    html.to_string()
}

/// Render a calm Mint fallback error card (used after bounded 1-shot auto-heal fails).
pub fn render_mint_error_card_html(title: &str, message: &str, lang: &str) -> String {
    let lang = normalize_canvas_lang(lang);
    let dir = if lang == "he" { "rtl" } else { "ltr" };
    let safe_title = escape_html_text(&sanitize_text(title, 100));
    let safe_msg = escape_html_text(&sanitize_text(message, 240));
    format!(
        "<!DOCTYPE html>\n\
<html lang=\"{lang}\" dir=\"{dir}\">\n\
<head>\n\
  <meta charset=\"utf-8\">\n\
  <meta http-equiv=\"Content-Security-Policy\" content=\"{csp}\">\n\
  <title>{safe_title}</title>\n\
  <style>{css}</style>\n\
</head>\n\
<body>\n\
  <div class=\"q-app\">\n\
    <div class=\"q-finish-card\" style=\"border-color: var(--coral);\">\n\
      <h2 class=\"q-finish-title\" style=\"color: var(--coral);\">{safe_title}</h2>\n\
      <p class=\"q-finish-sub\">{safe_msg}</p>\n\
    </div>\n\
  </div>\n\
  <script>{bridge}</script>\n\
</body>\n\
</html>\n",
        lang = lang,
        dir = dir,
        csp = CANVAS_CSP,
        safe_title = safe_title,
        safe_msg = safe_msg,
        css = QUACK_BASE_CSS,
        bridge = QUACK_BRIDGE_JS,
    )
}

// ---- sounds_bridge: Tier 0 Offline Games Powered by Existing Sounds Packs ----

struct OfflineSoundSeed {
    id: &'static str,
    en: &'static str,
    he: &'static str,
    ru: &'static str,
    emoji: &'static str,
    hint_en: &'static str,
    hint_he: &'static str,
    hint_ru: &'static str,
}

const OFFLINE_SOUND_SEEDS: &[OfflineSoundSeed] = &[
    OfflineSoundSeed {
        id: "duck",
        en: "Duck",
        he: "ברווז",
        ru: "Утка",
        emoji: "🦆",
        hint_en: "It loves to swim in the pond and says quack!",
        hint_he: "הוא אוהב לשחות בבריכה ועושה גע-גע!",
        hint_ru: "Она любит плавать в пруду и говорит кря-кря!",
    },
    OfflineSoundSeed {
        id: "lion",
        en: "Lion",
        he: "אריה",
        ru: "Лев",
        emoji: "🦁",
        hint_en: "This big furry cat has a loud roar!",
        hint_he: "לחתול הגדול הזה יש שאגה חזקה!",
        hint_ru: "У этой большой кошки очень громкий рык!",
    },
    OfflineSoundSeed {
        id: "dump-truck",
        en: "Dump Truck",
        he: "משאית עפר",
        ru: "Самосвал",
        emoji: "🚛",
        hint_en: "A big yellow vehicle with huge wheels!",
        hint_he: "רכב גדול עם גלגלים ענקיים!",
        hint_ru: "Большая машина с огромными колёсами!",
    },
    OfflineSoundSeed {
        id: "jet",
        en: "Jet Plane",
        he: "מטוס סילון",
        ru: "Самолёт",
        emoji: "✈️",
        hint_en: "It zooms high up above the clouds!",
        hint_he: "הוא טס גבוה מעל העננים!",
        hint_ru: "Он летает высоко над облаками!",
    },
    OfflineSoundSeed {
        id: "hammer",
        en: "Hammer",
        he: "פטיש",
        ru: "Молоток",
        emoji: "🔨",
        hint_en: "Tap, tap, tap in the workshop!",
        hint_he: "טוק, טוק, טוק בסדנה!",
        hint_ru: "Тук-тук-тук в мастерской!",
    },
    OfflineSoundSeed {
        id: "train",
        en: "Train",
        he: "רכבת",
        ru: "Поезд",
        emoji: "🚂",
        hint_en: "Choo-choo along the iron tracks!",
        hint_he: "טו-טו על פסי הרכבת!",
        hint_ru: "Чух-чух по железным рельсам!",
    },
];

fn emoji_for_subject(id_or_subject: &str) -> &'static str {
    let lower = id_or_subject.to_ascii_lowercase();
    if lower.contains("duck") {
        "🦆"
    } else if lower.contains("lion") {
        "🦁"
    } else if lower.contains("truck") {
        "🚛"
    } else if lower.contains("jet") || lower.contains("plane") {
        "✈️"
    } else if lower.contains("hammer") {
        "🔨"
    } else if lower.contains("train") {
        "🚂"
    } else if lower.contains("cat") {
        "🐱"
    } else if lower.contains("dog") {
        "🐶"
    } else if lower.contains("cow") {
        "🐮"
    } else if lower.contains("frog") {
        "🐸"
    } else if lower.contains("owl") {
        "🦉"
    } else if lower.contains("elephant") {
        "🐘"
    } else if lower.contains("whale") {
        "🐋"
    } else if lower.contains("rocket") {
        "🚀"
    } else if lower.contains("bell") {
        "🔔"
    } else {
        "🎵"
    }
}

fn localized_seed_label(seed: &OfflineSoundSeed, lang: &str) -> &'static str {
    match lang {
        "he" => seed.he,
        "ru" => seed.ru,
        _ => seed.en,
    }
}

fn localized_seed_hint(seed: &OfflineSoundSeed, lang: &str) -> &'static str {
    match lang {
        "he" => seed.hint_he,
        "ru" => seed.hint_ru,
        _ => seed.hint_en,
    }
}

/// Build an offline Tier 0 *"Guess the Sound"* quiz from installed `Sounds` Packs (with graceful
/// fallback to 4 bundled animal/vehicle rounds when fewer than 2 Sounds Packs exist).
pub fn build_sounds_quiz_pack(packs: &[PackSearchHit], lang: &str) -> FastPackPayload {
    let lang = normalize_canvas_lang(lang);
    let (title, subtitle, prompt_tpl, hint_generic) = match lang {
        "he" => (
            "נחשו את הקול",
            "הקשיבו לצליל ולחצו על התמונה הנכונה",
            "איזו תמונה מתאימה לקול הזה?",
            "הקשיבו שוב לקול ונסו לנחש!",
        ),
        "ru" => (
            "Угадай звук",
            "Послушай звук и нажми на картинку",
            "Кто или что издаёт этот звук?",
            "Послушай звук ещё раз и попробуй снова!",
        ),
        _ => (
            "Guess the Sound",
            "Listen closely and tap the match!",
            "Which one makes this sound?",
            "Tap Listen to hear the sound again!",
        ),
    };

    let valid_packs: Vec<&PackSearchHit> = packs
        .iter()
        .filter(|p| is_safe_slug(&p.canonical_id, 64) && check_family_safe(&p.title).is_ok())
        .take(6)
        .collect();

    let rounds = if valid_packs.len() >= 2 {
        let round_count = valid_packs.len().min(4);
        let choice_count = valid_packs.len().min(4);
        (0..round_count)
            .map(|ridx| {
                let target = valid_packs[ridx];
                let mut choices = Vec::with_capacity(choice_count);
                for offset in 0..choice_count {
                    let pick = valid_packs[(ridx + offset) % valid_packs.len()];
                    choices.push(ChoiceOption {
                        id: pick.canonical_id.clone(),
                        label: sanitize_text(&pick.title, 60),
                        sublabel: String::new(),
                        emoji: emoji_for_subject(&pick.canonical_id).to_string(),
                        image_uri: Some(format!("quack-asset://sounds/{}/thumb", pick.canonical_id)),
                        audio_cue: Some(format!("sound:{}", pick.canonical_id)),
                    });
                }
                // Rotate choices deterministically so the correct answer isn't always slot 0.
                if !choices.is_empty() {
                    let rot = (ridx + 1) % choices.len();
                    choices.rotate_left(rot);
                }
                let seed_hint = OFFLINE_SOUND_SEEDS
                    .iter()
                    .find(|s| s.id == target.canonical_id)
                    .map(|s| localized_seed_hint(s, lang))
                    .unwrap_or(hint_generic);
                QuizRound {
                    id: format!("round-{}", ridx + 1),
                    prompt: prompt_tpl.to_string(),
                    hint: seed_hint.to_string(),
                    audio_cue: Some(format!("sound:{}", target.canonical_id)),
                    image_uri: None,
                    choices,
                    correct_choice_id: target.canonical_id.clone(),
                }
            })
            .collect()
    } else {
        (0..4)
            .map(|ridx| {
                let target = &OFFLINE_SOUND_SEEDS[ridx];
                let mut choices: Vec<ChoiceOption> = (0..4)
                    .map(|cidx| {
                        let s = &OFFLINE_SOUND_SEEDS[(ridx + cidx) % 4];
                        ChoiceOption {
                            id: s.id.to_string(),
                            label: localized_seed_label(s, lang).to_string(),
                            sublabel: String::new(),
                            emoji: s.emoji.to_string(),
                            image_uri: None,
                            audio_cue: Some(format!("sound:{}", s.id)),
                        }
                    })
                    .collect();
                let rot = (ridx + 1) % choices.len();
                choices.rotate_left(rot);
                QuizRound {
                    id: format!("round-{}", ridx + 1),
                    prompt: prompt_tpl.to_string(),
                    hint: localized_seed_hint(target, lang).to_string(),
                    audio_cue: Some(format!("sound:{}", target.id)),
                    image_uri: None,
                    choices,
                    correct_choice_id: target.id.to_string(),
                }
            })
            .collect()
    };

    FastPackPayload::ChoiceQuiz(ChoiceQuizPack {
        title: title.to_string(),
        subtitle: subtitle.to_string(),
        lang: lang.to_string(),
        age_band: "early".to_string(),
        host_mode: "co_host".to_string(),
        character_id: Some("alfred".to_string()),
        rounds,
    })
}

/// Build an offline Tier 0 *"Sound Memory"* matching pairs board from installed `Sounds` Packs
/// (with graceful 4-pair offline fallback when fewer than 2 Sounds Packs exist).
pub fn build_sounds_memory_pack(packs: &[PackSearchHit], lang: &str) -> FastPackPayload {
    let lang = normalize_canvas_lang(lang);
    let (title, subtitle) = match lang {
        "he" => ("זיכרון קולות", "הפכו קלפים ומצאו את הזוגות!"),
        "ru" => ("Звуковая память", "Открывай карточки и найди пары!"),
        _ => ("Sound Memory", "Flip cards and find matching pairs!"),
    };

    let valid_packs: Vec<&PackSearchHit> = packs
        .iter()
        .filter(|p| is_safe_slug(&p.canonical_id, 64) && check_family_safe(&p.title).is_ok())
        .take(6)
        .collect();

    let pairs = if valid_packs.len() >= 3 {
        let count = if valid_packs.len() >= 6 { 6 } else { 3 };
        valid_packs
            .into_iter()
            .take(count)
            .map(|p| MemoryPair {
                id: p.canonical_id.clone(),
                label: sanitize_text(&p.title, 50),
                emoji: emoji_for_subject(&p.canonical_id).to_string(),
                image_uri: Some(format!("quack-asset://sounds/{}/thumb", p.canonical_id)),
                audio_cue: Some(format!("sound:{}", p.canonical_id)),
            })
            .collect()
    } else {
        OFFLINE_SOUND_SEEDS
            .iter()
            .take(4)
            .map(|s| MemoryPair {
                id: s.id.to_string(),
                label: localized_seed_label(s, lang).to_string(),
                emoji: s.emoji.to_string(),
                image_uri: None,
                audio_cue: Some(format!("sound:{}", s.id)),
            })
            .collect()
    };

    FastPackPayload::MemoryGrid(MemoryGridPack {
        title: title.to_string(),
        subtitle: subtitle.to_string(),
        lang: lang.to_string(),
        age_band: "early".to_string(),
        host_mode: "sfx_only".to_string(),
        character_id: Some("alfred".to_string()),
        pairs,
    })
}

/// Build the offline Tier 0 3-step interactive branching story (*"The Little Duck's Adventure"*)
/// in EN, HE, or RU.
pub fn build_default_story_pack(lang: &str) -> FastPackPayload {
    let lang = normalize_canvas_lang(lang);
    let (title, subtitle, scenes) = match lang {
        "he" => (
            "הרפתקת הברווזון הקטן",
            "בחרו לאן הברווזון ייצא היום",
            vec![
                StoryScene {
                    id: "start".into(),
                    heading: "בוקר של שמש בבריכה".into(),
                    body: "הברווזון הקטן מתעורר ושומע צחוק רך ברוח. הוא רוצה לצאת להרפתקה קטנה! לאן כדאי לו ללכת קודם?".into(),
                    emoji: "🦆".into(),
                    image_uri: None,
                    audio_cue: Some("sound:duck".into()),
                    choices: vec![
                        StoryChoice {
                            id: "pond".into(),
                            label: "לשחות אל אי החבצלות".into(),
                            emoji: "🪷".into(),
                            next_scene_id: Some("pond".into()),
                        },
                        StoryChoice {
                            id: "meadow".into(),
                            label: "לטייל באחו הפרחים".into(),
                            emoji: "🌼".into(),
                            next_scene_id: Some("meadow".into()),
                        },
                    ],
                },
                StoryScene {
                    id: "pond".into(),
                    heading: "אי החבצלות המנצנץ".into(),
                    body: "על עלה ירוק גדול יושבת צפרדע ידידותית שמנגנת מנגינה מצחיקה. הברווזון מוחא כנפיים בשמחה!".into(),
                    emoji: "🐸".into(),
                    image_uri: None,
                    audio_cue: Some("cheer".into()),
                    choices: vec![StoryChoice {
                        id: "home".into(),
                        label: "לחזור הביתה אל הכוכבים".into(),
                        emoji: "✨".into(),
                        next_scene_id: Some("ending".into()),
                    }],
                },
                StoryScene {
                    id: "meadow".into(),
                    heading: "אחו הפרחים הזהוב".into(),
                    body: "פרפר כחול מוביל את הברווזון אל גבעה שקטה שרואים ממנה את כל העננים הרכים בשמיים.".into(),
                    emoji: "🦋".into(),
                    image_uri: None,
                    audio_cue: Some("cheer".into()),
                    choices: vec![StoryChoice {
                        id: "home".into(),
                        label: "לחזור הביתה אל הכוכבים".into(),
                        emoji: "✨".into(),
                        next_scene_id: Some("ending".into()),
                    }],
                },
                StoryScene {
                    id: "ending".into(),
                    heading: "לילה רגוע ונעים".into(),
                    body: "הברווזון חוזר אל הקן החמים, מביט בכוכבים הזהובים ומחייך. איזה יום נפלא של הרפתקאות!".into(),
                    emoji: "🌙".into(),
                    image_uri: None,
                    audio_cue: Some("win".into()),
                    choices: vec![],
                },
            ],
        ),
        "ru" => (
            "Приключение маленького утёнка",
            "Выбери, куда утёнок отправится сегодня",
            vec![
                StoryScene {
                    id: "start".into(),
                    heading: "Солнечное утро у пруда".into(),
                    body: "Маленький утёнок проснулся и услышал весёлый ветерок. Он хочет отправиться в приключение! Куда пойдём сначала?".into(),
                    emoji: "🦆".into(),
                    image_uri: None,
                    audio_cue: Some("sound:duck".into()),
                    choices: vec![
                        StoryChoice {
                            id: "pond".into(),
                            label: "Поплыть к острову кувшинок".into(),
                            emoji: "🪷".into(),
                            next_scene_id: Some("pond".into()),
                        },
                        StoryChoice {
                            id: "meadow".into(),
                            label: "Погулять по цветочному лугу".into(),
                            emoji: "🌼".into(),
                            next_scene_id: Some("meadow".into()),
                        },
                    ],
                },
                StoryScene {
                    id: "pond".into(),
                    heading: "Остров кувшинок".into(),
                    body: "На большом зелёном листе сидит добрая лягушка и напевает весёлую песенку. Утёнок радостно хлопает крылышками!".into(),
                    emoji: "🐸".into(),
                    image_uri: None,
                    audio_cue: Some("cheer".into()),
                    choices: vec![StoryChoice {
                        id: "home".into(),
                        label: "Вернуться домой под звёзды".into(),
                        emoji: "✨".into(),
                        next_scene_id: Some("ending".into()),
                    }],
                },
                StoryScene {
                    id: "meadow".into(),
                    heading: "Золотой луг".into(),
                    body: "Голубая бабочка провожает утёнка на тихий холм, откуда видны пушистые белые облака.".into(),
                    emoji: "🦋".into(),
                    image_uri: None,
                    audio_cue: Some("cheer".into()),
                    choices: vec![StoryChoice {
                        id: "home".into(),
                        label: "Вернуться домой под звёзды".into(),
                        emoji: "✨".into(),
                        next_scene_id: Some("ending".into()),
                    }],
                },
                StoryScene {
                    id: "ending".into(),
                    heading: "Уютный вечер".into(),
                    body: "Утёнок возвращается в тёплое гнёздышко, смотрит на золотые звёзды и улыбается. Какой чудесный день!".into(),
                    emoji: "🌙".into(),
                    image_uri: None,
                    audio_cue: Some("win".into()),
                    choices: vec![],
                },
            ],
        ),
        _ => (
            "The Little Duck's Adventure",
            "Choose where the little duck goes next",
            vec![
                StoryScene {
                    id: "start".into(),
                    heading: "A Sunny Morning by the Pond".into(),
                    body: "The little duck wakes up and hears a gentle breeze whispering through the reeds. Where should our adventure begin?".into(),
                    emoji: "🦆".into(),
                    image_uri: None,
                    audio_cue: Some("sound:duck".into()),
                    choices: vec![
                        StoryChoice {
                            id: "pond".into(),
                            label: "Swim to Lily Pad Island".into(),
                            emoji: "🪷".into(),
                            next_scene_id: Some("pond".into()),
                        },
                        StoryChoice {
                            id: "meadow".into(),
                            label: "Explore the Golden Meadow".into(),
                            emoji: "🌼".into(),
                            next_scene_id: Some("meadow".into()),
                        },
                    ],
                },
                StoryScene {
                    id: "pond".into(),
                    heading: "Sparkling Lily Pad Island".into(),
                    body: "A friendly green frog taps out a playful rhythm on a giant lily pad. The little duck splashes happily along!".into(),
                    emoji: "🐸".into(),
                    image_uri: None,
                    audio_cue: Some("cheer".into()),
                    choices: vec![StoryChoice {
                        id: "home".into(),
                        label: "Sail Home Under the Stars".into(),
                        emoji: "✨".into(),
                        next_scene_id: Some("ending".into()),
                    }],
                },
                StoryScene {
                    id: "meadow".into(),
                    heading: "The Golden Flower Meadow".into(),
                    body: "A bright blue butterfly guides the little duck up a soft hill where fluffy clouds drift like sailboats.".into(),
                    emoji: "🦋".into(),
                    image_uri: None,
                    audio_cue: Some("cheer".into()),
                    choices: vec![StoryChoice {
                        id: "home".into(),
                        label: "Walk Home Under the Stars".into(),
                        emoji: "✨".into(),
                        next_scene_id: Some("ending".into()),
                    }],
                },
                StoryScene {
                    id: "ending".into(),
                    heading: "Cozy Starlight Nest".into(),
                    body: "Back in its warm nest, the little duck gazes at the golden stars and smiles. What a wonderful adventure!".into(),
                    emoji: "🌙".into(),
                    image_uri: None,
                    audio_cue: Some("win".into()),
                    choices: vec![],
                },
            ],
        ),
    };

    FastPackPayload::SpotlightStory(SpotlightStoryPack {
        title: title.to_string(),
        subtitle: subtitle.to_string(),
        lang: lang.to_string(),
        age_band: "early".to_string(),
        host_mode: "voice_primary".to_string(),
        character_id: Some("alfred".to_string()),
        scenes,
    })
}

/// Default offline kitchen step-by-step recipe pack rendered via `cooking-guide.html`.
pub fn build_default_cooking_pack(lang: &str) -> FastPackPayload {
    let lang = normalize_canvas_lang(lang);
    let (title, subtitle, ingredients, steps) = match lang {
        "he" => (
            "פנקייק משפחתי מהיר",
            "מדריך בישול שלב-אחר-שלב",
            vec![
                "כוס קמח".into(),
                "כוס חלב".into(),
                "ביצה אחת".into(),
                "כפית אבקת אפייה".into(),
            ],
            vec![
                CookingStep {
                    id: "mix".into(),
                    heading: "ערבוב הבלילה".into(),
                    body: "מערבבים בקערה קמח, אבקת אפייה, חלב וביצה עד למרקם חלק.".into(),
                    emoji: "🥣".into(),
                    timer_secs: None,
                    timer_label: None,
                    image_uri: None,
                    audio_cue: Some("whoosh".into()),
                },
                CookingStep {
                    id: "cook".into(),
                    heading: "טיגון במחבת".into(),
                    body: "יוצקים למחבת חמה ומטגנים 2 דקות מכל צד עד להזהבה.".into(),
                    emoji: "🥞".into(),
                    timer_secs: Some(120),
                    timer_label: Some("פנקייק".into()),
                    image_uri: None,
                    audio_cue: None,
                },
            ],
        ),
        "ru" => (
            "Домашние панкейки",
            "Пошаговый рецепт для кухни",
            vec![
                "1 стакан муки".into(),
                "1 стакан молока".into(),
                "1 яйцо".into(),
                "1 ч. л. разрыхлителя".into(),
            ],
            vec![
                CookingStep {
                    id: "mix".into(),
                    heading: "Смешайте тесто".into(),
                    body: "Смешайте муку, разрыхлитель, молоко и яйцо до гладкого теста.".into(),
                    emoji: "🥣".into(),
                    timer_secs: None,
                    timer_label: None,
                    image_uri: None,
                    audio_cue: Some("whoosh".into()),
                },
                CookingStep {
                    id: "cook".into(),
                    heading: "Обжарьте по 2 минуты".into(),
                    body: "Выпекайте на разогретой сковороде 2 минуты до золотистого цвета.".into(),
                    emoji: "🥞".into(),
                    timer_secs: Some(120),
                    timer_label: Some("Панкейки".into()),
                    image_uri: None,
                    audio_cue: None,
                },
            ],
        ),
        _ => (
            "Cozy Morning Pancakes",
            "Hands-free kitchen step guide",
            vec![
                "1 cup flour".into(),
                "1 cup milk".into(),
                "1 egg".into(),
                "1 tsp baking powder".into(),
            ],
            vec![
                CookingStep {
                    id: "mix".into(),
                    heading: "Whisk the batter".into(),
                    body: "Combine flour, baking powder, milk, and egg until smooth with small bubbles.".into(),
                    emoji: "🥣".into(),
                    timer_secs: None,
                    timer_label: None,
                    image_uri: None,
                    audio_cue: Some("whoosh".into()),
                },
                CookingStep {
                    id: "cook".into(),
                    heading: "Griddle side one".into(),
                    body: "Pour 1/4 cup batter onto warm skillet and cook 2 minutes until bubbles pop.".into(),
                    emoji: "🥞".into(),
                    timer_secs: Some(120),
                    timer_label: Some("Pancakes".into()),
                    image_uri: None,
                    audio_cue: None,
                },
                CookingStep {
                    id: "flip".into(),
                    heading: "Flip & finish".into(),
                    body: "Flip gently and cook 1 more minute until golden brown. Serve warm!".into(),
                    emoji: "🍯".into(),
                    timer_secs: Some(60),
                    timer_label: Some("Finish pancakes".into()),
                    image_uri: None,
                    audio_cue: None,
                },
            ],
        ),
    };

    FastPackPayload::CookingGuide(CookingGuidePack {
        title: title.to_string(),
        subtitle: subtitle.to_string(),
        lang: lang.to_string(),
        age_band: "older".to_string(),
        host_mode: "co_host".to_string(),
        character_id: Some("alfred".to_string()),
        ingredients,
        steps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_sound_hit(id: &str, title: &str) -> PackSearchHit {
        PackSearchHit {
            canonical_id: id.into(),
            subject: id.into(),
            title: title.into(),
            category: "animals".into(),
            qualifier: None,
            variant_labels: Vec::new(),
            duration_ms: 2_000,
            play_count: 1,
            created_at_unix: 1,
            local_cached: true,
            archived: false,
            generated: false,
            pinned: true,
            size_bytes: 100_000,
            last_played_at: 1,
            local_path: Some(format!("packs/{id}")),
            thumb_path: Some(format!("packs/{id}/thumb.jpg")),
            archive_uri: None,
            visual_format: "jpeg".into(),
            audio_format: "wav".into(),
        }
    }

    #[test]
    fn sounds_bridge_builds_valid_quiz_and_memory_with_real_and_empty_packs() {
        let hits = vec![
            sample_sound_hit("duck", "Duck"),
            sample_sound_hit("lion", "Lion"),
            sample_sound_hit("dump-truck", "Dump Truck"),
            sample_sound_hit("jet", "Jet Plane"),
        ];
        let quiz = build_sounds_quiz_pack(&hits, "en");
        validate_fast_pack(&quiz).expect("real sounds quiz valid");
        let quiz_html = render_template_html(&quiz).expect("quiz html renders");
        assert!(quiz_html.contains("quack-asset://sounds/duck/thumb"));
        assert!(quiz_html.contains("default-src 'none'"));

        let mem = build_sounds_memory_pack(&hits, "he");
        validate_fast_pack(&mem).expect("real sounds memory valid");
        let mem_html = render_template_html(&mem).expect("memory html renders");
        assert!(mem_html.contains("dir=\"rtl\""));

        let fallback_quiz = build_sounds_quiz_pack(&[], "ru");
        validate_fast_pack(&fallback_quiz).expect("fallback quiz valid");
        let fallback_mem = build_sounds_memory_pack(&[], "en");
        validate_fast_pack(&fallback_mem).expect("fallback memory valid");

        for lang in ["en", "he", "ru"] {
            let story = build_default_story_pack(lang);
            validate_fast_pack(&story).expect("default story valid");
            let html = render_template_html(&story).expect("story html renders");
            assert!(html.len() <= MAX_CANVAS_HTML_BYTES);
        }
    }

    #[test]
    fn fast_pack_validation_enforces_bounds_uri_and_family_safe() {
        let mut pack = match build_sounds_quiz_pack(&[], "en") {
            FastPackPayload::ChoiceQuiz(q) => q,
            _ => unreachable!(),
        };
        // Reject script-breakout attempt cleanly by escaping in HTML output.
        pack.title = "Fun </script><script>alert(1)</script> Quiz".into();
        let rendered = render_template_html(&FastPackPayload::ChoiceQuiz(pack.clone()))
            .expect("safe title with angle brackets escapes cleanly");
        assert!(!rendered.contains("</script><script>alert(1)"));
        assert!(rendered.contains("\\u003c/script\\u003e"));

        // Reject external image URI.
        let mut bad_uri = pack.clone();
        bad_uri.rounds[0].choices[0].image_uri = Some("https://evil.example/a.png".into());
        assert!(validate_fast_pack(&FastPackPayload::ChoiceQuiz(bad_uri)).is_err());

        // Reject path traversal in quack-asset URI.
        let mut trav = pack.clone();
        trav.rounds[0].choices[0].image_uri = Some("quack-asset://sounds/../etc/passwd".into());
        assert!(validate_fast_pack(&FastPackPayload::ChoiceQuiz(trav)).is_err());

        // Reject family-unsafe text.
        let mut unsafe_pack = pack.clone();
        unsafe_pack.rounds[0].prompt = "Show graphic violence and gore".into();
        let err = validate_fast_pack(&FastPackPayload::ChoiceQuiz(unsafe_pack)).unwrap_err();
        assert!(err.contains("family_unsafe"));

        // Reject > 12 rounds.
        let mut too_many = pack.clone();
        too_many.rounds = (0..13)
            .map(|i| {
                let mut r = pack.rounds[0].clone();
                r.id = format!("r-{i}");
                r
            })
            .collect();
        assert!(validate_fast_pack(&FastPackPayload::ChoiceQuiz(too_many)).is_err());
    }

    #[test]
    fn creative_html_sanitizer_enforces_cap_strips_base_blocks_external_and_unsafe() {
        let ok = CreativeCanvasPayload {
            title: "Solar System".into(),
            narration_summary: "Tap a planet to learn about it.".into(),
            lang: "en".into(),
            commands: vec![],
            html: "<base href=\"x\"><meta http-equiv=\"refresh\" content=\"0;url=y\"><div class=\"q-app\"><h1>Mars</h1></div>".into(),
        };
        let wrapped = sanitize_and_wrap_creative_html(&ok).expect("valid creative html wraps");
        assert!(wrapped.contains("default-src 'none'"));
        assert!(!wrapped.to_ascii_lowercase().contains("<base "));
        assert!(!wrapped.to_ascii_lowercase().contains("http-equiv=\"refresh\""));
        assert!(wrapped.contains("window.quack"));

        // Reject > 128 KiB.
        let huge = CreativeCanvasPayload {
            title: "Huge".into(),
            narration_summary: String::new(),
            lang: "en".into(),
            commands: vec![],
            html: "a".repeat(MAX_CANVAS_HTML_BYTES + 1),
        };
        assert!(sanitize_and_wrap_creative_html(&huge).is_err());

        // Reject external https URL.
        let external = CreativeCanvasPayload {
            title: "Ext".into(),
            narration_summary: String::new(),
            lang: "en".into(),
            commands: vec![],
            html: "<img src=\"https://example.com/x.png\">".into(),
        };
        assert!(sanitize_and_wrap_creative_html(&external).is_err());

        // Reject javascript: URI.
        let js_uri = CreativeCanvasPayload {
            title: "Js".into(),
            narration_summary: String::new(),
            lang: "en".into(),
            commands: vec![],
            html: "<a href=\"javascript:alert(1)\">tap</a>".into(),
        };
        assert!(sanitize_and_wrap_creative_html(&js_uri).is_err());

        // Reject unsafe text.
        let unsafe_html = CreativeCanvasPayload {
            title: "Safe".into(),
            narration_summary: String::new(),
            lang: "en".into(),
            commands: vec![],
            html: "<p>This depicts murder and torture</p>".into(),
        };
        assert!(sanitize_and_wrap_creative_html(&unsafe_html)
            .unwrap_err()
            .contains("family_unsafe"));
    }

    #[test]
    fn emoji_xss_uppercase_asset_uri_and_hardened_csp_are_enforced() {
        assert!(CANVAS_CSP.contains("base-uri 'none'"));
        assert!(CANVAS_CSP.contains("form-action 'none'"));
        assert!(CANVAS_CSP.contains("object-src 'none'"));

        let mut quiz = match build_sounds_quiz_pack(&[], "en") {
            FastPackPayload::ChoiceQuiz(q) => q,
            _ => unreachable!(),
        };
        quiz.rounds[0].choices[0].emoji = "<img src=x>".into();
        let err = validate_fast_pack(&FastPackPayload::ChoiceQuiz(quiz)).unwrap_err();
        assert!(err.contains("disallowed characters"), "{err}");

        let mut mem = match build_sounds_memory_pack(&[], "en") {
            FastPackPayload::MemoryGrid(m) => m,
            _ => unreachable!(),
        };
        mem.pairs[0].emoji = "<svg onload=x>".into();
        assert!(validate_fast_pack(&FastPackPayload::MemoryGrid(mem)).is_err());

        let upper_trav = CreativeCanvasPayload {
            title: "Upper".into(),
            narration_summary: String::new(),
            lang: "en".into(),
            commands: vec![],
            html: "<img src=\"QUACK-ASSET://sounds/../etc/passwd\">".into(),
        };
        assert!(sanitize_and_wrap_creative_html(&upper_trav).is_err());
    }

    #[test]
    fn cooking_guide_template_validates_renders_offline_and_rejects_xss() {
        for lang in ["en", "he", "ru"] {
            let pack = build_default_cooking_pack(lang);
            validate_fast_pack(&pack).unwrap();
            let html = render_template_html(&pack).unwrap();
            assert!(html.len() <= MAX_CANVAS_HTML_BYTES);
            assert!(html.contains("cooking_guide"));
            assert!(!html.contains("https://"));
        }

        let mut bad = match build_default_cooking_pack("en") {
            FastPackPayload::CookingGuide(p) => p,
            _ => unreachable!(),
        };
        bad.steps[0].emoji = "<script>alert(1)</script>".into();
        assert!(validate_fast_pack(&FastPackPayload::CookingGuide(bad)).is_err());
    }

    #[test]
    fn is_safe_slug_rejects_padded_whitespace_and_control_chars() {
        assert!(is_safe_slug("brush-teeth_1", 64));
        assert!(!is_safe_slug(" brush-teeth", 64));
        assert!(!is_safe_slug("brush-teeth ", 64));
        assert!(!is_safe_slug("\tbrush-teeth\n", 64));
        assert!(!is_safe_slug("", 64));
        assert!(!is_safe_slug("../escape", 64));
        assert!(!is_safe_slug("Upper", 64));
    }
}
