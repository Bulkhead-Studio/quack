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
const MAX_INTRO_WORDS: usize = 10;
// Safely below the bridge's `3_400 ms` Grok unintroduced-sound release deadline.
const MAX_WAIT: Duration = Duration::from_millis(3_200);

/// Lightweight deterministic content guard for agentic spoken Sound Pack intros:
/// allows any natural warm phrasing in the user's language while blocking multi-sentence
/// monologues, repeated onomatopoeia imitations ("moo moo moo"), and cross-script language drift.
fn caption_is_valid_intro(caption: &str, expected_lang: Option<&str>) -> bool {
    let trimmed = caption.trim();
    if trimmed.is_empty() {
        return false;
    }
    let words: Vec<&str> = trimmed.split_whitespace().collect();
    if words.is_empty() || words.len() > MAX_INTRO_WORDS {
        return false;
    }
    // Count terminal sentence-ending punctuation groups (ignoring ellipsis `...` / `…` and
    // collapsing `!?` runs); allow up to 2 brief sentences within `MAX_INTRO_WORDS` so natural
    // warm intros like `"Sure! Here's a cow."` or `"בבקשה! הנה אריה."` pass while multi-sentence
    // monologues (`3+` sentences, including an unpunctuated trailing 3rd clause) are rejected.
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
        let is_term = matches!(ch, '.' | '!' | '?');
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
    if total_sentences > 2 {
        return false;
    }
    // Reject any normalized word repeated 3+ times (catches vocal imitations like "moo, moo, moo").
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for raw in &words {
        let norm: String = raw
            .chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect();
        if !norm.is_empty() {
            let entry = counts.entry(norm).or_insert(0);
            *entry += 1;
            if *entry >= 3 {
                return false;
            }
        }
    }
    if let Some(lang) = expected_lang {
        match lang {
            "he" if !trimmed
                .chars()
                .any(|c| ('\u{0590}'..='\u{05FF}').contains(&c)) =>
            {
                return false;
            }
            "ru" if !trimmed
                .chars()
                .any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)) =>
            {
                return false;
            }
            _ => {}
        }
    }
    true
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

    pub(super) fn finish(mut self, frame: &Value, events: &mut Vec<VoiceEvent>) -> bool {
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
        let caption_valid = caption_is_valid_intro(&self.caption, self.expected_lang.as_deref());
        let caption_chars = self.caption.chars().count() as u64;
        let pcm_bytes = self.pcm.len() as u64;
        let elapsed_ms = self.started.elapsed().as_millis() as u64;
        let release = status == "completed"
            && !self.tool_speech
            && !self.rejected
            && caption_valid
            && Instant::now() < self.deadline()
            && !self.pcm.is_empty()
            && self.pcm.len() % 2 == 0;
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
            elapsed_ms = elapsed_ms,
            caption_chars = caption_chars,
            pcm_bytes = pcm_bytes;
            "Settled live Grok sound introduction"
        );
        release
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn live_introductions_allow_varied_natural_intros_and_reject_unsafe_or_unbounded_output() {
        let done = json!({"response":{"status":"completed"}});
        for (lang, caption, bytes) in [
            (None, "", 4),
            (None, "   ", 4),
            (None, "Listen to this duck!", 0),
            (None, "Listen to this duck!", 3),
            (None, "Listen to this duck!", MAX_PCM_BYTES + 2),
            // Reject multi-sentence monologues, repeated imitations, rambling, and script drift.
            (Some("en"), "Here's a cow! Moo, moo, moo!", 4),
            (Some("en"), "Moo moo moo", 4),
            (Some("en"), "Okay! Listen closely. Here comes a cow!", 4),
            (Some("en"), "Okay! Listen closely. Here comes a cow", 4),
            (Some("en"), "Here comes a very big loud brown farm cow sound right now for you today", 4),
            (Some("ru"), "Here is a cow!", 4),
            (Some("he"), "Listen to this cow!", 4),
        ] {
            let mut intro = Introduction::new(lang.map(str::to_owned));
            let mut events = vec![
                VoiceEvent::AudioPcm24k(vec![1; bytes]),
                VoiceEvent::OutputTranscript(caption.to_owned()),
            ];
            intro.hold(&json!({}), &mut events);
            assert!(events.is_empty());
            assert!(
                !intro.finish(&done, &mut events),
                "intro should be rejected: lang={lang:?} caption={caption:?} bytes={bytes}"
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
        assert!(!bad.finish(&done, &mut bad_events));
        assert!(matches!(
            bad_events.as_slice(),
            [VoiceEvent::ToolSpeechBlocked, VoiceEvent::TurnComplete]
        ));

        // Natural, varied agentic introductions in EN/HE/RU (not matching any fixed script) pass.
        for (lang, natural) in [
            (Some("en"), "Listen to this tiger!"),
            (Some("en"), "Sure! Here's a cow."),
            (Some("en"), "Listen... a lion!"),
            (Some("he"), "הנה הנמר שלנו!"),
            (Some("he"), "בבקשה! הנה אריה."),
            (Some("ru"), "Послушай, как рычит тигр!"),
            (Some("ru"), "Вот лев. Слушай!"),
            (None, "Coming right up!"),
        ] {
            let mut intro = Introduction::new(lang.map(str::to_owned));
            let mut events = vec![
                VoiceEvent::AudioPcm24k(vec![1, 2]),
                VoiceEvent::OutputTranscript(natural.to_owned()),
                VoiceEvent::AudioPcm24k(vec![3, 4]),
            ];
            intro.hold(&json!({}), &mut events);
            assert!(
                intro.finish(
                    &json!({"response":{"output":[{"content":[{"transcript":natural}]}]}}),
                    &mut events,
                ),
                "natural intro should pass: lang={lang:?} caption={natural:?}"
            );
            assert!(matches!(
                events.as_slice(),
                [VoiceEvent::OutputTranscript(text), VoiceEvent::AudioPcm24k(bytes), VoiceEvent::TurnComplete]
                if text == natural && bytes == &[1, 2, 3, 4]
            ));
        }
    }
}
