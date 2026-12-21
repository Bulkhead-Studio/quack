// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Bounded live spoken introduction before a Sound Pack recording plays.
//! Grok speaks naturally in the user's language (using guidance rather than a
//! rigid script), while audio is held until `response.done` so an unexpected
//! tool call, duplicate audio part, or spoken tool payload stays silent and the
//! Sound Pack still releases cleanly.

use crate::voice::{VoiceEvent, tool_speech::ToolSpeech};
use serde_json::Value;
use std::time::{Duration, Instant};

/// Upper bound on a single spoken introduction (3.5 s of 24 kHz mono PCM16).
pub(super) const MAX_PCM_BYTES: usize = 3_500 * 48;
const MAX_CAPTION_BYTES: usize = 512;
const MAX_INTRO_WORDS: usize = 6;
// Safely below the bridge's `3_400 ms` Grok unintroduced-sound release deadline.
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

fn is_repeat_exempt_function_word(token: &str) -> bool {
    matches!(token, "a" | "an" | "the" | "of" | "and" | "de" | "של" | "את" | "и")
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

/// Deterministic content guard for agentic spoken Sound Pack intros:
/// allows any natural single-phrase 1–6 word intro in the user's language while blocking
/// multi-sentence tails (the primary carrier of `"Cow. Moo."`, `"הנה מכונית. שתיקה."`,
/// `"Вот пингвин. Тихо."`, double nouns, and sign-offs), stage-direction leaks, vocal
/// sound imitations, repeated tokens, and cross-script language drift.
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
        let is_term = matches!(ch, '.' | '!' | '?' | ';' | ':' | '\n');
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

#[derive(Debug)]
pub(super) struct Introduction {
    started: Instant,
    expected_lang: Option<String>,
    caption: String,
    pcm: Vec<u8>,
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
            caption: String::new(),
            pcm: Vec::new(),
            item_id: None,
            output_index: None,
            content_index: None,
            rejected: false,
            tool_speech: false,
        }
    }

    pub(super) fn deadline(&self) -> Instant {
        self.started + MAX_WAIT
    }

    pub(super) fn hold(&mut self, frame: &Value, events: &mut Vec<VoiceEvent>) {
        let output = frame["output_index"].as_u64();
        let content = frame["content_index"].as_u64();
        let item = frame["item_id"].as_str();
        match frame["type"].as_str() {
            Some("response.output_item.done") => self.check_item(&frame["item"], output),
            Some("response.content_part.done") => {
                self.check_part(&frame["part"], item, output, content)
            }
            Some("response.audio_transcript.done" | "response.output_audio_transcript.done") => {
                self.bind_audio(item, output, content);
                if let Some(text) = frame["transcript"].as_str() {
                    self.check_final(text);
                }
            }
            Some(
                "response.audio.delta"
                | "response.output_audio.delta"
                | "response.audio_transcript.delta"
                | "response.output_audio_transcript.delta",
            ) => {
                self.bind_audio(item, output, content);
            }
            _ => {}
        }
        events.retain(|event| {
            match event {
                VoiceEvent::AudioPcm24k(pcm) if self.pcm.len() + pcm.len() <= MAX_PCM_BYTES => {
                    self.pcm.extend_from_slice(pcm);
                }
                VoiceEvent::OutputTranscript(text)
                    if self.caption.len() + text.len() <= MAX_CAPTION_BYTES =>
                {
                    self.caption.push_str(text);
                }
                VoiceEvent::OutputTranscript(_) | VoiceEvent::AudioPcm24k(_) => {
                    self.rejected = true
                }
                VoiceEvent::ToolSpeechBlocked | VoiceEvent::ToolCall { .. } => {
                    self.tool_speech = true
                }
                _ => return true,
            }
            false
        });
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
        self.tool_speech |= item["type"] == "function_call";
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

    fn check_final(&mut self, text: &str) {
        if text.len() > MAX_CAPTION_BYTES {
            self.rejected = true;
            return;
        }
        self.tool_speech |= ToolSpeech::rejects_complete(text);
        self.caption = text.to_owned();
    }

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
        self.tool_speech |= ToolSpeech::rejects_complete(&self.caption);
        let caption_res = validate_intro_caption(&self.caption, self.expected_lang.as_deref());
        let caption_valid = caption_res.is_ok();
        let expired = Instant::now() >= self.deadline();
        let pcm_invalid = self.pcm.is_empty() || self.pcm.len() % 2 != 0;
        let reject_reason = if status != "completed" {
            Some("incomplete_status")
        } else if self.tool_speech {
            Some("tool_speech")
        } else if self.rejected {
            Some("bounds_or_duplicate_part")
        } else if let Err(reason) = caption_res {
            Some(reason.as_str())
        } else if expired {
            Some("deadline_expired")
        } else if pcm_invalid {
            Some("empty_or_odd_pcm")
        } else {
            None
        };
        let caption_chars = self.caption.chars().count() as u64;
        let pcm_bytes = self.pcm.len() as u64;
        let elapsed_ms = self.started.elapsed().as_millis() as u64;
        let release = reject_reason.is_none();
        if release {
            events.push(VoiceEvent::OutputTranscript(self.caption));
            events.push(VoiceEvent::AudioPcm24k(self.pcm));
        } else if self.tool_speech {
            events.push(VoiceEvent::ToolSpeechBlocked);
        }
        events.push(VoiceEvent::TurnComplete);
        log::info!(
            event = "xai_grok_sound_introduction",
            status = status,
            released = release,
            tool_speech = self.tool_speech,
            rejected = self.rejected,
            caption_valid = caption_valid,
            reject_reason = reject_reason.unwrap_or("none"),
            elapsed_ms = elapsed_ms,
            caption_chars = caption_chars,
            pcm_bytes = pcm_bytes;
            "Settled live Grok sound introduction"
        );
        IntroSettlement {
            released: release,
            reject_reason,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn live_introductions_allow_varied_natural_intros_and_reject_unsafe_or_unbounded_output() {
        let done = json!({"response":{"status":"completed"}});
        for (lang, caption, bytes, expected_reason) in [
            (None, "", 4, "empty"),
            (None, "   ", 4, "empty"),
            (None, "Listen to this duck!", 0, "empty_or_odd_pcm"),
            (None, "Listen to this duck!", 3, "empty_or_odd_pcm"),
            (
                None,
                "Listen to this duck!",
                MAX_PCM_BYTES + 2,
                "bounds_or_duplicate_part",
            ),
            // Real 2026-12-21 field failures: multi-sentence mimicry, stage directions,
            // double nouns, banned sign-offs, rambling, and script drift.
            (Some("en"), "Cow. Moo.", 4, "multi_sentence"),
            (Some("en"), "Dog. Woof.", 4, "multi_sentence"),
            (Some("en"), "Here's a cow! Moo, moo, moo!", 4, "multi_sentence"),
            (Some("en"), "A chicken clucking. Cluck cluck!", 4, "multi_sentence"),
            (Some("en"), "Here's a monkey. Ooh-ooh-ah-ah!", 4, "multi_sentence"),
            (Some("en"), "Bicycle bell. Ring ring.", 4, "multi_sentence"),
            (Some("en"), "Drums coming up. Boom boom.", 4, "multi_sentence"),
            (Some("en"), "A bus for you. Bus.", 4, "multi_sentence"),
            (Some("en"), "Taxi time. Taxi.", 4, "multi_sentence"),
            (Some("en"), "Penguin coming up. Penguin.", 4, "multi_sentence"),
            (Some("en"), "Here's a tractor. Tractor", 4, "multi_sentence"),
            (Some("en"), "Here's the train. Enjoy listening.", 4, "multi_sentence"),
            (Some("en"), "Car. Playing now.", 4, "multi_sentence"),
            (Some("en"), "Sure! Here's a cow.", 4, "multi_sentence"),
            (Some("he"), "הנה סאונד של מכונית. שתיקה.", 4, "multi_sentence"),
            (Some("he"), "הקול של הטיל. הקשבה.", 4, "multi_sentence"),
            (Some("he"), "הנה תופים. הקשיבו.", 4, "multi_sentence"),
            (Some("ru"), "Вот пингвин.Пингвин. Тихо.", 4, "multi_sentence"),
            (Some("ru"), "Вот лев. Слушай!", 4, "multi_sentence"),
            // Single-sentence stage-direction leaks, onomatopoeia, repeats, and sign-offs.
            (Some("he"), "הנה מכונית שתיקה", 4, "stage_direction"),
            (Some("he"), "הקול של הטיל הקשבה", 4, "stage_direction"),
            (Some("ru"), "Вот пингвин тихо", 4, "stage_direction"),
            (Some("en"), "Here's a car silence", 4, "stage_direction"),
            (Some("en"), "Duck [quiet]", 4, "stage_direction"),
            (Some("en"), "Duck [mute]", 4, "stage_direction"),
            (Some("en"), "Here's a cow, moo!", 4, "onomatopoeia"),
            (Some("en"), "Moo moo moo", 4, "onomatopoeia"),
            (Some("he"), "הנה פרה מו", 4, "onomatopoeia"),
            (Some("ru"), "Вот собака гав", 4, "onomatopoeia"),
            (Some("en"), "Bus bus!", 4, "repeated_word"),
            (Some("en"), "Quack quack!", 4, "repeated_word"),
            (Some("en"), "Cluck cluck!", 4, "repeated_word"),
            (Some("en"), "Here's a train, enjoy listening", 4, "signoff"),
            (
                Some("en"),
                "Here comes a very big loud brown farm cow sound right now",
                4,
                "too_long",
            ),
            (Some("ru"), "Here is a cow!", 4, "script_drift"),
            (Some("he"), "Listen to this cow!", 4, "script_drift"),
            (Some("en"), "הנה פרה!", 4, "script_drift"),
        ] {
            let mut intro = Introduction::new(lang.map(str::to_owned));
            let mut events = vec![
                VoiceEvent::AudioPcm24k(vec![1; bytes]),
                VoiceEvent::OutputTranscript(caption.to_owned()),
            ];
            intro.hold(&json!({}), &mut events);
            assert!(events.is_empty());
            let settlement = intro.finish(&done, &mut events);
            assert!(
                !settlement.released,
                "intro should be rejected: lang={lang:?} caption={caption:?} bytes={bytes}"
            );
            assert_eq!(
                settlement.reject_reason,
                Some(expected_reason),
                "unexpected reject_reason for lang={lang:?} caption={caption:?}"
            );
            assert!(matches!(events.as_slice(), [VoiceEvent::TurnComplete]));
        }

        // Tool syntax in a live intro must still be blocked and reported.
        let mut bad = Introduction::new(Some("en".into()));
        let mut bad_events = vec![
            VoiceEvent::AudioPcm24k(vec![1, 2, 3, 4]),
            VoiceEvent::OutputTranscript("Here's sounds.play({})".into()),
        ];
        bad.hold(&json!({}), &mut bad_events);
        let bad_settlement = bad.finish(&done, &mut bad_events);
        assert!(!bad_settlement.released);
        assert_eq!(bad_settlement.reject_reason, Some("tool_speech"));
        assert!(matches!(
            bad_events.as_slice(),
            [VoiceEvent::ToolSpeechBlocked, VoiceEvent::TurnComplete]
        ));

        // Natural, varied single-phrase agentic introductions in EN/HE/RU pass cleanly.
        for (lang, natural) in [
            (Some("en"), "Listen to this tiger!"),
            (Some("en"), "Listen to the duck quack!"),
            (Some("en"), "Here's a cow!"),
            (Some("en"), "Listen... a lion!"),
            (Some("en"), "Here's the sound of a cow"),
            (Some("en"), "Here's a sonic boom!"),
            (Some("en"), "Here's a mute swan!"),
            (Some("en"), "Here's a quiet owl!"),
            (Some("he"), "הנה הנמר שלנו!"),
            (Some("he"), "שימו לב, הנה פרה!"),
            (Some("he"), "הנה סאונד של מכונית!"),
            (Some("he"), "הקשיבו לנמר!"),
            (Some("ru"), "Послушай, как рычит тигр!"),
            (Some("ru"), "Вот пингвин!"),
            (None, "Coming right up!"),
        ] {
            let mut intro = Introduction::new(lang.map(str::to_owned));
            let mut events = vec![
                VoiceEvent::AudioPcm24k(vec![1, 2]),
                VoiceEvent::OutputTranscript(natural.to_owned()),
                VoiceEvent::AudioPcm24k(vec![3, 4]),
            ];
            intro.hold(&json!({}), &mut events);
            let settlement = intro.finish(
                &json!({"response":{"output":[{"content":[{"transcript":natural}]}]}}),
                &mut events,
            );
            assert!(
                settlement.released && settlement.reject_reason.is_none(),
                "natural intro should pass: lang={lang:?} caption={natural:?} reason={:?}",
                settlement.reject_reason
            );
            assert!(matches!(
                events.as_slice(),
                [VoiceEvent::OutputTranscript(text), VoiceEvent::AudioPcm24k(bytes), VoiceEvent::TurnComplete]
                if text == natural && bytes == &[1, 2, 3, 4]
            ));
        }
    }
}
