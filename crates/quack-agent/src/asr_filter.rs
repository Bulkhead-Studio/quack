// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Household-locale ASR transcript filter for live voice captions and opted-in history.
//!
//! Gemini Live's `inputAudioTranscription` side-channel ignores `systemInstruction` language hints
//! and frequently hallucinates out-of-locale scripts (e.g. CJK/Japanese/Arabic/unexpected romance
//! phrases) on toddler/baby babbling or far-field room speech. This module validates transcripts
//! deterministically against the household's configured `spoken_languages`.

use std::borrow::Cow;
use std::collections::HashSet;

use icu_normalizer::{ComposingNormalizer, properties::CanonicalCombiningClassMap};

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
    accented_latin: bool,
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
    italian: bool,
    french: bool,
    german: bool,
    portuguese: bool,
    other_romance: bool,
    germanic_ja: bool,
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
                    allowed.accented_latin = true;
                    allowed.spanish = true;
                }
                "it" => {
                    allowed.latin = true;
                    allowed.accented_latin = true;
                    allowed.italian = true;
                    allowed.other_romance = true;
                }
                "fr" => {
                    allowed.latin = true;
                    allowed.accented_latin = true;
                    allowed.french = true;
                    allowed.other_romance = true;
                }
                "pt" => {
                    allowed.latin = true;
                    allowed.accented_latin = true;
                    allowed.portuguese = true;
                    allowed.other_romance = true;
                }
                "ca" | "gl" | "ro" => {
                    allowed.latin = true;
                    allowed.accented_latin = true;
                    allowed.other_romance = true;
                }
                "de" => {
                    allowed.latin = true;
                    allowed.accented_latin = true;
                    allowed.german = true;
                    allowed.germanic_ja = true;
                }
                "nl" | "sv" | "no" | "da" | "pl" | "cs" | "sk" | "hr" | "sl" | "af" => {
                    allowed.latin = true;
                    allowed.accented_latin = true;
                    allowed.germanic_ja = true;
                }
                "hu" | "fi" | "tr" | "vi" | "id" | "ms" | "et" | "lv" | "lt" | "is" | "ga"
                | "cy" | "mt" | "sq" | "az" | "uz" => {
                    allowed.latin = true;
                    allowed.accented_latin = true;
                }
                // ASCII-Latin default (`en`) and unknown ISO-639-1 codes allow Basic Latin.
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

fn is_noise_tag_inner(inner: &str, starred: bool) -> bool {
    let trimmed = inner.trim();
    let trimmed = trimmed.strip_prefix('/').unwrap_or(trimmed);
    let norm = trimmed
        .trim()
        .trim_matches(|c: char| !c.is_alphanumeric() && c != ' ' && c != '-' && c != '_')
        .to_ascii_lowercase();
    // Asterisks can also mark emphasis, a title or multiplication.
    let tag = norm.replace(['_', '-'], " ");
    if matches!(
        tag.strip_prefix("baby ").unwrap_or(&tag),
        "cooing" | "coos" | "babble" | "babbling"
    ) {
        return true;
    }
    if starred || norm.is_empty() {
        return false;
    }
    if tag == "blank audio" {
        return true;
    }
    if let Some(rest) = norm.strip_prefix("ctrl")
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    const EXACT_OR_PREFIX: &[&str] = &[
        "speech",
        "no speech",
        "no_speech",
        "no-speech",
        "nospeech",
        "end of speech",
        "pause",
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

fn is_noise_tag_prefix(inner: &str) -> bool {
    let trimmed = inner.trim_start();
    let trimmed = trimmed.strip_prefix('/').unwrap_or(trimmed).trim_start();
    if trimmed.is_empty() {
        return true;
    }
    let norm = trimmed.to_ascii_lowercase();
    if norm.len() > 24 {
        return false;
    }
    if let Some(rest) = norm.strip_prefix("ctrl") {
        return rest.bytes().all(|b| b.is_ascii_digit());
    }
    "ctrl".starts_with(&norm)
        || [
            "speech",
            "no speech",
            "no_speech",
            "no-speech",
            "nospeech",
            "end of speech",
            "pause",
            "noise",
            "inaudible",
            "unintelligible",
            "laughter",
            "babbling",
            "cooing",
            "music",
            "silence",
            "background",
        ]
        .iter()
        .any(|kw| kw.starts_with(&norm))
}

/// Strip Gemini Live non-speech tags (`<noise>`, `<speech>`, `{pause}`, `[inaudible]`, `(music)`, etc.)
/// including trailing unclosed control-tag prefixes and orphan closing boundary tags like `speech>`.
/// The flag distinguishes an explicit tag from a bare hesitation or a short reply.
fn strip_noise_artifacts(raw: &str) -> (String, bool) {
    const MAX_TAG_CHARS: usize = 64;
    let mut out = String::with_capacity(raw.len());
    let mut tagged = false;
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if matches!(ch, '<' | '[' | '(' | '{' | '*') {
            let close = match ch {
                '<' => '>',
                '[' => ']',
                '(' => ')',
                '{' => '}',
                '*' => '*',
                _ => unreachable!(),
            };
            let tail = &chars[i + 1..];
            if let Some(rel_end) = tail.iter().take(MAX_TAG_CHARS).position(|&c| c == close) {
                let end = i + 1 + rel_end;
                let inner: String = chars[i + 1..end].iter().collect();
                if is_noise_tag_inner(&inner, ch == '*') {
                    tagged = true;
                    out.push(' ');
                    i = end + 1;
                    continue;
                }
            } else if ch != '*' && tail.len() < MAX_TAG_CHARS {
                let tail: String = tail.iter().collect();
                if !tail.contains(['>', ']', ')', '}']) && is_noise_tag_prefix(&tail) {
                    out.push(' ');
                    break;
                }
            }
        }
        let at_boundary = out.is_empty() || out.chars().next_back().is_some_and(char::is_whitespace);
        if at_boundary
            && let Some(rel_end) = chars[i..]
                .iter()
                .take(28)
                .take_while(|&&c| !matches!(c, '<' | '[' | '(' | '{'))
                .position(|&c| matches!(c, '>' | '}' | ']'))
        {
            let inner: String = chars[i..i + rel_end].iter().collect();
            if is_noise_tag_inner(&inner, false) {
                tagged = true;
                out.push(' ');
                i += rel_end + 1;
                continue;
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
    (normalized, tagged)
}

/// Match marked ASR without rewriting captions. NFC expands Hebrew presentation
/// forms and keeps distinct Cyrillic letters (й, ё). Ignore stress before composition.
pub(crate) fn asr_match_text(text: &str) -> Cow<'_, str> {
    let marks = CanonicalCombiningClassMap::new();
    let is_format = |c| matches!(c, '\u{200b}'..='\u{200f}' | '\u{2066}'..='\u{2069}');
    let marked = |c| is_format(c) || marks.get_u8(c) != 0 || ('\u{fb1d}'..='\u{fb4f}').contains(&c);
    if text.is_ascii() || !text.chars().any(marked) {
        return Cow::Borrowed(text);
    }
    let letters = text.chars().filter(|&c| !is_format(c) && !matches!(c, '\u{300}' | '\u{301}'));
    ComposingNormalizer::new_nfc()
        .normalize_iter(letters)
        .filter(|&c| marks.get_u8(c) == 0)
        .collect::<String>()
        .into()
}

fn is_non_ascii_latin_letter(c: char) -> bool {
    matches!(
        c as u32,
        0x00C0..=0x00D6 | 0x00D8..=0x00F6 | 0x00F8..=0x024F | 0x1E00..=0x1EFF
    )
}

/// Common English loanwords that legitimately carry Latin diacritics when only ASCII-Latin (`en`)
/// is configured.
fn is_english_diacritic_loanword(word: &str) -> bool {
    matches!(
        word,
        "piñata"
            | "piñatas"
            | "café"
            | "cafés"
            | "résumé"
            | "résumés"
            | "naïve"
            | "fiancé"
            | "fiancée"
            | "jalapeño"
            | "jalapeños"
            | "cliché"
            | "clichés"
            | "touché"
            | "façade"
            | "entrée"
            | "entrées"
            | "soufflé"
            | "crème"
            | "déjà"
            | "pokémon"
            | "über"
            | "sauté"
            | "sautéed"
            | "purée"
            | "soirée"
            | "matinée"
            | "protégé"
            | "attaché"
            | "garçon"
            | "beyoncé"
            | "chloé"
            | "zoë"
            | "noël"
    )
}

fn extract_lowercase_alpha_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    for ch in text.chars().chain(std::iter::once(' ')) {
        if ch.is_alphabetic() {
            for lc in ch.to_lowercase() {
                current.push(lc);
            }
        } else if !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
    }
    words
}

fn has_unconfigured_accented_latin(words: &[String], allowed: &AllowedScripts) -> bool {
    if allowed.accented_latin {
        return false;
    }
    words.iter().any(|w| {
        w.chars().any(is_non_ascii_latin_letter) && !is_english_diacritic_loanword(w)
    })
}

fn is_strict_spanish_word(word: &str) -> bool {
    matches!(
        word,
        "dejar"
            | "luz"
            | "esos"
            | "esas"
            | "celos"
            | "mató"
            | "mato"
            | "quieres"
            | "quiere"
            | "quiero"
            | "tienes"
            | "tiene"
            | "tengo"
            | "simios"
            | "nadie"
            | "perro"
            | "perros"
            | "dónde"
            | "donde"
            | "cuándo"
            | "cuando"
            | "cómo"
            | "como"
            | "sí"
            | "hola"
            | "gracias"
            | "bueno"
            | "buenos"
            | "buenas"
            | "perdón"
            | "perdon"
            | "disculpa"
            | "vale"
            | "está"
            | "estás"
            | "estoy"
            | "eres"
            | "niño"
            | "niña"
            | "porque"
            | "entonces"
            | "siempre"
            | "nunca"
            | "ahora"
            | "hacer"
            | "decir"
            | "vamos"
            | "puedo"
            | "puedes"
            | "puede"
            | "amigo"
            | "amiga"
            | "noche"
            | "agua"
            | "casa"
            | "tiempo"
            | "mundo"
            | "corazón"
            | "corazon"
            | "mira"
            | "oye"
            | "quién"
            | "quien"
            | "también"
            | "tambien"
            | "aquí"
            | "aqui"
            | "mierda"
            | "joder"
            | "coño"
            | "carajo"
    )
}

fn is_spanish_stopword(word: &str) -> bool {
    is_strict_spanish_word(word)
        || matches!(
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
                | "pero"
                | "más"
                | "tu"
                | "su"
                | "se"
                | "te"
                | "mi"
                | "mis"
                | "tus"
                | "sus"
                | "esto"
                | "esta"
                | "este"
        )
}

fn has_unconfigured_spanish_markers(
    text: &str,
    words: &[String],
    allowed: &AllowedScripts,
) -> bool {
    if allowed.spanish {
        return false;
    }
    if text.chars().any(|c| matches!(c, '¿' | '¡')) {
        return true;
    }

    let mut has_ene = false;
    let mut has_spanish_accent = false;
    let mut stopword_hits: HashSet<&str> = HashSet::new();
    let mut strict_hits: HashSet<&str> = HashSet::new();
    for word in words {
        if !is_english_diacritic_loanword(word) {
            has_ene |= word.contains('ñ');
            has_spanish_accent |= word.chars().any(|c| matches!(c, 'á' | 'é' | 'í' | 'ó' | 'ú'));
        }
        if is_spanish_stopword(word) {
            stopword_hits.insert(word.as_str());
        }
        if is_strict_spanish_word(word) {
            strict_hits.insert(word.as_str());
        }
    }

    if has_ene && !stopword_hits.is_empty() {
        return true;
    }
    if !allowed.other_romance && has_spanish_accent && !stopword_hits.is_empty() {
        return true;
    }
    if matches!(words, [word] if matches!(word.as_str(), "gracias" | "bueno" | "vale"))
        || words.iter().any(|word| matches!(
            word.as_str(),
            "buenas" | "perdón" | "perdon" | "disculpa" | "esos" | "celos" | "mierda" | "joder" | "coño" | "carajo"
        ))
    {
        return true;
    }
    if !allowed.portuguese
        && words
            .windows(2)
            .any(|pair| pair[0] == "por" && pair[1] == "favor")
    {
        return true;
    }
    strict_hits.len() >= 2
        || (!strict_hits.is_empty() && stopword_hits.len() >= 2)
        || stopword_hits.len() >= 3
}

fn is_strict_italian_word(word: &str) -> bool {
    matches!(
        word,
        "andavo"
            | "vedere"
            | "andare"
            | "voglio"
            | "posso"
            | "faccio"
            | "dico"
            | "sono"
            | "siamo"
            | "siete"
            | "essere"
            | "avere"
            | "questo"
            | "questa"
            | "questi"
            | "queste"
            | "quello"
            | "quella"
            | "perche"
            | "perché"
            | "quando"
            | "dove"
            | "cosa"
            | "tutto"
            | "tutti"
            | "sempre"
            | "ancora"
            | "adesso"
            | "subito"
            | "grazie"
            | "prego"
            | "scusa"
            | "ciao"
            | "buongiorno"
            | "buonasera"
            | "ragazzo"
            | "ragazza"
            | "bambino"
            | "bambina"
            | "gatto"
            | "giorno"
            | "notte"
            | "molto"
            | "poco"
            | "bene"
            | "meglio"
            | "allora"
            | "anche"
            | "proprio"
            | "davvero"
            | "niente"
            | "qualcosa"
            | "guarda"
            | "senti"
            | "aspetta"
            | "capito"
            | "vabbe"
            | "vabbè"
            | "ecco"
            | "forse"
            | "dopo"
            | "prima"
            | "senza"
            | "sopra"
            | "sotto"
            | "dentro"
            | "fuori"
    )
}

fn is_italian_function_word(word: &str) -> bool {
    matches!(
        word,
        "di" | "da"
            | "il"
            | "lo"
            | "la"
            | "gli"
            | "le"
            | "un"
            | "una"
            | "uno"
            | "che"
            | "non"
            | "per"
            | "con"
            | "del"
            | "della"
            | "dei"
            | "delle"
            | "nel"
            | "nella"
            | "sul"
            | "sulla"
            | "al"
            | "alla"
            | "mi"
            | "ti"
            | "si"
            | "ci"
            | "vi"
            | "ne"
            | "ma"
            | "se"
            | "e"
            | "o"
    )
}

fn has_unconfigured_italian_markers(words: &[String], allowed: &AllowedScripts) -> bool {
    if allowed.italian {
        return false;
    }
    if matches!(words, [word] if word == "ciao")
        || words.iter().any(|w| matches!(w.as_str(), "grazie" | "prego" | "scusa"))
    {
        return true;
    }
    if words
        .windows(2)
        .any(|pair| pair[0] == "per" && pair[1] == "favore")
    {
        return true;
    }
    let mut strict_hits: HashSet<&str> = HashSet::new();
    let mut total_hits: usize = 0;
    for word in words {
        if is_strict_italian_word(word) {
            strict_hits.insert(word.as_str());
            total_hits += 1;
        } else if is_italian_function_word(word) {
            total_hits += 1;
        }
    }
    strict_hits.len() >= 2 || (!strict_hits.is_empty() && total_hits >= 2)
}

fn has_unconfigured_french_markers(words: &[String], allowed: &AllowedScripts) -> bool {
    if allowed.french {
        return false;
    }
    if matches!(words, [word] if matches!(word.as_str(), "merci" | "bonjour" | "bonsoir"))
        || words.windows(2).any(|pair| {
            matches!(pair[0].as_str(), "merci" | "bonjour" | "bonsoir")
                && matches!(pair[1].as_str(), "beaucoup" | "madame" | "monsieur" | "bien" | "tout")
        })
    {
        return true;
    }
    if words.windows(4).any(|win| {
        win[0] == "s"
            && win[1] == "il"
            && win[2] == "vous"
            && matches!(win[3].as_str(), "plaît" | "plait")
    }) {
        return true;
    }
    if words.iter().any(|w| w == "pardon")
        && (words.len() == 1
            || words.iter().any(|w| {
                matches!(
                    w.as_str(),
                    "oui" | "non" | "je" | "vous" | "madame" | "monsieur" | "excusez" | "désolé" | "desole"
                )
            }))
    {
        return true;
    }
    false
}

fn has_unconfigured_german_markers(words: &[String], allowed: &AllowedScripts) -> bool {
    if allowed.german {
        return false;
    }
    if matches!(words, [word] if matches!(word.as_str(), "danke" | "bitte"))
        || words.iter().any(|w| matches!(w.as_str(), "entschuldigung" | "tschüss" | "tschuss"))
        || words.windows(2).any(|pair| {
            matches!(pair[0].as_str(), "danke" | "bitte") && pair[1] == "sehr"
        }) {
        return true;
    }
    words
        .windows(2)
        .any(|pair| pair[0] == "guten" && matches!(pair[1].as_str(), "tag" | "morgen" | "abend"))
}

/// Consume the entire word, longest syllable first. Each step advances past
/// at least one syllable, including when the recognizer joins or stretches them.
fn coo_syllables(mut word: &str, shuruk: bool) -> Option<(usize, bool)> {
    const SYLLABLES: &[&str] = &[
        "agoo", "goo", "agu", "aga", "buh", "wah", "ooh", "aah", "ahh", "ba", "ga", "gu", "ha",
        "אגו", "גה", "גא", "בה", "גו", "חה", "ואה", "агу", "гу", "ба", "га", "ха", "уа",
    ];
    let mut count = 0;
    let mut emphatic = true;
    while !word.is_empty() {
        let &stem = SYLLABLES.iter().find(|&&s| word.starts_with(s))?;
        word = &word[stem.len()..];
        // Keep a child's animal imitation ("baa") distinct from a repeated "ba".
        if stem != "ba" {
            word = word.trim_start_matches(|c| stem.ends_with(c));
        }
        if matches!(stem, "ga" | "gu") {
            word = word.trim_start_matches('h');
        }
        emphatic &= matches!(stem, "agoo" | "agu" | "агу") || (stem == "אגו" && shuruk);
        count += 1;
    }
    // Two joined syllables can be a name or real word (Gaga, баба, губа).
    (count != 2 || emphatic).then_some((count, emphatic))
}

/// A single lexical word keeps the whole utterance. Never decide from a
/// truncated prefix, even if the rest of a long transcript looks like noise.
fn only_vocalizations(text: &str, words: &[String], tagged: bool) -> bool {
    const SUSTAINED: &[&str] = &[
        "mmm", "ahhh", "hmmm", "agooo", "aguuu", "אההה", "מממ", "אממ", "אגווו",
        "эмм", "ммм", "хммм", "ааа", "ууу", "эээ", "агууу",
    ];
    if text.len() > 512 || words.len() > 64 || text.contains('?') || text.chars().any(char::is_numeric)
    {
        return false;
    }
    // Preserve explicit /o/ as in Hebrew אֵגוֹ (ego). Only /u/ supports a repeated coo.
    if text.contains("וֹ") || text.contains('וֹ') {
        return false;
    }
    let shuruk = text.contains("וּ") || text.contains('וּ');
    let mut syllables = 0;
    let mut emphatic = 0;
    for (i, word) in words.iter().enumerate() {
        let w = word.as_str();
        let length = w.chars().count();
        if length > 64 {
            return false;
        }
        // Only tolerate an affirmative or clipped syllable *between* coos.
        if i > 0 && i + 1 < words.len() && matches!(w, "ага" | "гуг") {
            continue;
        }
        let sustained = SUSTAINED.iter().any(|stem| {
            w.strip_prefix(stem).is_some_and(|tail| tail.chars().all(|c| stem.ends_with(c)))
        });
        if sustained {
            if words.len() == 1 {
                return true;
            }
            syllables += 1;
            emphatic += 1;
            continue;
        }
        if tagged && matches!(w, "uh" | "huh" | "um") {
            syllables += 1;
            continue;
        }
        let Some((count, strong)) = coo_syllables(w, shuruk) else {
            return false;
        };
        syllables += count;
        if strong || length >= 4 || (tagged && matches!(w, "ooh" | "aah")) {
            emphatic += count;
        }
    }
    syllables >= 3 || emphatic >= 2
}

/// Suppress 1-character alphabetic fragments (`"A"`, `"g"`) and common 2–3 char non-English noise
/// tokens (`"Ja."`, `"Oui."`, `"Si."`) when their source locale is not configured, while preserving
/// real short English words (`"no"`, `"yes"`, `"ok"`, `"go"`, `"on"`, `"up"`, `"hi"`, `"stop"`).
fn is_short_noise_fragment(cleaned: &str, words: &[String], allowed: &AllowedScripts) -> bool {
    let has_digit = cleaned.chars().any(|c| c.is_ascii_digit());
    if has_digit {
        return false;
    }
    let alpha_count = cleaned.chars().filter(|c| c.is_alphabetic()).count();
    if alpha_count == 1 {
        return true;
    }
    if words.len() == 1 {
        let w = words[0].as_str();
        if !allowed.germanic_ja && matches!(w, "ja" | "tja" | "nja" | "ach" | "nee") {
            return true;
        }
        if !allowed.french && matches!(w, "oui" | "non") {
            return true;
        }
        if !allowed.spanish && !allowed.italian && !allowed.other_romance && w == "si" {
            return true;
        }
    }
    false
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

/// Strips at most 2 isolated non-household script characters ONLY when every disallowed character
/// is embedded directly inside a word alongside an allowed household-script letter in a
/// predominantly valid household utterance (`allowed >= 6` and `disallowed / total <= 20%`).
///
/// Gemini Live `outputTranscription` occasionally emits a 1–2 char BPE glyph slip inside a valid
/// Russian/Hebrew word (e.g. `"Поставил тайمر на 3 минуты."` with 2 Arabic letters fused onto
/// Cyrillic `"тай"`). Genuine foreign words or clauses (`"Hello こんにちは"`, `"Hello מר"`,
/// `"مرحبا"`) are never stripped and remain rejected as `None`.
pub fn strip_isolated_midword_bpe_glitch(
    cleaned: &str,
    spoken_languages: &[String],
) -> Option<String> {
    let allowed = AllowedScripts::from_languages(spoken_languages);
    let chars: Vec<char> = cleaned.chars().collect();
    let mut allowed_letters = 0usize;
    let mut disallowed_indices = Vec::new();
    for (idx, &ch) in chars.iter().enumerate() {
        let Some(script) = classify_char_script(ch) else {
            continue;
        };
        if script == ScriptKind::Latin || allowed.allows_script(script) {
            allowed_letters += 1;
        } else {
            disallowed_indices.push(idx);
        }
    }
    if disallowed_indices.is_empty() {
        return Some(cleaned.to_string());
    }
    let total_letters = allowed_letters + disallowed_indices.len();
    if allowed_letters < 6
        || disallowed_indices.len() > 2
        || disallowed_indices.len() * 5 > total_letters
    {
        return None;
    }
    // Every disallowed character must live inside a whitespace-delimited token that ALSO contains
    // at least one allowed non-Latin/Latin household letter (never a standalone foreign word).
    let mut token_start = 0usize;
    while token_start < chars.len() {
        if chars[token_start].is_whitespace() {
            token_start += 1;
            continue;
        }
        let mut token_end = token_start;
        while token_end < chars.len() && !chars[token_end].is_whitespace() {
            token_end += 1;
        }
        let mut tok_allowed = 0usize;
        let mut tok_disallowed = 0usize;
        for &ch in &chars[token_start..token_end] {
            if let Some(script) = classify_char_script(ch) {
                if script == ScriptKind::Latin || allowed.allows_script(script) {
                    tok_allowed += 1;
                } else {
                    tok_disallowed += 1;
                }
            }
        }
        if tok_disallowed > 0 && tok_allowed == 0 {
            return None;
        }
        token_start = token_end;
    }
    let stripped: String = chars
        .into_iter()
        .enumerate()
        .filter(|(idx, _)| !disallowed_indices.contains(idx))
        .map(|(_, ch)| ch)
        .collect();
    Some(stripped)
}

/// Sanitizes a live model `outputTranscription` caption and validates its scripts against
/// `spoken_languages` so out-of-locale scripts (e.g. CJK/Arabic/Devanagari when `["en", "he", "ru"]`)
/// never reach UI captions, while preserving legitimate mixed-script household utterances and
/// tolerating isolated 1–2 char mid-word BPE caption glitches without dead-muting spoken replies.
pub fn sanitize_output_caption_for_locale(
    raw: &str,
    spoken_languages: &[String],
) -> Option<String> {
    let cleaned = crate::voice::sanitize_live_output_caption(raw)
        .trim_start()
        .to_string();
    if cleaned.trim().is_empty() {
        return None;
    }
    let candidate = strip_isolated_midword_bpe_glitch(&cleaned, spoken_languages)?;
    let allowed = AllowedScripts::from_languages(spoken_languages);
    let words = extract_lowercase_alpha_words(&candidate);
    locale_suppression_reason(&candidate, &words, &allowed)
        .is_none()
        .then_some(candidate)
}

/// Infer a unique household language from script, allowing Latin names in non-Latin speech.
pub fn transcript_reply_language<'a>(raw: &str, spoken: &'a [String]) -> Option<&'a str> {
    let clean = sanitize_input_transcript(raw, spoken)?;
    let letters = clean.chars().filter(|c| c.is_alphabetic());
    if letters.clone().nth(1).is_none() {
        return None;
    }
    let mut non_latin = letters.filter_map(classify_char_script).filter(|&s| s != ScriptKind::Latin);
    let script = non_latin.next().unwrap_or(ScriptKind::Latin);
    if non_latin.any(|s| s != script) {
        return None;
    }
    if spoken.len() > 1 && script == ScriptKind::Latin {
        let words = extract_lowercase_alpha_words(&clean);
        if words.is_empty()
            || words
                .iter()
                .all(|w| matches!(w.as_str(), "stop" | "ok" | "okay" | "hey" | "quack"))
        {
            return None;
        }
    }
    let mut candidates = spoken.iter().filter(|lang| {
        AllowedScripts::from_languages(std::slice::from_ref(*lang)).allows_script(script)
    });
    let candidate = candidates.next()?;
    candidates.next().is_none().then_some(candidate.as_str())
}

/// Classifies a live `inputAudioTranscription` string with an explicit suppression reason.
pub fn classify_input_transcript(raw: &str, spoken_languages: &[String]) -> AsrFilterOutcome {
    if raw.trim().is_empty() {
        return AsrFilterOutcome::Suppressed { reason: "empty" };
    }

    let (cleaned, tagged) = strip_noise_artifacts(raw);
    let matching = asr_match_text(&cleaned);
    if !matching.chars().any(char::is_alphanumeric) {
        return AsrFilterOutcome::Suppressed {
            reason: "noise_artifact",
        };
    }

    let allowed = AllowedScripts::from_languages(spoken_languages);

    let words = extract_lowercase_alpha_words(&cleaned);
    if let Some(reason) = locale_suppression_reason(&cleaned, &words, &allowed) {
        return AsrFilterOutcome::Suppressed { reason };
    }
    // Keep the original spelling for locale rules and the caption.
    let words = match matching {
        Cow::Borrowed(_) => words,
        Cow::Owned(s) => extract_lowercase_alpha_words(&s),
    };
    if only_vocalizations(&cleaned, &words, tagged) {
        return AsrFilterOutcome::Suppressed { reason: "non_lexical" };
    }
    if is_short_noise_fragment(&cleaned, &words, &allowed) {
        return AsrFilterOutcome::Suppressed {
            reason: "short_fragment",
        };
    }

    AsrFilterOutcome::Accepted(cleaned)
}

fn locale_suppression_reason(cleaned: &str, words: &[String], allowed: &AllowedScripts) -> Option<&'static str> {
    if cleaned.chars().filter_map(classify_char_script)
        .any(|script| script != ScriptKind::Latin && !allowed.allows_script(script))
    {
        return Some("disallowed_script");
    }
    // A foreign spelling in a known media command is title metadata.
    // Keep the language-specific phrase and unconfigured-script checks intact.
    ((has_unconfigured_accented_latin(words, allowed)
        && crate::music_cache::extract_play_intent(&asr_match_text(cleaned)).is_none())
        || has_unconfigured_spanish_markers(cleaned, words, allowed)
        || has_unconfigured_italian_markers(words, allowed)
        || has_unconfigured_french_markers(words, allowed)
        || has_unconfigured_german_markers(words, allowed))
        .then_some("unconfigured_latin_locale")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn en_he_ru() -> Vec<String> {
        vec!["en".into(), "he".into(), "ru".into()]
    }

    #[test]
    fn kitchen_replay_vocalizations_do_not_authorize_turns_in_three_languages() {
        let langs = en_he_ru();
        for noise in [
            "ba ba ba ba!", "Ga-ga-ga", "goo goo gah gah", "mmm...", "ahhh",
            "בה בה בה", "אההה", "גא גא גא", "эммм", "агу-агу", "ба ба ба ба",
            "babababa", "bababa googoogah", "agugugu", "גו גו גא", "בהבהבה",
            "бабабаба", "агу гу гагага", "агу гуг ага гагага", "гугугу", "гу гу агу",
            "[baby babbling]", "(background chatter)", "[crying] uh huh uh",
        ] {
            assert!(sanitize_input_transcript(noise, &langs).is_none(), "accepted {noise:?}");
        }
        for request in [
            "go", "no", "yes", "mom", "again", "play Gaga", "Gaga", "La La Land", "ba ba black sheep",
            "stop stop stop", "shh stop", "5", "אה כן", "לא", "די", "כן", "שוב", "עוד", "נגן גאגא",
            "ага", "ага ага ага", "да да да", "нет", "стоп", "ещё", "включи Baby Shark", "мама",
        ] {
            assert!(sanitize_input_transcript(request, &langs).is_some(), "lost {request:?}");
        }
    }

    #[test]
    fn suppresses_repeated_coos_across_stress_marks_and_word_boundaries() {
        let langs = en_he_ru();
        for noise in [
            "Goooo, gaaaah!", "buh-buh-buh", "ba\u{301} ba\u{301} ba\u{301}",
            "גּוּ גּוּ גָּה", "גּוּ־גּוּ־גָּא", "בָּהבָּהבָּה", "גו\u{200f}גוּגא",
            "А\u{301}гу-а\u{301}гу", "Ба\u{301}-ба\u{301}-ба\u{301}",
            "Агууу, гу-гу", "Ba-ba גא-גא ба-ба", "agoo גּוּ га", "אֲגוּ אֲגוּ", "агуагу",
        ] {
            assert_eq!(
                classify_input_transcript(noise, &langs),
                AsrFilterOutcome::Suppressed { reason: "non_lexical" },
                "{noise}"
            );
        }
    }

    #[test]
    fn ambiguous_words_and_marked_replies_keep_their_original_spelling() {
        let langs = en_he_ru();
        for text in [
            "baba baba", "Baa baa baa", "Gaga Gaga", "goo goo", "uh-huh", "hmm?", "um?",
            "בָּא בָּא בָּא", "אֵגוֹ", "אגו", "בּוּבָּה", "אַגָּדָה", "כֵּן", "לֹא",
            "баба баба", "Гага", "губа губа", "а-га", "у-гу", "еще\u{308}",
            "Gaga ба ба ба", "גו גו גא עוֹד", "ga ga ga ага", "בָּה בָּה בָּה 3",
            "E-I-E-I-O", "ко-ко-ко", "קוּקוּ!", "play (Baby Remix)", "play *music*",
            "תְּנַגֵּן אֶת Étoile של Brönd", "агу, включи музыку", "ba ba ba stop",
            "אֵגוֹ אֲגוּ", "Pen\u{303}a", "ба ба ба ба ага", "Ooh Aah",
        ] {
            assert_eq!(sanitize_input_transcript(text, &langs).as_deref(), Some(text), "{text}");
        }
        let long = format!("{}כן", "גו ".repeat(256));
        assert_eq!(sanitize_input_transcript(&long, &langs), Some(long));
    }

    #[test]
    fn tagged_coos_leave_adjacent_speech_intact() {
        let langs = en_he_ru();
        for tag in ["[baby cooing]", "[baby_babbling]", "[blank_audio]", "*cooing*"] {
            assert_eq!(
                classify_input_transcript(tag, &langs),
                AsrFilterOutcome::Suppressed { reason: "noise_artifact" }
            );
            for text in [format!("כֵּן {tag}"), format!("{tag} כֵּן")] {
                assert_eq!(sanitize_input_transcript(&text, &langs).as_deref(), Some("כֵּן"));
            }
        }
    }

    #[test]
    fn infers_the_unique_household_script_in_a_code_switched_request() {
        let langs = en_he_ru();
        for (text, expected) in [
            ("תשים בבקשה timer לחמש דקות", Some("he")),
            ("תנגן Coldplay", Some("he")),
            ("включи music", Some("ru")),
            ("Set a timer", Some("en")),
            ("תנגן музыку", None),
            ("Stop.", None),
            ("OK.", None),
        ] {
            assert_eq!(transcript_reply_language(text, &langs), expected, "{text}");
        }
        assert_eq!(transcript_reply_language("Stop.", &["en".into()]), Some("en"));
        assert_eq!(transcript_reply_language("включи music", &["ru".into(), "uk".into()]), None);
    }

    #[test]
    fn english_loanwords_titles_and_brands_survive_both_caption_filters() {
        let langs = en_he_ru();
        for text in [
            "What is a prima donna?", "Tell me about a bambino", "Speak in sotto voce",
            "What is a cosa nostra?", "Play Café de Flore", "Hit the piñata de...",
            "Play Danke Schoen", "Play Bonjour Tristesse", "Play Kinder Bueno",
            "Translate gracias", "Play Ciao", "Translate merci", "Translate bitte",
        ] {
            assert_eq!(sanitize_input_transcript(text, &langs).as_deref(), Some(text), "{text}");
            assert_eq!(sanitize_output_caption_for_locale(text, &langs).as_deref(), Some(text), "{text}");
        }
    }

    #[test]
    fn unconfigured_latin_replies_are_suppressed_in_both_directions() {
        for (lang, text) in [
            ("es", "Gracias."), ("es", "Bueno."), ("de", "Danke."), ("de", "Bitte."),
            ("it", "Ciao."), ("fr", "Bonjour."), ("fr", "Merci."),
            ("es", "¡Claro! Son las tres."), ("it", "Sono le tre."),
            ("fr", "Merci beaucoup."), ("de", "Guten Abend."),
        ] {
            assert_eq!(sanitize_input_transcript(text, &en_he_ru()), None, "{text}");
            assert_eq!(sanitize_output_caption_for_locale(text, &en_he_ru()), None, "{text}");
            assert_eq!(sanitize_output_caption_for_locale(text, &[lang.into()]).as_deref(), Some(text));
        }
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
            "<speech>",
            "</speech>",
            "[speech]",
            "[no speech]",
            "{pause}",
            "<no_speech>",
            "<ctrl46>",
            "<no ",
            "<spe",
            "speech>",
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

        assert_eq!(
            classify_input_transcript("great speech", &langs),
            AsrFilterOutcome::Accepted("great speech".into())
        );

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

    #[test]
    fn suppresses_unconfigured_accented_latin_romance_phrases_and_short_fragments() {
        let langs = en_he_ru();

        // Accented Latin (Hungarian / Spanish) & pure-ASCII Spanish / Italian hallucinations.
        for sample in [
            "Édes kis lovacskám.",
            "Esos celos se mató a",
            "dejar tu luz",
            "andavo a vedere",
            "mierda",
        ] {
            assert_eq!(
                classify_input_transcript(sample, &langs),
                AsrFilterOutcome::Suppressed {
                    reason: "unconfigured_latin_locale"
                },
                "expected unconfigured_latin_locale for {sample:?}"
            );
            assert_eq!(sanitize_input_transcript(sample, &langs), None);
        }

        // Same phrases are accepted once their language is configured.
        assert_eq!(
            classify_input_transcript("Édes kis lovacskám.", &["en".into(), "hu".into()]),
            AsrFilterOutcome::Accepted("Édes kis lovacskám.".into())
        );
        assert_eq!(
            classify_input_transcript("Esos celos se mató a", &["en".into(), "es".into()]),
            AsrFilterOutcome::Accepted("Esos celos se mató a".into())
        );
        assert_eq!(
            classify_input_transcript("dejar tu luz", &["en".into(), "es".into()]),
            AsrFilterOutcome::Accepted("dejar tu luz".into())
        );
        assert_eq!(
            classify_input_transcript("andavo a vedere", &["en".into(), "it".into()]),
            AsrFilterOutcome::Accepted("andavo a vedere".into())
        );
        assert_eq!(
            classify_input_transcript("mierda", &["en".into(), "es".into()]),
            AsrFilterOutcome::Accepted("mierda".into())
        );

        // 1-char alphabetic fragments & unconfigured 2-3 char non-English noise tokens.
        for fragment in ["A", "g", "Ja."] {
            assert_eq!(
                classify_input_transcript(fragment, &langs),
                AsrFilterOutcome::Suppressed {
                    reason: "short_fragment"
                },
                "expected short_fragment for {fragment:?}"
            );
        }
        assert_eq!(
            classify_input_transcript("Ja.", &["en".into(), "de".into()]),
            AsrFilterOutcome::Accepted("Ja.".into())
        );

        // Preserve real short English, Hebrew, and Russian words.
        for valid_short in [
            "no", "yes", "ok", "go", "on", "up", "hi", "stop", "כן", "לא", "да", "нет",
        ] {
            assert_eq!(
                classify_input_transcript(valid_short, &langs),
                AsrFilterOutcome::Accepted(valid_short.into()),
                "expected acceptance for short word {valid_short:?}"
            );
        }
    }

    #[test]
    fn suppresses_unconfigured_romance_and_germanic_short_hallucinations() {
        let langs = en_he_ru();
        let es_samples = [
            "gracias",
            "bueno",
            "buenas",
            "por favor",
            "perdón",
            "disculpa",
            "vale",
            "esos",
            "celos",
        ];
        let it_samples = ["ciao", "grazie", "prego", "per favore", "scusa"];
        let fr_samples = ["merci", "bonjour", "s'il vous plaît", "pardon"];
        let de_samples = ["danke", "bitte", "entschuldigung", "tschüss"];

        for sample in es_samples
            .iter()
            .chain(it_samples.iter())
            .chain(fr_samples.iter())
            .chain(de_samples.iter())
        {
            assert_eq!(
                classify_input_transcript(sample, &langs),
                AsrFilterOutcome::Suppressed {
                    reason: "unconfigured_latin_locale"
                },
                "expected suppression for unconfigured short phrase {sample:?}"
            );
            assert_eq!(sanitize_input_transcript(sample, &langs), None);
        }

        // Cross-check: configuring one Romance language does not unblock others.
        assert_eq!(
            classify_input_transcript("perdón", &["en".into(), "fr".into()]),
            AsrFilterOutcome::Suppressed {
                reason: "unconfigured_latin_locale"
            }
        );
        assert_eq!(
            classify_input_transcript("merci", &["en".into(), "fr".into()]),
            AsrFilterOutcome::Accepted("merci".into())
        );
        assert_eq!(
            classify_input_transcript("grazie", &["en".into(), "it".into()]),
            AsrFilterOutcome::Accepted("grazie".into())
        );
        assert_eq!(
            classify_input_transcript("por favor", &["en".into(), "es".into()]),
            AsrFilterOutcome::Accepted("por favor".into())
        );
        assert_eq!(
            classify_input_transcript("tschüss", &["en".into(), "de".into()]),
            AsrFilterOutcome::Accepted("tschüss".into())
        );

        // Preserve legitimate mixed-script household utterances.
        for mixed in ["Play שיר של שלמה ארצי", "включи music"] {
            assert_eq!(
                sanitize_input_transcript(mixed, &langs),
                Some(mixed.to_string()),
                "mixed household utterance must be preserved: {mixed:?}"
            );
        }
    }

    #[test]
    fn sanitize_output_caption_for_locale_blocks_out_of_locale_scripts_and_preserves_mixed() {
        let langs = en_he_ru();
        for allowed_caption in [
            "Playing שיר של שלמה ארצי",
            "Play שיר של שלמה ארצי",
            "включи music",
            "Here is your timer!",
            "<no_speech> שלום",
        ] {
            let out = sanitize_output_caption_for_locale(allowed_caption, &langs);
            assert!(out.is_some(), "expected accepted output caption for {allowed_caption:?}");
        }
        assert_eq!(
            sanitize_output_caption_for_locale("<no_speech> שלום", &langs).as_deref(),
            Some("שלום")
        );

        for blocked in [
            "こんにちは",
            "今天天气真好",
            "مرحبا كيف حالك",
            "नमस्ते दुनिया",
            "Hello こんにちは",
            "Поставил مر на 3 минуты.",
            "<noise> [laughter]",
            "No speech.",
        ] {
            assert_eq!(
                sanitize_output_caption_for_locale(blocked, &langs),
                None,
                "expected output caption suppression for {blocked:?}"
            );
        }

        // Isolated 2-char mid-word BPE glyph glitch inside a predominantly Cyrillic reply must
        // strip the stray glyphs rather than dead-muting the entire spoken response.
        assert_eq!(
            sanitize_output_caption_for_locale("Поставил тайمر на 3 минуты.", &langs).as_deref(),
            Some("Поставил тай на 3 минуты.")
        );
    }
}
