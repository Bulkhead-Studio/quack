// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Built-in Tier 0/1 Mint HTML/JS mini-game templates, `sounds_bridge`, and Creative HTML sanitizer.

use std::collections::HashSet;
use std::hash::{BuildHasher, RandomState};
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::pack_index::PackSearchHit;
use crate::policy::{check_family_safe, sanitize_text};
use crate::state::SoundPackEntry;

/// Hard cap (128 KiB) on any rendered or creative HTML Canvas payload.
pub const MAX_CANVAS_HTML_BYTES: usize = 128 * 1024;

/// Strict offline sandbox CSP enforced on every Canvas document (Tier 0, 1, and 2).
pub const CANVAS_CSP: &str = "default-src 'none'; base-uri 'none'; form-action 'none'; object-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src 'self' data: quack-asset:; media-src 'self' data: quack-asset:; font-src 'self' data: quack-asset:;";

/// Shared Quack palette stylesheet embedded into every Canvas document.
pub const QUACK_BASE_CSS: &str = include_str!("../assets/canvas/quack-base.css");

/// Shared `window.quack` bidirectional bridge shim embedded into every Canvas document.
pub const QUACK_BRIDGE_JS: &str = include_str!("../assets/canvas/quack-bridge.js");

const CHOICE_QUIZ_TEMPLATE_HTML: &str = include_str!("../assets/canvas/choice-quiz.html");
const MEMORY_GRID_TEMPLATE_HTML: &str = include_str!("../assets/canvas/memory-grid.html");
const SPOTLIGHT_STORY_TEMPLATE_HTML: &str = include_str!("../assets/canvas/spotlight-story.html");
const BOARD_TEMPLATE_HTML: &str = include_str!("../assets/canvas/board.html");

/// Supported pre-tested offline Mint HTML mini-game templates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TemplateKind {
    ChoiceQuiz,
    MemoryGrid,
    SpotlightStory,
    Board,
}

impl TemplateKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChoiceQuiz => "choice_quiz",
            Self::MemoryGrid => "memory_grid",
            Self::SpotlightStory => "spotlight_story",
            Self::Board => "board",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "choice_quiz" | "choice-quiz" | "quiz" | "sounds_quiz" => Some(Self::ChoiceQuiz),
            "memory_grid" | "memory-grid" | "memory" | "matching" => Some(Self::MemoryGrid),
            "spotlight_story" | "spotlight-story" | "story" | "storytime" => {
                Some(Self::SpotlightStory)
            }
            "board" => Some(Self::Board),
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

/// Unified tagged Fast-Path payload rendered into one of Quack's pre-tested Mint HTML templates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "template_kind", rename_all = "snake_case")]
pub enum FastPackPayload {
    ChoiceQuiz(ChoiceQuizPack),
    MemoryGrid(MemoryGridPack),
    SpotlightStory(SpotlightStoryPack),
    Board(crate::board::BoardDoc),
}

impl FastPackPayload {
    pub fn template_kind(&self) -> TemplateKind {
        match self {
            Self::ChoiceQuiz(_) => TemplateKind::ChoiceQuiz,
            Self::MemoryGrid(_) => TemplateKind::MemoryGrid,
            Self::SpotlightStory(_) => TemplateKind::SpotlightStory,
            Self::Board(_) => TemplateKind::Board,
        }
    }

    pub fn title(&self) -> &str {
        match self {
            Self::ChoiceQuiz(p) => &p.title,
            Self::MemoryGrid(p) => &p.title,
            Self::SpotlightStory(p) => &p.title,
            Self::Board(p) => &p.title,
        }
    }

    pub fn set_title(&mut self, title: String) {
        match self {
            Self::ChoiceQuiz(p) => p.title = title,
            Self::MemoryGrid(p) => p.title = title,
            Self::SpotlightStory(p) => p.title = title,
            Self::Board(p) => p.title = title,
        }
    }

    pub fn subtitle(&self) -> &str {
        match self {
            Self::ChoiceQuiz(p) => &p.subtitle,
            Self::MemoryGrid(p) => &p.subtitle,
            Self::SpotlightStory(p) => &p.subtitle,
            Self::Board(p) => &p.subtitle,
        }
    }

    pub fn lang(&self) -> &str {
        match self {
            Self::ChoiceQuiz(p) => &p.lang,
            Self::MemoryGrid(p) => &p.lang,
            Self::SpotlightStory(p) => &p.lang,
            Self::Board(p) => &p.lang,
        }
    }

    pub fn host_mode(&self) -> &str {
        match self {
            Self::ChoiceQuiz(p) => &p.host_mode,
            Self::MemoryGrid(p) => &p.host_mode,
            Self::SpotlightStory(p) => &p.host_mode,
            Self::Board(_) => "sfx_only",
        }
    }

    pub fn character_id(&self) -> Option<&str> {
        match self {
            Self::ChoiceQuiz(p) => p.character_id.as_deref(),
            Self::MemoryGrid(p) => p.character_id.as_deref(),
            Self::SpotlightStory(p) => p.character_id.as_deref(),
            Self::Board(_) => None,
        }
    }

    pub fn set_character_id(&mut self, character_id: Option<String>) {
        match self {
            Self::ChoiceQuiz(p) => p.character_id = character_id,
            Self::MemoryGrid(p) => p.character_id = character_id,
            Self::SpotlightStory(p) => p.character_id = character_id,
            Self::Board(_) => {}
        }
    }

    pub fn total_steps(&self) -> u32 {
        match self {
            Self::ChoiceQuiz(p) => p.rounds.len() as u32,
            Self::MemoryGrid(p) => p.pairs.len() as u32,
            Self::SpotlightStory(p) => p.scenes.len() as u32,
            Self::Board(p) => p.steps.len() as u32,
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
                    description: "Flip one numbered card by 0-based index.".into(),
                    args: Some(serde_json::json!({ "index": "integer" })),
                },
                CanvasCommandSpec {
                    name: "hint_pair".into(),
                    description: "Suggest a card to remember.".into(),
                    args: None,
                },
                CanvasCommandSpec {
                    name: "replay_sound".into(),
                    description: "Replay the last face-up card if it has a sound.".into(),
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
                    description: "Continue when the scene has at most one path.".into(),
                    args: None,
                },
                CanvasCommandSpec {
                    name: "replay_sound".into(),
                    description: "Replay the current scene's sound if available.".into(),
                    args: None,
                },
                CanvasCommandSpec {
                    name: "restart".into(),
                    description: "Start the story from the beginning.".into(),
                    args: None,
                },
            ],
            Self::Board(_) => [
                "check",
                "uncheck",
                "next_step",
                "prev_step",
                "goto_step",
                "scale",
                "units",
                "start_timer",
                "pause_timer",
                "resume_timer",
                "cancel_timer",
                "stay_on",
                "board_patch",
            ]
            .into_iter()
            .map(|name| CanvasCommandSpec {
                name: name.into(),
                description: name.replace('_', " "),
                args: None,
            })
            .collect(),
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

pub(crate) fn default_lang() -> String {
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
/// `tick`, `whoosh`, a musical pattern, or `sound:<slug>`).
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
    if musical_clue(trimmed).is_some() {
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

pub(crate) fn validate_text_field(field: &str, value: &str, min_chars: usize, max_chars: usize) -> Result<(), String> {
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

pub(crate) fn validate_common_meta(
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
        FastPackPayload::Board(doc) => doc.validate(),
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
        TemplateKind::Board => BOARD_TEMPLATE_HTML,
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
<body data-creative>\n\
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

// A locally cached row can be a seed, an evicted directory, or stale after
// an upgrade. Use the same contained manifest paths as the playback catalog.
pub(crate) fn playable_game_pack(id: &str, directory: &str) -> Option<SoundPackEntry> {
    if !is_safe_slug(id, 64) || directory.is_empty() {
        return None;
    }
    let entry = SoundPackEntry::from_pack_dir(Path::new(directory)).ok()?;
    if entry.id != id {
        return None;
    }
    let playable = entry.takes.iter().any(|take| {
        let Ok(file) = std::fs::File::open(&take.path) else {
            return false;
        };
        let limit = crate::cloud_media::MAX_AUDIO_BODY_BYTES;
        if !file
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() <= limit as u64)
        {
            return false;
        }
        let mut bytes = Vec::new();
        if file.take(limit as u64 + 1).read_to_end(&mut bytes).is_err() || bytes.len() > limit {
            return false;
        }
        let Ok(info) = crate::sounds_pipeline::validate_audio_bytes(&bytes) else {
            return false;
        };
        // The native player selects PCM by extension and otherwise requires
        // Ogg Opus/Vorbis. A header-only Ogg has no sound to guess.
        if Path::new(&take.path)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("wav"))
        {
            return info.format == "wav";
        }
        if !bytes.starts_with(b"OggS") {
            return false;
        }
        let payload = &bytes[27 + usize::from(bytes[26])..];
        (payload.starts_with(b"OpusHead") || payload.starts_with(b"\x01vorbis"))
            && payload.windows(4).any(|w| w == b"OggS")
    });
    playable.then_some(entry)
}

fn installed_sounds(
    packs: &[PackSearchHit],
    lang: &str,
    animals: bool,
    limit: usize,
) -> Vec<MemoryPair> {
    let mut seen = HashSet::new();
    let mut labels = HashSet::new();
    packs
        .iter()
        .filter(|p| {
            p.local_cached
                && (!animals || p.category == "animals")
                && check_family_safe(&p.title).is_ok()
        })
        .filter_map(|hit| {
            let id = &hit.canonical_id;
            let entry = playable_game_pack(id, hit.local_path.as_deref()?)?;
            if animals && entry.category.as_deref().is_some_and(|c| c != "animals") {
                return None;
            }
            let label = sanitize_text(&entry.title_for_lang(lang), 60);
            let key = crate::pack_index::normalize_exact_phrase(&label);
            if key.is_empty()
                || check_family_safe(&label).is_err()
                || !seen.insert(id)
                || !labels.insert(key)
            {
                return None;
            }
            Some(MemoryPair {
                id: id.clone(),
                label,
                emoji: emoji_for_subject(id).into(),
                image_uri: hit
                    .thumb_path
                    .as_ref()
                    .filter(|p| Path::new(p).is_file())
                    .map(|_| format!("quack-asset://sounds/{id}/thumb")),
                audio_cue: Some(format!("sound:{id}")),
            })
        })
        .take(limit)
        .collect()
}

fn local<'a>(lang: &str, en: &'a str, he: &'a str, ru: &'a str) -> &'a str {
    match lang {
        "he" => he,
        "ru" => ru,
        _ => en,
    }
}

/// INVARIANT: The native cues have one through four notes in button order.
const MUSIC_PATTERNS: [(&str, &str, &str, &str); 4] = [
    ("tap", "Single beep", "צליל יחיד", "Один звук"),
    ("flip", "Quick pair", "זוג מהיר", "Два коротких звука"),
    ("correct", "Rising trio", "שלישייה עולה", "Три звука вверх"),
    (
        "win",
        "Four-note fanfare",
        "ארבעה צלילי ניצחון",
        "Четыре звука фанфар",
    ),
];

/// Only interpret “two notes” as a button number on this visible board.
pub(crate) fn is_counting_quiz(labels: &[&str]) -> bool {
    labels.len() == MUSIC_PATTERNS.len()
        && labels
            .iter()
            .zip(MUSIC_PATTERNS)
            .all(|(label, (_, en, he, ru))| [en, he, ru].contains(label))
}

/// A melody can be the question or feedback. Only the former must be
/// cancelled when a different question replaces the one on screen.
pub fn musical_clue(cue: &str) -> Option<&'static str> {
    let name = cue.strip_prefix("notes:")?;
    MUSIC_PATTERNS.iter().find(|p| p.0 == name).map(|p| p.0)
}

fn music_patterns(lang: &str) -> Vec<MemoryPair> {
    MUSIC_PATTERNS
        .into_iter()
        .enumerate()
        .map(|(i, (cue, en, he, ru))| MemoryPair {
            id: format!("pattern-{}", i + 1),
            label: local(lang, en, he, ru).into(),
            emoji: "🎵".into(),
            image_uri: None,
            audio_cue: Some(format!("notes:{cue}")),
        })
        .collect()
}

fn animal_hint(pair: &MemoryPair, lang: &str) -> String {
    match pair.id.as_str() {
        "duck" => local(
            lang,
            "It paddles on a pond.",
            "הוא שוחה בבריכה.",
            "Она плавает в пруду.",
        ),
        "lion" => local(
            lang,
            "The male has a mane.",
            "לזכר יש רעמה.",
            "У самца есть грива.",
        ),
        "elephant" => local(
            lang,
            "It drinks with a trunk.",
            "הוא שותה בעזרת חדק.",
            "Он пьёт с помощью хобота.",
        ),
        "cat" => local(
            lang,
            "It purrs when content.",
            "הוא מגרגר כשנעים לו.",
            "Он мурлычет от удовольствия.",
        ),
        "dog" => local(
            lang,
            "It wags its tail to greet you.",
            "הוא מכשכש בזנב כשהוא שמח.",
            "Она виляет хвостом при встрече.",
        ),
        "cow" => local(
            lang,
            "It gives us milk.",
            "היא נותנת לנו חלב.",
            "Она даёт нам молоко.",
        ),
        _ => {
            let first = pair
                .label
                .chars()
                .find(|c| c.is_alphanumeric())
                .unwrap_or_default();
            return match lang {
                "he" => format!("השם מתחיל באות {first}."),
                "ru" => format!("Первая буква — {first}."),
                _ => format!("The name starts with {first}."),
            };
        }
    }
    .into()
}

pub(crate) fn sound_opening(quiz: &ChoiceQuizPack) -> Option<(String, usize)> {
    let first = quiz.rounds.first()?;
    let slot = first
        .choices
        .iter()
        .position(|c| c.id == first.correct_choice_id)?;
    Some((first.correct_choice_id.clone(), slot))
}

/// Shuffle questions on both initial play and restart. Only animal names
/// move between buttons: in the counting game button N means N notes.
pub(crate) fn deal_sound_quiz(quiz: &mut ChoiceQuizPack, previous: Option<&(String, usize)>) {
    let count = quiz.rounds.len();
    if count < 2 {
        return;
    }
    let shuffle = RandomState::new();
    quiz.rounds
        .sort_by_cached_key(|r| shuffle.hash_one(&r.correct_choice_id));
    if previous.is_some_and(|(id, _)| quiz.rounds[0].correct_choice_id == *id) {
        quiz.rounds.swap(0, 1);
    }
    if !quiz.rounds[0]
        .audio_cue
        .as_deref()
        .is_some_and(|cue| cue.starts_with("sound:"))
    {
        return;
    }
    let mut slots: Vec<_> = (0..count).collect();
    slots.sort_by_cached_key(|slot| shuffle.hash_one(slot));
    if previous.is_some_and(|(_, slot)| slots[0] == *slot) {
        slots.swap(0, 1);
    }
    for (round, slot) in quiz.rounds.iter_mut().zip(slots) {
        round
            .choices
            .sort_by_cached_key(|c| shuffle.hash_one((&round.id, &c.id)));
        if let Some(i) = round
            .choices
            .iter()
            .position(|c| c.id == round.correct_choice_id)
            && slot < round.choices.len()
        {
            round.choices.swap(i, slot);
        }
    }
}

/// Build the picker activity. Explicit requests for animals use the fallible
/// variant so they cannot silently switch to music.
pub fn build_sounds_quiz_pack(packs: &[PackSearchHit], lang: &str) -> FastPackPayload {
    sounds_quiz(packs, lang, false, None).expect("picker has built-in musical patterns")
}

pub(crate) fn sounds_quiz(
    packs: &[PackSearchHit],
    lang: &str,
    animals_only: bool,
    previous: Option<&(String, usize)>,
) -> Result<FastPackPayload, String> {
    let lang = normalize_canvas_lang(lang);
    let mut sounds = installed_sounds(packs, lang, true, 4);
    let animals = sounds.len() >= 2;
    if !animals && animals_only {
        return Err(local(
            lang,
            "The animal quiz needs at least two installed animal sounds.",
            "לחידון החיות דרושים לפחות שני קולות של חיות מותקנים.",
            "Для викторины нужны как минимум два установленных звука животных.",
        )
        .into());
    }
    let (title, subtitle, prompt) = if animals {
        (
            local(lang, "Guess the Sound", "נחשו את הקול", "Угадай звук"),
            local(
                lang,
                "Listen, then say a name or number, or tap.",
                "הקשיבו, אמרו שם או מספר או לחצו על התשובה.",
                "Послушай и назови животное или номер либо нажми на ответ.",
            ),
            local(
                lang,
                "Which animal makes this sound?",
                "איזו חיה משמיעה את הקול הזה?",
                "Какое животное издаёт этот звук?",
            ),
        )
    } else {
        sounds = music_patterns(lang);
        (
            local(
                lang,
                "Musical Patterns",
                "דפוסים מוזיקליים",
                "Музыкальные узоры",
            ),
            local(
                lang,
                "Too few animal sounds. Listen and count the notes.",
                "עדיין אין מספיק קולות של חיות. ספרו את הצלילים.",
                "Пока мало звуков животных. Сосчитай ноты.",
            ),
            local(
                lang,
                "Which tune did you hear?",
                "איזו מנגינה שמעתם?",
                "Какая мелодия прозвучала?",
            ),
        )
    };
    let choices: Vec<_> = sounds
        .iter()
        .map(|p| ChoiceOption {
            id: p.id.clone(),
            label: p.label.clone(),
            sublabel: String::new(),
            emoji: p.emoji.clone(),
            image_uri: p.image_uri.clone(),
            audio_cue: None,
        })
        .collect();
    let rounds = sounds
        .iter()
        .enumerate()
        .map(|(idx, p)| QuizRound {
            id: format!("round-{}", idx + 1),
            prompt: prompt.into(),
            hint: if animals {
                animal_hint(p, lang)
            } else {
                local(
                    lang,
                    "Listen again and tap along with each note.",
                    "הקשיבו שוב והקישו עם כל צליל.",
                    "Послушай ещё раз и хлопни на каждую ноту.",
                )
                .into()
            },
            audio_cue: p.audio_cue.clone(),
            image_uri: None,
            choices: choices.clone(),
            correct_choice_id: p.id.clone(),
        })
        .collect();
    let mut quiz = ChoiceQuizPack {
        title: title.into(),
        subtitle: subtitle.into(),
        lang: lang.into(),
        age_band: "early".into(),
        host_mode: "co_host".into(),
        character_id: Some("alfred".into()),
        rounds,
    };
    deal_sound_quiz(&mut quiz, previous);
    Ok(FastPackPayload::ChoiceQuiz(quiz))
}

/// Deal only sounds with playable takes. The same named musical patterns
/// serve as an offline memory game when the library has fewer than two.
pub fn build_sounds_memory_pack(packs: &[PackSearchHit], lang: &str) -> FastPackPayload {
    let lang = normalize_canvas_lang(lang);
    let mut pairs = installed_sounds(packs, lang, false, 6);
    let title = if pairs.len() >= 2 {
        local(lang, "Sound Memory", "זיכרון קולות", "Звуковая память")
    } else {
        pairs = music_patterns(lang);
        local(
            lang,
            "Musical Memory",
            "זיכרון מוזיקלי",
            "Музыкальная память",
        )
    };
    FastPackPayload::MemoryGrid(MemoryGridPack {
        title: title.into(),
        subtitle: local(
            lang,
            "Say a card number or tap. Find matching sounds!",
            "אמרו מספר קלף או לחצו ומצאו זוגות של צלילים!",
            "Назови номер карточки или нажми на неё. Найди пары звуков!",
        )
        .into(),
        lang: lang.into(),
        age_band: "early".into(),
        host_mode: "sfx_only".into(),
        character_id: Some("alfred".into()),
        pairs,
    })
}

/// Build the offline Tier 0 3-step interactive branching story (*"The Little Duck's Adventure"*)
/// in EN, HE, or RU.
pub fn build_default_story_pack(lang: &str) -> FastPackPayload {
    let lang = normalize_canvas_lang(lang);
    let (title, subtitle, mut scenes) = match lang {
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
                    audio_cue: None,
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
                    audio_cue: None,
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
                    audio_cue: None,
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

    for scene in &mut scenes {
        let key = if scene.id == "start" {
            "story"
        } else {
            &scene.id
        };
        if let Some((text, _)) = crate::voice::prompts::game(lang, key) {
            scene.body = text.into();
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sounds_bridge_has_playable_musical_fallback_and_no_phantom_animals() {
        let hits = crate::pack_index::PackIndex::open_in_memory()
            .unwrap()
            .list_library(20)
            .unwrap();
        let quiz = build_sounds_quiz_pack(&hits, "en");
        let html = render_template_html(&quiz).unwrap();
        assert!(!html.contains("quack-asset://sounds/"));
        assert!(html.contains("default-src 'none'"));
        let FastPackPayload::ChoiceQuiz(q) = quiz else {
            panic!()
        };
        assert_eq!(q.title, "Musical Patterns");
        assert_eq!(q.rounds.len(), 4);
        for round in q.rounds {
            assert!(matches!(
                round.audio_cue.as_deref(),
                Some("notes:tap" | "notes:flip" | "notes:correct" | "notes:win")
            ));
            assert!(round.choices.iter().all(|c| c.audio_cue.is_none()));
        }
        let mem = build_sounds_memory_pack(&hits, "he");
        let mem_html = render_template_html(&mem).unwrap();
        assert!(mem_html.contains("dir=\"rtl\""));
        assert!(!mem_html.contains("sound:duck"));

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
