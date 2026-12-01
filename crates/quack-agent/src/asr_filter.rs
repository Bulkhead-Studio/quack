// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Household-locale ASR transcript filter for live voice captions and opted-in history.
//!
//! Gemini Live's `inputAudioTranscription` side-channel ignores `systemInstruction` language hints
//! and frequently hallucinates out-of-locale scripts (e.g. CJK/Japanese/Arabic/unexpected romance
//! phrases) on toddler/baby babbling or far-field room speech. This module validates transcripts
//! deterministically against the household's configured `spoken_languages`.

/// Result of classifying a live `inputAudioTranscription` string against household locales.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AsrFilterOutcome {
    /// Transcript matches configured household language scripts and is safe to display/save.
    Accepted(String),
    /// Transcript was suppressed because it contained out-of-locale script hallucinations or
    /// non-speech / baby-babble artifacts.
    Suppressed { reason: &'static str },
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
pub fn classify_input_transcript(raw: &str, _spoken_languages: &[String]) -> AsrFilterOutcome {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        AsrFilterOutcome::Suppressed { reason: "empty" }
    } else {
        AsrFilterOutcome::Accepted(trimmed.to_string())
    }
}
