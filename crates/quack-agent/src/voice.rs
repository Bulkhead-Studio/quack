// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Voice transport abstraction (`VoiceSession`), pure-Rust `tokio-tungstenite` Gemini Live
//! session, and silent file-backed live spike runner.
//!
//! **100% SILENT BY DESIGN:** This module NEVER opens ALSA/PulseAudio or plays audio on any
//! physical speaker. All PCM16 audio is read from / written to WAV files on disk and inspected
//! programmatically (sample count, duration, RMS energy).

pub mod activity;
pub(crate) mod countdown;
pub(crate) mod lookup;
pub mod prefetch;
pub mod room;
pub mod spoken;
mod timer_effects;
pub mod tool_speech;
pub use timer_effects::TimerEffects;

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, ready};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio_tungstenite::{
    MaybeTlsStream, client_async,
    tungstenite::{Error as WebSocketError, Message, client::IntoClientRequest},
};

use crate::policy::CallerPrincipal;
use crate::sounds_pipeline::encode_pcm16_wav;
use crate::state::MockHomeAdapter;
use crate::tools::{QuackRuntime, QuackRuntimeConfig};
pub use crate::voice_facade::ToolDefinition;

/// Default Gemini Live native-audio model (`v1beta` `BidiGenerateContent`).
pub const DEFAULT_GEMINI_LIVE_MODEL: &str = "models/gemini-4-live";

/// Default fallback prebuilt voice name for Gemini Live sessions.
///
/// Chosen via 0 dB EN/HE/RU bake-off evaluation across candidate Gemini Live voices and
/// models (`2026-12-03` extended + multi-turn eval) for top tool reliability, natural adult cadence,
/// and zero non-speech hallucinations.
pub const DEFAULT_GEMINI_LIVE_VOICE: &str = "Kore";

/// Supported prebuilt voice names for Gemini Live native-audio sessions.
pub const GEMINI_LIVE_VOICES: &[&str] = &[
    "Puck", "Charon", "Kore", "Fenrir", "Aoede", "Leda", "Orus", "Zephyr",
];

/// Supported prebuilt voice names for OpenAI Realtime voice sessions.
pub const OPENAI_REALTIME_VOICES: &[&str] = &[
    "cedar", "onyx", "ash", "echo", "shimmer", "coral", "sage", "ballad", "verse", "alloy",
    "marin",
];

/// 16 kHz mono PCM16 bytes per millisecond of audio.
pub const PCM16_16K_BYTES_PER_MS: usize = 32;

/// Default uplink batch: two 20 ms capture frames per WebSocket message (halves per-message
/// base64/JSON framing overhead) while adding at most ~20 ms before Gemini hears the audio.
pub const DEFAULT_UPLINK_BATCH_MS: u32 = 40;

/// Accumulates small 16 kHz PCM16 capture frames (typically 20 ms) into larger uplink frames
/// (40–60 ms) before they are sent to the realtime session.
#[derive(Debug, Clone)]
pub struct PcmUplinkBatcher {
    buf: Vec<u8>,
    target_bytes: usize,
}

impl PcmUplinkBatcher {
    /// `batch_ms` is clamped to 10..=200 ms (0 disables batching: every push is forwarded).
    pub fn new(batch_ms: u32) -> Self {
        let ms = if batch_ms == 0 { 0 } else { batch_ms.clamp(10, 200) };
        let target_bytes = ms as usize * PCM16_16K_BYTES_PER_MS;
        Self {
            buf: Vec::with_capacity(target_bytes.max(2) * 2),
            target_bytes,
        }
    }

    /// Append PCM bytes; returns a whole number of samples once at least one batch is buffered.
    pub fn push(&mut self, pcm: &[u8]) -> Option<Vec<u8>> {
        self.buf.extend_from_slice(pcm);
        if self.buf.len() < self.target_bytes.max(2) {
            return None;
        }
        self.take_whole_samples()
    }

    /// Return everything buffered (whole samples), e.g. before `commit_audio` / end of turn.
    pub fn flush(&mut self) -> Option<Vec<u8>> {
        self.take_whole_samples()
    }

    /// Milliseconds of audio currently waiting in the batcher.
    pub fn pending_ms(&self) -> u32 {
        (self.buf.len() / PCM16_16K_BYTES_PER_MS) as u32
    }

    /// Number of PCM bytes currently buffered in the batcher.
    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    /// Configured batch threshold in bytes (`0` when batching is disabled).
    pub fn target_bytes(&self) -> usize {
        self.target_bytes
    }

    /// Drop anything buffered (e.g. on barge-in / cancel).
    pub fn clear(&mut self) {
        self.buf.clear();
    }

    fn take_whole_samples(&mut self) -> Option<Vec<u8>> {
        let whole = self.buf.len() & !1;
        if whole == 0 {
            return None;
        }
        let rest = self.buf.split_off(whole);
        Some(std::mem::replace(&mut self.buf, rest))
    }
}

impl Default for PcmUplinkBatcher {
    fn default() -> Self {
        Self::new(DEFAULT_UPLINK_BATCH_MS)
    }
}

/// Tuned Gemini Live server-side VAD (`realtimeInputConfig.automaticActivityDetection`)
/// for echo-resistant smart-display turn-taking and intentional barge-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceVadConfig {
    /// Start-of-speech sensitivity (`START_SENSITIVITY_LOW` resists residual echo & room clatter).
    pub start_of_speech_sensitivity: &'static str,
    /// End-of-speech sensitivity (`END_SENSITIVITY_LOW` avoids clipping natural mid-sentence pauses).
    pub end_of_speech_sensitivity: &'static str,
    /// Leading audio kept before detected speech start (preserves hard initial consonants).
    pub prefix_padding_ms: u32,
    /// Trailing silence required for the server to end the turn.
    pub silence_duration_ms: u32,
    /// Server-side barge-in handling (`START_OF_ACTIVITY_INTERRUPTS`).
    pub activity_handling: &'static str,
}

impl VoiceVadConfig {
    /// Far-field household smart-display default paired with WebRTC AEC3 + AGC2 + local
    /// `ListeningAudioGate`: `START_SENSITIVITY_HIGH` + `300 ms` prefix catches quiet/far-field
    /// opening words and intentional barge-in, while `END_SENSITIVITY_HIGH` + `500 ms` silence
    /// closes turns promptly (~0.8–1.1 s) even in noisy kitchens.
    pub const fn balanced() -> Self {
        Self {
            start_of_speech_sensitivity: "START_SENSITIVITY_HIGH",
            end_of_speech_sensitivity: "END_SENSITIVITY_HIGH",
            prefix_padding_ms: 300,
            silence_duration_ms: 500,
            activity_handling: "START_OF_ACTIVITY_INTERRUPTS",
        }
    }

    /// Keep a natural correction pause within one turn in multilingual and Hebrew sessions.
    /// The 300 ms prefix protects soft onsets. `ListeningAudioGate` can still flush after a
    /// second of locally confirmed silence when the server has not ended the turn.
    pub const fn multilingual_responsive() -> Self {
        Self {
            start_of_speech_sensitivity: "START_SENSITIVITY_HIGH",
            end_of_speech_sensitivity: "END_SENSITIVITY_HIGH",
            prefix_padding_ms: 300,
            silence_duration_ms: 900,
            activity_handling: "START_OF_ACTIVITY_INTERRUPTS",
        }
    }

    /// Select the server-side VAD preset for the configured household spoken languages.
    /// Multilingual or Hebrew households use the longer pause tolerance.
    pub fn for_spoken_languages(spoken_languages: &[String]) -> Self {
        let has_hebrew = spoken_languages
            .iter()
            .any(|l| crate::state::normalize_lang_tag(l) == "he");
        if has_hebrew || spoken_languages.len() > 1 {
            Self::multilingual_responsive()
        } else {
            Self::balanced()
        }
    }

    /// Aggressive low-latency preset (intended for quiet close-mic or headphone environments).
    pub const fn snappy() -> Self {
        Self {
            start_of_speech_sensitivity: "START_SENSITIVITY_HIGH",
            end_of_speech_sensitivity: "END_SENSITIVITY_HIGH",
            prefix_padding_ms: 120,
            silence_duration_ms: 450,
            activity_handling: "START_OF_ACTIVITY_INTERRUPTS",
        }
    }
}

impl Default for VoiceVadConfig {
    fn default() -> Self {
        Self::balanced()
    }
}

/// Connection options beyond [`VoiceSessionConfig`] (kept separate so existing struct-literal
/// call sites keep compiling).
#[derive(Debug, Clone)]
pub struct VoiceConnectOptions {
    /// Gemini Live session-resumption handle from a previous [`VoiceEvent::ResumeToken`]
    /// (e.g. `SessionManager::resume_token()`). `None` starts a fresh session; resumption
    /// updates are requested either way so the next turn can resume.
    pub resume_handle: Option<String>,
    /// Uplink batch size in ms for [`VoiceSession::send_pcm16_16k`] (0 = no batching).
    pub uplink_batch_ms: u32,
    /// Gemini Live `generationConfig.thinkingConfig.thinkingBudget`. Defaults to `Some(0)` so
    /// native-audio `gemini-2.5-*` voice turns never stall on internal thinking; `None` omits
    /// `thinkingConfig`.
    pub thinking_budget: Option<u32>,
    /// Gemini Live `generationConfig.thinkingConfig.thinkingLevel` (used on `gemini-4*` Live
    /// models on `v1beta`, e.g. `Some("MINIMAL")`). `None` omits `thinkingLevel`.
    pub thinking_level: Option<String>,
    /// Tuned server-side VAD (`realtimeInputConfig.automaticActivityDetection`) when
    /// `VoiceSessionConfig::manual_vad` is `false`. Defaults to `Some(VoiceVadConfig::balanced())`;
    /// `None` defers to server defaults.
    pub vad: Option<VoiceVadConfig>,
}

impl Default for VoiceConnectOptions {
    fn default() -> Self {
        Self {
            resume_handle: None,
            uplink_batch_ms: DEFAULT_UPLINK_BATCH_MS,
            thinking_budget: Some(0),
            thinking_level: Some("MINIMAL".into()),
            vad: Some(VoiceVadConfig::balanced()),
        }
    }
}

impl VoiceConnectOptions {
    /// Resume from `handle` when present and non-empty.
    pub fn with_resume_handle(mut self, handle: Option<String>) -> Self {
        self.resume_handle = handle.filter(|h| !h.trim().is_empty());
        self
    }

    pub fn with_uplink_batch_ms(mut self, ms: u32) -> Self {
        self.uplink_batch_ms = ms;
        self
    }

    /// Override `generationConfig.thinkingConfig.thinkingBudget` (`None` omits `thinkingConfig`).
    pub fn with_thinking_budget(mut self, budget: Option<u32>) -> Self {
        self.thinking_budget = budget;
        self
    }

    /// Override `generationConfig.thinkingConfig.thinkingLevel` for `gemini-4*` Live models.
    pub fn with_thinking_level(mut self, level: Option<String>) -> Self {
        self.thinking_level = level.and_then(|l| {
            let trimmed = l.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        });
        self
    }

    /// Override server-side VAD tuning (`None` omits `realtimeInputConfig` when `!manual_vad`).
    pub fn with_vad(mut self, vad: Option<VoiceVadConfig>) -> Self {
        self.vad = vad;
        self
    }
}

/// Clean internal event enum emitted by any `VoiceSession` implementation.
#[derive(Debug, Clone)]
pub enum VoiceEvent {
    SessionReady,
    AudioPcm24k(Vec<u8>),
    /// Internal model text (`modelTurn.parts[].text` / thoughts) — NEVER spoken captions!
    TextDelta(String),
    /// Actual spoken words (`outputTranscription.text` / `TranscriptDelta`).
    OutputTranscript(String),
    /// A reply was rejected before synthesis. Never forward its contents.
    ToolSpeechBlocked,
    InputTranscript(String),
    /// Replaces the entire provisional caption. May be corrected or withdrawn.
    /// Never seals a memory capture or authorizes a tool or spoken response.
    InputTranscriptSnapshot(String),
    InputTranscriptComplete(Option<String>),
    /// In-place final ASR revision for the already-delivered active `item_id` (same utterance,
    /// e.g. progressive extension or morphological correction). Updates the heard transcript,
    /// live caption, and trace without acting as a new utterance (never cancels sealed personal
    /// voice memory capture or aborts active playback).
    InputTranscriptRevised(String),
    /// The transport accepted a current explicit or streamed backend request before
    /// a final transcript. An empty handoff or bare VAD boundary cannot emit this.
    InputDelegated,
    /// A guarded local endpoint and stable words agreed on a read-only question.
    /// This is neither a provider endpoint nor a final transcript.
    InputLocalLookup,
    /// The provider's VAD detected active user speech onset while listening or in provisional thinking.
    InputSpeechStarted,
    /// The provider's VAD marked the end of user speech.
    InputSpeechEnded,
    ToolCall {
        call_id: String,
        name: String,
        arguments: Value,
    },
    ToolCallCancelled(Vec<String>),
    GoAway {
        time_left_ms: Option<u64>,
    },
    UsageMetadata(crate::api_usage::TurnTokenUsage),
    Interrupted,
    TurnComplete,
    ResumeToken(String),
    ResumeUnavailable,
    Error(String),
}

impl VoiceEvent {
    /// Replacement text for a final transcript already delivered for this utterance.
    pub(crate) fn into_input_revision(self) -> Option<String> {
        match self {
            Self::InputTranscriptRevised(text) => Some(text),
            _ => None,
        }
    }

    /// Returns the spoken caption delta ONLY for `OutputTranscript` (actual spoken words).
    /// Internal `TextDelta` (`modelTurn.parts[].text` / model thoughts) is strictly excluded.
    pub fn spoken_caption_delta(&self) -> Option<&str> {
        match self {
            Self::OutputTranscript(s) if !s.is_empty() => Some(s.as_str()),
            _ => None,
        }
    }

    /// Returns true for internal model text/thoughts (`TextDelta`) that must never be displayed
    /// as spoken captions.
    pub fn is_internal_text(&self) -> bool {
        matches!(self, Self::TextDelta(_))
    }
}

const OUTPUT_CONTROL_NAMES: &[&str] = &[
    "no speech",
    "nospeech",
    "no_speech",
    "no-speech",
    "speech",
    "end of speech",
    "endofspeech",
    "pause",
    "noise",
    "silence",
    "inaudible",
    "unintelligible",
    "laughter",
    "music",
    "background",
    "applause",
    "breath",
    "breathing",
    "cough",
    "sigh",
];

const OUTPUT_TONE_DIRECTIVE_PREFIXES: &[&str] = &["tone:", "style:", "emotion:", "mood:"];

const OUTPUT_STANDALONE_TONE_NAMES: &[&str] = &[
    "warm",
    "calm",
    "cheerful",
    "playful",
    "soft",
    "whisper",
    "whispering",
    "excited",
    "empathetic",
];

fn normalize_control_inner(raw: &str) -> Option<String> {
    if !raw.is_ascii() {
        return None;
    }
    let stripped = raw.trim().strip_prefix('/').unwrap_or(raw.trim()).trim();
    if stripped.is_empty() {
        return None;
    }
    Some(stripped.to_ascii_lowercase())
}

fn is_tone_directive_inner(norm: &str) -> bool {
    for prefix in OUTPUT_TONE_DIRECTIVE_PREFIXES {
        if let Some(val) = norm.strip_prefix(prefix) {
            let v = val.trim();
            return !v.is_empty()
                && v.len() <= 24
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b' '));
        }
    }
    false
}

fn is_output_control_name_with_delim(raw: &str, open: Option<u8>) -> bool {
    let Some(norm) = normalize_control_inner(raw) else {
        return false;
    };
    if let Some(rest) = norm.strip_prefix("ctrl")
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    if is_tone_directive_inner(&norm) {
        return true;
    }
    // Strip bare prosody adjectives like `[warm]` or `<whisper>` only inside non-parenthetical
    // control delimiters so normal parenthetical prose like "(warm)" is preserved.
    if matches!(open, Some(b'[' | b'<' | b'{'))
        && OUTPUT_STANDALONE_TONE_NAMES.iter().any(|&tok| norm == tok)
    {
        return true;
    }
    OUTPUT_CONTROL_NAMES.iter().any(|&tok| norm == tok)
}

fn is_output_control_name(raw: &str) -> bool {
    is_output_control_name_with_delim(raw, None)
}

fn is_output_control_prefix(raw: &str) -> bool {
    if !raw.is_ascii() {
        return false;
    }
    let stripped = raw.trim_start();
    let stripped = stripped.strip_prefix('/').unwrap_or(stripped).trim_start();
    if stripped.is_empty() {
        return true;
    }
    let lower = stripped.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("ctrl") {
        return rest.bytes().all(|b| b.is_ascii_digit());
    }
    if OUTPUT_TONE_DIRECTIVE_PREFIXES.iter().any(|&p| {
        p.starts_with(&lower)
            || lower.strip_prefix(p).is_some_and(|v| {
                v.len() <= 24
                    && v.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b' '))
            })
    }) {
        return true;
    }
    "ctrl".starts_with(&lower)
        || OUTPUT_CONTROL_NAMES.iter().any(|&tok| tok.starts_with(&lower))
        || OUTPUT_STANDALONE_TONE_NAMES
            .iter()
            .any(|&tok| tok.starts_with(&lower))
}

fn control_close_for(open: u8) -> Option<u8> {
    match open {
        b'<' => Some(b'>'),
        b'{' => Some(b'}'),
        b'[' => Some(b']'),
        b'(' => Some(b')'),
        _ => None,
    }
}

/// Matches an inline SSML/audio markup tag emitted by Gemini Live (for example
/// `<audio src="audio://dump-truck"/>`, `</audio>`, `<break time="300ms"/>`) at byte 0 of `rest`.
fn match_audio_markup_tag(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    if bytes.first().copied() != Some(b'<') {
        return None;
    }
    let mut end_idx = None;
    for (i, &b) in bytes.iter().enumerate().skip(1).take(160) {
        if !b.is_ascii() || b == b'\n' || b == b'\r' || b == b'<' {
            return None;
        }
        if b == b'>' {
            end_idx = Some(i);
            break;
        }
    }
    let end = end_idx?;
    let inner = rest[1..end].trim();
    let inner = inner.strip_prefix('/').unwrap_or(inner).trim_start();
    let tag_end = inner
        .find(|c: char| c.is_ascii_whitespace() || c == '/')
        .unwrap_or(inner.len());
    let tag = &inner[..tag_end];
    if tag.eq_ignore_ascii_case("audio")
        || tag.eq_ignore_ascii_case("sound")
        || tag.eq_ignore_ascii_case("sfx")
        || tag.eq_ignore_ascii_case("break")
        || tag.eq_ignore_ascii_case("speak")
        || tag.eq_ignore_ascii_case("prosody")
        || tag.eq_ignore_ascii_case("emphasis")
    {
        Some(end + 1)
    } else {
        None
    }
}

/// Matches one Gemini Live control marker at byte index 0 of `rest` (`<...>`, `{...}`, `[...]`,
/// `(...)`) without ever byte-slicing across UTF-8 char boundaries. Returns its ASCII byte length.
fn match_output_control_token(rest: &str) -> Option<usize> {
    if let Some(len) = match_audio_markup_tag(rest) {
        return Some(len);
    }
    let bytes = rest.as_bytes();
    let open = *bytes.first()?;
    let close = control_close_for(open)?;
    let mut end_idx = None;
    for (i, &b) in bytes.iter().enumerate().skip(1).take(40) {
        if !b.is_ascii() {
            return None;
        }
        if b == close {
            end_idx = Some(i);
            break;
        }
        if control_close_for(b).is_some() {
            return None;
        }
    }
    let end = end_idx?;
    is_output_control_name_with_delim(&rest[1..end], Some(open)).then_some(end + 1)
}

/// Extract an optional leading `[tone:<value>]` (or `<style:...>`) brain-driven prosody tag,
/// returning `(Some(canonical_tone), remainder_trimmed_start)` without leaking the tag into text.
pub fn extract_leading_tone_tag(raw: &str) -> (Option<String>, &str) {
    let trimmed = raw.trim_start();
    let bytes = trimmed.as_bytes();
    let Some(&open) = bytes.first() else {
        return (None, raw);
    };
    let Some(close) = control_close_for(open) else {
        return (None, raw);
    };
    if !matches!(open, b'[' | b'<' | b'{') {
        return (None, raw);
    }
    let mut end_idx = None;
    for (i, &b) in bytes.iter().enumerate().skip(1).take(40) {
        if !b.is_ascii() {
            return (None, raw);
        }
        if b == close {
            end_idx = Some(i);
            break;
        }
        if control_close_for(b).is_some() {
            return (None, raw);
        }
    }
    let Some(end) = end_idx else {
        return (None, raw);
    };
    let inner = trimmed[1..end].trim().to_ascii_lowercase();
    for prefix in OUTPUT_TONE_DIRECTIVE_PREFIXES {
        if let Some(val) = inner.strip_prefix(prefix) {
            let clean = val.trim();
            if !clean.is_empty()
                && clean.len() <= 24
                && clean
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b' '))
            {
                let rest = trimmed[end + 1..].trim_start();
                return (Some(clean.to_string()), rest);
            }
        }
    }
    (None, raw)
}

/// Matches a malformed orphan closing boundary token (e.g. `speech>` or `no speech>`) at byte
/// index 0 of `rest` when immediately preceded by start-of-string, whitespace, or sentence punct.
fn match_orphan_closing_control_token(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    let mut end_idx = None;
    for (i, &b) in bytes.iter().enumerate().take(28) {
        if !b.is_ascii() {
            return None;
        }
        if matches!(b, b'>' | b'}' | b']') {
            end_idx = Some(i);
            break;
        }
        if control_close_for(b).is_some() {
            return None;
        }
    }
    let end = end_idx?;
    is_output_control_name(&rest[..end]).then_some(end + 1)
}

/// Returns `true` when `text` consists solely of a standalone unbracketed meta-ASR phrase
/// (`no speech`, `empty audio`, `silence`, `inaudible`) with optional surrounding whitespace or
/// punctuation. Normal sentences containing those words mid-sentence return `false`.
pub fn is_standalone_meta_asr_phrase(text: &str) -> bool {
    let trimmed = text.trim_matches(|c: char| {
        c.is_whitespace() || matches!(c, '.' | '!' | '?' | ',' | ':' | ';' | '-' | '—' | '"' | '\'' | '(' | ')' | '[' | ']' | '<' | '>' | '*')
    });
    if trimmed.is_empty() || trimmed.len() > 32 {
        return false;
    }
    let normalized: String = trimmed
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    matches!(
        normalized.as_str(),
        "no speech" | "nospeech" | "no_speech" | "no-speech" | "empty audio" | "silence" | "inaudible"
    )
}

/// Returns `true` when `text` is a partial prefix of a standalone multi-word meta-ASR phrase
/// (such as `"no"` before `" speech"` or `"empty"` before `" audio"` arrives in streaming chunks).
pub fn is_meta_asr_partial_prefix(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    matches!(lower.as_str(), "no" | "empty")
}

/// Strips leaked Gemini Live audio-control tokens (`<no speech>`, `<speech>`, `</speech>`,
/// `<nospeech>`, `{pause}`, `[speech]`, `(silence)`, `<ctrl46>`, etc., case-insensitive) and
/// standalone unbracketed meta-ASR phrases (`no speech`, `empty audio`, `silence`, `inaudible`)
/// from a streaming `OutputTranscript` delta while preserving valid UTF-8 and normal word spacing.
pub fn sanitize_output_transcript_delta(delta: &str) -> String {
    if is_standalone_meta_asr_phrase(delta) {
        return String::new();
    }
    if !delta.contains(['<', '{', '[', '(']) {
        return delta.to_string();
    }
    let mut out = String::with_capacity(delta.len());
    let mut stripped_any = false;
    let mut idx = 0usize;
    while idx < delta.len() {
        let rest = &delta[idx..];
        if let Some(len) = match_output_control_token(rest) {
            stripped_any = true;
            idx += len;
            // Avoid creating a double space when stripping a token between two words.
            if out.ends_with(' ') && delta[idx..].starts_with(' ') {
                idx += 1;
            }
            continue;
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        idx += ch.len_utf8();
    }
    if (stripped_any && out.trim().is_empty()) || is_standalone_meta_asr_phrase(&out) {
        return String::new();
    }
    out
}

/// Strips both complete control tokens and any trailing unclosed control-token prefix (e.g.
/// `"<no "` before `"speech>"` arrives) from an assembled live UI caption buffer.
pub fn sanitize_live_output_caption(assembled: &str) -> String {
    let mut out = sanitize_output_transcript_delta(assembled);
    if let Some(open_idx) = out.rfind(['<', '{', '[', '(']) {
        let tail = &out[open_idx + 1..];
        if !tail.contains(['>', '}', ']', ')']) && tail.len() <= 24 && is_output_control_prefix(tail) {
            out.truncate(open_idx);
            while out.ends_with(' ') {
                out.pop();
            }
        }
    }
    if is_standalone_meta_asr_phrase(&out) {
        return String::new();
    }
    out
}

/// Strips leaked Gemini Live audio-control tokens (including split/trailing fragments and orphan
/// closing boundary tokens like `speech>`) and standalone unbracketed meta-ASR phrases/lines
/// from an assembled final transcript and trims cleanly.
pub fn sanitize_transcript_text(text: &str) -> String {
    let cleaned = sanitize_live_output_caption(text);
    let mut out = if !cleaned.contains(['>', '}', ']']) {
        cleaned.trim().to_string()
    } else {
        let mut buf = String::with_capacity(cleaned.len());
        let mut idx = 0usize;
        while idx < cleaned.len() {
            let rest = &cleaned[idx..];
            let at_boundary = buf.is_empty()
                || buf
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_whitespace() || matches!(c, '.' | '!' | '?' | ',' | ':' | ';'));
            if at_boundary && let Some(len) = match_orphan_closing_control_token(rest) {
                idx += len;
                if buf.ends_with(' ') && cleaned[idx..].starts_with(' ') {
                    idx += 1;
                }
                continue;
            }
            let ch = rest.chars().next().unwrap();
            buf.push(ch);
            idx += ch.len_utf8();
        }
        buf.trim().to_string()
    };
    if out.contains('\n') {
        let filtered: Vec<&str> = out
            .lines()
            .filter(|line| {
                let t = line.trim();
                !t.is_empty() && !is_standalone_meta_asr_phrase(t)
            })
            .collect();
        out = filtered.join("\n").trim().to_string();
    }
    if is_standalone_meta_asr_phrase(&out) {
        return String::new();
    }
    out
}

const MAX_VOICE_TOOL_CALL_IDS: usize = 512;
const MAX_VOICE_TOOL_CALL_ID_BYTES: usize = 256;

/// Dispatch each valid call ID once per transport. At capacity, the caller
/// must close the transport so eviction cannot make an old call executable.
#[derive(Default)]
pub struct VoiceToolCallIds(HashSet<String>);

impl VoiceToolCallIds {
    pub fn accept(&mut self, id: &str) -> Result<bool, &'static str> {
        if id.is_empty() || id.len() > MAX_VOICE_TOOL_CALL_ID_BYTES || self.0.contains(id) {
            return Ok(false);
        }
        if self.0.len() == MAX_VOICE_TOOL_CALL_IDS {
            return Err("Voice provider tool call limit exceeded");
        }
        self.0.insert(id.to_owned());
        Ok(true)
    }
}

/// Configuration for connecting a `VoiceSession`.
#[derive(Debug, Clone)]
pub struct VoiceSessionConfig {
    pub model: String,
    pub system_instruction: String,
    pub voice: String,
    pub tools: Vec<ToolDefinition>,
    pub manual_vad: bool,
}

impl VoiceSessionConfig {
    /// Bind the selected voice before the Gemini cache splits off dynamic
    /// screen state. Both the display and the phone use this session config.
    pub fn with_voice_grammar(mut self) -> Self {
        self.system_instruction =
            crate::prompt::with_voice_grammar(self.system_instruction, &self.voice);
        self
    }
}

/// Synchronously authorizes a realtime frame at the point it enters the sink.
pub type VoiceFrameAuthorizer<'guard> = dyn for<'a> Fn(
        &'a mut (dyn FnMut() -> Result<(), String> + 'a),
    ) -> Result<bool, String>
    + Send
    + Sync
    + 'guard;

/// Provider-agnostic bidirectional voice session trait.
///
/// Implemented by `TungsteniteGeminiLiveSession` (pure-Rust primary) and optionally
/// `AdkRealtimeVoiceSession` (`adk-realtime-legacy` feature).
#[async_trait]
pub trait VoiceSession: Send + Sync {
    /// Drain once at each turn boundary, including interruptions. A transport
    /// without separate reasoning telemetry must leave this unmeasured.
    fn take_reasoning_activity(&self) -> Option<crate::trace::ReasoningActivity> {
        None
    }

    /// Drain elapsed milliseconds spent holding a provider tool call between wire argument
    /// completion and batch flush (`response.done`) during the finished turn.
    fn take_tool_buffer_wait_ms(&self) -> Option<u64> {
        None
    }

    /// Drain the zero-PII rejection reason if a live Sound Pack introduction was blocked
    /// during the finished turn (e.g. `"multi_sentence"`, `"onomatopoeia"`, `"stage_direction"`).
    fn take_sound_intro_rejection(&self) -> Option<&'static str> {
        None
    }

    /// Drain whether pre-play speech emitted before `sounds.play` (e.g. after `sounds.search`)
    /// was suppressed during the finished turn.
    fn take_pre_play_speech_suppressed(&self) -> bool {
        false
    }

    /// Drain the count of dropped stale/duplicate input transcriptions during the finished turn.
    fn take_stale_input_transcript_dropped(&self) -> u16 {
        0
    }

    /// Drain provider-reported voice session audio seconds accrued since the previous turn boundary.
    fn take_turn_audio_seconds(&self) -> f64 {
        0.0
    }

    fn backend_name(&self) -> &'static str;
    /// Server-attested live model identifier reported during session handshake when available.
    fn attested_model(&self) -> Option<String> {
        None
    }
    /// Whether `send_text()` can currently initiate unsolicited proactive speech on this session
    /// (e.g. GA ChatGPT Live requires a prior server `delegation_id` before accepting commentary).
    fn can_send_proactive_text(&self) -> bool {
        true
    }
    /// True when the provider transcribes user audio separately from response generation.
    /// These sessions can receive generated replies even when the room contained no words.
    fn requires_transcribed_input(&self) -> bool {
        false
    }
    /// Whether this transport already absorbs Gemini Live's intermediate `turnComplete`
    /// frame emitted right after a `toolCall` (so downstream callers must not absorb a
    /// second `TurnComplete` once tools finish).
    fn absorbs_tool_call_subturn_complete(&self) -> bool {
        false
    }
    /// Returns and clears whether the transport stripped an incoming `outputTranscription` frame
    /// that contained only meta-ASR tokens/phrases (e.g. `<no speech>` or `"No speech."`).
    fn take_suppressed_meta_asr_output(&self) -> bool {
        false
    }
    async fn send_pcm16_16k(&self, pcm_bytes: &[u8]) -> Result<(), String>;
    /// Flush any sub-batch PCM tail buffered in the transport without committing a turn.
    async fn flush_pcm_uplink(&self) -> Result<(), String> {
        Ok(())
    }
    async fn commit_audio(&self) -> Result<(), String>;
    /// Enqueue a conditional endpoint while the authorization guard holds the transport sink.
    async fn commit_audio_guarded(
        &self,
        _authorize_and_enqueue: Arc<VoiceFrameAuthorizer<'static>>,
    ) -> Result<bool, String> {
        Ok(false)
    }
    async fn send_text(&self, text: &str) -> Result<(), String>;
    /// Stream a compact user-initiated camera JPEG frame (`<= 192 KB`) over `realtimeInput.video`.
    async fn send_video_jpeg(&self, _jpeg_bytes: &[u8]) -> Result<(), String> {
        Ok(())
    }
    /// Inject a silent mid-session context update (`turnComplete: false`) without triggering a spoken reply.
    async fn send_silent_context(&self, _text: &str) -> Result<(), String> {
        Ok(())
    }
    /// Atomically verify authorization right before enqueueing a silent context frame
    /// (`turnComplete: false`) onto the transport sink (on live sessions, after `poll_ready`
    /// and before `poll_flush`, holding the WebSocket sink lock) so Sleep mode, cancellation,
    /// or barge-in cannot interleave between authorization and frame enqueueing.
    async fn send_silent_context_guarded(
        &self,
        text: &str,
        authorize_and_enqueue: &(dyn for<'a> Fn(
            &'a mut (dyn FnMut() -> Result<(), String> + 'a),
        ) -> Result<bool, String>
              + Send
              + Sync),
    ) -> Result<bool, String> {
        let mut allowed = false;
        let ok = {
            let mut enqueue = || {
                allowed = true;
                Ok(())
            };
            authorize_and_enqueue(&mut enqueue)?
        };
        if !ok || !allowed {
            return Ok(false);
        }
        self.send_silent_context(text).await?;
        Ok(true)
    }
    /// Inject a compact non-personal screen JPEG (`<= 64 KB`, `turnComplete: false`) for Sound Pack / Canvas awareness.
    async fn send_non_personal_screen_frame(
        &self,
        _jpeg_bytes: &[u8],
        _caption: &str,
    ) -> Result<(), String> {
        Ok(())
    }
    /// Atomically verify Screen Eyes authorization and enqueue the frame inside the same surface
    /// lock (on live sessions, after `poll_ready` and before `poll_flush`, holding the WebSocket
    /// sink lock) so AirPlay Mirroring, Photo Frame, Camera Wall, Sleep, or a committed unpin
    /// cannot interleave between authorization and frame enqueueing.
    async fn send_non_personal_screen_frame_guarded(
        &self,
        jpeg_bytes: &[u8],
        caption: &str,
        authorize_and_enqueue: &(dyn for<'a> Fn(
            &'a mut (dyn FnMut() -> Result<(), String> + 'a),
        ) -> Result<bool, String>
              + Send
              + Sync),
    ) -> Result<bool, String> {
        let mut allowed = false;
        let ok = {
            let mut enqueue = || {
                allowed = true;
                Ok(())
            };
            authorize_and_enqueue(&mut enqueue)?
        };
        if !ok || !allowed {
            return Ok(false);
        }
        self.send_non_personal_screen_frame(jpeg_bytes, caption)
            .await?;
        Ok(true)
    }
    async fn send_tool_response(&self, call_id: &str, name: &str, response: Value)
    -> Result<(), String>;
    /// Send a batch of completed tool responses cleanly. Multi-call frames and cross-frame parallel
    /// calls can be coalesced into a single wire `toolResponse.functionResponses` frame so Gemini
    /// generates one combined spoken confirmation instead of repeating per tool call.
    async fn send_tool_response_batch(
        &self,
        responses: Vec<(String, String, Value)>,
    ) -> Result<(), String> {
        for (call_id, name, response) in responses {
            self.send_tool_response(&call_id, &name, response).await?;
        }
        Ok(())
    }
    /// Settle (drop/cancel) tool call IDs cancelled via `VoiceEvent::ToolCallCancelled`, removing
    /// any buffered responses for those IDs and flushing any completed sibling batch on a
    /// cancellation-safe write path.
    async fn settle_tool_call_batch(&self, _call_ids: &[String]) -> Result<(), String> {
        Ok(())
    }
    /// Returns `true` when any pending multi-call `toolCall` batch intersecting `call_ids` still
    /// has unanswered sibling IDs outside `call_ids`.
    fn has_pending_batch_siblings(&self, _call_ids: &[&str]) -> bool {
        false
    }
    /// Whether local barge-in should call [`VoiceSession::interrupt`] to cancel an in-flight
    /// provider response or delegated brain generation (true for Codex WebRTC and Grok Realtime;
    /// false for Gemini Live server-VAD where mic uplink drives interruption directly).
    fn requires_explicit_local_barge_in_interrupt(&self) -> bool {
        false
    }
    /// Whether this transport already discards trailing audio/transcript/tool events from an
    /// aborted or interrupted response internally (true for Codex, Modular, Realtime, and Grok),
    /// so the voice bridge does not need to arm cross-turn `local_barge_in_suppress_output` /
    /// `pending_interrupted_turn_complete` latches.
    fn drops_aborted_output_internally(&self) -> bool {
        false
    }
    /// Maximum time to wait for a response after server-VAD end-of-speech (`InputSpeechEnded`)
    /// before declaring a silent post-EOS timeout. Direct realtime transports default to 8 s;
    /// multi-stage pipelines (Modular thinking LLM + TTS, Codex delegated `/responses`) override
    /// with a wider budget.
    fn post_eos_response_timeout(&self) -> Duration {
        Duration::from_secs(8)
    }
    /// Whether this transport emits `InputSpeechEnded` before asynchronous transcription finishes
    /// (true for Modular, which posts audio to STT after local endpointing). Such transports keep
    /// their full `post_eos_response_timeout` budget even when no transcript words have arrived
    /// yet at `InputSpeechEnded`.
    fn transcribes_after_speech_end(&self) -> bool {
        false
    }
    /// Speak exactly this short phrase now, in the session's own voice. The bridge asks once when a
    /// reply left a Sound Pack unannounced. `false` when this transport has no way to do it.
    async fn announce(&self, _phrase: &str) -> Result<bool, String> {
        Ok(false)
    }
    async fn interrupt(&self) -> Result<(), String>;
    async fn next_event(&self, timeout: Duration) -> Result<Option<VoiceEvent>, String>;
    async fn close(&self) -> Result<(), String>;
}

/// Returns `true` when a tool response JSON payload requests a silent acknowledgement
/// without generating a follow-up spoken reply across voice transports.
pub fn is_silent_tool_response_payload(val: &Value) -> bool {
    if val.get("silent_ack").and_then(Value::as_bool) == Some(true)
        || val.get("suppress_speech").and_then(Value::as_bool) == Some(true)
        || val.get("deduplicated").and_then(Value::as_bool) == Some(true)
        || val.get("superseded").and_then(Value::as_bool) == Some(true)
    {
        return true;
    }
    if val.get("status").and_then(Value::as_str) == Some("already_applied") {
        return true;
    }
    val.get("instruction")
        .and_then(Value::as_str)
        .is_some_and(|s| s.to_ascii_lowercase().contains("stay silent"))
}

/// Ask a model for one phrase of the device's own. `None` when it must not be spoken.
pub(crate) fn say_exactly(phrase: &str) -> Option<String> {
    let phrase = phrase.trim();
    (phrase.chars().any(char::is_alphabetic) && !tool_speech::ToolSpeech::rejects_complete(phrase))
        .then(|| format!("Say exactly these words, then stop: {phrase}"))
}

/// Typed post-tool reply contract shared across every voice transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolReplyPlan {
    /// Every tool in the batch explicitly requested silence (`silent_ack`, deduplicated, superseded).
    Silent,
    /// Sound-only batch (plus any silent siblings): speak the short localized introduction FIRST
    /// ("Here's a cat." / "הנה חתול." / "Вот кошка.") so the Sound Pack plays strictly AFTER TTS drains.
    SoundLeadIn { text: String },
    /// Normal spoken continuation from the model / brain.
    Continue,
}

/// Format a crisp, Google-Nest-style 2-3 word localized Sound Pack introduction without raw slugs
/// or cheerleader filler.
pub fn format_sound_lead_in(title: &str, lang: Option<&str>) -> String {
    let clean: String = title
        .trim()
        .trim_matches(|c: char| matches!(c, '.' | '!' | '?' | '"' | '\''))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let norm_lang = lang
        .map(crate::state::normalize_lang_tag)
        .unwrap_or_else(|| "en".to_string());
    match norm_lang.as_str() {
        "he" => {
            if clean.is_empty() {
                "הנה הצליל.".to_string()
            } else {
                // Pronunciation hints are speech-only, never a change to the
                // stored title, aliases, or what is printed on the display.
                let spoken = clean.split_whitespace()
                    .map(|word| match word { "טוקן" => "טוּקָן", _ => word })
                    .collect::<Vec<_>>().join(" ");
                format!("הנה {spoken}.")
            }
        }
        "ru" => {
            if clean.is_empty() {
                "Вот этот звук.".to_string()
            } else {
                format!("Вот {}.", clean.to_lowercase())
            }
        }
        "it" => {
            if clean.is_empty() {
                "Ecco il suono.".to_string()
            } else {
                format!("Ecco {}.", clean.to_lowercase())
            }
        }
        _ => {
            if clean.is_empty() {
                return "Here's that sound.".to_string();
            }
            let lower = clean.to_ascii_lowercase();
            let first_word = lower.split_whitespace().next().unwrap_or("");
            let already_has_article = matches!(first_word, "a" | "an" | "the" | "some");
            const MASS_OR_PLURAL_HEADS: &[&str] = &[
                "rain", "thunder", "wind", "ocean", "fire", "water", "applause", "music",
                "traffic", "lightning", "snow", "hail", "laughter", "cheering", "whistling",
                "clapping", "singing", "humming", "purring", "barking", "meowing", "chirping",
            ];
            const SINGULAR_S_ENDINGS: &[&str] = &[
                "bus", "walrus", "octopus", "hippopotamus", "rhinoceros", "platypus", "cactus",
                "circus", "albatross", "ibis", "mantis", "pelvis", "bass", "glass", "grass",
                "compass", "chassis", "gas", "moss", "chess", "dress", "press",
            ];
            let last_word = lower.split_whitespace().last().unwrap_or("");
            let is_plural_or_mass = MASS_OR_PLURAL_HEADS.contains(&first_word)
                || MASS_OR_PLURAL_HEADS.contains(&last_word)
                || (last_word.len() > 2
                    && last_word.ends_with('s')
                    && !last_word.ends_with("ss")
                    && !SINGULAR_S_ENDINGS.contains(&last_word));
            if already_has_article || is_plural_or_mass {
                format!("Here's {lower}.")
            } else {
                let starts_vowel_sound = matches!(
                    first_word.chars().next(),
                    Some('a' | 'e' | 'i' | 'o' | 'u')
                ) && !first_word.starts_with("uni")
                    && !first_word.starts_with("use")
                    && !first_word.starts_with("eu");
                let article = if starts_vowel_sound { "an" } else { "a" };
                format!("Here's {article} {lower}.")
            }
        }
    }
}

/// Give a reviewed subtype its own short introduction. Only use inflected
/// Hebrew where we know the noun. Other names keep the neutral introduction.
pub fn reviewed_sound_lead_in(title: &str, lang: Option<&str>) -> String {
    let plain = format_sound_lead_in(title, lang);
    match crate::state::normalize_lang_tag(lang.unwrap_or("en")).as_str() {
        "he" => {
            let verb = match title.split_whitespace().next() {
                Some("עורב" | "ינשוף" | "ברווז" | "ברבור" | "כלב" | "גור" | "חתול" | "אריה" | "מסוק") => "נשמע",
                Some("ציפור" | "יונה" | "ברווזה" | "כלבה" | "חתולה" | "לביאה" | "תרנגולת") => "נשמעת",
                _ => return plain,
            };
            format!("ככה {verb} {title}.")
        }
        "en" if title.split_whitespace().count() <= 3 => {
            match plain.strip_prefix("Here's ") {
                Some(noun) if noun.starts_with("a ") || noun.starts_with("an ") => {
                    format!("This one's {noun}")
                }
                _ => plain,
            }
        }
        _ => plain,
    }
}

/// Accept untrusted photo variant labels in spoken intros/lead-ins only when they are a short
/// noun phrase compatible with the target turn script (never injecting Hebrew/Cyrillic into an
/// English intro where `validate_intro_caption` rejects non-Latin `ScriptDrift`).
pub fn spoken_variant_label_for_lang(label: &str, lang: &str) -> bool {
    let trimmed = label.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > 32
        || trimmed.split_whitespace().count() > 4
        || !trimmed.chars().any(char::is_alphabetic)
        || !trimmed
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '\'' | '’' | '׳'))
        || crate::voice::tool_speech::ToolSpeech::rejects_complete(trimmed)
    {
        return false;
    }
    let base_lang = lang
        .split(['-', '_'])
        .next()
        .unwrap_or("en")
        .to_ascii_lowercase();
    if matches!(base_lang.as_str(), "he" | "ru") {
        return trimmed.chars().filter(|c| c.is_alphabetic()).all(|c| match base_lang.as_str() {
            "he" => ('א'..='ת').contains(&c),
            _ => ('\u{0400}'..='\u{04FF}').contains(&c),
        });
    }
    if base_lang == "en"
        && (!trimmed.chars().any(|c| c.is_ascii_alphabetic())
            || trimmed.chars().any(|c| {
                ('\u{0590}'..='\u{05FF}').contains(&c) || ('\u{0400}'..='\u{04FF}').contains(&c)
            }))
    {
        return false;
    }
    true
}

/// Extract a verified Sound Pack spoken lead-in when a `sounds` tool response actually started a
/// Sound Pack presentation (`status: "playing" | "replaying" | "playing_alternate"` with explicit
/// `presentation.playing == true` and a non-zero `presentation.presentation_id`). Never matches
/// ambient streams, errors, cache misses, or creation notices.
pub fn extract_sound_lead_in_response(name: &str, val: &Value) -> Option<String> {
    if is_silent_tool_response_payload(val) {
        return None;
    }
    let is_sounds = matches!(
        name,
        "sounds" | "sounds.play" | "sounds.replay" | "sounds.different"
    );
    if !is_sounds {
        return None;
    }
    if val.get("ok").and_then(Value::as_bool) == Some(false)
        || val.get("error").is_some_and(|v| !v.is_null())
    {
        return None;
    }
    let status = val.get("status").and_then(Value::as_str).unwrap_or("");
    if !matches!(status, "playing" | "replaying" | "playing_alternate") {
        return None;
    }
    let pres = val.get("presentation")?.as_object()?;
    if pres.get("playing").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let pres_id = pres.get("presentation_id").and_then(Value::as_u64).unwrap_or(0);
    if pres_id == 0 {
        return None;
    }
    if let Some(explicit) = val
        .get("lead_in")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(explicit.to_string());
    }
    let reply_lang = val.get("reply_lang").and_then(Value::as_str);
    if let Some(title) = pres.get("reviewed_title").and_then(Value::as_str)
        && spoken_variant_label_for_lang(title, reply_lang.unwrap_or("en"))
    {
        return Some(reviewed_sound_lead_in(title, reply_lang));
    }
    let title = pres
        .get("title")
        .or_else(|| pres.get("subject"))
        .or_else(|| pres.get("pack_id"))
        .or_else(|| val.get("subject"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    Some(format_sound_lead_in(title, reply_lang))
}

/// Returns true when `sentence` contains only generic filler/acknowledgement words that do not
/// name any sound subject (e.g. "Sure!", "Here we go!", "Listen!", "בטח!", "Вот!"). Shared
/// between Grok live sound intro gating (`sound.rs`) and bridge pre-tool sound handling (`voice.rs`).
pub fn is_sound_filler_phrase(sentence: &str) -> bool {
    let mut saw_token = false;
    let mut cur = String::new();
    let is_filler_tok = |tok: &str| {
        matches!(
            tok,
            "sure" | "ok" | "okay" | "yes" | "yeah" | "yep" | "alright" | "all" | "right" | "of"
                | "course" | "got" | "it" | "is" | "be" | "there" | "that" | "s" | "great"
                | "cool" | "absolutely" | "no" | "problem" | "done" | "listen" | "hear" | "to"
                | "this" | "one" | "hey" | "here" | "we" | "go" | "you" | "are"
                | "בטח" | "בסדר" | "כמובן" | "אוקיי" | "אוקי" | "סבבה" | "כן"
                | "טוב" | "מעולה" | "בשמחה" | "בוצע" | "הנה" | "זה" | "זהו" | "הקשיבו" | "הקשב"
                | "הקשיבי" | "תקשיבו" | "שימו" | "לב"
                | "конечно" | "хорошо" | "да" | "ладно" | "окей" | "отлично" | "готово"
                | "сейчас" | "пожалуйста" | "вот" | "это" | "слушай" | "слушайте" | "послушай"
                | "послушайте" | "внимание"
        )
    };
    for ch in sentence.chars() {
        if ('\u{0591}'..='\u{05C7}').contains(&ch) {
            continue;
        }
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            saw_token = true;
            if !is_filler_tok(&cur) {
                return false;
            }
            cur.clear();
        }
    }
    if !cur.is_empty() {
        saw_token = true;
        if !is_filler_tok(&cur) {
            return false;
        }
    }
    let _ = saw_token;
    true
}

/// Returns true when a succeeded media/music stop or pause tool result can yield its
/// spoken acknowledgement to a sibling playing Sound Pack in the same tool batch
/// (e.g. "Stop the music and play a cow sound" -> `[media.stop, sounds.play]` -> `SoundLeadIn`),
/// while still speaking normally when invoked alone or paired with non-sound tools.
pub fn is_media_stop_companion_for_sound(name: &str, val: &Value) -> bool {
    if val.get("ok").and_then(Value::as_bool) == Some(false)
        || val.get("error").is_some_and(|v| !v.is_null())
    {
        return false;
    }
    match name {
        "media.stop" | "media_stop" => true,
        "music" | "music.control" | "youtube.stop" | "youtube_stop" => {
            let status = val.get("status").and_then(Value::as_str).unwrap_or("");
            let action = val.get("action").and_then(Value::as_str).unwrap_or("");
            matches!(status, "stopped" | "paused")
                || matches!(action, "stop" | "pause")
                || val.get("stopped").and_then(Value::as_bool) == Some(true)
                || val.get("paused").and_then(Value::as_bool) == Some(true)
        }
        _ => false,
    }
}

/// Classify a settled batch of `(call_id, tool_name, output)` responses into one uniform reply plan:
/// - `Silent` iff every response is an explicit silent acknowledgement.
/// - `SoundLeadIn` iff the batch contains at least one playing Sound Pack and every other sibling
///   (if any) is strictly silent or a succeeded media-stop companion (`media.stop` / `music` pause/stop).
/// - `Continue` for every other case (queries, compound tool batches, solo media stop, misses, errors).
pub fn classify_tool_response_batch(answered: &[(String, String, Value)]) -> ToolReplyPlan {
    if answered.is_empty() {
        return ToolReplyPlan::Silent;
    }
    let mut sound_lead_in: Option<String> = None;
    let mut saw_media_stop_companion = false;
    for (_, name, val) in answered {
        if is_silent_tool_response_payload(val) {
            continue;
        }
        if let Some(lead) = extract_sound_lead_in_response(name, val) {
            sound_lead_in = Some(lead);
            continue;
        }
        if is_media_stop_companion_for_sound(name, val) {
            saw_media_stop_companion = true;
            continue;
        }
        return ToolReplyPlan::Continue;
    }
    match sound_lead_in {
        Some(text) => ToolReplyPlan::SoundLeadIn { text },
        None if saw_media_stop_companion => ToolReplyPlan::Continue,
        None => ToolReplyPlan::Silent,
    }
}

pub(crate) fn ensure_rustls_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

// ---------------------------------------------------------------------------
// ---------------------------------------------------------------------------
// Primary Backend: Pure-Rust `tokio-tungstenite` Gemini Live WebSocket
// ---------------------------------------------------------------------------
// Uses `v1beta` BidiGenerateContent with clean JSON wire serialization, includes `name`
// inside `toolResponse.functionResponses[]` alongside `id` & `response`, and explicitly
// parses `serverContent.interrupted == true` into `VoiceEvent::Interrupted`.

mod endpoint_io;
use endpoint_io::{EndpointIo, PendingAudio};

type VoiceTransport = MaybeTlsStream<tokio::net::TcpStream>;
type RawWs = tokio_tungstenite::WebSocketStream<EndpointIo<VoiceTransport>>;

const VOICE_WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HAPPY_EYEBALLS_DELAY: Duration = Duration::from_millis(250);

fn interleave_happy_eyeballs_addrs(
    addrs: Vec<std::net::SocketAddr>,
) -> Vec<std::net::SocketAddr> {
    let mut v6 = VecDeque::new();
    let mut v4 = VecDeque::new();
    for addr in addrs {
        if addr.is_ipv6() {
            v6.push_back(addr);
        } else {
            v4.push_back(addr);
        }
    }
    let mut ordered = Vec::with_capacity(v6.len() + v4.len());
    // RFC 8305: prefer IPv6 first, interleaving IPv4 fallback entries.
    while !v6.is_empty() || !v4.is_empty() {
        if let Some(a) = v6.pop_front() {
            ordered.push(a);
        }
        if let Some(a) = v4.pop_front() {
            ordered.push(a);
        }
    }
    ordered
}

async fn connect_happy_eyeballs_with<T, F, Fut>(
    addrs: Vec<std::net::SocketAddr>,
    timeout: Duration,
    stagger: Duration,
    connect: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: Fn(std::net::SocketAddr) -> Fut + Copy + Send + Sync + 'static,
    Fut: std::future::Future<Output = std::io::Result<T>> + Send + 'static,
{
    let ordered = interleave_happy_eyeballs_addrs(addrs);
    if ordered.is_empty() {
        return Err("DNS lookup returned no socket addresses".into());
    }
    let deadline = tokio::time::Instant::now() + timeout;
    let mut iter = ordered.into_iter();
    let mut in_flight = tokio::task::JoinSet::new();
    let mut last_err: Option<String> = None;

    if let Some(first) = iter.next() {
        in_flight.spawn(async move { connect(first).await });
    }

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            in_flight.abort_all();
            return Err(format!("TCP connect timed out after {}ms", timeout.as_millis()));
        }

        if iter.len() > 0 {
            let wait = remaining.min(stagger);
            tokio::select! {
                biased;
                joined = in_flight.join_next(), if !in_flight.is_empty() => {
                    match joined {
                        Some(Ok(Ok(stream))) => {
                            in_flight.abort_all();
                            return Ok(stream);
                        }
                        Some(Ok(Err(err))) => {
                            last_err = Some(err.to_string());
                            if let Some(next_addr) = iter.next() {
                                in_flight.spawn(async move { connect(next_addr).await });
                            }
                        }
                        Some(Err(join_err)) => {
                            last_err = Some(join_err.to_string());
                            if let Some(next_addr) = iter.next() {
                                in_flight.spawn(async move { connect(next_addr).await });
                            }
                        }
                        None => {
                            if let Some(next_addr) = iter.next() {
                                in_flight.spawn(async move { connect(next_addr).await });
                            }
                        }
                    }
                }
                _ = tokio::time::sleep(wait) => {
                    if tokio::time::Instant::now() >= deadline {
                        in_flight.abort_all();
                        return Err(format!("TCP connect timed out after {}ms", timeout.as_millis()));
                    }
                    if let Some(next_addr) = iter.next() {
                        in_flight.spawn(async move { connect(next_addr).await });
                    }
                }
            }
        } else {
            match tokio::time::timeout(remaining, in_flight.join_next()).await {
                Ok(Some(Ok(Ok(stream)))) => {
                    in_flight.abort_all();
                    return Ok(stream);
                }
                Ok(Some(Ok(Err(err)))) => {
                    last_err = Some(err.to_string());
                }
                Ok(Some(Err(join_err))) => {
                    last_err = Some(join_err.to_string());
                }
                Ok(None) => {
                    return Err(last_err.unwrap_or_else(|| "TCP connect failed".into()));
                }
                Err(_) => {
                    in_flight.abort_all();
                    return Err(format!("TCP connect timed out after {}ms", timeout.as_millis()));
                }
            }
        }
    }
}

/// RFC 8305 Happy Eyeballs TCP connect over pre-resolved (e.g. SSRF-pinned) socket
/// addresses: races the preferred family with a 250 ms stagger before launching the
/// fallback family, and enables `TCP_NODELAY` on the winning socket.
pub(crate) async fn connect_addrs_happy_eyeballs(
    addrs: Vec<std::net::SocketAddr>,
    timeout: Duration,
) -> Result<tokio::net::TcpStream, String> {
    let stream = connect_happy_eyeballs_with(
        addrs,
        timeout,
        HAPPY_EYEBALLS_DELAY,
        tokio::net::TcpStream::connect,
    )
    .await?;
    stream.set_nodelay(true).map_err(|err| err.to_string())?;
    Ok(stream)
}

/// RFC 8305 Happy Eyeballs TCP connect: resolves DNS, partitions IPv6 and IPv4
/// addresses, races the preferred family with a 250 ms stagger before launching
/// the fallback family, and enables `TCP_NODELAY` on the winning socket.
pub(crate) async fn connect_tcp_happy_eyeballs(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<tokio::net::TcpStream, String> {
    let deadline = tokio::time::Instant::now() + timeout;
    let clean_host = host.trim_start_matches('[').trim_end_matches(']');
    let addrs = if let Ok(ip) = clean_host.parse::<std::net::IpAddr>() {
        vec![std::net::SocketAddr::new(ip, port)]
    } else {
        tokio::time::timeout_at(deadline, tokio::net::lookup_host((clean_host, port)))
            .await
            .map_err(|_| format!("DNS lookup timed out after {}ms", timeout.as_millis()))?
            .map_err(|err| err.to_string())?
            .collect()
    };
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    connect_addrs_happy_eyeballs(addrs, remaining).await
}

async fn connect_voice_websocket(url: &str) -> Result<RawWs, String> {
    tokio::time::timeout(VOICE_WS_CONNECT_TIMEOUT, connect_voice_websocket_inner(url))
        .await
        .map_err(|_| {
            format!(
                "voice WebSocket connect timed out after {}s",
                VOICE_WS_CONNECT_TIMEOUT.as_secs()
            )
        })?
}

async fn connect_voice_websocket_inner(url: &str) -> Result<RawWs, String> {
    let request = url.into_client_request().map_err(|err| err.to_string())?;
    let uri = request.uri();
    let host = uri.host().ok_or("voice WebSocket URL has no host")?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let tls = match uri.scheme_str() {
        Some("ws") => false,
        Some("wss") => true,
        _ => return Err("unsupported voice WebSocket URL scheme".into()),
    };
    let port = uri.port_u16().unwrap_or(if tls { 443 } else { 80 });
    let tcp = connect_tcp_happy_eyeballs(host, port, VOICE_WS_CONNECT_TIMEOUT).await?;
    let stream = if tls {
        let name = rustls::pki_types::ServerName::try_from(host.to_owned())
            .map_err(|err| err.to_string())?;
        let connector = tokio_rustls::TlsConnector::from(shared_tls_config());
        MaybeTlsStream::Rustls(connector.connect(name, tcp).await.map_err(|err| err.to_string())?)
    } else {
        MaybeTlsStream::Plain(tcp)
    };
    client_async(request, EndpointIo::new(stream))
        .await
        .map(|(socket, _)| socket)
        .map_err(|err| err.to_string())
}

enum VoiceWireFrame {
    Plain(Message),
    Endpoint(EndpointFrame),
}

impl From<Message> for VoiceWireFrame {
    fn from(message: Message) -> Self {
        Self::Plain(message)
    }
}

enum EndpointPayload {
    Audio(Arc<std::sync::Mutex<PcmUplinkBatcher>>),
    End(String),
}

struct EndpointFrame {
    payload: EndpointPayload,
    authorize: Arc<VoiceFrameAuthorizer<'static>>,
    accepted: tokio::sync::oneshot::Sender<Result<bool, String>>,
}

/// Keeps authorization attached until the WebSocket can admit the endpoint. SplitSink itself
/// reserves a local slot before it checks the underlying writer's readiness.
struct VoiceWebSocket {
    socket: RawWs,
    endpoint: Option<EndpointFrame>,
}

impl VoiceWebSocket {
    fn poll_endpoint(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), WebSocketError>> {
        let Some(frame) = &self.endpoint else {
            return Poll::Ready(Ok(()));
        };
        if frame.accepted.is_closed() {
            self.endpoint = None;
            return Poll::Ready(Ok(()));
        }

        // Start with a clean frame boundary, then let the transport retain authorization
        // through encode, buffer, and every pending write before the first byte is accepted.
        ready!(Pin::new(&mut self.socket).poll_flush(cx))?;
        let frame = self.endpoint.take().expect("endpoint is pending");
        let (text, audio) = match frame.payload {
            EndpointPayload::Audio(uplink) => {
                let pcm = uplink.lock().unwrap().flush();
                let Some(pcm) = pcm else {
                    let _ = frame.accepted.send(Ok(true));
                    return Poll::Ready(Ok(()));
                };
                let audio = PendingAudio::new(pcm, uplink);
                (TungsteniteGeminiLiveSession::audio_payload(audio.samples()), Some(audio))
            }
            EndpointPayload::End(text) => (text, None),
        };
        self.socket.get_mut().guard_text_frame(
            text.len(),
            frame.authorize,
            frame.accepted,
            audio,
        );
        let sent = Pin::new(&mut self.socket).start_send(Message::Text(text.into()));
        if sent.is_err() {
            self.socket.get_mut().abort_frame();
        }
        Poll::Ready(sent)
    }
}

impl Stream for VoiceWebSocket {
    type Item = Result<Message, WebSocketError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.socket).poll_next(cx)
    }
}

impl Sink<VoiceWireFrame> for VoiceWebSocket {
    type Error = WebSocketError;

    fn poll_ready(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        ready!(self.poll_endpoint(cx))?;
        Pin::new(&mut self.socket).poll_ready(cx)
    }

    fn start_send(mut self: Pin<&mut Self>, frame: VoiceWireFrame) -> Result<(), Self::Error> {
        match frame {
            VoiceWireFrame::Plain(message) => Pin::new(&mut self.socket).start_send(message),
            VoiceWireFrame::Endpoint(frame) => {
                self.endpoint = Some(frame);
                Ok(())
            }
        }
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        ready!(self.poll_endpoint(cx))?;
        Pin::new(&mut self.socket).poll_flush(cx)
    }

    fn poll_close(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        self.endpoint = None;
        Pin::new(&mut self.socket).poll_close(cx)
    }
}

struct PendingToolResponseBatch {
    pending_ids: Vec<String>,
    responses: Vec<Value>,
}

/// Grace window after sending `toolResponse` during which a lagging pre-tool sub-turn
/// `turnComplete` is still absorbed. Once elapsed, a silent post-tool `turnComplete`
/// (0 audio chunks, e.g. `"stay silent"` receipts) is delivered instead of hanging for 25 s.
const TOOL_CALL_SUBTURN_COMPLETE_GRACE: Duration = Duration::from_millis(300);

pub struct TungsteniteGeminiLiveSession {
    system_instruction_sha256: String,
    sink: Mutex<futures_util::stream::SplitSink<VoiceWebSocket, VoiceWireFrame>>,
    source: Mutex<futures_util::stream::SplitStream<VoiceWebSocket>>,
    queue: Mutex<VecDeque<VoiceEvent>>,
    manual_vad: bool,
    suppress_tool_call_turn_complete: bool,
    pending_tool_turn_complete: AtomicBool,
    /// Set once a `toolResponse` frame went out after the latest `toolCall`. Only provider audio
    /// after that point (or expiry of `TOOL_CALL_SUBTURN_COMPLETE_GRACE` for silent post-tool
    /// completions) releases `pending_tool_turn_complete`; lagging pre-tool `outputTranscription`
    /// never does.
    tool_response_sent_since_call: AtomicBool,
    tool_response_sent_at: std::sync::Mutex<Option<std::time::Instant>>,
    pending_meta_asr_output: AtomicBool,
    connected: AtomicBool,
    uplink: Arc<std::sync::Mutex<PcmUplinkBatcher>>,
    /// Tracks multi-call `toolCall.functionCalls` batches so sibling tool responses flush in a
    /// single `toolResponse` WebSocket frame rather than triggering duplicate spoken replies.
    pending_tool_batches: std::sync::Mutex<Vec<PendingToolResponseBatch>>,
    /// Mirrors `VoiceToolCallIds` admission so previously-seen or over-length call IDs never
    /// enter a pending batch and strand valid siblings.
    admitted_batch_ids: std::sync::Mutex<VoiceToolCallIds>,
}

/// Whether a Gemini Live model accepts `generationConfig.thinkingConfig.thinkingBudget`.
///
/// Gemini 2.5 native-audio models accept `thinkingBudget` (default `0` to disable hidden
/// reasoning delay). Gemini 3.x Live models (`models/gemini-3.8-live`,
/// `models/gemini-3.1-flash-live-preview`) reject `thinkingBudget` with WS `1007`, and
/// standard `gemini-3.8-live` is already zero-thinking low-latency so `thinkingConfig`
/// must be omitted.
pub fn gemini_live_supports_thinking_budget(model: &str) -> bool {
    model.trim().to_ascii_lowercase().contains("gemini-2.5")
}

/// Whether `model` accepts `generationConfig.thinkingConfig.thinkingLevel` on Gemini Live `v1beta`.
///
/// Empirically verified on `models/gemini-4-live` with `"MINIMAL"`. `gemini-3*` models reject
/// `thinkingConfig` with WebSocket close `1007`, and `gemini-2.5*` uses `thinkingBudget`.
pub fn gemini_live_supports_thinking_level(model: &str) -> bool {
    model.trim().to_ascii_lowercase().contains("gemini-4")
}

/// Whether a Gemini Live model emits an intermediate `serverContent.turnComplete: true`
/// immediately after emitting `toolCall` (before receiving `toolResponse` and generating
/// its post-tool spoken reply).
///
/// Empirically confirmed on `models/gemini-3.8-live` and `models/gemini-4-live` (2 `turnComplete`
/// frames per tool turn: one for the tool-call sub-turn and one after the post-tool spoken reply),
/// whereas `gemini-2.5-*` emits only a single `turnComplete` at the very end.
pub fn gemini_live_emits_tool_call_turn_complete(model: &str) -> bool {
    !gemini_live_supports_thinking_budget(model)
}

/// Normalize a tool response payload for Gemini Live `toolResponse.functionResponses[].response`.
///
/// Gemini 3.8 Live rejects or re-sweeps empty `{}` / `null` tool responses unless explicit
/// status metadata is present. Preserves all caller fields while guaranteeing a non-empty
/// object with `status` and `retryable` populated.
pub fn normalize_gemini_live_tool_response(response: Value) -> Value {
    match response {
        Value::Object(mut map) => {
            if map.is_empty() {
                return json!({
                    "status": "ok",
                    "retryable": false,
                    "message": "Completed."
                });
            }
            if !map.contains_key("status") {
                let is_err = map.get("ok").and_then(Value::as_bool) == Some(false)
                    || map.get("error").is_some_and(|v| !v.is_null());
                map.insert("status".into(), json!(if is_err { "error" } else { "ok" }));
            }
            if !map.contains_key("retryable") {
                map.insert("retryable".into(), json!(false));
            }
            Value::Object(map)
        }
        Value::Null => json!({
            "status": "ok",
            "retryable": false,
            "message": "Completed."
        }),
        other => json!({
            "status": "ok",
            "retryable": false,
            "result": other
        }),
    }
}

/// Return the actual system instruction and optional per-connection history.
/// Unknown and older providers keep the complete instruction for protocol compatibility.
pub fn gemini_live_prompt_parts<'a>(model: &str, prompt: &'a str) -> (&'a str, Option<&'a str>) {
    match model.trim().trim_start_matches("models/") {
        "gemini-4-live" | "gemini-3.8-live" | "gemini-3.1-flash-live-preview" => {
            crate::prompt::split_static_and_dynamic_prompt(prompt)
        }
        _ => (prompt, None),
    }
}

/// Gemini Live `BidiGenerateContent` `setup` payload for the raw WebSocket backend.
/// Always requests session-resumption updates and sliding-window context compression;
/// resumes from `opts.resume_handle` when set.
pub fn build_gemini_live_setup(cfg: &VoiceSessionConfig, opts: &VoiceConnectOptions) -> Value {
    let func_decls: Vec<Value> = cfg
        .tools
        .iter()
        .map(|t| {
            let mut d = json!({ "name": t.name });
            if let Some(ref desc) = t.description {
                d["description"] = json!(desc);
            }
            if let Some(ref params) = t.parameters {
                d["parameters"] = params.clone();
            }
            d
        })
        .collect();

    let mut generation_config = json!({
        "responseModalities": ["AUDIO"],
        "speechConfig": {
            "voiceConfig": {
                "prebuiltVoiceConfig": { "voiceName": cfg.voice }
            }
        }
    });
    if let Some(budget) = opts.thinking_budget
        && gemini_live_supports_thinking_budget(&cfg.model)
    {
        generation_config["thinkingConfig"] = json!({ "thinkingBudget": budget });
    } else if let Some(ref level) = opts.thinking_level
        && !level.trim().is_empty()
        && gemini_live_supports_thinking_level(&cfg.model)
    {
        generation_config["thinkingConfig"] = json!({ "thinkingLevel": level.trim() });
    }

    let (instruction, context) = gemini_live_prompt_parts(&cfg.model, &cfg.system_instruction);
    let mut setup = json!({
        "model": cfg.model,
        "systemInstruction": {
            "parts": [{ "text": instruction }]
        },
        "generationConfig": generation_config,
        "contextWindowCompression": { "slidingWindow": {} },
        "tools": [{ "functionDeclarations": func_decls }],
        "inputAudioTranscription": {},
        "outputAudioTranscription": {},
        "sessionResumption": match opts.resume_handle.as_deref() {
            Some(h) => json!({ "handle": h }),
            None => json!({}),
        }
    });
    if context.is_some() && opts.resume_handle.is_none() {
        setup["historyConfig"] = json!({ "initialHistoryInClientContent": true });
    }
    if cfg.manual_vad {
        setup["realtimeInputConfig"] = json!({
            "automaticActivityDetection": { "disabled": true }
        });
    } else if let Some(ref vad) = opts.vad {
        setup["realtimeInputConfig"] = json!({
            "automaticActivityDetection": {
                "disabled": false,
                "startOfSpeechSensitivity": vad.start_of_speech_sensitivity,
                "endOfSpeechSensitivity": vad.end_of_speech_sensitivity,
                "prefixPaddingMs": vad.prefix_padding_ms,
                "silenceDurationMs": vad.silence_duration_ms,
            },
            "activityHandling": vad.activity_handling,
        });
    }
    setup
}

/// Process-wide cached `rustls::ClientConfig` with WebPKI roots and built-in TLS 1.3
/// session-ticket memory cache (`ClientSessionMemoryCache`).
///
/// Reusing one `ClientConfig` across voice turns avoids rebuilding 140+ trust anchors on
/// every wake and enables abbreviated TLS 1.3 session resumption on reconnects.
pub(crate) fn shared_tls_config() -> Arc<rustls::ClientConfig> {
    static TLS_CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    Arc::clone(TLS_CONFIG.get_or_init(|| {
        ensure_rustls_crypto_provider();
        let mut root_store = rustls::RootCertStore::empty();
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        Arc::new(
            rustls::ClientConfig::builder()
                .with_root_certificates(root_store)
                .with_no_client_auth(),
        )
    }))
}

/// Maximum time to wait for Gemini Live's `setupComplete` acknowledgement after sending `setup`.
const SETUP_COMPLETE_TIMEOUT: Duration = Duration::from_secs(10);

/// Parse Gemini Live `goAway.timeLeft` (e.g. `"120s"`, `"45.5s"`, `"500ms"`, or integer ms).
fn parse_go_away_time_left_ms(value: &Value) -> Option<u64> {
    if let Some(ms) = value.as_u64() {
        return Some(ms);
    }
    if let Some(secs) = value.as_f64() {
        return (secs >= 0.0).then(|| secs.round() as u64);
    }
    let raw = value.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(ms_str) = raw.strip_suffix("ms") {
        let ms = ms_str.trim().parse::<f64>().ok()?;
        return (ms >= 0.0).then(|| ms.round() as u64);
    }
    if let Some(sec_str) = raw.strip_suffix('s') {
        let secs = sec_str.trim().parse::<f64>().ok()?;
        return (secs >= 0.0).then(|| (secs * 1000.0).round() as u64);
    }
    raw.parse::<u64>().ok()
}

/// Strip `?key=...`, `&key=...`, and any literal secret substring from error strings.
fn redact_secret_from_error(msg: &str, secret: &str) -> String {
    let mut out = if !secret.is_empty() {
        msg.replace(secret, "[REDACTED]")
    } else {
        msg.to_string()
    };
    for prefix in ["?key=", "&key="] {
        let mut search_from = 0;
        while let Some(rel) = out[search_from..].find(prefix) {
            let val_start = search_from + rel + prefix.len();
            let val_end = out[val_start..]
                .find(|c: char| {
                    c == '&' || c.is_whitespace() || matches!(c, '"' | '\'' | ')' | '>')
                })
                .map(|i| val_start + i)
                .unwrap_or(out.len());
            out.replace_range(val_start..val_end, "[REDACTED]");
            search_from = val_start + "[REDACTED]".len();
        }
    }
    out
}

/// Narrow check for true credits/billing depletion (HTTP 402, payment required, depleted prepay
/// credits, or explicit insufficient-quota errors). Excludes auth errors (`401`/`403`/`api key`),
/// transient rate limits (`429`/`rate_limit_exceeded`/`resource_exhausted`), and bare `"402"`
/// digits so user-facing "credits depleted" banners never fire falsely.
pub fn is_billing_depleted_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let has_http_402 = tokens.iter().enumerate().any(|(i, &tok)| {
        if tok != "402" {
            return false;
        }
        let prev1 = i.checked_sub(1).and_then(|j| tokens.get(j)).copied();
        let prev2 = i.checked_sub(2).and_then(|j| tokens.get(j)).copied();
        let prev3 = i.checked_sub(3).and_then(|j| tokens.get(j)).copied();
        let next1 = tokens.get(i + 1).copied();
        let preceded_by_http_or_status = matches!(prev1, Some("http" | "status"))
            || matches!(
                (prev2, prev1),
                (Some("http"), Some("error" | "status" | "code" | "2" | "3"))
                    | (Some("status"), Some("code"))
            )
            || matches!(
                (prev3, prev2, prev1),
                (Some("http"), Some("1" | "2"), Some("0" | "1"))
            );
        preceded_by_http_or_status || matches!(next1, Some("payment"))
    });
    has_http_402
        || [
            "payment required",
            "payment_required",
            "prepay",
            "credits are depleted",
            "credits depleted",
            "credit balance",
            "out of credits",
            "billing_depleted",
            "insufficient_quota",
            "insufficient quota",
        ]
        .iter()
        .any(|&reason| lower.contains(reason))
}

/// A new socket cannot recover a billing, quota or authorization rejection.
pub fn is_billing_or_quota_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let has_http_auth_or_billing_code = tokens.iter().enumerate().any(|(i, &tok)| {
        if !matches!(tok, "401" | "402" | "403" | "429") {
            return false;
        }
        let prev1 = i.checked_sub(1).and_then(|j| tokens.get(j)).copied();
        let prev2 = i.checked_sub(2).and_then(|j| tokens.get(j)).copied();
        let prev3 = i.checked_sub(3).and_then(|j| tokens.get(j)).copied();
        let next1 = tokens.get(i + 1).copied();
        let preceded_by_http_or_status = matches!(prev1, Some("http" | "status"))
            || matches!(
                (prev2, prev1),
                (Some("http"), Some("error" | "status" | "code" | "2" | "3"))
                    | (Some("status"), Some("code"))
            )
            || matches!(
                (prev3, prev2, prev1),
                (Some("http"), Some("1" | "2"), Some("0" | "1"))
            );
        let followed_by_reason = matches!(
            (tok, next1),
            ("401", Some("unauthorized"))
                | ("402", Some("payment"))
                | ("403", Some("forbidden"))
                | ("429", Some("too" | "rate" | "quota" | "resource"))
        );
        preceded_by_http_or_status || followed_by_reason
    });
    has_http_auth_or_billing_code
        || [
            "prepay",
            "billing",
            "payment required",
            "exceeded your current quota",
            "resource_exhausted",
            "insufficient quota",
            "insufficient_quota",
            "quota exceeded",
            "rate_limit_exceeded",
            "api key",
            "permission_denied",
            "unauthenticated",
            "unauthorized",
        ]
        .iter()
        .any(|&reason| lower.contains(reason))
}

fn is_transient_ws_1011(msg: &str) -> bool {
    // Tungstenite reports "closed before setupComplete (1011:reason)". Only consider
    // the close code, not an unrelated ID or number embedded in the reason.
    let lower = msg.trim_start().to_ascii_lowercase();
    let code = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .find(|word| word.len() == 4 && word.bytes().all(|b| b.is_ascii_digit()));
    code == Some("1011")
        && (lower.starts_with("1011")
            || lower.contains("close")
            || lower.contains("ws")
            || lower.contains("websocket"))
        && !is_billing_or_quota_error(msg)
}

impl TungsteniteGeminiLiveSession {
    pub async fn connect(api_key: &str, cfg: VoiceSessionConfig) -> Result<Self, String> {
        Self::connect_with_options(api_key, cfg, VoiceConnectOptions::default()).await
    }

    /// Connect with uplink batching, cached TLS 1.3 session resumption, tuned VAD, and
    /// `setupComplete` verification before returning.
    pub async fn connect_with_options(
        api_key: &str,
        cfg: VoiceSessionConfig,
        opts: VoiceConnectOptions,
    ) -> Result<Self, String> {
        let url = format!(
            "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key={api_key}"
        );
        Self::connect_to_url_with_options(&url, api_key, cfg, opts).await
    }

    async fn connect_to_url_with_options(
        url: &str,
        secret_to_redact: &str,
        cfg: VoiceSessionConfig,
        opts: VoiceConnectOptions,
    ) -> Result<Self, String> {
        Self::connect_with_setup_retry(url, secret_to_redact, &cfg, &opts, None).await
    }

    // All fresh setup fallbacks share one retry. Direct transport callers only opt into
    // inline history, while the live turn also allows transient and VAD recovery.
    async fn connect_with_setup_retry(
        url: &str,
        secret: &str,
        cfg: &VoiceSessionConfig,
        opts: &VoiceConnectOptions,
        retry_backoff: Option<Duration>,
    ) -> Result<Self, String> {
        let mut setup = build_gemini_live_setup(cfg, opts);
        let error = match Self::connect_with_setup(url, secret, cfg, opts, &setup).await {
            Ok(session) => return Ok(session),
            Err(error) => error,
        };
        if opts.resume_handle.is_some() || is_billing_or_quota_error(&error) {
            return Err(error);
        }
        let lower_err = error.to_ascii_lowercase();
        let has_history = setup.get("historyConfig").is_some();
        let has_custom_vad = retry_backoff.is_some()
            && !cfg.manual_vad
            && opts.vad.is_some()
            && setup.get("realtimeInputConfig").is_some();
        let mentions_history =
            lower_err.contains("historyconfig") || lower_err.contains("history_config");
        let mentions_vad = lower_err.contains("realtimeinputconfig")
            || lower_err.contains("realtime_input_config")
            || lower_err.contains("automaticactivitydetection")
            || lower_err.contains("automatic_activity_detection")
            || lower_err.contains("activityhandling")
            || lower_err.contains("activity_handling")
            || lower_err
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|w| w == "vad");

        if let Some(backoff) = retry_backoff
            && is_transient_ws_1011(&error)
        {
            tracing::warn!(
                event = "voice_connect_retry_1011",
                "Retrying fresh voice setup"
            );
            tokio::time::sleep(backoff).await;
        } else if (error.contains("1007") && (has_history || has_custom_vad))
            || (has_history && mentions_history)
        {
            let strip_history = has_history && (mentions_history || !mentions_vad);
            let strip_vad = has_custom_vad && (mentions_vad || !mentions_history);
            if strip_history {
                tracing::warn!(
                    event = "voice_history_unsupported",
                    "Retrying with inline context"
                );
                setup.as_object_mut().unwrap().remove("historyConfig");
                setup["systemInstruction"]["parts"][0]["text"] = json!(cfg.system_instruction);
            }
            if strip_vad {
                tracing::warn!(
                    event = "voice_vad_unsupported",
                    "Retrying with server-default VAD"
                );
                setup.as_object_mut().unwrap().remove("realtimeInputConfig");
            }
            if !strip_history && !strip_vad {
                return Err(error);
            }
        } else {
            return Err(error);
        }
        Self::connect_with_setup(url, secret, cfg, opts, &setup).await
    }

    async fn connect_with_setup(
        url: &str,
        secret_to_redact: &str,
        cfg: &VoiceSessionConfig,
        opts: &VoiceConnectOptions,
        setup: &Value,
    ) -> Result<Self, String> {
        let ws = connect_voice_websocket(url).await
            .map_err(|e| {
                format!(
                    "tungstenite connect error: {}",
                    redact_secret_from_error(&e.to_string(), secret_to_redact)
                )
            })?;
        let (mut sink, mut source) = VoiceWebSocket { socket: ws, endpoint: None }.split();

        let setup_msg = json!({ "setup": setup }).to_string();
        sink.send(Message::Text(setup_msg.into()).into())
            .await
            .map_err(|e| {
                format!(
                    "tungstenite send setup: {}",
                    redact_secret_from_error(&e.to_string(), secret_to_redact)
                )
            })?;

        // Wait for `setupComplete` before exposing the session so:
        // 1. No `realtimeInput` audio is ever transmitted before the server finishes setup.
        // 2. Expired `sessionResumption.handle` rejections fail here so `connect_voice_session`
        //    automatically retries fresh instead of failing the live turn.
        // We queue `SessionReady` (and any piggybacked events) so callers still observe them.
        let mut initial_queue = VecDeque::new();
        let deadline = Instant::now() + SETUP_COMPLETE_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("tungstenite setupComplete timed out".into());
            }
            let frame = tokio::time::timeout(remaining, source.next())
                .await
                .map_err(|_| "tungstenite setupComplete timed out".to_string())?;
            let text = match frame {
                Some(Ok(Message::Text(t))) => t.to_string(),
                Some(Ok(Message::Binary(b))) => String::from_utf8(b.to_vec())
                    .map_err(|e| format!("invalid utf8 binary ws frame during setup: {e}"))?,
                Some(Ok(Message::Close(cf))) => {
                    let detail = cf
                        .map(|c| format!("{}:{}", u16::from(c.code), c.reason))
                        .unwrap_or_else(|| "close".into());
                    return Err(format!(
                        "tungstenite closed before setupComplete ({})",
                        redact_secret_from_error(&detail, secret_to_redact)
                    ));
                }
                Some(Ok(_)) => continue,
                Some(Err(e)) => {
                    return Err(format!(
                        "tungstenite recv error before setupComplete: {}",
                        redact_secret_from_error(&e.to_string(), secret_to_redact)
                    ));
                }
                None => return Err("tungstenite closed before setupComplete (eof)".into()),
            };
            let (parsed, _) = Self::parse_frame_with_meta(&text)?;
            let mut ready = false;
            for ev in parsed {
                match ev {
                    VoiceEvent::SessionReady => {
                        ready = true;
                        initial_queue.push_back(VoiceEvent::SessionReady);
                    }
                    VoiceEvent::Error(err) => {
                        return Err(format!(
                            "tungstenite setup error: {}",
                            redact_secret_from_error(&err, secret_to_redact)
                        ));
                    }
                    other => initial_queue.push_back(other),
                }
            }
            if ready {
                break;
            }
        }

        // With historyConfig enabled, turnComplete ends the initial history phase without
        // triggering a model reply. No microphone or tool input can race this first frame.
        if setup.get("historyConfig").is_some()
            && let (_, Some(context)) =
                gemini_live_prompt_parts(&cfg.model, &cfg.system_instruction)
        {
            let seed = json!({ "clientContent": {
                "turns": [{ "role": "user", "parts": [{ "text": context }] }],
                "turnComplete": true
            }});
            sink.send(Message::Text(seed.to_string().into()).into())
                .await
                .map_err(|_| "failed to seed initial voice context".to_string())?;
        }
        let mut admitted_ids = VoiceToolCallIds::default();
        let mut initial_batches = Vec::new();
        for ev in &initial_queue {
            if let VoiceEvent::ToolCall { call_id, .. } = ev
                && matches!(admitted_ids.accept(call_id), Ok(true))
            {
                initial_batches.push(call_id.clone());
            }
        }
        let pending_tool_batches = if initial_batches.len() >= 2 {
            let cap = initial_batches.len();
            vec![PendingToolResponseBatch {
                pending_ids: initial_batches,
                responses: Vec::with_capacity(cap),
            }]
        } else {
            Vec::new()
        };

        Ok(Self {
            system_instruction_sha256: crate::security::sha256_hex(
                setup["systemInstruction"]["parts"][0]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .as_bytes(),
            ),
            sink: Mutex::new(sink),
            source: Mutex::new(source),
            queue: Mutex::new(initial_queue),
            manual_vad: cfg.manual_vad,
            suppress_tool_call_turn_complete: gemini_live_emits_tool_call_turn_complete(&cfg.model),
            pending_tool_turn_complete: AtomicBool::new(false),
            tool_response_sent_since_call: AtomicBool::new(false),
            tool_response_sent_at: std::sync::Mutex::new(None),
            pending_meta_asr_output: AtomicBool::new(false),
            connected: AtomicBool::new(true),
            uplink: Arc::new(std::sync::Mutex::new(PcmUplinkBatcher::new(opts.uplink_batch_ms))),
            pending_tool_batches: std::sync::Mutex::new(pending_tool_batches),
            admitted_batch_ids: std::sync::Mutex::new(admitted_ids),
        })
    }

    fn audio_payload(pcm_bytes: &[u8]) -> String {
        const PREFIX: &str =
            r#"{"realtimeInput":{"audio":{"mimeType":"audio/pcm;rate=16000","data":""#;
        const SUFFIX: &str = r#""}}}"#;
        let b64_len = pcm_bytes.len().div_ceil(3) * 4;
        let mut payload = String::with_capacity(PREFIX.len() + b64_len + SUFFIX.len());
        payload.push_str(PREFIX);
        base64::engine::general_purpose::STANDARD.encode_string(pcm_bytes, &mut payload);
        payload.push_str(SUFFIX);
        payload
    }

    async fn send_audio_now(&self, pcm_bytes: &[u8]) -> Result<(), String> {
        self.send_text_frame(Self::audio_payload(pcm_bytes)).await
    }

    fn audio_end_payload(&self) -> Value {
        if self.manual_vad {
            json!({ "realtimeInput": { "activityEnd": {} } })
        } else {
            json!({ "realtimeInput": { "audioStreamEnd": true } })
        }
    }

    async fn send_video_jpeg_now(&self, jpeg_bytes: &[u8]) -> Result<(), String> {
        const MAX_VIDEO_JPEG_BYTES: usize = 192 * 1024;
        if jpeg_bytes.len() < 4 || jpeg_bytes[0] != 0xFF || jpeg_bytes[1] != 0xD8 {
            return Err("invalid JPEG camera frame".to_string());
        }
        if jpeg_bytes.len() > MAX_VIDEO_JPEG_BYTES {
            return Err(format!(
                "camera JPEG exceeds {MAX_VIDEO_JPEG_BYTES} byte cap ({} bytes)",
                jpeg_bytes.len()
            ));
        }
        const PREFIX: &str = r#"{"realtimeInput":{"video":{"mimeType":"image/jpeg","data":""#;
        const SUFFIX: &str = r#""}}}"#;
        let b64_len = jpeg_bytes.len().div_ceil(3) * 4;
        let mut payload = String::with_capacity(PREFIX.len() + b64_len + SUFFIX.len());
        payload.push_str(PREFIX);
        base64::engine::general_purpose::STANDARD.encode_string(jpeg_bytes, &mut payload);
        payload.push_str(SUFFIX);
        self.send_text_frame(payload).await
    }

    async fn send_text_frame(&self, text: String) -> Result<(), String> {
        let mut sink = self.sink.lock().await;
        sink.send(Message::Text(text.into()).into())
            .await
            .map_err(|e| format!("tungstenite send: {e}"))
    }

    async fn send_text_frame_guarded(
        &self,
        text: String,
        authorize_and_enqueue: &VoiceFrameAuthorizer<'_>,
    ) -> Result<bool, String> {
        let mut sink = self.sink.lock().await;
        std::future::poll_fn(|cx| std::pin::Pin::new(&mut *sink).poll_ready(cx))
            .await
            .map_err(|e| format!("tungstenite ready: {e}"))?;
        let mut payload = Some(Message::Text(text.into()));
        let enqueued = {
            let sink_ref = &mut *sink;
            let mut enqueue = || {
                let message = payload
                    .take()
                    .ok_or_else(|| "guarded voice payload already taken".to_string())?;
                Pin::new(&mut *sink_ref)
                    .start_send(message.into())
                    .map_err(|e| format!("tungstenite start_send: {e}"))
            };
            authorize_and_enqueue(&mut enqueue)?
        };
        if !enqueued {
            return Ok(false);
        }
        std::future::poll_fn(|cx| std::pin::Pin::new(&mut *sink).poll_flush(cx))
            .await
            .map_err(|e| format!("tungstenite flush: {e}"))?;
        Ok(true)
    }

    async fn send_endpoint_frame(
        &self,
        payload: EndpointPayload,
        authorize: Arc<VoiceFrameAuthorizer<'static>>,
    ) -> Result<bool, String> {
        let (accepted, result) = tokio::sync::oneshot::channel();
        self.sink
            .lock()
            .await
            .send(VoiceWireFrame::Endpoint(EndpointFrame {
                payload,
                authorize,
                accepted,
            }))
            .await
            .map_err(|e| format!("tungstenite endpoint send: {e}"))?;
        result.await.map_err(|e| format!("voice endpoint admission: {e}"))?
    }

    async fn send_json(&self, val: &Value) -> Result<(), String> {
        self.send_text_frame(val.to_string()).await
    }

    fn record_tool_call_batch(&self, events: &[VoiceEvent]) {
        let mut admitted = self.admitted_batch_ids.lock().unwrap();
        let mut ids = Vec::new();
        for ev in events {
            if let VoiceEvent::ToolCall { call_id, .. } = ev
                && matches!(admitted.accept(call_id), Ok(true))
            {
                ids.push(call_id.clone());
            }
        }
        drop(admitted);
        if ids.len() >= 2 {
            let cap = ids.len();
            self.pending_tool_batches
                .lock()
                .unwrap()
                .push(PendingToolResponseBatch {
                    pending_ids: ids,
                    responses: Vec::with_capacity(cap),
                });
        }
    }

    fn stage_tool_responses(&self, items: Vec<(String, String, Value)>) -> Vec<Value> {
        let mut ready = Vec::with_capacity(items.len());
        let mut batches = self.pending_tool_batches.lock().unwrap();
        for (call_id, name, response) in items {
            let payload = normalize_gemini_live_tool_response(response);
            let entry = json!({
                "id": call_id,
                "name": name,
                "response": payload
            });
            if let Some(pos) = batches
                .iter()
                .position(|b| b.pending_ids.iter().any(|id| id == &call_id))
            {
                batches[pos].pending_ids.retain(|id| id != &call_id);
                // WHY: Local audio/media playback already stopped synchronously during `media_stop`
                // execution before `send_tool_response_batch` is called. Flushing `media_stop`
                // ahead of sibling calls splits one multi-call turn (e.g. `[media_stop, clock_now]`)
                // into two wire `toolResponse` frames and provokes Gemini Live into repeating the
                // spoken confirmation twice (`duplicate_tts`). Always coalesce the full batch.
                batches[pos].responses.push(entry);
                if batches[pos].pending_ids.is_empty() {
                    ready.extend(batches.remove(pos).responses);
                }
            } else {
                ready.push(entry);
            }
        }
        ready
    }

    fn cancel_tool_call_batch_ids(&self, cancelled: &[String]) -> Vec<Vec<Value>> {
        let mut batches = self.pending_tool_batches.lock().unwrap();
        let mut ready = Vec::new();
        let mut idx = 0;
        while idx < batches.len() {
            batches[idx]
                .pending_ids
                .retain(|id| !cancelled.iter().any(|c| c == id));
            batches[idx].responses.retain(|resp| {
                resp.get("id")
                    .and_then(Value::as_str)
                    .is_none_or(|id| !cancelled.iter().any(|c| c == id))
            });
            if batches[idx].pending_ids.is_empty() {
                let done = batches.remove(idx);
                if !done.responses.is_empty() {
                    ready.push(done.responses);
                }
            } else {
                idx += 1;
            }
        }
        ready
    }

    /// Parse a single Gemini Live WebSocket JSON text frame into ordered [`VoiceEvent`]s.
    pub fn parse_frame(text: &str) -> Result<Vec<VoiceEvent>, String> {
        Self::parse_frame_with_meta(text).map(|(events, _)| events)
    }

    fn parse_frame_with_meta(text: &str) -> Result<(Vec<VoiceEvent>, bool), String> {
        let v: Value =
            serde_json::from_str(text).map_err(|e| format!("gemini json parse: {e}"))?;
        let mut events = Vec::new();
        let mut stripped_meta_asr_only = false;
        if v.get("setupComplete").is_some() {
            events.push(VoiceEvent::SessionReady);
        }
        if let Some(update) = v.get("sessionResumptionUpdate") {
            if update.get("resumable").and_then(Value::as_bool) == Some(false) {
                events.push(VoiceEvent::ResumeUnavailable);
            } else if let Some(event) =
                resume_event(update.get("newHandle").or_else(|| update.get("resumptionToken")))
            {
                events.push(event);
            }
        }
        // INVARIANT: Emit `UsageMetadata` BEFORE `Interrupted`, `TurnComplete`, or `ToolCall`
        // on the same frame so consumers absorb and flush the turn's token counts before
        // breaking out of a turn loop or starting the next tool-response forward pass.
        let mut usage_metadata = v
            .get("usageMetadata")
            .or_else(|| v.get("usage_metadata"))
            .and_then(crate::api_usage::TurnTokenUsage::from_gemini_usage_metadata);
        let va_type = v.pointer("/voiceActivity/type").and_then(Value::as_str);
        let speech_started = va_type == Some("ACTIVITY_START");
        let speech_ended = va_type == Some("ACTIVITY_END");
        if speech_started {
            events.push(VoiceEvent::InputSpeechStarted);
        }
        if let Some(sc) = v.get("serverContent") {
            if let Some(parts) = sc
                .get("modelTurn")
                .and_then(|m| m.get("parts"))
                .and_then(Value::as_array)
            {
                for part in parts {
                    if let Some(b64) = part
                        .get("inlineData")
                        .and_then(|d| d.get("data"))
                        .and_then(Value::as_str)
                        && let Ok(pcm) = base64::engine::general_purpose::STANDARD.decode(b64)
                    {
                        events.push(VoiceEvent::AudioPcm24k(pcm));
                    }
                    if let Some(t) = part.get("text").and_then(Value::as_str) {
                        events.push(VoiceEvent::TextDelta(t.to_string()));
                    }
                }
            }
            if let Some(t) = sc
                .get("outputTranscription")
                .and_then(|o| o.get("text"))
                .and_then(Value::as_str)
                && !t.is_empty()
            {
                let clean = sanitize_output_transcript_delta(t);
                if !clean.is_empty() {
                    events.push(VoiceEvent::OutputTranscript(clean));
                } else if !t.trim().is_empty() {
                    stripped_meta_asr_only = true;
                }
            }
            // The bridge clears the previous transcript on interruption. Keep same-frame
            // usage on the interrupted turn's side and same-frame input from the speaker
            // who just barged in on the new side of that boundary.
            let interrupted = sc.get("interrupted").and_then(Value::as_bool) == Some(true);
            if interrupted {
                if let Some(usage) = usage_metadata.take() {
                    events.push(VoiceEvent::UsageMetadata(usage));
                }
                events.push(VoiceEvent::Interrupted);
            }
            if let Some(t) = sc
                .get("inputTranscription")
                .and_then(|o| o.get("text"))
                .and_then(Value::as_str)
                && !t.is_empty()
            {
                events.push(VoiceEvent::InputTranscript(t.to_string()));
            }
            if sc.pointer("/inputTranscription/finished").and_then(Value::as_bool) == Some(true) {
                events.push(VoiceEvent::InputTranscriptComplete(None));
            }
            if speech_ended {
                events.push(VoiceEvent::InputSpeechEnded);
            }
            if !interrupted && sc.get("turnComplete").and_then(Value::as_bool) == Some(true) {
                if let Some(usage) = usage_metadata.take() {
                    events.push(VoiceEvent::UsageMetadata(usage));
                }
                events.push(VoiceEvent::TurnComplete);
            }
        } else if speech_ended {
            events.push(VoiceEvent::InputSpeechEnded);
        }
        if let Some(calls) = v
            .get("toolCall")
            .and_then(|tc| tc.get("functionCalls"))
            .and_then(Value::as_array)
        {
            if !calls.is_empty()
                && let Some(usage) = usage_metadata.take()
            {
                events.push(VoiceEvent::UsageMetadata(usage));
            }
            for call in calls {
                events.push(VoiceEvent::ToolCall {
                    call_id: call
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    name: call
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    arguments: call.get("args").cloned().unwrap_or_else(|| json!({})),
                });
            }
        }
        if let Some(ids) = v
            .get("toolCallCancellation")
            .and_then(|tc| tc.get("ids"))
            .and_then(Value::as_array)
        {
            let cancelled: Vec<String> = ids
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            if !cancelled.is_empty() {
                events.push(VoiceEvent::ToolCallCancelled(cancelled));
            }
        }
        if let Some(ga) = v.get("goAway") {
            let time_left_ms = ga
                .get("timeLeft")
                .or_else(|| ga.get("time_left"))
                .and_then(parse_go_away_time_left_ms);
            events.push(VoiceEvent::GoAway { time_left_ms });
        }
        if let Some(usage) = usage_metadata.take() {
            events.push(VoiceEvent::UsageMetadata(usage));
        }
        Ok((events, stripped_meta_asr_only))
    }
}

#[async_trait]
impl VoiceSession for TungsteniteGeminiLiveSession {
    fn backend_name(&self) -> &'static str {
        "tungstenite-gemini-live"
    }

    fn absorbs_tool_call_subturn_complete(&self) -> bool {
        self.suppress_tool_call_turn_complete
    }

    fn take_suppressed_meta_asr_output(&self) -> bool {
        self.pending_meta_asr_output.swap(false, Ordering::AcqRel)
    }

    async fn send_pcm16_16k(&self, pcm_bytes: &[u8]) -> Result<(), String> {
        let batch = self.uplink.lock().unwrap().push(pcm_bytes);
        match batch {
            Some(b) => self.send_audio_now(&b).await,
            None => Ok(()),
        }
    }

    async fn flush_pcm_uplink(&self) -> Result<(), String> {
        let rest = self.uplink.lock().unwrap().flush();
        if let Some(b) = rest {
            self.send_audio_now(&b).await?;
        }
        Ok(())
    }

    async fn commit_audio(&self) -> Result<(), String> {
        let rest = self.uplink.lock().unwrap().flush();
        if let Some(b) = rest {
            self.send_audio_now(&b).await?;
        }
        self.send_json(&self.audio_end_payload()).await
    }

    async fn commit_audio_guarded(
        &self,
        authorize: Arc<VoiceFrameAuthorizer<'static>>,
    ) -> Result<bool, String> {
        let has_audio = self.uplink.lock().unwrap().buf.len() >= 2;
        if has_audio {
            if !self
                .send_endpoint_frame(
                    EndpointPayload::Audio(self.uplink.clone()),
                    authorize.clone(),
                )
                .await?
            {
                return Ok(false);
            }
        }
        let endpoint = self.audio_end_payload().to_string();
        self.send_endpoint_frame(EndpointPayload::End(endpoint), authorize).await
    }

    async fn send_text(&self, text: &str) -> Result<(), String> {
        self.send_json(&json!({
            "clientContent": {
                "turns": [{
                    "role": "user",
                    "parts": [{ "text": text }]
                }],
                "turnComplete": true
            }
        }))
        .await
    }

    async fn send_video_jpeg(&self, jpeg_bytes: &[u8]) -> Result<(), String> {
        self.send_video_jpeg_now(jpeg_bytes).await
    }

    async fn send_silent_context(&self, text: &str) -> Result<(), String> {
        let _ = self
            .send_silent_context_guarded(
                text,
                &|enqueue: &mut (dyn FnMut() -> Result<(), String> + '_)| {
                    enqueue()?;
                    Ok(true)
                },
            )
            .await?;
        Ok(())
    }

    async fn send_silent_context_guarded(
        &self,
        text: &str,
        authorize_and_enqueue: &(dyn for<'a> Fn(
            &'a mut (dyn FnMut() -> Result<(), String> + 'a),
        ) -> Result<bool, String>
              + Send
              + Sync),
    ) -> Result<bool, String> {
        let clean = crate::policy::sanitize_text(text.trim(), 1024);
        if clean.is_empty() {
            return Ok(false);
        }
        let payload = json!({
            "clientContent": {
                "turns": [{
                    "role": "user",
                    "parts": [{ "text": format!("[Live screen update] {clean}") }]
                }],
                "turnComplete": false
            }
        })
        .to_string();
        self.send_text_frame_guarded(payload, authorize_and_enqueue)
            .await
    }

    async fn send_non_personal_screen_frame(
        &self,
        jpeg_bytes: &[u8],
        caption: &str,
    ) -> Result<(), String> {
        let _ = self
            .send_non_personal_screen_frame_guarded(
                jpeg_bytes,
                caption,
                &|enqueue: &mut (dyn FnMut() -> Result<(), String> + '_)| {
                    enqueue()?;
                    Ok(true)
                },
            )
            .await?;
        Ok(())
    }

    async fn send_non_personal_screen_frame_guarded(
        &self,
        jpeg_bytes: &[u8],
        caption: &str,
        authorize_and_enqueue: &(dyn for<'a> Fn(
            &'a mut (dyn FnMut() -> Result<(), String> + 'a),
        ) -> Result<bool, String>
              + Send
              + Sync),
    ) -> Result<bool, String> {
        crate::policy::validate_non_personal_screen_eye_jpeg(jpeg_bytes)?;
        let clean_caption = crate::policy::sanitize_text(caption.trim(), 256);
        let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg_bytes);
        let mut parts = Vec::with_capacity(2);
        if !clean_caption.is_empty() {
            parts.push(json!({ "text": format!("[Non-personal screen visual] (silent background reference only; answer only if the user asks about the screen) {clean_caption}") }));
        }
        parts.push(json!({
            "inlineData": {
                "mimeType": "image/jpeg",
                "data": b64
            }
        }));
        let payload = json!({
            "clientContent": {
                "turns": [{
                    "role": "user",
                    "parts": parts
                }],
                "turnComplete": false
            }
        })
        .to_string();
        let mut sink = self.sink.lock().await;
        std::future::poll_fn(|cx| std::pin::Pin::new(&mut *sink).poll_ready(cx))
            .await
            .map_err(|e| format!("tungstenite ready: {e}"))?;
        let mut payload_opt = Some(Message::Text(payload.into()));
        let enqueued = {
            let sink_ref = &mut *sink;
            let mut enqueue = || {
                let msg = payload_opt
                    .take()
                    .ok_or_else(|| "screen eye payload already taken".to_string())?;
                std::pin::Pin::new(&mut *sink_ref)
                    .start_send(msg.into())
                    .map_err(|e| format!("tungstenite start_send: {e}"))
            };
            authorize_and_enqueue(&mut enqueue)?
        };
        if !enqueued {
            return Ok(false);
        }
        std::future::poll_fn(|cx| std::pin::Pin::new(&mut *sink).poll_flush(cx))
            .await
            .map_err(|e| format!("tungstenite flush: {e}"))?;
        Ok(true)
    }

    async fn send_tool_response(
        &self,
        call_id: &str,
        name: &str,
        response: Value,
    ) -> Result<(), String> {
        self.send_tool_response_batch(vec![(call_id.to_string(), name.to_string(), response)])
            .await
    }

    async fn send_tool_response_batch(
        &self,
        responses: Vec<(String, String, Value)>,
    ) -> Result<(), String> {
        if responses.is_empty() {
            return Ok(());
        }
        let ready = self.stage_tool_responses(responses);
        if !ready.is_empty() {
            self.send_json(&json!({
                "toolResponse": {
                    "functionResponses": ready
                }
            }))
            .await?;
            *self.tool_response_sent_at.lock().unwrap() = Some(std::time::Instant::now());
            self.tool_response_sent_since_call.store(true, Ordering::Release);
        }
        Ok(())
    }

    async fn settle_tool_call_batch(&self, call_ids: &[String]) -> Result<(), String> {
        for responses in self.cancel_tool_call_batch_ids(call_ids) {
            self.send_json(&json!({
                "toolResponse": {
                    "functionResponses": responses
                }
            }))
            .await?;
            *self.tool_response_sent_at.lock().unwrap() = Some(std::time::Instant::now());
            self.tool_response_sent_since_call.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn has_pending_batch_siblings(&self, call_ids: &[&str]) -> bool {
        let batches = self.pending_tool_batches.lock().unwrap();
        batches.iter().any(|b| {
            let intersects = b
                .pending_ids
                .iter()
                .any(|id| call_ids.iter().any(|c| *c == id.as_str()));
            intersects
                && b.pending_ids
                    .iter()
                    .any(|id| !call_ids.iter().any(|c| *c == id.as_str()))
        })
    }

    async fn announce(&self, phrase: &str) -> Result<bool, String> {
        let Some(request) = say_exactly(phrase) else {
            return Ok(false);
        };
        self.send_text(&request).await?;
        Ok(true)
    }

    async fn interrupt(&self) -> Result<(), String> {
        if self.manual_vad {
            self.send_json(&json!({ "realtimeInput": { "activityStart": {} } }))
                .await
        } else {
            // Send a brief user audio burst or clientContent turn to interrupt server-VAD output.
            Ok(())
        }
    }

    async fn next_event(&self, timeout: Duration) -> Result<Option<VoiceEvent>, String> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(evt) = self.queue.lock().await.pop_front() {
                match &evt {
                    VoiceEvent::ToolCall { .. } if self.suppress_tool_call_turn_complete => {
                        self.pending_tool_turn_complete.store(true, Ordering::Release);
                        self.tool_response_sent_since_call.store(false, Ordering::Release);
                        *self.tool_response_sent_at.lock().unwrap() = None;
                    }
                    // WHY: transcription lags audio, so a pre-tool lead-in's `outputTranscription`
                    // (or its tail audio) can land after `toolCall`. Clearing on it leaked the
                    // sub-turn `turnComplete`, rotated `provider_turn`, and the real post-tool
                    // reply then played as an unprompted second turn.
                    VoiceEvent::AudioPcm24k(_)
                        if self.tool_response_sent_since_call.load(Ordering::Acquire) =>
                    {
                        self.pending_tool_turn_complete.store(false, Ordering::Release);
                    }
                    VoiceEvent::ToolCallCancelled(_) => {
                        self.pending_tool_turn_complete.store(false, Ordering::Release);
                        self.tool_response_sent_since_call.store(false, Ordering::Release);
                        *self.tool_response_sent_at.lock().unwrap() = None;
                    }
                    VoiceEvent::Interrupted => {
                        self.pending_tool_turn_complete.store(false, Ordering::Release);
                        self.tool_response_sent_since_call.store(false, Ordering::Release);
                        *self.tool_response_sent_at.lock().unwrap() = None;
                        self.pending_tool_batches.lock().unwrap().clear();
                    }
                    VoiceEvent::TurnComplete
                        if self.pending_tool_turn_complete.swap(false, Ordering::AcqRel) =>
                    {
                        // Gemini 3.x/4.x Live emits a sub-turn `turnComplete` right after `toolCall`
                        // before generating its post-`toolResponse` reply; absorb it while no
                        // `toolResponse` went out yet or inside the brief post-send race window so
                        // callers only observe the true end of the turn. After that window, a
                        // silent post-tool `turnComplete` (e.g. `"stay silent"` receipt with 0 PCM)
                        // must be delivered rather than swallowed into a 25 s timeout.
                        let post_response_expired =
                            self.tool_response_sent_since_call.load(Ordering::Acquire)
                                && self
                                    .tool_response_sent_at
                                    .lock()
                                    .unwrap()
                                    .is_some_and(|sent| sent.elapsed() >= TOOL_CALL_SUBTURN_COMPLETE_GRACE);
                        if !post_response_expired {
                            continue;
                        }
                    }
                    _ => {}
                }
                return Ok(Some(evt));
            }
            let mut src = self.source.lock().await;
            let frame = tokio::time::timeout_at(deadline, src.next())
                .await
                .map_err(|_| "tungstenite next_event timed out".to_string())?;
            match frame {
                Some(Ok(Message::Text(t))) => {
                    let (parsed, meta_asr_only) = Self::parse_frame_with_meta(&t)?;
                    if meta_asr_only {
                        self.pending_meta_asr_output.store(true, Ordering::Release);
                    }
                    self.record_tool_call_batch(&parsed);
                    let mut q = self.queue.lock().await;
                    for e in parsed {
                        q.push_back(e);
                    }
                }
                Some(Ok(Message::Binary(b))) => {
                    let t = String::from_utf8(b.to_vec())
                        .map_err(|e| format!("invalid utf8 binary ws frame: {e}"))?;
                    let (parsed, meta_asr_only) = Self::parse_frame_with_meta(&t)?;
                    if meta_asr_only {
                        self.pending_meta_asr_output.store(true, Ordering::Release);
                    }
                    self.record_tool_call_batch(&parsed);
                    let mut q = self.queue.lock().await;
                    for e in parsed {
                        q.push_back(e);
                    }
                }
                Some(Ok(Message::Close(cf))) => {
                    self.connected.store(false, Ordering::SeqCst);
                    let detail = cf
                        .map(|c| format!("{}:{}", u16::from(c.code), c.reason))
                        .unwrap_or_else(|| "close".into());
                    return Err(format!("tungstenite server closed ws ({detail})"));
                }
                Some(Ok(_)) => continue,
                Some(Err(e)) => {
                    self.connected.store(false, Ordering::SeqCst);
                    return Err(format!("tungstenite recv error: {e}"));
                }
                None => {
                    self.connected.store(false, Ordering::SeqCst);
                    return Ok(None);
                }
            }
        }
    }

    async fn close(&self) -> Result<(), String> {
        self.connected.store(false, Ordering::SeqCst);
        self.pending_tool_batches.lock().unwrap().clear();
        let mut sink = self.sink.lock().await;
        let _ = sink.send(Message::Close(None).into()).await;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Connect helper: primary `TungsteniteGeminiLiveSession`, `adk-realtime` fallback, optional resumption
// ---------------------------------------------------------------------------

/// A connected voice session plus how it was obtained.
pub struct ConnectedVoiceSession {
    /// Hash the transmitted instruction even when setup falls back to inline history.
    pub system_instruction_sha256: String,
    pub session: Arc<dyn VoiceSession>,
    /// [`VoiceSession::backend_name`] of the session in use.
    pub backend: &'static str,
    /// Whether a resumption handle was offered in `setup` (the server may still start fresh).
    pub resumed: bool,
    /// When a resumption handle was supplied (`opts.resume_handle.is_some()`) but the resumed
    /// connect failed and recovered via a fresh session, records the redacted failure reason
    /// so voice trace logs can diagnose context resets.
    pub resume_fallback_reason: Option<String>,
    /// Why the primary `TungsteniteGeminiLiveSession` backend failed, when the fallback is in use.
    pub primary_error: Option<String>,
}

fn resume_event(value: Option<&Value>) -> Option<VoiceEvent> {
    let handle = value?.as_str()?;
    (!handle.trim().is_empty()).then(|| VoiceEvent::ResumeToken(handle.to_owned()))
}

/// Connect a Gemini Live session with uplink batching, thinking budget and optional resumption.
///
/// Warm/resumed turns: pass `VoiceConnectOptions::default().with_resume_handle(
/// runtime.ctx.sessions.resume_token())` and store every [`VoiceEvent::ResumeToken`] with
/// `SessionManager::set_resume_token`. A rejected handle falls back to fresh setup, which can
/// retry once before admitting audio. Billing, quota and authorization failures are terminal.
pub async fn connect_voice_session(
    api_key: &str,
    cfg: VoiceSessionConfig,
    opts: VoiceConnectOptions,
) -> Result<ConnectedVoiceSession, String> {
    let url = format!(
        "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key={api_key}"
    );
    connect_voice_session_to_url(&url, api_key, cfg, opts).await
}

async fn connect_voice_session_to_url(
    url: &str,
    api_key: &str,
    cfg: VoiceSessionConfig,
    opts: VoiceConnectOptions,
) -> Result<ConnectedVoiceSession, String> {
    connect_voice_session_with_backoff(url, api_key, cfg, opts, Duration::from_millis(250)).await
}

async fn connect_voice_session_with_backoff(
    url: &str,
    api_key: &str,
    cfg: VoiceSessionConfig,
    mut opts: VoiceConnectOptions,
    retry_backoff: Duration,
) -> Result<ConnectedVoiceSession, String> {
    let mut resume_fallback_reason = None;
    let primary = TungsteniteGeminiLiveSession::connect_with_setup_retry(
        url,
        api_key,
        &cfg,
        &opts,
        Some(retry_backoff),
    )
    .await;
    let session = match primary {
        Err(error) if opts.resume_handle.is_some() && !is_billing_or_quota_error(&error) => {
            tracing::warn!(
                event = "voice_resume_failed",
                "Retrying without the resume handle"
            );
            resume_fallback_reason = Some(redact_secret_from_error(&error, api_key));
            opts.resume_handle = None;
            TungsteniteGeminiLiveSession::connect_with_setup_retry(
                url,
                api_key,
                &cfg,
                &opts,
                Some(retry_backoff),
            )
            .await
        }
        result => result,
    }
    // Classify the terminal attempt. An earlier rejected resume handle may carry a different code.
    .map_err(|error| format!("voice connect failed: {error}"))?;
    Ok(ConnectedVoiceSession {
        system_instruction_sha256: session.system_instruction_sha256.clone(),
        backend: session.backend_name(),
        session: Arc::new(session),
        resumed: opts.resume_handle.is_some(),
        resume_fallback_reason,
        primary_error: None,
    })
}

// ---------------------------------------------------------------------------
// Silent PCM/WAV analysis helpers & Bounded Live Spike Runner
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WavStats {
    pub path: String,
    pub sample_rate: u32,
    pub sample_count: usize,
    pub duration_ms: u64,
    pub rms: f64,
    pub peak: i16,
    pub bytes: usize,
}

/// Inspect PCM16 little-endian bytes and write a standard WAV file to disk (100% silent).
pub fn write_and_analyze_pcm16_wav(
    path: &Path,
    pcm_le_bytes: &[u8],
    sample_rate: u32,
) -> Result<WavStats, String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create wav out dir: {e}"))?;
    }
    let sample_count = pcm_le_bytes.len() / 2;
    let mut samples = Vec::with_capacity(sample_count);
    let mut sum_sq = 0.0f64;
    let mut peak = 0i32;
    for chunk in pcm_le_bytes.chunks_exact(2) {
        let s = i16::from_le_bytes([chunk[0], chunk[1]]);
        samples.push(s);
        let f = s as f64 / 32768.0;
        sum_sq += f * f;
        peak = peak.max((s as i32).abs());
    }
    let rms = if sample_count > 0 {
        (sum_sq / sample_count as f64).sqrt()
    } else {
        0.0
    };
    let duration_ms = (sample_count as u64 * 1000) / sample_rate.max(1) as u64;
    let wav_bytes = encode_pcm16_wav(&samples, sample_rate, 1);
    std::fs::write(path, &wav_bytes).map_err(|e| format!("write wav {}: {e}", path.display()))?;
    Ok(WavStats {
        path: path.display().to_string(),
        sample_rate,
        sample_count,
        duration_ms,
        rms,
        peak: peak.min(i16::MAX as i32) as i16,
        bytes: wav_bytes.len(),
    })
}

/// Generate a synthetic 16 kHz mono PCM16 audio fixture (gentle speech-band modulated tone)
/// for verifying bidirectional PCM framing without any microphone or speaker hardware.
pub fn synthesize_16k_pcm_fixture(duration_ms: u32) -> Vec<u8> {
    let n = (16_000u64 * duration_ms as u64 / 1000) as usize;
    let mut out = Vec::with_capacity(n * 2);
    for i in 0..n {
        let t = i as f32 / 16_000.0;
        let env = (2.0 * std::f32::consts::PI * 3.0 * t).sin().abs();
        let tone = (2.0 * std::f32::consts::PI * 240.0 * t).sin() * 0.5
            + (2.0 * std::f32::consts::PI * 480.0 * t).sin() * 0.3;
        let s = (tone * env * 6000.0) as i16;
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpikeTurnReport {
    pub name: String,
    pub language: String,
    pub prompt: String,
    pub ws_ready_ms: u64,
    pub tool_call_ms: Option<u64>,
    pub tool_done_ms: Option<u64>,
    pub first_audio_ms: Option<u64>,
    pub total_ms: u64,
    pub tool_calls: Vec<Value>,
    pub transcript: String,
    pub wav: Option<WavStats>,
    pub passed: bool,
    pub notes: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveSpikeReport {
    pub model: String,
    pub primary_backend: String,
    pub adk_realtime_direct_ok: bool,
    pub adk_realtime_blocker: Option<String>,
    pub active_backend: String,
    pub api_sessions_opened: u32,
    pub api_turns_sent: u32,
    pub audio_in_bytes: usize,
    pub audio_out_bytes: usize,
    pub audio_in_secs: f64,
    pub audio_out_secs: f64,
    pub estimated_cost_usd: f64,
    pub turns: Vec<SpikeTurnReport>,
    pub barge_in_dropped_chunks: u64,
    pub barge_in_passed: bool,
}

/// Build Gemini/OpenAI Realtime `ToolDefinition` declarations for EVERY granular tool permitted
/// for `CallerPrincipal::FamilyVoice` in `runtime`, mapping dotted canonical tool names
/// (e.g. `character.list` -> `character_list`, `sounds.search` -> `sounds_search`).
pub fn granular_voice_tool_definitions(runtime: &QuackRuntime) -> Vec<ToolDefinition> {
    runtime
        .list_tools(CallerPrincipal::FamilyVoice)
        .into_iter()
        .map(|t| {
            let wire_name = t.name().replace('.', "_");
            let mut def = ToolDefinition::new(wire_name).with_description(t.description());
            if let Some(schema) = t.parameters_schema() {
                def = def.with_parameters(schema);
            }
            def
        })
        .collect()
}

/// Build the consolidated ~18-tool `VoiceFacade` declarations for `CallerPrincipal::FamilyVoice`
/// (`<= 6500` schema bytes, mapped onto canonical `QuackRuntime` tools by `voice_facade`).
pub fn voice_tool_definitions(runtime: &QuackRuntime) -> Vec<ToolDefinition> {
    crate::voice_facade::voice_facade_tool_definitions(runtime)
}

fn spike_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition::new("sounds_play")
            .with_description("Play a sound effect and picture for an animal, vehicle, or object (maps to sounds.play).")
            .with_parameters(json!({
                "type": "object",
                "properties": {
                    "subject": { "type": "string", "description": "Subject name in English, e.g. duck, dump truck, lion." }
                },
                "required": ["subject"]
            })),
        ToolDefinition::new("home_set")
            .with_description("Control an allowlisted home light or device (maps to home.set).")
            .with_parameters(json!({
                "type": "object",
                "properties": {
                    "entity_id": { "type": "string", "description": "Entity ID, e.g. light.kitchen." },
                    "action": { "type": "string", "enum": ["on", "off"] }
                },
                "required": ["entity_id", "action"]
            })),
        ToolDefinition::new("timer_set")
            .with_description("Set a local on-device kitchen timer in seconds (maps to timer.set).")
            .with_parameters(json!({
                "type": "object",
                "properties": {
                    "duration_secs": { "type": "integer", "description": "Duration in seconds (e.g. 180 for 3 minutes)." },
                    "label": { "type": "string", "description": "Optional timer label." }
                },
                "required": ["duration_secs"]
            })),
    ]
}

fn spike_system_instruction() -> String {
    "\
You are Quack, a concise multilingual smart-display voice assistant speaking English, Hebrew, and Russian.\n\
Always call the appropriate declared tool immediately instead of only describing the action:\n\
- For animal/object sounds (e.g. 'What sound does a duck make?'), call `sounds_play` with `subject: \"duck\"`.\n\
- For kitchen light control (e.g. Hebrew 'כבה את האור במטבח'), call `home_set` with `entity_id: \"light.kitchen\"` and `action: \"off\"`.\n\
- For timers (e.g. Russian 'Поставь таймер на три минуты'), call `timer_set` with `duration_secs: 180`.\n\
After receiving the tool response, reply in 1 very short spoken sentence in the user's language.\n"
        .to_string()
}

/// Run the bounded, silent Gemini Live validation spike (4 checks in 1 session, fallback if needed).
pub async fn run_live_spike(
    api_key: &str,
    model: &str,
    out_dir: &Path,
) -> Result<LiveSpikeReport, String> {
    std::fs::create_dir_all(out_dir).map_err(|e| format!("create out_dir: {e}"))?;

    // Set up an isolated runtime with MockHomeAdapter (NEVER touches real HA!).
    let rt_dir = out_dir.join("runtime_state");
    let mut rt_cfg = QuackRuntimeConfig::new(&rt_dir);
    rt_cfg.home_adapter = Some(Arc::new(MockHomeAdapter::sample_household()));
    rt_cfg.safety.allowed_ha_entities = ["light.kitchen"].into_iter().map(String::from).collect();
    let runtime = QuackRuntime::new(rt_cfg)?;

    let session_cfg = VoiceSessionConfig {
        model: model.to_string(),
        system_instruction: spike_system_instruction(),
        voice: "Kore".to_string(),
        tools: spike_tool_definitions(),
        manual_vad: false,
    };

    let mut sessions_opened = 0u32;
    let mut turns_sent = 0u32;
    let mut total_in_bytes = 0usize;
    let mut total_out_bytes = 0usize;

    let (turns, barge_in_dropped, barge_in_passed) = execute_four_checks_with_backend(
        "tungstenite-gemini-live",
        api_key,
        session_cfg,
        &runtime,
        out_dir,
        &mut sessions_opened,
        &mut turns_sent,
        &mut total_in_bytes,
        &mut total_out_bytes,
    )
    .await?;
    let primary_backend = "tungstenite-gemini-live".to_string();
    let adk_direct_ok = false;
    let adk_blocker = None;
    let active_backend = "tungstenite-gemini-live".to_string();

    // Rough conservative cost estimate for Gemini 2.5 Flash Native Audio Live:
    // ~25 tokens/sec audio input ($3/1M) + ~25 tokens/sec audio output ($12/1M) + small text overhead.
    let audio_in_secs = total_in_bytes as f64 / 32_000.0;
    let audio_out_secs = total_out_bytes as f64 / 48_000.0;
    let est_in_tokens = audio_in_secs * 32.0 + 400.0 * turns_sent as f64;
    let est_out_tokens = audio_out_secs * 32.0 + 100.0 * turns_sent as f64;
    let estimated_cost_usd = (est_in_tokens / 1_000_000.0) * 3.0 + (est_out_tokens / 1_000_000.0) * 12.0;

    Ok(LiveSpikeReport {
        model: model.to_string(),
        primary_backend,
        adk_realtime_direct_ok: adk_direct_ok,
        adk_realtime_blocker: adk_blocker,
        active_backend,
        api_sessions_opened: sessions_opened,
        api_turns_sent: turns_sent,
        audio_in_bytes: total_in_bytes,
        audio_out_bytes: total_out_bytes,
        audio_in_secs,
        audio_out_secs,
        estimated_cost_usd,
        turns,
        barge_in_dropped_chunks: barge_in_dropped,
        barge_in_passed,
    })
}

#[allow(clippy::too_many_arguments)]
async fn execute_four_checks_with_backend(
    backend_kind: &str,
    api_key: &str,
    cfg: VoiceSessionConfig,
    runtime: &Arc<QuackRuntime>,
    out_dir: &Path,
    sessions_opened: &mut u32,
    turns_sent: &mut u32,
    total_in_bytes: &mut usize,
    total_out_bytes: &mut usize,
) -> Result<(Vec<SpikeTurnReport>, u64, bool), String> {
    let connect_start = Instant::now();
    let _ = backend_kind;
    let session: Box<dyn VoiceSession> =
        Box::new(TungsteniteGeminiLiveSession::connect(api_key, cfg).await?);
    *sessions_opened += 1;

    // Wait for SessionReady (`setupComplete`).
    loop {
        match session.next_event(Duration::from_secs(15)).await? {
            Some(VoiceEvent::SessionReady) => break,
            Some(VoiceEvent::Error(e)) => return Err(format!("setup error: {e}")),
            Some(_) => continue,
            None => return Err("closed before setupComplete".into()),
        }
    }
    let ws_ready_ms = connect_start.elapsed().as_millis() as u64;

    let mut turn_reports = Vec::new();

    // Check (a) + (b): Bidirectional 16kHz PCM16 audio frames + English "What sound does a duck make?"
    // -> expects `sounds_play(subject="duck")` tool call + tool response + 24kHz PCM16 audio reply.
    let pcm_fixture = synthesize_16k_pcm_fixture(320); // 320ms @ 16kHz = 10,240 bytes
    let fixture_path = out_dir.join("input_fixture_16k.wav");
    let _ = write_and_analyze_pcm16_wav(&fixture_path, &pcm_fixture, 16_000);
    for chunk in pcm_fixture.chunks(1280) {
        session.send_pcm16_16k(chunk).await?;
    }
    session.commit_audio().await?;
    *total_in_bytes += pcm_fixture.len();

    let mut seen_tool_calls = VoiceToolCallIds::default();
    let t_en = run_single_live_turn(
        session.as_ref(),
        &mut seen_tool_calls,
        runtime,
        "en_duck_pcm_and_tool",
        "en",
        "What sound does a duck make?",
        Some("sounds.play"),
        ws_ready_ms,
        &out_dir.join("turn1_en_duck_24k.wav"),
        turns_sent,
        total_out_bytes,
    )
    .await?;
    turn_reports.push(t_en);

    // Check (c1): Hebrew turn -> expects `home.set` (`light.kitchen`, `off`)
    let t_he = run_single_live_turn(
        session.as_ref(),
        &mut seen_tool_calls,
        runtime,
        "he_kitchen_light_off",
        "he",
        "כבה את האור במטבח",
        Some("home.set"),
        ws_ready_ms,
        &out_dir.join("turn2_he_kitchen_24k.wav"),
        turns_sent,
        total_out_bytes,
    )
    .await?;
    turn_reports.push(t_he);

    // Check (c2): Russian turn -> expects `timer.set` (`duration_secs: 180`)
    let t_ru = run_single_live_turn(
        session.as_ref(),
        &mut seen_tool_calls,
        runtime,
        "ru_timer_3min",
        "ru",
        "Поставь таймер на три минуты",
        Some("timer.set"),
        ws_ready_ms,
        &out_dir.join("turn3_ru_timer_24k.wav"),
        turns_sent,
        total_out_bytes,
    )
    .await?;
    turn_reports.push(t_ru);

    // Check (d): Barge-in / interruption cancellation fenced by monotonic `turn_id`.
    let old_turn_id = runtime.ctx.sessions.begin_turn();
    session
        .send_text("Count slowly from one to twenty in English.")
        .await?;
    *turns_sent += 1;

    let mut received_before_barge = 0usize;
    let mut dropped_stale_chunks = 0u64;
    let mut active_turn_after_barge = old_turn_id;
    let mut barged = false;
    let barge_deadline = Instant::now() + Duration::from_secs(15);

    while Instant::now() < barge_deadline {
        match session.next_event(Duration::from_secs(6)).await {
            Ok(Some(VoiceEvent::AudioPcm24k(chunk))) => {
                *total_out_bytes += chunk.len();
                if !barged {
                    received_before_barge += 1;
                    if received_before_barge >= 2 {
                        // Trigger barge-in: advance turn_id immediately and interrupt session!
                        active_turn_after_barge = runtime.ctx.sessions.barge_in();
                        let _ = session.interrupt().await;
                        let _ = session.send_text("Stop. Just say OK.").await;
                        *turns_sent += 1;
                        barged = true;
                    }
                } else if !runtime.ctx.sessions.is_turn_current(old_turn_id) {
                    // Drop any residual audio chunks belonging to the old turn.
                    dropped_stale_chunks += 1;
                    runtime.ctx.traces.record_dropped_stale_audio(1);
                }
            }
            Ok(Some(VoiceEvent::Interrupted)) => {
                if barged {
                    break;
                }
            }
            Ok(Some(VoiceEvent::TurnComplete)) => {
                if barged {
                    break;
                }
            }
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => break,
        }
    }

    let barge_in_passed =
        barged && active_turn_after_barge > old_turn_id && !runtime.ctx.sessions.is_turn_current(old_turn_id);

    let _ = session.close().await;
    Ok((turn_reports, dropped_stale_chunks, barge_in_passed))
}

#[allow(clippy::too_many_arguments)]
async fn run_single_live_turn(
    session: &dyn VoiceSession,
    seen_tool_calls: &mut VoiceToolCallIds,
    runtime: &Arc<QuackRuntime>,
    name: &str,
    lang: &str,
    prompt: &str,
    expected_canonical_tool: Option<&str>,
    ws_ready_ms: u64,
    out_wav: &PathBuf,
    turns_sent: &mut u32,
    total_out_bytes: &mut usize,
) -> Result<SpikeTurnReport, String> {
    let start = Instant::now();
    session.send_text(prompt).await?;
    *turns_sent += 1;

    let mut pcm_out: Vec<u8> = Vec::new();
    let mut transcript = String::new();
    let mut tool_calls = Vec::new();
    let mut tool_call_ms = None;
    let mut tool_done_ms = None;
    let mut first_audio_ms = None;
    let mut saw_expected_tool = expected_canonical_tool.is_none();

    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline {
        match session.next_event(Duration::from_secs(12)).await {
            Ok(Some(VoiceEvent::AudioPcm24k(chunk))) => {
                if first_audio_ms.is_none() {
                    first_audio_ms = Some(start.elapsed().as_millis() as u64);
                }
                *total_out_bytes += chunk.len();
                pcm_out.extend_from_slice(&chunk);
            }
            Ok(Some(VoiceEvent::OutputTranscript(t))) => {
                transcript.push_str(&t);
            }
            Ok(Some(VoiceEvent::TextDelta(_))) => {
                // Internal modelTurn.parts[].text / thoughts — strictly separate from spoken captions.
            }
            Ok(Some(VoiceEvent::ToolCall {
                call_id,
                name: tool_name,
                arguments,
            })) => {
                match seen_tool_calls.accept(&call_id) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(error) => {
                        let _ = session.close().await;
                        return Err(error.to_owned());
                    }
                }
                if tool_call_ms.is_none() {
                    tool_call_ms = Some(start.elapsed().as_millis() as u64);
                }
                let mut safe_args = arguments;
                crate::policy::strip_confirmed_keys(&mut safe_args);
                let res = runtime
                    .invoke(CallerPrincipal::FamilyVoice, &tool_name, safe_args.clone())
                    .await;
                tool_done_ms = Some(start.elapsed().as_millis() as u64);
                if expected_canonical_tool == Some(res.tool.as_str()) {
                    saw_expected_tool = true;
                }
                tool_calls.push(json!({
                    "call_id": call_id,
                    "wire_name": tool_name,
                    "canonical_tool": res.tool,
                    "arguments": safe_args,
                    "ok": res.ok,
                    "output": res.output,
                }));
                session
                    .send_tool_response(&call_id, &tool_name, res.output)
                    .await?;
            }
            Ok(Some(VoiceEvent::TurnComplete)) => {
                // Only finish if we already received audio (or waited past tool response).
                if !pcm_out.is_empty() || !transcript.is_empty() {
                    break;
                }
            }
            Ok(Some(VoiceEvent::Error(e))) => {
                return Err(format!("turn '{name}' server error: {e}"));
            }
            Ok(Some(_)) => continue,
            Ok(None) => return Err(format!("turn '{name}' closed unexpectedly")),
            Err(e) => return Err(format!("turn '{name}' error: {e}")),
        }
    }

    let wav = if !pcm_out.is_empty() {
        Some(write_and_analyze_pcm16_wav(out_wav, &pcm_out, 24_000)?)
    } else {
        None
    };

    let audio_ok = wav
        .as_ref()
        .is_some_and(|w| w.sample_count > 0 && w.duration_ms > 0 && w.rms > 0.0005);
    let passed = audio_ok && saw_expected_tool;
    let notes = if passed {
        "ok".to_string()
    } else {
        format!(
            "audio_ok={audio_ok}, saw_expected_tool={saw_expected_tool} (expected {:?}, got {} calls)",
            expected_canonical_tool,
            tool_calls.len()
        )
    };

    Ok(SpikeTurnReport {
        name: name.to_string(),
        language: lang.to_string(),
        prompt: prompt.to_string(),
        ws_ready_ms,
        tool_call_ms,
        tool_done_ms,
        first_audio_ms,
        total_ms: start.elapsed().as_millis() as u64,
        tool_calls,
        transcript: transcript.trim().to_string(),
        wav,
        passed,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_distinguishes_revisions_from_new_finals_and_snapshots() {
        use crate::voice_replay::input_revision;

        assert_eq!(
            input_revision(VoiceEvent::InputTranscriptRevised("revised".into())).as_deref(),
            Some("revised")
        );
        for event in [
            VoiceEvent::InputTranscriptRevised("   ".into()),
            VoiceEvent::InputTranscriptComplete(Some("final".into())),
            VoiceEvent::InputTranscriptSnapshot("partial".into()),
            VoiceEvent::OutputTranscript("reply".into()),
        ] {
            assert!(input_revision(event).is_none());
        }
    }

    #[test]
    fn tool_call_ids_are_deduplicated_and_bounded_without_eviction() {
        let mut seen = VoiceToolCallIds::default();
        assert_eq!(seen.accept(""), Ok(false));
        assert_eq!(seen.accept(&"x".repeat(MAX_VOICE_TOOL_CALL_ID_BYTES + 1)), Ok(false));
        for id in 0..MAX_VOICE_TOOL_CALL_IDS {
            assert_eq!(seen.accept(&id.to_string()), Ok(true));
        }
        assert_eq!(seen.accept("0"), Ok(false));
        assert!(seen.accept("too-many-tool-calls").is_err());
        assert_eq!(seen.accept("0"), Ok(false));
    }

    use crate::sounds_pipeline::encode_solid_png;
    use tempfile::tempdir;

    #[test]
    fn silent_wav_fixture_and_rms_analysis() {
        let dir = tempdir().unwrap();
        let pcm = synthesize_16k_pcm_fixture(250);
        let path = dir.path().join("test_16k.wav");
        let stats = write_and_analyze_pcm16_wav(&path, &pcm, 16_000).unwrap();
        assert_eq!(stats.sample_count, 4000);
        assert_eq!(stats.duration_ms, 250);
        assert!(stats.rms > 0.01);
        assert!(path.exists());
    }

    #[test]
    fn uplink_batcher_groups_20ms_frames_into_40ms_and_flushes_tail() {
        let frame_20ms = vec![1u8; 20 * PCM16_16K_BYTES_PER_MS]; // 640 bytes
        let mut b = PcmUplinkBatcher::default();
        assert!(b.push(&frame_20ms).is_none());
        assert_eq!(b.pending_ms(), 20);
        let batch = b.push(&frame_20ms).expect("40 ms batch");
        assert_eq!(batch.len(), 40 * PCM16_16K_BYTES_PER_MS);
        assert_eq!(b.pending_ms(), 0);

        // 3 frames at 60 ms → one message per 3 capture frames.
        let mut b60 = PcmUplinkBatcher::new(60);
        assert!(b60.push(&frame_20ms).is_none());
        assert!(b60.push(&frame_20ms).is_none());
        assert_eq!(b60.push(&frame_20ms).unwrap().len(), 1920);

        // Odd byte counts never split a sample; flush returns the whole-sample tail.
        let mut odd = PcmUplinkBatcher::new(40);
        assert!(odd.push(&[0u8; 301]).is_none());
        assert_eq!(odd.flush().unwrap().len(), 300);
        assert!(odd.flush().is_none());
        assert!(odd.push(&[0u8; 1]).is_none());
        assert_eq!(odd.push(&[0u8; 1279]).unwrap().len(), 1280);

        // 0 disables batching.
        let mut passthrough = PcmUplinkBatcher::new(0);
        assert_eq!(passthrough.push(&[0u8; 64]).unwrap().len(), 64);
    }

    #[test]
    fn live_screen_history_setup_is_static_and_optional_on_cold_and_resumed_sessions() {
        let mut cfg = VoiceSessionConfig {
            model: DEFAULT_GEMINI_LIVE_MODEL.into(),
            system_instruction: "rules\n\n# Live Device State\nforeground=home".into(),
            voice: "Kore".into(),
            tools: vec![],
            manual_vad: false,
        };
        let opts = VoiceConnectOptions::default();
        let cold = build_gemini_live_setup(&cfg, &opts);
        assert_eq!(cold["systemInstruction"]["parts"][0]["text"], "rules");
        assert_eq!(cold["historyConfig"]["initialHistoryInClientContent"], true);
        cfg.system_instruction = "rules\n\n# Live Device State\nforeground=canvas".into();
        assert_eq!(cold, build_gemini_live_setup(&cfg, &opts));
        let warm =
            build_gemini_live_setup(&cfg, &opts.clone().with_resume_handle(Some("warm".into())));
        assert!(warm.get("historyConfig").is_none());
        assert_eq!(warm["systemInstruction"], cold["systemInstruction"]);
        cfg.model = "models/gemini-2.5-flash-native-audio-latest".into();
        let older = build_gemini_live_setup(&cfg, &opts);
        assert!(older.get("historyConfig").is_none());
        assert_eq!(
            older["systemInstruction"]["parts"][0]["text"],
            cfg.system_instruction
        );
    }

    #[tokio::test]
    async fn live_screen_history_seed_arrives_after_setup_before_pcm_once() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let setup = ws.next().await.unwrap().unwrap();
            assert!(!setup.to_text().unwrap().contains("foreground=home"));
            ws.send(Message::Text(r#"{"setupComplete":{}}"#.into()))
                .await
                .unwrap();
            let first = ws.next().await.unwrap().unwrap();
            let seed: Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
            assert_eq!(seed["clientContent"]["turnComplete"], true);
            assert_eq!(
                seed["clientContent"]["turns"][0]["parts"][0]["text"],
                "# Live Device State\nforeground=home"
            );
            let second = ws.next().await.unwrap().unwrap();
            assert!(second.to_text().unwrap().contains("realtimeInput"));
        });
        let cfg = VoiceSessionConfig {
            model: DEFAULT_GEMINI_LIVE_MODEL.into(),
            system_instruction: "rules\n\n# Live Device State\nforeground=home".into(),
            voice: "Kore".into(),
            tools: vec![],
            manual_vad: false,
        };
        let conn = connect_voice_session_to_url(
            &format!("ws://{addr}"),
            "fixture",
            cfg,
            VoiceConnectOptions::default().with_uplink_batch_ms(0),
        )
        .await
        .unwrap();
        conn.session.send_pcm16_16k(&[0; 4]).await.unwrap();
        server.await.unwrap();
    }

    #[test]
    fn live_screen_history_preserves_unmarked_prompts() {
        let text = "Short test instruction";
        assert_eq!(
            gemini_live_prompt_parts(DEFAULT_GEMINI_LIVE_MODEL, text),
            (text, None)
        );
        let marked = "rules\n\n# Live Device State\nforeground=canvas";
        for model in ["models/gemini-3.8-live", "gemini-3.1-flash-live-preview"] {
            assert_eq!(
                gemini_live_prompt_parts(model, marked),
                ("rules", Some("# Live Device State\nforeground=canvas"))
            );
        }
    }

    #[tokio::test]
    async fn live_screen_history_rejected_during_setup_retries_inline_before_pcm() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let prompt = "rules\n\n# Live Device State\nforeground=home";
        let server = tokio::spawn(async move {
            for attempt in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let first = ws.next().await.unwrap().unwrap();
                let setup: Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
                if attempt == 0 {
                    assert_eq!(
                        setup["setup"]["historyConfig"]["initialHistoryInClientContent"],
                        true
                    );
                    use tokio_tungstenite::tungstenite::protocol::{
                        CloseFrame, frame::coding::CloseCode,
                    };
                    ws.send(Message::Close(Some(CloseFrame {
                        code: CloseCode::Invalid,
                        reason: "historyConfig unsupported".into(),
                    })))
                    .await
                    .unwrap();
                    continue;
                }
                assert!(setup["setup"].get("historyConfig").is_none());
                assert_eq!(
                    setup["setup"]["systemInstruction"]["parts"][0]["text"],
                    prompt
                );
                ws.send(Message::Text(r#"{"setupComplete":{}}"#.into()))
                    .await
                    .unwrap();
                let second = ws.next().await.unwrap().unwrap();
                assert!(second.to_text().unwrap().contains("realtimeInput"));
            }
        });
        let cfg = VoiceSessionConfig {
            model: DEFAULT_GEMINI_LIVE_MODEL.into(),
            system_instruction: prompt.into(),
            voice: "Kore".into(),
            tools: vec![],
            manual_vad: false,
        };
        let conn = connect_voice_session_to_url(
            &format!("ws://{addr}"),
            "fixture",
            cfg,
            VoiceConnectOptions::default().with_uplink_batch_ms(0),
        )
        .await
        .unwrap();
        assert_eq!(
            conn.system_instruction_sha256,
            crate::security::sha256_hex(prompt.as_bytes())
        );
        conn.session.send_pcm16_16k(&[0; 4]).await.unwrap();
        server.await.unwrap();
    }

    #[test]
    fn gemini_hebrew_grammar_stays_with_the_voice_on_resume() {
        for (voice, expected) in [
            ("Kore", "feminine forms for yourself"),
            ("Puck", "masculine forms for yourself"),
            ("custom", "neutrally"),
        ] {
            let cfg = VoiceSessionConfig {
                model: "models/gemini-4-live".into(),
                system_instruction: "rules\n\n# Live Device State\nforeground=home".into(),
                voice: voice.into(),
                tools: vec![],
                manual_vad: false,
            }.with_voice_grammar();
            let opts = VoiceConnectOptions::default();
            let cold = build_gemini_live_setup(&cfg, &opts);
            let resumed = build_gemini_live_setup(&cfg, &opts.with_resume_handle(Some("saved".into())));
            assert_eq!(resumed["systemInstruction"], cold["systemInstruction"]);
            let rules = cold["systemInstruction"]["parts"][0]["text"].as_str().unwrap();
            assert!(rules.contains(expected) && rules.contains("להשמיע שוב?"));
            assert!(!rules.contains("foreground=home"));
        }
    }

    #[test]
    fn gemini_live_setup_requests_resumption_and_resumes_from_handle() {
        let cfg = VoiceSessionConfig {
            model: "models/gemini-2.5-flash-native-audio-latest".to_string(),
            system_instruction: "be brief".into(),
            voice: "Puck".into(),
            tools: spike_tool_definitions(),
            manual_vad: false,
        };
        let fresh = build_gemini_live_setup(&cfg, &VoiceConnectOptions::default());
        assert_eq!(fresh["sessionResumption"], json!({}));
        assert_eq!(fresh["contextWindowCompression"], json!({ "slidingWindow": {} }));
        assert_eq!(fresh["generationConfig"]["thinkingConfig"]["thinkingBudget"], 0);
        assert!(fresh.get("enableAffectiveDialog").is_none());
        assert!(fresh.get("proactivity").is_none());
        assert_eq!(DEFAULT_GEMINI_LIVE_VOICE, "Kore");
        assert_eq!(VoiceVadConfig::default(), VoiceVadConfig::balanced());
        assert_eq!(
            fresh["realtimeInputConfig"]["automaticActivityDetection"]["disabled"],
            false
        );
        assert_eq!(
            fresh["realtimeInputConfig"]["automaticActivityDetection"]["startOfSpeechSensitivity"],
            "START_SENSITIVITY_HIGH"
        );
        assert_eq!(
            fresh["realtimeInputConfig"]["automaticActivityDetection"]["endOfSpeechSensitivity"],
            "END_SENSITIVITY_HIGH"
        );
        assert_eq!(
            fresh["realtimeInputConfig"]["automaticActivityDetection"]["prefixPaddingMs"],
            300
        );
        assert_eq!(
            fresh["realtimeInputConfig"]["automaticActivityDetection"]["silenceDurationMs"],
            500
        );
        assert_eq!(
            fresh["realtimeInputConfig"]["activityHandling"],
            "START_OF_ACTIVITY_INTERRUPTS"
        );
        assert_eq!(fresh["tools"][0]["functionDeclarations"][0]["name"], "sounds_play");

        let opts = VoiceConnectOptions::default()
            .with_resume_handle(Some("handle-123".into()))
            .with_thinking_budget(None)
            .with_vad(None);
        let resumed = build_gemini_live_setup(&cfg, &opts);
        assert_eq!(resumed["sessionResumption"]["handle"], "handle-123");
        assert_eq!(resumed["contextWindowCompression"], json!({ "slidingWindow": {} }));
        assert!(resumed["generationConfig"].get("thinkingConfig").is_none());
        assert!(resumed.get("realtimeInputConfig").is_none());

        let mut manual_cfg = cfg.clone();
        manual_cfg.manual_vad = true;
        let manual = build_gemini_live_setup(&manual_cfg, &VoiceConnectOptions::default());
        assert_eq!(
            manual["realtimeInputConfig"]["automaticActivityDetection"]["disabled"],
            true
        );

        let blank = VoiceConnectOptions::default().with_resume_handle(Some("  ".into()));
        assert!(blank.resume_handle.is_none());
    }

    #[test]
    fn gemini_live_setup_omits_thinking_budget_for_gemini_3_models() {
        for model in [
            "models/gemini-3.8-live",
            "models/gemini-3.1-flash-live-preview",
        ] {
            assert!(!gemini_live_supports_thinking_budget(model));
            let cfg = VoiceSessionConfig {
                model: model.to_string(),
                system_instruction: "be brief".into(),
                voice: "Puck".into(),
                tools: spike_tool_definitions(),
                manual_vad: false,
            };
            let setup = build_gemini_live_setup(&cfg, &VoiceConnectOptions::default());
            assert!(
                setup["generationConfig"].get("thinkingConfig").is_none(),
                "{model} must omit thinkingConfig to avoid WS 1007 rejection"
            );
            assert!(setup.get("enableAffectiveDialog").is_none());
            assert!(setup.get("proactivity").is_none());
            assert_eq!(setup["sessionResumption"], json!({}));
        }
        assert!(gemini_live_supports_thinking_budget(
            "models/gemini-2.5-flash-native-audio-latest"
        ));
    }

    #[test]
    fn gemini_4_live_supports_thinking_level_and_subturn_absorption() {
        let model = "models/gemini-4-live";
        assert!(!gemini_live_supports_thinking_budget(model));
        assert!(gemini_live_supports_thinking_level(model));
        assert!(gemini_live_emits_tool_call_turn_complete(model));

        let cfg = VoiceSessionConfig {
            model: model.to_string(),
            system_instruction: "be brief".into(),
            voice: "Aoede".into(),
            tools: spike_tool_definitions(),
            manual_vad: false,
        };
        let minimal = build_gemini_live_setup(&cfg, &VoiceConnectOptions::default());
        assert_eq!(
            minimal["generationConfig"]["thinkingConfig"],
            json!({ "thinkingLevel": "MINIMAL" })
        );
        assert!(minimal["generationConfig"]["thinkingConfig"].get("thinkingBudget").is_none());

        let omitted = build_gemini_live_setup(
            &cfg,
            &VoiceConnectOptions::default().with_thinking_level(None),
        );
        assert!(omitted["generationConfig"].get("thinkingConfig").is_none());
    }

    #[test]
    fn normalize_gemini_live_tool_response_guarantees_non_empty_structured_status() {
        let empty = normalize_gemini_live_tool_response(json!({}));
        assert_eq!(empty["status"], "ok");
        assert_eq!(empty["retryable"], false);
        assert_eq!(empty["message"], "Completed.");

        let null_resp = normalize_gemini_live_tool_response(Value::Null);
        assert_eq!(null_resp["status"], "ok");
        assert_eq!(null_resp["retryable"], false);

        let err_resp =
            normalize_gemini_live_tool_response(json!({ "ok": false, "error": "denied" }));
        assert_eq!(err_resp["ok"], false);
        assert_eq!(err_resp["error"], "denied");
        assert_eq!(err_resp["status"], "error");
        assert_eq!(err_resp["retryable"], false);

        let playing =
            normalize_gemini_live_tool_response(json!({ "status": "playing", "cache_hit": true }));
        assert_eq!(playing["status"], "playing");
        assert_eq!(playing["cache_hit"], true);
        assert_eq!(playing["retryable"], false);

        let scalar = normalize_gemini_live_tool_response(json!("done"));
        assert_eq!(scalar["status"], "ok");
        assert_eq!(scalar["retryable"], false);
        assert_eq!(scalar["result"], "done");
    }

    #[test]
    fn direct_gemini_emits_usable_resume_handle_before_turn_completion() {
        let events = TungsteniteGeminiLiveSession::parse_frame(
            r#"{"sessionResumptionUpdate":{"resumable":true,"newHandle":"test-handle"},
                "serverContent":{"turnComplete":true}}"#,
        )
        .unwrap();
        assert!(matches!(
            events.as_slice(),
            [VoiceEvent::ResumeToken(handle), VoiceEvent::TurnComplete] if handle == "test-handle"
        ));
        let fallback_tok = TungsteniteGeminiLiveSession::parse_frame(
            r#"{"sessionResumptionUpdate":{"resumable":true,"resumptionToken":"legacy-tok"}}"#,
        )
        .unwrap();
        assert!(matches!(
            fallback_tok.as_slice(),
            [VoiceEvent::ResumeToken(handle)] if handle == "legacy-tok"
        ));
        let invalid = TungsteniteGeminiLiveSession::parse_frame(
            r#"{"sessionResumptionUpdate":{"resumable":false,"newHandle":""}}"#,
        )
        .unwrap();
        assert!(matches!(invalid.as_slice(), [VoiceEvent::ResumeUnavailable]));

        let non_resumable_with_handle = TungsteniteGeminiLiveSession::parse_frame(
            r#"{"sessionResumptionUpdate":{"resumable":false,"newHandle":"stale-ignored"}}"#,
        )
        .unwrap();
        assert!(matches!(
            non_resumable_with_handle.as_slice(),
            [VoiceEvent::ResumeUnavailable]
        ));
    }

    #[test]
    fn direct_gemini_parses_tool_call_cancellation_and_go_away() {
        let cancelled = TungsteniteGeminiLiveSession::parse_frame(
            r#"{"toolCallCancellation":{"ids":["call-1","","call-2"]}}"#,
        )
        .unwrap();
        assert!(matches!(
            cancelled.as_slice(),
            [VoiceEvent::ToolCallCancelled(ids)] if ids == &vec!["call-1".to_string(), "call-2".to_string()]
        ));

        let go_away_secs = TungsteniteGeminiLiveSession::parse_frame(
            r#"{"goAway":{"timeLeft":"120s"}}"#,
        )
        .unwrap();
        assert!(matches!(
            go_away_secs.as_slice(),
            [VoiceEvent::GoAway { time_left_ms: Some(120_000) }]
        ));

        let go_away_frac = TungsteniteGeminiLiveSession::parse_frame(
            r#"{"goAway":{"timeLeft":"1.5s"}}"#,
        )
        .unwrap();
        assert!(matches!(
            go_away_frac.as_slice(),
            [VoiceEvent::GoAway { time_left_ms: Some(1_500) }]
        ));

        let go_away_ms = TungsteniteGeminiLiveSession::parse_frame(
            r#"{"goAway":{"timeLeft":"500ms"}}"#,
        )
        .unwrap();
        assert!(matches!(
            go_away_ms.as_slice(),
            [VoiceEvent::GoAway { time_left_ms: Some(500) }]
        ));

        let go_away_missing = TungsteniteGeminiLiveSession::parse_frame(
            r#"{"goAway":{}}"#,
        )
        .unwrap();
        assert!(matches!(
            go_away_missing.as_slice(),
            [VoiceEvent::GoAway { time_left_ms: None }]
        ));
    }

    #[test]
    fn parse_frame_surfaces_the_server_vad_endpoint() {
        let frames = TungsteniteGeminiLiveSession::parse_frame(
            r#"{"voiceActivity":{"type":"ACTIVITY_END","audioOffset":"1.6s"}}"#,
        )
        .unwrap();
        assert!(matches!(frames.as_slice(), [VoiceEvent::InputSpeechEnded]));
        let interrupted = TungsteniteGeminiLiveSession::parse_frame(
            r#"{"serverContent":{"interrupted":true},"voiceActivity":{"type":"ACTIVITY_END"}}"#,
        )
        .unwrap();
        assert!(matches!(
            interrupted.as_slice(),
            [VoiceEvent::Interrupted, VoiceEvent::InputSpeechEnded]
        ));
        let start = TungsteniteGeminiLiveSession::parse_frame(
            r#"{"voiceActivity":{"type":"ACTIVITY_START","audioOffset":"0.3s"}}"#,
        )
        .unwrap();
        assert!(matches!(start.as_slice(), [VoiceEvent::InputSpeechStarted]));
    }

    #[test]
    fn parse_frame_extracts_usage_metadata_event_with_modalities() {
        let frame = r#"{
            "serverContent": { "turnComplete": true },
            "usageMetadata": {
                "promptTokenCount": 900,
                "responseTokenCount": 320,
                "cachedContentTokenCount": 100,
                "promptTokensDetails": [
                    { "modality": "TEXT", "tokenCount": 500 },
                    { "modality": "AUDIO", "tokenCount": 400 }
                ],
                "responseTokensDetails": [
                    { "modality": "AUDIO", "tokenCount": 300 },
                    { "modality": "TEXT", "tokenCount": 20 }
                ]
            }
        }"#;
        let events = TungsteniteGeminiLiveSession::parse_frame(frame).unwrap();
        assert_eq!(events.len(), 2, "expected [UsageMetadata, TurnComplete]");
        let usage = match &events[0] {
            VoiceEvent::UsageMetadata(u) => u,
            other => panic!("expected UsageMetadata before TurnComplete, got {other:?}"),
        };
        assert!(
            matches!(events[1], VoiceEvent::TurnComplete),
            "expected TurnComplete after UsageMetadata, got {:?}",
            events[1]
        );
        assert_eq!(usage.input_tokens, 900);
        assert_eq!(usage.output_tokens, 320);
        assert_eq!(usage.cached_tokens, 100);
        assert_eq!(usage.audio_input_tokens, 400);
        assert_eq!(usage.audio_output_tokens, 300);
    }

    #[test]
    fn parse_frame_emits_usage_metadata_before_interrupted_and_tool_call() {
        // Combined interrupted + barge-in inputTranscription + usageMetadata:
        // UsageMetadata must stay on the interrupted turn's side (before Interrupted),
        // while the new speaker's InputTranscript stays after Interrupted.
        let interrupted_frame = r#"{
            "serverContent": {
                "interrupted": true,
                "inputTranscription": { "text": "Wait, stop" }
            },
            "usageMetadata": {
                "promptTokenCount": 600,
                "responseTokenCount": 140
            }
        }"#;
        let interrupted_events =
            TungsteniteGeminiLiveSession::parse_frame(interrupted_frame).unwrap();
        assert_eq!(
            interrupted_events.len(),
            3,
            "expected [UsageMetadata, Interrupted, InputTranscript]"
        );
        match &interrupted_events[0] {
            VoiceEvent::UsageMetadata(u) => {
                assert_eq!(u.input_tokens, 600);
                assert_eq!(u.output_tokens, 140);
            }
            other => panic!("expected UsageMetadata before Interrupted, got {other:?}"),
        }
        assert!(matches!(interrupted_events[1], VoiceEvent::Interrupted));
        assert!(matches!(
            &interrupted_events[2],
            VoiceEvent::InputTranscript(t) if t == "Wait, stop"
        ));

        // Combined toolCall + usageMetadata: UsageMetadata must arrive before ToolCall
        // so step 1 usage is absorbed before the tool response starts step 2.
        let tool_frame = r#"{
            "toolCall": {
                "functionCalls": [
                    { "id": "call-1", "name": "canvas_show", "args": { "pack_id": "builtin-guess-sound" } }
                ]
            },
            "usageMetadata": {
                "promptTokenCount": 800,
                "responseTokenCount": 90
            }
        }"#;
        let tool_events = TungsteniteGeminiLiveSession::parse_frame(tool_frame).unwrap();
        assert_eq!(tool_events.len(), 2, "expected [UsageMetadata, ToolCall]");
        match &tool_events[0] {
            VoiceEvent::UsageMetadata(u) => {
                assert_eq!(u.input_tokens, 800);
                assert_eq!(u.output_tokens, 90);
            }
            other => panic!("expected UsageMetadata before ToolCall, got {other:?}"),
        }
        assert!(matches!(
            &tool_events[1],
            VoiceEvent::ToolCall { call_id, name, .. } if call_id == "call-1" && name == "canvas_show"
        ));
    }

    #[test]
    fn text_delta_thoughts_never_misclassified_as_output_transcript() {
        let frame = r#"{
            "serverContent": {
                "modelTurn": {
                    "parts": [
                        { "text": "**Thinking:** calling sounds_play", "thought": true },
                        { "text": "internal model note" }
                    ]
                },
                "outputTranscription": { "text": "Here is a duck!" }
            }
        }"#;
        let events = TungsteniteGeminiLiveSession::parse_frame(frame).unwrap();
        assert_eq!(events.len(), 3);
        assert!(events[0].is_internal_text());
        assert_eq!(events[0].spoken_caption_delta(), None);
        assert!(events[1].is_internal_text());
        assert_eq!(events[1].spoken_caption_delta(), None);
        assert!(!events[2].is_internal_text());
        assert_eq!(events[2].spoken_caption_delta(), Some("Here is a duck!"));
    }

    #[tokio::test]
    async fn voice_tool_definitions_exposes_family_tools_and_wire_names_invoke_cleanly() {
        let dir = tempdir().unwrap();
        let chars_dir = dir.path().join("characters");
        let alfred_dir = chars_dir.join("alfred");
        std::fs::create_dir_all(alfred_dir.join("poses")).unwrap();
        std::fs::write(
            alfred_dir.join("character.toml"),
            "format = 1\nid = \"alfred\"\nname = \"Alfred\"\n[colors]\nbackground = \"#03050d\"\n",
        )
        .unwrap();
        std::fs::write(
            alfred_dir.join("poses/idle.png"),
            encode_solid_png(64, 64, [3, 5, 13]).unwrap(),
        )
        .unwrap();

        // 0. Stock unconfigured runtime hides `home_control`, `youtube`, `music`, and `web_search`
        //    (16 tools) and fails YouTube/music requests honestly without returning fake fixtures.
        let mut unconfigured_cfg = QuackRuntimeConfig::new(dir.path().join("unconfigured"));
        unconfigured_cfg.characters_dir = Some(chars_dir.clone());
        unconfigured_cfg.web_search.enabled = false;
        let rt_unconfigured = QuackRuntime::new(unconfigured_cfg).unwrap();
        let unconf_defs = voice_tool_definitions(&rt_unconfigured);
        let unconf_names: Vec<&str> = unconf_defs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(unconf_names.len(), 15);
        assert!(!unconf_names.contains(&"home_control"));
        assert!(!unconf_names.contains(&"youtube"));
        assert!(!unconf_names.contains(&"music"));
        assert!(!unconf_names.contains(&"web_search"));
        assert!(unconf_names.contains(&"media_stop"));
        let unconf_ys = rt_unconfigured
            .invoke(
                CallerPrincipal::FamilyVoice,
                "youtube_search",
                json!({ "query": "lullaby" }),
            )
            .await;
        assert!(!unconf_ys.ok);

        // 1. No-HA runtime with test media fixtures enabled: facade exposes 18 consolidated tools
        //    (<= MAX_FACADE_SCHEMA_BYTES), omitting home_control, agent_turn, device_diagnostics,
        //    device_snapshot, events_*, and screensaver_*.
        let mut cfg = QuackRuntimeConfig::new(dir.path().join("no_ha"));
        cfg.characters_dir = Some(chars_dir.clone());
        cfg.allow_media_fixtures = true;
        cfg.web_search.enabled = false;
        let rt_no_ha = QuackRuntime::new(cfg).unwrap();
        let facade_defs = voice_tool_definitions(&rt_no_ha);
        let facade_metrics = crate::voice_facade::measure_tool_definitions(&facade_defs);
        assert_eq!(facade_metrics.tool_count, 17);
        assert!(
            facade_metrics.schema_bytes <= crate::voice_facade::MAX_FACADE_SCHEMA_BYTES,
            "facade schema too large: {} > {}",
            facade_metrics.schema_bytes,
            crate::voice_facade::MAX_FACADE_SCHEMA_BYTES
        );
        let facade_names: Vec<&str> = facade_defs.iter().map(|d| d.name.as_str()).collect();
        for required in [
            "sounds",
            "music",
            "youtube",
            "cameras",
            "photos",
            "timer",
            "device_control",
            "app_open",
            "weather",
            "media_stop",
            "clock_now",
            "calendar_next",
            "jobs",
            "canvas_show",
            "screen_act",
            "conversation_end",
        ] {
            assert!(
                facade_names.contains(&required),
                "voice_tool_definitions missing '{required}'; got: {facade_names:?}"
            );
        }
        assert!(!facade_names.contains(&"canvas_interact"));
        assert!(!facade_names.contains(&"canvas_close"));
        assert!(!facade_names.contains(&"character"));
        assert!(!facade_names.contains(&"home_control"));
        assert!(!facade_names.contains(&"agent_turn"));
        assert!(!facade_names.contains(&"device_diagnostics"));
        assert!(!facade_names.contains(&"device_snapshot"));
        assert!(
            !facade_names.iter().any(|n| n.starts_with("screensaver_")),
            "screensaver_* must be omitted from voice facade: {facade_names:?}"
        );

        // Granular tool generator preserves all legacy FamilyVoice granular tools.
        let defs = granular_voice_tool_definitions(&rt_no_ha);
        let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
        for required in [
            "jobs_list",
            "jobs_cancel",
            "youtube_open",
            "youtube_search",
            "youtube_play",
            "youtube_control",
            "calendar_next",
            "sounds_search",
            "sounds_play",
            "sounds_pin",
            "timer_set",
            "media_stop",
            "photos",
        ] {
            assert!(
                names.contains(&required),
                "granular_voice_tool_definitions missing '{required}'; got: {names:?}"
            );
        }
        assert!(
            !names.iter().any(|n| n.starts_with("screensaver_")),
            "granular screensaver_* tools must be hidden from FamilyVoice: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.starts_with("events_")),
            "granular events_* tools must be hidden from FamilyVoice: {names:?}"
        );
        assert!(!names.contains(&"agent_turn"));
        assert!(!names.contains(&"device_diagnostics"));
        assert!(!names.contains(&"device_snapshot"));
        assert!(
            !names.iter().any(|n| n.starts_with("home_")),
            "home_* must be omitted when HA unconfigured: {names:?}"
        );

        // Wire-name invocation resolves cleanly through FamilyVoice principal.
        let cl = rt_no_ha
            .invoke(CallerPrincipal::FamilyVoice, "character_list", json!({}))
            .await;
        assert!(!cl.ok);
        assert_eq!(cl.tool, "character.list");

        let cs = rt_no_ha
            .invoke(
                CallerPrincipal::FamilyVoice,
                "character_set",
                json!({ "id": "alfred", "visible": true }),
            )
            .await;
        assert!(!cs.ok);
        assert_eq!(cs.tool, "character.set");
        assert_eq!(cs.output["code"], "quack.policy.principal_denied");

        let ss = rt_no_ha
            .invoke(
                CallerPrincipal::FamilyVoice,
                "sounds_search",
                json!({ "query": "ברווז" }),
            )
            .await;
        assert!(ss.ok, "{:?}", ss.output);
        assert_eq!(ss.tool, "sounds.search");
        assert_eq!(ss.output["matches"][0]["canonical_id"], "duck");

        let jl = rt_no_ha
            .invoke(CallerPrincipal::FamilyVoice, "jobs_list", json!({}))
            .await;
        assert!(jl.ok, "{:?}", jl.output);
        assert_eq!(jl.tool, "jobs.list");
        assert_eq!(jl.output["active_count"], 0);

        let ys = rt_no_ha
            .invoke(
                CallerPrincipal::FamilyVoice,
                "youtube_search",
                json!({ "query": "lullaby" }),
            )
            .await;
        assert!(ys.ok, "{:?}", ys.output);
        assert_eq!(ys.tool, "youtube.search");

        let cn = rt_no_ha
            .invoke(CallerPrincipal::FamilyVoice, "calendar_next", json!({}))
            .await;
        assert!(cn.ok, "{:?}", cn.output);
        assert_eq!(cn.tool, "calendar.next");
        assert_eq!(cn.output["linked"], false);

        // Photos facade tool fuzzy-matches demo albums cleanly for FamilyVoice.
        let mut cfg_photos = QuackRuntimeConfig::new(dir.path().join("with_photos"));
        cfg_photos.screensaver_demo_fixtures = true;
        let rt_photos = QuackRuntime::new(cfg_photos).unwrap();
        let ph = rt_photos
            .invoke(
                CallerPrincipal::FamilyVoice,
                "photos",
                json!({ "action": "start", "album": "land" }),
            )
            .await;
        assert!(ph.ok, "{:?}", ph.output);
        assert_eq!(ph.tool, "photos");
        assert_eq!(ph.output["matched_album"], "Landscapes");
        assert_eq!(ph.output["slide"]["primary"]["album_id"], "demo-landscapes");

        // 2. With HA configured (web_search still off): facade exposes 19 tools including `home_control`
        //    & `family`, and granular generator exposes `home_set`, while `agent_turn` stays omitted.
        let mut cfg_ha = QuackRuntimeConfig::new(dir.path().join("with_ha"));
        cfg_ha.allow_media_fixtures = true;
        cfg_ha.web_search.enabled = false;
        cfg_ha.home_adapter = Some(Arc::new(MockHomeAdapter::sample_household()));
        let rt_ha = QuackRuntime::new(cfg_ha).unwrap();
        let ha_facade_defs = voice_tool_definitions(&rt_ha);
        let ha_facade_metrics = crate::voice_facade::measure_tool_definitions(&ha_facade_defs);
        assert_eq!(ha_facade_metrics.tool_count, 18);
        assert!(
            ha_facade_metrics.schema_bytes <= crate::voice_facade::MAX_FACADE_SCHEMA_BYTES,
            "HA facade schema too large: {} > {}",
            ha_facade_metrics.schema_bytes,
            crate::voice_facade::MAX_FACADE_SCHEMA_BYTES
        );
        let ha_facade_names: Vec<&str> = ha_facade_defs.iter().map(|d| d.name.as_str()).collect();
        assert!(ha_facade_names.contains(&"home_control"));
        assert!(!ha_facade_names.contains(&"web_search"));
        assert!(!ha_facade_names.contains(&"agent_turn"));

        // 3. When web_search is configured, facade exposes `web_search` (20 tools) under budget.
        let mut cfg_ws = QuackRuntimeConfig::new(dir.path().join("with_ha_ws"));
        cfg_ws.allow_media_fixtures = true;
        cfg_ws.home_adapter = Some(Arc::new(MockHomeAdapter::sample_household()));
        cfg_ws.web_search_provider = Some(Arc::new(crate::web_search::FixtureWebSearchProvider::single(
            "Mount Everest is 8,849 meters tall.",
            vec![],
        )));
        let rt_ws = QuackRuntime::new(cfg_ws).unwrap();
        let ws_facade_defs = voice_tool_definitions(&rt_ws);
        let ws_facade_metrics = crate::voice_facade::measure_tool_definitions(&ws_facade_defs);
        assert_eq!(ws_facade_metrics.tool_count, 19);
        assert!(ws_facade_defs.iter().any(|d| d.name == "web_search"));
        assert!(
            ws_facade_metrics.schema_bytes <= crate::voice_facade::MAX_FACADE_SCHEMA_BYTES,
            "HA+web_search facade schema too large: {} > {}",
            ws_facade_metrics.schema_bytes,
            crate::voice_facade::MAX_FACADE_SCHEMA_BYTES
        );

        let ha_granular_names: Vec<String> = granular_voice_tool_definitions(&rt_ha)
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert!(ha_granular_names.contains(&"home_set".to_string()));
        assert!(!ha_granular_names.contains(&"agent_turn".to_string()));
    }

    #[test]
    fn voice_tool_definitions_conform_to_gemini_live_schema() {
        fn check_schema(tool: &str, path: &str, schema: &Value) {
            let obj = schema
                .as_object()
                .unwrap_or_else(|| panic!("{tool}.{path}: schema must be a JSON object"));
            for forbidden in ["oneOf", "anyOf", "allOf", "additionalProperties", "$schema", "default"] {
                assert!(
                    !obj.contains_key(forbidden),
                    "{tool}.{path}: Gemini Live rejects JSON Schema keyword '{forbidden}'"
                );
            }
            let ty = obj
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("{tool}.{path}: missing string 'type'"));
            assert!(
                matches!(ty, "object" | "string" | "integer" | "number" | "boolean" | "array"),
                "{tool}.{path}: invalid Gemini Live schema type '{ty}'"
            );
            if let Some(enum_vals) = obj.get("enum") {
                assert_eq!(
                    ty, "string",
                    "{tool}.{path}: Gemini Live Schema.enum requires type='string', got '{ty}'"
                );
                let arr = enum_vals
                    .as_array()
                    .unwrap_or_else(|| panic!("{tool}.{path}: enum must be an array"));
                assert!(!arr.is_empty(), "{tool}.{path}: enum must not be empty");
                for (i, item) in arr.iter().enumerate() {
                    assert!(
                        item.is_string(),
                        "{tool}.{path}.enum[{i}]: Gemini Live Schema.enum only accepts TYPE_STRING, got {item}"
                    );
                }
            }
            if ty == "array" {
                let items = obj
                    .get("items")
                    .unwrap_or_else(|| panic!("{tool}.{path}: array schema must define 'items'"));
                check_schema(tool, &format!("{path}[]"), items);
            }
            if let Some(props) = obj.get("properties").and_then(Value::as_object) {
                for (k, v) in props {
                    check_schema(tool, &format!("{path}.{k}"), v);
                }
            }
        }

        let dir = tempdir().unwrap();
        let mut cfg = QuackRuntimeConfig::new(dir.path().join("schema_check"));
        cfg.home_adapter = Some(Arc::new(MockHomeAdapter::sample_household()));
        cfg.allow_media_fixtures = true;
        cfg.web_search_provider = Some(Arc::new(crate::web_search::FixtureWebSearchProvider::single(
            "Everest is 8,849 meters tall.",
            vec![],
        )));
        let rt = QuackRuntime::new(cfg).unwrap();
        for defs in [
            voice_tool_definitions(&rt),
            granular_voice_tool_definitions(&rt),
        ] {
            assert!(!defs.is_empty());
            for def in &defs {
                if let Some(params) = &def.parameters {
                    check_schema(&def.name, "parameters", params);
                }
            }
        }
    }

    #[test]
    fn redact_secret_from_error_strips_query_key_and_literal_occurrences() {
        let key = "AIzaTestSuperSecretKey987";
        let url_err = format!(
            "HTTP error connecting to wss://generativelanguage.googleapis.com/ws?key={key}&alt=json"
        );
        let cleaned = redact_secret_from_error(&url_err, key);
        assert!(!cleaned.contains(key), "key leaked: {cleaned}");
        assert!(cleaned.contains("?key=[REDACTED]&alt=json"), "{cleaned}");

        let amp_err = "request failed for https://example.com/ws?foo=bar&key=Leak12345 \"timeout\"";
        let cleaned_amp = redact_secret_from_error(amp_err, "");
        assert!(!cleaned_amp.contains("Leak12345"), "{cleaned_amp}");
        assert!(cleaned_amp.contains("&key=[REDACTED]"), "{cleaned_amp}");

        let literal_err = format!("handshake rejected credential {key} during upgrade");
        let cleaned_lit = redact_secret_from_error(&literal_err, key);
        assert_eq!(cleaned_lit, "handshake rejected credential [REDACTED] during upgrade");
    }

    #[test]
    fn billing_and_quota_rejections_override_transient_ws_1011() {
        for reason in [
            "HTTP 402",
            "Prepayment",
            "BILLING",
            "Exceeded your current quota",
            "RESOURCE_EXHAUSTED",
            "insufficient quota",
            "Quota exceeded",
            "API key",
            "PERMISSION_DENIED",
            "Unauthorized",
            "HTTP 401",
            "HTTP 403",
            "HTTP error: 402 Payment Required",
            "HTTP/1.1 402",
            "status 403",
            "403 Forbidden",
            "UNAUTHENTICATED",
        ] {
            let msg = format!("tungstenite closed before setupComplete (1011:{reason})");
            assert!(is_billing_or_quota_error(&msg), "{reason}");
            assert!(!is_transient_ws_1011(&msg), "{reason}");
        }
        assert!(is_transient_ws_1011("1011 internal server error"));
        assert!(!is_transient_ws_1011("closed (1007:invalid field)"));
        assert!(!is_transient_ws_1011("closed (1007:invalid field 1011)"));
        assert!(!is_transient_ws_1011("request 1011 timed out"));
        assert!(!is_transient_ws_1011("request 10112 timed out"));
        for non_billing in [
            "closed (4401:peer gone after 402ms)",
            "gemini json parse: expected value at line 1 column 402",
            "tungstenite closed before setupComplete (1011:Internal error; retry in 402 ms)",
            "tungstenite closed before setupComplete (1011:Internal error, request 401)",
            "tungstenite closed before setupComplete (1008:Resume handle expired at 2026-12-13 10:04:02.403)",
        ] {
            assert!(
                !is_billing_or_quota_error(non_billing),
                "false positive billing classification on: {non_billing}"
            );
        }
        assert!(is_transient_ws_1011(
            "tungstenite closed before setupComplete (1011:Internal error; retry in 402 ms)"
        ));
    }

    // Serve setup rejections followed by a successful upgrade. Keep accepting until the client
    // returns so an unexpected retry is visible even in tests that expect a terminal error.
    async fn connect_with_mock_closes(
        closes: &[(u16, &str)],
        expected_resume_attempts: &[bool],
    ) -> Result<ConnectedVoiceSession, String> {
        use tokio_tungstenite::tungstenite::protocol::CloseFrame;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let cfg = VoiceSessionConfig {
            model: DEFAULT_GEMINI_LIVE_MODEL.into(),
            system_instruction: "rules\n\n# Live Device State\nforeground=home".into(),
            voice: "Kore".into(),
            tools: vec![],
            manual_vad: false,
        };
        let opts = VoiceConnectOptions::default()
            .with_resume_handle(expected_resume_attempts[0].then(|| "warm".into()));
        let mut attempts = Vec::new();
        let server = async {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let frame = ws.next().await.unwrap().unwrap();
                let setup: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                let attempt = attempts.len();
                attempts.push(setup["setup"]["sessionResumption"].get("handle").is_some());
                if let Some(&(code, reason)) = closes.get(attempt) {
                    ws.send(Message::Close(Some(CloseFrame {
                        code: code.into(),
                        reason: reason.to_owned().into(),
                    })))
                    .await
                    .unwrap();
                } else {
                    ws.send(Message::Text(r#"{"setupComplete":{}}"#.into()))
                        .await
                        .unwrap();
                    let _ = ws.next().await;
                }
            }
        };
        let result = tokio::select! {
            result = connect_voice_session_with_backoff(&url, "", cfg, opts, Duration::ZERO) => result,
            _ = server => unreachable!(),
            _ = tokio::time::sleep(Duration::from_secs(3)) => panic!("voice setup stalled"),
        };
        assert_eq!(attempts, expected_resume_attempts);
        result
    }

    #[tokio::test]
    async fn connect_retries_transient_ws_1011_once_before_audio() {
        let conn =
            connect_with_mock_closes(&[(1011, "1011 internal server error")], &[false, false])
                .await
                .unwrap();
        assert!(!conn.resumed);
        assert!(conn.resume_fallback_reason.is_none());
        assert!(matches!(
            conn.session
                .next_event(Duration::from_secs(1))
                .await
                .unwrap(),
            Some(VoiceEvent::SessionReady)
        ));
    }

    #[tokio::test]
    async fn connect_fails_fast_on_billing_even_with_resume_or_history() {
        for resumed in [false, true] {
            let error = connect_with_mock_closes(
                &[(1011, "1011 Your prepayment credits are depleted")],
                &[resumed],
            )
            .await
            .err()
            .unwrap();
            assert!(error.contains("1011") && is_billing_or_quota_error(&error));
        }
        assert!(
            connect_with_mock_closes(&[(1007, "historyConfig: PERMISSION_DENIED")], &[false])
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn fresh_after_rejected_resume_has_one_shared_retry() {
        let expired = (1008, "expired handle");
        let transient = (1011, "internal server error");
        let conn = connect_with_mock_closes(&[expired, transient], &[true, false, false])
            .await
            .unwrap();
        assert!(!conn.resumed);
        assert!(
            conn.resume_fallback_reason
                .unwrap()
                .contains("expired handle")
        );
        for first in [transient, (1007, "historyConfig unsupported")] {
            let error =
                connect_with_mock_closes(&[expired, first, transient], &[true, false, false])
                    .await
                    .err()
                    .unwrap();
            assert!(is_transient_ws_1011(&error));
            assert!(!error.contains("1008"));
        }
    }

    #[test]
    fn shared_tls_config_is_cached_across_connections_for_tls13_resumption() {
        let a = shared_tls_config();
        let b = shared_tls_config();
        assert!(Arc::ptr_eq(&a, &b));
    }

    #[tokio::test]
    async fn happy_eyeballs_falls_back_to_ipv4_when_preferred_address_refuses_or_stalls() {
        use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

        // 1. Live IPv4 listener paired with a refused port: fallback wins immediately and sets TCP_NODELAY.
        let refused_listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let refused_port = refused_listener.local_addr().unwrap().port();
        drop(refused_listener);

        let live_listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let live_addr = live_listener.local_addr().unwrap();
        let accept_task = tokio::spawn(async move {
            let (_sock, _) = live_listener.accept().await.unwrap();
        });

        let v6_dead = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), refused_port);
        let stream = connect_happy_eyeballs_with(
            vec![v6_dead, live_addr],
            Duration::from_secs(3),
            HAPPY_EYEBALLS_DELAY,
            tokio::net::TcpStream::connect,
        )
        .await
        .expect("Happy Eyeballs should fall back to live IPv4 address");
        stream.set_nodelay(true).unwrap();
        assert_eq!(stream.peer_addr().unwrap(), live_addr);
        assert!(stream.nodelay().unwrap());
        drop(stream);
        accept_task.await.unwrap();

        // 2. Preferred IPv6 address stalls indefinitely: IPv4 fallback launches after stagger and wins!
        let v6_stall = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 9);
        let v4_win = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 443);
        let started = Instant::now();
        let winner = connect_happy_eyeballs_with(
            vec![v4_win, v6_stall], // intentionally reversed to verify IPv6-first interleaving
            Duration::from_secs(2),
            Duration::from_millis(60),
            |addr| async move {
                if addr.is_ipv6() {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "simulated v6 blackhole",
                    ))
                } else {
                    Ok(addr)
                }
            },
        )
        .await
        .expect("IPv4 fallback should win after stagger delay");
        assert_eq!(winner, v4_win);
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(45) && elapsed < Duration::from_secs(1),
            "expected stagger-bounded fallback win, got {elapsed:?}"
        );

        // 3. Direct helper sets TCP_NODELAY on loopback IPv4.
        let live2 = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port2 = live2.local_addr().unwrap().port();
        let accept2 = tokio::spawn(async move {
            let (_s, _) = live2.accept().await.unwrap();
        });
        let s2 = connect_tcp_happy_eyeballs("127.0.0.1", port2, Duration::from_secs(2))
            .await
            .unwrap();
        assert!(s2.nodelay().unwrap());
        drop(s2);
        accept2.await.unwrap();
    }

    #[tokio::test]
    async fn connect_waits_for_setup_complete_retries_stale_resume_and_streams_valid_audio_json() {
        use std::sync::atomic::AtomicUsize;
        use tokio::net::TcpListener;
        use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
        use tokio_tungstenite::tungstenite::protocol::CloseFrame;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let received_audio = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let attempts_srv = Arc::clone(&attempts);
        let audio_srv = Arc::clone(&received_audio);

        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let attempt = attempts_srv.fetch_add(1, Ordering::SeqCst);
                let Some(Ok(Message::Text(setup_txt))) = ws.next().await else {
                    panic!("expected setup frame");
                };
                let setup_json: Value = serde_json::from_str(&setup_txt).unwrap();
                if attempt == 0 {
                    assert_eq!(
                        setup_json["setup"]["sessionResumption"]["handle"],
                        "expired-handle"
                    );
                    let _ = ws
                        .send(Message::Close(Some(CloseFrame {
                            code: CloseCode::Policy,
                            reason: "expired resumption handle".into(),
                        })))
                        .await;
                    continue;
                }
                assert_eq!(setup_json["setup"]["sessionResumption"], json!({}));
                ws.send(Message::Text(r#"{"setupComplete":{}}"#.into()))
                    .await
                    .unwrap();
                if let Some(Ok(Message::Text(audio_txt))) = ws.next().await {
                    let parsed: Value = serde_json::from_str(&audio_txt).unwrap();
                    audio_srv.lock().unwrap().push(parsed);
                }
                let _ = ws.close(None).await;
            }
        });

        let cfg = VoiceSessionConfig {
            model: DEFAULT_GEMINI_LIVE_MODEL.to_string(),
            system_instruction: "be brief".into(),
            voice: "Puck".into(),
            tools: vec![],
            manual_vad: false,
        };
        let opts = VoiceConnectOptions::default()
            .with_resume_handle(Some("expired-handle".into()))
            .with_uplink_batch_ms(0);
        let url = format!("ws://{addr}");
        let connected = connect_voice_session_to_url(&url, "secret", cfg, opts)
            .await
            .expect("stale resume handle must auto-recover via fresh retry");
        assert!(!connected.resumed, "retried session must be marked fresh");
        let reason = connected
            .resume_fallback_reason
            .as_deref()
            .expect("stale resume fallback must record diagnostic reason");
        assert!(
            reason.contains("expired resumption handle"),
            "unexpected fallback reason: {reason}"
        );
        assert!(!reason.contains("secret"), "secret must stay redacted");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert!(matches!(
            connected.session.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::SessionReady)
        ));

        let sample_pcm = vec![0x11u8, 0x22, 0x33, 0x44];
        connected.session.send_pcm16_16k(&sample_pcm).await.unwrap();
        let _ = connected.session.close().await;
        server.await.unwrap();

        let frames = received_audio.lock().unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["realtimeInput"]["audio"]["mimeType"], "audio/pcm;rate=16000");
        assert_eq!(
            frames[0]["realtimeInput"]["audio"]["data"],
            base64::engine::general_purpose::STANDARD.encode(&sample_pcm)
        );
    }

    #[tokio::test]
    async fn connect_falls_back_to_server_default_vad_on_1007() {
        use std::sync::atomic::AtomicUsize;
        use tokio::net::TcpListener;
        use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
        use tokio_tungstenite::tungstenite::protocol::CloseFrame;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_srv = Arc::clone(&attempts);

        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let attempt = attempts_srv.fetch_add(1, Ordering::SeqCst);
                let Some(Ok(Message::Text(setup_txt))) = ws.next().await else {
                    panic!("expected setup frame");
                };
                let setup_json: Value = serde_json::from_str(&setup_txt).unwrap();
                if attempt == 0 {
                    assert!(setup_json["setup"].get("realtimeInputConfig").is_some());
                    let _ = ws
                        .send(Message::Close(Some(CloseFrame {
                            code: CloseCode::Invalid,
                            reason: "1007 unknown VAD field".into(),
                        })))
                        .await;
                    continue;
                }
                assert!(setup_json["setup"].get("realtimeInputConfig").is_none());
                ws.send(Message::Text(r#"{"setupComplete":{}}"#.into()))
                    .await
                    .unwrap();
                let _ = ws.close(None).await;
            }
        });

        let cfg = VoiceSessionConfig {
            model: DEFAULT_GEMINI_LIVE_MODEL.to_string(),
            system_instruction: "be brief".into(),
            voice: "Puck".into(),
            tools: vec![],
            manual_vad: false,
        };
        let url = format!("ws://{addr}");
        let connected = connect_voice_session_to_url(&url, "", cfg, VoiceConnectOptions::default())
            .await
            .expect("1007 with custom VAD must auto-recover with server-default VAD");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        let _ = connected.session.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn connect_falls_back_to_server_default_vad_on_1007_with_live_device_state_prompt() {
        use std::sync::atomic::AtomicUsize;
        use tokio::net::TcpListener;
        use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
        use tokio_tungstenite::tungstenite::protocol::CloseFrame;

        for (close_reason, expect_history_kept) in [
            ("1007 unknown VAD field", true),
            ("1007 invalid argument", false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let attempts = Arc::new(AtomicUsize::new(0));
            let attempts_srv = Arc::clone(&attempts);
            let reason_owned = close_reason.to_string();

            let server = tokio::spawn(async move {
                for _ in 0..2 {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                    let attempt = attempts_srv.fetch_add(1, Ordering::SeqCst);
                    let Some(Ok(Message::Text(setup_txt))) = ws.next().await else {
                        panic!("expected setup frame");
                    };
                    let setup_json: Value = serde_json::from_str(&setup_txt).unwrap();
                    if attempt == 0 {
                        assert!(setup_json["setup"].get("historyConfig").is_some());
                        assert!(setup_json["setup"].get("realtimeInputConfig").is_some());
                        let _ = ws
                            .send(Message::Close(Some(CloseFrame {
                                code: CloseCode::Invalid,
                                reason: reason_owned.clone().into(),
                            })))
                            .await;
                        continue;
                    }
                    assert!(
                        setup_json["setup"].get("realtimeInputConfig").is_none(),
                        "retry must strip realtimeInputConfig for `{reason_owned}`"
                    );
                    assert_eq!(
                        setup_json["setup"].get("historyConfig").is_some(),
                        expect_history_kept,
                        "unexpected historyConfig presence for `{reason_owned}`"
                    );
                    ws.send(Message::Text(r#"{"setupComplete":{}}"#.into()))
                        .await
                        .unwrap();
                    let _ = ws.close(None).await;
                }
            });

            let cfg = VoiceSessionConfig {
                model: DEFAULT_GEMINI_LIVE_MODEL.to_string(),
                system_instruction: "be brief\n\n# Live Device State\nforeground=home".into(),
                voice: "Puck".into(),
                tools: vec![],
                manual_vad: false,
            };
            let url = format!("ws://{addr}");
            let connected =
                connect_voice_session_to_url(&url, "", cfg, VoiceConnectOptions::default())
                    .await
                    .expect("1007 with historyConfig + custom VAD must recover on single retry");
            assert_eq!(attempts.load(Ordering::SeqCst), 2);
            let _ = connected.session.close().await;
            server.await.unwrap();
        }
    }

    #[tokio::test]
    #[ignore = "live 0 dB Gemini Live API verification (requires GEMINI_API_KEY)"]
    async fn live_gemini_38_session_resumption_retains_context_across_reconnect() {
        let api_key = std::env::var("GEMINI_API_KEY")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .expect("GEMINI_API_KEY required for ignored live test");
        let cfg = VoiceSessionConfig {
            model: "models/gemini-3.8-live".to_string(),
            system_instruction:
                "You are a concise voice assistant. Reply in one short English sentence.".into(),
            voice: "Puck".into(),
            tools: vec![],
            manual_vad: false,
        };

        let first = connect_voice_session(&api_key, cfg.clone(), VoiceConnectOptions::default())
            .await
            .expect("initial gemini-3.8-live connect must succeed");
        first
            .session
            .send_text("Remember this secret word for our next turn: albatross. Just say ok.")
            .await
            .unwrap();

        let mut handle: Option<String> = None;
        let mut turn1_done = false;
        let deadline1 = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline1 && !(turn1_done && handle.is_some()) {
            match first.session.next_event(Duration::from_secs(5)).await {
                Ok(Some(VoiceEvent::ResumeToken(tok))) => handle = Some(tok),
                Ok(Some(VoiceEvent::TurnComplete)) => turn1_done = true,
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        let _ = first.session.close().await;
        let tok = handle.expect("gemini-3.8-live must emit sessionResumptionUpdate.newHandle");
        assert!(turn1_done, "turn 1 must complete before reconnect");

        let resumed = connect_voice_session(
            &api_key,
            cfg,
            VoiceConnectOptions::default().with_resume_handle(Some(tok)),
        )
        .await
        .expect("resumed gemini-3.8-live connect must succeed");
        assert!(
            resumed.resumed && resumed.resume_fallback_reason.is_none(),
            "expected clean resume without fallback, got resumed={} reason={:?}",
            resumed.resumed,
            resumed.resume_fallback_reason
        );

        resumed
            .session
            .send_text("What was the secret word I just asked you to remember?")
            .await
            .unwrap();

        let mut transcript = String::new();
        let mut audio_bytes = 0usize;
        let deadline2 = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline2 {
            match resumed.session.next_event(Duration::from_secs(6)).await {
                Ok(Some(VoiceEvent::OutputTranscript(t))) => transcript.push_str(&t),
                Ok(Some(VoiceEvent::AudioPcm24k(b))) => audio_bytes += b.len(),
                Ok(Some(VoiceEvent::TurnComplete)) => {
                    if audio_bytes > 0 || !transcript.is_empty() {
                        break;
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        let _ = resumed.session.close().await;
        assert!(audio_bytes > 0, "resumed turn must produce audio");
        assert!(
            transcript.to_ascii_lowercase().contains("albatross"),
            "resumed session lost context; transcript={transcript:?}"
        );
    }

    #[tokio::test]
    async fn strip_confirmed_keys_prevents_voice_gate_confirm_smuggling() {
        let dir = tempdir().unwrap();
        let mut cfg = QuackRuntimeConfig::new(dir.path());
        cfg.home_adapter = Some(Arc::new(MockHomeAdapter::sample_household()));
        cfg.safety
            .allowed_ha_entities
            .insert("cover.living_room_shutter".into());
        let rt = QuackRuntime::new(cfg).unwrap();

        for smuggled in ["conf\u{200B}irmed", "conf\u{E0001}irmed"] {
            let mut safe_args = json!({
                "entity_id": "cover.living_room_shutter",
                "action": "close",
            });
            safe_args
                .as_object_mut()
                .unwrap()
                .insert(smuggled.into(), json!(true));
            crate::policy::strip_confirmed_keys(&mut safe_args);
            assert!(safe_args.get(smuggled).is_none());
            assert!(safe_args.get("confirmed").is_none());

            let res = rt
                .invoke(CallerPrincipal::FamilyVoice, "home.set", safe_args)
                .await;
            assert!(res.ok, "{:?}", res.output);
            assert_eq!(res.output["status"], "confirmation_required");
        }
    }

    #[test]
    fn interruption_precedes_same_frame_input_and_completion() {
        let events = TungsteniteGeminiLiveSession::parse_frame(
            r#"{"serverContent":{"inputTranscription":{"text":"stop","finished":true},"interrupted":true,"turnComplete":true}}"#,
        ).unwrap();
        assert!(matches!(events.as_slice(), [
            VoiceEvent::Interrupted, VoiceEvent::InputTranscript(text),
            VoiceEvent::InputTranscriptComplete(None)
        ] if text == "stop"), "{events:?}");
    }

    #[test]
    fn interrupted_and_turn_complete_in_same_frame_emits_only_interrupted() {
        let events = TungsteniteGeminiLiveSession::parse_frame(
            r#"{"serverContent":{"interrupted":true,"turnComplete":true}}"#,
        )
        .unwrap();
        assert!(
            matches!(events.as_slice(), [VoiceEvent::Interrupted]),
            "expected only VoiceEvent::Interrupted, got {events:?}"
        );
    }

    #[tokio::test]
    async fn gemini_38_live_absorbs_tool_call_subturn_complete_before_and_after_tool_response() {
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await; // setup
            ws.send(Message::Text(r#"{"setupComplete":{}}"#.into()))
                .await
                .unwrap();

            // Case 1a: toolCall + immediate pre-tool turnComplete BEFORE client sends toolResponse.
            ws.send(Message::Text(
                r#"{"toolCall":{"functionCalls":[{"id":"c1","name":"sounds","args":{"action":"play","subject":"duck"}}]}}"#.into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                r#"{"serverContent":{"generationComplete":true,"turnComplete":true}}"#.into(),
            ))
            .await
            .unwrap();
            // Receive toolResponse for c1, then emit post-tool spoken reply + real turnComplete.
            let _ = ws.next().await;
            ws.send(Message::Text(
                r#"{"serverContent":{"outputTranscription":{"text":"Here's a duck."},"modelTurn":{"parts":[{"inlineData":{"mimeType":"audio/pcm;rate=24000","data":"AAAA"}}]}}}"#.into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(r#"{"serverContent":{"turnComplete":true}}"#.into()))
                .await
                .unwrap();

            // Case 1b: toolCall -> fast client sends toolResponse FIRST -> in-flight pre-tool
            // turnComplete arrives right AFTER toolResponse (Unit 01 turn 43 race!).
            ws.send(Message::Text(
                r#"{"toolCall":{"functionCalls":[{"id":"c2","name":"sounds","args":{"action":"replay"}}]}}"#.into(),
            ))
            .await
            .unwrap();
            let _ = ws.next().await; // fast toolResponse arrives before pre-tool turnComplete
            ws.send(Message::Text(r#"{"serverContent":{"turnComplete":true}}"#.into()))
                .await
                .unwrap();
            ws.send(Message::Text(
                r#"{"serverContent":{"outputTranscription":{"text":"Again!"},"modelTurn":{"parts":[{"inlineData":{"mimeType":"audio/pcm;rate=24000","data":"AQID"}}]}}}"#.into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(r#"{"serverContent":{"turnComplete":true}}"#.into()))
                .await
                .unwrap();
            let _ = ws.close(None).await;
        });

        let cfg = VoiceSessionConfig {
            model: "models/gemini-3.8-live".to_string(),
            system_instruction: "be brief".into(),
            voice: DEFAULT_GEMINI_LIVE_VOICE.to_string(),
            tools: vec![],
            manual_vad: false,
        };
        assert!(gemini_live_emits_tool_call_turn_complete(&cfg.model));
        assert!(!gemini_live_emits_tool_call_turn_complete(
            "models/gemini-2.5-flash-native-audio-preview-12-2025"
        ));

        let url = format!("ws://{addr}");
        let connected = connect_voice_session_to_url(&url, "", cfg, VoiceConnectOptions::default())
            .await
            .unwrap();
        let s = connected.session;
        assert!(matches!(
            s.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::SessionReady)
        ));

        // Turn 1 (Case 1a): ToolCall -> send_tool_response -> must NOT receive premature TurnComplete!
        assert!(matches!(
            s.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::ToolCall { ref call_id, .. }) if call_id == "c1"
        ));
        s.send_tool_response("c1", "sounds", json!({"status": "playing"}))
            .await
            .unwrap();
        let next1 = s.next_event(Duration::from_secs(2)).await.unwrap();
        assert!(
            matches!(
                next1,
                Some(VoiceEvent::AudioPcm24k(_)) | Some(VoiceEvent::OutputTranscript(_))
            ),
            "pre-tool TurnComplete must be absorbed before post-tool reply, got {next1:?}"
        );
        // Drain remaining event(s) until real TurnComplete.
        let mut saw_tc1 = false;
        for _ in 0..4 {
            if matches!(
                s.next_event(Duration::from_secs(2)).await.unwrap(),
                Some(VoiceEvent::TurnComplete)
            ) {
                saw_tc1 = true;
                break;
            }
        }
        assert!(saw_tc1, "expected final post-tool TurnComplete for turn 1");

        // Turn 2 (Case 1b): ToolCall -> fast send_tool_response -> in-flight pre-tool TurnComplete
        // must ALSO be absorbed before post-tool audio!
        assert!(matches!(
            s.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::ToolCall { ref call_id, .. }) if call_id == "c2"
        ));
        s.send_tool_response("c2", "sounds", json!({"status": "replaying"}))
            .await
            .unwrap();
        let next2 = s.next_event(Duration::from_secs(2)).await.unwrap();
        assert!(
            matches!(
                next2,
                Some(VoiceEvent::AudioPcm24k(_)) | Some(VoiceEvent::OutputTranscript(_))
            ),
            "in-flight pre-tool TurnComplete after fast toolResponse must be absorbed, got {next2:?}"
        );
        let mut saw_tc2 = false;
        for _ in 0..4 {
            if matches!(
                s.next_event(Duration::from_secs(2)).await.unwrap(),
                Some(VoiceEvent::TurnComplete)
            ) {
                saw_tc2 = true;
                break;
            }
        }
        assert!(saw_tc2, "expected final post-tool TurnComplete for turn 2");
        let _ = s.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn lagging_pre_tool_transcript_never_leaks_subturn_complete_as_second_turn() {
        use tokio::net::TcpListener;

        const POST_TOOL_AUDIO: &str = r#"{"serverContent":{"outputTranscription":{"text":"Here it is."},"modelTurn":{"parts":[{"inlineData":{"mimeType":"audio/pcm;rate=24000","data":"AAAA"}}]}}}"#;
        const TURN_COMPLETE: &str = r#"{"serverContent":{"turnComplete":true}}"#;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await; // setup
            ws.send(Message::Text(r#"{"setupComplete":{}}"#.into())).await.unwrap();

            // c1: the pre-tool lead-in's transcription lags behind `toolCall`, then the sub-turn
            // `turnComplete` arrives before the client answers.
            for frame in [
                r#"{"toolCall":{"functionCalls":[{"id":"c1","name":"canvas_show","args":{}}]}}"#,
                r#"{"serverContent":{"outputTranscription":{"text":"Sure, opening it."}}}"#,
                TURN_COMPLETE,
            ] {
                ws.send(Message::Text(frame.into())).await.unwrap();
            }
            let _ = ws.next().await; // toolResponse c1
            ws.send(Message::Text(POST_TOOL_AUDIO.into())).await.unwrap();
            ws.send(Message::Text(TURN_COMPLETE.into())).await.unwrap();

            // c2: the client answers fast and the lagging lead-in transcript lands after it.
            ws.send(Message::Text(
                r#"{"toolCall":{"functionCalls":[{"id":"c2","name":"canvas_close","args":{}}]}}"#.into(),
            ))
            .await
            .unwrap();
            let _ = ws.next().await; // toolResponse c2
            for frame in [
                r#"{"serverContent":{"outputTranscription":{"text":"Closing."}}}"#,
                TURN_COMPLETE,
                POST_TOOL_AUDIO,
                TURN_COMPLETE,
            ] {
                ws.send(Message::Text(frame.into())).await.unwrap();
            }

            // c3: a provider that skips the sub-turn frame must still deliver its final turnComplete.
            ws.send(Message::Text(
                r#"{"toolCall":{"functionCalls":[{"id":"c3","name":"sounds","args":{"action":"create"}}]}}"#.into(),
            ))
            .await
            .unwrap();
            let _ = ws.next().await; // toolResponse c3
            ws.send(Message::Text(POST_TOOL_AUDIO.into())).await.unwrap();
            ws.send(Message::Text(TURN_COMPLETE.into())).await.unwrap();

            // c4: a provider that skips the sub-turn frame AND obeys "stay silent" (0 audio chunks)
            // must deliver its final turnComplete once the brief post-response grace elapses.
            ws.send(Message::Text(
                r#"{"toolCall":{"functionCalls":[{"id":"c4","name":"canvas_show","args":{}}]}}"#.into(),
            ))
            .await
            .unwrap();
            let _ = ws.next().await; // toolResponse c4
            tokio::time::sleep(TOOL_CALL_SUBTURN_COMPLETE_GRACE + Duration::from_millis(50)).await;
            ws.send(Message::Text(TURN_COMPLETE.into())).await.unwrap();
            let _ = ws.close(None).await;
        });

        let cfg = VoiceSessionConfig {
            model: DEFAULT_GEMINI_LIVE_MODEL.to_string(),
            system_instruction: "be brief".into(),
            voice: DEFAULT_GEMINI_LIVE_VOICE.to_string(),
            tools: vec![],
            manual_vad: false,
        };
        assert!(gemini_live_emits_tool_call_turn_complete(&cfg.model));
        let url = format!("ws://{addr}");
        let s = connect_voice_session_to_url(&url, "", cfg, VoiceConnectOptions::default())
            .await
            .unwrap()
            .session;
        assert!(matches!(
            s.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::SessionReady)
        ));

        // Events observed up to (and including) the first TurnComplete the caller sees.
        async fn until_turn_complete(s: &dyn VoiceSession) -> Vec<VoiceEvent> {
            let mut seen = Vec::new();
            for _ in 0..8 {
                let evt = s.next_event(Duration::from_secs(2)).await.unwrap().unwrap();
                let done = matches!(evt, VoiceEvent::TurnComplete);
                seen.push(evt);
                if done {
                    break;
                }
            }
            seen
        }
        let audio_before_turn_complete = |seen: &[VoiceEvent]| {
            matches!(seen.last(), Some(VoiceEvent::TurnComplete))
                && seen.iter().any(|e| matches!(e, VoiceEvent::AudioPcm24k(_)))
        };

        assert!(matches!(
            s.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::ToolCall { ref call_id, .. }) if call_id == "c1"
        ));
        assert!(matches!(
            s.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::OutputTranscript(_))
        ));
        s.send_tool_response("c1", "canvas_show", json!({"ok": true})).await.unwrap();
        let turn1 = until_turn_complete(s.as_ref()).await;
        assert!(
            audio_before_turn_complete(&turn1),
            "lagging pre-tool transcript leaked the sub-turn TurnComplete: {turn1:?}"
        );

        assert!(matches!(
            s.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::ToolCall { ref call_id, .. }) if call_id == "c2"
        ));
        s.send_tool_response("c2", "canvas_close", json!({"ok": true})).await.unwrap();
        let turn2 = until_turn_complete(s.as_ref()).await;
        assert!(
            audio_before_turn_complete(&turn2),
            "transcript after a fast toolResponse leaked the sub-turn TurnComplete: {turn2:?}"
        );

        assert!(matches!(
            s.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::ToolCall { ref call_id, .. }) if call_id == "c3"
        ));
        s.send_tool_response("c3", "sounds", json!({"ok": true})).await.unwrap();
        let turn3 = until_turn_complete(s.as_ref()).await;
        assert!(
            audio_before_turn_complete(&turn3),
            "post-tool audio must release the final TurnComplete: {turn3:?}"
        );

        assert!(matches!(
            s.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::ToolCall { ref call_id, .. }) if call_id == "c4"
        ));
        s.send_tool_response("c4", "canvas_show", json!({"ok": true, "status": "already_applied"}))
            .await
            .unwrap();
        let turn4 = s.next_event(Duration::from_secs(2)).await.unwrap();
        assert!(
            matches!(turn4, Some(VoiceEvent::TurnComplete)),
            "silent post-tool TurnComplete after grace must be delivered, not swallowed: {turn4:?}"
        );
        let _ = s.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn multi_call_tool_call_batches_function_responses_into_one_tool_response_frame() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await; // setup
            ws.send(Message::Text(json!({"setupComplete": {}}).to_string().into()))
                .await
                .unwrap();

            // 1. Multi-call batch: cancel + set in ONE toolCall message.
            ws.send(Message::Text(
                json!({
                    "toolCall": {
                        "functionCalls": [
                            {"id": "c-cancel", "name": "timer", "args": {"action": "cancel", "id": "timer-1"}},
                            {"id": "c-set", "name": "timer", "args": {"action": "set", "duration_secs": 300}}
                        ]
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            let msg = ws.next().await.unwrap().unwrap();
            let parsed: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            let responses = parsed
                .pointer("/toolResponse/functionResponses")
                .and_then(Value::as_array)
                .expect("expected batched toolResponse.functionResponses array");
            assert_eq!(
                responses.len(),
                2,
                "sibling functionCalls from one toolCall must flush in ONE toolResponse frame"
            );
            assert_eq!(responses[0]["id"], json!("c-cancel"));
            assert_eq!(responses[1]["id"], json!("c-set"));

            // 2. Partial cancellation (removing buffered reply for cancelled sibling + flushing remaining):
            ws.send(Message::Text(
                json!({
                    "toolCall": {
                        "functionCalls": [
                            {"id": "c-keep", "name": "timer", "args": {"action": "list"}},
                            {"id": "c-drop", "name": "music", "args": {"action": "play"}},
                            {"id": "c-drop2", "name": "music", "args": {"action": "pause"}}
                        ]
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
            ws.send(Message::Text(
                json!({"toolCallCancellation": {"ids": ["c-drop", "c-drop2"]}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();

            let msg2 = ws.next().await.unwrap().unwrap();
            let parsed2: Value = serde_json::from_str(msg2.to_text().unwrap()).unwrap();
            let responses2 = parsed2
                .pointer("/toolResponse/functionResponses")
                .and_then(Value::as_array)
                .expect("expected flushed non-cancelled toolResponse");
            assert_eq!(responses2.len(), 1, "cancelled buffered reply c-drop must be stripped");
            assert_eq!(responses2[0]["id"], json!("c-keep"));

            // 3. Previously-seen ID (`c-cancel`) + over-length ID paired with new valid sibling (`c-fresh`):
            //    only `c-fresh` is admitted so `c-fresh` flushes immediately without stranding.
            let huge_id = "x".repeat(MAX_VOICE_TOOL_CALL_ID_BYTES + 10);
            ws.send(Message::Text(
                json!({
                    "toolCall": {
                        "functionCalls": [
                            {"id": "c-cancel", "name": "timer", "args": {"action": "list"}},
                            {"id": huge_id, "name": "timer", "args": {"action": "list"}},
                            {"id": "c-fresh", "name": "clock_now", "args": {}}
                        ]
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            let msg3 = ws.next().await.unwrap().unwrap();
            let parsed3: Value = serde_json::from_str(msg3.to_text().unwrap()).unwrap();
            let responses3 = parsed3
                .pointer("/toolResponse/functionResponses")
                .and_then(Value::as_array)
                .expect("expected immediate flush for valid sibling alongside rejected IDs");
            assert_eq!(responses3.len(), 1);
            assert_eq!(responses3[0]["id"], json!("c-fresh"));
            // 4. Duplicate delivery of `c-dup-a` while batch `[c-dup-a, c-dup-b]` is still pending
            //    must NOT cancel or remove `c-dup-a`'s buffered receipt before `c-dup-b` settles.
            ws.send(Message::Text(
                json!({
                    "toolCall": {
                        "functionCalls": [
                            {"id": "c-dup-a", "name": "timer", "args": {"action": "set", "duration_secs": 60}},
                            {"id": "c-dup-b", "name": "clock_now", "args": {}}
                        ]
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            ws.send(Message::Text(
                json!({
                    "toolCall": {
                        "functionCalls": [
                            {"id": "c-dup-a", "name": "timer", "args": {"action": "set", "duration_secs": 60}}
                        ]
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            let msg4 = ws.next().await.unwrap().unwrap();
            let parsed4: Value = serde_json::from_str(msg4.to_text().unwrap()).unwrap();
            let responses4 = parsed4
                .pointer("/toolResponse/functionResponses")
                .and_then(Value::as_array)
                .expect("expected intact [c-dup-a, c-dup-b] batch after duplicate delivery");
            assert_eq!(responses4.len(), 2, "duplicate delivery must not strip original c-dup-a receipt");
            assert_eq!(responses4[0]["id"], json!("c-dup-a"));
            assert_eq!(responses4[1]["id"], json!("c-dup-b"));
        });

        let cfg = VoiceSessionConfig {
            model: DEFAULT_GEMINI_LIVE_MODEL.to_string(),
            system_instruction: "be brief".into(),
            voice: DEFAULT_GEMINI_LIVE_VOICE.to_string(),
            tools: vec![],
            manual_vad: false,
        };
        let url = format!("ws://{addr}");
        let s = connect_voice_session_to_url(&url, "", cfg, VoiceConnectOptions::default())
            .await
            .unwrap()
            .session;
        assert!(matches!(
            s.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::SessionReady)
        ));
        assert!(matches!(
            s.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::ToolCall { ref call_id, .. }) if call_id == "c-cancel"
        ));
        assert!(matches!(
            s.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::ToolCall { ref call_id, .. }) if call_id == "c-set"
        ));
        s.send_tool_response("c-cancel", "timer", json!({"ok": true}))
            .await
            .unwrap();
        s.send_tool_response("c-set", "timer", json!({"ok": true}))
            .await
            .unwrap();

        assert!(matches!(
            s.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::ToolCall { ref call_id, .. }) if call_id == "c-keep"
        ));
        assert!(matches!(
            s.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::ToolCall { ref call_id, .. }) if call_id == "c-drop"
        ));
        assert!(matches!(
            s.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::ToolCall { ref call_id, .. }) if call_id == "c-drop2"
        ));
        // Buffer both c-keep and c-drop; then cancel c-drop and c-drop2 via cancel-safe settle.
        s.send_tool_response("c-keep", "timer", json!({"ok": true}))
            .await
            .unwrap();
        s.send_tool_response("c-drop", "music", json!({"ok": true}))
            .await
            .unwrap();
        let cancelled = match s.next_event(Duration::from_secs(2)).await.unwrap() {
            Some(VoiceEvent::ToolCallCancelled(ids)) => ids,
            other => panic!("expected ToolCallCancelled, got {other:?}"),
        };
        s.settle_tool_call_batch(&cancelled).await.unwrap();

        // Drain the 3 calls from frame 3 (duplicate c-cancel, over-length ID, valid c-fresh).
        for _ in 0..3 {
            let _ = s.next_event(Duration::from_secs(2)).await.unwrap();
        }
        // Only c-fresh is dispatched by bridge -> must flush immediately without waiting for rejected IDs.
        s.send_tool_response("c-fresh", "clock_now", json!({"ok": true}))
            .await
            .unwrap();

        // Case 4: Batch [c-dup-a, c-dup-b]; buffer c-dup-a, observe duplicate c-dup-a while batch
        // still pending (`has_pending_batch_siblings`), ignore duplicate, then finish c-dup-b.
        assert!(matches!(
            s.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::ToolCall { ref call_id, .. }) if call_id == "c-dup-a"
        ));
        assert!(s.has_pending_batch_siblings(&["c-dup-a"]));
        assert!(!s.has_pending_batch_siblings(&["c-dup-a", "c-dup-b"]));
        assert!(matches!(
            s.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::ToolCall { ref call_id, .. }) if call_id == "c-dup-b"
        ));
        s.send_tool_response("c-dup-a", "timer", json!({"ok": true}))
            .await
            .unwrap();
        assert!(matches!(
            s.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::ToolCall { ref call_id, .. }) if call_id == "c-dup-a"
        ));
        // Duplicate c-dup-a is simply ignored without calling settle_tool_call_batch.
        s.send_tool_response("c-dup-b", "clock_now", json!({"ok": true}))
            .await
            .unwrap();

        let _ = s.close().await;
        server.await.unwrap();
    }

    #[test]
    fn sanitize_output_transcript_strips_gemini_control_tokens_en_he_and_utf8() {
        // Exact live hardware regressions
        assert_eq!(
            sanitize_output_transcript_delta("Here's a Honey Bee!<no speech>{pause}"),
            "Here's a Honey Bee!"
        );
        assert_eq!(
            sanitize_output_transcript_delta("הנה חתול קליקו.<no speech>{pause}"),
            "הנה חתול קליקו."
        );
        assert_eq!(
            sanitize_transcript_text("  Here's a Honey Bee!<NO SPEECH>{PAUSE}  "),
            "Here's a Honey Bee!"
        );
        assert_eq!(
            sanitize_transcript_text("הנה חתול קליקו.<nospeech><pause><noise><silence>"),
            "הנה חתול קליקו."
        );
        // Preserves streaming word boundary spaces when no control token removed
        assert_eq!(sanitize_output_transcript_delta(" world"), " world");
        assert_eq!(sanitize_output_transcript_delta("Hello "), "Hello ");
        // Collapses double space introduced when stripping a middle control token
        assert_eq!(
            sanitize_output_transcript_delta("Hello <pause> world"),
            "Hello world"
        );
        assert_eq!(
            sanitize_output_transcript_delta("שלום <no speech> עולם"),
            "שלום עולם"
        );
        // Pure control-token deltas reduce cleanly to empty string
        assert_eq!(sanitize_output_transcript_delta("<no speech>{pause}"), "");
        assert_eq!(sanitize_output_transcript_delta("  <silence>  "), "");
        // Multi-byte UTF-8 and non-control angle/curly text remain untouched without char-boundary panics
        assert_eq!(
            sanitize_output_transcript_delta("Привет!<noise> 2 < 3 {ok} א<ב>ג {א}"),
            "Привет! 2 < 3 {ok} א<ב>ג {א}"
        );
        assert_eq!(
            sanitize_output_transcript_delta("<no speech>שלום"),
            "שלום"
        );
        assert_eq!(sanitize_output_transcript_delta("Hello <speech> world"), "Hello world");
        assert_eq!(sanitize_output_transcript_delta("</speech>[speech]{speech}"), "");
        assert_eq!(sanitize_output_transcript_delta("<no_speech><no-speech><ctrl46>"), "");
        assert_eq!(
            sanitize_live_output_caption("Here's a duck! <no "),
            "Here's a duck!"
        );
        assert_eq!(sanitize_live_output_caption("Hello </spe"), "Hello");
        assert_eq!(sanitize_live_output_caption("2 < 3"), "2 < 3");
        assert_eq!(sanitize_transcript_text("speech> Hello"), "Hello");
        assert_eq!(
            sanitize_transcript_text("That was a great speech."),
            "That was a great speech."
        );

        // Standalone unbracketed meta-ASR phrases strip cleanly without harming real sentences.
        for leaked in [
            "No speech",
            "no speech.",
            "  NO SPEECH! ",
            "empty audio",
            "Empty audio.",
            "Silence.",
            "inaudible",
            "<no speech> No speech.",
        ] {
            assert_eq!(
                sanitize_output_transcript_delta(leaked),
                "",
                "expected standalone meta-ASR delta {leaked:?} to strip"
            );
            assert_eq!(
                sanitize_transcript_text(leaked),
                "",
                "expected standalone meta-ASR text {leaked:?} to strip"
            );
            assert!(is_standalone_meta_asr_phrase(
                &sanitize_live_output_caption(leaked)
            ) || sanitize_live_output_caption(leaked).is_empty());
        }
        for valid_sentence in [
            "No speech is needed right now.",
            "There was silence in the forest.",
            "The microphone sounded inaudible earlier.",
            "I cleared empty audio buffers.",
            "Here's a cow!",
        ] {
            assert_eq!(sanitize_transcript_text(valid_sentence), valid_sentence);
        }
        assert_eq!(
            sanitize_transcript_text("No speech.\nHere's a cow!"),
            "Here's a cow!"
        );

        // Wire-level parse_frame strips unbracketed standalone meta-ASR phrases too.
        let bare_meta = json!({
            "serverContent": {
                "outputTranscription": { "text": "No speech." }
            }
        });
        assert!(
            TungsteniteGeminiLiveSession::parse_frame(&bare_meta.to_string())
                .unwrap()
                .is_empty()
        );

        // Wire-level parse_frame strips control tokens and omits pure-token OutputTranscripts
        let frame_with_text = json!({
            "serverContent": {
                "outputTranscription": { "text": "הנה חתול קליקו.<no speech>{pause}" }
            }
        });
        let evts =
            TungsteniteGeminiLiveSession::parse_frame(&frame_with_text.to_string()).unwrap();
        assert_eq!(evts.len(), 1);
        assert!(matches!(
            &evts[0],
            VoiceEvent::OutputTranscript(s) if s == "הנה חתול קליקו."
        ));

        let frame_only_tokens = json!({
            "serverContent": {
                "outputTranscription": { "text": "<no speech>{pause}" }
            }
        });
        let evts2 =
            TungsteniteGeminiLiveSession::parse_frame(&frame_only_tokens.to_string()).unwrap();
        assert!(evts2.is_empty());
    }

    #[tokio::test]
    async fn tungstenite_send_tool_response_batch_coalesces_cross_frame_calls_into_one_wire_frame() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await; // setup
            ws.send(Message::Text(json!({"setupComplete": {}}).to_string().into()))
                .await
                .unwrap();

            // Two separate single-call toolCall frames back-to-back (e.g. timer cancel then timer set).
            ws.send(Message::Text(
                json!({
                    "toolCall": {
                        "functionCalls": [
                            {"id": "xf-cancel", "name": "timer", "args": {"action": "cancel"}}
                        ]
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({
                    "toolCall": {
                        "functionCalls": [
                            {"id": "xf-set", "name": "timer", "args": {"action": "set", "duration_secs": 300}}
                        ]
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            let msg = ws.next().await.unwrap().unwrap();
            let parsed: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            let responses = parsed
                .pointer("/toolResponse/functionResponses")
                .and_then(Value::as_array)
                .expect("expected coalesced cross-frame toolResponse");
            assert_eq!(responses.len(), 2);
            assert_eq!(responses[0]["id"], json!("xf-cancel"));
            assert_eq!(responses[1]["id"], json!("xf-set"));
        });

        let cfg = VoiceSessionConfig {
            model: DEFAULT_GEMINI_LIVE_MODEL.to_string(),
            system_instruction: "be brief".into(),
            voice: DEFAULT_GEMINI_LIVE_VOICE.to_string(),
            tools: vec![],
            manual_vad: false,
        };
        let url = format!("ws://{addr}");
        let s = connect_voice_session_to_url(&url, "", cfg, VoiceConnectOptions::default())
            .await
            .unwrap()
            .session;
        let _ = s.next_event(Duration::from_secs(2)).await.unwrap(); // SessionReady
        let e1 = s.next_event(Duration::from_secs(2)).await.unwrap().unwrap();
        let e2 = s.next_event(Duration::from_secs(2)).await.unwrap().unwrap();
        assert!(matches!(e1, VoiceEvent::ToolCall { .. }));
        assert!(matches!(e2, VoiceEvent::ToolCall { .. }));

        s.send_tool_response_batch(vec![
            ("xf-cancel".into(), "timer".into(), json!({"ok": true})),
            ("xf-set".into(), "timer".into(), json!({"ok": true, "duration_secs": 300})),
        ])
        .await
        .unwrap();
        s.close().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn stage_tool_responses_coalesces_media_stop_with_batch_siblings_into_one_frame() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _setup = ws.next().await.unwrap().unwrap();
            ws.send(Message::Text(json!({ "setupComplete": {} }).to_string().into()))
                .await
                .unwrap();
            ws.send(Message::Text(
                json!({
                    "toolCall": {
                        "functionCalls": [
                            { "id": "c-home", "name": "home_control", "args": {} },
                            { "id": "c-stop", "name": "media_stop", "args": {} }
                        ]
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            let msg = ws.next().await.unwrap().unwrap();
            let v: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            let responses = v["toolResponse"]["functionResponses"]
                .as_array()
                .expect("media_stop and sibling must coalesce into one toolResponse frame");
            assert_eq!(responses.len(), 2);
            assert_eq!(responses[0]["id"], json!("c-stop"));
            assert_eq!(responses[1]["id"], json!("c-home"));
        });

        let cfg = VoiceSessionConfig {
            model: DEFAULT_GEMINI_LIVE_MODEL.to_string(),
            system_instruction: "be brief".into(),
            voice: DEFAULT_GEMINI_LIVE_VOICE.to_string(),
            tools: vec![],
            manual_vad: false,
        };
        let url = format!("ws://{addr}");
        let s = connect_voice_session_to_url(&url, "", cfg, VoiceConnectOptions::default())
            .await
            .unwrap()
            .session;
        let _ = s.next_event(Duration::from_secs(2)).await.unwrap();
        let e1 = s.next_event(Duration::from_secs(2)).await.unwrap().unwrap();
        let e2 = s.next_event(Duration::from_secs(2)).await.unwrap().unwrap();
        assert!(matches!(e1, VoiceEvent::ToolCall { .. }));
        assert!(matches!(e2, VoiceEvent::ToolCall { .. }));

        s.send_tool_response_batch(vec![("c-stop".into(), "media_stop".into(), json!({"ok": true}))])
            .await
            .unwrap();
        s.send_tool_response_batch(vec![("c-home".into(), "home_control".into(), json!({"ok": true}))])
            .await
            .unwrap();
        s.close().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn silent_context_and_non_personal_screen_frame_wire_contract() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            // Consume setup frame.
            let _setup = ws.next().await.unwrap().unwrap();
            ws.send(Message::Text(r#"{"setupComplete":{}}"#.into()))
                .await
                .unwrap();

            // 1. Silent context update frame (`turnComplete: false`).
            let m1 = ws.next().await.unwrap().unwrap();
            let v1: Value = serde_json::from_str(m1.to_text().unwrap()).unwrap();
            assert_eq!(v1["clientContent"]["turnComplete"], json!(false));
            assert!(
                v1["clientContent"]["turns"][0]["parts"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("Sound Pack Tractor")
            );

            // 2. Non-personal screen frame (`inlineData` JPEG + `turnComplete: false`).
            let m2 = ws.next().await.unwrap().unwrap();
            let v2: Value = serde_json::from_str(m2.to_text().unwrap()).unwrap();
            assert_eq!(v2["clientContent"]["turnComplete"], json!(false));
            let parts = v2["clientContent"]["turns"][0]["parts"].as_array().unwrap();
            assert_eq!(parts.len(), 2);
            let caption_text = parts[0]["text"].as_str().unwrap();
            assert!(
                caption_text.starts_with(
                    "[Non-personal screen visual] (silent background reference only;"
                ) && caption_text.contains("Tractor"),
                "unexpected screen frame caption: {caption_text}"
            );
            assert_eq!(parts[1]["inlineData"]["mimeType"], json!("image/jpeg"));
            assert!(!parts[1]["inlineData"]["data"].as_str().unwrap().is_empty());
        });

        let cfg = VoiceSessionConfig {
            model: DEFAULT_GEMINI_LIVE_MODEL.to_string(),
            system_instruction: "be brief".into(),
            voice: DEFAULT_GEMINI_LIVE_VOICE.to_string(),
            tools: vec![],
            manual_vad: false,
        };
        let url = format!("ws://{addr}");
        let s = connect_voice_session_to_url(&url, "", cfg, VoiceConnectOptions::default())
            .await
            .unwrap()
            .session;
        let _ = s.next_event(Duration::from_secs(2)).await.unwrap();

        s.send_silent_context("active_app=sounds | sound=Sound Pack Tractor")
            .await
            .unwrap();
        // Reject non-JPEG and truncated/undecodable JPEG payloads cleanly.
        assert!(
            s.send_non_personal_screen_frame(b"not-a-jpeg", "bad")
                .await
                .is_err()
        );
        let fake_jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0xFF, 0xD9];
        assert!(
            s.send_non_personal_screen_frame(&fake_jpeg, "truncated")
                .await
                .is_err()
        );
        // Accept real decodable bounded EXIF-free JPEG.
        let mut real_jpeg = Vec::new();
        let img = image::RgbImage::from_pixel(16, 16, image::Rgb([30, 120, 210]));
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut real_jpeg, 70)
            .encode_image(&img)
            .unwrap();
        s.send_non_personal_screen_frame(&real_jpeg, "Tractor (photo 2/4)")
            .await
            .unwrap();

        s.close().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn guarded_endpoint_is_rejected_when_websocket_backpressure_clears() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (resume_reads, wait_to_read) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let _setup = socket.next().await.unwrap().unwrap();
            socket.send(Message::Text(r#"{"setupComplete":{}}"#.into())).await.unwrap();
            wait_to_read.await.unwrap();
            let _fill = socket.next().await.unwrap().unwrap();
            let sentinel = socket.next().await.unwrap().unwrap();
            assert!(sentinel.to_text().unwrap().contains("after-backpressure"));
        });
        let session = TungsteniteGeminiLiveSession::connect_to_url_with_options(
            &format!("ws://{addr}"),
            "",
            VoiceSessionConfig {
                model: DEFAULT_GEMINI_LIVE_MODEL.to_string(),
                system_instruction: "be brief".into(),
                voice: DEFAULT_GEMINI_LIVE_VOICE.to_string(),
                tools: vec![],
                manual_vad: false,
            },
            VoiceConnectOptions::default(),
        ).await.unwrap();
        // Leave earlier data blocked inside the WebSocket and release the outer sink mutex.
        let fill = "x".repeat(8 * 1024 * 1024);
        {
            let mut blocked = std::pin::pin!(session.send_text(&fill));
            assert!(futures_util::poll!(&mut blocked).is_pending());
        }
        let allowed = Arc::new(AtomicBool::new(true));
        let permit = allowed.clone();
        let authorize: Arc<VoiceFrameAuthorizer<'static>> =
            Arc::new(move |enqueue| {
                if !permit.load(Ordering::Acquire) {
                    return Ok(false);
                }
                enqueue()?;
                Ok(true)
            });
        let mut blocked = std::pin::pin!(session.commit_audio_guarded(authorize.clone()));
        assert!(futures_util::poll!(&mut blocked).is_pending());
        allowed.store(false, Ordering::Release);
        resume_reads.send(()).unwrap();
        assert!(!tokio::time::timeout(Duration::from_secs(5), blocked).await.unwrap().unwrap());
        session.send_text("after-backpressure").await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn guarded_endpoint_is_rejected_after_the_sink_unblocks() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _setup = ws.next().await.unwrap().unwrap();
            ws.send(Message::Text(r#"{"setupComplete":{}}"#.into())).await.unwrap();
            let read = |message: Message| {
                serde_json::from_str::<Value>(message.to_text().unwrap()).unwrap()
            };
            let sentinel = read(ws.next().await.unwrap().unwrap());
            assert_eq!(sentinel.pointer("/clientContent/turns/0/parts/0/text"), Some(&json!("sentinel")));
            let pending_audio = read(ws.next().await.unwrap().unwrap());
            assert_eq!(pending_audio.pointer("/realtimeInput/audio/data"), Some(&json!("AQA=")));
            let endpoint = read(ws.next().await.unwrap().unwrap());
            assert_eq!(endpoint.pointer("/realtimeInput/audioStreamEnd"), Some(&json!(true)));
        });
        let session = TungsteniteGeminiLiveSession::connect_to_url_with_options(
            &format!("ws://{addr}"),
            "",
            VoiceSessionConfig {
                model: DEFAULT_GEMINI_LIVE_MODEL.to_string(),
                system_instruction: "be brief".into(),
                voice: DEFAULT_GEMINI_LIVE_VOICE.to_string(),
                tools: vec![],
                manual_vad: false,
            },
            VoiceConnectOptions::default(),
        ).await.unwrap();

        let allowed = Arc::new(AtomicBool::new(true));
        let permit = allowed.clone();
        let authorize: Arc<VoiceFrameAuthorizer<'static>> =
            Arc::new(move |enqueue| {
                if !permit.load(Ordering::Acquire) {
                    return Ok(false);
                }
                enqueue()?;
                Ok(true)
            });
        session.send_pcm16_16k(&[1, 0]).await.unwrap();
        let sink_hold = session.sink.lock().await;
        let mut pending = std::pin::pin!(session.commit_audio_guarded(authorize.clone()));
        assert!(futures_util::poll!(&mut pending).is_pending());
        allowed.store(false, Ordering::Release);
        drop(sink_hold);
        assert!(!pending.await.unwrap(), "the invalidated endpoint must never reach the wire");

        session.send_text("sentinel").await.unwrap();
        allowed.store(true, Ordering::Release);
        assert!(session.commit_audio_guarded(authorize.clone()).await.unwrap());
        server.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_silent_context_guarded_rechecks_authorization_after_sink_lock_wait() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _setup = ws.next().await.unwrap().unwrap();
            ws.send(Message::Text(r#"{"setupComplete":{}}"#.into()))
                .await
                .unwrap();

            // Must receive ONLY the Case-2b authorized silent frame + final sentinel text frame,
            // NEVER either revoked `sounds_create_failed` frame (Case 1 or Case 2a).
            let m_auth = ws.next().await.unwrap().unwrap();
            let t_auth = m_auth.to_text().unwrap().to_string();
            assert!(
                t_auth.contains("authorized-before-revocation"),
                "expected Case 2b authorized silent frame first; revoked frame leaked onto wire: {t_auth}"
            );
            assert!(
                !t_auth.contains("sounds_create_failed"),
                "revoked silent context must never hit the WebSocket wire: {t_auth}"
            );
            let msg = ws.next().await.unwrap().unwrap();
            let text = msg.to_text().unwrap().to_string();
            assert!(
                text.contains("sentinel-after-revoked-silent"),
                "expected sentinel frame second; unexpected wire frame: {text}"
            );
            assert!(
                !text.contains("sounds_create_failed"),
                "revoked silent context must never hit the WebSocket wire: {text}"
            );
        });

        let cfg = VoiceSessionConfig {
            model: DEFAULT_GEMINI_LIVE_MODEL.to_string(),
            system_instruction: "be brief".into(),
            voice: DEFAULT_GEMINI_LIVE_VOICE.to_string(),
            tools: vec![],
            manual_vad: false,
        };
        let url = format!("ws://{addr}");
        let s = Arc::new(
            TungsteniteGeminiLiveSession::connect_to_url_with_options(
                &url,
                "",
                cfg,
                VoiceConnectOptions::default(),
            )
            .await
            .unwrap(),
        );
        let _ = s.next_event(Duration::from_secs(2)).await.unwrap();

        let allowed = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let sink_hold = s.sink.lock().await;
        let s_task = Arc::clone(&s);
        let allowed_task = Arc::clone(&allowed);
        let send_task = tokio::spawn(async move {
            s_task
                .send_silent_context_guarded(
                    "sounds_create_failed (timed out)",
                    &|enqueue: &mut (dyn FnMut() -> Result<(), String> + '_)| {
                        if !allowed_task.load(std::sync::atomic::Ordering::Acquire) {
                            return Ok(false);
                        }
                        enqueue()?;
                        Ok(true)
                    },
                )
                .await
        });
        // Give the spawned task a moment to block awaiting `self.sink.lock().await`.
        tokio::time::sleep(Duration::from_millis(40)).await;
        // Revoke authorization (e.g. Sleep / local barge-in / cancel) BEFORE releasing sink lock.
        allowed.store(false, std::sync::atomic::Ordering::Release);
        drop(sink_hold);

        let sent = send_task.await.unwrap().unwrap();
        assert!(
            !sent,
            "send_silent_context_guarded must abort when authorization flips during sink wait"
        );

        // Case 2a: revocation attempted AFTER `sink.lock()` + `poll_ready` have completed, racing
        // right before `authorize_and_enqueue` acquires the shared fence: revoker wins the fence
        // and prevents the revoked silent note from entering the sink.
        let fence = Arc::new(std::sync::Mutex::new(()));
        let fence_revoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let entered_auth = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (locked_tx, locked_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let fence_holder = Arc::clone(&fence);
        let revoked_holder = Arc::clone(&fence_revoked);
        let holder_thread = std::thread::spawn(move || {
            let _g = fence_holder.lock().unwrap();
            let _ = locked_tx.send(());
            let _ = release_rx.recv();
            revoked_holder.store(true, std::sync::atomic::Ordering::Release);
        });
        locked_rx.recv().unwrap();
        let s_task2 = Arc::clone(&s);
        let fence_task = Arc::clone(&fence);
        let revoked_task = Arc::clone(&fence_revoked);
        let entered_task = Arc::clone(&entered_auth);
        let send_task2 = tokio::spawn(async move {
            s_task2
                .send_silent_context_guarded(
                    "sounds_create_failed (network error)",
                    &|enqueue: &mut (dyn FnMut() -> Result<(), String> + '_)| {
                        entered_task.store(true, std::sync::atomic::Ordering::Release);
                        let _g = fence_task.lock().unwrap();
                        if revoked_task.load(std::sync::atomic::Ordering::Acquire) {
                            return Ok(false);
                        }
                        enqueue()?;
                        Ok(true)
                    },
                )
                .await
        });
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while !entered_auth.load(std::sync::atomic::Ordering::Acquire)
            && Instant::now() < wait_deadline
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            entered_auth.load(std::sync::atomic::Ordering::Acquire),
            "send_silent_context_guarded should have acquired sink + poll_ready and entered authorize_and_enqueue"
        );
        // Revoke while holding the shared fence before releasing it to `authorize_and_enqueue`.
        release_tx.send(()).unwrap();
        holder_thread.join().unwrap();
        let sent2 = send_task2.await.unwrap().unwrap();
        assert!(
            !sent2,
            "revocation serialized on the shared fence before enqueue must abort start_send"
        );

        // Case 2b: revocation attempted AFTER authorization succeeds and BEFORE `enqueue()` runs
        // must be serialized out by the held shared fence (cannot interleave before `start_send`).
        let settings_dir = tempfile::tempdir().unwrap();
        let settings = Arc::new(crate::state::SettingsStore::open(settings_dir.path()).unwrap());
        let sessions = Arc::new(crate::session::SessionManager::new(
            crate::session::SessionLifecycleConfig::default(),
        ));
        let t_active = sessions.begin_turn();
        let fence2 = Arc::new(std::sync::Mutex::new(()));
        let cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let revoker_blocked_until_enqueue = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let settings_t = Arc::clone(&settings);
        let sessions_t = Arc::clone(&sessions);
        let fence2_t = Arc::clone(&fence2);
        let cancel_t = Arc::clone(&cancel_flag);
        let blocked_t = Arc::clone(&revoker_blocked_until_enqueue);
        let sent3 = s
            .send_silent_context_guarded(
                "authorized-before-revocation",
                &|enqueue: &mut (dyn FnMut() -> Result<(), String> + '_)| {
                    let Some(res) = settings_t.with_awake_lock(|| {
                        let _fg = fence2_t.lock().unwrap();
                        if cancel_t.load(std::sync::atomic::Ordering::Acquire) {
                            return Ok(false);
                        }
                        sessions_t
                            .with_current_turn_lock(t_active, || {
                                // Authorization just passed, `enqueue()` has not run yet:
                                // concurrent cancel / barge-in / Sleep MUST block on the held locks
                                // rather than interleaving before `start_send`.
                                assert!(
                                    fence2_t.try_lock().is_err(),
                                    "outbound_fence must stay locked across enqueue()"
                                );
                                let cancel_spawn = Arc::clone(&cancel_t);
                                let fence_spawn = Arc::clone(&fence2_t);
                                let sessions_spawn = Arc::clone(&sessions_t);
                                let revoker_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
                                let revoker_done_t = Arc::clone(&revoker_done);
                                std::thread::spawn(move || {
                                    let _g = fence_spawn.lock().unwrap();
                                    cancel_spawn.store(true, std::sync::atomic::Ordering::Release);
                                    sessions_spawn.barge_in();
                                    revoker_done_t.store(true, std::sync::atomic::Ordering::Release);
                                });
                                std::thread::sleep(Duration::from_millis(20));
                                assert!(
                                    !revoker_done.load(std::sync::atomic::Ordering::Acquire),
                                    "cancel/barge-in revoker must NOT complete between authorization and enqueue()"
                                );
                                blocked_t.store(true, std::sync::atomic::Ordering::Release);
                                enqueue()?;
                                Ok(true)
                            })
                            .unwrap_or(Ok(false))
                    }) else {
                        return Ok(false);
                    };
                    res
                },
            )
            .await
            .unwrap();
        assert!(sent3);
        assert!(revoker_blocked_until_enqueue.load(std::sync::atomic::Ordering::Acquire));

        s.send_text("sentinel-after-revoked-silent").await.unwrap();
        s.close().await.unwrap();
        server.await.unwrap();
    }

    /// Real-world 0 dB Gemini Live Phase 3 eval: injects silent mid-session context + a
    /// non-personal JPEG visual frame (`turnComplete: false`) and asks the model what is on
    /// screen right now. Run explicitly via `QUACK_RUN_LIVE_PHASE3_EVAL=1`.
    #[tokio::test]
    #[ignore = "live Gemini Live network eval; run with QUACK_RUN_LIVE_PHASE3_EVAL=1"]
    async fn live_phase3_silent_context_and_non_personal_screen_eye() {
        if std::env::var("QUACK_RUN_LIVE_PHASE3_EVAL").ok().as_deref() != Some("1") {
            return;
        }
        let mut api_key = std::env::var("GEMINI_API_KEY")
            .or_else(|_| std::env::var("GOOGLE_API_KEY"))
            .unwrap_or_default();
        if api_key.trim().is_empty()
            && let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from)
            && let Ok(raw) = std::fs::read_to_string(home.join(".config/quack/secrets.env"))
        {
            for line in raw.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = line.split_once('=') {
                    let k = k.trim().trim_start_matches("export ").trim();
                    let v = v.trim().trim_matches('"').trim_matches('\'');
                    if matches!(k, "GEMINI_API_KEY" | "GOOGLE_API_KEY") && !v.is_empty() {
                        api_key = v.to_string();
                        break;
                    }
                }
            }
        }
        assert!(!api_key.trim().is_empty(), "GEMINI_API_KEY required for live Phase 3 eval");

        let cfg = VoiceSessionConfig {
            model: DEFAULT_GEMINI_LIVE_MODEL.to_string(),
            system_instruction: "You are Quack, a concise family smart display assistant. Answer directly in 1 short sentence based on live screen context updates and visuals provided to you.".into(),
            voice: DEFAULT_GEMINI_LIVE_VOICE.to_string(),
            tools: vec![],
            manual_vad: false,
        };
        let session = connect_voice_session(&api_key, cfg, VoiceConnectOptions::default())
            .await
            .expect("connect Gemini Live")
            .session;
        let _ = session.next_event(Duration::from_secs(10)).await;

        // Build a vivid solid-red square centered on deep-blue background (384x240 JPEG, 0 dB).
        let mut img = image::RgbImage::from_pixel(384, 240, image::Rgb([20, 60, 210]));
        for y in 60..180 {
            for x in 120..264 {
                img.put_pixel(x, y, image::Rgb([230, 30, 30]));
            }
        }
        let mut jpeg = Vec::new();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80);
        enc.encode_image(&img).unwrap();

        session
            .send_silent_context(
                "active_app=sounds | sound=Tractor (id=tractor, cat=vehicles, photo=2/4, variant=John Deere Green Tractor) | recent: 10s ago: Sound Pack Mallard Duck",
            )
            .await
            .expect("send_silent_context");
        session
            .send_non_personal_screen_frame(&jpeg, "Non-personal visual: red rectangle on blue background")
            .await
            .expect("send_non_personal_screen_frame");

        session
            .send_text("In one short sentence, what sound pack is on screen right now and what did we hear just before it?")
            .await
            .expect("send_text");

        let mut transcript = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while tokio::time::Instant::now() < deadline {
            match session.next_event(Duration::from_secs(10)).await {
                Ok(Some(VoiceEvent::OutputTranscript(t))) => transcript.push_str(&t),
                Ok(Some(VoiceEvent::TurnComplete)) => break,
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        let _ = session.close().await;
        let low = transcript.to_ascii_lowercase();
        eprintln!("[LIVE PHASE3 EVAL] transcript={transcript}");
        assert!(
            low.contains("tractor") && low.contains("duck"),
            "Gemini Live must recall both silent context sound pack and prior moment: {transcript}"
        );
    }

    #[test]
    fn multilingual_vad_keeps_a_spoken_correction_in_one_turn() {
        assert_eq!(VoiceVadConfig::default(), VoiceVadConfig::balanced());
        assert_eq!(VoiceVadConfig::balanced().silence_duration_ms, 500);

        let en_only = VoiceVadConfig::for_spoken_languages(&["en".into()]);
        assert_eq!(en_only, VoiceVadConfig::balanced());

        let he_only = VoiceVadConfig::for_spoken_languages(&["he".into()]);
        assert_eq!(he_only, VoiceVadConfig::multilingual_responsive());
        assert_eq!(he_only.prefix_padding_ms, 300);
        assert_eq!(he_only.silence_duration_ms, 900);
        assert_eq!(he_only.end_of_speech_sensitivity, "END_SENSITIVITY_HIGH");

        let multi = VoiceVadConfig::for_spoken_languages(&["en".into(), "he".into(), "ru".into()]);
        assert_eq!(multi, VoiceVadConfig::multilingual_responsive());

        let cfg = VoiceSessionConfig {
            model: DEFAULT_GEMINI_LIVE_MODEL.into(),
            system_instruction: "static prefix".into(),
            voice: DEFAULT_GEMINI_LIVE_VOICE.into(),
            tools: vec![],
            manual_vad: false,
        };
        let setup = build_gemini_live_setup(&cfg, &VoiceConnectOptions::default().with_vad(Some(multi)));
        assert_eq!(
            setup["realtimeInputConfig"]["automaticActivityDetection"]["silenceDurationMs"],
            json!(900)
        );
        assert_eq!(
            setup["realtimeInputConfig"]["automaticActivityDetection"]["prefixPaddingMs"],
            json!(300)
        );
    }

    #[test]
    fn is_billing_or_quota_error_catches_429_insufficient_quota_and_rate_limit_exceeded() {
        for err in [
            "HTTP 429 Too Many Requests",
            "HTTP/1.1 429",
            "status 429",
            "429 rate limited",
            "insufficient_quota: check billing",
            "error code: rate_limit_exceeded",
        ] {
            assert!(
                is_billing_or_quota_error(err),
                "expected billing/quota classification for {err:?}"
            );
        }
        for benign in [
            "request 429 timed out",
            "closed after 429ms",
            "internal server error",
        ] {
            assert!(
                !is_billing_or_quota_error(benign),
                "unexpected billing/quota false positive for {benign:?}"
            );
        }
    }

    #[test]
    fn is_billing_depleted_error_excludes_rate_limits_auth_and_bare_402() {
        for depleted in [
            "HTTP 402 Payment Required",
            "HTTP/1.1 402",
            "status code 402",
            "402 payment required",
            "closed (1011:Your prepayment credits are depleted)",
            "insufficient_quota: check billing",
            "credit balance is too low",
        ] {
            assert!(
                is_billing_depleted_error(depleted),
                "expected billing-depleted match for {depleted:?}"
            );
        }
        for non_depleted in [
            "HTTP 401 Unauthorized",
            "HTTP 403 Forbidden: invalid API key",
            "HTTP 429 Too Many Requests",
            "HTTP 429 RESOURCE_EXHAUSTED",
            "HTTP 429 RESOURCE_EXHAUSTED: You exceeded your current quota, please check your plan and billing details.",
            "closed (1011:You exceeded your current quota, see /rate-limits)",
            "You exceeded your current quota, please check your plan",
            "error code: rate_limit_exceeded",
            "permission_denied for project",
            "request id 402 failed after 402ms",
            "timeout on port 402",
        ] {
            assert!(
                !is_billing_depleted_error(non_depleted),
                "must not misclassify {non_depleted:?} as credits depleted"
            );
        }
    }

    #[test]
    fn is_silent_tool_response_payload_covers_all_silent_ack_signals() {
        for silent in [
            json!({"silent_ack": true}),
            json!({"suppress_speech": true}),
            json!({"deduplicated": true}),
            json!({"superseded": true}),
            json!({"status": "already_applied"}),
            json!({"instruction": "Action completed; STAY SILENT."}),
        ] {
            assert!(
                is_silent_tool_response_payload(&silent),
                "expected silent tool response for {silent}"
            );
        }
        assert!(!is_silent_tool_response_payload(&json!({
            "ok": true,
            "status": "ok",
            "temp_c": 22
        })));
    }

    #[test]
    fn media_stop_companion_yields_to_sound_lead_in_without_silencing_solo_stop() {
        let cow = json!({
            "status": "playing",
            "reply_lang": "en",
            "lead_in": "Here's a cow.",
            "presentation": { "playing": true, "presentation_id": 7, "title": "Cow" }
        });
        let stop_ok = json!({ "ok": true, "stopped": true, "stopped_music": true });
        let music_paused = json!({
            "action": "pause",
            "now_playing": { "paused": true, "playing": false }
        });
        let music_play = json!({
            "action": "play",
            "now_playing": { "paused": false, "playing": true }
        });
        let music_lyrics_while_paused = json!({
            "action": "lyrics",
            "lyrics": "la la",
            "now_playing": { "paused": true, "playing": false }
        });
        let stop_err = json!({ "ok": false, "error": "backend_offline" });
        let timer_ok = json!({ "ok": true, "status": "set", "timer": { "id": "timer-1" } });

        assert_eq!(
            classify_tool_response_batch(&[
                ("c1".into(), "media_stop".into(), stop_ok.clone()),
                ("c2".into(), "sounds".into(), cow.clone()),
            ]),
            ToolReplyPlan::SoundLeadIn {
                text: "Here's a cow.".into()
            }
        );
        assert_eq!(
            classify_tool_response_batch(&[
                ("c1".into(), "music.control".into(), music_paused),
                ("c2".into(), "sounds.play".into(), cow.clone()),
            ]),
            ToolReplyPlan::SoundLeadIn {
                text: "Here's a cow.".into()
            }
        );
        assert_eq!(
            classify_tool_response_batch(&[
                ("c1".into(), "music.control".into(), music_play),
                ("c2".into(), "sounds.play".into(), cow.clone()),
            ]),
            ToolReplyPlan::Continue
        );
        assert_eq!(
            classify_tool_response_batch(&[
                ("c1".into(), "music".into(), music_lyrics_while_paused),
                ("c2".into(), "sounds".into(), cow.clone()),
            ]),
            ToolReplyPlan::Continue
        );
        assert!(is_sound_filler_phrase("Here we go!"));
        assert!(is_sound_filler_phrase("Here it is!"));
        assert!(is_sound_filler_phrase("Sure!"));
        assert!(!is_sound_filler_phrase("Here's a cow."));
        assert_eq!(
            classify_tool_response_batch(&[("c1".into(), "media.stop".into(), stop_ok.clone())]),
            ToolReplyPlan::Continue
        );
        assert_eq!(
            classify_tool_response_batch(&[
                ("c1".into(), "media.stop".into(), stop_ok),
                ("c2".into(), "timer.set".into(), timer_ok),
            ]),
            ToolReplyPlan::Continue
        );
        assert_eq!(
            classify_tool_response_batch(&[
                ("c1".into(), "media.stop".into(), stop_err),
                ("c2".into(), "sounds.play".into(), cow),
            ]),
            ToolReplyPlan::Continue
        );
    }

    #[tokio::test]
    async fn next_event_enforces_single_outer_deadline_across_ignored_frames() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let _setup = ws.next().await;
            ws.send(Message::Text(json!({"setupComplete": {}}).to_string().into()))
                .await
                .unwrap();
            for _ in 0..12 {
                if ws.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        });

        let url = format!("ws://{addr}");
        let cfg = VoiceSessionConfig {
            model: DEFAULT_GEMINI_LIVE_MODEL.into(),
            system_instruction: "test".into(),
            voice: DEFAULT_GEMINI_LIVE_VOICE.into(),
            tools: vec![],
            manual_vad: false,
        };
        let sess = TungsteniteGeminiLiveSession::connect_to_url_with_options(
            &url,
            "",
            cfg,
            VoiceConnectOptions::default(),
        )
        .await
        .unwrap();
        assert!(matches!(
            sess.next_event(Duration::from_secs(1)).await.unwrap(),
            Some(VoiceEvent::SessionReady)
        ));

        let started = std::time::Instant::now();
        let err = sess
            .next_event(Duration::from_millis(120))
            .await
            .unwrap_err();
        let elapsed = started.elapsed();
        assert!(err.contains("timed out"), "unexpected err: {err}");
        assert!(
            elapsed < Duration::from_millis(500),
            "ping frames must not reset next_event outer deadline (took {elapsed:?})"
        );
        let _ = sess.close().await;
        server.await.unwrap();
    }
}
