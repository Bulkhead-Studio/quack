// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! The spoken introduction before a Sound Pack recording plays.
//! Grok speaks freely in the user's language, and three times in four it adds a sentence
//! nobody asked for ("Here's a cow. Moo."). The first good sentence plays as it arrives.
//! The rest is dropped, and the recording follows without waiting for `response.done`.
//!
//! INVARIANT: xAI sends the words of each sentence before its audio, and separates sentences
//! with at least 320 ms of silence. Pauses inside a sentence stay under 130 ms.

use crate::voice::{VoiceEvent, tool_speech::ToolSpeech};
use serde_json::Value;
use std::time::{Duration, Instant};

/// Upper bound on a single spoken introduction (3.5 s of 24 kHz mono PCM16).
pub(super) const MAX_PCM_BYTES: usize = 3_500 * 48;
const MAX_CAPTION_BYTES: usize = 512;
const MAX_INTRO_WORDS: usize = 6;
const MAX_WAIT: Duration = Duration::from_millis(3_200);

/// Closed, zero-PII set of deterministic rejection reasons for live Sound Pack introductions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntroRejectReason {
    Empty,
    TooLong,
    MultiSentence,
    RepeatedWord,
    StageDirection,
    Onomatopoeia,
    Signoff,
    ScriptDrift,
}

impl IntroRejectReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::TooLong => "too_long",
            Self::MultiSentence => "multi_sentence",
            Self::RepeatedWord => "repeated_word",
            Self::StageDirection => "stage_direction",
            Self::Onomatopoeia => "onomatopoeia",
            Self::Signoff => "signoff",
            Self::ScriptDrift => "script_drift",
        }
    }
}

/// Outcome returned when a bounded Sound Pack introduction settles on `response.done`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct IntroSettlement {
    pub released: bool,
    pub reject_reason: Option<&'static str>,
}

/// The letters after an apostrophe count as words here: "Here's the cow's sound" has two "s".
fn is_repeat_exempt_function_word(token: &str) -> bool {
    matches!(
        token,
        "a" | "an" | "the" | "of" | "and" | "de" | "s" | "t" | "d" | "m" | "ll" | "re" | "ve"
            | "של" | "את" | "и"
    )
}

fn is_stage_direction_token(token: &str) -> bool {
    matches!(
        token,
        "silence"
            | "silent"
            | "quietly"
            | "shh"
            | "shhh"
            | "hush"
            | "muted"
            | "שתיקה"
            | "שקט"
            | "בשקט"
            | "הקשבה"
            | "השתקה"
            | "ששש"
            | "тихо"
            | "тишина"
            | "молча"
            | "молчание"
            | "тсс"
    )
}

fn is_onomatopoeia_token(token: &str) -> bool {
    matches!(
        token,
        "moo"
            | "mooo"
            | "moooo"
            | "woof"
            | "ruff"
            | "arf"
            | "meow"
            | "mew"
            | "oink"
            | "bawk"
            | "baa"
            | "baaa"
            | "neigh"
            | "hee"
            | "haw"
            | "rawr"
            | "ribbit"
            | "bzzz"
            | "vroom"
            | "toot"
            | "choo"
            | "ooh"
            | "aah"
            | "ding"
            | "dong"
            | "מו"
            | "מוו"
            | "מווו"
            | "הב"
            | "האו"
            | "מיאו"
            | "קוקוריקו"
            | "גע"
            | "אוינק"
            | "בהה"
            | "ממה"
            | "בזז"
            | "ורום"
            | "טוט"
            | "דינג"
            | "דונג"
            | "קווה"
            | "му"
            | "муу"
            | "гав"
            | "мяу"
            | "хрю"
            | "кукареку"
            | "кря"
            | "бе"
            | "бее"
            | "мее"
            | "иго"
            | "ква"
            | "жж"
            | "жжж"
            | "динь"
            | "дон"
            | "врум"
    )
}

fn has_banned_signoff_phrase(lower: &str) -> bool {
    const PHRASES: &[&str] = &[
        "enjoy",
        "playing now",
        "is playing",
        "sound is playing",
        "hope this",
        "listening",
        "תהנו",
        "מתנגן עכשיו",
    ];
    PHRASES.iter().any(|pat| lower.contains(pat))
}

fn extract_alnum_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ('\u{0591}'..='\u{05C7}').contains(&ch) {
            continue;
        }
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Judges one sentence of a spoken introduction: any natural phrase of up to six words in the
/// user's language passes. Stage directions, imitations of the sound, repeated words, sign-offs
/// and the wrong script do not.
pub fn validate_intro_caption(
    caption: &str,
    expected_lang: Option<&str>,
) -> Result<(), IntroRejectReason> {
    let trimmed = caption.trim();
    if trimmed.is_empty() {
        return Err(IntroRejectReason::Empty);
    }
    let words: Vec<&str> = trimmed.split_whitespace().collect();
    if words.is_empty() {
        return Err(IntroRejectReason::Empty);
    }
    if words.len() > MAX_INTRO_WORDS {
        return Err(IntroRejectReason::TooLong);
    }
    // Count terminal sentence/clause breaks (ignoring ellipsis `...` / `…` inside a single
    // clause like `"Listen... a lion!"` and collapsing `!?` runs). Strictly allow at most 1
    // sentence: any second sentence (`"Here's a cow. Moo."`, `"הנה מכונית. שתיקה."`,
    // `"Here's a tractor. Tractor"`) is rejected deterministically.
    let mut sentence_terminators = 0usize;
    let mut chars = trimmed.chars().peekable();
    let mut in_terminator = false;
    let mut alnum_since_terminator = false;
    while let Some(ch) = chars.next() {
        if ch == '.' && chars.peek() == Some(&'.') {
            while chars.peek() == Some(&'.') {
                chars.next();
            }
            in_terminator = false;
            continue;
        }
        let is_term = matches!(ch, '.' | '!' | '?' | ';' | '\n');
        if is_term && !in_terminator {
            sentence_terminators += 1;
            in_terminator = true;
            alnum_since_terminator = false;
        } else if !is_term {
            in_terminator = false;
            if ch.is_alphanumeric() {
                alnum_since_terminator = true;
            }
        }
    }
    let total_sentences =
        sentence_terminators + usize::from(sentence_terminators > 0 && alnum_since_terminator);
    if total_sentences > 1 {
        return Err(IntroRejectReason::MultiSentence);
    }
    if trimmed.contains(['[', ']', '(', ')']) {
        return Err(IntroRejectReason::StageDirection);
    }
    let lower = trimmed.to_lowercase();
    if has_banned_signoff_phrase(&lower) {
        return Err(IntroRejectReason::Signoff);
    }
    let tokens = extract_alnum_tokens(trimmed);
    if tokens.is_empty() {
        return Err(IntroRejectReason::Empty);
    }
    let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for tok in &tokens {
        let s = tok.as_str();
        if is_stage_direction_token(s) {
            return Err(IntroRejectReason::StageDirection);
        }
        if is_onomatopoeia_token(s) {
            return Err(IntroRejectReason::Onomatopoeia);
        }
        let entry = counts.entry(s).or_insert(0);
        *entry += 1;
        if *entry >= 3 || (*entry >= 2 && !is_repeat_exempt_function_word(s)) {
            return Err(IntroRejectReason::RepeatedWord);
        }
    }
    if let Some(lang) = expected_lang {
        match lang {
            "he" if !trimmed
                .chars()
                .any(|c| ('\u{0590}'..='\u{05FF}').contains(&c)) =>
            {
                return Err(IntroRejectReason::ScriptDrift);
            }
            "ru" if !trimmed
                .chars()
                .any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)) =>
            {
                return Err(IntroRejectReason::ScriptDrift);
            }
            "en" if !trimmed.chars().any(|c| c.is_ascii_alphabetic())
                || trimmed.chars().any(|c| {
                    ('\u{0590}'..='\u{05FF}').contains(&c)
                        || ('\u{0400}'..='\u{04FF}').contains(&c)
                }) =>
            {
                return Err(IntroRejectReason::ScriptDrift);
            }
            _ => {}
        }
    }
    Ok(())
}

/// Nothing here names a thing, as in the first half of "Sure! Here's a cow."
fn is_filler(sentence: &str) -> bool {
    crate::voice::is_sound_filler_phrase(sentence)
}

/// Where the first complete sentence ends, including its punctuation. An ellipsis is a pause
/// inside a sentence, as in "Listen... a lion!"
fn sentence_end(text: &str) -> Option<usize> {
    let mut worded = false;
    let mut chars = text.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        if ch == '.' && chars.peek().is_some_and(|&(_, next)| next == '.') {
            while chars.next_if(|&(_, next)| next == '.').is_some() {}
        } else if worded && matches!(ch, '.' | '!' | '?' | ';' | '\n') {
            let mut end = at + ch.len_utf8();
            while let Some((at, ch)) = chars.next_if(|&(_, next)| matches!(next, '.' | '!' | '?')) {
                end = at + ch.len_utf8();
            }
            return Some(end);
        } else {
            worded |= ch.is_alphanumeric();
        }
    }
    None
}

fn has_words(text: &str) -> bool {
    text.chars().any(char::is_alphanumeric)
}

/// 10 ms of 24 kHz mono PCM16.
const BLOCK_BYTES: usize = 480;
const SENTENCE_GAP_MS: u32 = 200;
/// Mean square of -42 dBFS. The gaps measure about -67 dBFS and speech about -15.
const QUIET_POWER: u64 = 67_600;

/// Watches the audio for speech that resumes after the gap between two sentences.
#[derive(Debug, Default)]
struct Gap {
    voiced_ms: u32,
    quiet_ms: u32,
}

impl Gap {
    /// The byte where a new sentence begins, if one does.
    fn resumes_at(&mut self, pcm: &[u8]) -> Option<usize> {
        for (index, block) in pcm.chunks(BLOCK_BYTES).enumerate() {
            let samples = block.chunks_exact(2).map(|b| i64::from(i16::from_le_bytes([b[0], b[1]])));
            let count = (block.len() / 2).max(1) as u64;
            if samples.map(|s| (s * s) as u64).sum::<u64>() / count < QUIET_POWER {
                self.quiet_ms += 10;
            } else if self.quiet_ms >= SENTENCE_GAP_MS && self.voiced_ms >= 100 {
                return Some(index * BLOCK_BYTES);
            } else {
                self.voiced_ms += 10;
                self.quiet_ms = 0;
            }
        }
        None
    }

    fn sentence_is_over(&self) -> bool {
        self.voiced_ms >= 100 && self.quiet_ms >= SENTENCE_GAP_MS / 2
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// No sentence has been worth saying yet.
    Waiting,
    /// The accepted sentence is playing.
    Speaking,
    /// The announcement is over. Whatever else arrives is dropped.
    Over,
}

#[derive(Debug)]
pub(super) struct Introduction {
    started: Instant,
    expected_lang: Option<String>,
    /// The device asked for exactly these words, so they need no other approval.
    script: Option<Vec<String>>,
    stage: Stage,
    /// Words that belong to no judged sentence yet.
    caption: String,
    /// Audio that belongs to no accepted sentence yet.
    held: Vec<u8>,
    /// Leading all-zero PCM buffered after judgement until a non-zero sample confirms
    /// voiced audio arrived (prevents emitting silent PCM that could falsely satisfy
    /// bridge announcement checks).
    leading_silence: Vec<u8>,
    /// The accepted words, until their first audio leaves.
    announcing: Option<String>,
    spoken_bytes: usize,
    voiced_pcm: bool,
    gap: Gap,
    /// More words followed the accepted sentence, so any audio after a gap is theirs.
    more_words: bool,
    /// Sentences not worth saying, and what was wrong with the first.
    refused: u32,
    refusal: Option<IntroRejectReason>,
    item_id: Option<String>,
    output_index: Option<u64>,
    content_index: Option<u64>,
    rejected: bool,
    tool_speech: bool,
}

impl Introduction {
    pub(super) fn new(expected_lang: Option<String>) -> Self {
        let expected_lang = expected_lang
            .as_deref()
            .map(crate::state::normalize_lang_tag)
            .filter(|s| !s.is_empty());
        Self {
            started: Instant::now(),
            expected_lang,
            script: None,
            stage: Stage::Waiting,
            caption: String::new(),
            held: Vec::new(),
            leading_silence: Vec::new(),
            announcing: None,
            spoken_bytes: 0,
            voiced_pcm: false,
            gap: Gap::default(),
            more_words: false,
            refused: 0,
            refusal: None,
            item_id: None,
            output_index: None,
            content_index: None,
            rejected: false,
            tool_speech: false,
        }
    }

    /// Expect the device's own phrase, such as "Here's a cow." Another good sentence in the same
    /// script will do. `None` when the phrase cannot be said or mixes scripts ("הנה Cow.").
    pub(super) fn scripted(phrase: &str) -> Option<Self> {
        let words = extract_alnum_tokens(phrase);
        let has_he = phrase.chars().any(|c| ('\u{0590}'..='\u{05FF}').contains(&c));
        let has_ru = phrase.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c));
        let has_lat = phrase.chars().any(|c| c.is_ascii_alphabetic());
        if u8::from(has_he) + u8::from(has_ru) + u8::from(has_lat) > 1 {
            return None;
        }
        let lang = match () {
            () if has_he => "he",
            () if has_ru => "ru",
            () => "en",
        };
        (!words.is_empty() && !ToolSpeech::rejects_complete(phrase)).then(|| Self {
            script: Some(words),
            ..Self::new(Some(lang.into()))
        })
    }

    /// `None` once the announcement is over: its turn has already completed.
    pub(super) fn deadline(&self) -> Option<Instant> {
        (self.stage != Stage::Over).then(|| self.started + MAX_WAIT)
    }

    pub(super) fn was_heard(&self) -> bool {
        self.spoken_bytes > 0 && self.voiced_pcm
    }

    /// Replace the frame's speech with whatever may play now.
    pub(super) fn hold(&mut self, frame: &Value, events: &mut Vec<VoiceEvent>) {
        let incoming = std::mem::take(events);
        let output = frame["output_index"].as_u64();
        let content = frame["content_index"].as_u64();
        let item = frame["item_id"].as_str();
        let kind = frame["type"].as_str().unwrap_or("");
        match kind {
            "response.output_item.done" => self.check_item(&frame["item"], output),
            "response.content_part.done" => self.check_part(&frame["part"], item, output, content),
            "response.audio_transcript.done" | "response.output_audio_transcript.done" => {
                self.bind_audio(item, output, content);
                if let Some(text) = frame["transcript"].as_str() {
                    self.check_final(text);
                    self.judge(true, events);
                }
            }
            "response.audio.delta"
            | "response.output_audio.delta"
            | "response.audio_transcript.delta"
            | "response.output_audio_transcript.delta" => self.bind_audio(item, output, content),
            _ => {}
        }
        if self.rejected && self.stage == Stage::Speaking {
            // Another part has begun. The announcement was the first one.
            self.held.clear();
            self.end(events);
        }
        for event in incoming {
            match event {
                VoiceEvent::OutputTranscript(text) => self.hear(&text, events),
                VoiceEvent::AudioPcm24k(pcm) => self.play(pcm, events),
                VoiceEvent::ToolSpeechBlocked | VoiceEvent::ToolCall { .. } => {
                    self.tool_speech |= self.stage == Stage::Waiting;
                }
                other => events.push(other),
            }
        }
        if matches!(kind, "response.audio.done" | "response.output_audio.done") {
            self.judge(true, events);
            self.end(events);
        }
    }

    fn hear(&mut self, text: &str, events: &mut Vec<VoiceEvent>) {
        match self.stage {
            Stage::Over => {}
            Stage::Speaking => {
                self.more_words |= has_words(text);
                if self.more_words && (!self.held.is_empty() || self.gap.sentence_is_over()) {
                    self.held.clear();
                    self.end(events);
                }
            }
            Stage::Waiting if self.caption.len() + text.len() > MAX_CAPTION_BYTES => {
                self.rejected = true;
            }
            Stage::Waiting => {
                self.caption.push_str(text);
                self.judge(false, events);
            }
        }
    }

    /// Accept the first sentence worth saying. `last` also judges words without a full stop.
    fn judge(&mut self, last: bool, events: &mut Vec<VoiceEvent>) {
        self.tool_speech |= self.stage == Stage::Waiting && ToolSpeech::rejects_complete(&self.caption);
        while self.stage == Stage::Waiting && !self.rejected && !self.tool_speech && has_words(&self.caption) {
            let Some(end) = sentence_end(&self.caption).or(last.then_some(self.caption.len())) else {
                return;
            };
            let rest = self.caption.split_off(end);
            let sentence = std::mem::replace(&mut self.caption, rest).trim().to_owned();
            let requested = self.script.as_ref().is_some_and(|words| *words == extract_alnum_tokens(&sentence));
            let verdict = validate_intro_caption(&sentence, self.expected_lang.as_deref());
            if requested || verdict.is_ok() && !is_filler(&sentence) {
                self.stage = Stage::Speaking;
                self.announcing = Some(sentence);
                self.more_words = has_words(&self.caption);
                let mut held = std::mem::take(&mut self.held);
                for _ in 0..self.refused {
                    // A refused sentence takes its own audio with it. The next one may have begun.
                    let next = Gap::default().resumes_at(&held);
                    held = next.map(|at| held.split_off(at)).unwrap_or_default();
                }
                self.play(held, events);
            } else {
                self.refused += 1;
                self.refusal.get_or_insert(verdict.err().unwrap_or(IntroRejectReason::Empty));
                if self.held.is_empty() && has_words(&self.caption) {
                    // Both sentences came before any audio. Nothing tells their audio apart.
                    self.rejected = true;
                }
            }
        }
    }

    fn play(&mut self, mut pcm: Vec<u8>, events: &mut Vec<VoiceEvent>) {
        if self.rejected {
            return;
        }
        match self.stage {
            Stage::Over => return,
            Stage::Waiting => {
                if self.held.len() + pcm.len() > MAX_PCM_BYTES {
                    self.rejected = true;
                } else {
                    self.held.extend_from_slice(&pcm);
                }
                return;
            }
            Stage::Speaking if !self.held.is_empty() => {
                let remaining = MAX_PCM_BYTES
                    .saturating_sub(self.spoken_bytes)
                    .saturating_sub(self.held.len())
                    & !1;
                if remaining == 0 {
                    self.end(events);
                    return;
                }
                if pcm.len() >= remaining {
                    self.held.extend_from_slice(&pcm[..remaining]);
                    self.end(events);
                } else {
                    self.held.extend_from_slice(&pcm);
                }
                return;
            }
            Stage::Speaking => {}
        }
        let mut finished = false;
        if let Some(at) = self.gap.resumes_at(&pcm) {
            let mut next = pcm.split_off(at);
            finished = self.more_words;
            if !finished {
                let remaining_after = MAX_PCM_BYTES
                    .saturating_sub(self.spoken_bytes)
                    .saturating_sub(pcm.len())
                    & !1;
                if next.len() > remaining_after {
                    next.truncate(remaining_after);
                    finished = true;
                }
                self.held = next;
            }
        }
        if self.spoken_bytes + pcm.len() > MAX_PCM_BYTES {
            pcm.truncate((MAX_PCM_BYTES - self.spoken_bytes) & !1);
            finished = true;
        }
        if !pcm.is_empty() {
            let chunk_voiced = pcm.chunks_exact(2).any(|b| b != [0, 0]);
            if !self.voiced_pcm && !chunk_voiced {
                let remaining = MAX_PCM_BYTES
                    .saturating_sub(self.spoken_bytes)
                    .saturating_sub(self.held.len())
                    .saturating_sub(self.leading_silence.len())
                    & !1;
                if pcm.len() > remaining {
                    pcm.truncate(remaining);
                    finished = true;
                }
                self.leading_silence.extend_from_slice(&pcm);
            } else {
                if !self.voiced_pcm {
                    if !self.leading_silence.is_empty() {
                        let mut combined = std::mem::take(&mut self.leading_silence);
                        let cap = MAX_PCM_BYTES.saturating_sub(self.spoken_bytes) & !1;
                        combined.extend_from_slice(&pcm);
                        if combined.len() > cap {
                            combined.truncate(cap);
                            finished = true;
                        }
                        pcm = combined;
                    }
                    // Verify voiced samples survive truncation before marking voiced or emitting.
                    // Once leading silence fills MAX_PCM_BYTES without any surviving voiced sample,
                    // latch `rejected` permanently so later packets cannot reset the cap.
                    if !pcm.chunks_exact(2).any(|b| b != [0, 0]) {
                        self.held.clear();
                        if finished {
                            self.rejected = true;
                            self.end(events);
                        }
                        return;
                    }
                    self.voiced_pcm = true;
                }
                self.spoken_bytes += pcm.len();
                if let Some(words) = self.announcing.take() {
                    events.push(VoiceEvent::OutputTranscript(words));
                }
                events.push(VoiceEvent::AudioPcm24k(pcm));
            }
        }
        if finished {
            if self.spoken_bytes >= MAX_PCM_BYTES {
                self.held.clear();
            }
            self.end(events);
        }
    }

    /// The accepted sentence has played. The recording can follow.
    fn end(&mut self, events: &mut Vec<VoiceEvent>) {
        if self.stage != Stage::Speaking {
            return;
        }
        if !self.held.is_empty() {
            // A long pause inside the only sentence. Everything held is its ending.
            let mut rest = std::mem::take(&mut self.held);
            let rest_voiced = rest.chunks_exact(2).any(|b| b != [0, 0]);
            if self.voiced_pcm || rest_voiced {
                if !self.voiced_pcm && !self.leading_silence.is_empty() {
                    let mut combined = std::mem::take(&mut self.leading_silence);
                    combined.extend_from_slice(&rest);
                    rest = combined;
                }
                let remaining = MAX_PCM_BYTES.saturating_sub(self.spoken_bytes) & !1;
                if rest.len() > remaining {
                    rest.truncate(remaining);
                }
                if self.voiced_pcm || rest.chunks_exact(2).any(|b| b != [0, 0]) {
                    self.voiced_pcm = true;
                    if !rest.is_empty() {
                        self.spoken_bytes += rest.len();
                        if let Some(words) = self.announcing.take() {
                            events.push(VoiceEvent::OutputTranscript(words));
                        }
                        events.push(VoiceEvent::AudioPcm24k(rest));
                    }
                }
            }
        }
        self.leading_silence.clear();
        if self.spoken_bytes > 0 && self.voiced_pcm {
            self.stage = Stage::Over;
            events.push(VoiceEvent::TurnComplete);
        }
    }

    // The transcript, content part, output item and response may each repeat
    // the same final. A second audio part would speak a duplicate introduction.
    fn bind_audio(&mut self, item: Option<&str>, output: Option<u64>, content: Option<u64>) {
        if let Some(id) = item {
            self.rejected |= id.len() > super::MAX_RESPONSE_ID_BYTES
                || self.item_id.get_or_insert_with(|| id.to_owned()).as_str() != id;
        }
        if let Some(index) = output {
            self.rejected |= *self.output_index.get_or_insert(index) != index;
        }
        if let Some(index) = content {
            self.rejected |= *self.content_index.get_or_insert(index) != index;
        }
    }

    fn check_item(&mut self, item: &Value, output: Option<u64>) {
        self.tool_speech |= self.stage == Stage::Waiting && item["type"] == "function_call";
        if let Some(parts) = item["content"].as_array() {
            for (index, part) in parts.iter().enumerate() {
                self.check_part(part, item["id"].as_str(), output, Some(index as u64));
            }
        }
    }

    fn check_part(
        &mut self,
        part: &Value,
        item: Option<&str>,
        output: Option<u64>,
        content: Option<u64>,
    ) {
        let text = part["transcript"].as_str();
        if text.is_some() || matches!(part["type"].as_str(), Some("audio" | "output_audio")) {
            self.bind_audio(item, output, content);
        }
        if let Some(text) = text {
            self.check_final(text);
        }
    }

    /// A final repeats words already judged, unless the deltas never came.
    fn check_final(&mut self, text: &str) {
        if self.stage != Stage::Waiting || self.refused > 0 {
            return;
        }
        if text.len() > MAX_CAPTION_BYTES {
            self.rejected = true;
            return;
        }
        self.caption = text.to_owned();
    }

    /// Settle on `response.done`. Emits nothing when the announcement is already over.
    pub(super) fn finish(
        mut self,
        frame: &Value,
        events: &mut Vec<VoiceEvent>,
    ) -> IntroSettlement {
        if let Some(items) = frame["response"]["output"].as_array() {
            for (index, item) in items.iter().enumerate() {
                self.check_item(item, Some(index as u64));
            }
        }
        let status = match frame["response"]["status"].as_str() {
            Some(s @ ("failed" | "incomplete" | "cancelled" | "completed")) => s,
            None => "completed",
            _ => "unknown",
        };
        let expired = self.deadline().is_some_and(|at| Instant::now() >= at);
        let odd_pcm = self.stage == Stage::Waiting && self.held.len() % 2 != 0;
        if status == "completed" && !expired && !odd_pcm && !self.rejected {
            self.judge(true, events);
            self.end(events);
        }
        let already_over = self.stage == Stage::Over;
        let reject_reason = if status != "completed" {
            Some("incomplete_status")
        } else if already_over {
            None
        } else if self.tool_speech {
            Some("tool_speech")
        } else if self.rejected {
            Some("bounds_or_duplicate_part")
        } else if expired {
            Some("deadline_expired")
        } else if let Some(reason) = self.refusal {
            Some(reason.as_str())
        } else if odd_pcm || self.stage == Stage::Speaking {
            Some("empty_or_odd_pcm")
        } else {
            Some("empty")
        };
        if reject_reason.is_some() && !already_over {
            if self.tool_speech {
                events.push(VoiceEvent::ToolSpeechBlocked);
            }
            events.push(VoiceEvent::TurnComplete);
        }
        log::info!(
            event = "xai_grok_sound_introduction",
            status = status,
            released = reject_reason.is_none(),
            tail_dropped = self.more_words,
            tool_speech = self.tool_speech,
            reject_reason = reject_reason.unwrap_or("none"),
            elapsed_ms = self.started.elapsed().as_millis() as u64,
            pcm_bytes = self.spoken_bytes as u64;
            "Settled live Grok sound introduction"
        );
        IntroSettlement {
            released: reject_reason.is_none(),
            reject_reason,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Speech at a level that identifies its sentence, inside the silence xAI leaves around it.
    fn sentence(level: i16, voiced_ms: usize) -> Vec<u8> {
        [(0, 120), (level, voiced_ms), (0, 200)]
            .into_iter()
            .flat_map(|(level, ms)| std::iter::repeat_n(level, ms * 24))
            .flat_map(i16::to_le_bytes)
            .collect()
    }

    fn words(text: &str) -> (serde_json::Value, VoiceEvent) {
        (json!({"type":"response.output_audio_transcript.delta","item_id":"i"}), VoiceEvent::OutputTranscript(text.into()))
    }

    fn audio(pcm: Vec<u8>) -> (serde_json::Value, VoiceEvent) {
        (json!({"type":"response.output_audio.delta","item_id":"i"}), VoiceEvent::AudioPcm24k(pcm))
    }

    /// What the family hears, the words shown, whether the turn ended before `response.done`, and the verdict.
    fn play(lang: Option<&str>, frames: Vec<(serde_json::Value, VoiceEvent)>) -> (Vec<i16>, String, bool, Option<&'static str>) {
        let mut intro = Introduction::new(lang.map(str::to_owned));
        let mut out = Vec::new();
        for (frame, event) in frames {
            let mut events = vec![event];
            intro.hold(&frame, &mut events);
            out.extend(events);
        }
        let early = out.iter().any(|e| matches!(e, VoiceEvent::TurnComplete));
        let settled = intro.finish(&json!({"response":{"status":"completed"}}), &mut out);
        assert_eq!(settled.released, settled.reject_reason.is_none());
        assert_eq!(out.iter().filter(|e| matches!(e, VoiceEvent::TurnComplete)).count(), 1);
        assert!(matches!(out.last(), Some(VoiceEvent::TurnComplete)), "speech after the end");
        let (mut heard, mut shown) = (Vec::new(), String::new());
        for event in &out {
            match event {
                VoiceEvent::AudioPcm24k(pcm) => {
                    heard.extend(pcm.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])));
                }
                VoiceEvent::OutputTranscript(text) => shown.push_str(text),
                _ => {}
            }
        }
        heard.retain(|s| *s != 0);
        heard.dedup();
        (heard, shown, early, settled.reject_reason)
    }

    #[test]
    fn the_first_good_sentence_plays_and_its_tail_does_not() {
        // Live Grok answers of 2026-12-22, and the field failures of 2026-12-21.
        for (lang, first, second) in [
            ("en", "Here's a cow.", " Moo."),
            ("en", "Here's a cow for you.", " Moo!"),
            ("en", "Cow sound playing.", " Enjoy the moo."),
            ("en", "Cow.", " Moo."),
            ("en", "Here's a monkey.", " Ooh-ooh-ah-ah!"),
            ("en", "A bus for you.", " Bus."),
            ("en", "Here's a tractor.", " Tractor"),
            ("en", "Here's the train.", " Enjoy listening."),
            ("en", "Here's the cow's sound.", " Enjoy!"),
            ("he", "הפרה משמיעה קול.", " ההקלטה ממשיכה לנגן."),
            ("he", "הנה סאונד של מכונית.", " שתיקה."),
            ("he", "הנה תופים.", " הקשיבו."),
            ("ru", "Звук коровы.", " Готово."),
            ("ru", "Вот пингвин.", "Пингвин. Тихо."),
            ("ru", "Вот лев.", " Слушай!"),
        ] {
            let split = |pcm: Vec<u8>| pcm.chunks(23_472).map(|c| audio(c.to_vec())).collect::<Vec<_>>();
            let mut frames = vec![words(first)];
            frames.extend(split(sentence(3_000, 900)));
            frames.push(words(second));
            frames.extend(split(sentence(9_000, 400)));
            assert_eq!(play(Some(lang), frames.clone()), (vec![3_000], first.into(), true, None), "{first}");
            // The second sentence's audio can overtake its words.
            let (text, first_audio) = (frames.remove(3), frames.remove(3));
            frames.splice(3..3, [first_audio, text]);
            assert_eq!(play(Some(lang), frames).0, [3_000], "{first}");
            // A server that sends all the words first still ends at the gap.
            let mut frames = vec![words(&format!("{first}{second}"))];
            frames.extend(split([sentence(3_000, 900), sentence(9_000, 400)].concat()));
            assert_eq!(play(Some(lang), frames), (vec![3_000], first.into(), true, None), "{first}");
        }
    }

    #[test]
    fn an_opening_that_names_nothing_makes_way_for_the_announcement() {
        for (lang, opening, announcement) in [
            ("en", "Sure!", " Here's a cow."), ("en", "Here we go!", " A cow!"), ("en", "Moo!", " Here's a cow."),
            ("he", "בטח!", " הנה פרה."), ("ru", "Конечно!", " Вот корова."), ("ru", "Му-у!", " Вот корова."),
        ] {
            let frames = vec![words(opening), audio(sentence(9_000, 300)), words(announcement), audio(sentence(3_000, 700))];
            let (heard, shown, _, reason) = play(Some(lang), frames);
            assert_eq!((heard, shown.as_str(), reason), (vec![3_000], announcement.trim(), None));
            let early = vec![words(opening), audio([sentence(9_000, 300), sentence(3_000, 700)].concat()), words(announcement)];
            assert_eq!(play(Some(lang), early).0, [3_000], "{opening}");
        }
    }

    #[test]
    fn the_devices_own_phrase_needs_no_approval() {
        for phrase in ["Here's a moo cow.", "Here's a Portuguese water dog puppy at the beach.", "Here's a cow."] {
            assert!(phrase.contains("a cow") || validate_intro_caption(phrase, Some("en")).is_err());
            let mut intro = Introduction::scripted(phrase).unwrap();
            let mut events = Vec::new();
            for (frame, event) in [words(phrase), audio(sentence(3_000, 700))] {
                let mut now = vec![event];
                intro.hold(&frame, &mut now);
                events.extend(now);
            }
            assert!(intro.was_heard() && matches!(&events[0], VoiceEvent::OutputTranscript(t) if t == phrase));
        }
        for unusable in ["", "...", "sounds.play({})", "הנה Cow.", "Вот Cow.", "Here's פרה."] {
            assert!(Introduction::scripted(unusable).is_none(), "{unusable}");
        }
    }

    #[test]
    fn a_single_sentence_is_never_cut() {
        for (lang, text) in [
            (Some("en"), "Listen to this tiger!"), (Some("en"), "Listen to the duck quack!"), (Some("en"), "Here's a cow!"),
            (Some("en"), "Here's the sound of a cow"), (Some("en"), "Here's a sonic boom!"), (Some("en"), "Here's a mute swan!"),
            (Some("en"), "Here's a quiet owl!"), (Some("he"), "הנה הנמר שלנו!"), (Some("he"), "שימו לב, הנה פרה!"),
            (Some("he"), "הנה סאונד של מכונית!"), (Some("he"), "הקשיבו לנמר!"), (Some("ru"), "Послушай, как рычит тигр!"),
            (Some("ru"), "Вот пингвин!"), (None, "Coming right up!"),
        ] {
            let frames = vec![words(text), audio(sentence(3_000, 900))];
            let (heard, shown, _, reason) = play(lang, frames);
            assert_eq!((heard, shown.as_str(), reason), (vec![3_000], text, None));
            // Only the final carried the words.
            let done = json!({"type":"response.output_audio_transcript.done","transcript":text});
            let late = vec![audio(sentence(3_000, 900)), (done, VoiceEvent::SessionReady)];
            assert_eq!(play(lang, late).1, text);
        }
        // A dramatic pause belongs to the sentence.
        let pause = [sentence(3_000, 300), sentence(4_000, 500)].concat();
        assert_eq!(play(Some("en"), vec![words("Listen... a lion!"), audio(pause)]).0, [3_000, 4_000]);
    }

    #[test]
    fn nothing_worth_saying_stays_silent_and_says_why() {
        for (lang, caption, pcm, reason) in [
            (None, "", 9_600, "empty"),
            (None, "   ", 9_600, "empty"),
            (None, "Listen to this duck!", 0, "empty_or_odd_pcm"),
            (None, "Listen to this duck!", MAX_PCM_BYTES + 2, "bounds_or_duplicate_part"),
            (Some("he"), "הנה מכונית שתיקה", 9_600, "stage_direction"),
            (Some("ru"), "Вот пингвин тихо", 9_600, "stage_direction"),
            (Some("en"), "Duck [quiet]", 9_600, "stage_direction"),
            (Some("en"), "Here's a cow, moo!", 9_600, "onomatopoeia"),
            (Some("en"), "Moo moo moo", 9_600, "onomatopoeia"),
            (Some("he"), "הנה פרה מו", 9_600, "onomatopoeia"),
            (Some("ru"), "Вот собака гав", 9_600, "onomatopoeia"),
            (Some("en"), "Quack quack!", 9_600, "repeated_word"),
            (Some("en"), "Here's a train, enjoy listening", 9_600, "signoff"),
            (Some("en"), "Here comes a very big loud brown farm cow sound right now", 9_600, "too_long"),
            (Some("ru"), "Here is a cow!", 9_600, "script_drift"),
            (Some("he"), "Listen to this cow!", 9_600, "script_drift"),
            (Some("en"), "הנה פרה!", 9_600, "script_drift"),
            (Some("en"), "Sure!", 9_600, "empty"),
        ] {
            let frames = vec![audio(vec![90; pcm]), words(caption)];
            let (heard, shown, early, refused) = play(lang, frames);
            assert_eq!((heard, shown.as_str(), early, refused), (vec![], "", false, Some(reason)), "{caption}");
        }
        let mut leaked = Introduction::new(Some("en".into()));
        let mut events = vec![VoiceEvent::AudioPcm24k(vec![1; 480]), VoiceEvent::OutputTranscript("Here's sounds.play({})".into())];
        leaked.hold(&json!({}), &mut events);
        assert_eq!(leaked.finish(&json!({"response":{"status":"completed"}}), &mut events).reject_reason, Some("tool_speech"));
        assert!(matches!(events.as_slice(), [VoiceEvent::ToolSpeechBlocked, VoiceEvent::TurnComplete]));
        let cut = Introduction::new(Some("en".into())).finish(&json!({"response":{"status":"failed"}}), &mut Vec::new());
        assert_eq!(cut.reject_reason, Some("incomplete_status"));
    }

    #[test]
    fn zero_pcm_or_failed_response_never_settles_as_released() {
        // 1. Valid caption + all-zero PCM must emit ZERO AudioPcm24k / OutputTranscript frames
        //    and be rejected (never satisfying downstream bridge announcement checks).
        let mut silent_intro = Introduction::new(Some("en".into()));
        let mut silent_out = Vec::new();
        for (frame, event) in [words("Here's a cow!"), audio(vec![0u8; 9_600])] {
            let mut evs = vec![event];
            silent_intro.hold(&frame, &mut evs);
            silent_out.extend(evs);
        }
        let silent_settled =
            silent_intro.finish(&json!({"response":{"status":"completed"}}), &mut silent_out);
        assert!(!silent_settled.released);
        assert_eq!(silent_settled.reject_reason, Some("empty_or_odd_pcm"));
        assert!(
            !silent_out
                .iter()
                .any(|e| matches!(e, VoiceEvent::AudioPcm24k(_) | VoiceEvent::OutputTranscript(_))),
            "all-zero PCM must never emit AudioPcm24k or OutputTranscript: {silent_out:?}"
        );

        // 1b. MAX_PCM_BYTES (168,000) of leading zero bytes followed by multiple voiced PCM
        //     packets must latch rejection permanently and emit ZERO audio.
        let mut trunc_intro = Introduction::new(Some("en".into()));
        let mut trunc_out = Vec::new();
        for (frame, event) in [
            words("Here's a cow!"),
            audio(vec![0u8; MAX_PCM_BYTES]),
            audio(sentence(3_000, 100)),
            audio(sentence(4_000, 200)),
        ] {
            let mut evs = vec![event];
            trunc_intro.hold(&frame, &mut evs);
            trunc_out.extend(evs);
        }
        let trunc_settled =
            trunc_intro.finish(&json!({"response":{"status":"completed"}}), &mut trunc_out);
        assert!(!trunc_settled.released);
        assert!(
            !trunc_out
                .iter()
                .any(|e| matches!(e, VoiceEvent::AudioPcm24k(_) | VoiceEvent::OutputTranscript(_))),
            "truncated leading-silence audio must never emit silent PCM: {trunc_out:?}"
        );

        // 2. Valid caption + voiced audio followed by `response.audio.done` and then a failed
        //    `response.done` must report `incomplete_status` without duplicating TurnComplete.
        let mut intro = Introduction::new(Some("en".into()));
        let mut out = Vec::new();
        for (frame, event) in [words("Here's a cow."), audio(sentence(3_000, 300))] {
            let mut events = vec![event];
            intro.hold(&frame, &mut events);
            out.extend(events);
        }
        let mut done_ev = Vec::new();
        intro.hold(&json!({"type":"response.audio.done"}), &mut done_ev);
        out.extend(done_ev);
        let settled = intro.finish(&json!({"response":{"status":"failed"}}), &mut out);
        assert!(!settled.released, "failed response.done after audio.done must not settle as released");
        assert_eq!(settled.reject_reason, Some("incomplete_status"));
        assert_eq!(
            out.iter().filter(|e| matches!(e, VoiceEvent::TurnComplete)).count(),
            1
        );
    }

    #[test]
    fn post_pause_held_audio_still_enforces_max_pcm_bytes() {
        // After a >= 200 ms gap moves audio into `self.held`, subsequent packets + end() must
        // still enforce MAX_PCM_BYTES (3.5 s).
        let mut intro = Introduction::new(Some("en".into()));
        let mut out = Vec::new();
        let pause_and_first = [sentence(3_000, 400), sentence(4_000, 400)].concat();
        let huge_tail = sentence(5_000, 4_500);
        for (frame, event) in [
            words("Listen... a lion!"),
            audio(pause_and_first),
            audio(huge_tail),
        ] {
            let mut events = vec![event];
            intro.hold(&frame, &mut events);
            out.extend(events);
        }
        let settled = intro.finish(&json!({"response":{"status":"completed"}}), &mut out);
        assert!(settled.released);
        let total_pcm_bytes: usize = out
            .iter()
            .filter_map(|e| match e {
                VoiceEvent::AudioPcm24k(b) => Some(b.len()),
                _ => None,
            })
            .sum();
        assert!(
            total_pcm_bytes <= MAX_PCM_BYTES,
            "post-pause held audio exceeded MAX_PCM_BYTES: {total_pcm_bytes} > {MAX_PCM_BYTES}"
        );
    }
}
