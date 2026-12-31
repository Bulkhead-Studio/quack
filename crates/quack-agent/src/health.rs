// SPDX-License-Identifier: MIT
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
    BargeInSource, DiagnosticsCounters, ToolTraceEntry, TranscriptClass, TurnTrace,
    WakeFeedbackKind, WakeTelemetryEvent,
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

/// Per-turn slow spoken reply budget (ms), matching `tools/quack-field-eval.py` (`SLOW_REPLY_MS`)
/// and evaluated independently from both `local_vad_eos_ms` and `server_vad_eos_ms`.
pub const SLOW_REPLY_BUDGET_MS: u64 = 2_200;

const MAX_SAMPLE_TURN_IDS: usize = 20;

/// Local-VAD barge-ins landing this soon after TTS onset are counted as likely self-barge-ins
/// (AEC3 not yet converged on the reply's own audio).
pub const SELF_BARGE_IN_WINDOW_MS: u64 = 2_000;

/// Warn once this many sub-2 s local-VAD barge-ins accumulate in one window.
pub const SUB2S_LOCAL_VAD_BARGE_IN_WARN: u64 = 3;

#[path = "health/game_health.rs"]
mod game_health;
pub use game_health::{GameHealthRollup, is_query_tool, launch_tool_family};

/// Per-input-language (`he` / `en` / `ru` / `out_of_household` / ...) double-response rollup.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct LanguageHealthRollup {
    pub turns: u64,
    #[serde(default)]
    pub ttfa_p50_ms: Option<u64>,
    #[serde(default)]
    pub local_ttfa_p50_ms: Option<u64>,
    #[serde(default)]
    pub slow_reply_count: u64,
    #[serde(default)]
    pub end_of_speech_p50_ms: Option<u64>,
    #[serde(default)]
    pub end_of_speech_p95_ms: Option<u64>,
    #[serde(default)]
    pub eos_drag_p50_ms: Option<u64>,
    #[serde(default)]
    pub eos_drag_p95_ms: Option<u64>,
    #[serde(default)]
    pub eos_drag_sample_count: usize,
    #[serde(default)]
    pub pre_post_duplicate_audio_turns: u64,
    #[serde(default)]
    pub query_pre_post_speech_turns: u64,
    #[serde(default)]
    pub audible_empty_said_reply_count: u64,
    #[serde(default)]
    pub duplicate_same_turn_tool_count: u64,
    #[serde(default)]
    pub sub2s_local_vad_barge_in_count: u64,
    #[serde(default)]
    pub sound_pack_local_vad_barge_in_count: u64,
}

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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample_turn_keys: Vec<(u64, DateTime<Utc>)>,
}

/// Per-`git_sha` rollup sharing identical metrics with the overall [`HealthScorecard`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HealthShaRollup {
    pub git_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_recorded_at: Option<DateTime<Utc>>,
    pub total_turns: u64,
    #[serde(default)]
    pub connection_error_count: u64,
    #[serde(default)]
    pub billing_error_count: u64,
    #[serde(default)]
    pub max_consecutive_connection_errors: u64,
    pub total_wakes: u64,
    pub non_productive_wakes: u64,
    pub faph_proxy: f64,
    pub wake_eval_duty_p95_pct: Option<f32>,
    #[serde(default)]
    pub wake_total_cpu_p95_pct: Option<f32>,
    #[serde(default)]
    pub aec_erle_p50_db: Option<f32>,
    #[serde(default)]
    pub aec_erle_sample_count: u64,
    #[serde(default)]
    pub aec_active_turns: u64,
    #[serde(default)]
    pub aec_active_missing_erle_turns: u64,
    pub adapt_min_neg_margin: Option<f32>,
    pub wedged_resume_count: u64,
    pub wedged_resume_without_transcript_count: u64,
    pub pcm_dropped_total: u64,
    pub pcm24k_zero_dropout_count: u64,
    pub self_echo_count: u64,
    pub duplicate_tts_count: u64,
    #[serde(default)]
    pub repeated_unprompted_reply_count: u64,
    #[serde(default)]
    pub tool_speech_blocked_count: u64,
    #[serde(default)]
    pub sound_intro_rejected_count: u64,
    #[serde(default)]
    pub pre_play_speech_suppressed_count: u64,
    #[serde(default)]
    pub stale_input_transcript_dropped_count: u64,
    pub out_of_household_asr_count: u64,
    pub empty_said_reply_count: u64,
    pub voice_sound_overlap_count: u64,
    pub mic_open_during_sound_count: u64,
    pub premature_turn_complete_count: u64,
    pub barge_in_count: u64,
    pub local_barge_in_retract_count: u64,
    #[serde(default)]
    pub pre_post_duplicate_audio_turns: u64,
    #[serde(default)]
    pub query_pre_post_speech_turns: u64,
    #[serde(default)]
    pub audible_empty_said_reply_count: u64,
    #[serde(default)]
    pub duplicate_same_turn_tool_count: u64,
    #[serde(default)]
    pub sub2s_local_vad_barge_in_count: u64,
    #[serde(default)]
    pub sound_pack_local_vad_barge_in_count: u64,
    #[serde(default)]
    pub game_health: GameHealthRollup,
    #[serde(default)]
    pub by_input_language: BTreeMap<String, LanguageHealthRollup>,
    pub ttfa_p50_ms: Option<u64>,
    pub ttfa_p95_ms: Option<u64>,
    #[serde(default)]
    pub local_ttfa_p50_ms: Option<u64>,
    #[serde(default)]
    pub local_ttfa_p95_ms: Option<u64>,
    #[serde(default)]
    pub slow_reply_count: u64,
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
    #[serde(default)]
    pub connection_error_count: u64,
    #[serde(default)]
    pub billing_error_count: u64,
    #[serde(default)]
    pub max_consecutive_connection_errors: u64,
    pub total_wakes: u64,
    pub non_productive_wakes: u64,
    pub faph_proxy: f64,
    pub wake_eval_duty_p95_pct: Option<f32>,
    #[serde(default)]
    pub wake_total_cpu_p95_pct: Option<f32>,
    #[serde(default)]
    pub aec_erle_p50_db: Option<f32>,
    #[serde(default)]
    pub aec_erle_sample_count: u64,
    #[serde(default)]
    pub aec_active_turns: u64,
    #[serde(default)]
    pub aec_active_missing_erle_turns: u64,
    pub adapt_min_neg_margin: Option<f32>,
    pub wedged_resume_count: u64,
    pub wedged_resume_without_transcript_count: u64,
    pub pcm_dropped_total: u64,
    pub pcm24k_zero_dropout_count: u64,
    pub self_echo_count: u64,
    pub duplicate_tts_count: u64,
    #[serde(default)]
    pub repeated_unprompted_reply_count: u64,
    #[serde(default)]
    pub tool_speech_blocked_count: u64,
    #[serde(default)]
    pub sound_intro_rejected_count: u64,
    #[serde(default)]
    pub pre_play_speech_suppressed_count: u64,
    #[serde(default)]
    pub stale_input_transcript_dropped_count: u64,
    pub out_of_household_asr_count: u64,
    pub empty_said_reply_count: u64,
    pub voice_sound_overlap_count: u64,
    pub mic_open_during_sound_count: u64,
    pub premature_turn_complete_count: u64,
    pub barge_in_count: u64,
    pub local_barge_in_retract_count: u64,
    #[serde(default)]
    pub pre_post_duplicate_audio_turns: u64,
    #[serde(default)]
    pub query_pre_post_speech_turns: u64,
    #[serde(default)]
    pub audible_empty_said_reply_count: u64,
    #[serde(default)]
    pub duplicate_same_turn_tool_count: u64,
    #[serde(default)]
    pub sub2s_local_vad_barge_in_count: u64,
    #[serde(default)]
    pub sound_pack_local_vad_barge_in_count: u64,
    #[serde(default)]
    pub game_health: GameHealthRollup,
    #[serde(default)]
    pub by_input_language: BTreeMap<String, LanguageHealthRollup>,
    pub ttfa_p50_ms: Option<u64>,
    pub ttfa_p95_ms: Option<u64>,
    #[serde(default)]
    pub local_ttfa_p50_ms: Option<u64>,
    #[serde(default)]
    pub local_ttfa_p95_ms: Option<u64>,
    #[serde(default)]
    pub slow_reply_count: u64,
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

/// Compare complete ordered replies. Set overlap would confuse a correction
/// or a shorter answer with a repeated recording.
pub fn unprompted_repeat(previous: &str, current: &str, trace: &TurnTrace) -> bool {
    if trace.trigger.as_deref() != Some("followup") || trace.saw_input_transcript
        || trace.first_audio_ms.is_none() || previous.is_empty() || current.is_empty()
    {
        return false;
    }
    let words = normalize_text_words(current);
    !words.is_empty() && normalize_text_words(previous) == words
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
    let sanitized = crate::voice::sanitize_transcript_text(output);
    let trimmed = sanitized.trim();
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
            if (short.len() >= 4 || (short.len() >= 3 && phrase_char_len(short) >= 12))
                && long.windows(short.len()).any(|w| w == short.as_slice())
            {
                return true;
            }
        }
    }

    // 2. Flat word-stream repetition (catches missing punctuation between duplicated phrases).
    //    Track clause indices so adjacent 2-word repeats across a sentence boundary
    //    (e.g. `"...in your calendar. Your calendar isn't linked..."`) do not false-positive,
    //    while intra-clause duplicates (`"הנה ברווז הנה ברווז"`) and cross-clause stutters
    //    (`"הנה כלב! כלב הנה כלב!"`, `n >= 3`) remain caught.
    let mut words = Vec::new();
    let mut word_clauses = Vec::new();
    for (clause_idx, seg) in trimmed
        .split(['.', '!', '?', ';', '\n', '…', '—', ':'])
        .enumerate()
    {
        for w in normalize_text_words(seg) {
            words.push(w);
            word_clauses.push(clause_idx);
        }
    }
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
            // Adjacent repetition (`gap == 0`): for short bigrams (`n == 2`), require both
            // occurrences to fall inside the same clause so natural sentence-boundary
            // anadiplosis does not trigger a false positive.
            if words[i + n..i + 2 * n] == *phrase
                && (n >= 3 || word_clauses[i] == word_clauses[i + 2 * n - 1])
            {
                return true;
            }
            // Near-adjacent repetition separated by 1 inserted stutter word (`gap == 1`):
            // require either a longer repeated phrase or a true stutter word belonging to
            // the phrase itself (e.g. `"הנה כלב! כלב הנה כלב!"`), avoiding false positives
            // on natural confirmations like `"Got it! I got it set for 5 minutes."`.
            if i + 2 * n + 1 <= words.len()
                && words[i + n + 1..i + 2 * n + 1] == *phrase
                && (n >= 4 || (n >= 3 && chars >= 12) || phrase.contains(&words[i + n]))
            {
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

    for (i, ch) in cleaned.char_indices() {
        // A temperature unit is notation. Keep English words and names
        // in a Hebrew or Russian sentence visible as mixed speech.
        if matches!(ch, 'C' | 'F')
            && cleaned[..i]
                .strip_suffix('°')
                .is_some_and(|n| n.trim_end().ends_with(|c: char| c.is_ascii_digit()))
            && !cleaned[i + 1..].starts_with(char::is_alphanumeric)
        {
            continue;
        }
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

#[derive(Default)]
struct SampleTurns {
    ids: Vec<u64>,
    keys: Vec<(u64, DateTime<Utc>)>,
}

impl SampleTurns {
    fn push(&mut self, trace: &TurnTrace) {
        let key = (trace.turn_id, trace.started_at);
        if self.keys.len() < MAX_SAMPLE_TURN_IDS && !self.keys.contains(&key) {
            self.keys.push(key);
            if self.ids.len() < MAX_SAMPLE_TURN_IDS && !self.ids.contains(&trace.turn_id) {
                self.ids.push(trace.turn_id);
            }
        }
    }

    fn into_parts(self) -> (Vec<u64>, Vec<(u64, DateTime<Utc>)>) {
        (self.ids, self.keys)
    }
}

fn make_violation(
    code: impl Into<String>,
    severity: &'static str,
    count: u64,
    message: String,
    samples: SampleTurns,
) -> HealthViolation {
    let (sample_turn_ids, sample_turn_keys) = samples.into_parts();
    HealthViolation {
        code: code.into(),
        severity: severity.to_string(),
        count,
        message,
        sample_turn_ids,
        sample_turn_keys,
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
        Some("touch" | "timer" | "alarm" | "system" | "companion" | "proactive" | "agent_turn")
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

/// Like [`is_empty_said_reply`] but only when assistant PCM actually played (fenced/suppressed
/// chunks never count, see `TurnTrace::suppressed_audio_chunks`).
fn is_audible_empty_said_reply(trace: &TurnTrace) -> bool {
    is_empty_said_reply(trace)
        && (trace.first_audio_ms.is_some()
            || trace.audio_chunks_pre_tool > 0
            || trace.audio_chunks_post_tool > 0)
}

/// Launch family of a trace tool entry that actually applied its effect (a sounds `*-miss` /
/// `needs-create` result is a lookup step, not a launch).
fn applied_launch_family(tool: &ToolTraceEntry) -> Option<&'static str> {
    let family = launch_tool_family(&tool.tool)?;
    if !tool.ok
        || matches!(
            tool.status.as_deref(),
            Some("superseded" | "cancelled" | "not_started")
        )
    {
        return None;
    }
    if family == "sounds.play"
        && !tool
            .status
            .as_deref()
            .is_some_and(|s| s.starts_with("play") || s.starts_with("replay"))
    {
        return None;
    }
    Some(family)
}

/// Audible pre-tool lead-in AND audible post-tool speech around launch-only tool turns: the
/// spoken confirmation was said twice in one provider turn.
fn is_pre_post_duplicate_audio(trace: &TurnTrace) -> bool {
    trace.audio_chunks_pre_tool > 0
        && trace.audio_chunks_post_tool > 0
        && !trace.tools.is_empty()
        && trace.tools.iter().all(|t| launch_tool_family(&t.tool).is_some())
        && trace.tools.iter().any(|t| applied_launch_family(t).is_some())
}

/// Audible pre-tool filler ("Let me check...") AND audible post-tool answer around a read-only
/// query tool (`clock.now`, `sounds.search`, `weather.get`, `calendar.next`, ...). Disjoint from
/// [`is_pre_post_duplicate_audio`] so turns are never double-counted.
fn is_query_pre_post_speech(trace: &TurnTrace) -> bool {
    trace.audio_chunks_pre_tool > 0
        && trace.audio_chunks_post_tool > 0
        && !is_pre_post_duplicate_audio(trace)
        && trace.tools.iter().any(|t| is_query_tool(&t.tool))
}

/// Extra applied executions of the same launch family inside one turn (e.g. 2x `sounds.play`).
fn duplicate_launch_executions(trace: &TurnTrace) -> u64 {
    let mut per_family: BTreeMap<&'static str, u64> = BTreeMap::new();
    for family in trace.tools.iter().filter_map(applied_launch_family) {
        *per_family.entry(family).or_default() += 1;
    }
    per_family.values().map(|n| n.saturating_sub(1)).sum()
}

fn is_sub2s_local_vad_barge_in(trace: &TurnTrace) -> bool {
    trace.barge_in_source == BargeInSource::LocalVad
        && matches!(
            (trace.first_audio_ms, trace.barge_in_ms),
            (Some(audio), Some(barge)) if barge.saturating_sub(audio) < SELF_BARGE_IN_WINDOW_MS
        )
}

fn input_language_bucket(trace: &TurnTrace) -> &'static str {
    match trace.input_transcript_class {
        Some(TranscriptClass::He) => "he",
        Some(TranscriptClass::En) => "en",
        Some(TranscriptClass::Ru) => "ru",
        Some(TranscriptClass::OutOfHousehold) => "out_of_household",
        Some(TranscriptClass::Mixed) => "mixed",
        Some(TranscriptClass::Empty) => "empty",
        None => "unknown",
    }
}

/// A wake opens a session once: its first `live` turn (or a legacy `wake` turn). Follow-up and
/// barge-in turns inherit `wake_mode = "wake"` but are not new wakes.
fn is_wake_opening_trace(trace: &TurnTrace) -> bool {
    match trace.trigger.as_deref() {
        Some("wake") => true,
        Some("live") | None => trace.wake_mode.as_deref() == Some("wake"),
        _ => false,
    }
}

/// Unique wake sessions: opening traces deduplicated by `session_id` (unscoped traces count once each).
fn count_wake_sessions(traces: &[&TurnTrace]) -> u64 {
    let mut sessions = BTreeSet::new();
    let mut unscoped = 0u64;
    for trace in traces.iter().filter(|t| is_wake_opening_trace(t)) {
        match trace.session_id {
            Some(id) => {
                sessions.insert(id);
            }
            None => unscoped += 1,
        }
    }
    sessions.len() as u64 + unscoped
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
    let wake_turns = count_wake_sessions(traces);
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
        .filter(|t| t.status != "connection_error")
        .filter(|t| {
            is_non_productive_feedback(t.wake_feedback)
                || t.error_kind.as_deref() == Some("false_wake")
                || (is_wake_opening_trace(t)
                    && t.wake_feedback != Some(WakeFeedbackKind::Confirmed)
                    && matches!(t.status.as_str(), "idle_timeout" | "not_addressed"))
        })
        .count() as u64;
    let non_productive_wakes = wake_event_non_prod.max(trace_non_prod);

    let eff_hours = effective_window_hours(traces, wake_events, window_hours);
    let faph_proxy = non_productive_wakes as f64 / eff_hours;

    let mut duty_samples: Vec<f32> = wake_events
        .iter()
        .filter(|e| e.kind == "wake_rollup")
        .filter_map(|e| e.eval_duty_pct)
        .filter(|v| v.is_finite())
        .collect();
    duty_samples.sort_by(|a, b| a.total_cmp(b));
    let wake_eval_duty_p95_pct = percentile_f32(&duty_samples, 0.95);

    let mut total_cpu_samples: Vec<f32> = wake_events
        .iter()
        .filter(|e| e.kind == "wake_rollup")
        .filter_map(|e| e.eval_total_cpu_pct)
        .filter(|v| v.is_finite())
        .collect();
    total_cpu_samples.sort_by(|a, b| a.total_cmp(b));
    let wake_total_cpu_p95_pct = percentile_f32(&total_cpu_samples, 0.95);

    let mut aec_erle_samples: Vec<f32> = traces
        .iter()
        .filter_map(|t| t.aec_erle_db)
        .filter(|v| v.is_finite())
        .collect();
    let aec_erle_sample_count = aec_erle_samples.len() as u64;
    let aec_active_turns = traces.iter().filter(|t| t.had_active_aec()).count() as u64;
    let aec_active_missing_erle_turns = traces
        .iter()
        .filter(|t| t.had_active_aec() && !t.aec_erle_db.is_some_and(f32::is_finite))
        .count() as u64;
    aec_erle_samples.sort_by(|a, b| a.total_cmp(b));
    let aec_erle_p50_db = percentile_f32(&aec_erle_samples, 0.50);

    let adapt_min_neg_margin = wake_events
        .iter()
        .filter_map(|e| e.adapt_max_neg_margin)
        .filter(|v| v.is_finite())
        .fold(None, |acc: Option<f32>, v| {
            Some(acc.map_or(v, |cur| cur.min(v)))
        });

    let mut connection_error_count = 0u64;
    let mut billing_error_count = 0u64;
    let mut wedged_resume_count: u64 = 0;
    let mut wedged_resume_without_transcript_count: u64 = 0;
    let mut pcm_dropped_total: u64 = 0;
    let mut pcm24k_zero_dropout_count: u64 = 0;
    let mut self_echo_count: u64 = 0;
    let mut duplicate_tts_count: u64 = 0;
    let mut repeated_unprompted_reply_count = 0;
    let mut tool_speech_blocked_count = 0;
    let mut sound_intro_rejected_count = 0u64;
    let mut pre_play_speech_suppressed_count = 0u64;
    let mut stale_input_transcript_dropped_count = 0u64;
    let mut out_of_household_asr_count: u64 = 0;
    let mut empty_said_reply_count: u64 = 0;
    let mut voice_sound_overlap_count: u64 = 0;
    let mut mic_open_during_sound_count: u64 = 0;
    let mut premature_turn_complete_count: u64 = 0;
    let mut barge_in_count: u64 = 0;
    let mut local_barge_in_retract_count: u64 = 0;
    let mut pre_post_duplicate_audio_turns: u64 = 0;
    let mut query_pre_post_speech_turns: u64 = 0;
    let mut audible_empty_said_reply_count: u64 = 0;
    let mut duplicate_same_turn_tool_count: u64 = 0;
    let mut sub2s_local_vad_barge_in_count: u64 = 0;
    let mut sound_pack_local_vad_barge_in_count: u64 = 0;
    let mut slow_reply_count: u64 = 0;
    #[allow(clippy::type_complexity)]
    let mut by_language: BTreeMap<
        &'static str,
        (LanguageHealthRollup, Vec<u64>, Vec<u64>, Vec<u64>, Vec<u64>),
    > = BTreeMap::new();

    let mut connection_error_turns = SampleTurns::default();
    let mut billing_error_turns = SampleTurns::default();
    let mut wedged_turns = SampleTurns::default();
    let mut wedged_no_tx_turns = SampleTurns::default();
    let mut pcm_dropped_turns = SampleTurns::default();
    let mut pcm24k_zero_turns = SampleTurns::default();
    let mut self_echo_turns = SampleTurns::default();
    let mut duplicate_tts_turns = SampleTurns::default();
    let mut repeated_reply_turns = SampleTurns::default();
    let mut blocked_speech_turns = SampleTurns::default();
    let mut sound_intro_rejected_turns = SampleTurns::default();
    let mut pre_play_suppressed_turns = SampleTurns::default();
    let mut stale_input_dropped_turns = SampleTurns::default();
    let mut ooh_asr_turns = SampleTurns::default();
    let mut empty_said_turns = SampleTurns::default();
    let mut overlap_turns = SampleTurns::default();
    let mut mic_during_sound_turns = SampleTurns::default();
    let mut premature_tc_turns = SampleTurns::default();
    let mut local_retract_turns = SampleTurns::default();
    let mut pre_post_dup_turns = SampleTurns::default();
    let mut query_pre_post_turns = SampleTurns::default();
    let mut duplicate_tool_turns = SampleTurns::default();
    let mut sub2s_barge_turns = SampleTurns::default();

    let mut ttfa_samples: Vec<u64> = Vec::new();
    let mut local_ttfa_samples: Vec<u64> = Vec::new();
    let mut local_slow_reply_count: u64 = 0;
    let mut local_slow_reply_turns = SampleTurns::default();
    let mut tool_stats: BTreeMap<String, (u64, u64, SampleTurns)> = BTreeMap::new();

    for trace in traces {
        if trace.status == "connection_error" {
            connection_error_count += 1;
            connection_error_turns.push(trace);
        }
        // A provider may report billing failure after setup, on an established stream.
        if trace.error_kind.as_deref() == Some("billing_depleted") {
            billing_error_count += 1;
            billing_error_turns.push(trace);
        }

        if is_wedged_resume(trace) {
            wedged_resume_count += 1;
            wedged_turns.push(trace);
            if !trace.saw_input_transcript {
                wedged_resume_without_transcript_count += 1;
                wedged_no_tx_turns.push(trace);
            }
        }

        if trace.dropped_pcm_frames > 0 {
            pcm_dropped_total = pcm_dropped_total.saturating_add(trace.dropped_pcm_frames);
            pcm_dropped_turns.push(trace);
        }

        if trace.error_kind.as_deref() == Some("pcm24k_zero_dropout") {
            pcm24k_zero_dropout_count += 1;
            pcm24k_zero_turns.push(trace);
        }

        if trace
            .self_echo_ratio
            .is_some_and(|r| r.is_finite() && r >= SELF_ECHO_THRESHOLD)
        {
            self_echo_count += 1;
            self_echo_turns.push(trace);
        }

        if trace.tool_speech_blocked {
            tool_speech_blocked_count += 1;
            blocked_speech_turns.push(trace);
        }
        if trace.sound_intro_rejected {
            sound_intro_rejected_count += 1;
            sound_intro_rejected_turns.push(trace);
        }
        if trace.pre_play_speech_suppressed {
            pre_play_speech_suppressed_count += 1;
            pre_play_suppressed_turns.push(trace);
        }
        if trace.stale_input_transcript_dropped > 0 {
            stale_input_transcript_dropped_count = stale_input_transcript_dropped_count
                .saturating_add(u64::from(trace.stale_input_transcript_dropped));
            stale_input_dropped_turns.push(trace);
        }
        if trace.repeated_unprompted_reply {
            repeated_unprompted_reply_count += 1;
            repeated_reply_turns.push(trace);
        }
        if trace.duplicate_tts_phrase {
            duplicate_tts_count += 1;
            duplicate_tts_turns.push(trace);
        }

        if trace.input_transcript_class == Some(TranscriptClass::OutOfHousehold)
            || trace.output_transcript_class == Some(TranscriptClass::OutOfHousehold)
        {
            out_of_household_asr_count += 1;
            ooh_asr_turns.push(trace);
        }

        if is_empty_said_reply(trace) {
            empty_said_reply_count += 1;
            empty_said_turns.push(trace);
        }

        if trace.voice_sound_overlap_ms > 0 {
            voice_sound_overlap_count += 1;
            overlap_turns.push(trace);
        }

        if trace.mic_open_during_sound_ms > 0 {
            mic_open_during_sound_count += 1;
            mic_during_sound_turns.push(trace);
        }

        if trace.premature_turn_complete_count > 0 {
            premature_turn_complete_count += u64::from(trace.premature_turn_complete_count);
            premature_tc_turns.push(trace);
        }

        let turn_barge_ins = u64::from(trace.barge_in_count).max(u64::from(
            trace.barge_in_source != BargeInSource::None || trace.barge_in_ms.is_some(),
        ));
        barge_in_count += turn_barge_ins;

        if trace.local_barge_in_retracted {
            local_barge_in_retract_count += 1;
            local_retract_turns.push(trace);
        }

        let (lang, lang_ttfa, lang_local_ttfa, lang_eos, lang_eos_drag) =
            by_language.entry(input_language_bucket(trace)).or_default();
        lang.turns += 1;
        if is_pre_post_duplicate_audio(trace) {
            pre_post_duplicate_audio_turns += 1;
            lang.pre_post_duplicate_audio_turns += 1;
            pre_post_dup_turns.push(trace);
        } else if is_query_pre_post_speech(trace) {
            query_pre_post_speech_turns += 1;
            lang.query_pre_post_speech_turns += 1;
            query_pre_post_turns.push(trace);
        }
        if is_audible_empty_said_reply(trace) {
            audible_empty_said_reply_count += 1;
            lang.audible_empty_said_reply_count += 1;
        }
        let duplicate_launches = duplicate_launch_executions(trace)
            + u64::from(trace.timer_set_pair.is_some_and(|pair| pair.duplicate()));
        if duplicate_launches > 0 {
            duplicate_same_turn_tool_count += duplicate_launches;
            lang.duplicate_same_turn_tool_count += duplicate_launches;
            duplicate_tool_turns.push(trace);
        }
        if is_sub2s_local_vad_barge_in(trace) {
            sub2s_local_vad_barge_in_count += 1;
            lang.sub2s_local_vad_barge_in_count += 1;
            sub2s_barge_turns.push(trace);
        }
        if trace.sound_pack_barge_in {
            sound_pack_local_vad_barge_in_count += 1;
            lang.sound_pack_local_vad_barge_in_count += 1;
        }

        if trace.status != "cancelled"
            && !is_non_speech_trigger(trace.trigger.as_deref())
            && trace.voice_model_id.is_some()
        {
            // Keep `end_of_speech_p50/p95` tracking server/finalized EOS (compared against
            // `local_vad_eos_ms` via `eos_drag_ms`), while evaluating TTFA independently from
            // BOTH server/finalized EOS and `local_vad_eos_ms` so late server endpoints cannot
            // mask slow user-perceived replies.
            let eos = trace.server_vad_eos_ms.or(trace.end_of_speech_ms);
            if let Some(eos) = eos {
                lang_eos.push(eos);
            }
            if let Some(drag) = trace.eos_drag_ms {
                lang_eos_drag.push(drag);
            }
            if let Some(first_audio) = trace.first_audio_ms {
                let vad_eos = [trace.server_vad_eos_ms, trace.local_vad_eos_ms]
                    .into_iter()
                    .flatten()
                    .find(|&candidate| first_audio >= candidate);
                let fallback_eos = trace
                    .end_of_speech_ms
                    .filter(|&candidate| first_audio > candidate);
                let ttfa = if let Some(eos) = vad_eos.or(fallback_eos) {
                    Some(first_audio - eos)
                } else if trace.end_of_speech_ms == Some(first_audio) {
                    // `end_of_speech_ms` was self-stamped by first audio without a real
                    // server/local VAD EOS; omit rather than reporting a bogus 0 ms TTFA.
                    None
                } else {
                    Some(first_audio)
                };
                if let Some(ttfa) = ttfa {
                    ttfa_samples.push(ttfa);
                    lang_ttfa.push(ttfa);
                }
                let local_ttfa = trace
                    .local_vad_eos_ms
                    .filter(|&local_eos| first_audio >= local_eos)
                    .map(|local_eos| first_audio - local_eos);
                if let Some(local_ms) = local_ttfa {
                    local_ttfa_samples.push(local_ms);
                    lang_local_ttfa.push(local_ms);
                    if local_ms > SLOW_REPLY_BUDGET_MS {
                        local_slow_reply_count += 1;
                        local_slow_reply_turns.push(trace);
                    }
                }
                let server_ttfa = eos
                    .filter(|&server_eos| first_audio >= server_eos)
                    .map(|server_eos| first_audio - server_eos);
                if trace.status == "ok"
                    && trace.saw_input_transcript
                    && (local_ttfa.is_some_and(|ms| ms > SLOW_REPLY_BUDGET_MS)
                        || server_ttfa.is_some_and(|ms| ms > SLOW_REPLY_BUDGET_MS))
                {
                    slow_reply_count += 1;
                    lang.slow_reply_count += 1;
                }
            }
        }

        for (idx, tool) in trace.tools.iter().enumerate() {
            let entry = tool_stats
                .entry(tool.tool.clone())
                .or_insert_with(|| (0, 0, SampleTurns::default()));
            entry.0 += 1;
            if !tool.ok {
                let recovered_music_miss = tool.tool == "music.play"
                    && tool.status.as_deref() == Some("no_confident_match")
                    && trace.tools[idx + 1..]
                        .iter()
                        .take_while(|later| later.tool != "youtube.play")
                        .any(|later| {
                            later.tool == "music.play"
                                && later.ok
                                && matches!(
                                    later.status.as_deref(),
                                    Some("ok" | "started" | "playing")
                                )
                        });
                if !recovered_music_miss {
                    entry.1 += 1;
                    entry.2.push(trace);
                }
            }
        }
    }

    ttfa_samples.sort_unstable();
    local_ttfa_samples.sort_unstable();
    let ttfa_p50_ms = percentile_u64(&ttfa_samples, 0.50);
    let ttfa_p95_ms = percentile_u64(&ttfa_samples, 0.95);
    let local_ttfa_p50_ms = percentile_u64(&local_ttfa_samples, 0.50);
    let local_ttfa_p95_ms = percentile_u64(&local_ttfa_samples, 0.95);
    let by_input_language: BTreeMap<String, LanguageHealthRollup> = by_language
        .into_iter()
        .map(
            |(bucket, (mut rollup, mut samples, mut local_samples, mut eos_samples, mut eos_drag_samples))| {
                samples.sort_unstable();
                local_samples.sort_unstable();
                eos_samples.sort_unstable();
                eos_drag_samples.sort_unstable();
                rollup.ttfa_p50_ms = percentile_u64(&samples, 0.50);
                rollup.local_ttfa_p50_ms = percentile_u64(&local_samples, 0.50);
                rollup.end_of_speech_p50_ms = percentile_u64(&eos_samples, 0.50);
                rollup.end_of_speech_p95_ms = percentile_u64(&eos_samples, 0.95);
                rollup.eos_drag_p50_ms = percentile_u64(&eos_drag_samples, 0.50);
                rollup.eos_drag_p95_ms = percentile_u64(&eos_drag_samples, 0.95);
                rollup.eos_drag_sample_count = eos_drag_samples.len();
                (bucket.to_string(), rollup)
            },
        )
        .collect();

    let mut tool_error_rates = BTreeMap::new();
    let mut hard_violations = Vec::new();
    let mut warnings = Vec::new();

    let longest_streak = traces
        .split(|t| t.status != "connection_error")
        .max_by_key(|run| run.len())
        .unwrap_or_default();
    let max_consecutive_connection_errors = longest_streak.len() as u64;
    let connection_error_rate = connection_error_count as f64 / total_turns.max(1) as f64;
    if billing_error_count > 0 {
        hard_violations.push(make_violation(
            "voice_billing_depleted",
            "hard",
            billing_error_count,
            format!(
                "{billing_error_count} voice turn(s) denied by billing, quota or access controls"
            ),
            billing_error_turns,
        ));
    }
    if max_consecutive_connection_errors >= 3 {
        let mut streak_turns = SampleTurns::default();
        for t in longest_streak {
            streak_turns.push(t);
        }
        hard_violations.push(make_violation(
            "voice_connection_error_streak",
            "hard",
            max_consecutive_connection_errors,
            format!(
                "{max_consecutive_connection_errors} consecutive voice connections failed"
            ),
            streak_turns,
        ));
    } else if connection_error_count >= 2 && connection_error_rate >= 0.25 {
        hard_violations.push(make_violation(
            "voice_connection_error_rate",
            "hard",
            connection_error_count,
            format!(
                "Voice connections failed on {connection_error_count}/{total_turns} turns ({:.0}%)",
                connection_error_rate * 100.0
            ),
            connection_error_turns,
        ));
    } else if connection_error_count > 0 {
        warnings.push(make_violation(
            "voice_connection_errors",
            "warn",
            connection_error_count,
            format!(
                "Voice connections failed on {connection_error_count}/{total_turns} turns"
            ),
            connection_error_turns,
        ));
    }

    for (tool_name, (calls, errors, err_turns)) in tool_stats {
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
            hard_violations.push(make_violation(
                format!("tool_error_rate:{tool_name}"),
                "hard",
                errors,
                format!(
                    "tool `{tool_name}` error rate {:.0}% ({errors}/{calls} failed)",
                    error_rate * 100.0
                ),
                err_turns,
            ));
        } else if errors > 0 {
            warnings.push(make_violation(
                format!("tool_errors:{tool_name}"),
                "warn",
                errors,
                format!(
                    "tool `{tool_name}` recorded {errors}/{calls} error(s) ({:.0}%)",
                    error_rate * 100.0
                ),
                err_turns,
            ));
        }
    }

    if self_echo_count > 0 {
        hard_violations.push(make_violation(
            "self_echo",
            "hard",
            self_echo_count,
            format!(
                "{self_echo_count} turn(s) triggered self_echo_ratio >= {SELF_ECHO_THRESHOLD:.2}"
            ),
            self_echo_turns,
        ));
    }

    if tool_speech_blocked_count > 0 {
        warnings.push(make_violation(
            "tool_speech_blocked",
            "warn",
            tool_speech_blocked_count,
            format!("{tool_speech_blocked_count} turn(s) contained tool syntax in provider speech"),
            blocked_speech_turns,
        ));
    }
    let sound_turns = traces
        .iter()
        .filter(|t| {
            t.sound_intro_rejected
                || t.pre_play_speech_suppressed
                || t.tools
                    .iter()
                    .any(|tc| tc.tool == "sounds" || tc.tool.starts_with("sounds."))
        })
        .count()
        .max(1) as u64;
    let sound_intro_rejected_rate = sound_intro_rejected_count as f64 / sound_turns as f64;
    if sound_intro_rejected_count >= 2 && sound_intro_rejected_rate >= 0.25 {
        hard_violations.push(make_violation(
            "sound_intro_rejected_repeated",
            "hard",
            sound_intro_rejected_count,
            format!(
                "{sound_intro_rejected_count}/{sound_turns} live Sound Pack introduction(s) failed content guard ({:.0}%)",
                sound_intro_rejected_rate * 100.0
            ),
            sound_intro_rejected_turns,
        ));
    } else if sound_intro_rejected_count > 0 {
        warnings.push(make_violation(
            "sound_intro_rejected",
            "warn",
            sound_intro_rejected_count,
            format!("{sound_intro_rejected_count} live Sound Pack introduction(s) failed content guard and were muted cleanly"),
            sound_intro_rejected_turns,
        ));
    }
    let pre_play_suppressed_rate = pre_play_speech_suppressed_count as f64 / sound_turns as f64;
    if pre_play_speech_suppressed_count >= 2 && pre_play_suppressed_rate >= 0.25 {
        hard_violations.push(make_violation(
            "pre_play_speech_suppressed_repeated",
            "hard",
            pre_play_speech_suppressed_count,
            format!(
                "{pre_play_speech_suppressed_count}/{sound_turns} sound turn(s) suppressed repeated pre-play speech ({:.0}%)",
                pre_play_suppressed_rate * 100.0
            ),
            pre_play_suppressed_turns,
        ));
    } else if pre_play_speech_suppressed_count > 0 {
        warnings.push(make_violation(
            "pre_play_speech_suppressed",
            "warn",
            pre_play_speech_suppressed_count,
            format!("{pre_play_speech_suppressed_count} turn(s) suppressed repeated pre-play speech before sounds.play"),
            pre_play_suppressed_turns,
        ));
    }
    let stale_dropped_rate = stale_input_transcript_dropped_count as f64 / total_turns.max(1) as f64;
    if stale_input_transcript_dropped_count >= 3 && stale_dropped_rate >= 0.25 {
        hard_violations.push(make_violation(
            "stale_input_transcript_dropped_high",
            "hard",
            stale_input_transcript_dropped_count,
            format!(
                "{stale_input_transcript_dropped_count} stale/duplicate input transcription(s) dropped across {total_turns} turns ({:.0}%)",
                stale_dropped_rate * 100.0
            ),
            stale_input_dropped_turns,
        ));
    } else if stale_input_transcript_dropped_count > 0 {
        warnings.push(make_violation(
            "stale_input_transcript_dropped",
            "warn",
            stale_input_transcript_dropped_count,
            format!("{stale_input_transcript_dropped_count} stale/duplicate input transcription(s) dropped"),
            stale_input_dropped_turns,
        ));
    }
    if repeated_unprompted_reply_count > 0 {
        hard_violations.push(make_violation(
            "repeated_unprompted_reply",
            "hard",
            repeated_unprompted_reply_count,
            format!("{repeated_unprompted_reply_count} repeated replies without a fresh request"),
            repeated_reply_turns,
        ));
    }
    if duplicate_tts_count > 0 {
        hard_violations.push(make_violation(
            "duplicate_tts_phrase",
            "hard",
            duplicate_tts_count,
            format!("{duplicate_tts_count} turn(s) emitted duplicated TTS phrases"),
            duplicate_tts_turns,
        ));
    }

    if wedged_resume_without_transcript_count > 0 {
        hard_violations.push(make_violation(
            "wedged_resume_without_transcript",
            "hard",
            wedged_resume_without_transcript_count,
            format!(
                "{wedged_resume_without_transcript_count} wedged resumed turn(s) occurred with zero input transcript"
            ),
            wedged_no_tx_turns,
        ));
    } else if wedged_resume_count >= 3 {
        hard_violations.push(make_violation(
            "wedged_resume_repeated",
            "hard",
            wedged_resume_count,
            format!("{wedged_resume_count} repeated wedged resumed turns detected"),
            wedged_turns,
        ));
    } else if wedged_resume_count > 0 {
        warnings.push(make_violation(
            "wedged_resume",
            "warn",
            wedged_resume_count,
            format!("{wedged_resume_count} wedged resumed turn(s) recovered"),
            wedged_turns,
        ));
    }

    if pcm_dropped_total >= PCM_DROPPED_HARD_THRESHOLD {
        hard_violations.push(make_violation(
            "pcm_dropped_excessive",
            "hard",
            pcm_dropped_total,
            format!(
                "{pcm_dropped_total} uplink PCM frames dropped (hard limit < {PCM_DROPPED_HARD_THRESHOLD})"
            ),
            pcm_dropped_turns,
        ));
    } else if pcm_dropped_total > 0 {
        warnings.push(make_violation(
            "pcm_dropped",
            "warn",
            pcm_dropped_total,
            format!("{pcm_dropped_total} uplink PCM frame(s) dropped"),
            pcm_dropped_turns,
        ));
    }

    if pcm24k_zero_dropout_count > 0 {
        hard_violations.push(make_violation(
            "pcm24k_zero_dropout",
            "hard",
            pcm24k_zero_dropout_count,
            format!(
                "{pcm24k_zero_dropout_count} mid-turn digital-zero PCM24k dropout(s) detected"
            ),
            pcm24k_zero_turns,
        ));
    }

    if let Some(duty_p95) = wake_eval_duty_p95_pct {
        if duty_p95 >= WAKE_EVAL_DUTY_HARD_PCT {
            hard_violations.push(make_violation(
                "wake_eval_duty_high",
                "hard",
                duty_samples
                    .iter()
                    .filter(|&&v| v >= WAKE_EVAL_DUTY_HARD_PCT)
                    .count() as u64,
                format!(
                    "wake eval duty p95={duty_p95:.1}% exceeds hard budget {WAKE_EVAL_DUTY_HARD_PCT:.0}%"
                ),
                SampleTurns::default(),
            ));
        } else if duty_p95 >= WAKE_EVAL_DUTY_WARN_PCT {
            warnings.push(make_violation(
                "wake_eval_duty_elevated",
                "warn",
                duty_samples
                    .iter()
                    .filter(|&&v| v >= WAKE_EVAL_DUTY_WARN_PCT)
                    .count() as u64,
                format!(
                    "wake eval duty p95={duty_p95:.1}% exceeds warn budget {WAKE_EVAL_DUTY_WARN_PCT:.0}%"
                ),
                SampleTurns::default(),
            ));
        }
    }

    if let Some(min_margin) = adapt_min_neg_margin {
        if min_margin < ADAPT_MIN_NEG_MARGIN_HARD {
            hard_violations.push(make_violation(
                "adapt_neg_margin_breach",
                "hard",
                wake_events
                    .iter()
                    .filter(|e| {
                        e.adapt_max_neg_margin
                            .is_some_and(|m| m.is_finite() && m < ADAPT_MIN_NEG_MARGIN_HARD)
                    })
                    .count() as u64,
                format!(
                    "wake adaptation min negative-bank margin {min_margin:.3} breached safety gate {ADAPT_MIN_NEG_MARGIN_HARD:.2}"
                ),
                SampleTurns::default(),
            ));
        } else if min_margin < ADAPT_MIN_NEG_MARGIN_WARN {
            warnings.push(make_violation(
                "adapt_neg_margin_tight",
                "warn",
                wake_events
                    .iter()
                    .filter(|e| {
                        e.adapt_max_neg_margin
                            .is_some_and(|m| m.is_finite() && m < ADAPT_MIN_NEG_MARGIN_WARN)
                    })
                    .count() as u64,
                format!(
                    "wake adaptation min negative-bank margin {min_margin:.3} below comfortable band {ADAPT_MIN_NEG_MARGIN_WARN:.2}"
                ),
                SampleTurns::default(),
            ));
        }
    }

    if out_of_household_asr_count > 0 {
        hard_violations.push(make_violation(
            "out_of_household_asr",
            "hard",
            out_of_household_asr_count,
            format!(
                "{out_of_household_asr_count} turn(s) classified as out_of_household ASR/output"
            ),
            ooh_asr_turns,
        ));
    }

    if empty_said_reply_count > 0 {
        hard_violations.push(make_violation(
            "empty_said_reply",
            "hard",
            empty_said_reply_count,
            format!(
                "{empty_said_reply_count} turn(s) produced a spoken reply with empty user transcript"
            ),
            empty_said_turns,
        ));
    }

    if voice_sound_overlap_count > 0 {
        hard_violations.push(make_violation(
            "voice_sound_overlap",
            "hard",
            voice_sound_overlap_count,
            format!(
                "{voice_sound_overlap_count} turn(s) overlapped assistant TTS with active Sound Pack audio"
            ),
            overlap_turns,
        ));
    }

    if mic_open_during_sound_count > 0 {
        hard_violations.push(make_violation(
            "mic_open_during_sound",
            "hard",
            mic_open_during_sound_count,
            format!(
                "{mic_open_during_sound_count} turn(s) left microphone open during Sound Pack playback"
            ),
            mic_during_sound_turns,
        ));
    }

    if premature_turn_complete_count > 0 {
        warnings.push(make_violation(
            "premature_turn_complete",
            "warn",
            premature_turn_complete_count,
            format!(
                "{premature_turn_complete_count} premature turnComplete event(s) observed"
            ),
            premature_tc_turns,
        ));
    }

    if local_barge_in_retract_count >= 3 {
        warnings.push(make_violation(
            "local_barge_in_retract_high",
            "warn",
            local_barge_in_retract_count,
            format!(
                "{local_barge_in_retract_count} local VAD barge-in(s) retracted (false local interrupts)"
            ),
            local_retract_turns,
        ));
    }

    if pre_post_duplicate_audio_turns > 0 {
        hard_violations.push(make_violation(
            "pre_post_duplicate_audio",
            "hard",
            pre_post_duplicate_audio_turns,
            format!(
                "{pre_post_duplicate_audio_turns} launch turn(s) spoke both a pre-tool lead-in and audible post-tool chatter"
            ),
            pre_post_dup_turns,
        ));
    }

    if query_pre_post_speech_turns > 0 {
        warnings.push(make_violation(
            "query_pre_post_speech",
            "warn",
            query_pre_post_speech_turns,
            format!(
                "{query_pre_post_speech_turns} query-tool turn(s) spoke pre-tool filler before the post-tool answer"
            ),
            query_pre_post_turns,
        ));
    }

    if duplicate_same_turn_tool_count > 0 {
        hard_violations.push(make_violation(
            "duplicate_same_turn_tool",
            "hard",
            duplicate_same_turn_tool_count,
            format!(
                "{duplicate_same_turn_tool_count} duplicate timer or media/display effect(s) in a single turn"
            ),
            duplicate_tool_turns,
        ));
    }

    if sub2s_local_vad_barge_in_count >= SUB2S_LOCAL_VAD_BARGE_IN_WARN {
        warnings.push(make_violation(
            "sub2s_local_vad_barge_in_high",
            "warn",
            sub2s_local_vad_barge_in_count,
            format!(
                "{sub2s_local_vad_barge_in_count} local VAD barge-in(s) fired < {SELF_BARGE_IN_WINDOW_MS} ms after TTS onset (likely self-barge-in)"
            ),
            sub2s_barge_turns,
        ));
    }

    if non_productive_wakes >= 4 && faph_proxy > 2.0 {
        warnings.push(make_violation(
            "faph_proxy_high",
            "warn",
            non_productive_wakes,
            format!(
                "non-productive wake rate {faph_proxy:.2}/hr ({non_productive_wakes} wakes in {eff_hours:.1}h)"
            ),
            SampleTurns::default(),
        ));
    }

    if let Some(p95) = ttfa_p95_ms
        && p95 > TTFA_P95_WARN_MS
    {
        warnings.push(make_violation(
            "ttfa_p95_slow",
            "warn",
            1,
            format!("TTFA p95={p95}ms exceeds {TTFA_P95_WARN_MS}ms budget"),
            SampleTurns::default(),
        ));
    }
    if let Some(local_p95) = local_ttfa_p95_ms
        && local_p95 > TTFA_P95_WARN_MS
    {
        warnings.push(make_violation(
            "local_ttfa_p95_slow",
            "warn",
            local_slow_reply_count.max(1),
            format!(
                "local-EOS TTFA p95={local_p95}ms exceeds {TTFA_P95_WARN_MS}ms budget ({local_slow_reply_count} local-EOS slow turn(s) > {SLOW_REPLY_BUDGET_MS}ms)"
            ),
            local_slow_reply_turns,
        ));
    }

    let game_health = game_health::summarize_game_health(traces);
    if game_health.clue_preempted_count > 0 {
        warnings.push(make_violation(
            "game_clue_preempted",
            "warn",
            game_health.clue_preempted_count,
            format!("{} game audio clue preemption(s) detected", game_health.clue_preempted_count),
            SampleTurns::default(),
        ));
    }
    if game_health.unsolicited_tts_count > 0 {
        warnings.push(make_violation(
            "game_unsolicited_tts",
            "warn",
            game_health.unsolicited_tts_count,
            format!("{} unsolicited game TTS turn(s) detected", game_health.unsolicited_tts_count),
            SampleTurns::default(),
        ));
    }
    let status = if !hard_violations.is_empty() {
        "fail"
    } else if !warnings.is_empty() {
        "warn"
    } else {
        "pass"
    }
    .to_string();

    let latest_recorded_at = traces
        .iter()
        .map(|t| t.started_at)
        .chain(wake_events.iter().map(|e| e.recorded_at))
        .max();

    HealthShaRollup {
        git_sha,
        latest_recorded_at,
        total_turns,
        connection_error_count,
        billing_error_count,
        max_consecutive_connection_errors,
        total_wakes,
        non_productive_wakes,
        faph_proxy,
        wake_eval_duty_p95_pct,
        wake_total_cpu_p95_pct,
        aec_erle_p50_db,
        aec_erle_sample_count,
        aec_active_turns,
        aec_active_missing_erle_turns,
        adapt_min_neg_margin,
        wedged_resume_count,
        wedged_resume_without_transcript_count,
        pcm_dropped_total,
        pcm24k_zero_dropout_count,
        self_echo_count,
        duplicate_tts_count,
        repeated_unprompted_reply_count,
        tool_speech_blocked_count,
        sound_intro_rejected_count,
        pre_play_speech_suppressed_count,
        stale_input_transcript_dropped_count,
        out_of_household_asr_count,
        empty_said_reply_count,
        voice_sound_overlap_count,
        mic_open_during_sound_count,
        premature_turn_complete_count,
        barge_in_count,
        local_barge_in_retract_count,
        pre_post_duplicate_audio_turns,
        query_pre_post_speech_turns,
        audible_empty_said_reply_count,
        duplicate_same_turn_tool_count,
        sub2s_local_vad_barge_in_count,
        sound_pack_local_vad_barge_in_count,
        game_health,
        by_input_language,
        ttfa_p50_ms,
        ttfa_p95_ms,
        local_ttfa_p50_ms,
        local_ttfa_p95_ms,
        slow_reply_count,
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
    // Sort once so the overall rollup and every SHA see the same chronological order.
    let mut all_traces: Vec<&TurnTrace> = traces.iter().collect();
    all_traces.sort_by_key(|trace| (trace.started_at, trace.turn_id));
    let all_wakes: Vec<&WakeTelemetryEvent> = wake_events.iter().collect();
    let eff_window = effective_window_hours(&all_traces, &all_wakes, window_hours);

    let mut overall = compute_rollup("overall".to_string(), &all_traces, &all_wakes, eff_window);

    if let Some(c) = counters {
        if c.underrun_count > 0 {
            overall.warnings.push(make_violation(
                "audio_underruns",
                "warn",
                c.underrun_count,
                format!("{} playback audio underrun(s) reported", c.underrun_count),
                SampleTurns::default(),
            ));
        }
        if c.dropped_stale_audio_chunks > 20 {
            overall.warnings.push(make_violation(
                "dropped_stale_audio_chunks",
                "warn",
                c.dropped_stale_audio_chunks,
                format!(
                    "{} stale audio chunks dropped across turns",
                    c.dropped_stale_audio_chunks
                ),
                SampleTurns::default(),
            ));
        }
        if overall.hard_violations.is_empty() && !overall.warnings.is_empty() {
            overall.status = "warn".to_string();
        }
    }

    let mut grouped_traces: BTreeMap<String, Vec<&TurnTrace>> = BTreeMap::new();
    let mut grouped_wakes: BTreeMap<String, Vec<&WakeTelemetryEvent>> = BTreeMap::new();
    let mut all_shas: BTreeSet<String> = BTreeSet::new();

    for trace in all_traces {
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
        connection_error_count: overall.connection_error_count,
        billing_error_count: overall.billing_error_count,
        max_consecutive_connection_errors: overall.max_consecutive_connection_errors,
        total_wakes: overall.total_wakes,
        non_productive_wakes: overall.non_productive_wakes,
        faph_proxy: overall.faph_proxy,
        wake_eval_duty_p95_pct: overall.wake_eval_duty_p95_pct,
        wake_total_cpu_p95_pct: overall.wake_total_cpu_p95_pct,
        aec_erle_p50_db: overall.aec_erle_p50_db,
        aec_erle_sample_count: overall.aec_erle_sample_count,
        aec_active_turns: overall.aec_active_turns,
        aec_active_missing_erle_turns: overall.aec_active_missing_erle_turns,
        adapt_min_neg_margin: overall.adapt_min_neg_margin,
        wedged_resume_count: overall.wedged_resume_count,
        wedged_resume_without_transcript_count: overall.wedged_resume_without_transcript_count,
        pcm_dropped_total: overall.pcm_dropped_total,
        pcm24k_zero_dropout_count: overall.pcm24k_zero_dropout_count,
        self_echo_count: overall.self_echo_count,
        duplicate_tts_count: overall.duplicate_tts_count,
        repeated_unprompted_reply_count: overall.repeated_unprompted_reply_count,
        tool_speech_blocked_count: overall.tool_speech_blocked_count,
        sound_intro_rejected_count: overall.sound_intro_rejected_count,
        pre_play_speech_suppressed_count: overall.pre_play_speech_suppressed_count,
        stale_input_transcript_dropped_count: overall.stale_input_transcript_dropped_count,
        out_of_household_asr_count: overall.out_of_household_asr_count,
        empty_said_reply_count: overall.empty_said_reply_count,
        voice_sound_overlap_count: overall.voice_sound_overlap_count,
        mic_open_during_sound_count: overall.mic_open_during_sound_count,
        premature_turn_complete_count: overall.premature_turn_complete_count,
        barge_in_count: overall.barge_in_count,
        local_barge_in_retract_count: overall.local_barge_in_retract_count,
        pre_post_duplicate_audio_turns: overall.pre_post_duplicate_audio_turns,
        query_pre_post_speech_turns: overall.query_pre_post_speech_turns,
        audible_empty_said_reply_count: overall.audible_empty_said_reply_count,
        duplicate_same_turn_tool_count: overall.duplicate_same_turn_tool_count,
        sub2s_local_vad_barge_in_count: overall.sub2s_local_vad_barge_in_count,
        sound_pack_local_vad_barge_in_count: overall.sound_pack_local_vad_barge_in_count,
        game_health: overall.game_health,
        by_input_language: overall.by_input_language,
        ttfa_p50_ms: overall.ttfa_p50_ms,
        ttfa_p95_ms: overall.ttfa_p95_ms,
        local_ttfa_p50_ms: overall.local_ttfa_p50_ms,
        local_ttfa_p95_ms: overall.local_ttfa_p95_ms,
        slow_reply_count: overall.slow_reply_count,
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
        "voice_billing_depleted" => json!({
            "metric": "billing_error_count",
            "assertion": "billing_error_count == 0",
            "max_allowed": 0,
        }),
        "voice_connection_error_streak" => json!({
            "metric": "max_consecutive_connection_errors",
            "assertion": "max_consecutive_connection_errors < 3",
            "max_allowed": 2,
        }),
        "voice_connection_error_rate" => json!({
            "metric": "connection_error_count",
            "assertion": "connection_error_count < 2 || connection_error_count / total_turns < 0.25",
        }),
        "self_echo" => json!({
            "metric": "self_echo_count",
            "assertion": format!("self_echo_count == 0 (all turns self_echo_ratio < {SELF_ECHO_THRESHOLD})"),
            "max_allowed": 0,
        }),
        "tool_speech_blocked" => json!({
            "metric": "tool_speech_blocked_count",
            "assertion": "tool_speech_blocked_count == 0",
        }),
        "sound_intro_rejected_repeated" => json!({
            "metric": "sound_intro_rejected_count",
            "assertion": "sound_intro_rejected_count < 2 || sound_intro_rejected_count / sound_turns < 0.25",
        }),
        "pre_play_speech_suppressed_repeated" => json!({
            "metric": "pre_play_speech_suppressed_count",
            "assertion": "pre_play_speech_suppressed_count < 2 || pre_play_speech_suppressed_count / sound_turns < 0.25",
        }),
        "stale_input_transcript_dropped_high" => json!({
            "metric": "stale_input_transcript_dropped_count",
            "assertion": "stale_input_transcript_dropped_count < 3 || stale_input_transcript_dropped_count / total_turns < 0.25",
        }),
        "repeated_unprompted_reply" => json!({
            "metric": "repeated_unprompted_reply_count",
            "assertion": "repeated_unprompted_reply_count == 0",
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
        "pre_post_duplicate_audio" => json!({
            "metric": "pre_post_duplicate_audio_turns",
            "assertion": "pre_post_duplicate_audio_turns == 0",
            "max_allowed": 0,
        }),
        "duplicate_same_turn_tool" => json!({
            "metric": "duplicate_same_turn_tool_count",
            "assertion": "duplicate_same_turn_tool_count == 0",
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
        let matched_traces: Vec<TurnTrace> = if !violation.sample_turn_keys.is_empty() {
            let key_set: HashSet<(u64, DateTime<Utc>)> =
                violation.sample_turn_keys.iter().copied().collect();
            traces
                .iter()
                .filter(|t| key_set.contains(&(t.turn_id, t.started_at)))
                .take(MAX_SAMPLE_TURN_IDS)
                .map(sanitize_trace_for_fixture)
                .collect()
        } else {
            let sample_set: HashSet<u64> = violation.sample_turn_ids.iter().copied().collect();
            traces
                .iter()
                .filter(|t| sample_set.contains(&t.turn_id))
                .take(MAX_SAMPLE_TURN_IDS)
                .map(sanitize_trace_for_fixture)
                .collect()
        };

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
            "Here's a dump truck!  <audio src=\"audio://dump-truck\"/>",
            "Here's a rainstorm! <sound src=\"audio://rainstorm\"/>",
        ] {
            assert!(
                !detect_duplicate_tts_phrase(good),
                "natural phrase must not trigger duplicate TTS: {good:?}"
            );
        }
        assert_eq!(
            crate::voice::sanitize_transcript_text("Here's a dump truck!  <audio src=\"audio://dump-truck\"/>"),
            "Here's a dump truck!"
        );
    }

    #[test]
    fn numeric_temperature_units_do_not_switch_the_reply_language() {
        use TranscriptClass::*;
        for (text, expected) in [
            ("It's 24°C.", En),
            ("בחוץ 24°C.", He),
            ("На улице -2°C.", Ru),
            ("בחוץ 68 °F.", He),
            ("На улице 24°C in London.", Mixed),
            ("בחוץ 24°Cool.", Mixed),
            ("השיר C", Mixed),
        ] {
            assert_eq!(classify_transcript_script(text), expected, "{text}");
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
            timer.trace.voice_model_id = Some("models/gemini-4-live".into());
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
                error_code: None,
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
    fn recovered_music_miss_does_not_trip_tool_error_rate_while_unrecovered_or_video_sub_does() {
        let mk_tool = |tool: &str, ok: bool, status: Option<&str>| ToolTraceEntry {
            tool: tool.into(),
            principal: "family_voice".into(),
            action_summary: None,
            status: status.map(str::to_owned),
            error_code: (!ok).then(|| "no_confident_match".into()),
            started_ms: 400,
            duration_ms: 20,
            ok,
        };
        let mk_turn = |id: u64, tools: Vec<ToolTraceEntry>| {
            let mut timer = ActiveTurnTimer::start(id, 1);
            timer.trace.trigger = Some("live".into());
            timer.trace.wake_feedback = Some(WakeFeedbackKind::Confirmed);
            timer.trace.git_sha = Some("aaaa11112222".into());
            timer.trace.tools = tools;
            timer.finish("ok")
        };

        // Two turns that miss and immediately recover via confirmed music.play must pass cleanly.
        let recovered = vec![
            mk_turn(
                1,
                vec![
                    mk_tool("music.play", false, Some("no_confident_match")),
                    mk_tool("music.play", true, Some("playing")),
                ],
            ),
            mk_turn(
                2,
                vec![
                    mk_tool("music.play", false, Some("no_confident_match")),
                    mk_tool("music.play", true, Some("started")),
                ],
            ),
        ];
        let card = evaluate_health_window(&recovered, &[], None, 1.0);
        assert_eq!(card.status, "pass", "violations={:?}", card.hard_violations);
        assert_eq!(card.tool_error_rates["music.play"].calls, 4);
        assert_eq!(card.tool_error_rates["music.play"].errors, 0);

        // Missing status, unrecovered miss, or intervening youtube.play still counts as an error.
        for bad_tools in [
            vec![
                mk_tool("music.play", false, Some("no_confident_match")),
                mk_tool("music.play", true, None),
            ],
            vec![
                mk_tool("music.play", false, Some("no_confident_match")),
                mk_tool("youtube.play", true, Some("playing")),
                mk_tool("music.play", true, Some("playing")),
            ],
            vec![mk_tool("music.play", false, Some("no_confident_match"))],
        ] {
            let bad = vec![mk_turn(1, bad_tools.clone()), mk_turn(2, bad_tools)];
            let bad_card = evaluate_health_window(&bad, &[], None, 1.0);
            assert_eq!(bad_card.tool_error_rates["music.play"].errors, 2);
        }
    }

    #[test]
    fn voice_connection_streak_uses_start_times_and_excludes_false_wakes() {
        let mut traces = connection_traces(12, &[1, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        traces[2].wake_feedback = Some(WakeFeedbackKind::DeadAir);
        traces.swap(1, 6);
        let card = evaluate_health_window(&traces, &[], None, 1.0);
        assert_eq!(card.status, "fail");
        assert_eq!(card.total_wakes, 12);
        assert_eq!(card.non_productive_wakes, 0);
        assert_eq!(card.faph_proxy, 0.0);
        assert_eq!(card.connection_error_count, 11);
        assert_eq!(card.billing_error_count, 0);
        assert_eq!(card.max_consecutive_connection_errors, 10);
        assert!(card.warnings.is_empty());
        assert_eq!(card.hard_violations.len(), 1);
        let violation = &card.hard_violations[0];
        assert_eq!(violation.code, "voice_connection_error_streak");
        assert_eq!(violation.count, 10);
        assert_eq!(violation.sample_turn_ids, (3..=12).collect::<Vec<u64>>());
        let sha = &card.by_git_sha["aaaa11112222"];
        assert_eq!(sha.connection_error_count, 11);
        assert_eq!(sha.max_consecutive_connection_errors, 10);
        assert_eq!(sha.hard_violations, card.hard_violations);
    }

    fn connection_traces(total: u64, failures: &[u64]) -> Vec<TurnTrace> {
        let start = Utc::now();
        (1..=total)
            .map(|id| {
                let mut timer = ActiveTurnTimer::start(id, id);
                timer.trace.started_at = start + chrono::Duration::seconds(id as i64);
                timer.trace.git_sha = Some("aaaa11112222".into());
                timer.trace.trigger = Some("wake".into());
                if failures.contains(&id) {
                    timer.trace.ws_close_code = Some(1011);
                    timer.trace.error_kind = Some("ws_1011".into());
                    timer.finish("connection_error")
                } else {
                    timer.finish("ok")
                }
            })
            .collect()
    }

    #[test]
    fn voice_billing_depletion_fails_immediately_without_hiding_connection_streak() {
        let mut traces = connection_traces(3, &[1, 2, 3]);
        traces[1].error_kind = Some("billing_depleted".into());

        // Single billing-depleted connection error fails on billing and warns on connection error.
        let single = evaluate_health_window(&traces[1..2], &[], None, 1.0);
        assert_eq!(single.status, "fail");
        assert_eq!(single.billing_error_count, 1);
        assert_eq!(single.by_git_sha["aaaa11112222"].billing_error_count, 1);
        assert_eq!(single.hard_violations.len(), 1);
        assert_eq!(single.hard_violations[0].code, "voice_billing_depleted");
        assert_eq!(single.hard_violations[0].sample_turn_ids, [2]);
        assert_eq!(single.warnings.len(), 1);
        assert_eq!(single.warnings[0].code, "voice_connection_errors");

        // Full 3-error streak surfaces BOTH billing depletion AND connection error streak.
        let card = evaluate_health_window(&traces[..], &[], None, 1.0);
        assert_eq!(card.status, "fail");
        assert_eq!(card.billing_error_count, 1);
        let codes: Vec<&str> = card.hard_violations.iter().map(|v| v.code.as_str()).collect();
        assert_eq!(codes, vec!["voice_billing_depleted", "voice_connection_error_streak"]);
        assert_eq!(card.hard_violations[0].sample_turn_ids, [2]);
        assert_eq!(card.hard_violations[1].sample_turn_ids, [1, 2, 3]);

        // Mid-stream billing failure (not a connection_error) emits only billing depletion.
        traces[1].status = "error".into();
        let stream = evaluate_health_window(&traces[1..2], &[], None, 1.0);
        assert_eq!(stream.connection_error_count, 0);
        assert_eq!(stream.hard_violations.len(), 1);
        assert_eq!(stream.hard_violations[0].code, "voice_billing_depleted");
        assert!(stream.warnings.is_empty());
    }

    #[test]
    fn voice_connection_rate_fails_at_one_quarter_without_a_streak() {
        let traces = connection_traces(9, &[1, 3]);
        for total in [4, 8] {
            let card = evaluate_health_window(&traces[..total], &[], None, 1.0);
            assert_eq!(card.status, "fail");
            assert_eq!(card.max_consecutive_connection_errors, 1);
            assert_eq!(card.hard_violations.len(), 1);
            assert_eq!(card.hard_violations[0].code, "voice_connection_error_rate");
            assert_eq!(card.hard_violations[0].sample_turn_ids, [1, 3]);
            assert!(card.warnings.is_empty());
        }
        assert_eq!(
            evaluate_health_window(&traces, &[], None, 1.0).status,
            "warn"
        );
    }

    #[test]
    fn voice_single_transient_connection_error_warns() {
        let traces = connection_traces(10, &[4]);
        let card = evaluate_health_window(&traces, &[], None, 1.0);
        assert_eq!(card.status, "warn");
        assert_eq!(card.connection_error_count, 1);
        assert!(card.hard_violations.is_empty());
        assert_eq!(card.warnings.len(), 1);
        assert_eq!(card.warnings[0].code, "voice_connection_errors");
        assert_eq!(card.warnings[0].sample_turn_ids, [4]);
    }

    #[test]
    fn voice_connection_counters_are_per_sha_and_default_on_legacy_cards() {
        let mut traces = connection_traces(5, &[1, 3, 5]);
        for index in [1, 3] {
            traces[index].git_sha = Some("bbbb33334444".into());
        }
        let card = evaluate_health_window(&traces, &[], None, 1.0);
        assert_eq!(card.max_consecutive_connection_errors, 1);
        assert_eq!(
            card.by_git_sha["aaaa11112222"].max_consecutive_connection_errors,
            3
        );
        assert_eq!(card.by_git_sha["bbbb33334444"].status, "pass");
        let mut legacy = serde_json::to_value(card).unwrap();
        for key in [
            "connection_error_count",
            "billing_error_count",
            "max_consecutive_connection_errors",
        ] {
            assert!(legacy.as_object_mut().unwrap().remove(key).is_some());
            for sha in legacy["by_git_sha"].as_object_mut().unwrap().values_mut() {
                assert!(sha.as_object_mut().unwrap().remove(key).is_some());
            }
        }
        let parsed: HealthScorecard = serde_json::from_value(legacy).unwrap();
        assert_eq!(parsed.connection_error_count, 0);
        assert_eq!(parsed.billing_error_count, 0);
        assert_eq!(parsed.max_consecutive_connection_errors, 0);
        assert_eq!(parsed.by_git_sha["aaaa11112222"].connection_error_count, 0);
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
            error_code: None,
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
                error_code: None,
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

    fn launch_entry(tool: &str, status: &str, ok: bool) -> ToolTraceEntry {
        ToolTraceEntry {
            tool: tool.into(),
            principal: "family_voice".into(),
            action_summary: None,
            status: Some(status.into()),
            error_code: None,
            started_ms: 400,
            duration_ms: 12,
            ok,
        }
    }

    fn classed_turn(id: u64, input: TranscriptClass) -> ActiveTurnTimer {
        let mut timer = ActiveTurnTimer::start(id, id);
        timer.trace.git_sha = Some("e1a9e74".into());
        timer.trace.voice_model_id = Some("models/gemini-4-live".into());
        timer.trace.saw_input_transcript = input != TranscriptClass::Empty;
        timer.trace.input_transcript_class = Some(input);
        timer.trace.output_transcript_class = Some(TranscriptClass::He);
        timer
    }

    #[test]
    fn timer_incident_exports_only_comparisons_for_separate_creations() {
        let mut turn = classed_turn(1, TranscriptClass::He);
        let mut set = |label: &str, seconds: u64, id: &str| {
            turn.trace.tools.push(launch_entry("timer.set", "ok", true));
            turn.observe_timer_set(label, &json!({"timer":{"duration_secs":seconds,"id":id}}));
        };
        set("Private Tea", 120, "private-a");
        set("Private Tea", 240, "private-b");
        set("private  tea", 120, "private-c");
        let traces = [turn.finish("ok")];
        let card = evaluate_health_window(&traces, &[], None, 24.0);
        assert_eq!(card.duplicate_same_turn_tool_count, 1);
        let dir = tempdir().unwrap();
        let files = export_failure_fixtures(&card, &traces, dir.path()).unwrap();
        let file = files.iter().find(|p| p.ends_with("fixture-duplicate_same_turn_tool.json")).unwrap();
        let data = std::fs::read_to_string(file).unwrap();
        assert!(!data.to_lowercase().contains("private"));
        let case: Value = serde_json::from_str(&data).unwrap();
        assert_eq!(case["traces"][0]["timer_set_pair"]["same_literal_label"], false);
    }

    #[test]
    fn ttfa_uses_server_vad_when_first_audio_stamps_end_of_speech() {
        let mut turn = classed_turn(1, TranscriptClass::He);
        turn.trace.server_vad_eos_ms = Some(2_524);
        turn.trace.end_of_speech_ms = Some(2_839);
        turn.trace.first_audio_ms = Some(2_839);
        turn.mark_local_vad_eos_ms(1_519);

        let card = evaluate_health_window(&[turn.finish("ok")], &[], None, 24.0);
        let he = &card.by_input_language["he"];
        assert_eq!(he.ttfa_p50_ms, Some(315));
        assert_eq!(card.ttfa_p50_ms, Some(315));
        assert_eq!(he.end_of_speech_p50_ms, Some(2_524));
        assert_eq!(he.eos_drag_p50_ms, Some(1_005));
    }

    #[test]
    fn ttfa_falls_back_to_legacy_eos_or_turn_start_for_late_or_missing_endpoints() {
        for (server, legacy, expected_ttfa) in [
            (None, Some(800), 200),
            (Some(1_100), Some(800), 200),
            (None, Some(1_100), 1_000),
            (None, None, 1_000),
            (Some(1_000), Some(800), 0),
        ] {
            let mut turn = classed_turn(1, TranscriptClass::He);
            turn.trace.server_vad_eos_ms = server;
            turn.trace.end_of_speech_ms = legacy;
            turn.trace.first_audio_ms = Some(1_000);

            let card = evaluate_health_window(&[turn.finish("ok")], &[], None, 24.0);
            let he = &card.by_input_language["he"];
            assert_eq!(he.ttfa_p50_ms, Some(expected_ttfa), "{server:?} {legacy:?}");
            assert_eq!(he.end_of_speech_p50_ms, server.or(legacy));
        }
    }

    #[test]
    fn suppressed_tool_syntax_is_visible_even_on_a_successful_turn() {
        let mut t = ActiveTurnTimer::start(12, 1);
        t.trace.tool_speech_blocked = true;
        let card = evaluate_health_window(&[t.finish("ok")], &[], None, 1.0);
        assert_eq!(card.tool_speech_blocked_count, 1);
        assert!(
            card.warnings
                .iter()
                .any(|v| v.code == "tool_speech_blocked")
        );
    }

    #[test]
    fn repeated_replies_are_distinct_from_stuttering_within_a_turn() {
        let mut t = ActiveTurnTimer::start(1, 1);
        t.trace.trigger = Some("followup".into());
        assert!(!unprompted_repeat("A bell", "A bell", &t.trace));
        t.mark_first_audio();
        for (previous, current) in [
            ("A bell", "A BELL!"), ("הנה ציפור", "הנה ציפור!"), ("Вот птица", "Вот птица."),
        ] {
            assert!(unprompted_repeat(previous, current, &t.trace));
        }
        assert!(!unprompted_repeat("A bell", "A bell rang", &t.trace));
        assert!(!unprompted_repeat("A bell", "Bell a", &t.trace));
        t.trace.saw_input_transcript = true;
        assert!(!unprompted_repeat("A bell", "A bell", &t.trace));
        t.trace.saw_input_transcript = false;
        t.trace.repeated_unprompted_reply = unprompted_repeat("A bell", "A bell!", &t.trace);
        let card = evaluate_health_window(&[t.finish("ok")], &[], None, 1.0);
        assert_eq!(card.duplicate_tts_count, 0);
        assert_eq!(card.repeated_unprompted_reply_count, 1);
        assert!(card.hard_violations.iter().any(|v| v.code == "repeated_unprompted_reply"));
        assert!(!serde_json::to_string(&card).unwrap().contains("bell"));
    }

    #[test]
    fn morning_double_response_patterns_trip_scorecard_metrics_per_language() {
        let mut traces = Vec::new();

        // HE `canvas.show`: pre-tool lead-in AND audible post-tool chatter in one turn.
        let mut he_pre_post = classed_turn(1, TranscriptClass::He);
        he_pre_post.trace.end_of_speech_ms = Some(300);
        he_pre_post.trace.first_audio_ms = Some(600);
        he_pre_post.trace.audio_chunks_pre_tool = 3;
        he_pre_post.trace.audio_chunks_post_tool = 4;
        he_pre_post.trace.tools.push(launch_entry("canvas.show", "shown", true));
        traces.push(he_pre_post.finish("ok"));

        // EN `sounds.play` ambiguous miss then a played candidate, spoken before and after.
        let mut en_pre_post = classed_turn(2, TranscriptClass::En);
        en_pre_post.trace.first_audio_ms = Some(500);
        en_pre_post.trace.audio_chunks_pre_tool = 2;
        en_pre_post.trace.audio_chunks_post_tool = 5;
        en_pre_post.trace.tools.push(launch_entry("sounds.play", "ambiguous-miss", true));
        en_pre_post.trace.tools.push(launch_entry("sounds.play", "playing", true));
        traces.push(en_pre_post.finish("ok"));

        // RU: two applied `sounds.play` launches 800 ms apart inside one turn.
        let mut ru_double = classed_turn(3, TranscriptClass::Ru);
        ru_double.trace.audio_chunks_post_tool = 2;
        ru_double.trace.tools.push(launch_entry("sounds.play", "playing", true));
        ru_double.trace.tools.push(launch_entry("sounds.play", "playing", true));
        traces.push(ru_double.finish("ok"));

        // Audible unprompted `empty -> he` second turn 441 ms after TurnComplete.
        let mut stray = classed_turn(4, TranscriptClass::Empty);
        stray.trace.first_audio_ms = Some(441);
        stray.trace.audio_chunks_pre_tool = 3;
        traces.push(stray.finish("ok"));

        // The same stray turn after the fix: fenced chunks are counted apart and never audible.
        let mut fenced = classed_turn(5, TranscriptClass::Empty);
        fenced.trace.output_transcript_class = None;
        fenced.trace.suppressed_audio_chunks = 6;
        fenced.trace.duplicate_leadin_suppressed = true;
        traces.push(fenced.finish("ok"));

        // Out-of-household local VAD self-barge-ins at fa+474..575 ms, plus a genuine 3 s barge-in.
        for (id, barge_ms) in [(6u64, 1_474u64), (7, 1_520), (8, 1_575)] {
            let mut self_barge = classed_turn(id, TranscriptClass::OutOfHousehold);
            self_barge.trace.first_audio_ms = Some(1_000);
            self_barge.trace.barge_in_ms = Some(barge_ms);
            self_barge.trace.barge_in_source = BargeInSource::LocalVad;
            traces.push(self_barge.finish("interrupted"));
        }
        let mut genuine_barge = classed_turn(9, TranscriptClass::En);
        genuine_barge.trace.first_audio_ms = Some(1_000);
        genuine_barge.trace.barge_in_ms = Some(4_000);
        genuine_barge.trace.barge_in_source = BargeInSource::LocalVad;
        traces.push(genuine_barge.finish("interrupted"));

        // Negative controls: a data query may speak before and after its tool; a failed launch
        // retried once is not a duplicate launch.
        let mut weather = classed_turn(10, TranscriptClass::En);
        weather.trace.audio_chunks_pre_tool = 2;
        weather.trace.audio_chunks_post_tool = 3;
        weather.trace.tools.push(launch_entry("weather.get", "ok", true));
        traces.push(weather.finish("ok"));
        let mut retry = classed_turn(11, TranscriptClass::He);
        retry.trace.tools.push(launch_entry("canvas.show", "error", false));
        retry.trace.tools.push(launch_entry("canvas.show", "shown", true));
        traces.push(retry.finish("ok"));

        let scorecard = evaluate_health_window(&traces, &[], None, 24.0);
        assert_eq!(scorecard.pre_post_duplicate_audio_turns, 2);
        assert_eq!(scorecard.duplicate_same_turn_tool_count, 1);
        assert_eq!(scorecard.audible_empty_said_reply_count, 1);
        assert_eq!(scorecard.empty_said_reply_count, 1, "fenced stray turn must not count");
        assert_eq!(scorecard.sub2s_local_vad_barge_in_count, 3);

        let he = &scorecard.by_input_language["he"];
        assert_eq!((he.turns, he.pre_post_duplicate_audio_turns), (2, 1));
        assert_eq!(he.ttfa_p50_ms, Some(300));
        assert_eq!(scorecard.by_input_language["en"].pre_post_duplicate_audio_turns, 1);
        assert_eq!(scorecard.by_input_language["ru"].duplicate_same_turn_tool_count, 1);
        assert_eq!(scorecard.by_input_language["empty"].audible_empty_said_reply_count, 1);
        assert_eq!(scorecard.by_input_language["empty"].turns, 2);
        assert_eq!(
            scorecard.by_input_language["out_of_household"].sub2s_local_vad_barge_in_count,
            3
        );

        let hard: HashSet<&str> = scorecard.hard_violations.iter().map(|v| v.code.as_str()).collect();
        for code in ["pre_post_duplicate_audio", "duplicate_same_turn_tool", "empty_said_reply"] {
            assert!(hard.contains(code), "missing {code}: {hard:?}");
        }
        assert!(
            scorecard
                .warnings
                .iter()
                .any(|w| w.code == "sub2s_local_vad_barge_in_high" && w.count == 3)
        );
        let fixtures = tempdir().unwrap();
        let metrics: BTreeMap<String, String> =
            export_failure_fixtures(&scorecard, &traces, fixtures.path())
                .unwrap()
                .into_iter()
                .map(|path| {
                    let parsed: Value =
                        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
                    (
                        parsed["anomaly_code"].as_str().unwrap().to_string(),
                        parsed["expected_invariant"]["metric"].as_str().unwrap().to_string(),
                    )
                })
                .collect();
        assert_eq!(metrics["pre_post_duplicate_audio"], "pre_post_duplicate_audio_turns");
        assert_eq!(metrics["duplicate_same_turn_tool"], "duplicate_same_turn_tool_count");

        // Older scorecards and traces without the new fields keep deserializing.
        let mut legacy_card = serde_json::to_value(&scorecard).unwrap();
        let card = legacy_card.as_object_mut().unwrap();
        for key in [
            "pre_post_duplicate_audio_turns",
            "audible_empty_said_reply_count",
            "duplicate_same_turn_tool_count",
            "sub2s_local_vad_barge_in_count",
            "by_input_language",
        ] {
            assert!(card.remove(key).is_some(), "{key}");
        }
        let parsed: HealthScorecard = serde_json::from_value(legacy_card).unwrap();
        assert_eq!(parsed.pre_post_duplicate_audio_turns, 0);
        assert!(parsed.by_input_language.is_empty());
        let mut legacy_trace = serde_json::to_value(&traces[4]).unwrap();
        assert!(legacy_trace.as_object_mut().unwrap().remove("suppressed_audio_chunks").is_some());
        let parsed: TurnTrace = serde_json::from_value(legacy_trace).unwrap();
        assert_eq!(parsed.suppressed_audio_chunks, 0);
    }

    #[test]
    fn total_wakes_counts_unique_wake_sessions_not_followup_turns() {
        let session_turn = |id: u64, session: u64, trigger: &str, mode: &str, status: &str| {
            let mut timer = ActiveTurnTimer::start(id, id);
            timer.trace.session_id = Some(session);
            timer.trace.trigger = Some(trigger.into());
            timer.trace.wake_mode = Some(mode.into());
            if status == "ok" {
                timer.trace.wake_feedback = Some(WakeFeedbackKind::Confirmed);
            }
            timer.finish(status)
        };
        let mut traces = vec![
            session_turn(1, 7, "live", "wake", "ok"),
            session_turn(2, 7, "followup", "wake", "ok"),
            session_turn(3, 7, "barge_in", "wake", "ok"),
            session_turn(4, 7, "followup", "wake", "ok"),
            // The session's trailing quiet follow-up window is not a non-productive wake.
            session_turn(5, 7, "followup", "wake", "idle_timeout"),
            session_turn(6, 9, "live", "wake", "ok"),
            session_turn(7, 9, "followup", "wake", "ok"),
            session_turn(8, 11, "live", "stream", "ok"),
        ];
        let scorecard = evaluate_health_window(&traces, &[], None, 24.0);
        assert_eq!(scorecard.total_wakes, 2, "follow-up turns must not inflate wakes");
        assert_eq!(scorecard.non_productive_wakes, 0);

        // A wake that never produced a confirmed turn stays non-productive; legacy `wake`
        // triggers without a session id still count once each.
        traces.push(session_turn(9, 13, "live", "wake", "idle_timeout"));
        let mut legacy = ActiveTurnTimer::start(10, 10);
        legacy.trace.trigger = Some("wake".into());
        traces.push(legacy.finish("ok"));
        let scorecard = evaluate_health_window(&traces, &[], None, 24.0);
        assert_eq!(scorecard.total_wakes, 4);
        assert_eq!(scorecard.non_productive_wakes, 1);
    }

    #[test]
    fn query_pre_post_speech_eos_percentiles_wake_cpu_and_aec_erle_rollup_cleanly() {
        let mut traces = Vec::new();

        // Hebrew `clock.now` with pre-tool filler AND post-tool answer (tid 74 signature).
        let mut he_clock = classed_turn(74, TranscriptClass::He);
        he_clock.trace.end_of_speech_ms = Some(5_440);
        he_clock.mark_local_vad_eos_ms(5_000);
        he_clock.trace.first_audio_ms = Some(6_300);
        he_clock.trace.audio_chunks_pre_tool = 12;
        he_clock.trace.audio_chunks_post_tool = 7;
        he_clock.trace.aec_erle_db = Some(14.0);
        he_clock.trace.spatial = Some(crate::trace::SpatialTurnSnapshot {
            tdoa_samples: 0.0,
            coherence: 0.8,
            mvdr_suppression_db: 4.0,
            cdr_avg_gain: 0.9,
            noise_frozen: false,
            noise_hops: 10,
            rollbacks: 0,
            health: "ok".into(),
            aec_active: true,
            peak_mvdr_suppression_db: 4.0,
            peak_coherence: 0.8,
            tdoa_at_peak_coherence: 0.0,
            min_cdr_gain: 0.9,
            aec_active_any: true,
            failover_any: false,
            rollbacks_delta: 0,
            acoustics: None,
        });
        he_clock.trace.tools.push(launch_entry("clock.now", "ok", true));
        traces.push(he_clock.finish("ok"));

        // Hebrew `sounds.search` with pre-tool filler AND post-tool answer (tid 60 signature).
        let mut he_search = classed_turn(60, TranscriptClass::He);
        he_search.trace.end_of_speech_ms = Some(8_650);
        he_search.mark_local_vad_eos_ms(8_000);
        he_search.trace.first_audio_ms = Some(9_500);
        he_search.trace.audio_chunks_pre_tool = 5;
        he_search.trace.audio_chunks_post_tool = 6;
        he_search.trace.aec_erle_db = Some(18.0);
        he_search.trace.tools.push(launch_entry("sounds.search", "ok", true));
        traces.push(he_search.finish("ok"));

        // Clean English `clock.now` with zero pre-tool speech (post-tool answer only).
        let mut en_clock = classed_turn(75, TranscriptClass::En);
        en_clock.trace.end_of_speech_ms = Some(3_570);
        en_clock.trace.first_audio_ms = Some(4_200);
        en_clock.trace.audio_chunks_pre_tool = 0;
        en_clock.trace.audio_chunks_post_tool = 5;
        en_clock.trace.aec_erle_db = Some(16.0);
        en_clock.trace.tools.push(launch_entry("clock.now", "ok", true));
        traces.push(en_clock.finish("ok"));

        // Wake events with `eval_total_cpu_pct` sharing the same `git_sha` as `classed_turn`.
        let mut w1 = WakeTelemetryEvent::new("wake_rollup");
        w1.git_sha = Some("e1a9e74".into());
        w1.eval_duty_pct = Some(10.0);
        w1.eval_total_cpu_pct = Some(14.5);
        let mut w2 = WakeTelemetryEvent::new("wake_rollup");
        w2.git_sha = Some("e1a9e74".into());
        w2.eval_duty_pct = Some(12.0);
        w2.eval_total_cpu_pct = Some(22.0);
        let wakes = vec![w1, w2];

        let card = evaluate_health_window(&traces, &wakes, None, 24.0);
        assert_eq!(card.pre_post_duplicate_audio_turns, 0);
        assert_eq!(card.query_pre_post_speech_turns, 2);
        assert_eq!(card.wake_total_cpu_p95_pct, Some(22.0));
        assert_eq!(card.aec_erle_sample_count, 3);
        assert_eq!(card.aec_active_turns, 1);
        assert_eq!(card.aec_active_missing_erle_turns, 0);
        assert_eq!(card.aec_erle_p50_db, Some(16.0));

        let he = &card.by_input_language["he"];
        assert_eq!(he.query_pre_post_speech_turns, 2);
        assert_eq!(he.end_of_speech_p50_ms, Some(5_440));
        assert_eq!(he.end_of_speech_p95_ms, Some(8_650));
        assert_eq!(he.eos_drag_p50_ms, Some(440));
        assert_eq!(he.eos_drag_p95_ms, Some(650));
        assert_eq!(he.eos_drag_sample_count, 2);

        let en = &card.by_input_language["en"];
        assert_eq!(en.query_pre_post_speech_turns, 0);
        assert_eq!(en.end_of_speech_p50_ms, Some(3_570));
        assert_eq!(en.end_of_speech_p95_ms, Some(3_570));
        assert_eq!(en.eos_drag_p95_ms, None);
        assert_eq!(en.eos_drag_sample_count, 0);

        assert!(
            card.warnings
                .iter()
                .any(|w| w.code == "query_pre_post_speech" && w.count == 2),
            "expected query_pre_post_speech warning: {:?}",
            card.warnings
        );
        assert!(
            card.hard_violations.is_empty(),
            "query pre+post speech should warn, not hard-fail: {:?}",
            card.hard_violations
        );

        // Per-SHA rollup mirrors overall metrics identically.
        let sha_rollup = card.by_git_sha.values().next().expect("sha rollup");
        assert_eq!(sha_rollup.query_pre_post_speech_turns, 2);
        assert_eq!(sha_rollup.wake_total_cpu_p95_pct, Some(22.0));
        assert_eq!(sha_rollup.aec_erle_sample_count, 3);
        assert_eq!(sha_rollup.aec_active_turns, 1);
        assert_eq!(sha_rollup.aec_active_missing_erle_turns, 0);
        assert_eq!(sha_rollup.aec_erle_p50_db, Some(16.0));

        // Active AEC turn missing ERLE must be counted even when an inactive turn has ERLE.
        let mut active_missing = classed_turn(76, TranscriptClass::En);
        active_missing.trace.aec_erle_db = None;
        active_missing.trace.spatial = Some(crate::trace::SpatialTurnSnapshot {
            tdoa_samples: 0.0,
            coherence: 0.8,
            mvdr_suppression_db: 4.0,
            cdr_avg_gain: 0.9,
            noise_frozen: false,
            noise_hops: 10,
            rollbacks: 0,
            health: "ok".into(),
            aec_active: false,
            peak_mvdr_suppression_db: 4.0,
            peak_coherence: 0.8,
            tdoa_at_peak_coherence: 0.0,
            min_cdr_gain: 0.9,
            aec_active_any: true,
            failover_any: false,
            rollbacks_delta: 0,
            acoustics: None,
        });
        let mut traces_with_missing = traces.clone();
        traces_with_missing.push(active_missing.finish("ok"));
        let card_missing = evaluate_health_window(&traces_with_missing, &wakes, None, 24.0);
        assert_eq!(card_missing.aec_active_turns, 2);
        assert_eq!(card_missing.aec_active_missing_erle_turns, 1);

        // Backward-compatibility with older serialized HealthScorecard JSON lacking new fields.
        let mut legacy = serde_json::to_value(&card).unwrap();
        let obj = legacy.as_object_mut().unwrap();
        for key in [
            "query_pre_post_speech_turns",
            "wake_total_cpu_p95_pct",
            "aec_erle_p50_db",
            "aec_erle_sample_count",
            "aec_active_turns",
            "aec_active_missing_erle_turns",
        ] {
            assert!(obj.remove(key).is_some(), "missing {key}");
        }
        let parsed: HealthScorecard = serde_json::from_value(legacy).unwrap();
        assert_eq!(parsed.query_pre_post_speech_turns, 0);
        assert_eq!(parsed.wake_total_cpu_p95_pct, None);
        assert_eq!(parsed.aec_erle_p50_db, None);
        assert_eq!(parsed.aec_erle_sample_count, 0);
        assert_eq!(parsed.aec_active_turns, 0);
        assert_eq!(parsed.aec_active_missing_erle_turns, 0);
    }

    #[test]
    fn duplicate_tts_phrase_ignores_natural_short_clause_echoes_while_catching_true_duplicates() {
        for natural in [
            "Got it! I got it set for 5 minutes.",
            "Good night! Have a good night.",
            "I couldn't find any train departure in your calendar. Your calendar isn't linked either, so I can't check it for you.",
            "The train leaves from platform two. Platform two is downstairs.",
        ] {
            assert!(
                !detect_duplicate_tts_phrase(natural),
                "must not false-positive on natural reply: {natural:?}"
            );
        }
        for duplicate in [
            "הנה ברווז! הנה ברווז!",
            "הנה כלב! כלב הנה כלב!",
            "Your calendar your calendar isn't linked.",
            "Turning on the kitchen light! Turning on the kitchen light now.",
            "Set a five minute timer. I set a five minute timer for you.",
        ] {
            assert!(
                detect_duplicate_tts_phrase(duplicate),
                "must still detect duplicated clause: {duplicate:?}"
            );
        }
    }

    #[test]
    fn agent_turn_and_missing_model_excluded_from_ttfa_and_local_vad_eos_preferred() {
        // 1. agent_turn and missing voice_model_id are excluded from TTFA/EOS rollups.
        let mut agent_turn = ActiveTurnTimer::start(1, 1);
        agent_turn.trace.git_sha = Some("abc1234".into());
        agent_turn.trace.trigger = Some("agent_turn".into());
        agent_turn.trace.voice_model_id = Some("models/gemini-4-live".into());
        agent_turn.trace.end_of_speech_ms = Some(10);
        agent_turn.trace.first_audio_ms = Some(20);
        agent_turn.trace.input_transcript_class = Some(TranscriptClass::En);

        let mut no_model = ActiveTurnTimer::start(2, 2);
        no_model.trace.git_sha = Some("abc1234".into());
        no_model.trace.trigger = Some("live".into());
        no_model.trace.voice_model_id = None;
        no_model.trace.end_of_speech_ms = Some(10);
        no_model.trace.first_audio_ms = Some(20);
        no_model.trace.input_transcript_class = Some(TranscriptClass::En);

        // 2. Self-stamped end_of_speech_ms == first_audio_ms without VAD EOS must NOT emit 0 ms TTFA.
        let mut self_stamped = classed_turn(3, TranscriptClass::En);
        self_stamped.trace.server_vad_eos_ms = None;
        self_stamped.trace.local_vad_eos_ms = None;
        self_stamped.trace.end_of_speech_ms = Some(900);
        self_stamped.trace.first_audio_ms = Some(900);

        // 3. Valid live turn with local_vad_eos_ms preferred over later end_of_speech_ms.
        let mut local_eos = classed_turn(4, TranscriptClass::En);
        local_eos.trace.server_vad_eos_ms = None;
        local_eos.trace.local_vad_eos_ms = Some(500);
        local_eos.trace.end_of_speech_ms = Some(950);
        local_eos.trace.first_audio_ms = Some(950);

        let card = evaluate_health_window(
            &[
                agent_turn.finish("ok"),
                no_model.finish("ok"),
                self_stamped.finish("ok"),
                local_eos.finish("ok"),
            ],
            &[],
            None,
            24.0,
        );
        assert_eq!(card.ttfa_p50_ms, Some(450));
        assert_eq!(card.ttfa_p95_ms, Some(450));
        assert_eq!(card.by_input_language["en"].ttfa_p50_ms, Some(450));
    }

    #[test]
    fn wake_duty_and_cpu_p95_strictly_filter_wake_rollup_events() {
        let mut rollup = WakeTelemetryEvent::new("wake_rollup");
        rollup.eval_duty_pct = Some(10.0);
        rollup.eval_total_cpu_pct = Some(14.0);

        let mut detected = WakeTelemetryEvent::new("wake_detected");
        detected.eval_duty_pct = Some(95.0);
        detected.eval_total_cpu_pct = Some(99.0);

        let mut feedback = WakeTelemetryEvent::new("wake_feedback");
        feedback.eval_duty_pct = Some(88.0);
        feedback.eval_total_cpu_pct = Some(92.0);

        let card = evaluate_health_window(&[], &[rollup, detected, feedback], None, 24.0);
        assert_eq!(card.wake_eval_duty_p95_pct, Some(10.0));
        assert_eq!(card.wake_total_cpu_p95_pct, Some(14.0));
        assert!(card.hard_violations.is_empty());
    }

    #[test]
    fn export_failure_fixtures_keys_by_turn_id_and_started_at() {
        let base_ts = Utc::now();
        // Boot 1: healthy turn_id == 1.
        let mut healthy = classed_turn(1, TranscriptClass::En);
        healthy.trace.started_at = base_ts - chrono::Duration::minutes(10);
        healthy.trace.self_echo_ratio = Some(0.05);

        // Boot 2: failing turn_id == 1 with self_echo.
        let mut failing = classed_turn(1, TranscriptClass::He);
        failing.trace.started_at = base_ts;
        failing.trace.self_echo_ratio = Some(0.95);

        let traces = vec![healthy.finish("ok"), failing.finish("ok")];
        let card = evaluate_health_window(&traces, &[], None, 1.0);
        let dir = tempdir().unwrap();
        let exported = export_failure_fixtures(&card, &traces, dir.path()).unwrap();
        assert_eq!(exported.len(), 1);
        let parsed: Value =
            serde_json::from_str(&std::fs::read_to_string(&exported[0]).unwrap()).unwrap();
        let fixture_traces = parsed["traces"].as_array().unwrap();
        assert_eq!(
            fixture_traces.len(),
            1,
            "must export ONLY the failing (turn_id, started_at) trace, not healthy boot-1 turn_id=1: {fixture_traces:?}"
        );
        let ratio = fixture_traces[0]["self_echo_ratio"].as_f64().unwrap();
        assert!(
            (ratio - 0.95).abs() < 1e-5,
            "expected failing trace self_echo_ratio ~= 0.95, got {ratio}"
        );
    }

    #[tokio::test]
    async fn agent_turn_tool_tags_trace_with_agent_turn_trigger() {
        let dir = tempdir().unwrap();
        let rt = crate::tools::QuackRuntime::new(crate::tools::QuackRuntimeConfig::new(dir.path()))
            .unwrap();
        let res = rt
            .invoke(
                crate::policy::CallerPrincipal::MaintainerCli,
                "agent.turn",
                json!({ "text": "hello there" }),
            )
            .await;
        assert!(res.ok, "agent.turn failed: {:?}", res.output);
        assert_eq!(res.output["trace"]["trigger"], json!("agent_turn"));
    }

    #[test]
    fn health_measures_both_local_and_server_endpoints_and_surfaces_sound_pack_barge_ins() {
        // Reproduce a turn whose server EOS is dragged late (making server TTFA look fast at
        // 1,620 ms) while local-VAD EOS -> first_audio exceeds the 2,200 ms budget (2,650 ms).
        let mut t1 = classed_turn(1, TranscriptClass::He);
        t1.trace.voice_model_id = Some("grok-voice-latest".into());
        t1.trace.saw_input_transcript = true;
        t1.trace.local_vad_eos_ms = Some(8_577);
        t1.trace.server_vad_eos_ms = Some(9_607);
        t1.trace.eos_drag_ms = Some(1_030);
        t1.trace.first_audio_ms = Some(11_227);
        t1.trace.sound_pack_barge_in = true;

        // Negative control: fast turn with no Sound Pack barge-in.
        let mut t2 = classed_turn(2, TranscriptClass::En);
        t2.trace.voice_model_id = Some("grok-voice-latest".into());
        t2.trace.saw_input_transcript = true;
        t2.trace.local_vad_eos_ms = Some(2_000);
        t2.trace.server_vad_eos_ms = Some(2_200);
        t2.trace.eos_drag_ms = Some(200);
        t2.trace.first_audio_ms = Some(3_100);

        let card = evaluate_health_window(&[t1.finish("ok"), t2.finish("ok")], &[], None, 1.0);
        // Server-preferred TTFA p95 (1,620 ms) stays under 2,500 ms, yet local TTFA p95 (2,650 ms)
        // catches the hidden slow reply!
        assert_eq!(card.ttfa_p95_ms, Some(1_620));
        assert_eq!(card.local_ttfa_p95_ms, Some(2_650));
        assert_eq!(card.slow_reply_count, 1);
        assert_eq!(card.by_input_language["he"].slow_reply_count, 1);
        assert_eq!(card.by_input_language["en"].slow_reply_count, 0);
        assert!(
            card.warnings.iter().any(|w| w.code == "local_ttfa_p95_slow"),
            "expected local_ttfa_p95_slow warning: {:?}",
            card.warnings
        );
        // Sound Pack local-VAD barge-in is counted independently of `first_audio_ms` / `barge_in_ms`.
        assert_eq!(card.sound_pack_local_vad_barge_in_count, 1);
        assert_eq!(card.by_input_language["he"].sound_pack_local_vad_barge_in_count, 1);
        assert_eq!(card.by_input_language["en"].sound_pack_local_vad_barge_in_count, 0);
    }

    #[test]
    fn sound_intro_rejections_pre_play_leaks_and_stale_asr_drops_graduate_from_warn_to_hard_fail() {
        // Single transient event stays a warning.
        let mut single = classed_turn(1, TranscriptClass::He);
        single.trace.sound_intro_rejected = true;
        single.trace.sound_intro_reject_reason = Some("stage_direction".into());
        single.trace.pre_play_speech_suppressed = true;
        single.trace.stale_input_transcript_dropped = 2;
        let warn_card = evaluate_health_window(&[single.finish("ok")], &[], None, 1.0);
        assert_eq!(warn_card.status, "warn");
        assert!(warn_card.hard_violations.is_empty());
        assert_eq!(warn_card.sound_intro_rejected_count, 1);
        assert_eq!(warn_card.pre_play_speech_suppressed_count, 1);
        assert_eq!(warn_card.stale_input_transcript_dropped_count, 2);

        // Busy 24h window with low rate (<25%) stays a warning rather than false-paging.
        let mut busy_turns = Vec::new();
        for i in 0..20u64 {
            let mut b = classed_turn(100 + i, TranscriptClass::En);
            b.trace.tools.push(crate::trace::ToolTraceEntry {
                tool: "sounds".into(),
                principal: "family_voice".into(),
                action_summary: None,
                status: Some("playing".into()),
                error_code: None,
                started_ms: 100,
                duration_ms: 40,
                ok: true,
            });
            if i < 2 {
                b.trace.sound_intro_rejected = true;
                b.trace.sound_intro_reject_reason = Some("deadline_expired".into());
                b.trace.pre_play_speech_suppressed = true;
            }
            if i < 3 {
                b.trace.stale_input_transcript_dropped = 1;
            }
            busy_turns.push(b.finish("ok"));
        }
        let busy_card = evaluate_health_window(&busy_turns, &[], None, 1.0);
        assert_eq!(busy_card.status, "warn");
        assert!(busy_card.hard_violations.is_empty());

        // Sustained field failures (>=25% ratio and count floor) fail hard.
        let mut t1 = classed_turn(10, TranscriptClass::He);
        t1.trace.sound_intro_rejected = true;
        t1.trace.sound_intro_reject_reason = Some("multi_sentence".into());
        t1.trace.pre_play_speech_suppressed = true;
        t1.trace.stale_input_transcript_dropped = 2;

        let mut t2 = classed_turn(11, TranscriptClass::Ru);
        t2.trace.sound_intro_rejected = true;
        t2.trace.sound_intro_reject_reason = Some("stage_direction".into());
        t2.trace.pre_play_speech_suppressed = true;
        t2.trace.stale_input_transcript_dropped = 1;

        let fail_card = evaluate_health_window(&[t1.finish("ok"), t2.finish("ok")], &[], None, 1.0);
        assert_eq!(fail_card.status, "fail");
        let hard_codes: Vec<&str> = fail_card
            .hard_violations
            .iter()
            .map(|v| v.code.as_str())
            .collect();
        assert!(hard_codes.contains(&"sound_intro_rejected_repeated"), "{hard_codes:?}");
        assert!(hard_codes.contains(&"pre_play_speech_suppressed_repeated"), "{hard_codes:?}");
        assert!(hard_codes.contains(&"stale_input_transcript_dropped_high"), "{hard_codes:?}");
    }
}
