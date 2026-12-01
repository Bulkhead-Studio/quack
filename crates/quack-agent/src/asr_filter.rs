// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Household-locale ASR transcript filter for live voice captions and opted-in history.
//!
//! Gemini Live's `inputAudioTranscription` side-channel ignores `systemInstruction` language hints
//! and frequently hallucinates out-of-locale scripts (e.g. CJK/Japanese/Arabic/unexpected romance
//! phrases) on toddler/baby babbling or far-field room speech. This module validates transcripts
//! deterministically against the household's configured `spoken_languages`.

use std::collections::HashSet;

use crate::state::normalize_lang_tag;

/// Result of classifying a live `inputAudioTranscription` string against household locales.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AsrFilterOutcome {
    /// Transcript matches configured household language scripts and is safe to display/save.
    Accepted(String),
    /// Transcript was suppressed because it contained out-of-locale script hallucinations or
    /// non-speech / baby-babble artifacts.
    Suppressed { reason: &'static str },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScriptKind {
    Latin,
    Hebrew,
    Cyrillic,
    Arabic,
    JapaneseKana,
    Han,
    Hangul,
    Devanagari,
    Greek,
    Thai,
    OtherNonLatin,
}

#[derive(Debug, Default)]
struct AllowedScripts {
    latin: bool,
    hebrew: bool,
    cyrillic: bool,
    arabic: bool,
    japanese: bool,
    chinese: bool,
    korean: bool,
    devanagari: bool,
    greek: bool,
    thai: bool,
    spanish: bool,
    other_romance: bool,
}

impl AllowedScripts {
    fn from_languages(spoken_languages: &[String]) -> Self {
        let mut langs: Vec<String> = spoken_languages
            .iter()
            .map(|s| normalize_lang_tag(s))
            .filter(|s| !s.is_empty())
            .collect();
        if langs.is_empty() {
            langs.push("en".to_string());
        }

        let mut allowed = Self::default();
        for lang in &langs {
            match lang.as_str() {
                "he" | "iw" => allowed.hebrew = true,
                "ru" | "uk" | "bg" | "sr" | "be" | "mk" | "kk" | "ky" | "tg" | "mn" | "tt" => {
                    allowed.cyrillic = true;
                }
                "ar" | "fa" | "ur" | "ps" | "ku" | "sd" | "ug" => allowed.arabic = true,
                "ja" => allowed.japanese = true,
                "zh" => allowed.chinese = true,
                "ko" => allowed.korean = true,
                "hi" | "mr" | "ne" | "sa" => allowed.devanagari = true,
                "el" => allowed.greek = true,
                "th" => allowed.thai = true,
                "es" => {
                    allowed.latin = true;
                    allowed.spanish = true;
                }
                "fr" | "pt" | "it" | "ca" | "gl" | "ro" => {
                    allowed.latin = true;
                    allowed.other_romance = true;
                }
                // Default ISO-639-1 codes (`en`, `de`, `nl`, etc.) use Latin script.
                _ => allowed.latin = true,
            }
        }
        allowed
    }

    fn allows_script(&self, script: ScriptKind) -> bool {
        match script {
            ScriptKind::Latin => self.latin,
            ScriptKind::Hebrew => self.hebrew,
            ScriptKind::Cyrillic => self.cyrillic,
            ScriptKind::Arabic => self.arabic,
            ScriptKind::JapaneseKana => self.japanese,
            ScriptKind::Han => self.chinese || self.japanese || self.korean,
            ScriptKind::Hangul => self.korean,
            ScriptKind::Devanagari => self.devanagari,
            ScriptKind::Greek => self.greek,
            ScriptKind::Thai => self.thai,
            ScriptKind::OtherNonLatin => false,
        }
    }
}

fn classify_char_script(c: char) -> Option<ScriptKind> {
    if is_cjk_punctuation(c) {
        return Some(ScriptKind::Han);
    }
    if !c.is_alphabetic() {
        return None;
    }
    let cp = c as u32;
    Some(match cp {
        // Basic Latin + Latin-1 Supplement letters + Latin Extended-A/B/Additional
        0x0041..=0x005A
        | 0x0061..=0x007A
        | 0x00C0..=0x00D6
        | 0x00D8..=0x00F6
        | 0x00F8..=0x024F
        | 0x1E00..=0x1EFF => ScriptKind::Latin,
        // Hebrew
        0x0590..=0x05FF | 0xFB1D..=0xFB4F => ScriptKind::Hebrew,
        // Cyrillic
        0x0400..=0x052F | 0x2DE0..=0x2DFF | 0xA640..=0xA69F => ScriptKind::Cyrillic,
        // Arabic
        0x0600..=0x06FF | 0x0750..=0x077F | 0x08A0..=0x08FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF => {
            ScriptKind::Arabic
        }
        // Japanese Hiragana / Katakana
        0x3040..=0x309F | 0x30A0..=0x30FF | 0x31F0..=0x31FF | 0xFF65..=0xFF9F => {
            ScriptKind::JapaneseKana
        }
        // Han / CJK Unified Ideographs
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x2CEAF => ScriptKind::Han,
        // Korean Hangul
        0x1100..=0x11FF | 0x3130..=0x318F | 0xAC00..=0xD7AF => ScriptKind::Hangul,
        // Devanagari
        0x0900..=0x097F => ScriptKind::Devanagari,
        // Greek
        0x0370..=0x03FF | 0x1F00..=0x1FFF => ScriptKind::Greek,
        // Thai
        0x0E00..=0x0E7F => ScriptKind::Thai,
        _ => ScriptKind::OtherNonLatin,
    })
}

fn is_cjk_punctuation(c: char) -> bool {
    matches!(
        c as u32,
        0x3001..=0x303F // CJK Symbols and Punctuation (。、「」, etc., excluding U+3000 space)
        | 0xFF01..=0xFF60 // Fullwidth ASCII variants
    )
}

fn is_noise_tag_inner(inner: &str) -> bool {
    let norm = inner
        .trim()
        .trim_matches(|c: char| !c.is_alphanumeric() && c != ' ' && c != '-' && c != '_')
        .to_ascii_lowercase();
    if norm.is_empty() {
        return false;
    }
    const EXACT_OR_PREFIX: &[&str] = &[
        "noise",
        "inaudible",
        "unintelligible",
        "laughter",
        "laugh",
        "laughing",
        "babble",
        "babbling",
        "music",
        "singing",
        "silence",
        "crosstalk",
        "applause",
        "cough",
        "sigh",
        "breath",
        "breathing",
        "snort",
        "cry",
        "crying",
        "giggle",
        "chuckle",
        "background",
        "static",
        "foreign",
        "unknown",
        "hum",
        "humming",
        "groan",
        "gasp",
        "scream",
        "cheer",
        "whistle",
        "throat clearing",
        "applauding",
    ];
    EXACT_OR_PREFIX
        .iter()
        .any(|kw| norm == *kw || norm.starts_with(&format!("{kw} ")) || norm.ends_with(&format!(" {kw}")))
}

/// Strip Gemini Live non-speech tags (`<noise>`, `[inaudible]`, `(music)`, etc.) and collapse whitespace.
fn strip_noise_artifacts(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if matches!(ch, '<' | '[' | '(') {
            let close = match ch {
                '<' => '>',
                '[' => ']',
                '(' => ')',
                _ => unreachable!(),
            };
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == close) {
                let end = i + 1 + rel_end;
                let inner: String = chars[i + 1..end].iter().collect();
                if is_noise_tag_inner(&inner) {
                    out.push(' ');
                    i = end + 1;
                    continue;
                }
            }
        }
        if matches!(ch, '♪' | '♫' | '♬' | '🎵' | '🎶') {
            out.push(' ');
            i += 1;
            continue;
        }
        out.push(ch);
        i += 1;
    }

    // Collapse consecutive whitespace without byte-slicing.
    let mut normalized = String::with_capacity(out.len());
    let mut prev_space = true;
    for ch in out.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                normalized.push(' ');
                prev_space = true;
            }
        } else {
            normalized.push(ch);
            prev_space = false;
        }
    }
    if normalized.ends_with(' ') {
        normalized.pop();
    }
    normalized
}

fn is_spanish_stopword(word: &str) -> bool {
    matches!(
        word,
        "el" | "la"
            | "los"
            | "las"
            | "un"
            | "una"
            | "unos"
            | "unas"
            | "que"
            | "qué"
            | "es"
            | "son"
            | "de"
            | "del"
            | "en"
            | "con"
            | "por"
            | "para"
            | "como"
            | "cómo"
            | "pero"
            | "más"
            | "quieres"
            | "quiere"
            | "tienes"
            | "tiene"
            | "simios"
            | "nadie"
            | "perro"
            | "dónde"
            | "cuándo"
            | "sí"
            | "hola"
            | "gracias"
            | "buenos"
            | "buenas"
            | "está"
            | "estás"
            | "niño"
            | "niña"
    )
}

fn has_unconfigured_spanish_markers(text: &str, allowed: &AllowedScripts) -> bool {
    if allowed.spanish {
        return false;
    }
    if text.chars().any(|c| matches!(c, '¿' | '¡')) {
        return true;
    }

    let has_ene = text.chars().any(|c| matches!(c, 'ñ' | 'Ñ'));
    let has_spanish_accent = text
        .chars()
        .any(|c| matches!(c, 'á' | 'é' | 'í' | 'ó' | 'ú' | 'Á' | 'É' | 'Í' | 'Ó' | 'Ú'));

    let mut stopword_hits: HashSet<String> = HashSet::new();
    let mut current = String::new();
    for ch in text.chars().chain(std::iter::once(' ')) {
        if ch.is_alphabetic() {
            for lc in ch.to_lowercase() {
                current.push(lc);
            }
        } else if !current.is_empty() {
            if is_spanish_stopword(&current) {
                stopword_hits.insert(std::mem::take(&mut current));
            } else {
                current.clear();
            }
        }
    }

    if has_ene && !stopword_hits.is_empty() {
        return true;
    }
    if !allowed.other_romance && has_spanish_accent && !stopword_hits.is_empty() {
        return true;
    }
    stopword_hits.len() >= 3
}

/// Filters a live `inputAudioTranscription` string against configured `spoken_languages`
/// (ISO-639-1 codes such as `["en", "he", "ru"]`). Returns `Some(cleaned)` when accepted,
/// or `None` when suppressed as an out-of-locale hallucination or babble artifact.
pub fn sanitize_input_transcript(raw: &str, spoken_languages: &[String]) -> Option<String> {
    match classify_input_transcript(raw, spoken_languages) {
        AsrFilterOutcome::Accepted(text) => Some(text),
        AsrFilterOutcome::Suppressed { .. } => None,
    }
}

/// Classifies a live `inputAudioTranscription` string with an explicit suppression reason.
pub fn classify_input_transcript(raw: &str, spoken_languages: &[String]) -> AsrFilterOutcome {
    if raw.trim().is_empty() {
        return AsrFilterOutcome::Suppressed { reason: "empty" };
    }

    let cleaned = strip_noise_artifacts(raw);
    if cleaned.is_empty() || !cleaned.chars().any(|c| c.is_alphanumeric()) {
        return AsrFilterOutcome::Suppressed {
            reason: "noise_artifact",
        };
    }

    let allowed = AllowedScripts::from_languages(spoken_languages);

    for ch in cleaned.chars() {
        if let Some(script) = classify_char_script(ch)
            && script != ScriptKind::Latin
            && !allowed.allows_script(script)
        {
            return AsrFilterOutcome::Suppressed {
                reason: "disallowed_script",
            };
        }
    }

    if has_unconfigured_spanish_markers(&cleaned, &allowed) {
        return AsrFilterOutcome::Suppressed {
            reason: "unconfigured_latin_locale",
        };
    }

    AsrFilterOutcome::Accepted(cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn en_he_ru() -> Vec<String> {
        vec!["en".into(), "he".into(), "ru".into()]
    }

    #[test]
    fn accepts_configured_en_he_ru_and_mixed_utterances() {
        let langs = en_he_ru();
        for sample in [
            "What sound does a computer make?",
            "תדליק את האור במטבח",
            "Включи свет на кухне",
            "Quack, תנגן קצת ג'אז please",
            "Set a 5 minute timer for pasta 123",
            "Hit the piñata!",
        ] {
            assert_eq!(
                classify_input_transcript(sample, &langs),
                AsrFilterOutcome::Accepted(sample.to_string()),
                "expected acceptance for {sample:?}"
            );
            assert_eq!(
                sanitize_input_transcript(sample, &langs),
                Some(sample.to_string())
            );
        }
    }

    #[test]
    fn suppresses_out_of_locale_non_latin_script_hallucinations() {
        let langs = en_he_ru();
        for (sample, label) in [
            ("うん。ヘリコプター。", "Japanese Kana"),
            ("今天天气真好", "Chinese Hanzi"),
            ("안녕하세요", "Korean Hangul"),
            ("مرحبا كيف حالك", "Arabic"),
            ("नमस्ते दुनिया", "Devanagari"),
            ("Γεια σου κόσμε", "Greek"),
            ("สวัสดีครับ", "Thai"),
        ] {
            assert_eq!(
                classify_input_transcript(sample, &langs),
                AsrFilterOutcome::Suppressed {
                    reason: "disallowed_script"
                },
                "expected disallowed_script for {label}: {sample:?}"
            );
            assert_eq!(sanitize_input_transcript(sample, &langs), None);
        }

        // Same scripts become accepted when explicitly configured.
        assert_eq!(
            classify_input_transcript("うん。ヘリコプター。", &["ja".into()]),
            AsrFilterOutcome::Accepted("うん。ヘリコプター。".into())
        );
        assert_eq!(
            classify_input_transcript("مرحبا", &["ar".into()]),
            AsrFilterOutcome::Accepted("مرحبا".into())
        );
    }

    #[test]
    fn suppresses_unconfigured_spanish_hallucinations_but_allows_when_configured() {
        let langs = en_he_ru();
        for sample in [
            "¿Es el perro que quieres?",
            "Bling, ¿es de los simios o de nadie?",
            "¡Hola amigo!",
            "El niño quiere el perro",
            "Es el perro que quieres",
        ] {
            assert_eq!(
                classify_input_transcript(sample, &langs),
                AsrFilterOutcome::Suppressed {
                    reason: "unconfigured_latin_locale"
                },
                "expected unconfigured_latin_locale for {sample:?}"
            );
        }

        // When Spanish is explicitly configured, Spanish utterances are accepted.
        let with_es = vec!["en".into(), "es".into()];
        assert_eq!(
            classify_input_transcript("¿Es el perro que quieres?", &with_es),
            AsrFilterOutcome::Accepted("¿Es el perro que quieres?".into())
        );
    }

    #[test]
    fn suppresses_noise_tags_and_strips_embedded_tags_safely() {
        let langs = en_he_ru();
        assert_eq!(
            classify_input_transcript("   ", &langs),
            AsrFilterOutcome::Suppressed { reason: "empty" }
        );
        for artifact in [
            "<noise>",
            "[inaudible]",
            "[laughter]",
            "[babbling]",
            "(music)",
            "...",
            "..",
            "?",
            "<noise> [inaudible] ...",
            "♪ ♫",
        ] {
            assert_eq!(
                classify_input_transcript(artifact, &langs),
                AsrFilterOutcome::Suppressed {
                    reason: "noise_artifact"
                },
                "expected noise_artifact for {artifact:?}"
            );
        }

        // Leading/inline noise tag stripped cleanly from real speech without UTF-8 panics.
        assert_eq!(
            classify_input_transcript("  <noise>  תדליק את   האור  [laughter] ", &langs),
            AsrFilterOutcome::Accepted("תדליק את האור".into())
        );
    }

    #[test]
    fn empty_spoken_languages_defaults_to_english() {
        assert_eq!(
            classify_input_transcript("Turn on the light", &[]),
            AsrFilterOutcome::Accepted("Turn on the light".into())
        );
        assert_eq!(
            classify_input_transcript("うん。", &[]),
            AsrFilterOutcome::Suppressed {
                reason: "disallowed_script"
            }
        );
    }
}
