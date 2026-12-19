// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! A sound-only continuation has one authorized sentence. Grok can send audio
//! before its caption or revise the final words. Hold this short response until
//! it closes so an unexpected action or spoken tool payload stays silent.

use crate::voice::{VoiceEvent, tool_speech::ToolSpeech};
use serde_json::Value;
use std::time::{Duration, Instant};

pub(super) const MAX_PCM_BYTES: usize = 3 * 24_000 * 2;
const MAX_CAPTION_BYTES: usize = 512;
// The bridge releases an unintroduced sound after 2.4 seconds.
const MAX_WAIT: Duration = Duration::from_millis(2_300);

#[derive(Debug)]
pub(super) struct Introduction {
    started: Instant,
    expected: String,
    caption: String,
    pcm: Vec<u8>,
    item_id: Option<String>,
    output_index: Option<u64>,
    content_index: Option<u64>,
    rejected: bool,
    tool_speech: bool,
}

pub(super) fn words(text: &str) -> String {
    text.trim()
        .trim_end_matches(['.', '!', '?'])
        .chars()
        .filter(|c| !matches!(*c, '\u{0591}'..='\u{05c7}' | '\u{0301}' | ','))
        .map(|c| if c == '’' { '\'' } else { c })
        .flat_map(char::to_lowercase)
        .collect()
}

impl Introduction {
    pub(super) fn new(script: String) -> Self {
        Self {
            started: Instant::now(),
            expected: words(&script),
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
    // the same final. A second audio part would speak the sentence twice.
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
        self.rejected |=
            words(text) != self.expected || !self.expected.starts_with(&words(&self.caption));
        self.caption = text.to_owned();
    }

    pub(super) fn finish(
        mut self,
        frame: &Value,
        events: &mut Vec<VoiceEvent>,
    ) -> Option<(String, Vec<u8>)> {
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
        let release = status == "completed"
            && !self.tool_speech
            && !self.rejected
            && Instant::now() < self.deadline()
            && !self.pcm.is_empty()
            && self.pcm.len() % 2 == 0
            && words(&self.caption) == self.expected;
        let verified = if release {
            let cached_pcm = self.pcm.clone();
            events.push(VoiceEvent::OutputTranscript(self.caption));
            events.push(VoiceEvent::AudioPcm24k(self.pcm));
            Some((self.expected, cached_pcm))
        } else {
            if self.tool_speech {
                events.push(VoiceEvent::ToolSpeechBlocked);
            }
            None
        };
        events.push(VoiceEvent::TurnComplete);
        log::info!(
            event = "xai_grok_sound_introduction",
            status = status,
            released = release,
            tool_speech = self.tool_speech;
            "Settled live Grok sound introduction"
        );
        verified
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn live_introductions_require_one_bounded_matching_sentence_and_pcm() {
        let done = json!({"response":{"status":"completed"}});
        for (caption, bytes) in [
            ("", 4),
            ("Here's a duck.", 0),
            ("Here's a duck.", 3),
            ("Here's a duck.", MAX_PCM_BYTES + 2),
            ("Here's a duck. Here's a duck.", 4),
            ("Here's a duck. Enjoy!", 4),
            ("Here's a dog.", 4),
        ] {
            let mut intro = Introduction::new("Here's a duck.".into());
            let mut events = vec![
                VoiceEvent::AudioPcm24k(vec![1; bytes]),
                VoiceEvent::OutputTranscript(caption.to_owned()),
            ];
            intro.hold(&json!({}), &mut events);
            assert!(events.is_empty());
            intro.finish(&done, &mut events);
            assert!(matches!(events.as_slice(), [VoiceEvent::TurnComplete]));
        }
        let mut intro = Introduction::new("Here's a duck.".into());
        let mut events = vec![
            VoiceEvent::AudioPcm24k(vec![1, 2]),
            VoiceEvent::OutputTranscript("Here’s a".into()),
            VoiceEvent::AudioPcm24k(vec![3, 4]),
        ];
        intro.hold(&json!({}), &mut events);
        intro.finish(
            &json!({"response":{"output":[{"content":[{"transcript":"Here’s a duck!"}]}]}}),
            &mut events,
        );
        assert!(matches!(
            events.as_slice(),
            [VoiceEvent::OutputTranscript(text), VoiceEvent::AudioPcm24k(bytes), VoiceEvent::TurnComplete]
            if text == "Here’s a duck!" && bytes == &[1, 2, 3, 4]
        ));
    }
}
