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

/// Look up a handcrafted, kid-friendly, zero-spoiler hint in EN, HE, or RU for any stock
/// animal, dinosaur/fantasy creature, vehicle, or instrument pack ID.
pub(crate) fn catalog_sound_hint(pack_id: &str, lang: &str) -> Option<&'static str> {
    let key = pack_id.trim().to_ascii_lowercase().replace('-', "_");
    let (en, he, ru) = match key.as_str() {
        // ---- Pets (11) ----
        "cat" => (
            "It has soft whiskers and purrs when it curls up for a cozy nap.",
            "יש לו שפם רך והוא מגרגר כשנעים לו להתכרבל.",
            "У него мягкие усы, и он сладко мурлычет, когда греется.",
        ),
        "dog" => (
            "It loves chasing a ball and wags its tail to greet you at the door.",
            "הוא אוהב לרדוף אחרי כדור ומכשכש בזנב כשחוזרים הביתה.",
            "Она любит бегать за мячом и весело виляет хвостом при встрече.",
        ),
        "rabbit" => (
            "It has long floppy ears, a puffy tail, and loves hopping toward crunchy carrots.",
            "יש לו אוזניים ארוכות וזנב פונפון והוא קופץ אל גזר פריך.",
            "У него длинные уши, пушистый хвостик, и он любит хрустеть морковкой.",
        ),
        "guinea_pig" => (
            "This round furry pet has no tail and loves munching fresh veggies.",
            "חיית מחמד עגלגלה ופרוותית בלי זנב שאוהבת לנשנש ירקות טריים.",
            "Этот пушистый пухленький питомец без хвоста обожает хрустеть свежими овощами.",
        ),
        "hamster" => (
            "It stuffs seeds into its chubby cheeks and loves running on a little wheel.",
            "הוא דוחס גרעינים ללחיים השמנמנות שלו ואוהב לרוץ בגלגל קטן.",
            "Он прячет зёрнышки за щёки и обожает бегать в маленьком колесе.",
        ),
        "ferret" => (
            "This long, slinky, playful pet loves tunneling through blankets and tubes.",
            "חיה ארוכה, גמישה ושובבה שאוהבת להשתחל בתוך שמיכות ומנהרות.",
            "Этот длинный и ловкий озорной зверёк обожает прятаться в пледах и трубах.",
        ),
        "cockatiel" => (
            "A cheerful whistling pet with rosy cheeks and a spiky yellow crest on its head.",
            "ציפור מחמד שורקנית עם לחיים ורודות וציצית צהובה על הראש.",
            "Весёлая свистящая птичка с румяными щёчками и жёлтым хохолком на голове.",
        ),
        "budgie" => (
            "A tiny bright-feathered chatterbox that loves sitting on a perch and swinging.",
            "ציפור צבעונית קטנטנה ופטפטנית שאוהבת להתנדנד על נדנדה.",
            "Маленькая яркая болтушка, которая любит качаться на жёрдочке.",
        ),
        "canary" => (
            "A sunny yellow songbird famous for singing sweet morning melodies.",
            "ציפור שיר צהובה ושמחה שמפורסמת במנגינות הבוקר המתוקות שלה.",
            "Солнечно-жёлтая певчая птичка, которая поёт нежные утренние трели.",
        ),
        "chinchilla" => (
            "This super-fluffy gray hopper has velvet-soft fur and takes dust baths.",
            "מכרסם אפור ורך כמו קטיפה שאוהב לעשות אמבטיות של חול דק.",
            "Этот пушистый серый зверёк с бархатным мехом любит купаться в мелком песке.",
        ),
        "portuguese_water_dog" => (
            "A curly-coated swimming buddy with webbed paws who once helped fishermen at sea.",
            "חבר מתולתל עם כפות שחייה שבעבר עזר לדייגים בלב הים.",
            "Кудрявый любитель плавать с перепонками на лапах, который помогал рыбакам.",
        ),
        // ---- Farm (19) ----
        "cow" => (
            "It grazes in green meadows and gives us fresh milk for breakfast.",
            "היא רועה באחו הירוק ונותנת לנו חלב טרי לארוחת הבוקר.",
            "Она пасётся на зелёном лугу и даёт нам вкусное молоко.",
        ),
        "bull" => (
            "A big, strong horned meadow giant with a deep voice and heavy hooves.",
            "ענק חווה חזק עם קרניים גדולות, פרסות כבדות וקול עמוק.",
            "Большой сильный рогатый великан с тяжёлыми копытами и грозным голосом.",
        ),
        "pig" => (
            "It has a curly tail, a round pink snout, and loves splashing in muddy puddles.",
            "יש לו זנב מסולסל, אף ורוד ועגול והוא אוהב להשתכשך בשלוליות בוץ.",
            "У неё хвостик крючком, розовый пятачок и огромная любовь к лужам.",
        ),
        "sheep" => (
            "It wears a thick, fluffy woolly coat that keeps us warm in winter.",
            "היא לובשת מעיל צמר עבה ורך שמחמם אותנו בחורף.",
            "На ней густая кудрявая шубка, из которой вяжут тёплые свитера.",
        ),
        "ram" => (
            "A woolly mountain climber crowned with big curled horns.",
            "מטפס הרים צמרירי עם קרניים גדולות ומסולסלות.",
            "Кудрявый горный смельчак с большими закрученными рогами.",
        ),
        "goat" => (
            "A nimble bearded climber with little horns that loves munching leaves and hay.",
            "מטפסת זריזה עם זקן קטן וקרניים שאוהבת לכרסם עלים וחציר.",
            "Ловкая бородатая непоседа с рожками, которая любит взбираться повыше.",
        ),
        "horse" => (
            "It has a flowing mane, strong hooves, and loves galloping across wide fields.",
            "יש לו רעמה מתנופפת ופרסות חזקות והוא אוהב לדהור בשדות פתוחים.",
            "У неё пышная грива и быстрые копыта — она обожает скакать по полю.",
        ),
        "donkey" => (
            "It has very long ears, a sturdy back, and loves carrying baskets down dusty paths.",
            "יש לו אוזניים ארוכות מאוד והוא עוזר לשאת סלים בשבילים.",
            "У него очень длинные уши, и он умеет носить тяжёлые корзины по тропинкам.",
        ),
        "mule" => (
            "A sturdy, sure-footed trail helper with long ears and strong hooves.",
            "עוזר חזק ויציב בטיולי הרים עם אוזניים ארוכות ופרסות חסונות.",
            "Выносливый и упрямый помощник на горных тропах с длинными ушами.",
        ),
        "chicken" => (
            "This feathered farm friend scratches in the yard and lays fresh eggs in a nest.",
            "חברת חווה מנוצה שמנקרת בחצר ומטילה ביצים טריות בקן.",
            "Пернатая жительница двора, которая клюёт зёрнышки и несёт яйца.",
        ),
        "rooster" => (
            "It sports a bright red comb and wakes up the whole farm at sunrise.",
            "יש לו כרבולת אדומה וגאה והוא מעיר את כל המשק בזריחה.",
            "У него яркий красный гребешок, и он будит всех на рассвете.",
        ),
        "chick" => (
            "A tiny, fluffy yellow hatchling that just popped out of an eggshell.",
            "קטנטן צהוב ופלומתי שזה עתה בקע מהביצה.",
            "Крошечный пушистый жёлтый малыш, который только что вылупился из яйца.",
        ),
        "duck" => (
            "It has orange webbed feet, shiny feathers, and loves paddling on a pond.",
            "יש לו רגלי שחייה כתומות והוא אוהב לשוט בשלווה בבריכה.",
            "У неё оранжевые лапки с перепонками, и она весело плавает в пруду.",
        ),
        "goose" => (
            "A big water bird with a long neck that flies in a V-shape across the sky.",
            "עוף מים גדול עם צוואר ארוך שעף בשמיים בצורת האות V.",
            "Крупная водоплавающая птица с длинной шеей, которая летает клином.",
        ),
        "turkey" => (
            "A plump farm bird that fans out its huge tail feathers like a colorful wheel.",
            "עוף חווה גדול שפורש את נוצות הזנב שלו כמו מניפה מרשימה.",
            "Важная дворовая птица, которая раскрывает хвост пышным веером.",
        ),
        "llama" => (
            "A tall woolly mountain traveler from South America with banana-shaped ears.",
            "מטיילת הרים צמרירית וגבוהה מדרום אמריקה עם אוזניים בצורת בננה.",
            "Высокая пушистая жительница гор Южной Америки с длинной шеей.",
        ),
        "alpaca" => (
            "A gentle, super-soft Andes cousin whose fleece makes cozy scarves.",
            "בת דודה עדינה ורכה מהרי האנדים שמהצמר שלה סורגים צעיפים חמים.",
            "Ласковая кудрявая красавица из Анд с невероятно мягкой шерстью.",
        ),
        "yak" => (
            "A shaggy, long-haired mountain giant built to stay warm in snowy peaks.",
            "ענק הרים שעיר עם פרווה ארוכה שמחממת אותו בפסגות המושלגות.",
            "Лохматый горный великан с длинной шерстью, не боящийся снежных вершин.",
        ),
        "water_buffalo" => (
            "A massive dark grazer with wide curved horns that loves cooling off in muddy rivers.",
            "ענק כהה עם קרניים קשתיות רחבות שאוהב להתקרר בנהרות.",
            "Могучий зверь с широкими изогнутыми рогами, любящий прохладные реки.",
        ),
        // ---- Wild / Safari (35) ----
        "lion" => (
            "The golden king of the savanna with a big fluffy mane around his face.",
            "מלך הסוואנה הזהוב שלזכר שלו יש רעמה גדולה ומפוארת.",
            "Золотистый царь саванны с огромной пушистой гривой.",
        ),
        "tiger" => (
            "A giant orange jungle prowler covered in bold black stripes.",
            "חתול ג'ונגל ענק בצבע כתום עם פסים שחורים בולטים.",
            "Огромный оранжевый житель джунглей в яркую чёрную полоску.",
        ),
        "leopard" => (
            "A spotted golden climber that loves lounging high up on tree branches.",
            "מטפס זהוב מנוקד שאוהב לנוח גבוה על ענפי העצים.",
            "Пятнистый ловкий хищник, который любит отдыхать высоко на ветках деревьев.",
        ),
        "snow_leopard" => (
            "A pale spotted mountain ghost with a thick fluffy tail that lives in icy peaks.",
            "מטפס הרים אפור-לבן ומנוקד עם זנב עבה שחי בפסגות קפואות.",
            "Дымчато-пятнистый житель высоких скал с длинным пушистым хвостом.",
        ),
        "cheetah" => (
            "The fastest runner on land, wearing dark tear stripes under its eyes.",
            "האצן הכי מהיר ביבשה, עם פסי דמעות שחורים מתחת לעיניים.",
            "Самый быстрый бегун на суше с чёрными полосками под глазами.",
        ),
        "jaguar" => (
            "A strong spotted rainforest swimmer with rosette spots on its golden coat.",
            "שחיין חזק מיערות הגשם עם חברבורות טבעתיות על פרוותו הזהובה.",
            "Сильный пятнистый житель тропических лесов, который отлично плавает.",
        ),
        "panther" => (
            "A sleek, midnight-black forest prowler with glowing eyes in the shadows.",
            "ציידת חלקה ושחורה כמו הלילה עם עיניים בורקות בין הצללים.",
            "Грациозная чёрная как ночь хищница с блестящими глазами.",
        ),
        "puma" => (
            "A tan-coated mountain leaper that can jump across rocky canyons.",
            "קופצת הרים בצבע חול שיכולה לזנק למרחקים אדירים בין סלעים.",
            "Гибкая песчано-рыжая охотница гор, умеющая делать огромные прыжки.",
        ),
        "elephant" => (
            "The biggest land animal, with giant flapping ears and a long trunk for spraying water.",
            "החיה הגדולה ביותר ביבשה, עם אוזניים ענקיות וחדק ארוך להשפרצת מים.",
            "Самое большое сухопутное животное с огромными ушами и длинным хоботом.",
        ),
        "giraffe" => (
            "The tallest animal in the world, nibbling leaves from the very top of tall trees.",
            "החיה הגבוהה ביותר בעולם שמלחכת עלים מצמרות העצים הגבוהים.",
            "Самое высокое животное в мире — достаёт листья с самых верхушек деревьев.",
        ),
        "zebra" => (
            "It looks like a wild pony wearing head-to-toe black and white pajamas.",
            "נראית כמו סוס בר שלובש פיג'מה של פסים שחורים ולבנים.",
            "Похожа на дикую лошадку в чёрно-белой полосатой пижаме.",
        ),
        "hippopotamus" => (
            "A huge gray river lover with a giant mouth that spends all day soaking in water.",
            "ענק אפור עם פה ענק שמבלה כמעט את כל היום טבול בנהר.",
            "Огромный серый великан с широченной пастью, который обожает сидеть в реке.",
        ),
        "rhinoceros" => (
            "A heavy armored savanna giant with a thick horn right on the tip of its nose.",
            "ענק משוריין וכבד מהסוואנה עם קרן עבה ממש על קצה האף.",
            "Тяжёлый толстокожий гигант саванны с крепким рогом прямо на носу.",
        ),
        "hyena" => (
            "A spotted savanna scavenger famous for a sound that resembles giggling.",
            "חיית סוואנה מנוקדת שמפורסמת בקול שמזכיר צחוק מתגלגל.",
            "Пятнистый житель саванны, чей голос очень похож на звонкий хохот.",
        ),
        "jackal" => (
            "A clever golden twilight wanderer with pointy ears that trots across warm hills.",
            "נודד זהוב וערמומי עם אוזניים מחודדות שמשוטט בשדות בין הערביים.",
            "Ловкий золотистый бродяга с острыми ушами, выходящий на прогулку в сумерках.",
        ),
        "monkey" => (
            "A cheeky tree swinger with a long tail that loves munching sweet bananas.",
            "מטפס עצים שובב עם זנב ארוך שאוהב מאוד לאכול בננות מתוקות.",
            "Озорная непоседа с длинным хвостом, которая ловко прыгает по лианам за бананами.",
        ),
        "chimpanzee" => (
            "A super-smart rainforest climber that uses twigs as tools to fish for snacks.",
            "מטפס יערות חכם במיוחד שמשתמש בענפים כמו כלים למצוא חטיפים.",
            "Очень умный житель джунглей, который умеет пользоваться веточками как инструментами.",
        ),
        "gorilla" => (
            "A gentle, broad-shouldered forest giant that sometimes drums on its chest.",
            "ענק יער עדין ורחב כתפיים שאוהב לפעמים לתופף על החזה.",
            "Могучий, но добрый великан джунглей, который умеет стучать себя в грудь.",
        ),
        "orangutan" => (
            "A shaggy bright-orange treetop acrobat with very long arms.",
            "לוליין צמרות כתום ושעיר עם זרועות ארוכות במיוחד.",
            "Рыжий лохматый житель верхушек деревьев с очень длинными руками.",
        ),
        "baboon" => (
            "A social troop traveler with a long snout that marches across rocky plains.",
            "מטייל חברותי בלהקות גדולות עם חרטום ארוך במישורים סלעיים.",
            "Общительный путешественник с длинной мордой, живущий большими стаями среди скал.",
        ),
        "gibbon" => (
            "A singing treetop gymnast that swings hand-over-hand faster than you can blink.",
            "לוליין צמרות מזמר שמתנדנד מענף לענף במהירות הבזק.",
            "Поющий акробат верхушек деревьев, летающий с ветки на ветку на длинных руках.",
        ),
        "lemur" => (
            "A big-eyed Madagascar climber with a long black-and-white striped tail.",
            "מטפס ממדגסקר עם עיניים גדולות וזנב ארוך מפוספס בשחור ולבן.",
            "Большеглазый житель Мадагаскара с длинным полосатым чёрно-белым хвостом.",
        ),
        "camel" => (
            "A desert traveler with big humps on its back and wide feet for walking on sand.",
            "נודד מדברי עם דבשת גדולה על הגב ורגליים רחבות להליכה בחול.",
            "Путешественник пустыни с горбами на спине, легко шагающий по горячему песку.",
        ),
        "buffalo" => (
            "A shaggy prairie giant with huge furry shoulders that roams in thundering herds.",
            "ענק ערבות שעיר עם כתפיים אדירות שנודד בעדרים גדולים.",
            "Мохнатый великан прерий с могучими плечами, гуляющий большими стадами.",
        ),
        "boar" => (
            "A bristly woodland sniffer with curved tusks that digs for roots and acorns.",
            "חיית יער זיפית עם חטים מעוקלים שאוהבת לחפור שורשים ובלוטים.",
            "Щетинистый лесной житель с клыками, который любит выкапывать жёлуди и корешки.",
        ),
        "panda" => (
            "A cuddly black-and-white bear that spends all day munching green bamboo.",
            "דוב שחור-לבן וחמוד שמבלה את כל היום בכרסום במבוק ירוק.",
            "Уютный чёрно-белый мишка, который весь день жуёт свежий бамбук.",
        ),
        "polar_bear" => (
            "A giant snowy-white Arctic swimmer with big furry paws built for the ice.",
            "שחיין ענק ולבן כשלג מהקוטב עם כפות פרוותיות להליכה על הקרח.",
            "Огромный снежно-белый пловец Арктики с большими лапами для прогулок по льду.",
        ),
        "kangaroo" => (
            "An Australian hopper with powerful back legs and a cozy pouch for its baby.",
            "קפצן מאוסטרליה עם רגליים חזקות וכיס חמים בבטן לגור הקטן.",
            "Австралийский прыгун с сильными лапами и тёплой сумкой на животе для малыша.",
        ),
        "koala" => (
            "A sleepy gray tree hugger from Australia with round fluffy ears that loves eucalyptus.",
            "מחבק עצים ישנוני ואפור מאוסטרליה עם אוזניים פרוותיות שאוהב אקליפטוס.",
            "Сонный серый пушистик с круглыми ушками из Австралии, обожающий эвкалипт.",
        ),
        "sloth" => (
            "The world's slowest mover — it hangs upside down from branches and naps all day.",
            "המטפס הכי איטי בעולם — תלוי הפוך על ענפים ומנמנם רוב היום.",
            "Самый неторопливый зверёк на свете — висит вниз головой на ветке и дремлет.",
        ),
        "meerkat" => (
            "A tiny desert lookout that stands straight up on its back toes to watch the sky.",
            "צופה מדברית קטנטנה שעומדת זקופה על קצות האצבעות כדי להשקיף סביב.",
            "Маленький дозорный пустыни, который встаёт столбиком на задние лапки.",
        ),
        "antelope" => (
            "A graceful long-legged leaper with slender horns racing across sunny plains.",
            "קופצת אצילית וארוכת רגליים עם קרניים דקות שדוהרת בערבות.",
            "Стройная быстроногая красавица с тонкими рогами, скачущая по равнине.",
        ),
        "anteater" => (
            "It has a super-long snout and a sticky tongue built for slurping tiny bugs.",
            "יש לו חרטום ארוך מאוד ולשון דביקה כדי ללקק חרקים זעירים.",
            "У него очень длинная мордочка и липкий язычок, чтобы ловить крошечных букашек.",
        ),
        "armadillo" => (
            "A little digger wearing a bumpy shell of armor that can curl up into a ball.",
            "חפרן קטן שלובש שריון לוחות ויכול להתגלגל ממש כמו כדור.",
            "Маленький землекоп в крепком панцире, умеющий сворачиваться в клубок.",
        ),
        "capybara" => (
            "The friendliest giant rodent on Earth — it loves relaxing in warm river pools.",
            "המכרסם הגדול והחברותי ביותר בעולם שאוהב להשתכשך במים.",
            "Самый дружелюбный крупный грызун на планете, обожающий отдыхать у воды.",
        ),
        // ---- Birds (29) ----
        "bird" => (
            "A feathered sky traveler that builds a cozy nest high in the branches.",
            "מעופפת קטנה עם נוצות שבונה קן חמים גבוה בין הענפים.",
            "Пернатая летунья, которая вьёт уютное гнёздышко высоко в ветвях.",
        ),
        "owl" => (
            "A wise nighttime flyer with huge round eyes that can turn its head almost all the way around.",
            "מעופף לילה חכם עם עיניים עגולות ענקיות שער כשהכוכבים מנצנצים.",
            "Мудрая ночная птица с огромными круглыми глазами, не спящая под звёздами.",
        ),
        "eagle" => (
            "A mighty high-soaring hunter with huge wings and super-sharp eyes.",
            "דואה אדיר גבוה בשמיים עם כנפיים ענקיות וראייה חדה במיוחד.",
            "Могучий парящий в небе охотник с огромными крыльями и зорким взглядом.",
        ),
        "bald_eagle" => (
            "A majestic dark-winged sky glider with snowy white head feathers and a bright yellow beak.",
            "עוף דורס מלכותי עם כנפיים כהות, נוצות ראש לבנות כשלג ומקור צהוב.",
            "Величественный небесный парящий гигант с белоснежной головой и жёлтым клювом.",
        ),
        "hawk" => (
            "A keen-eyed sky scout that circles high above fields on warm air currents.",
            "סייר שמיים חד-עין שחג גבוה מעל השדות בזרמי אוויר חמים.",
            "Зоркий небесный разведчик, плавно кружащий высоко над полями.",
        ),
        "falcon" => (
            "The fastest diver in the sky — it folds its wings and zooms like a jet.",
            "הצוללן המהיר ביותר בשמיים — מקפל כנפיים וטס כמו חץ.",
            "Самый быстрый ныряльщик в небе — складывает крылья и мчится стрелой.",
        ),
        "vulture" => (
            "A wide-winged desert glider that circles patiently high up in the hot sun.",
            "דואה מדברי רחב כנפיים שחג בסבלנות גבוה תחת השמש החמה.",
            "Ширококрылый паритель, который подолгу кружит высоко в горячем небе.",
        ),
        "crow" => (
            "A glossy jet-black clever thinker that loves shiny trinkets and city rooftops.",
            "חכם מבריק בצבע שחור פחם שאוהב חפצים נוצצים וגגות.",
            "Блестящая чёрная умница, которая любит блестящие вещицы и высокие крыши.",
        ),
        "raven" => (
            "A large, midnight-black mountain storyteller with glossy feathers and a deep voice.",
            "מעופף גדול ושחור כפחם בעל נוצות מבריקות וקול עמוק ומרשים.",
            "Крупная иссиня-чёрная мудрая птица с густым глубоким голосом.",
        ),
        "parrot" => (
            "A rainbow-feathered jungle talker with a curved beak that loves copying funny words.",
            "פטפטן צבעוני מהג'ונגל עם מקור מעוקל שאוהב לחקות מילים מצחיקות.",
            "Яркий разноцветный болтун с загнутым клювом, умеющий повторять слова.",
        ),
        "peacock" => (
            "A dazzling blue show-off that opens a giant sparkling tail covered in colorful eyespots.",
            "כוכב כחול וזוהר שפורש זנב מניפה ענק ומנצנץ עם עיניים צבעוניות.",
            "Ослепительно-синий красавец, раскрывающий огромный хвост с яркими глазками.",
        ),
        "flamingo" => (
            "A tall bright-pink wader that loves balancing peacefully on just one long leg.",
            "גבוה וורוד שאוהב לעמוד בשיווי משקל רגוע על רגל ארוכה אחת.",
            "Высокая ярко-розовая красавица, которая любит стоять на одной длинной ноге.",
        ),
        "penguin" => (
            "A tuxedo-wearing waddler from the icy south that slides on its belly and swims like a rocket.",
            "לובש טוקסידו שחור-לבן מהקרחונים שמחליק על הבטן ושוחה כמו טיל.",
            "Черно-белый житель снежных берегов, который скользит на животике и отлично плавает.",
        ),
        "ostrich" => (
            "The biggest bird on Earth — it can't fly, but its super-long legs run faster than a bike.",
            "העוף הגדול ביותר בעולם — לא עף, אבל רץ במהירות עצומה על רגליים ארוכות.",
            "Самая большая птица на свете: летать не умеет, но бегает быстрее велосипеда.",
        ),
        "seagull" => (
            "A white-and-gray beach glider that swoops over sandy waves looking for snacks.",
            "דואה לבן-אפור מעל גלי הים והחוף שמחפש חטיפים על החול.",
            "Бело-серая прибрежная летунья, кружащая над морскими волнами и пляжем.",
        ),
        "swan" => (
            "A snowy-white lake dancer with a graceful curved neck shaped like the letter S.",
            "רקדן אגמים לבן כשלג עם צוואר ארוך ואצילי בצורת האות S.",
            "Белоснежный житель озёр с изящной длинной шеей, изогнутой дугой.",
        ),
        "pigeon" => (
            "A friendly city park stroller with iridescent neck feathers that loves breadcrumbs.",
            "מטיילת חברותית בפארקים ובכיכרות עם נוצות צוואר מנצנצות.",
            "Дружелюбный житель городских площадей и парков, любящий крошки и зёрнышки.",
        ),
        "sparrow" => (
            "A tiny brown-feathered backyard hopper that chirps cheerfully in the bushes.",
            "קפצן חום וקטנטן בגינה שאוהב לצייץ בעליזות בין השיחים.",
            "Маленький шустрый коричневый прыгун, весело чирикающий в кустах у дома.",
        ),
        "woodpecker" => (
            "A forest drummer with a strong pointy beak that taps rhythms into tree trunks.",
            "מתופף היער עם מקור חזק וחד שמקיש מקצבים על גזעי עצים.",
            "Лесной барабанщик с крепким клювом, выстукивающий ритм по стволам деревьев.",
        ),
        "cuckoo" => (
            "A shy woodland singer famous for lending its two-note call to wooden wall clocks.",
            "זמרת יער ביישנית שמפורסמת בקריאה כפולה שמופיעה גם בשעוני קיר מעץ.",
            "Скрытная лесная певунья, чей двойной голос живёт в деревянных настенных часах.",
        ),
        "nightingale" => (
            "A small brown songster famous for filling quiet evenings with magical melodies.",
            "זמר קטן וחום שממלא את ערבי האביב במנגינות קסומות.",
            "Маленький неприметный певец, наполняющий тихие вечера волшебными трелями.",
        ),
        "kookaburra" => (
            "An Australian bush prankster whose morning chorus sounds just like hearty laughter.",
            "ליצן אוסטרלי מהיער ששירת הבוקר שלו נשמעת ממש כמו צחוק מתגלגל.",
            "Австралийский весельчак, чей утренний голос звучит точь-в-точь как звонкий смех.",
        ),
        "dove" => (
            "A gentle, soft-voiced symbol of peace that coos quietly from sunny branches.",
            "עוף עדין בעל קול רך ושלו שנחשב סמל השלום.",
            "Нежная тихая птица с мягким голосом, символ мира и спокойствия.",
        ),
        "cardinal" => (
            "A bright crimson-red garden visitor wearing a fancy pointed crest and black mask.",
            "אורח גינה אדום בוהק עם כרבולת מחודדת ומסיכה שחורה קטנה.",
            "Ярко-алый гость садов с заострённым хохолком и чёрной масочкой.",
        ),
        "blue_jay" => (
            "A bold sky-blue-and-white forest sentry with a spiky crest who loves acorns.",
            "שומר יער כחול-לבן ואמיץ עם ציצית שאוהב לאסוף בלוטים.",
            "Смелая небесно-голубая красавица с хохолком, обожающая прятать жёлуди.",
        ),
        "hummingbird" => (
            "A jewel-tiny flyer whose wings blur so fast it can hover backwards like a helicopter.",
            "מעופף זעיר ונוצץ שכנפיו רוטטות כל כך מהר שהוא מרחף באוויר כמו מסוק.",
            "Крошечная сверкающая летунья, способная зависать в воздухе у цветка как вертолёт.",
        ),
        "robin" => (
            "A cheerful garden friend with a warm orange-red breast that hops across dewy lawns.",
            "חבר גינה עליז עם חזה כתום-אדום שמקפץ על הדשא בבוקר.",
            "Весёлая садовая пичужка с тёплой рыже-красной грудкой.",
        ),
        "toucan" => (
            "A tropical rainforest clown sporting a gigantic, bright rainbow-colored beak.",
            "ליצן טרופי מיערות הגשם שמתהדר במקור ענק וצבעוני כמו קשת.",
            "Тропический красавец с огромным ярким разноцветным клювом.",
        ),
        "pelican" => (
            "A seaside fisher with a giant stretchy pouch under its beak for scooping fish.",
            "דייג ימי גדול עם שק נמתח ענק מתחת למקור לתפיסת דגים.",
            "Морской рыболов с огромным мешком под клювом для ловли рыбки.",
        ),
        // ---- Ocean (11) ----
        "whale" => (
            "The biggest creature in the ocean — it spouts water from the top of its head and sings deep songs.",
            "היצור הגדול ביותר באוקיינוס — משפריץ מזרקה מראש הגב ושר שירים עמוקים.",
            "Самое огромное существо в океане — пускает фонтаны воды и поёт глубокие песни.",
        ),
        "humpback_whale" => (
            "A gentle ocean giant with huge wing-like flippers that leaps high out of the waves and sings.",
            "ענק ים עדין עם סנפירים ארוכים שקופץ גבוה מעל הגלים ושר שירים ארוכים.",
            "Добрый океанский великан с длинными плавниками, выпрыгивающий из волн с песнями.",
        ),
        "orca" => (
            "A sleek black-and-white ocean swimmer with a tall dorsal fin that travels in family pods.",
            "שחיינית ים חלקה בשחור ולבן עם סנפיר גב גבוה ששוחה בלהקות משפחתיות.",
            "Стремительная чёрно-белая жительница морей с высоким плавником, живущая дружной семьёй.",
        ),
        "dolphin" => (
            "A playful, smiling ocean acrobat that leaps through waves and talks in clicks and whistles.",
            "לוליין ים חייכן ושובב שקופץ מעל הגלים ומדבר בשריקות וקליקים.",
            "Улыбчивый морской акробат, который прыгает по волнам и общается свистом и щелчками.",
        ),
        "seal" => (
            "A whiskered ocean swimmer that claps its flippers and loves sunbathing on rocky shores.",
            "שחיין ים משופם שאוהב להשתזף על סלעי החוף ולנופף בסנפירים.",
            "Усатый морской пловец, который обожает греться на прибрежных камнях и хлопать ластами.",
        ),
        "sea_lion" => (
            "A bouncy coastal acrobat with tiny ear flaps that loves balancing on sunny rocks.",
            "לוליין חופים זריז עם אוזניים קטנטנות שאוהב לטפס על סלעים שטופי שמש.",
            "Ловкий прибрежный акробат с маленькими ушками, умеющий ходить на ластах по скалам.",
        ),
        "walrus" => (
            "A giant whiskered Arctic swimmer with two long ivory tusks.",
            "שחיין קוטב ענק ומשופם עם שני חטים ארוכים ולבנים.",
            "Крупный усатый северный пловец с двумя длинными белыми бивнями.",
        ),
        "otter" => (
            "A playful furry river swimmer that floats on its back and cracks shells on its tummy.",
            "שחיינית נהרות פרוותית ושובבה שצפה על הגב ומפצחת צדפות על הבטן.",
            "Игривая пушистая речная пловчиха, которая плавает на спине и держит лапки вместе.",
        ),
        "beluga_whale" => (
            "A snowy-white, smiling Arctic swimmer nicknamed the canary of the sea.",
            "שחיין קוטב לבן כשלג וחייכן שכונה קנרית הים בזכות קולו המוזיקלי.",
            "Белоснежный улыбчивый северный пловец, прозванный морской канарейкой за певучесть.",
        ),
        "shark" => (
            "A swift ocean glider with a sharp triangular fin slicing smoothly through the water.",
            "שחיין ים מהיר עם סנפיר משולש חד שמחליק בשקט בתוך הגלים.",
            "Быстрый морской пловец с острым треугольным плавником над водой.",
        ),
        "manatee" => (
            "A gentle, chubby warm-water grazer with a paddle-shaped tail that drifts peacefully through sunny lagoons.",
            "שחיין מים חמים עדין ושמנמן שאוהב לנשנש עשב ים בשלווה.",
            "Добродушный пухленький житель тёплых лагун, неспешно жующий морскую траву.",
        ),
        // ---- Forest (19) ----
        "bear" => (
            "A big furry forest lumberer that loves sweet honey, ripe berries, and long winter naps.",
            "ענק יער פרוותי שאוהב דבש מתוק, פירות יער ושנת חורף ארוכה.",
            "Большой лохматый житель леса, обожающий сладкий мёд, ягоды и зимнюю спячку.",
        ),
        "wolf" => (
            "A wild forest pack runner that lifts its nose and sings to the bright moon.",
            "אצן יערות שחי בלהקה ומרים את האף לשיר אל הירח המלא.",
            "Дикий лесной житель, который бегает в стае и поёт песни полной луне.",
        ),
        "coyote" => (
            "A clever desert-and-prairie wanderer with a bushy tail that sings under starry skies.",
            "נודד ערמומי מהמדבר והערבות עם זנב עבות ששר מתחת לכוכבים.",
            "Хитрый степной бродяга с пушистым хвостом, поющий под звёздным небом.",
        ),
        "fox" => (
            "A clever rusty-orange woodland sneaker with pointy ears and a fluffy white-tipped tail.",
            "ערמומי כתום-אדמדם מהיער עם אוזניים מחודדות וזנב עבות עם קצה לבן.",
            "Рыжая лесная хитреца с острыми ушками и пышным хвостом с белым кончиком.",
        ),
        "deer" => (
            "A gentle, swift forest leaper with big warm eyes that tiptoes quietly between trees.",
            "קפצן יער עדין וזריז עם עיניים גדולות שפוסע בשקט בין העצים.",
            "Грациозный пугливый житель леса с большими глазами и стройными ногами.",
        ),
        "elk" => (
            "A towering woodland giant crowned with wide branching antlers that echoes across misty valleys.",
            "ענק יער גבוה עם קרניים מסועפות שקולו מהדהד בעמקים הערפיליים.",
            "Высокий лесной великан с ветвистыми рогами, чей голос разносится по долинам.",
        ),
        "moose" => (
            "The largest antlered forest giant, with huge paddle-shaped antlers and long wading legs.",
            "הענק הגדול ביותר ביערות הצפון, עם קרניים רחבות כמו משוטים ורגליים ארוכות.",
            "Самый крупный рогатый великан северных лесов с широкими рогами-лопатами.",
        ),
        "reindeer" => (
            "A snowy-north herd traveler famous in winter tales for pulling sleighs across the snow.",
            "נודד שלגים מהצפון שמפורסם באגדות החורף כמושך מזחלות בשלג.",
            "Снежный путешественник Севера, который в зимних сказках возит сани по сугробам.",
        ),
        "raccoon" => (
            "A nighttime backyard explorer wearing a black bandit mask and a ringed bushy tail.",
            "חוקר לילה שובב שלובש מסיכה שחורה על העיניים וזנב מפוספס.",
            "Ночной озорник в чёрной маске разбойника и с полосатым пушистым хвостом.",
        ),
        "badger" => (
            "A sturdy underground digger with bold black-and-white stripes down its face.",
            "חפרנית חרוצה שבונה מחילות עמוקות עם פסים שחורים ולבנים על הפנים.",
            "Крепкий ночной землекоп с яркими чёрно-белыми полосками на мордочке.",
        ),
        "beaver" => (
            "A busy river engineer with a flat paddle tail and strong front teeth for building dams.",
            "מהנדס נהרות חרוץ עם זנב שטוח כמו משוט ושיניים חזקות לבניית סכרים.",
            "Трудолюбивый речной строитель с плоским хвостом, строящий плотины из веток.",
        ),
        "squirrel" => (
            "A zippy tree climber with a giant fluffy tail that buries acorns for winter.",
            "מטפס עצים זריז עם זנב פרוותי ענק שאוסף בלוטים ואגוזים לחורף.",
            "Шустрая пушистая скалолазка с пышным хвостом, запасающая орешки на зиму.",
        ),
        "chipmunk" => (
            "A tiny striped woodland sprinter that stuffs nuts into its stretchy cheek pouches.",
            "אצן יער קטנטן עם פסים על הגב שדוחס אגוזים לכיסי הלחיים.",
            "Маленький полосатый лесной шустрик с полными щёчками орешков.",
        ),
        "hedgehog" => (
            "A tiny garden sniffer covered in prickly spines that rolls into a spiky ball when shy.",
            "חיית גינה קטנטנה מכוסה קוצים שמתכדררת לכדור קוצני כשהיא מתביישת.",
            "Маленький колючий житель сада, который сворачивается в клубок при опасности.",
        ),
        "mouse" => (
            "A tiny whiskered nibbler with round pink ears and a long thin tail that loves cheese.",
            "מכרסם קטנטן עם אוזניים עגולות וזנב דקיק שאוהב לנשנש גבינה.",
            "Крошечный усатый грызун с круглыми ушками и тонким хвостиком, любящий сыр.",
        ),
        "bat" => (
            "A winged nighttime flyer that sleeps upside down in caves and navigates with echoes.",
            "מעופף לילה עם כנפיים שישן הפוך במערות ומנווט בעזרת הדים.",
            "Крылатый ночной летун, который спит вниз головой в пещерах и ловит эхо.",
        ),
        "skunk" => (
            "A fuzzy black creature with a bold white stripe down its back and a famously stinky defense.",
            "חיה שחורה ורכה עם פס לבן בולט על הגב והגנת ריח מפורסמת.",
            "Пушистый чёрный зверёк с яркой белой полосой на спине и пахучим секретом.",
        ),
        "opossum" => (
            "A nocturnal pouch-carrying climber that can hang by its tail and pretends to nap when startled.",
            "מטפס לילי עם כיס שיכול להיתלות מהזנב ומעמיד פני ישן כשהוא נבהל.",
            "Ночной сумчатый лазальщик, который умеет цепляться хвостом и притворяться спящим.",
        ),
        "porcupine" => (
            "A slow woodland bark-muncher wearing a rattling coat of super-long sharp quills.",
            "מטייל יער איטי שלובש מעיל מרשרש של קוצים ארוכים וחדים מאוד.",
            "Неспешный лесной житель в шумной шубке из длинных острых иголок.",
        ),
        // ---- Reptiles, Amphibians & Insects (18) ----
        "frog" => (
            "A bouncy green pond hopper with a long sticky tongue that loves sitting on lily pads.",
            "קפצנית ירוקה בבריכה עם לשון ארוכה ודביקה שאוהבת לשבת על עלי חבצלת.",
            "Зелёная прыгунья с длинным липким язычком, любящая сидеть на кувшинках.",
        ),
        "bullfrog" => (
            "A giant pond jumper with a booming deep bass voice that echoes across summer lakes.",
            "קפצנית בריכה ענקית עם קול בס עמוק שמהדהד מעל האגם בערב.",
            "Огромная прудовая прыгунья с густым басовитым голосом над летним озером.",
        ),
        "alligator" => (
            "A bumpy green swamp swimmer with a wide U-shaped snout and a long scaly tail.",
            "שחיין ביצות ירוק ומחוספס עם חרטום רחב וזנב קשקשים ארוך.",
            "Зубастый зелёный житель болот с широкой мордой и длинным чешуйчатым хвостом.",
        ),
        "crocodile" => (
            "A giant scaly river sneaker with a V-shaped snout that floats like a log in the water.",
            "שחיין נהרות ענק ומכוסה קשקשים שצף בשקט במים ממש כמו גזע עץ.",
            "Огромный чешуйчатый речной охотник, замирающий в воде словно бревно.",
        ),
        "snake" => (
            "A long, legless slitherer covered in shiny scales that flicks its forked tongue.",
            "זוחל ארוך בלי רגליים עם קשקשים מבריקים ולשון מפוצלת.",
            "Длинная и гибкая жительница без лапок в блестящей чешуе.",
        ),
        "rattlesnake" => (
            "A scaly desert slitherer that shakes a built-in maraca at the tip of its tail to say watch out.",
            "זוחל מדברי עם קשקשים שמרשרש בקצה הזנב שלו כמו רעשן אזהרה.",
            "Пустынная чешуйчатая ползунья, которая гремит кончиком хвоста словно погремушкой.",
        ),
        "turtle" => (
            "A slow, steady traveler that carries its hard dome house right on its back.",
            "מטייל איטי ושליו שנושא את הבית הקשה והעגול שלו ממש על הגב.",
            "Неспешная путешественница, которая носит крепкий домик прямо на спине.",
        ),
        "bee" => (
            "A fuzzy yellow-and-black garden helper that visits flowers and makes sweet golden honey.",
            "עוזרת גינה צהובה-שחורה ופלומתית שמבקרת בפרחים ומכינה דבש מתוק.",
            "Пушистая жёлто-чёрная труженица, собирающая нектар с цветов для сладкого мёда.",
        ),
        "wasp" => (
            "A sleek yellow-and-black striped flyer that builds papery nests in warm corners.",
            "מעופפת דקה בפסי צהוב ושחור שבונה קנים מנייר בפינות חמות.",
            "Стройная жёлто-чёрная летунья, которая строит бумажные гнёзда.",
        ),
        "mosquito" => (
            "A tiny, whisper-thin summer flyer that hums right near your ear at dusk.",
            "מעופף קיץ זעיר ודקיק שמזמזם קרוב לאוזן בשעות הערב.",
            "Крошечный тонконогий летний летун, который тонко пищит возле уха вечером.",
        ),
        "cricket" => (
            "A tiny nighttime meadow musician that rubs its wings together to play a lullaby.",
            "מוזיקאי לילה קטנטן באחו שמשפשף כנפיים ומנגן שיר ערש.",
            "Маленький ночной музыкант лугов, играющий песенки своими крылышками.",
        ),
        "cicada" => (
            "A sunny tree-trunk singer that fills hot summer afternoons with a loud buzzing chorus.",
            "זמרת קיץ על גזעי העצים שממלאת ימים חמים במקהלת זמזום קצבית.",
            "Летняя певунья на стволах деревьев, наполняющая жаркие дни звонким хором.",
        ),
        "grasshopper" => (
            "A bright-green meadow spring-jumper with long bent back legs.",
            "קפצן ירוק באחו עם רגליים אחוריות ארוכות כמו קפיצים.",
            "Зелёный луговой прыгун с длинными задними ножками-пружинками.",
        ),
        "toad" => (
            "A chubby, bumpy-skinned garden hopper that comes out after warm evening rain.",
            "קפצנית שמנמנה עם עור גבשושי שיוצאת לגינה אחרי גשם ערב חמים.",
            "Пухленькая бородавчатая прыгунья, которая любит гулять по саду после дождя.",
        ),
        "fly" => (
            "A tiny speedy kitchen zoomer with big compound eyes that can walk upside down on ceilings.",
            "מעופף קטן ומהיר שיכול ללכת הפוך ממש על התקרה.",
            "Шустрая крошка с большими глазами, умеющая ходить вверх ногами по потолку.",
        ),
        "hornet" => (
            "A big buzzing striped flyer that builds round papery hives high in tree hollows.",
            "מעופף גדול ומזמזם בפסים שבונה קן נייר עגול גבוה בגזעי עצים.",
            "Крупный полосатый гудящий летун, строящий круглые бумажные гнёзда высоко на деревьях.",
        ),
        "dragonfly" => (
            "A shimmering pond glider with four clear lace wings that zips like a tiny airplane.",
            "דואת בריכות מנצנצת עם ארבע כנפי תחרה שקופות שטסה כמו מטוס זעיר.",
            "Сверкающая жительница прудов с четырьмя прозрачными крылышками, похожая на вертолётик.",
        ),
        "beetle" => (
            "A shiny hard-shelled crawler that hides its delicate folding wings under armored covers.",
            "זוחלת מבריקה עם שריון קשיח שמסתירה מתחתיו זוג כנפיים עדינות.",
            "Блестящий ползун в крепком панцире, под которым спрятаны тонкие крылышки.",
        ),
        // ---- Dinosaurs & Fantasy (13) ----
        "dinosaur" => (
            "A giant prehistoric reptile that stomped across Earth millions of years ago.",
            "זוחל פרהיסטורי ענק שצעד על כדור הארץ לפני מיליוני שנים.",
            "Огромный древний ящер, который топал по Земле миллионы лет назад.",
        ),
        "t_rex" => (
            "A towering prehistoric meat-eater with huge jaws, big teeth, and tiny little arms.",
            "ענק פרהיסטורי עם לסתות עצומות, שיניים חדות וידיים קטנטנות.",
            "Грозный древний великан с огромной пастью и совсем крошечными передними лапками.",
        ),
        "triceratops" => (
            "A sturdy plant-eating ancient giant wearing a big bony frill and three pointy horns.",
            "ענק קדום אוכל צמחים עם צווארון גרמי רחב ושלוש קרניים חדות.",
            "Крепкий травоядный древний гигант с большим воротником и тремя рогами.",
        ),
        "velociraptor" => (
            "A fast, feathered prehistoric sprinter with curved claws that hunted in clever packs.",
            "אצן קדום ומהיר עם נוצות וטפרים מעוקלים שרץ בלהקות חכמות.",
            "Быстрый древний бегун с острыми когтями, действовавший в дружной стае.",
        ),
        "stegosaurus" => (
            "A gentle plant-eating giant with two rows of big bony plates down its back and a spiky tail.",
            "ענק עדין אוכל צמחים עם שורות של לוחות על הגב וזנב קוצני.",
            "Мирный древний великан с двумя рядами пластин на спине и шипами на хвосте.",
        ),
        "mammoth" => (
            "A shaggy Ice Age giant with long curved tusks and a furry trunk.",
            "ענק שעיר מתקופת הקרח עם חטים ארוכים ומעוקלים וחדק פרוותי.",
            "Лохматый великан ледникового периода с длинными загнутыми бивнями и хоботом.",
        ),
        "yeti" => (
            "A legendary snowy-white giant said to leave huge footprints high in icy mountains.",
            "ענק אגדי לבן כשלג שמשאיר עקבות ענק בפסגות הרים מושלגות.",
            "Сказочный снежный великан, оставляющий огромные следы в высоких горах.",
        ),
        "ghost" => (
            "A playful floating storybook sheet that loves saying boo in spooky cartoons.",
            "דמות מרחפת ושובבה מהאגדות שאוהבת לעשות בווו בסרטים מצוירים.",
            "Озорной летающий герой сказок в белой простынке, который любит говорить «бу».",
        ),
        "alien" => (
            "A curious green visitor from outer space who arrives in a glowing flying saucer.",
            "אורח ירוק וסקרן מהחלל החיצון שמגיע בצלחת מעופפת זוהרת.",
            "Любопытный зелёный гость из далёкого космоса на летающей тарелке.",
        ),
        "dragon" => (
            "A magical scaly winged creature from fairy tales that breathes warm golden fire.",
            "יצור אגדי עם קשקשים וכנפיים גדולות שיורק להבות אש מהאגדות.",
            "Волшебное крылатое чудище из сказок, умеющее дышать огнём.",
        ),
        "unicorn" => (
            "A magical snowy-white fairy-tale steed with a sparkling spiral horn on its forehead.",
            "סוס אגדי לבן כשלג עם קרן קסומה ומנצנצת במרכז המצח.",
            "Волшебная белоснежная лошадка из сказок со сверкающим рогом на лбу.",
        ),
        "robot" => (
            "A shiny metal helper with glowing buttons, spinning gears, and beepy computer speech.",
            "עוזר מתכתי נוצץ עם כפתורים מהבהבים וצפצופים של מחשב.",
            "Блестящий металлический помощник с мигающими лампочками и электронным голосом.",
        ),
        "monster" => (
            "A goofy, furry storybook creature hiding under beds that loves making silly rumbles.",
            "יצור פרוותי ומצחיק מספרי ילדים שאוהב לעשות קולות משעשעים.",
            "Лохматое смешное чудище из книжек, которое любит громко рычать понарошку.",
        ),
        // ---- Vehicles (33) ----
        "fire_truck" => (
            "A bright red rescue helper carrying tall ladders and hoses to put out flames.",
            "רכב הצלה אדום בוהק עם סולמות גבוהים וצינורות מים.",
            "Ярко-красный спасатель с высокой лестницей и шлангами для тушения огня.",
        ),
        "ambulance" => (
            "A fast medical rescue van with flashing lights that rushes people to the doctor.",
            "רכב חירום רפואי מהיר עם אורות מהבהבים שממהר לעזור ולהביא לרופא.",
            "Быстрый медицинский помощник с мигалками, спешащий на выручку к врачам.",
        ),
        "police_car" => (
            "A flashing patrol vehicle that keeps neighborhoods safe and directs traffic.",
            "רכב סיור עם אורות כחולים מהבהבים ששומר על הסדר והביטחון בכביש.",
            "Патрульная помощница с синими мигалками, следящая за порядком на дорогах.",
        ),
        "train" => (
            "A long line of linked cars rolling smoothly along shiny steel tracks.",
            "שורה ארוכה של קרונות מחוברים שדוהרים על פסי ברזל מבריקים.",
            "Длинная вереница вагонов, мчащихся по блестящим стальным рельсам.",
        ),
        "steam_train" => (
            "An old-fashioned iron rail engine puffing big white clouds from its tall chimney.",
            "מנוע ברזל ישן שנושף עננים לבנים גדולים מהארובה על הפסים.",
            "Старинная железная машина на рельсах, которая пыхтит белыми облачками из трубы.",
        ),
        "airplane" => (
            "A giant winged sky traveler that zooms down a runway and carries passengers above the clouds.",
            "כלי תעופה ענק עם כנפיים שממריא מעל העננים ולוקח נוסעים רחוק.",
            "Большая крылатая машина, взлетающая выше облаков с пассажирами на борту.",
        ),
        "jet" => (
            "A super-fast sleek sky racer that zooms past with a booming whoosh.",
            "טייס שמיים מהיר במיוחד שחולף ביעף עם רעש אדיר.",
            "Сверхбыстрая крылатая стрела, проносящаяся в небе с могучим гулом.",
        ),
        "helicopter" => (
            "A sky flyer with giant spinning blades on top that can lift straight up like a dragonfly.",
            "מעופף עם להבים ענקיים מסתובבים למעלה שיכול להמריא ישר למעלה.",
            "Летательный аппарат с большим винтом на крыше, взлетающий прямо вверх.",
        ),
        "truck" => (
            "A big heavy hauler rolling down the highway with giant tires and cargo in back.",
            "רכב הובלה גדול עם גלגלים ענקיים שמוביל מטענים כבדים בכביש.",
            "Большой дорожный силач с огромными колёсами, перевозящий тяжёлые грузы.",
        ),
        "dump_truck" => (
            "A mighty yellow construction hauler whose big back bed tilts up to pour out sand and rocks.",
            "רכב בנייה חזק שהארגז הגדול שלו מתרומם כדי לשפוך חול ואבנים.",
            "Могучий строительный помощник, поднимающий кузов, чтобы высыпать песок и камни.",
        ),
        "garbage_truck" => (
            "A helpful neighborhood cleaner that lifts curbside bins and crunches up the trash.",
            "עוזר שכונתי שמרים פחים ומפנה את האשפה מהרחובות.",
            "Полезный городской помощник, который забирает и прессует мусор из баков.",
        ),
        "tractor" => (
            "A bumpy-tired farm workhorse that chugs across muddy fields pulling plows.",
            "עובד שדות חרוץ עם גלגלים ענקיים שגורר מחרשות באדמה.",
            "Неутомимый полевой труженик с огромными колёсами, работающий на ферме.",
        ),
        "excavator" => (
            "A yellow construction giant on metal tracks with a giant hinged arm and scoop bucket.",
            "חופר צהוב על זחלים עם זרוע ארוכה וכף ענקית לחפירת בורות.",
            "Жёлтый строительный великан на гусеницах с длинной рукой и ковшом.",
        ),
        "bulldozer" => (
            "A tough tracked earth-mover with a huge flat steel blade in front to push dirt.",
            "ענק בנייה על זחלים עם כף פלדה רחבה מקדימה לדחיפת עפר.",
            "Мощная машина на гусеницах с широким щитом впереди, расчищающая землю.",
        ),
        "motorcycle" => (
            "A speedy two-wheeled road rider with a roaring engine and handlebars.",
            "רכב כביש מהיר על שני גלגלים עם כידון ומנוע שואג.",
            "Быстрый двухколёсный конь с рулём и громким мотором.",
        ),
        "car" => (
            "A four-wheeled family cruiser with headlights, doors, and a steering wheel.",
            "כלי תחבורה משפחתי על ארבעה גלגלים עם פנסים, דלתות והגה.",
            "Четырёхколёсная семейная помощница с фарами, дверцами и рулём.",
        ),
        "race_car" => (
            "A super-low, super-fast striped speedster zooming around a checkered-flag track.",
            "מהירה ונמוכה במיוחד עם פסים שדוהרת במסלול מרוצים.",
            "Стремительная низкая красавица, мчащаяся по треку к финишному флагу.",
        ),
        "bus" => (
            "A long city cruiser with lots of seats and windows that stops to pick up riders.",
            "רכב עירוני ארוך עם הרבה מושבים וחלונות שעוצר בתחנות לאסוף נוסעים.",
            "Длинный городской перевозчик с множеством окон и сидений для пассажиров.",
        ),
        "boat" => (
            "A floating water craft that glides across calm lakes and sunny bays.",
            "כלי שיט שצף ומחליק על מי אגמים רגועים ומפרצים.",
            "Водная путешественница, плавно скользящая по озеру или заливу.",
        ),
        "ship" => (
            "A massive ocean-crossing vessel with tall decks sailing across deep seas.",
            "כלי שיט ענק עם סיפונים גבוהים שמפליג בין יבשות בלב האוקיינוס.",
            "Огромный морской гигант с высокими палубами, пересекающий океаны.",
        ),
        "rocket" => (
            "A towering space launcher that blasts off with fiery boosters straight to the stars.",
            "כלי חלל גבוה שממריא בענן של אש ועשן היישר אל הכוכבים.",
            "Высокая космическая стрела, улетающая с огненным хвостом прямо к звёздам.",
        ),
        "bicycle_bell" => (
            "A tiny shiny thumb-ringer mounted on two-wheeled handlebars to say coming through.",
            "צלצול קטן ומבריק על הכידון שמסמן בנימוס שאנחנו עוברים בשביל.",
            "Маленький звонкий кружок на руле, который вежливо просит уступить дорожку.",
        ),
        "submarine" => (
            "An underwater explorer with a periscope that dives deep beneath the ocean waves.",
            "חוקרת מעמקים עם פריסקופ שנוסעת עמוק מתחת לגלי הים.",
            "Глубоководная исследовательница с перископом, плавающая под толщей воды.",
        ),
        "school_bus" => (
            "A bright yellow morning ride that picks up kids and drives them to class.",
            "הסעה צהובה וגדולה שאוספת ילדים בבוקר ומביאה אותם ללימודים.",
            "Ярко-жёлтый утренний перевозчик, который везёт ребят на уроки.",
        ),
        "subway" => (
            "A speedy city commuter that zooms through tunnels deep under the streets.",
            "הסעה עירונית מהירה שדוהרת במנהרות עמוק מתחת לרחובות.",
            "Быстрый городской экспресс, мчащийся по тоннелям глубоко под землёй.",
        ),
        "tram" => (
            "A cheerful street glider on city rails connected to electric wires overhead.",
            "כלי תחבורה עירוני על מסילות ברחוב שמחובר לכבלים מעל הראש.",
            "Городской вагончик на рельсах, который бежит по улицам под проводами.",
        ),
        "tugboat" => (
            "A stout, super-strong little harbor helper that pushes gigantic vessels safely to the dock.",
            "כלי שיט קטן וחזק במיוחד בנמל שדוחף כלי שיט ענקיים אל הרציף.",
            "Маленький, но могучий портовый силач, помогающий гигантам причалить.",
        ),
        "sailboat" => (
            "A graceful water glider pushed silently across the waves by tall cloth wings catching the wind.",
            "כלי שיט אצילי שנדחף בשקט על הגלים בעזרת בדי ענק שתופסים את הרוח.",
            "Изящная водная красавица, которую ветер несёт вперёд за белые полотна.",
        ),
        "spaceship" => (
            "A futuristic star-voyager gliding past planets and twinkling galaxies.",
            "כלי תעופה עתידני שמשייט בין כוכבי לכת וגלקסיות מנצנצות.",
            "Фантастический звёздный странник, летящий мимо далёких планет.",
        ),
        "foghorn" => (
            "A booming harbor warning voice that guides vessels safely when thick mist rolls in.",
            "קול אזהרה עמוק בנמל שמכוון ספנים בבטחה כשהערפל כבד.",
            "Могучий низкий сигнал у маяка, помогающий морякам в густом тумане.",
        ),
        "car_horn" => (
            "A quick steering-wheel beep drivers press to say watch out on the road.",
            "צפצוף מהיר מההגה שנהגים לוחצים עליו כדי להזהיר בכביש.",
            "Быстрый сигнал с руля, которым водители предупреждают друг друга на дороге.",
        ),
        "snowmobile" => (
            "A zippy winter ski-sled with an engine that glides over deep white drifts.",
            "מזחלת חורף ממונעת וזריזה שמחליקה על גבעות שלג עמוק.",
            "Шустрые моторные сани на лыжах, мчащиеся по глубоким сугробам.",
        ),
        "hot_air_balloon" => (
            "A giant colorful floating dome with a woven basket drifting gently across the sky.",
            "כיפה ענקית וצבעונית עם סל קש שמרחפת בשלווה בשמיים.",
            "Огромный разноцветный купол с плетёной корзинкой, плывущий по небу.",
        ),
        // ---- Popular Instruments (26) ----
        "piano" => (
            "A grand musical instrument played by pressing a long row of black and white keys.",
            "כלי נגינה מרשים שמנגנים עליו בלחיצה על שורה ארוכה של קלידים שחורים ולבנים.",
            "Большой музыкальный инструмент с длинным рядом чёрных и белых клавиш.",
        ),
        "guitar" => (
            "A wooden six-stringed favorite you hold in your lap and strum with your fingers.",
            "כלי עץ אהוב עם שישה מיתרים שפורטים עליו באצבעות.",
            "Любимый деревянный инструмент с шестью струнами, на котором играют пальцами.",
        ),
        "acoustic_guitar" => (
            "A hollow wooden six-string strummer that rings warmly around campfires with no plug needed.",
            "כלי מיתרים חלול מעץ שמנגן חמים סביב המדורה בלי שום חשמל.",
            "Деревянный шестиструнный инструмент, тепло звучащий у костра без проводов.",
        ),
        "electric_guitar" => (
            "A plugged-in rock-and-roll six-stringer that makes loud, glowing stadium riffs.",
            "כלי מיתרים מחובר למגבר שמנגן סולואים אדירים של רוקנרול.",
            "Струнный герой рок-концертов, подключённый к громкому усилителю.",
        ),
        "violin" => (
            "A small wooden four-stringed instrument tucked under your chin and played with a horsehair bow.",
            "כלי עץ קטן בעל ארבעה מיתרים שמונח על הכתף ומנגנים בו בעזרת קשת.",
            "Изящный деревянный инструмент, который держат у плеча и водят по струнам смычком.",
        ),
        "drums" => (
            "A rhythmic set of round percussion pieces you tap with wooden sticks to keep the beat.",
            "מערכת קצב עגולה שמקישים עליה במקלות עץ כדי להוביל את המנגינה.",
            "Ритмичная ударная установка, по которой весело стучат деревянными палочками.",
        ),
        "trumpet" => (
            "A shiny golden brass horn with three valves that blasts bright royal fanfares.",
            "כלי נשיפה נוצץ ממתכת מוזהבת עם שלושה שסתומים שמריע תרועות חגיגיות.",
            "Блестящий золотистый духовой инструмент с тремя кнопками для ярких фанфар.",
        ),
        "saxophone" => (
            "A curvy golden jazz horn with lots of shiny buttons and a smooth, soulful voice.",
            "כלי נשיפה מוזהב ומעוקל של עולם הג'אז עם המון כפתורים מבריקים.",
            "Изогнутый золотистый герой джаза с блестящими клапанами и тёплым голосом.",
        ),
        "flute" => (
            "A slender silver tube held sideways that sings airy, bird-like melodies.",
            "צינור כסוף ודק שמחזיקים הצידה ומפיק מנגינות אווריריות כמו שירת ציפורים.",
            "Тонкая серебристая трубочка, поющая лёгкие воздушные мелодии, словно птичка.",
        ),
        "harp" => (
            "A tall golden fairy-tale frame strung with dozens of shimmering strings you pluck gently.",
            "מסגרת מוזהבת ואצילית מהאגדות עם עשרות מיתרים מנצנצים שפורטים עליהם בעדינות.",
            "Высокая сказочная рама с десятками нежных струн, перебираемых пальцами.",
        ),
        "xylophone" => (
            "A rainbow row of wooden bars arranged from big to small that you tap with little mallets.",
            "שורה צבעונית של קלידי עץ מגדול לקטן שמקישים עליהם בפטישונים קטנים.",
            "Разноцветный ряд деревянных пластинок от больших к маленьким для игры палочками.",
        ),
        "accordion" => (
            "A squeeze-box instrument with folding pleats in the middle and buttons on both sides.",
            "כלי נגינה עם מפוח מתקפל באמצע וקלידים וכפתורים משני הצדדים.",
            "Инструмент с раскладными мехами посередине, который растягивают руками.",
        ),
        "cello" => (
            "A tall wooden bowed instrument that rests on the floor between a seated player's knees.",
            "כלי קשת גדול מעץ שעומד על הרצפה בין ברכי הנגן בעל צליל עמוק וחם.",
            "Большой смычковый инструмент с тёплым глубоким голосом, стоящий на полу.",
        ),
        "clarinet" => (
            "A sleek black woodwind tube with shiny silver keys and a warm, woody tone.",
            "כלי נשיפה שחור ואלגנטי עם כפתורים כסופים וצליל חם ועגול.",
            "Стройная чёрная деревянная трубка с серебристыми клапанами и мягким звуком.",
        ),
        "harmonica" => (
            "A pocket-sized shiny metal instrument you slide across your lips to blow bluesy tunes.",
            "כלי כיס מתכתי קטן ומבריק שנושפים לתוכו ומחליקים לאורך השפתיים.",
            "Карманный блестящий инструмент, в который дуют, водя им вдоль губ.",
        ),
        "tambourine" => (
            "A round handheld ring lined with tiny jingling metal discs that you shake and tap.",
            "חישוק עגול ליד עם מצלתיים זעירים סביבו שמנערים ומקישים בקצב.",
            "Круглый ручной обод с звенящими металлическими тарелочками, который трясут в такт.",
        ),
        "organ" => (
            "A towering cathedral keyboard linked to giant rows of singing air pipes.",
            "כלי מקלדת ענק שמחובר לשורות של צינורות אוויר אדירים באולמות גדולים.",
            "Величественный клавишный великан со множеством высоких поющих труб.",
        ),
        "banjo" => (
            "A twangy folk strummer with a round drum-like body and a long fretted neck.",
            "כלי פריטה שמח עם גוף עגול כמו תוף וצוואר ארוך שכיף לרקוד לצליליו.",
            "Задорный струнный инструмент с круглым корпусом, похожим на барабанчик.",
        ),
        "trombone" => (
            "A gleaming brass horn with a long U-shaped tube you slide in and out to change notes.",
            "כלי נשיפה מוזהב עם צינור ארוך שמחליקים קדימה ואחורה כדי לשנות צלילים.",
            "Блестящий медный инструмент с длинной выдвижной трубкой для смены нот.",
        ),
        "tuba" => (
            "The biggest, deepest brass horn in the marching band with a giant upward bell.",
            "כלי הנשיפה הגדול והעמוק ביותר בתזמורת עם פעמון אדיר הפונה לשמיים.",
            "Самый большой и басовитый медный великан оркестра с огромным раструбом.",
        ),
        "ukulele" => (
            "A tiny, cheerful four-stringed Hawaiian strummer that sounds like sunny beaches.",
            "כלי פריטה קטנטן ועליז מהוואי עם ארבעה מיתרים שנשמע כמו חוף שטוף שמש.",
            "Маленький весёлый четырёхструнный инструмент с Гавайев, звучащий как лето.",
        ),
        "bagpipes" => (
            "A traditional Scottish wind instrument with a tartan air bag tucked under the arm and tall pipes.",
            "כלי נשיפה סקוטי מסורתי עם שק אוויר משובץ מתחת לזרוע וצינורות גבוהים.",
            "Старинный шотландский духовой инструмент с воздушным мешком и высокими трубками.",
        ),
        "marimba" => (
            "A big warm wooden keyboard struck with soft yarn mallets for mellow resonant chords.",
            "כלי הקשה רחב מקלידי עץ שמנגנים בו בפטישים רכים לצליל חם ועמוק.",
            "Большой деревянный ударный инструмент, на котором играют мягкими палочками.",
        ),
        "bongo" => (
            "A pair of small joined wooden hand-beaters you hold between your knees and tap with your palms.",
            "זוג תופים קטנים מחוברים מעץ שמחזיקים בין הברכיים ומקישים בכפות הידיים.",
            "Пара маленьких скреплённых деревянных барабанчиков, по которым стучат ладошками.",
        ),
        "gong" => (
            "A huge hanging golden metal disc that shimmers loudly when struck with a giant soft mallet.",
            "צלחת מתכת מוזהבת וענקית התלויה במסגרת שמהדהדת בעוצמה כשמקישים עליה.",
            "Огромный висящий золотистый диск, гулко звенящий от удара мягкой колотушкой.",
        ),
        "kalimba" => (
            "A cozy handheld wooden thumb-plucker with tiny metal tines that sound like falling raindrops.",
            "כלי עץ קטן ונעים ליד עם לשוניות מתכת עדינות שפורטים באגודלים כמו טיפות גשם.",
            "Уютная деревянная крошка с металлическими язычками, на которой играют большими пальцами.",
        ),
        _ => return None,
    };
    Some(local(lang, en, he, ru))
}

fn animal_hint(pair: &MemoryPair, lang: &str) -> String {
    if let Some(hint) = catalog_sound_hint(&pair.id, lang) {
        return hint.into();
    }
    let first = pair.label.chars().find(|c| c.is_alphanumeric());
    match (lang, first) {
        ("he", Some(ch)) => format!("הקשיבו טוב! השם מתחיל באות {ch} — מצליחים לנחש?"),
        ("ru", Some(ch)) => format!("Прислушайся! Название начинается на букву {ch} — угадаешь?"),
        (_, Some(ch)) => {
            format!("Listen closely! Its name starts with the letter {ch} — can you spot it?")
        }
        ("he", None) => "הקשיבו טוב לקצב של הצליל ונסו לנחש!".into(),
        ("ru", None) => "Прислушайся к звуку ещё раз и попробуй угадать!".into(),
        (_, None) => "Listen closely to the rhythm of the sound and take a guess!".into(),
    }
}

/// Second-step gentle clue delivered when a player asks for another hint on the same round
/// (gives the starting letter without ever spoiling the answer name).
pub(crate) fn extra_choice_hint(label: &str, lang: &str) -> String {
    let first = label.chars().find(|c| c.is_alphanumeric());
    match (lang, first) {
        ("he", Some(ch)) => format!("עוד רמז קטן: התשובה מתחילה באות {ch}! הקשיבו שוב."),
        ("ru", Some(ch)) => format!("Ещё подсказка: ответ начинается на букву {ch}! Послушай снова."),
        (_, Some(ch)) => {
            format!("Another clue: the answer starts with the letter {ch}! Listen closely.")
        }
        ("he", None) => "עוד רמז קטן: בקשו לשמוע שוב את הקול והתמקדו בצליל!".into(),
        ("ru", None) => "Ещё подсказка: послушай звук ещё раз — ты точно угадаешь!".into(),
        (_, None) => "Another clue: ask to replay the sound and listen closely!".into(),
    }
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
    let (title, subtitle, scenes) = match lang {
        "he" => (
            "הרפתקת הברווזון הקטן",
            "בחרו לאן הברווזון ייצא היום",
            vec![
                StoryScene {
                    id: "start".into(),
                    heading: "בוקר של שמש בבריכה".into(),
                    body: "הברווזון רוצה לצאת לטיול. נלך לאי או לשדה הפרחים?".into(),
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
                    body: "הברווזון רוקד לצלילי המוזיקה. נחזור הביתה?".into(),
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
                    body: "פרפר כחול מראה לנו פרחים. נחזור הביתה?".into(),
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
                    body: "הברווזון סופר כוכבים בקן החם ונרדם. לילה טוב!".into(),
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
                    body: "Утёнок отправляется в путешествие. Поплывём к острову или пойдём на луг?".into(),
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
                    body: "Лягушка поёт на листе кувшинки. Утёнок танцует на воде. Поплывём домой?".into(),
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
                    body: "Синяя бабочка показывает утёнку море цветов. Пойдём домой под звёздами?".into(),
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
                    body: "В тёплом гнезде утёнок считает звёзды и засыпает. Сладких снов!".into(),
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
                    body: "The little duck is off on an adventure. Should we swim to the island or explore the meadow?".into(),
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
                    body: "A frog plays a tune on a lily pad. The little duck splashes along. Shall we sail home?".into(),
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
                    body: "A blue butterfly shows the duck a sea of golden flowers. Shall we walk home under the stars?".into(),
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
                    body: "Back in the warm nest, the little duck counts the stars and falls asleep. Sweet dreams!".into(),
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

    #[test]
    fn catalog_sound_hints_cover_stock_animals_in_en_he_ru_without_spoilers() {
        // Verify 60+ major stock animals across pets, farm, safari, birds, ocean, forest,
        // reptiles/insects, plus dinosaurs/vehicles/instruments all have handcrafted non-fallback
        // hints in EN, HE, and RU that never spoil the answer name and pass family-safe validation.
        const SAMPLE_STOCK: &[(&str, &str, &str, &str)] = &[
            ("cat", "Cat", "חתול", "Кот"),
            ("dog", "Dog", "כלב", "Собака"),
            ("rabbit", "Rabbit", "ארנב", "Кролик"),
            ("guinea_pig", "Guinea Pig", "שרקן", "Морская свинка"),
            ("hamster", "Hamster", "אוגר", "Хомяк"),
            ("cow", "Cow", "פרה", "Корова"),
            ("pig", "Pig", "חזיר", "Свинья"),
            ("sheep", "Sheep", "כבשה", "Овца"),
            ("goat", "Goat", "עז", "Коза"),
            ("horse", "Horse", "סוס", "Лошадь"),
            ("donkey", "Donkey", "חמור", "Осёл"),
            ("chicken", "Chicken", "תרנגולת", "Курица"),
            ("rooster", "Rooster", "תרנגול", "Петух"),
            ("chick", "Chick", "אפרוח", "Цыплёнок"),
            ("duck", "Duck", "ברווז", "Утка"),
            ("goose", "Goose", "אווז", "Гусь"),
            ("turkey", "Turkey", "תרנגול הודו", "Индюк"),
            ("llama", "Llama", "למה", "Лама"),
            ("alpaca", "Alpaca", "אלפקה", "Альпака"),
            ("lion", "Lion", "אריה", "Лев"),
            ("tiger", "Tiger", "טיגריס", "Тигр"),
            ("leopard", "Leopard", "נמר", "Леопард"),
            ("cheetah", "Cheetah", "ברדלס", "Гепард"),
            ("elephant", "Elephant", "פיל", "Слон"),
            ("giraffe", "Giraffe", "ג'ירפה", "Жираф"),
            ("zebra", "Zebra", "זברה", "Зебра"),
            ("hippopotamus", "Hippopotamus", "היפופוטם", "Бегемот"),
            ("rhinoceros", "Rhinoceros", "קרנף", "Носорог"),
            ("hyena", "Hyena", "צבוע", "Гиена"),
            ("monkey", "Monkey", "קוף", "Обезьяна"),
            ("gorilla", "Gorilla", "גורילה", "Горилла"),
            ("camel", "Camel", "גמל", "Верблюд"),
            ("panda", "Panda", "פנדה", "Панда"),
            ("polar_bear", "Polar Bear", "דוב קוטב", "Белый медведь"),
            ("kangaroo", "Kangaroo", "קנגורו", "Кенгуру"),
            ("koala", "Koala", "קואלה", "Коала"),
            ("sloth", "Sloth", "עצלן", "Ленивец"),
            ("owl", "Owl", "ינשוף", "Сова"),
            ("eagle", "Eagle", "עיט", "Орёл"),
            ("parrot", "Parrot", "תוכי", "Попугай"),
            ("peacock", "Peacock", "טווס", "Павлин"),
            ("flamingo", "Flamingo", "פלמינגו", "Фламинго"),
            ("penguin", "Penguin", "פינגווין", "Пингвин"),
            ("swan", "Swan", "ברבור", "Лебедь"),
            ("woodpecker", "Woodpecker", "נקר", "Дятел"),
            ("whale", "Whale", "לווייתן", "Кит"),
            ("dolphin", "Dolphin", "דולפין", "Дельфин"),
            ("seal", "Seal", "כלב ים", "Тюлень"),
            ("otter", "Otter", "לוטרה", "Выдра"),
            ("shark", "Shark", "כריש", "Акула"),
            ("bear", "Bear", "דוב", "Медведь"),
            ("wolf", "Wolf", "זאב", "Волк"),
            ("fox", "Fox", "שועל", "Лиса"),
            ("deer", "Deer", "אייל", "Олень"),
            ("raccoon", "Raccoon", "דביבון", "Енот"),
            ("beaver", "Beaver", "בונה", "Бобёр"),
            ("squirrel", "Squirrel", "סנאי", "Белка"),
            ("hedgehog", "Hedgehog", "קיפוד", "Ёж"),
            ("mouse", "Mouse", "עכבר", "Мышь"),
            ("bat", "Bat", "עטלף", "Летучая мышь"),
            ("frog", "Frog", "צפרדע", "Лягушка"),
            ("crocodile", "Crocodile", "תנין", "Крокодил"),
            ("snake", "Snake", "נחש", "Змея"),
            ("turtle", "Turtle", "צב", "Черепаха"),
            ("bee", "Bee", "דבורה", "Пчела"),
            ("cricket", "Cricket", "צרצר", "Сверчок"),
            ("t_rex", "T-Rex", "טירנוזאורוס רקס", "Тираннозавр"),
            ("fire_truck", "Fire Truck", "כבאית", "Пожарная машина"),
            ("piano", "Piano", "פסנתר", "Пианино"),
        ];
        assert!(SAMPLE_STOCK.len() >= 60);

        for &(id, en_name, he_name, ru_name) in SAMPLE_STOCK {
            for (lang, answer) in [("en", en_name), ("he", he_name), ("ru", ru_name)] {
                let hint = catalog_sound_hint(id, lang)
                    .unwrap_or_else(|| panic!("missing handcrafted {lang} hint for '{id}'"));
                assert!(!hint.trim().is_empty());
                assert!(hint.chars().count() <= 240, "hint too long for {id}/{lang}");
                assert!(
                    check_family_safe(hint).is_ok(),
                    "hint must pass family-safe check for {id}/{lang}"
                );
                assert!(
                    !hint.to_lowercase().contains(&answer.to_lowercase()),
                    "spoiler in {lang} hint for '{id}': hint '{hint}' contains '{answer}'"
                );
            }
        }

        // Hyphenated IDs resolve identically to underscored IDs.
        assert_eq!(
            catalog_sound_hint("sea-lion", "en"),
            catalog_sound_hint("sea_lion", "en")
        );
        assert_eq!(
            catalog_sound_hint("dump-truck", "he"),
            catalog_sound_hint("dump_truck", "he")
        );

        // Unknown custom packs get a warm playful localized clue and extra_choice_hint works.
        let custom = MemoryPair {
            id: "custom-quokka".into(),
            label: "Quokka".into(),
            emoji: "🐾".into(),
            image_uri: None,
            audio_cue: Some("sound:custom-quokka".into()),
        };
        let fallback_en = animal_hint(&custom, "en");
        assert!(fallback_en.contains('Q') && !fallback_en.contains("Quokka"));
        let extra_he = extra_choice_hint("חתול", "he");
        assert!(extra_he.contains('ח') && !extra_he.contains("חתול"));
    }
}
