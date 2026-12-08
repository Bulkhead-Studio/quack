// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Unified zero-PII voice/wake quality detectors, single prod/eval [`HealthScorecard`] evaluator,
//! and PII-stripped regression fixture exporter.
//!
//! Pure detector functions (`compute_self_echo_ratio`, `detect_duplicate_tts_phrase`,
//! `classify_transcript_script`) run identically on-device at turn completion AND inside offline
//! pre-deploy evals, ensuring zero drift between appliance telemetry and release gates.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::asr_filter::{AsrFilterOutcome, classify_input_transcript};
use crate::trace::{
    BargeInSource, DiagnosticsCounters, TranscriptClass, TurnTrace, WakeFeedbackKind,
    WakeTelemetryEvent,
};

/// Schema version emitted on [`HealthScorecard`] JSON payloads.
pub const HEALTH_SCORECARD_SCHEMA_VERSION: u32 = 1;

/// Minimum `self_echo_ratio` counted as a self-echo defect.
pub const SELF_ECHO_THRESHOLD: f32 = 0.5;

/// Dropped PCM frames threshold (at 20 ms/frame -> 500 ms total) that triggers a hard violation.
pub const PCM_DROPPED_HARD_THRESHOLD: u64 = 25;

/// Wake-engine p95 evaluation duty cycle (%) that triggers a hard CPU/thermal violation.
pub const WAKE_EVAL_DUTY_HARD_PCT: f32 = 50.0;

/// Wake-engine p95 evaluation duty cycle (%) that triggers a warning.
pub const WAKE_EVAL_DUTY_WARN_PCT: f32 = 35.0;

/// Minimum background negative-bank safety margin matching `whisper_wake::adapt_probe_online`.
pub const ADAPT_MIN_NEG_MARGIN_HARD: f32 = 0.05;

/// Warning band for tight background negative-bank safety margin.
pub const ADAPT_MIN_NEG_MARGIN_WARN: f32 = 0.15;

/// Minimum tool calls in a window before a high tool error rate becomes a hard violation.
pub const TOOL_ERROR_RATE_MIN_CALLS: u64 = 3;

/// Tool error rate threshold (`>= 50%` over `>= 3` calls) that triggers a hard violation.
pub const TOOL_ERROR_RATE_HARD: f64 = 0.5;

/// TTFA p95 warning threshold (ms).
pub const TTFA_P95_WARN_MS: u64 = 2_500;

const MAX_SAMPLE_TURN_IDS: usize = 20;

/// Per-tool call and failure counters inside [`HealthScorecard`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolHealthRate {
    pub calls: u64,
    pub errors: u64,
    pub error_rate: f64,
}

/// Structured anomaly or warning surfaced by [`evaluate_health_window`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HealthViolation {
    pub code: String,
    /// `"hard"` | `"warn"`.
    pub severity: String,
    pub count: u64,
    pub message: String,
    pub sample_turn_ids: Vec<u64>,
}

/// Per-`git_sha` rollup sharing identical metrics with the overall [`HealthScorecard`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HealthShaRollup {
    pub git_sha: String,
    pub total_turns: u64,
    pub total_wakes: u64,
    pub non_productive_wakes: u64,
    pub faph_proxy: f64,
    pub wake_eval_duty_p95_pct: Option<f32>,
    pub adapt_min_neg_margin: Option<f32>,
    pub wedged_resume_count: u64,
    pub wedged_resume_without_transcript_count: u64,
    pub pcm_dropped_total: u64,
    pub pcm24k_zero_dropout_count: u64,
    pub self_echo_count: u64,
    pub duplicate_tts_count: u64,
    pub out_of_household_asr_count: u64,
    pub empty_said_reply_count: u64,
    pub voice_sound_overlap_count: u64,
    pub mic_open_during_sound_count: u64,
    pub premature_turn_complete_count: u64,
    pub barge_in_count: u64,
    pub local_barge_in_retract_count: u64,
    pub ttfa_p50_ms: Option<u64>,
    pub ttfa_p95_ms: Option<u64>,
    pub tool_error_rates: BTreeMap<String, ToolHealthRate>,
    pub hard_violations: Vec<HealthViolation>,
    pub warnings: Vec<HealthViolation>,
    /// `"pass"` | `"warn"` | `"fail"`.
    pub status: String,
}

/// Unified zero-PII production and pre-deploy eval health scorecard.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HealthScorecard {
    pub schema_version: u32,
    pub generated_at: DateTime<Utc>,
    pub window_hours: f64,
    pub total_turns: u64,
    pub total_wakes: u64,
    pub non_productive_wakes: u64,
    pub faph_proxy: f64,
    pub wake_eval_duty_p95_pct: Option<f32>,
    pub adapt_min_neg_margin: Option<f32>,
    pub wedged_resume_count: u64,
    pub wedged_resume_without_transcript_count: u64,
    pub pcm_dropped_total: u64,
    pub pcm24k_zero_dropout_count: u64,
    pub self_echo_count: u64,
    pub duplicate_tts_count: u64,
    pub out_of_household_asr_count: u64,
    pub empty_said_reply_count: u64,
    pub voice_sound_overlap_count: u64,
    pub mic_open_during_sound_count: u64,
    pub premature_turn_complete_count: u64,
    pub barge_in_count: u64,
    pub local_barge_in_retract_count: u64,
    pub ttfa_p50_ms: Option<u64>,
    pub ttfa_p95_ms: Option<u64>,
    pub tool_error_rates: BTreeMap<String, ToolHealthRate>,
    pub hard_violations: Vec<HealthViolation>,
    pub warnings: Vec<HealthViolation>,
    /// `"pass"` | `"warn"` | `"fail"`.
    pub status: String,
    pub by_git_sha: BTreeMap<String, HealthShaRollup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counters: Option<DiagnosticsCounters>,
}

fn is_hebrew_niqqud(c: char) -> bool {
    matches!(c as u32, 0x0591..=0x05C7)
}

fn normalize_text_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    for ch in input.chars() {
        if is_hebrew_niqqud(ch) {
            continue;
        }
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                // Normalize Hebrew ktiv-male doubled matres lectionis (`וו`/`יי`) so pointed
                // TTS captions (`בַּרְוָז`) match unpointed ASR transcripts (`ברווז`).
                if matches!(lc, 'ו' | 'י') && current.ends_with(lc) {
                    continue;
                }
                current.push(lc);
            }
        } else if !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn char_trigrams(text: &str) -> HashSet<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut grams = HashSet::new();
    if chars.is_empty() {
        return grams;
    }
    if chars.len() < 3 {
        grams.insert(chars.into_iter().collect());
        return grams;
    }
    for win in chars.windows(3) {
        grams.insert(win.iter().collect());
    }
    grams
}

/// Computes a zero-PII self-echo similarity score in `[0.0, 1.0]` comparing the assistant's
/// previous spoken output (`prev_output`) against the next heard input (`curr_input`).
///
/// Combines normalized word and character-trigram Jaccard + containment overlap so verbatim
/// echoes (e.g. `"הנה ברווז!" == "הנה ברווז!"`) and truncated speaker-to-mic echoes (e.g.
/// `"I'm sorry, I can only speak..."`) return `>= 0.8`, while empty or unrelated utterances
/// return `0.0`.
pub fn compute_self_echo_ratio(prev_output: &str, curr_input: &str) -> f32 {
    let prev_words = normalize_text_words(prev_output);
    let curr_words = normalize_text_words(curr_input);
    if prev_words.is_empty() || curr_words.is_empty() {
        return 0.0;
    }

    let prev_word_set: HashSet<&str> = prev_words.iter().map(String::as_str).collect();
    let curr_word_set: HashSet<&str> = curr_words.iter().map(String::as_str).collect();
    let word_inter = prev_word_set.intersection(&curr_word_set).count() as f32;
    let word_union = prev_word_set.union(&curr_word_set).count() as f32;
    let word_jaccard = if word_union > 0.0 {
        word_inter / word_union
    } else {
        0.0
    };
    let word_containment = if !curr_word_set.is_empty() {
        word_inter / curr_word_set.len() as f32
    } else {
        0.0
    };

    let prev_norm = prev_words.join(" ");
    let curr_norm = curr_words.join(" ");
    let prev_trigrams = char_trigrams(&prev_norm);
    let curr_trigrams = char_trigrams(&curr_norm);
    let tri_inter = prev_trigrams.intersection(&curr_trigrams).count() as f32;
    let tri_union = prev_trigrams.union(&curr_trigrams).count() as f32;
    let tri_jaccard = if tri_union > 0.0 {
        tri_inter / tri_union
    } else {
        0.0
    };
    let tri_containment = if !curr_trigrams.is_empty() {
        tri_inter / curr_trigrams.len() as f32
    } else {
        0.0
    };

    let jaccard = 0.5 * word_jaccard + 0.5 * tri_jaccard;
    let containment = if curr_words.len() >= 3 {
        // Weight contiguous word-bigram containment alongside unigram and trigram containment so
        // scattered vocabulary overlap in legitimate follow-ups (e.g. `"Play that sound again."`
        // after `"I couldn't create that rainstorm sound... try again?"`) stays well below
        // `SELF_ECHO_THRESHOLD`, while verbatim and truncated echoes still score >= 0.80.
        let prev_bigrams: HashSet<(&str, &str)> = prev_words
            .windows(2)
            .map(|w| (w[0].as_str(), w[1].as_str()))
            .collect();
        let curr_bigram_count = curr_words.len() - 1;
        let bigram_hits = curr_words
            .windows(2)
            .filter(|w| prev_bigrams.contains(&(w[0].as_str(), w[1].as_str())))
            .count() as f32;
        let bigram_containment = bigram_hits / curr_bigram_count as f32;
        0.35 * word_containment + 0.35 * bigram_containment + 0.30 * tri_containment
    } else {
        0.5 * word_containment + 0.5 * tri_containment
    };
    let curr_chars = curr_words.iter().map(|w| w.chars().count()).sum::<usize>();

    let score = if curr_words.len() >= 3 && curr_chars >= 8 {
        jaccard.max(0.85 * containment + 0.15 * jaccard)
    } else if curr_words.len() >= 2 && curr_chars >= 6 {
        jaccard.max(0.5 * jaccard + 0.5 * containment)
    } else {
        jaccard
    };

    score.clamp(0.0, 1.0)
}

fn is_natural_idiom_phrase(words: &[String]) -> bool {
    if words.is_empty() {
        return true;
    }
    if words.len() <= 2 && words.iter().all(|w| w == &words[0]) {
        return true;
    }
    if words.len() == 2 {
        return matches!(
            (words[0].as_str(), words[1].as_str()),
            ("tick", "tock")
                | ("ding", "dong")
                | ("flip", "flop")
                | ("zig", "zag")
                | ("ping", "pong")
                | ("tip", "top")
                | ("boo", "hoo")
                | ("uh", "oh")
                | ("oh", "no")
                | ("nighty", "night")
                | ("hip", "hip")
        );
    }
    if words.len() == 3 {
        return words[0] == "peek" && words[1] == "a" && words[2] == "boo";
    }
    false
}

fn phrase_char_len(words: &[String]) -> usize {
    words.iter().map(|w| w.chars().count()).sum()
}

/// Detects repeated TTS clauses/sentences caused by duplicate lead-ins or model stuttering
/// (e.g. `"הנה ברווז! הנה ברווז!"` or `"הנה כלב! כלב הנה כלב!"`), while ignoring short
/// natural idioms and playful onomatopoeia (`"Quack! Quack!"`, `"Bye bye!"`, `"No, no!"`,
/// `"Tick tock, tick tock!"`).
pub fn detect_duplicate_tts_phrase(output: &str) -> bool {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return false;
    }

    // 1. Clause/sentence-level repetition (exact match or shorter clause embedded contiguously
    //    inside a longer repeated clause such as `"הנה כלב! כלב הנה כלב!"`).
    let clauses: Vec<Vec<String>> = trimmed
        .split(['.', '!', '?', ';', '\n', '…', '—', ':'])
        .map(normalize_text_words)
        .filter(|w| w.len() >= 2 && phrase_char_len(w) >= 5 && !is_natural_idiom_phrase(w))
        .collect();

    for i in 0..clauses.len() {
        for j in (i + 1)..clauses.len() {
            let a = &clauses[i];
            let b = &clauses[j];
            if a == b {
                return true;
            }
            let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
            if short.len() >= 2 && long.windows(short.len()).any(|w| w == short.as_slice()) {
                return true;
            }
        }
    }

    // 2. Flat word-stream repetition (catches missing punctuation between duplicated phrases).
    let words = normalize_text_words(trimmed);
    if words.len() < 4 {
        return false;
    }

    let max_n = (words.len() / 2).min(12);
    for n in 2..=max_n {
        for i in 0..=words.len().saturating_sub(2 * n) {
            let phrase = &words[i..i + n];
            let chars = phrase_char_len(phrase);
            if chars < 5 || is_natural_idiom_phrase(phrase) {
                continue;
            }
            // Adjacent repetition (`gap == 0`).
            if words[i + n..i + 2 * n] == *phrase {
                return true;
            }
            // Near-adjacent repetition separated by 1 inserted stutter word (`gap == 1`).
            if i + 2 * n + 1 <= words.len() && words[i + n + 1..i + 2 * n + 1] == *phrase {
                return true;
            }
            // Distant repetition of longer phrases (`>= 5` words, `>= 22` chars) to avoid false
            // positives on shared prepositional fragments like `"in the kitchen is"`.
            if n >= 5 && chars >= 22 {
                for j in (i + n)..=words.len().saturating_sub(n) {
                    if words[j..j + n] == *phrase {
                        return true;
                    }
                }
            }
        }
    }

    false
}

fn default_household_languages() -> Vec<String> {
    vec!["en".to_string(), "he".to_string(), "ru".to_string()]
}

fn extract_lowercase_alpha_tokens(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if is_hebrew_niqqud(ch) {
            continue;
        }
        if ch.is_alphabetic() {
            for lc in ch.to_lowercase() {
                current.push(lc);
            }
        } else if !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn is_strong_english_cue(word: &str) -> bool {
    matches!(
        word,
        "the"
            | "and"
            | "are"
            | "was"
            | "were"
            | "have"
            | "has"
            | "with"
            | "that"
            | "this"
            | "from"
            | "what"
            | "where"
            | "when"
            | "which"
            | "who"
            | "how"
            | "play"
            | "stop"
            | "turn"
            | "set"
            | "show"
            | "open"
            | "close"
            | "tell"
            | "translate"
            | "timer"
            | "alarm"
            | "light"
            | "lights"
            | "music"
            | "sound"
            | "weather"
            | "kitchen"
            | "please"
            | "thank"
            | "thanks"
            | "sorry"
            | "speak"
            | "english"
            | "hebrew"
            | "russian"
    )
}

fn is_out_of_household_latin_hallucination(cleaned: &str) -> bool {
    let words = extract_lowercase_alpha_tokens(cleaned);
    if words.is_empty() {
        return false;
    }

    // If the text contains Hebrew or Cyrillic letters alongside Latin, only reject unambiguous
    // standalone/hallucinated tokens handled by `asr_filter` (already checked before this call).
    let has_he_or_ru = cleaned.chars().any(|c| {
        matches!(
            c as u32,
            0x0590..=0x05FF | 0xFB1D..=0xFB4F | 0x0400..=0x052F | 0x2DE0..=0x2DFF | 0xA640..=0xA69F
        )
    });
    if has_he_or_ru {
        return false;
    }

    let has_strong_en = words.iter().any(|w| is_strong_english_cue(w));

    // 1. Unambiguous single-token Spanish / Italian / German / French / Portuguese ASR
    //    hallucinations observed in Gemini Live (none of these are normal English words).
    let strict_foreign = words.iter().any(|w| {
        matches!(
            w.as_str(),
            // Spanish
            "claro"
                | "conclusiones"
                | "conclusión"
                | "guaco"
                | "quaco"
                | "cuaco"
                | "gracias"
                | "buenos"
                | "buenas"
                | "hola"
                | "adiós"
                | "adios"
                | "perdón"
                | "perdon"
                | "disculpa"
                | "entonces"
                | "porque"
                | "quiero"
                | "quieres"
                | "quiere"
                | "tengo"
                | "tienes"
                | "tiene"
                | "vamos"
                | "estoy"
                | "estás"
                | "está"
                | "también"
                | "tambien"
                | "siempre"
                | "nunca"
                | "ahora"
                | "aquí"
                | "aqui"
                | "dónde"
                | "donde"
                | "cuándo"
                | "cuando"
                | "quién"
                | "quien"
                | "muchas"
                | "señor"
                | "señora"
                | "amigo"
                | "amiga"
                | "mira"
                | "oye"
                | "espera"
                // Italian
                | "grazie"
                | "prego"
                | "scusa"
                | "buongiorno"
                | "buonasera"
                | "arrivederci"
                | "allora"
                | "perché"
                | "perche"
                | "questo"
                | "questa"
                | "quello"
                | "quella"
                | "voglio"
                | "posso"
                | "faccio"
                | "siamo"
                | "adesso"
                | "subito"
                | "davvero"
                | "niente"
                | "qualcosa"
                | "capito"
                | "ecco"
                | "forse"
                | "sempre"
                | "ancora"
                | "molto"
                | "meglio"
                | "anche"
                | "proprio"
                | "guarda"
                | "aspetta"
                // German
                | "entschuldigung"
                | "tschüss"
                | "tschuss"
                | "nicht"
                | "nichts"
                | "aber"
                | "oder"
                | "auch"
                | "noch"
                | "schon"
                | "sehr"
                | "immer"
                | "jetzt"
                | "dort"
                | "warum"
                | "weil"
                | "wenn"
                | "wieder"
                | "etwas"
                | "alles"
                | "guten"
                | "morgen"
                | "abend"
                | "nacht"
                | "hallo"
                | "genau"
                | "richtig"
                | "vielleicht"
                | "wirklich"
                | "einfach"
                | "natürlich"
                | "naturlich"
                | "gleich"
                | "heute"
                | "gestern"
                // French
                | "bonjour"
                | "bonsoir"
                | "beaucoup"
                | "excusez"
                | "désolé"
                | "desole"
                | "voilà"
                | "voila"
                | "toujours"
                | "jamais"
                | "maintenant"
                | "pourquoi"
                | "parce"
                | "vraiment"
                | "quelque"
                | "chose"
                | "rien"
                // Portuguese
                | "obrigado"
                | "obrigada"
                | "tudo"
                | "não"
                | "nao"
                | "você"
                | "voce"
                | "vocês"
                | "voces"
                | "muito"
                | "muita"
                | "então"
                | "entao"
                | "desculpa"
                | "desculpe"
                | "olá"
                | "tchau"
                | "beleza"
                | "falou"
                | "valeu"
        )
    });
    if strict_foreign && !has_strong_en {
        return true;
    }

    // 2. Multi-word Romance / Germanic hallucination phrases (e.g. `"Con la colla ce l'ho"`,
    //    `"Es ist mal es"`, `"c'est très bien"`, `"tudo bem"`, `"el guaco"`).
    if words.windows(2).any(|p| {
        matches!(
            (p[0].as_str(), p[1].as_str()),
            ("es", "ist")
                | ("das", "ist")
                | ("ich", "bin")
                | ("ich", "habe")
                | ("ist", "es")
                | ("ist", "das")
                | ("was", "ist")
                | ("wie", "geht")
                | ("con", "la")
                | ("con", "il")
                | ("ce", "l")
                | ("c", "est")
                | ("je", "suis")
                | ("je", "ne")
                | ("au", "revoir")
                | ("d", "accord")
                | ("très", "bien")
                | ("tres", "bien")
                | ("tudo", "bem")
                | ("bom", "dia")
                | ("boa", "tarde")
                | ("boa", "noite")
                | ("de", "nada")
                | ("lo", "siento")
                | ("por", "favor")
                | ("per", "favore")
        )
    }) && !has_strong_en
    {
        return true;
    }

    if words.windows(3).any(|w| {
        matches!(
            (w[0].as_str(), w[1].as_str(), w[2].as_str()),
            ("ce", "l", "ho") | ("il", "y", "a") | ("qu", "est", "ce")
        )
    }) {
        return true;
    }

    // 3. Predominantly German or Italian/Spanish function-word utterance without English cues.
    if !has_strong_en && words.len() >= 2 {
        let de_hits = words
            .iter()
            .filter(|w| {
                matches!(
                    w.as_str(),
                    "es" | "ist"
                        | "mal"
                        | "das"
                        | "der"
                        | "die"
                        | "den"
                        | "dem"
                        | "ein"
                        | "eine"
                        | "und"
                        | "ich"
                        | "wir"
                        | "mit"
                        | "von"
                        | "zu"
                        | "auf"
                        | "sind"
                        | "hat"
                        | "haben"
                        | "kann"
                )
            })
            .count();
        if de_hits >= 2 && de_hits * 2 >= words.len() {
            return true;
        }

        let it_es_hits = words
            .iter()
            .filter(|w| {
                matches!(
                    w.as_str(),
                    "con" | "la"
                        | "el"
                        | "los"
                        | "las"
                        | "il"
                        | "lo"
                        | "di"
                        | "da"
                        | "del"
                        | "della"
                        | "che"
                        | "que"
                        | "non"
                        | "per"
                        | "para"
                        | "por"
                        | "ce"
                        | "ho"
                        | "colla"
                        | "una"
                        | "uno"
                        | "es"
                        | "son"
                        | "se"
                        | "te"
                        | "mi"
                        | "su"
                )
            })
            .count();
        if it_es_hits >= 3 && it_es_hits * 2 >= words.len() {
            return true;
        }
    }

    false
}

/// Classifies a transcript into a zero-PII [`TranscriptClass`] aligned with `crate::asr_filter`
/// for the household locales (`en`, `he`, `ru`).
///
/// Catches non-household scripts (Arabic, Devanagari, CJK, Japanese, Korean, Greek, Thai) as well
/// as common Spanish, Italian, German, French, and Portuguese hallucination tokens such as
/// `"Claro"`, `"conclusiones"`, `"el guaco"`, `"Con la colla ce l'ho"`, `"Gracias"`, and
/// `"Es ist mal es"`.
pub fn classify_transcript_script(text: &str) -> TranscriptClass {
    let household = default_household_languages();
    let cleaned = match classify_input_transcript(text, &household) {
        AsrFilterOutcome::Suppressed {
            reason: "empty" | "noise_artifact",
        } => return TranscriptClass::Empty,
        AsrFilterOutcome::Suppressed {
            reason: "disallowed_script" | "unconfigured_latin_locale",
        } => return TranscriptClass::OutOfHousehold,
        AsrFilterOutcome::Suppressed {
            reason: "short_fragment",
        } => {
            let tokens = extract_lowercase_alpha_tokens(text);
            if tokens.len() == 1
                && matches!(
                    tokens[0].as_str(),
                    "ja" | "tja" | "nja" | "ach" | "nee" | "oui" | "non" | "si"
                )
            {
                return TranscriptClass::OutOfHousehold;
            }
            text.trim().to_string()
        }
        AsrFilterOutcome::Suppressed { .. } => return TranscriptClass::OutOfHousehold,
        AsrFilterOutcome::Accepted(c) => c,
    };

    if is_out_of_household_latin_hallucination(&cleaned) {
        return TranscriptClass::OutOfHousehold;
    }

    let mut has_en = false;
    let mut has_he = false;
    let mut has_ru = false;
    let mut has_digit = false;

    for ch in cleaned.chars() {
        if is_hebrew_niqqud(ch) {
            continue;
        }
        if ch.is_ascii_digit() {
            has_digit = true;
            continue;
        }
        if !ch.is_alphabetic() {
            continue;
        }
        let cp = ch as u32;
        match cp {
            0x0041..=0x005A
            | 0x0061..=0x007A
            | 0x00C0..=0x00D6
            | 0x00D8..=0x00F6
            | 0x00F8..=0x024F
            | 0x1E00..=0x1EFF => has_en = true,
            0x0590..=0x05FF | 0xFB1D..=0xFB4F => has_he = true,
            0x0400..=0x052F | 0x2DE0..=0x2DFF | 0xA640..=0xA69F => has_ru = true,
            _ => return TranscriptClass::OutOfHousehold,
        }
    }

    let script_count = usize::from(has_en) + usize::from(has_he) + usize::from(has_ru);
    match script_count {
        0 => {
            if has_digit {
                TranscriptClass::En
            } else {
                TranscriptClass::Empty
            }
        }
        1 => {
            if has_he {
                TranscriptClass::He
            } else if has_ru {
                TranscriptClass::Ru
            } else {
                TranscriptClass::En
            }
        }
        _ => TranscriptClass::Mixed,
    }
}

fn percentile_u64(sorted: &[u64], pct: f64) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = (pct * sorted.len() as f64).ceil() as usize;
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    Some(sorted[idx])
}

fn percentile_f32(sorted: &[f32], pct: f64) -> Option<f32> {
    if sorted.is_empty() {
        return None;
    }
    let rank = (pct * sorted.len() as f64).ceil() as usize;
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    Some(sorted[idx])
}

fn push_sample_turn_id(ids: &mut Vec<u64>, turn_id: u64) {
    if ids.len() < MAX_SAMPLE_TURN_IDS && !ids.contains(&turn_id) {
        ids.push(turn_id);
    }
}

fn normalize_sha_key(sha: Option<&str>) -> String {
    match sha.map(str::trim) {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => "unknown".to_string(),
    }
}

fn is_non_speech_trigger(trigger: Option<&str>) -> bool {
    matches!(
        trigger,
        Some("touch" | "timer" | "alarm" | "system" | "companion" | "proactive")
    )
}

fn is_wedged_resume(trace: &TurnTrace) -> bool {
    trace.wedged_resume_triggered
        || trace
            .resume_fallback_reason
            .as_deref()
            .is_some_and(|r| r.to_ascii_lowercase().contains("wedged"))
}

fn is_empty_said_reply(trace: &TurnTrace) -> bool {
    if trace.status != "ok" || is_non_speech_trigger(trace.trigger.as_deref()) {
        return false;
    }
    let replied = trace
        .output_transcript_class
        .is_some_and(|c| c != TranscriptClass::Empty)
        || trace.first_audio_ms.is_some()
        || trace.audio_chunks_pre_tool > 0
        || trace.audio_chunks_post_tool > 0;
    if !replied {
        return false;
    }
    let empty_input = trace.input_transcript_class == Some(TranscriptClass::Empty)
        || (!trace.saw_input_transcript
            && trace.input_transcript_class.is_none()
            && trace.output_transcript_class.is_some());
    empty_input
}

fn is_non_productive_feedback(feedback: Option<WakeFeedbackKind>) -> bool {
    matches!(
        feedback,
        Some(
            WakeFeedbackKind::RejectedFp
                | WakeFeedbackKind::DeadAir
                | WakeFeedbackKind::NotAddressedFollowup
        )
    )
}

fn effective_window_hours(
    traces: &[&TurnTrace],
    wake_events: &[&WakeTelemetryEvent],
    window_hours: f64,
) -> f64 {
    if window_hours.is_finite() && window_hours > 0.0 {
        return window_hours;
    }
    let mut min_ts: Option<DateTime<Utc>> = None;
    let mut max_ts: Option<DateTime<Utc>> = None;
    for ts in traces
        .iter()
        .map(|t| t.started_at)
        .chain(wake_events.iter().map(|w| w.recorded_at))
    {
        min_ts = Some(min_ts.map_or(ts, |m| m.min(ts)));
        max_ts = Some(max_ts.map_or(ts, |m| m.max(ts)));
    }
    match (min_ts, max_ts) {
        (Some(lo), Some(hi)) => ((hi - lo).num_milliseconds().max(0) as f64 / 3_600_000.0).max(1.0),
        _ => 1.0,
    }
}

fn compute_rollup(
    git_sha: String,
    traces: &[&TurnTrace],
    wake_events: &[&WakeTelemetryEvent],
    window_hours: f64,
) -> HealthShaRollup {
    let total_turns = traces.len() as u64;

    let wake_detected_events = wake_events
        .iter()
        .filter(|e| e.kind == "wake_detected")
        .count() as u64;
    let wake_turns = traces
        .iter()
        .filter(|t| {
            t.trigger.as_deref() == Some("wake") || t.wake_mode.as_deref() == Some("wake")
        })
        .count() as u64;
    let total_wakes = wake_detected_events.max(wake_turns);

    let wake_event_non_prod = wake_events
        .iter()
        .filter(|e| {
            e.kind == "wake_retracted"
                || (e.kind == "wake_feedback" && is_non_productive_feedback(e.feedback))
        })
        .count() as u64;
    let trace_non_prod = traces
        .iter()
        .filter(|t| {
            is_non_productive_feedback(t.wake_feedback)
                || t.error_kind.as_deref() == Some("false_wake")
                || ((t.trigger.as_deref() == Some("wake")
                    || t.wake_mode.as_deref() == Some("wake"))
                    && t.wake_feedback != Some(WakeFeedbackKind::Confirmed)
                    && matches!(t.status.as_str(), "idle_timeout" | "not_addressed"))
        })
        .count() as u64;
    let non_productive_wakes = wake_event_non_prod.max(trace_non_prod);

    let eff_hours = effective_window_hours(traces, wake_events, window_hours);
    let faph_proxy = non_productive_wakes as f64 / eff_hours;

    let mut duty_samples: Vec<f32> = wake_events
        .iter()
        .filter_map(|e| e.eval_duty_pct)
        .filter(|v| v.is_finite())
        .collect();
    duty_samples.sort_by(|a, b| a.total_cmp(b));
    let wake_eval_duty_p95_pct = percentile_f32(&duty_samples, 0.95);

    let adapt_min_neg_margin = wake_events
        .iter()
        .filter_map(|e| e.adapt_max_neg_margin)
        .filter(|v| v.is_finite())
        .fold(None, |acc: Option<f32>, v| {
            Some(acc.map_or(v, |cur| cur.min(v)))
        });

    let mut wedged_resume_count: u64 = 0;
    let mut wedged_resume_without_transcript_count: u64 = 0;
    let mut pcm_dropped_total: u64 = 0;
    let mut pcm24k_zero_dropout_count: u64 = 0;
    let mut self_echo_count: u64 = 0;
    let mut duplicate_tts_count: u64 = 0;
    let mut out_of_household_asr_count: u64 = 0;
    let mut empty_said_reply_count: u64 = 0;
    let mut voice_sound_overlap_count: u64 = 0;
    let mut mic_open_during_sound_count: u64 = 0;
    let mut premature_turn_complete_count: u64 = 0;
    let mut barge_in_count: u64 = 0;
    let mut local_barge_in_retract_count: u64 = 0;

    let mut wedged_turns = Vec::new();
    let mut wedged_no_tx_turns = Vec::new();
    let mut pcm_dropped_turns = Vec::new();
    let mut pcm24k_zero_turns = Vec::new();
    let mut self_echo_turns = Vec::new();
    let mut duplicate_tts_turns = Vec::new();
    let mut ooh_asr_turns = Vec::new();
    let mut empty_said_turns = Vec::new();
    let mut overlap_turns = Vec::new();
    let mut mic_during_sound_turns = Vec::new();
    let mut premature_tc_turns = Vec::new();
    let mut local_retract_turns = Vec::new();

    let mut ttfa_samples: Vec<u64> = Vec::new();
    let mut tool_stats: BTreeMap<String, (u64, u64, Vec<u64>)> = BTreeMap::new();

    for trace in traces {
        if is_wedged_resume(trace) {
            wedged_resume_count += 1;
            push_sample_turn_id(&mut wedged_turns, trace.turn_id);
            if !trace.saw_input_transcript {
                wedged_resume_without_transcript_count += 1;
                push_sample_turn_id(&mut wedged_no_tx_turns, trace.turn_id);
            }
        }

        if trace.dropped_pcm_frames > 0 {
            pcm_dropped_total = pcm_dropped_total.saturating_add(trace.dropped_pcm_frames);
            push_sample_turn_id(&mut pcm_dropped_turns, trace.turn_id);
        }

        if trace.error_kind.as_deref() == Some("pcm24k_zero_dropout") {
            pcm24k_zero_dropout_count += 1;
            push_sample_turn_id(&mut pcm24k_zero_turns, trace.turn_id);
        }

        if trace
            .self_echo_ratio
            .is_some_and(|r| r.is_finite() && r >= SELF_ECHO_THRESHOLD)
        {
            self_echo_count += 1;
            push_sample_turn_id(&mut self_echo_turns, trace.turn_id);
        }

        if trace.duplicate_tts_phrase {
            duplicate_tts_count += 1;
            push_sample_turn_id(&mut duplicate_tts_turns, trace.turn_id);
        }

        if trace.input_transcript_class == Some(TranscriptClass::OutOfHousehold)
            || trace.output_transcript_class == Some(TranscriptClass::OutOfHousehold)
        {
            out_of_household_asr_count += 1;
            push_sample_turn_id(&mut ooh_asr_turns, trace.turn_id);
        }

        if is_empty_said_reply(trace) {
            empty_said_reply_count += 1;
            push_sample_turn_id(&mut empty_said_turns, trace.turn_id);
        }

        if trace.voice_sound_overlap_ms > 0 {
            voice_sound_overlap_count += 1;
            push_sample_turn_id(&mut overlap_turns, trace.turn_id);
        }

        if trace.mic_open_during_sound_ms > 0 {
            mic_open_during_sound_count += 1;
            push_sample_turn_id(&mut mic_during_sound_turns, trace.turn_id);
        }

        if trace.premature_turn_complete_count > 0 {
            premature_turn_complete_count += u64::from(trace.premature_turn_complete_count);
            push_sample_turn_id(&mut premature_tc_turns, trace.turn_id);
        }

        let turn_barge_ins = u64::from(trace.barge_in_count).max(u64::from(
            trace.barge_in_source != BargeInSource::None || trace.barge_in_ms.is_some(),
        ));
        barge_in_count += turn_barge_ins;

        if trace.local_barge_in_retracted {
            local_barge_in_retract_count += 1;
            push_sample_turn_id(&mut local_retract_turns, trace.turn_id);
        }

        if trace.status != "cancelled"
            && let Some(first_audio) = trace.first_audio_ms
        {
            let ttfa = match trace.end_of_speech_ms {
                Some(eos) if first_audio >= eos => first_audio - eos,
                _ => first_audio,
            };
            ttfa_samples.push(ttfa);
        }

        for tool in &trace.tools {
            let entry = tool_stats
                .entry(tool.tool.clone())
                .or_insert_with(|| (0, 0, Vec::new()));
            entry.0 += 1;
            if !tool.ok {
                entry.1 += 1;
                push_sample_turn_id(&mut entry.2, trace.turn_id);
            }
        }
    }

    ttfa_samples.sort_unstable();
    let ttfa_p50_ms = percentile_u64(&ttfa_samples, 0.50);
    let ttfa_p95_ms = percentile_u64(&ttfa_samples, 0.95);

    let mut tool_error_rates = BTreeMap::new();
    let mut hard_violations = Vec::new();
    let mut warnings = Vec::new();

    for (tool_name, (calls, errors, err_turn_ids)) in tool_stats {
        let error_rate = if calls > 0 {
            errors as f64 / calls as f64
        } else {
            0.0
        };
        tool_error_rates.insert(
            tool_name.clone(),
            ToolHealthRate {
                calls,
                errors,
                error_rate,
            },
        );
        if calls >= TOOL_ERROR_RATE_MIN_CALLS && error_rate >= TOOL_ERROR_RATE_HARD {
            hard_violations.push(HealthViolation {
                code: format!("tool_error_rate:{tool_name}"),
                severity: "hard".to_string(),
                count: errors,
                message: format!(
                    "tool `{tool_name}` error rate {:.0}% ({errors}/{calls} failed)",
                    error_rate * 100.0
                ),
                sample_turn_ids: err_turn_ids,
            });
        } else if errors > 0 {
            warnings.push(HealthViolation {
                code: format!("tool_errors:{tool_name}"),
                severity: "warn".to_string(),
                count: errors,
                message: format!(
                    "tool `{tool_name}` recorded {errors}/{calls} error(s) ({:.0}%)",
                    error_rate * 100.0
                ),
                sample_turn_ids: err_turn_ids,
            });
        }
    }

    if self_echo_count > 0 {
        hard_violations.push(HealthViolation {
            code: "self_echo".to_string(),
            severity: "hard".to_string(),
            count: self_echo_count,
            message: format!(
                "{self_echo_count} turn(s) triggered self_echo_ratio >= {SELF_ECHO_THRESHOLD:.2}"
            ),
            sample_turn_ids: self_echo_turns,
        });
    }

    if duplicate_tts_count > 0 {
        hard_violations.push(HealthViolation {
            code: "duplicate_tts_phrase".to_string(),
            severity: "hard".to_string(),
            count: duplicate_tts_count,
            message: format!("{duplicate_tts_count} turn(s) emitted duplicated TTS phrases"),
            sample_turn_ids: duplicate_tts_turns,
        });
    }

    if wedged_resume_without_transcript_count > 0 {
        hard_violations.push(HealthViolation {
            code: "wedged_resume_without_transcript".to_string(),
            severity: "hard".to_string(),
            count: wedged_resume_without_transcript_count,
            message: format!(
                "{wedged_resume_without_transcript_count} wedged resumed turn(s) occurred with zero input transcript"
            ),
            sample_turn_ids: wedged_no_tx_turns,
        });
    } else if wedged_resume_count >= 3 {
        hard_violations.push(HealthViolation {
            code: "wedged_resume_repeated".to_string(),
            severity: "hard".to_string(),
            count: wedged_resume_count,
            message: format!("{wedged_resume_count} repeated wedged resumed turns detected"),
            sample_turn_ids: wedged_turns,
        });
    } else if wedged_resume_count > 0 {
        warnings.push(HealthViolation {
            code: "wedged_resume".to_string(),
            severity: "warn".to_string(),
            count: wedged_resume_count,
            message: format!("{wedged_resume_count} wedged resumed turn(s) recovered"),
            sample_turn_ids: wedged_turns,
        });
    }

    if pcm_dropped_total >= PCM_DROPPED_HARD_THRESHOLD {
        hard_violations.push(HealthViolation {
            code: "pcm_dropped_excessive".to_string(),
            severity: "hard".to_string(),
            count: pcm_dropped_total,
            message: format!(
                "{pcm_dropped_total} uplink PCM frames dropped (hard limit < {PCM_DROPPED_HARD_THRESHOLD})"
            ),
            sample_turn_ids: pcm_dropped_turns,
        });
    } else if pcm_dropped_total > 0 {
        warnings.push(HealthViolation {
            code: "pcm_dropped".to_string(),
            severity: "warn".to_string(),
            count: pcm_dropped_total,
            message: format!("{pcm_dropped_total} uplink PCM frame(s) dropped"),
            sample_turn_ids: pcm_dropped_turns,
        });
    }

    if pcm24k_zero_dropout_count > 0 {
        hard_violations.push(HealthViolation {
            code: "pcm24k_zero_dropout".to_string(),
            severity: "hard".to_string(),
            count: pcm24k_zero_dropout_count,
            message: format!(
                "{pcm24k_zero_dropout_count} mid-turn digital-zero PCM24k dropout(s) detected"
            ),
            sample_turn_ids: pcm24k_zero_turns,
        });
    }

    if let Some(duty_p95) = wake_eval_duty_p95_pct {
        if duty_p95 >= WAKE_EVAL_DUTY_HARD_PCT {
            hard_violations.push(HealthViolation {
                code: "wake_eval_duty_high".to_string(),
                severity: "hard".to_string(),
                count: duty_samples
                    .iter()
                    .filter(|&&v| v >= WAKE_EVAL_DUTY_HARD_PCT)
                    .count() as u64,
                message: format!(
                    "wake eval duty p95={duty_p95:.1}% exceeds hard budget {WAKE_EVAL_DUTY_HARD_PCT:.0}%"
                ),
                sample_turn_ids: Vec::new(),
            });
        } else if duty_p95 >= WAKE_EVAL_DUTY_WARN_PCT {
            warnings.push(HealthViolation {
                code: "wake_eval_duty_elevated".to_string(),
                severity: "warn".to_string(),
                count: duty_samples
                    .iter()
                    .filter(|&&v| v >= WAKE_EVAL_DUTY_WARN_PCT)
                    .count() as u64,
                message: format!(
                    "wake eval duty p95={duty_p95:.1}% exceeds warn budget {WAKE_EVAL_DUTY_WARN_PCT:.0}%"
                ),
                sample_turn_ids: Vec::new(),
            });
        }
    }

    if let Some(min_margin) = adapt_min_neg_margin {
        if min_margin < ADAPT_MIN_NEG_MARGIN_HARD {
            hard_violations.push(HealthViolation {
                code: "adapt_neg_margin_breach".to_string(),
                severity: "hard".to_string(),
                count: wake_events
                    .iter()
                    .filter(|e| {
                        e.adapt_max_neg_margin
                            .is_some_and(|m| m.is_finite() && m < ADAPT_MIN_NEG_MARGIN_HARD)
                    })
                    .count() as u64,
                message: format!(
                    "wake adaptation min negative-bank margin {min_margin:.3} breached safety gate {ADAPT_MIN_NEG_MARGIN_HARD:.2}"
                ),
                sample_turn_ids: Vec::new(),
            });
        } else if min_margin < ADAPT_MIN_NEG_MARGIN_WARN {
            warnings.push(HealthViolation {
                code: "adapt_neg_margin_tight".to_string(),
                severity: "warn".to_string(),
                count: wake_events
                    .iter()
                    .filter(|e| {
                        e.adapt_max_neg_margin
                            .is_some_and(|m| m.is_finite() && m < ADAPT_MIN_NEG_MARGIN_WARN)
                    })
                    .count() as u64,
                message: format!(
                    "wake adaptation min negative-bank margin {min_margin:.3} below comfortable band {ADAPT_MIN_NEG_MARGIN_WARN:.2}"
                ),
                sample_turn_ids: Vec::new(),
            });
        }
    }

    if out_of_household_asr_count > 0 {
        hard_violations.push(HealthViolation {
            code: "out_of_household_asr".to_string(),
            severity: "hard".to_string(),
            count: out_of_household_asr_count,
            message: format!(
                "{out_of_household_asr_count} turn(s) classified as out_of_household ASR/output"
            ),
            sample_turn_ids: ooh_asr_turns,
        });
    }

    if empty_said_reply_count > 0 {
        hard_violations.push(HealthViolation {
            code: "empty_said_reply".to_string(),
            severity: "hard".to_string(),
            count: empty_said_reply_count,
            message: format!(
                "{empty_said_reply_count} turn(s) produced a spoken reply with empty user transcript"
            ),
            sample_turn_ids: empty_said_turns,
        });
    }

    if voice_sound_overlap_count > 0 {
        hard_violations.push(HealthViolation {
            code: "voice_sound_overlap".to_string(),
            severity: "hard".to_string(),
            count: voice_sound_overlap_count,
            message: format!(
                "{voice_sound_overlap_count} turn(s) overlapped assistant TTS with active Sound Pack audio"
            ),
            sample_turn_ids: overlap_turns,
        });
    }

    if mic_open_during_sound_count > 0 {
        hard_violations.push(HealthViolation {
            code: "mic_open_during_sound".to_string(),
            severity: "hard".to_string(),
            count: mic_open_during_sound_count,
            message: format!(
                "{mic_open_during_sound_count} turn(s) left microphone open during Sound Pack playback"
            ),
            sample_turn_ids: mic_during_sound_turns,
        });
    }

    if premature_turn_complete_count > 0 {
        warnings.push(HealthViolation {
            code: "premature_turn_complete".to_string(),
            severity: "warn".to_string(),
            count: premature_turn_complete_count,
            message: format!(
                "{premature_turn_complete_count} premature turnComplete event(s) observed"
            ),
            sample_turn_ids: premature_tc_turns,
        });
    }

    if local_barge_in_retract_count >= 3 {
        warnings.push(HealthViolation {
            code: "local_barge_in_retract_high".to_string(),
            severity: "warn".to_string(),
            count: local_barge_in_retract_count,
            message: format!(
                "{local_barge_in_retract_count} local VAD barge-in(s) retracted (false local interrupts)"
            ),
            sample_turn_ids: local_retract_turns,
        });
    }

    if non_productive_wakes >= 4 && faph_proxy > 2.0 {
        warnings.push(HealthViolation {
            code: "faph_proxy_high".to_string(),
            severity: "warn".to_string(),
            count: non_productive_wakes,
            message: format!(
                "non-productive wake rate {faph_proxy:.2}/hr ({non_productive_wakes} wakes in {eff_hours:.1}h)"
            ),
            sample_turn_ids: Vec::new(),
        });
    }

    if let Some(p95) = ttfa_p95_ms
        && p95 > TTFA_P95_WARN_MS
    {
        warnings.push(HealthViolation {
            code: "ttfa_p95_slow".to_string(),
            severity: "warn".to_string(),
            count: 1,
            message: format!("TTFA p95={p95}ms exceeds {TTFA_P95_WARN_MS}ms budget"),
            sample_turn_ids: Vec::new(),
        });
    }

    let status = if !hard_violations.is_empty() {
        "fail"
    } else if !warnings.is_empty() {
        "warn"
    } else {
        "pass"
    }
    .to_string();

    HealthShaRollup {
        git_sha,
        total_turns,
        total_wakes,
        non_productive_wakes,
        faph_proxy,
        wake_eval_duty_p95_pct,
        adapt_min_neg_margin,
        wedged_resume_count,
        wedged_resume_without_transcript_count,
        pcm_dropped_total,
        pcm24k_zero_dropout_count,
        self_echo_count,
        duplicate_tts_count,
        out_of_household_asr_count,
        empty_said_reply_count,
        voice_sound_overlap_count,
        mic_open_during_sound_count,
        premature_turn_complete_count,
        barge_in_count,
        local_barge_in_retract_count,
        ttfa_p50_ms,
        ttfa_p95_ms,
        tool_error_rates,
        hard_violations,
        warnings,
        status,
    }
}

/// Evaluates a time window of [`TurnTrace`] and [`WakeTelemetryEvent`] records (plus optional
/// live [`DiagnosticsCounters`]) into a single zero-PII [`HealthScorecard`] with both overall and
/// per-`git_sha` rollups.
pub fn evaluate_health_window(
    traces: &[TurnTrace],
    wake_events: &[WakeTelemetryEvent],
    counters: Option<&DiagnosticsCounters>,
    window_hours: f64,
) -> HealthScorecard {
    let all_traces: Vec<&TurnTrace> = traces.iter().collect();
    let all_wakes: Vec<&WakeTelemetryEvent> = wake_events.iter().collect();
    let eff_window = effective_window_hours(&all_traces, &all_wakes, window_hours);

    let mut overall = compute_rollup("overall".to_string(), &all_traces, &all_wakes, eff_window);

    if let Some(c) = counters {
        if c.underrun_count > 0 {
            overall.warnings.push(HealthViolation {
                code: "audio_underruns".to_string(),
                severity: "warn".to_string(),
                count: c.underrun_count,
                message: format!("{} playback audio underrun(s) reported", c.underrun_count),
                sample_turn_ids: Vec::new(),
            });
        }
        if c.dropped_stale_audio_chunks > 20 {
            overall.warnings.push(HealthViolation {
                code: "dropped_stale_audio_chunks".to_string(),
                severity: "warn".to_string(),
                count: c.dropped_stale_audio_chunks,
                message: format!(
                    "{} stale audio chunks dropped across turns",
                    c.dropped_stale_audio_chunks
                ),
                sample_turn_ids: Vec::new(),
            });
        }
        if overall.hard_violations.is_empty() && !overall.warnings.is_empty() {
            overall.status = "warn".to_string();
        }
    }

    let mut grouped_traces: BTreeMap<String, Vec<&TurnTrace>> = BTreeMap::new();
    let mut grouped_wakes: BTreeMap<String, Vec<&WakeTelemetryEvent>> = BTreeMap::new();
    let mut all_shas: BTreeSet<String> = BTreeSet::new();

    for trace in traces {
        let sha = normalize_sha_key(trace.git_sha.as_deref());
        all_shas.insert(sha.clone());
        grouped_traces.entry(sha).or_default().push(trace);
    }
    for ev in wake_events {
        let sha = normalize_sha_key(ev.git_sha.as_deref());
        all_shas.insert(sha.clone());
        grouped_wakes.entry(sha).or_default().push(ev);
    }

    let mut by_git_sha = BTreeMap::new();
    for sha in all_shas {
        let t_slice = grouped_traces.remove(&sha).unwrap_or_default();
        let w_slice = grouped_wakes.remove(&sha).unwrap_or_default();
        let rollup = compute_rollup(sha.clone(), &t_slice, &w_slice, eff_window);
        by_git_sha.insert(sha, rollup);
    }

    HealthScorecard {
        schema_version: HEALTH_SCORECARD_SCHEMA_VERSION,
        generated_at: Utc::now(),
        window_hours: eff_window,
        total_turns: overall.total_turns,
        total_wakes: overall.total_wakes,
        non_productive_wakes: overall.non_productive_wakes,
        faph_proxy: overall.faph_proxy,
        wake_eval_duty_p95_pct: overall.wake_eval_duty_p95_pct,
        adapt_min_neg_margin: overall.adapt_min_neg_margin,
        wedged_resume_count: overall.wedged_resume_count,
        wedged_resume_without_transcript_count: overall.wedged_resume_without_transcript_count,
        pcm_dropped_total: overall.pcm_dropped_total,
        pcm24k_zero_dropout_count: overall.pcm24k_zero_dropout_count,
        self_echo_count: overall.self_echo_count,
        duplicate_tts_count: overall.duplicate_tts_count,
        out_of_household_asr_count: overall.out_of_household_asr_count,
        empty_said_reply_count: overall.empty_said_reply_count,
        voice_sound_overlap_count: overall.voice_sound_overlap_count,
        mic_open_during_sound_count: overall.mic_open_during_sound_count,
        premature_turn_complete_count: overall.premature_turn_complete_count,
        barge_in_count: overall.barge_in_count,
        local_barge_in_retract_count: overall.local_barge_in_retract_count,
        ttfa_p50_ms: overall.ttfa_p50_ms,
        ttfa_p95_ms: overall.ttfa_p95_ms,
        tool_error_rates: overall.tool_error_rates,
        hard_violations: overall.hard_violations,
        warnings: overall.warnings,
        status: overall.status,
        by_git_sha,
        counters: counters.cloned(),
    }
}

fn sanitize_code_filename(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    for ch in code.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-') {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "anomaly".to_string()
    } else {
        trimmed.to_string()
    }
}

fn sanitize_trace_for_fixture(trace: &TurnTrace) -> TurnTrace {
    let mut clean = trace.clone();
    clean.scrubbed_summary = None;
    for tool in &mut clean.tools {
        let is_unsafe = tool.action_summary.as_deref().is_some_and(|summary| {
            summary.is_empty()
                || summary.len() > 32
                || !summary.bytes().all(|b| {
                    b.is_ascii_lowercase()
                        || b.is_ascii_digit()
                        || matches!(b, b'_' | b'-' | b':')
                })
        });
        if is_unsafe {
            tool.action_summary = None;
        }
    }
    clean
}

fn invariant_spec_for_code(code: &str) -> Value {
    if let Some(tool) = code.strip_prefix("tool_error_rate:") {
        return json!({
            "metric": format!("tool_error_rates.{tool}.error_rate"),
            "assertion": format!("tool_error_rates['{tool}'].error_rate < {TOOL_ERROR_RATE_HARD}"),
            "max_error_rate": TOOL_ERROR_RATE_HARD,
        });
    }
    match code {
        "self_echo" => json!({
            "metric": "self_echo_count",
            "assertion": format!("self_echo_count == 0 (all turns self_echo_ratio < {SELF_ECHO_THRESHOLD})"),
            "max_allowed": 0,
        }),
        "duplicate_tts_phrase" => json!({
            "metric": "duplicate_tts_count",
            "assertion": "duplicate_tts_count == 0",
            "max_allowed": 0,
        }),
        "wedged_resume_without_transcript" => json!({
            "metric": "wedged_resume_without_transcript_count",
            "assertion": "wedged_resume_without_transcript_count == 0",
            "max_allowed": 0,
        }),
        "wedged_resume_repeated" => json!({
            "metric": "wedged_resume_count",
            "assertion": "wedged_resume_count < 3",
            "max_allowed": 2,
        }),
        "pcm_dropped_excessive" => json!({
            "metric": "pcm_dropped_total",
            "assertion": format!("pcm_dropped_total < {PCM_DROPPED_HARD_THRESHOLD}"),
            "max_allowed": PCM_DROPPED_HARD_THRESHOLD.saturating_sub(1),
        }),
        "pcm24k_zero_dropout" => json!({
            "metric": "pcm24k_zero_dropout_count",
            "assertion": "pcm24k_zero_dropout_count == 0",
            "max_allowed": 0,
        }),
        "wake_eval_duty_high" => json!({
            "metric": "wake_eval_duty_p95_pct",
            "assertion": format!("wake_eval_duty_p95_pct < {WAKE_EVAL_DUTY_HARD_PCT}"),
            "max_allowed_pct": WAKE_EVAL_DUTY_HARD_PCT,
        }),
        "adapt_neg_margin_breach" => json!({
            "metric": "adapt_min_neg_margin",
            "assertion": format!("adapt_min_neg_margin >= {ADAPT_MIN_NEG_MARGIN_HARD}"),
            "min_required": ADAPT_MIN_NEG_MARGIN_HARD,
        }),
        "out_of_household_asr" => json!({
            "metric": "out_of_household_asr_count",
            "assertion": "out_of_household_asr_count == 0",
            "max_allowed": 0,
        }),
        "empty_said_reply" => json!({
            "metric": "empty_said_reply_count",
            "assertion": "empty_said_reply_count == 0",
            "max_allowed": 0,
        }),
        "voice_sound_overlap" => json!({
            "metric": "voice_sound_overlap_count",
            "assertion": "voice_sound_overlap_count == 0",
            "max_allowed": 0,
        }),
        "mic_open_during_sound" => json!({
            "metric": "mic_open_during_sound_count",
            "assertion": "mic_open_during_sound_count == 0",
            "max_allowed": 0,
        }),
        _ => json!({
            "metric": code,
            "assertion": format!("hard_violation('{code}') == 0"),
            "max_allowed": 0,
        }),
    }
}

fn write_json_file_0600(path: &Path, payload: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(payload)
        .map_err(|e| format!("serialize {}: {e}", path.display()))?;
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    file.write_all(&bytes)
        .and_then(|_| file.write_all(b"\n"))
        .and_then(|_| file.sync_all())
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Exports PII-stripped, runnable JSON regression fixtures grouped by hard anomaly code into
/// `out_dir`. Every fixture carries zero raw speech transcripts, exact sanitized trace telemetry,
/// an explicit `expected_invariant`, and a `repro_cmd`.
pub fn export_failure_fixtures(
    scorecard: &HealthScorecard,
    traces: &[TurnTrace],
    out_dir: &Path,
) -> Result<Vec<PathBuf>, String> {
    std::fs::create_dir_all(out_dir)
        .map_err(|e| format!("create {}: {e}", out_dir.display()))?;

    let mut written = Vec::new();
    let window_label = format!("{}h", scorecard.window_hours.ceil().max(1.0) as u64);

    for violation in &scorecard.hard_violations {
        let sample_set: HashSet<u64> = violation.sample_turn_ids.iter().copied().collect();
        let matched_traces: Vec<TurnTrace> = traces
            .iter()
            .filter(|t| sample_set.contains(&t.turn_id))
            .take(MAX_SAMPLE_TURN_IDS)
            .map(sanitize_trace_for_fixture)
            .collect();

        let git_shas: Vec<String> = scorecard.by_git_sha.keys().cloned().collect();
        let safe_code = sanitize_code_filename(&violation.code);
        let file_path = out_dir.join(format!("fixture-{safe_code}.json"));

        let payload = json!({
            "schema_version": 1,
            "id": format!("health-{safe_code}"),
            "anomaly_code": violation.code,
            "severity": violation.severity,
            "count": violation.count,
            "message": violation.message,
            "window_hours": scorecard.window_hours,
            "git_shas": git_shas,
            "sample_turn_ids": violation.sample_turn_ids,
            "expected_invariant": invariant_spec_for_code(&violation.code),
            "repro_cmd": format!("quackctl health --state-dir <STATE_DIR> --since {window_label} --json --strict"),
            "wake_summary": {
                "total_wakes": scorecard.total_wakes,
                "non_productive_wakes": scorecard.non_productive_wakes,
                "faph_proxy": scorecard.faph_proxy,
                "wake_eval_duty_p95_pct": scorecard.wake_eval_duty_p95_pct,
                "adapt_min_neg_margin": scorecard.adapt_min_neg_margin,
            },
            "traces": matched_traces,
        });

        write_json_file_0600(&file_path, &payload)?;
        written.push(file_path);
    }

    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::{ActiveTurnTimer, ToolTraceEntry};
    use tempfile::tempdir;

    #[test]
    fn self_echo_ratio_detects_verbatim_and_partial_echoes_and_ignores_unrelated() {
        // Verbatim Hebrew echo (including niqqud variance).
        let he_exact = compute_self_echo_ratio("הנה ברווז!", "הנה ברווז!");
        assert!(he_exact >= 0.99, "verbatim Hebrew echo must be ~1.0, got {he_exact}");

        let he_niqqud = compute_self_echo_ratio("הִנֵּה בַּרְוָז!", "הנה ברווז");
        assert!(he_niqqud >= 0.99, "niqqud-stripped echo must be ~1.0, got {he_niqqud}");

        // Verbatim & truncated English assistant-policy self-echo.
        let en_full = compute_self_echo_ratio(
            "I'm sorry, I can only speak English, Hebrew, and Russian.",
            "I'm sorry, I can only speak English, Hebrew, and Russian.",
        );
        assert!(en_full >= 0.99, "verbatim English echo got {en_full}");

        let en_partial = compute_self_echo_ratio(
            "I'm sorry, I can only speak English, Hebrew, and Russian.",
            "I'm sorry, I can only speak",
        );
        assert!(
            en_partial >= 0.8,
            "truncated multi-word self-echo must score >= 0.8, got {en_partial}"
        );

        // Empty, punctuation-only, unrelated, and short single-word follow-ups stay low.
        assert_eq!(compute_self_echo_ratio("", "הנה ברווז!"), 0.0);
        assert_eq!(compute_self_echo_ratio("הנה ברווז!", "   ...  "), 0.0);
        let unrelated = compute_self_echo_ratio("הנה ברווז!", "מה השעה במטבח?");
        assert!(unrelated < 0.1, "unrelated Hebrew got {unrelated}");
        let one_word = compute_self_echo_ratio(
            "Playing the rooster sound in the kitchen right now.",
            "kitchen",
        );
        assert!(
            one_word < SELF_ECHO_THRESHOLD,
            "single-word legitimate follow-up must not trip self-echo, got {one_word}"
        );
        let one_drop_echo = compute_self_echo_ratio(
            "I'm sorry, I can only speak English, Hebrew, and Russian.",
            "sorry can only speak English",
        );
        assert!(
            one_drop_echo >= 0.8,
            "1-word-dropped truncated self-echo must still score >= 0.8, got {one_drop_echo}"
        );
        let conversational_followup = compute_self_echo_ratio(
            "I'm sorry, I couldn't create that rainstorm sound right now. Would you like to try again?",
            "Play that sound again.",
        );
        assert!(
            conversational_followup < SELF_ECHO_THRESHOLD,
            "legitimate follow-up sharing scattered words must not trip self-echo, got {conversational_followup}"
        );
    }

    #[test]
    fn duplicate_tts_phrase_detects_repeated_clauses_and_ignores_natural_idioms() {
        for bad in [
            "הנה ברווז! הנה ברווז!",
            "הנה כלב! כלב הנה כלב!",
            "Here is a duck! Here is a duck!",
            "Вот утка! Вот утка!",
            "הנה ברווז הנה ברווז",
            "Okay, turning on the light. Okay, turning on the light.",
        ] {
            assert!(
                detect_duplicate_tts_phrase(bad),
                "expected duplicate TTS detection for {bad:?}"
            );
        }

        for good in [
            "",
            "   ",
            "OK.",
            "Quack! Quack!",
            "Bye bye! See you later.",
            "Ha ha, that was funny!",
            "No, no, don't worry about it.",
            "Tick tock, tick tock!",
            "The light in the kitchen is on. The fan in the kitchen is off.",
            "הנה ברווז!",
        ] {
            assert!(
                !detect_duplicate_tts_phrase(good),
                "natural phrase must not trigger duplicate TTS: {good:?}"
            );
        }
    }

    #[test]
    fn classify_transcript_script_handles_household_mixed_empty_and_out_of_household() {
        assert_eq!(classify_transcript_script(""), TranscriptClass::Empty);
        assert_eq!(classify_transcript_script("   <noise> [inaudible] "), TranscriptClass::Empty);
        assert_eq!(classify_transcript_script("Turn on the kitchen light"), TranscriptClass::En);
        assert_eq!(classify_transcript_script("Play Café de Flore"), TranscriptClass::En);
        assert_eq!(classify_transcript_script("הנה ברווז!"), TranscriptClass::He);
        assert_eq!(classify_transcript_script("Включи свет на кухне"), TranscriptClass::Ru);
        assert_eq!(classify_transcript_script("תנגן Coldplay"), TranscriptClass::Mixed);
        assert_eq!(classify_transcript_script("включи music"), TranscriptClass::Mixed);

        // Non-household scripts AND Kitchen Romance/Germanic hallucinations must all map to OutOfHousehold.
        for ooh in [
            "مرحبا كيف حالك",
            "नमस्ते दुनिया",
            "今天天气真好",
            "うん。ヘリコプター。",
            "Claro",
            "conclusiones",
            "el guaco",
            "Con la colla ce l'ho",
            "Gracias",
            "Es ist mal es",
            "Obrigado, tudo bem?",
            "Bonjour, c'est très bien.",
            "Ja.",
        ] {
            assert_eq!(
                classify_transcript_script(ooh),
                TranscriptClass::OutOfHousehold,
                "expected OutOfHousehold for {ooh:?}"
            );
        }
    }

    #[test]
    fn healthy_window_scores_pass_with_per_sha_rollups_and_ttfa_percentiles() {
        let mut traces = Vec::new();
        for (idx, (sha, eos, audio)) in [
            ("aaaa11112222", 400, 900),
            ("aaaa11112222", 500, 1100),
            ("bbbb33334444", 300, 700),
            ("bbbb33334444", 450, 1250),
        ]
        .into_iter()
        .enumerate()
        {
            let mut timer = ActiveTurnTimer::start(idx as u64 + 1, idx as u64 + 1);
            timer.trace.git_sha = Some(sha.to_string());
            timer.trace.trigger = Some("wake".into());
            timer.trace.wake_mode = Some("wake".into());
            timer.trace.wake_feedback = Some(WakeFeedbackKind::Confirmed);
            timer.trace.end_of_speech_ms = Some(eos);
            timer.trace.first_audio_ms = Some(audio);
            timer.trace.saw_input_transcript = true;
            timer.trace.turn_complete_seen = true;
            timer.trace.input_transcript_class = Some(TranscriptClass::En);
            timer.trace.output_transcript_class = Some(TranscriptClass::En);
            timer.trace.self_echo_ratio = Some(0.05);
            timer.trace.tools.push(ToolTraceEntry {
                tool: "sounds.play".into(),
                principal: "family_voice".into(),
                action_summary: Some("play:duck".into()),
                status: Some("playing".into()),
                started_ms: 500,
                duration_ms: 15,
                ok: true,
            });
            traces.push(timer.finish("ok"));
        }

        let mut wake_ev = WakeTelemetryEvent::new("wake_rollup");
        wake_ev.git_sha = Some("bbbb33334444".to_string());
        wake_ev.evals_per_min = Some(90.0);
        wake_ev.eval_duty_pct = Some(12.5);
        wake_ev.adapt_max_neg_margin = Some(0.35);

        let scorecard = evaluate_health_window(&traces, &[wake_ev], None, 24.0);
        assert_eq!(scorecard.status, "pass");
        assert!(scorecard.hard_violations.is_empty());
        assert!(scorecard.warnings.is_empty());
        assert_eq!(scorecard.total_turns, 4);
        assert_eq!(scorecard.total_wakes, 4);
        assert_eq!(scorecard.non_productive_wakes, 0);
        assert_eq!(scorecard.ttfa_p50_ms, Some(500)); // sorted: [400, 500, 600, 800] -> p50=500, p95=800
        assert_eq!(scorecard.ttfa_p95_ms, Some(800));
        assert_eq!(scorecard.wake_eval_duty_p95_pct, Some(12.5));
        assert_eq!(scorecard.adapt_min_neg_margin, Some(0.35));
        assert_eq!(scorecard.by_git_sha.len(), 2);
        assert_eq!(scorecard.by_git_sha["aaaa11112222"].total_turns, 2);
        assert_eq!(scorecard.by_git_sha["bbbb33334444"].total_turns, 2);
        assert_eq!(scorecard.tool_error_rates["sounds.play"].calls, 4);
        assert_eq!(scorecard.tool_error_rates["sounds.play"].errors, 0);
    }

    #[test]
    fn negative_control_kitchen_regressions_trigger_every_violation_with_zero_pii_leak() {
        const CANARY_PII: &str = "CANARY_PRIVATE_FAMILY_TRANSCRIPT_9981";
        let sha_bad = "badcafe12345";
        let sha_good = "goodbeef6789";

        let mut traces = Vec::new();

        // Turn 1: Healthy baseline on good SHA.
        let mut t_good = ActiveTurnTimer::start(1, 1);
        t_good.trace.git_sha = Some(sha_good.into());
        t_good.trace.trigger = Some("wake".into());
        t_good.trace.saw_input_transcript = true;
        t_good.trace.input_transcript_class = Some(TranscriptClass::He);
        t_good.trace.output_transcript_class = Some(TranscriptClass::He);
        t_good.trace.first_audio_ms = Some(600);
        traces.push(t_good.finish("ok"));

        // Turn 2: Self-echo (`"הנה ברווז!" == "הנה ברווז!"`) + duplicate TTS (`"הנה כלב! כלב הנה כלב!"`)
        //         + injected canary PII in debug-only `scrubbed_summary` & unsafe `action_summary`.
        let mut t_echo = ActiveTurnTimer::start(2, 2);
        t_echo.trace.git_sha = Some(sha_bad.into());
        t_echo.trace.self_echo_ratio = Some(compute_self_echo_ratio("הנה ברווז!", "הנה ברווז!"));
        t_echo.trace.duplicate_tts_phrase = detect_duplicate_tts_phrase("הנה כלב! כלב הנה כלב!");
        t_echo.trace.saw_input_transcript = true;
        t_echo.trace.input_transcript_class = Some(TranscriptClass::He);
        t_echo.trace.output_transcript_class = Some(TranscriptClass::He);
        t_echo.trace.scrubbed_summary = Some(CANARY_PII.into());
        t_echo.trace.tools.push(ToolTraceEntry {
            tool: "sounds.play".into(),
            principal: "family_voice".into(),
            action_summary: Some(format!("unsafe {CANARY_PII}")),
            status: Some("playing".into()),
            started_ms: 100,
            duration_ms: 10,
            ok: true,
        });
        traces.push(t_echo.finish("ok"));

        // Turn 3: Wedged resume without input transcript + pcm_dropped = 407.
        let mut t_wedged = ActiveTurnTimer::start(3, 3);
        t_wedged.trace.git_sha = Some(sha_bad.into());
        t_wedged.trace.resumed = true;
        t_wedged.trace.wedged_resume_triggered = true;
        t_wedged.trace.saw_input_transcript = false;
        t_wedged.trace.dropped_pcm_frames = 407;
        traces.push(t_wedged.finish("error"));

        // Turn 4: Mid-turn pcm24k_zero_dropout.
        let mut t_zero = ActiveTurnTimer::start(4, 4);
        t_zero.trace.git_sha = Some(sha_bad.into());
        t_zero.trace.error_kind = Some("pcm24k_zero_dropout".into());
        t_zero.trace.saw_input_transcript = true;
        traces.push(t_zero.finish("error"));

        // Turn 5: OutOfHousehold ASR (`"Con la colla ce l'ho"`).
        let mut t_ooh = ActiveTurnTimer::start(5, 5);
        t_ooh.trace.git_sha = Some(sha_bad.into());
        t_ooh.trace.saw_input_transcript = true;
        t_ooh.trace.input_transcript_class =
            Some(classify_transcript_script("Con la colla ce l'ho"));
        t_ooh.trace.output_transcript_class = Some(TranscriptClass::En);
        traces.push(t_ooh.finish("ok"));

        // Turn 6: Empty said reply + voice/sound overlap + mic open during sound.
        let mut t_empty = ActiveTurnTimer::start(6, 6);
        t_empty.trace.git_sha = Some(sha_bad.into());
        t_empty.trace.trigger = Some("wake".into());
        t_empty.trace.saw_input_transcript = false;
        t_empty.trace.input_transcript_class = Some(TranscriptClass::Empty);
        t_empty.trace.output_transcript_class = Some(TranscriptClass::En);
        t_empty.trace.first_audio_ms = Some(720);
        t_empty.trace.voice_sound_overlap_ms = 120;
        t_empty.trace.mic_open_during_sound_ms = 80;
        traces.push(t_empty.finish("ok"));

        // Turns 7..=9: `photos` 3/3 errors.
        for id in 7..=9u64 {
            let mut t_photo = ActiveTurnTimer::start(id, id);
            t_photo.trace.git_sha = Some(sha_bad.into());
            t_photo.trace.saw_input_transcript = true;
            t_photo.trace.input_transcript_class = Some(TranscriptClass::En);
            t_photo.trace.output_transcript_class = Some(TranscriptClass::En);
            t_photo.trace.tools.push(ToolTraceEntry {
                tool: "photos".into(),
                principal: "family_voice".into(),
                action_summary: Some("show".into()),
                status: Some("error".into()),
                started_ms: 200,
                duration_ms: 35,
                ok: false,
            });
            traces.push(t_photo.finish("ok"));
        }

        // Wake regressions: wake_eval_duty = 75% AND adapt_max_neg_margin breach (-0.02 < 0.05).
        let mut wake_duty = WakeTelemetryEvent::new("wake_rollup");
        wake_duty.git_sha = Some(sha_bad.into());
        wake_duty.evals_per_min = Some(480.0);
        wake_duty.eval_duty_pct = Some(75.0);
        wake_duty.adapt_pos = Some(8);
        wake_duty.adapt_fp = Some(2);
        wake_duty.adapt_max_neg_margin = Some(-0.02);

        let mut wake_fp = WakeTelemetryEvent::new("wake_feedback");
        wake_fp.git_sha = Some(sha_bad.into());
        wake_fp.feedback = Some(WakeFeedbackKind::RejectedFp);

        let scorecard = evaluate_health_window(&traces, &[wake_duty, wake_fp], None, 24.0);
        assert_eq!(scorecard.status, "fail");
        assert_eq!(scorecard.self_echo_count, 1);
        assert_eq!(scorecard.duplicate_tts_count, 1);
        assert_eq!(scorecard.wedged_resume_count, 1);
        assert_eq!(scorecard.wedged_resume_without_transcript_count, 1);
        assert_eq!(scorecard.pcm_dropped_total, 407);
        assert_eq!(scorecard.pcm24k_zero_dropout_count, 1);
        assert_eq!(scorecard.out_of_household_asr_count, 1);
        assert_eq!(scorecard.empty_said_reply_count, 1);
        assert_eq!(scorecard.voice_sound_overlap_count, 1);
        assert_eq!(scorecard.mic_open_during_sound_count, 1);
        assert_eq!(scorecard.wake_eval_duty_p95_pct, Some(75.0));
        assert_eq!(scorecard.adapt_min_neg_margin, Some(-0.02));
        assert_eq!(scorecard.tool_error_rates["photos"].calls, 3);
        assert_eq!(scorecard.tool_error_rates["photos"].errors, 3);

        // Verify per-SHA separation: good SHA passes, bad SHA fails.
        assert_eq!(scorecard.by_git_sha[sha_good].status, "pass");
        assert_eq!(scorecard.by_git_sha[sha_bad].status, "fail");

        // Every Kitchen regression code must be present as a hard violation.
        let hard_codes: HashSet<&str> = scorecard
            .hard_violations
            .iter()
            .map(|v| v.code.as_str())
            .collect();
        for expected_code in [
            "self_echo",
            "duplicate_tts_phrase",
            "wedged_resume_without_transcript",
            "pcm_dropped_excessive",
            "pcm24k_zero_dropout",
            "wake_eval_duty_high",
            "adapt_neg_margin_breach",
            "tool_error_rate:photos",
            "out_of_household_asr",
            "empty_said_reply",
            "voice_sound_overlap",
            "mic_open_during_sound",
        ] {
            assert!(
                hard_codes.contains(expected_code),
                "missing expected hard violation {expected_code:?}; got {hard_codes:?}"
            );
        }

        // Verify scorecard JSON contains zero PII.
        let scorecard_json = serde_json::to_string(&scorecard).unwrap();
        assert!(!scorecard_json.contains(CANARY_PII));
        assert!(!scorecard_json.contains("הנה ברווז"));
        assert!(!scorecard_json.contains("Con la colla"));

        // Export runnable regression fixtures and verify zero PII leak across every file.
        let dir = tempdir().unwrap();
        let exported = export_failure_fixtures(&scorecard, &traces, dir.path()).unwrap();
        assert_eq!(exported.len(), scorecard.hard_violations.len());
        for path in &exported {
            let raw = std::fs::read_to_string(path).unwrap();
            assert!(
                !raw.contains(CANARY_PII),
                "exported fixture {} leaked canary PII!",
                path.display()
            );
            assert!(!raw.contains("הנה ברווז"));
            assert!(!raw.contains("Con la colla"));
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            assert!(parsed["anomaly_code"].is_string());
            assert!(parsed["expected_invariant"]["assertion"].is_string());
            assert!(
                parsed["repro_cmd"]
                    .as_str()
                    .is_some_and(|s| s.contains("quackctl health"))
            );
        }
    }
}
