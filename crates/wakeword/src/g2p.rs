// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Zero-training Multilingual Text → ZIPA IPA Phoneme Slot-Graph Compiler.
//!
//! Converts any arbitrary wake phrase typed in Settings — in English, Hebrew (voweled or
//! unvoweled), Russian Cyrillic, Romance/Latin scripts, or mixed-script combinations — into
//! accent-tolerant ZIPA IPA phoneme slot sequences (`CompiledPhrase`) in `< 1 ms`, with
//! length- and sensitivity-calibrated CTC thresholds.

use std::collections::HashSet;

use crate::ctc_kws::{CompiledPhrase, PhoneSlot};
use crate::engine::WakeSensitivityLevel;

/// Exact 127-token IPA vocabulary of `zipa-small-crctc-multi-lang` (`tokens.txt`, `CC-BY-4.0`).
pub const ZIPA_TOKENS: [&str; 127] = [
    "<blk>", "<sos/eos>", "<unk>", "▁", "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k",
    "l", "m", "n", "o", "p", "q", "r", "s", "t", "u", "v", "w", "x", "y", "z", "æ", "ç", "ð",
    "ø", "ħ", "ŋ", "œ", "ǀ", "ǁ", "ǂ", "ǃ", "ɐ", "ɑ", "ɒ", "ɓ", "ɔ", "ɕ", "ɖ", "ɗ", "ɘ", "ə",
    "ɛ", "ɜ", "ɞ", "ɟ", "ɠ", "ɢ", "ɣ", "ɤ", "ɥ", "ɦ", "ɧ", "ɨ", "ɪ", "ɬ", "ɭ", "ɮ", "ɯ", "ɰ",
    "ɱ", "ɲ", "ɳ", "ɴ", "ɵ", "ɶ", "ɸ", "ɹ", "ɺ", "ɻ", "ɽ", "ɾ", "ʀ", "ʁ", "ʂ", "ʃ", "ʄ", "ʈ",
    "ʉ", "ʊ", "ʋ", "ʌ", "ʍ", "ʎ", "ʏ", "ʐ", "ʑ", "ʒ", "ʔ", "ʕ", "ʘ", "ʙ", "ʛ", "ʜ", "ʝ", "ʟ",
    "ʡ", "ʢ", "ʰ", "ʲ", "ʷ", "ʼ", "ː", "˞", "ˠ", "ˤ", "̃", "̚", "̥", "̩", "̪", "̴", "̺", "β", "θ",
    "χ", "ᶑ", "ⱱ",
];

/// Maximum number of user-typed custom open-vocabulary wake phrases supported simultaneously.
pub const MAX_CUSTOM_WAKE_PHRASES: usize = 4;
/// Minimum/maximum character length for a user-typed custom wake phrase.
pub const MIN_PHRASE_CHARS: usize = 2;
pub const MAX_PHRASE_CHARS: usize = 48;

/// Looks up one IPA symbol in [`ZIPA_TOKENS`].
pub fn token_id(sym: &str) -> Option<usize> {
    ZIPA_TOKENS.iter().position(|&t| t == sym)
}

/// Converts a slice of IPA symbol names into a deduplicated [`PhoneSlot`].
fn slot(syms: &[&str]) -> PhoneSlot {
    let mut ids = Vec::with_capacity(syms.len());
    for &s in syms {
        if let Some(id) = token_id(s)
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    }
    PhoneSlot::new(ids)
}

/// Accent-tolerant acoustic equivalence classes mapping canonical IPA phonemes to ZIPA token sets.
fn class_slot(phoneme: &str) -> PhoneSlot {
    match phoneme {
        // Vowels (accent-tolerant across US/UK/AU/IE/IN/IL/RU)
        "a" => slot(&["a", "ɑ", "æ", "ɐ", "ʌ", "ɒ"]),
        "æ" => slot(&["æ", "a", "ɛ", "ɑ", "ɐ", "ʌ"]),
        "ɑ" => slot(&["ɑ", "a", "ɒ", "ɔ", "ɐ", "ʌ"]),
        "ɔ" => slot(&["ɔ", "o", "ɒ", "ɑ", "o"]),
        "ʌ" => slot(&["ʌ", "ɐ", "ə", "ɜ", "a", "ɑ", "ɔ"]),
        "ə" => slot(&["ə", "ɐ", "ʌ", "ɜ", "ɞ", "ɘ", "ɵ", "ɪ", "ɛ", "e", "a", "o"]),
        "e" => slot(&["e", "ɛ", "ɪ", "i", "j", "ə"]),
        "ɛ" => slot(&["ɛ", "e", "æ", "ə", "ɪ"]),
        "i" => slot(&["i", "ɪ", "j", "ɨ", "e"]),
        "ɪ" => slot(&["ɪ", "i", "e", "ɛ", "ə", "ɨ"]),
        "ɨ" => slot(&["ɨ", "ɪ", "i", "ə", "ɯ"]),
        "o" => slot(&["o", "ɔ", "ɒ", "u", "ʊ", "ə", "ɐ", "a", "ɑ"]),
        "u" => slot(&["u", "ʊ", "ʉ", "o", "w"]),
        "ʊ" => slot(&["ʊ", "u", "o", "ə", "ʌ"]),
        "V" => slot(&["a", "e", "ɛ", "i", "ɪ", "o", "ɔ", "u", "ʊ", "ə", "ɐ", "ɑ", "ʌ", "æ"]),

        // Plosives
        "p" => slot(&["p", "b"]),
        "b" => slot(&["b", "p", "β", "v"]),
        "t" => slot(&["t", "d", "ɾ", "ʈ"]),
        "d" => slot(&["d", "t", "ɾ", "ð", "ɖ"]),
        "k" => slot(&["k", "q", "g"]),
        "g" => slot(&["g", "k", "ɣ"]),

        // Fricatives & affricates
        "f" => slot(&["f", "v", "ɸ", "p"]),
        "v" => slot(&["v", "ʋ", "w", "f", "β", "b"]),
        "s" => slot(&["s", "z", "ʃ", "ɕ", "ʂ", "θ"]),
        "z" => slot(&["z", "s", "ʒ", "ʐ", "ð"]),
        "ʃ" => slot(&["ʃ", "ʂ", "ɕ", "s", "ʒ"]),
        "ʒ" => slot(&["ʒ", "ʐ", "ʑ", "z", "ʃ"]),
        "θ" => slot(&["θ", "s", "f", "t"]),
        "ð" => slot(&["ð", "d", "z", "v"]),
        "h" => slot(&["h", "ɦ", "x", "χ", "ħ"]),
        "x" => slot(&["x", "χ", "ħ", "h", "ɦ", "k"]),

        // Nasals & liquids & glides
        "m" => slot(&["m", "ɱ", "n"]),
        "n" => slot(&["n", "ŋ", "ɲ", "ɳ", "m"]),
        "ŋ" => slot(&["ŋ", "n", "g", "k"]),
        "l" => slot(&["l", "ɭ", "ʟ", "ʎ", "w", "o"]),
        "r" => slot(&["ɹ", "r", "ɾ", "ʁ", "ɻ", "ʀ", "ɽ", "˞", "ɜ"]),
        "w" => slot(&["w", "v", "ʋ", "u", "ʊ", "o", "l"]),
        "j" => slot(&["j", "i", "ɪ", "e"]),

        // Fallback single symbol
        other => slot(&[other]),
    }
}

fn phones_to_slots(phones: &[&str]) -> Vec<PhoneSlot> {
    phones
        .iter()
        .map(|p| class_slot(p))
        .filter(|s| !s.variants.is_empty())
        .collect()
}

/// Computes the empirically calibrated CTC threshold (negative nats per phone) for a compiled
/// phrase given its slot length, household sensitivity, and whether external media is playing.
pub fn calibrated_threshold(
    slot_count: usize,
    sensitivity: WakeSensitivityLevel,
    media_playing: bool,
) -> f32 {
    let base: f32 = match slot_count {
        0..=4 => -0.85,
        5 => -1.00,
        6..=7 => -1.15,
        _ => -1.10,
    };
    let sens_delta: f32 = match sensitivity {
        WakeSensitivityLevel::Less => 0.18,
        WakeSensitivityLevel::Normal => 0.0,
        WakeSensitivityLevel::More => -0.18,
    };
    let media_delta: f32 = if media_playing { 0.08 } else { 0.0 };
    (base + sens_delta + media_delta).clamp(-1.85, -0.45)
}

/// Generates a stable, collision-free lowercase ASCII slug ID for a custom typed wake phrase.
pub fn custom_phrase_id(phrase: &str) -> String {
    let canonical = phrase.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut slug = String::with_capacity(canonical.len() + 12);
    let mut prev_us = false;
    let mut has_non_space_punct = false;
    for ch in canonical.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_us = false;
        } else if ch.is_whitespace() {
            if !prev_us && !slug.is_empty() {
                slug.push('_');
                prev_us = true;
            }
        } else {
            if !ch.is_alphabetic() {
                has_non_space_punct = true;
            }
            if !prev_us && !slug.is_empty() {
                slug.push('_');
                prev_us = true;
            }
        }
    }
    let slug = slug.trim_matches('_');
    if !slug.is_empty() && canonical.is_ascii() && !has_non_space_punct {
        format!("phrase_{slug}")
    } else {
        // Deterministic FNV-1a 32-bit hash over canonical lowercase phrase so non-ASCII scripts
        // and punctuation variants (`good morning` vs `good-morning`) never collide.
        let mut h: u32 = 0x811c_9dc5;
        for b in canonical.to_lowercase().as_bytes() {
            h ^= *b as u32;
            h = h.wrapping_mul(0x0100_0193);
        }
        if slug.is_empty() {
            format!("phrase_{h:08x}")
        } else {
            format!("phrase_{slug}_{h:04x}", h = h & 0xffff)
        }
    }
}

fn is_hebrew(c: char) -> bool {
    ('\u{0590}'..='\u{05FF}').contains(&c)
}

fn is_cyrillic(c: char) -> bool {
    ('\u{0400}'..='\u{04FF}').contains(&c)
}

fn infer_language_hint(phrase: &str) -> Option<String> {
    let trimmed = phrase.trim();
    if trimmed.eq_ignore_ascii_case("hey quack") || trimmed.eq_ignore_ascii_case("ok quack") {
        // Brand wake word is spoken before any household language.
        return None;
    }
    let mut he = 0usize;
    let mut ru = 0usize;
    let mut lat = 0usize;
    for c in trimmed.chars() {
        if is_hebrew(c) {
            he += 1;
        } else if is_cyrillic(c) {
            ru += 1;
        } else if c.is_ascii_alphabetic() {
            lat += 1;
        }
    }
    if he > 0 && ru == 0 && lat == 0 {
        Some("he".into())
    } else if ru > 0 && he == 0 && lat == 0 {
        Some("ru".into())
    } else if lat > 0 && he == 0 && ru == 0 {
        Some("en".into())
    } else {
        None
    }
}

/// English high-precision lexicon for common wake/assistant/household words.
fn english_lexicon(word: &str) -> Option<Vec<&'static str>> {
    let p: &[&str] = match word {
        "hey" => &["h", "e"],
        "hi" => &["h", "a", "j"],
        "ok" | "okay" => &["o", "k", "e"],
        "quack" => &["k", "w", "æ", "k"],
        "quackie" | "quacky" => &["k", "w", "æ", "k", "i"],
        "alfred" => &["æ", "l", "f", "r", "ə", "d"],
        "jarvis" => &["d", "ʒ", "ɑ", "r", "v", "ɪ", "s"],
        "computer" => &["k", "ə", "m", "p", "j", "u", "t", "ə", "r"],
        "hello" => &["h", "ə", "l", "o"],
        "good" => &["g", "ʊ", "d"],
        "morning" => &["m", "ɔ", "r", "n", "ɪ", "ŋ"],
        "night" => &["n", "a", "j", "t"],
        "evening" => &["i", "v", "n", "ɪ", "ŋ"],
        "stop" => &["s", "t", "ɑ", "p"],
        "snooze" => &["s", "n", "u", "z"],
        "quiet" => &["k", "w", "a", "j", "ə", "t"],
        "silence" => &["s", "a", "j", "l", "ə", "n", "s"],
        "pause" => &["p", "ɔ", "z"],
        "duck" => &["d", "ʌ", "k"],
        "ducky" => &["d", "ʌ", "k", "i"],
        "buddy" => &["b", "ʌ", "d", "i"],
        "home" => &["h", "o", "m"],
        "house" => &["h", "a", "u", "s"],
        "kitchen" => &["k", "ɪ", "t", "ʃ", "ə", "n"],
        "music" => &["m", "j", "u", "z", "ɪ", "k"],
        "wake" => &["w", "e", "k"],
        "listen" => &["l", "ɪ", "s", "ə", "n"],
        "assistant" => &["ə", "s", "ɪ", "s", "t", "ə", "n", "t"],
        "echo" => &["ɛ", "k", "o"],
        "nova" => &["n", "o", "v", "ə"],
        "luna" => &["l", "u", "n", "ə"],
        "atlas" => &["æ", "t", "l", "ə", "s"],
        "orion" => &["ɔ", "r", "a", "j", "ə", "n"],
        "alexa" => &["ə", "l", "ɛ", "k", "s", "ə"],
        "siri" => &["s", "ɪ", "r", "i"],
        "google" => &["g", "u", "g", "ə", "l"],
        "nabu" => &["n", "ɑ", "b", "u"],
        "mycroft" => &["m", "a", "j", "k", "r", "ɔ", "f", "t"],
        "yo" => &["j", "o"],
        "yoav" => &["j", "o", "ɑ", "v"],
        "maya" => &["m", "ɑ", "j", "ə"],
        "alex" => &["æ", "l", "ɛ", "k", "s"],
        "max" => &["m", "æ", "k", "s"],
        "friday" => &["f", "r", "a", "j", "d", "e"],
        "hal" => &["h", "æ", "l"],
        "ziggy" => &["z", "ɪ", "g", "i"],
        "spark" => &["s", "p", "ɑ", "r", "k"],
        "pixel" => &["p", "ɪ", "k", "s", "ə", "l"],
        "please" => &["p", "l", "i", "z"],
        "thanks" => &["θ", "æ", "ŋ", "k", "s"],
        "thank" => &["θ", "æ", "ŋ", "k"],
        "you" => &["j", "u"],
        _ => return None,
    };
    Some(p.to_vec())
}

/// Rule-based English/Latin G2P for any arbitrary typed word not in the mini-lexicon.
fn english_word_to_phones(word: &str) -> Vec<&'static str> {
    let lower = word.to_ascii_lowercase();
    if let Some(hit) = english_lexicon(&lower) {
        return hit;
    }
    let bytes: Vec<char> = lower.chars().filter(|c| c.is_ascii_alphabetic()).collect();
    let n = bytes.len();
    if n == 0 {
        return Vec::new();
    }
    let mut out: Vec<&'static str> = Vec::with_capacity(n + 2);
    let mut i = 0usize;
    let is_vowel = |c: char| matches!(c, 'a' | 'e' | 'i' | 'o' | 'u' | 'y');

    while i < n {
        let rem = n - i;
        let c0 = bytes[i];
        let c1 = if rem > 1 { bytes[i + 1] } else { '\0' };
        let c2 = if rem > 2 { bytes[i + 2] } else { '\0' };
        let c3 = if rem > 3 { bytes[i + 3] } else { '\0' };

        // 4-letter suffixes/patterns
        if rem >= 4 && c0 == 't' && c1 == 'i' && c2 == 'o' && c3 == 'n' {
            out.extend(["ʃ", "ə", "n"]);
            i += 4;
            continue;
        }
        if rem >= 4 && c0 == 's' && c1 == 'i' && c2 == 'o' && c3 == 'n' {
            out.extend(["ʒ", "ə", "n"]);
            i += 4;
            continue;
        }
        if rem >= 4 && c0 == 'o' && c1 == 'u' && c2 == 'g' && c3 == 'h' {
            out.push("o");
            i += 4;
            continue;
        }

        // 3-letter patterns
        if rem >= 3 && c0 == 'i' && c1 == 'g' && c2 == 'h' {
            out.extend(["a", "j"]);
            i += 3;
            continue;
        }
        if rem >= 3 && c0 == 't' && c1 == 'c' && c2 == 'h' {
            out.extend(["t", "ʃ"]);
            i += 3;
            continue;
        }
        if rem >= 3 && c0 == 'd' && c1 == 'g' && c2 == 'e' {
            out.extend(["d", "ʒ"]);
            i += 3;
            continue;
        }

        // 2-letter consonant & vowel digraphs
        if rem >= 2 {
            match (c0, c1) {
                ('q', 'u') => {
                    out.extend(["k", "w"]);
                    i += 2;
                    continue;
                }
                ('c', 'h') => {
                    out.extend(["t", "ʃ"]);
                    i += 2;
                    continue;
                }
                ('s', 'h') => {
                    out.push("ʃ");
                    i += 2;
                    continue;
                }
                ('t', 'h') => {
                    out.push("θ");
                    i += 2;
                    continue;
                }
                ('p', 'h') => {
                    out.push("f");
                    i += 2;
                    continue;
                }
                ('w', 'h') => {
                    out.push("w");
                    i += 2;
                    continue;
                }
                ('n', 'g') => {
                    out.push("ŋ");
                    i += 2;
                    continue;
                }
                ('c', 'k') => {
                    out.push("k");
                    i += 2;
                    continue;
                }
                ('k', 'n') if i == 0 => {
                    out.push("n");
                    i += 2;
                    continue;
                }
                ('w', 'r') if i == 0 => {
                    out.push("r");
                    i += 2;
                    continue;
                }
                ('e', 'e') | ('e', 'a') | ('i', 'e') => {
                    out.push("i");
                    i += 2;
                    continue;
                }
                ('o', 'o') => {
                    out.push("u");
                    i += 2;
                    continue;
                }
                ('o', 'u') | ('o', 'w') => {
                    out.extend(["a", "u"]);
                    i += 2;
                    continue;
                }
                ('a', 'i') | ('a', 'y') | ('e', 'y') => {
                    out.extend(["e", "j"]);
                    i += 2;
                    continue;
                }
                ('o', 'i') | ('o', 'y') => {
                    out.extend(["ɔ", "j"]);
                    i += 2;
                    continue;
                }
                ('a', 'u') | ('a', 'w') => {
                    out.push("ɔ");
                    i += 2;
                    continue;
                }
                ('o', 'a') => {
                    out.push("o");
                    i += 2;
                    continue;
                }
                ('a', 'r') => {
                    out.extend(["ɑ", "r"]);
                    i += 2;
                    continue;
                }
                ('e', 'r') | ('i', 'r') | ('u', 'r') => {
                    out.extend(["ə", "r"]);
                    i += 2;
                    continue;
                }
                ('o', 'r') => {
                    out.extend(["ɔ", "r"]);
                    i += 2;
                    continue;
                }
                (a, b) if a == b && !is_vowel(a) => {
                    // Collapse doubled consonants (`ll`, `tt`, `ss`, `nn`).
                    i += 1;
                    continue;
                }
                _ => {}
            }
        }

        // Silent final 'e' on multi-syllable/CVCe words.
        if c0 == 'e' && i == n - 1 && n >= 3 && !is_vowel(bytes[i - 1]) {
            i += 1;
            continue;
        }

        // Single-letter rules (including soft c/g before e/i/y).
        match c0 {
            'a' => out.push("æ"),
            'b' => out.push("b"),
            'c' => {
                if matches!(c1, 'e' | 'i' | 'y') {
                    out.push("s");
                } else {
                    out.push("k");
                }
            }
            'd' => out.push("d"),
            'e' => out.push("ɛ"),
            'f' => out.push("f"),
            'g' => {
                if matches!(c1, 'e' | 'i' | 'y') {
                    out.extend(["d", "ʒ"]);
                } else {
                    out.push("g");
                }
            }
            'h' => out.push("h"),
            'i' => out.push("ɪ"),
            'j' => out.extend(["d", "ʒ"]),
            'k' => out.push("k"),
            'l' => out.push("l"),
            'm' => out.push("m"),
            'n' => out.push("n"),
            'o' => out.push("o"),
            'p' => out.push("p"),
            'q' => out.push("k"),
            'r' => out.push("r"),
            's' => out.push("s"),
            't' => out.push("t"),
            'u' => out.push("u"),
            'v' => out.push("v"),
            'w' => out.push("w"),
            'x' => out.extend(["k", "s"]),
            'y' => {
                if i == 0 {
                    out.push("j");
                } else {
                    out.push("i");
                }
            }
            'z' => out.push("z"),
            _ => {}
        }
        i += 1;
    }
    out
}

/// Modern Israeli Hebrew lexicon for common wake/greeting/stop words (unvoweled & voweled).
fn hebrew_lexicon(stripped: &str) -> Option<Vec<&'static str>> {
    let p: &[&str] = match stripped {
        "היי" | "הי" => &["h", "a", "j"],
        "שלום" => &["ʃ", "a", "l", "o", "m"],
        "בוקר" | "בקר" => &["b", "o", "k", "e", "r"],
        "טוב" => &["t", "o", "v"],
        "לילה" => &["l", "a", "j", "l", "a"],
        "ערב" => &["e", "r", "e", "v"],
        "קוואק" | "קווק" | "קואק" | "קוועק" => &["k", "v", "a", "k"],
        "אוקיי" | "אוקי" => &["o", "k", "e", "j"],
        "אלפרד" => &["a", "l", "f", "r", "e", "d"],
        "ג׳ארוויס" | "ג'ארוויס" | "גארוויס" => &["d", "ʒ", "a", "r", "v", "i", "s"],
        "מחשב" => &["m", "a", "x", "ʃ", "e", "v"],
        "עצור" | "תעצור" => &["a", "t", "s", "o", "r"],
        "מספיק" => &["m", "a", "s", "p", "i", "k"],
        "שקט" => &["ʃ", "e", "k", "e", "t"],
        "נודניק" => &["n", "u", "d", "n", "i", "k"],
        "בית" => &["b", "a", "j", "i", "t"],
        "חבר" => &["x", "a", "v", "e", "r"],
        "ברווז" => &["b", "a", "r", "v", "a", "z"],
        "הלו" => &["h", "a", "l", "o"],
        "מה" => &["m", "a"],
        "נשמע" => &["n", "i", "ʃ", "m", "a"],
        "תודה" => &["t", "o", "d", "a"],
        "בבקשה" => &["b", "e", "v", "a", "k", "a", "ʃ", "a"],
        _ => return None,
    };
    Some(p.to_vec())
}

fn is_niqqud(c: char) -> bool {
    ('\u{0591}'..='\u{05C7}').contains(&c)
}

/// Modern Israeli Hebrew G2P (supports both niqqud-voweled and unvoweled ktiv male).
fn hebrew_word_to_phones(word: &str) -> Vec<&'static str> {
    let stripped: String = word
        .chars()
        .filter(|&c| !is_niqqud(c) && c != '\u{05BE}')
        .collect();
    if let Some(hit) = hebrew_lexicon(&stripped) {
        return hit;
    }

    let chars: Vec<char> = word.chars().collect();
    let n = chars.len();
    let mut out: Vec<&'static str> = Vec::with_capacity(n + 2);
    let mut i = 0usize;
    let is_vowel_ph = |p: &str| matches!(p, "a" | "e" | "i" | "o" | "u" | "V");

    while i < n {
        let c = chars[i];
        let next = if i + 1 < n { chars[i + 1] } else { '\0' };

        // Skip cantillation / non-vowel niqqud marks; map explicit vowel niqqud directly.
        if is_niqqud(c) {
            match c {
                '\u{05B7}' | '\u{05B8}' | '\u{05B2}' => out.push("a"), // patach, qamats
                '\u{05B5}' | '\u{05B6}' | '\u{05B1}' => out.push("e"), // tsere, segol
                '\u{05B4}' => out.push("i"),                            // hiriq
                '\u{05B9}' | '\u{05BA}' | '\u{05B3}' => out.push("o"),  // holam
                '\u{05BB}' => out.push("u"),                            // qubuts
                _ => {}
            }
            i += 1;
            continue;
        }

        // Geresh foreign affricates (`ג׳`, `ז׳`, `צ׳`).
        if matches!(next, '׳' | '\'') {
            match c {
                'ג' => {
                    out.extend(["d", "ʒ"]);
                    i += 2;
                    continue;
                }
                'ז' => {
                    out.push("ʒ");
                    i += 2;
                    continue;
                }
                'צ' | 'ץ' => {
                    out.extend(["t", "ʃ"]);
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }

        // Doubled matres lectionis (`וו` -> v/w, `יי` -> j).
        if c == 'ו' && next == 'ו' {
            out.push("v");
            i += 2;
            continue;
        }
        if c == 'י' && next == 'י' {
            out.push("j");
            i += 2;
            continue;
        }

        let cons: Option<&'static str> = match c {
            'א' | 'ע' => {
                // Vowel carrier in Modern Israeli Hebrew.
                if out.last().is_none_or(|p| !is_vowel_ph(p)) {
                    out.push("V");
                }
                None
            }
            'ב' => Some("b"),
            'ג' => Some("g"),
            'ד' => Some("d"),
            'ה' => {
                if i + 1 == n {
                    // Final ה is almost always /a/ or /e/.
                    out.push("a");
                    None
                } else {
                    Some("h")
                }
            }
            'ו' => {
                if i == 0 {
                    Some("v")
                } else {
                    out.push("o"); // covers o/u in class_slot("o")
                    None
                }
            }
            'ז' => Some("z"),
            'ח' => Some("x"),
            'ט' | 'ת' => Some("t"),
            'י' => {
                if i == 0 {
                    Some("j")
                } else {
                    out.push("i");
                    None
                }
            }
            'כ' | 'ך' => Some(if i == 0 { "k" } else { "x" }),
            'ל' => Some("l"),
            'מ' | 'ם' => Some("m"),
            'נ' | 'ן' => Some("n"),
            'ס' => Some("s"),
            'פ' | 'ף' => Some(if i == 0 { "p" } else { "f" }),
            'צ' | 'ץ' => {
                out.extend(["t", "s"]);
                None
            }
            'ק' => Some("k"),
            'ר' => Some("r"),
            'ש' => Some("ʃ"),
            _ => None,
        };

        if let Some(ph) = cons {
            out.push(ph);
        }
        i += 1;
    }

    // For unvoweled Hebrew words, insert a broad vowel slot between consecutive stops/consonants
    // when no vowel exists yet so CTC aligns spoken vowels naturally.
    let has_vowel = out.iter().any(|p| is_vowel_ph(p));
    if !has_vowel && out.len() >= 2 {
        let mut expanded = Vec::with_capacity(out.len() * 2);
        for (idx, ph) in out.into_iter().enumerate() {
            expanded.push(ph);
            if idx == 0 {
                expanded.push("V");
            }
        }
        return expanded;
    }
    out
}

/// Russian Cyrillic G2P (handles iotation, vowel reduction tolerances, palatalization, affricates).
fn russian_word_to_phones(word: &str) -> Vec<&'static str> {
    let chars: Vec<char> = word.to_lowercase().chars().collect();
    let n = chars.len();
    let mut out: Vec<&'static str> = Vec::with_capacity(n + 2);
    let is_ru_vowel = |c: char| matches!(c, 'а' | 'е' | 'ё' | 'и' | 'о' | 'у' | 'ы' | 'э' | 'ю' | 'я');

    for i in 0..n {
        let c = chars[i];
        let prev = if i > 0 { Some(chars[i - 1]) } else { None };
        let iotated = prev.is_none_or(|p| is_ru_vowel(p) || matches!(p, 'ь' | 'ъ'));
        match c {
            'а' => out.push("a"),
            'б' => out.push("b"),
            'в' => out.push("v"),
            'г' => out.push("g"),
            'д' => out.push("d"),
            'е' => {
                if iotated {
                    out.push("j");
                }
                out.push("e");
            }
            'ё' => {
                if iotated {
                    out.push("j");
                }
                out.push("o");
            }
            'ж' => out.push("ʒ"),
            'з' => out.push("z"),
            'и' => out.push("i"),
            'й' => out.push("j"),
            'к' => out.push("k"),
            'л' => out.push("l"),
            'м' => out.push("m"),
            'н' => out.push("n"),
            'о' => out.push("o"), // `class_slot("o")` already accepts `[o, ɔ, ɐ, a, ə]` for akanie!
            'п' => out.push("p"),
            'р' => out.push("r"),
            'с' => out.push("s"),
            'т' => out.push("t"),
            'у' => out.push("u"),
            'ф' => out.push("f"),
            'х' => out.push("x"),
            'ц' => out.extend(["t", "s"]),
            'ч' => out.extend(["t", "ʃ"]),
            'ш' | 'щ' => out.push("ʃ"),
            'ы' => out.push("ɨ"),
            'э' => out.push("ɛ"),
            'ю' => {
                if iotated {
                    out.push("j");
                }
                out.push("u");
            }
            'я' => {
                if iotated {
                    out.push("j");
                }
                out.push("a");
            }
            'ь' | 'ъ' => {}
            _ => {}
        }
    }
    out
}

/// Compiles any arbitrary user-typed wake phrase (English, Hebrew, Russian, Latin, or mixed) into
/// a zero-training [`CompiledPhrase`] ready for real-time ZIPA CTC scoring.
pub fn compile_phrase(raw: &str) -> Result<CompiledPhrase, String> {
    let phrase = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let char_count = phrase.chars().count();
    if char_count < MIN_PHRASE_CHARS {
        return Err(format!(
            "wake phrase '{phrase}' is too short (need at least {MIN_PHRASE_CHARS} characters)"
        ));
    }
    if char_count > MAX_PHRASE_CHARS {
        return Err(format!(
            "wake phrase is too long ({char_count} > {MAX_PHRASE_CHARS} characters)"
        ));
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ScriptKind {
        Hebrew,
        Cyrillic,
        Latin,
    }

    // Split on whitespace, punctuation, and script boundaries so mixed-script phrases like
    // `"Hey-שלום"` or `"ОкейQuack"` map every segment with its native G2P rules.
    let mut segments: Vec<(ScriptKind, String)> = Vec::new();
    let mut cur_script: Option<ScriptKind> = None;
    let mut cur_word = String::new();
    for ch in phrase.chars() {
        if is_niqqud(ch) || (matches!(ch, '׳' | '\'') && cur_script == Some(ScriptKind::Hebrew)) {
            if cur_script == Some(ScriptKind::Hebrew) {
                cur_word.push(ch);
            }
            continue;
        }
        let next_script = if is_hebrew(ch) {
            Some(ScriptKind::Hebrew)
        } else if is_cyrillic(ch) {
            Some(ScriptKind::Cyrillic)
        } else if ch.is_alphabetic() {
            Some(ScriptKind::Latin)
        } else {
            None
        };
        match next_script {
            Some(sc) => {
                if cur_script != Some(sc) {
                    if let Some(prev_sc) = cur_script.take()
                        && !cur_word.is_empty()
                    {
                        segments.push((prev_sc, std::mem::take(&mut cur_word)));
                    }
                    cur_script = Some(sc);
                }
                cur_word.push(ch);
            }
            None => {
                if let Some(prev_sc) = cur_script.take()
                    && !cur_word.is_empty()
                {
                    segments.push((prev_sc, std::mem::take(&mut cur_word)));
                }
            }
        }
    }
    if let Some(prev_sc) = cur_script
        && !cur_word.is_empty()
    {
        segments.push((prev_sc, cur_word));
    }

    let mut primary_phones: Vec<&'static str> = Vec::new();
    for (script, seg) in segments {
        match script {
            ScriptKind::Hebrew => primary_phones.extend(hebrew_word_to_phones(&seg)),
            ScriptKind::Cyrillic => primary_phones.extend(russian_word_to_phones(&seg)),
            ScriptKind::Latin => primary_phones.extend(english_word_to_phones(&seg)),
        }
    }

    // Collapse adjacent identical canonical phoneme tokens (e.g., word boundary `"good day"`).
    primary_phones.dedup();

    let primary_slots = phones_to_slots(&primary_phones);
    if primary_slots.len() < 3 {
        return Err(format!(
            "wake phrase '{phrase}' has too few phonemes ({}); use at least 1 multi-syllable or 2 short words",
            primary_slots.len()
        ));
    }

    let mut pronunciations = vec![primary_slots];

    // Add natural accent alternates for high-frequency phrases:
    if phrase.eq_ignore_ascii_case("hey quack") {
        pronunciations.push(phones_to_slots(&["h", "e", "j", "k", "w", "æ", "k"]));
    } else if phrase.eq_ignore_ascii_case("ok quack") || phrase.eq_ignore_ascii_case("okay quack") {
        pronunciations.push(phones_to_slots(&["o", "k", "e", "j", "k", "w", "æ", "k"]));
    } else if phrase.contains("קוואק") || phrase.contains("קווק") {
        // Israeli Hebrew speakers pronounce "קוואק" either as /kvak/ or /kavak/.
        let mut alt_phones = Vec::new();
        for &ph in &primary_phones {
            alt_phones.push(ph);
        }
        // Insert optional /a/ between /k/ and /v/ if adjacent.
        let mut expanded = Vec::with_capacity(alt_phones.len() + 1);
        let mut idx = 0;
        while idx < alt_phones.len() {
            expanded.push(alt_phones[idx]);
            if idx + 1 < alt_phones.len() && alt_phones[idx] == "k" && alt_phones[idx + 1] == "v" {
                expanded.push("a");
            }
            idx += 1;
        }
        if expanded.len() > primary_phones.len() {
            pronunciations.push(phones_to_slots(&expanded));
        }
    }

    let min_slots = pronunciations
        .iter()
        .map(Vec::len)
        .min()
        .unwrap_or(4);
    let base_threshold = calibrated_threshold(min_slots, WakeSensitivityLevel::Normal, false);
    let id = if phrase.eq_ignore_ascii_case("hey quack") {
        "hey_quack".to_string()
    } else {
        custom_phrase_id(&phrase)
    };

    Ok(CompiledPhrase {
        id,
        phrase: phrase.clone(),
        language_hint: infer_language_hint(&phrase),
        pronunciations,
        base_threshold,
    })
}

/// Validates and deduplicates a list of up to [`MAX_CUSTOM_WAKE_PHRASES`] user-typed phrases.
pub fn normalize_custom_phrases(raw_list: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in raw_list {
        let trimmed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        if trimmed.is_empty() {
            continue;
        }
        let compiled = compile_phrase(&trimmed)?;
        let key = compiled.phrase.to_lowercase();
        if seen.insert(key) {
            out.push(compiled.phrase);
        }
        if out.len() > MAX_CUSTOM_WAKE_PHRASES {
            return Err(format!(
                "up to {MAX_CUSTOM_WAKE_PHRASES} custom wake phrases can be active at once"
            ));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zipa_token_table_has_exact_127_entries_and_key_ipa_symbols() {
        assert_eq!(ZIPA_TOKENS.len(), 127);
        assert_eq!(token_id("<blk>"), Some(0));
        assert_eq!(token_id("h"), Some(11));
        assert_eq!(token_id("k"), Some(14));
        assert_eq!(token_id("æ"), Some(30));
        assert_eq!(token_id("ʃ"), Some(84));
        assert_eq!(token_id("χ"), Some(124));
    }

    #[test]
    fn compiles_multilingual_phrases_across_en_he_ru_and_arbitrary_words() {
        let cases = [
            ("Hey Quack", None, 6),
            ("Computer", Some("en"), 8),
            ("Okay Alfred", Some("en"), 8),
            ("Hey Jarvis", Some("en"), 8),
            ("שלום קוואק", Some("he"), 8),
            ("בוקר טוב", Some("he"), 7),
            ("היי קוואק", Some("he"), 6),
            ("Привет Квак", Some("ru"), 9),
            ("Компьютер", Some("ru"), 8),
            ("Эй Квак", Some("ru"), 5),
            ("Hey Bananarama", Some("en"), 10),
        ];
        for (text, want_lang, min_slots) in cases {
            let c = compile_phrase(text).unwrap_or_else(|e| panic!("failed on {text:?}: {e}"));
            assert_eq!(c.language_hint.as_deref(), want_lang, "lang for {text:?}");
            assert!(
                c.pronunciations[0].len() >= min_slots,
                "{text:?} produced too few slots: {}",
                c.pronunciations[0].len()
            );
            assert!(c.pronunciations.iter().all(|p| p.iter().all(|s| !s.variants.is_empty())));
        }
    }

    #[test]
    fn rejects_empty_and_too_short_phrases() {
        assert!(compile_phrase("").is_err());
        assert!(compile_phrase("a").is_err());
        assert!(compile_phrase("hi").is_ok()); // h-a-j = 3 phonemes
        assert!(compile_phrase("oh").is_err()); // too short (<3 phonemes)
        assert!(compile_phrase(&"a".repeat(60)).is_err());
    }

    #[test]
    fn mixed_script_hyphenated_phrases_preserve_both_scripts_and_unique_ids() {
        let mixed = compile_phrase("Hey-שלום").unwrap();
        let he_only = compile_phrase("שלום").unwrap();
        assert!(
            mixed.pronunciations[0].len() > he_only.pronunciations[0].len(),
            "mixed-script 'Hey-שלום' must retain both English and Hebrew phonemes"
        );
        assert_eq!(mixed.language_hint, None);

        // Punctuation variants must produce distinct canonical IDs.
        assert_ne!(
            custom_phrase_id("good morning"),
            custom_phrase_id("good-morning")
        );
    }
}
