// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Keep wire syntax off the speaker and screen. The bridge and dialogue
//! grader feed the same incremental parser. A tool noun by itself can
//! delay an opening fragment but cannot mute an ordinary sentence.

const TOOLS: &[&str] = &[
    "sounds",
    "music",
    "youtube",
    "cameras",
    "photos",
    "home_control",
    "timer",
    "device_control",
    "app_open",
    "weather",
    "web_search",
    "media_stop",
    "clock_now",
    "calendar_next",
    "jobs",
    "canvas_show",
    "canvas_interact",
    "canvas_close",
    "screen_act",
    "screen",
    "family",
    "conversation_end",
    "memory",
    "alarm",
    "app",
    "calendar",
    "canvas",
    "clock",
    "conversation",
    "device",
    "focus",
    "home",
    "media",
    "settings",
    "speaker",
    "screensaver",
    "wake",
    "web",
];

const MARKERS: &[&str] = &[
    "<tool_call",
    "<tool>",
    "<function>",
    "<|channel|",
    "assistant to=",
    "<tool name=",
    "<function name=",
    "<function=",
    "<function_call",
    "<|tool",
    "[tool_call",
    "[tool call]",
    "to=functions",
    "tool_call",
    "function_call",
    "tool_name",
    "call_id",
    "reply_lang",
    "spoken_language",
    "presentation_id",
    "silent_ack",
    "suppress_speech",
    "lead_in",
    "duration_secs",
    "response.create",
    "conversation.item.create",
    "input_audio_buffer",
    "delegation.context.append",
    "session.commentary.append",
    "session.instructions.append",
    "tool call:",
    "tool name:",
    "function call:",
    "function name:",
    "вызов функции:",
    "вызов инструмента:",
    "קריאה לכלי:",
    "```",
];

#[derive(Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Clear,
    Word,
    Syntax,
    Blocked,
}

#[derive(Default, Debug)]
pub struct ToolSpeech {
    recent: String,
    state: State,
}

impl ToolSpeech {
    pub fn rejects_complete(text: &str) -> bool {
        let mut guard = Self::default();
        guard.observe(text);
        guard.finish();
        guard.blocked()
    }

    pub fn blocked(&self) -> bool {
        self.state == State::Blocked
    }

    pub fn partial(&self) -> bool {
        matches!(self.state, State::Word | State::Syntax)
    }

    /// "Music." can be the whole answer. "to=func" cannot.
    pub fn finish(&mut self) {
        self.state = match self.state {
            State::Syntax | State::Blocked => State::Blocked,
            _ => State::Clear,
        };
    }

    pub fn block(&mut self) {
        self.state = State::Blocked;
    }

    pub fn observe(&mut self, delta: &str) {
        if self.blocked() || delta.is_empty() {
            return;
        }
        // Retain a bounded suffix even if a provider delivers a very long caption.
        let mut rest = delta;
        while !rest.is_empty() {
            let (part, tail) = rest.split_at(rest.floor_char_boundary(512));
            self.recent
                .extend(part.chars().flat_map(char::to_lowercase));
            self.state = classify(self.recent.trim_start());
            if self.blocked() {
                self.recent.clear();
                return;
            }
            if self.recent.len() > 256 {
                let cut = self.recent.floor_char_boundary(self.recent.len() - 128);
                self.recent.drain(..cut);
            }
            rest = tail;
        }
    }
}

// Facade aliases can also be the canonical name with its first dot
// flattened. Keep the permission check in one place.
fn wire_name(token: &str) -> bool {
    TOOLS.contains(&token)
        || token.split_once('_').is_some_and(|(name, action)| {
            crate::policy::is_allowed_for_family_voice(&format!("{name}.{action}"))
        })
}

fn starts_clause(text: &str, token: &str) -> bool {
    text.strip_suffix(token).is_some_and(|before| {
        let before = before.trim_end();
        before.is_empty() || before.ends_with(['.', '!', '?', ':', ',', '—'])
    })
}

fn classify(text: &str) -> State {
    if MARKERS.iter().any(|m| text.contains(m))
        || text
            .split('{')
            .skip(1)
            .any(|s| s.trim_start().starts_with(['"', '\'', '“']))
    {
        return State::Blocked;
    }

    // Only canonical actions match dotted names. Domains such as youtube.com
    // and sentence boundaries ("I like music. Play ...") are plain speech.
    let ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    // Some transcripts spell punctuation and parameter names out loud.
    // Require an exact action or a structured argument after a declared tool.
    let mut words = text.split_whitespace();
    let mut word = false;
    while let Some(name) = words.next() {
        if !TOOLS.contains(&name) {
            continue;
        }
        let mut rest = words.clone();
        let Some(op) = rest.next() else { continue };
        let field = op.trim_end_matches([':', '=']);
        let value = rest
            .next()
            .unwrap_or_default()
            .trim_end_matches(['.', ',', ')']);
        let separator = match field {
            "dot" | "точка" | "נקודה" => Some("."),
            "underscore" => Some("_"),
            _ => None,
        };
        if let Some(sep) = separator {
            let full = format!("{name}{sep}{value}");
            if crate::policy::is_allowed_for_family_voice(&full) || wire_name(&full) {
                return State::Blocked;
            }
            word |= rest.next().is_none();
        } else if matches!(
            field,
            "arguments" | "parameters" | "subject" | "action" | "query"
        ) {
            let actions = [
                "play",
                "set",
                "pause",
                "replay",
                "different",
                "search",
                "show",
                "stop",
            ];
            if op != field || actions.contains(&value) {
                return State::Blocked;
            }
            word |= rest.next().is_none() && actions.iter().any(|action| action.starts_with(value));
        } else if value.is_empty()
            && [
                "dot",
                "точка",
                "נקודה",
                "underscore",
                "arguments",
                "parameters",
                "subject",
                "query",
                "action",
            ]
            .iter()
            .any(|s| s.starts_with(op))
        {
            word = true;
        }
    }
    for (position, token) in text.match_indices(|c: char| matches!(c, '(' | '{' | '=' | '.')) {
        let prefix = text[..position].trim_end();
        let name = prefix.rsplit(|c| !ident(c)).next().unwrap_or_default();
        let suffix = &text[position + 1..];
        if token != "." {
            if TOOLS.contains(&name) {
                if token != "("
                    || position == prefix.len()
                    || suffix.trim_start().starts_with(['{', ')'])
                    || suffix.split(')').next().unwrap_or_default().contains('=')
                {
                    return State::Blocked;
                }
                word |= !suffix.contains(')');
            }
        } else if name == "functions" || TOOLS.contains(&name) {
            let verb = suffix.split(|c| !ident(c)).next().unwrap_or_default();
            if !verb.is_empty()
                && (name == "functions"
                    || crate::policy::is_allowed_for_family_voice(&format!("{name}.{verb}")))
            {
                return State::Blocked;
            }
            // An apparent top-level domain can still be the start of
            // an action. At a word boundary, ordinary domains stay audible.
            word |= verb.len() == suffix.len()
                && verb.len() < 48
                && starts_clause(prefix, name)
                && !matches!(verb, "com" | "net" | "org" | "ru");
        }
    }
    let end = text.trim_end();
    let last = end.rsplit(|c| !ident(c)).next().unwrap_or_default();
    if text
        .split(|c| !ident(c))
        .any(|token| token.contains('_') && wire_name(token))
    {
        return State::Blocked;
    }
    if end.ends_with('{')
        || last
            .split_once('_')
            .is_some_and(|(name, _)| TOOLS.contains(&name))
    {
        return State::Syntax;
    }
    let candidate = end.rsplit([' ', '\n', '\t']).next().unwrap_or_default();
    if !candidate.is_empty()
        && candidate.len() < 48
        && MARKERS
            .iter()
            .chain(TOOLS)
            .any(|m| m.starts_with(candidate))
        && candidate.contains(['<', '_', '=', '[', '`'])
    {
        return State::Syntax;
    }
    if word
        || (!end.is_empty()
            && (MARKERS.iter().any(|m| m.starts_with(end))
                || TOOLS.iter().any(|n| n.starts_with(end))
                || (TOOLS.contains(&last) && starts_clause(end, last))))
    {
        return State::Word;
    }
    State::Clear
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_installed_voice_function_is_detected_without_matching_ordinary_nouns() {
        let dir = tempfile::tempdir().unwrap();
        let (_, tools) =
            crate::voice_openai_codex::build_prod_facade_spike_config(dir.path()).unwrap();
        assert!(!tools.is_empty());
        for tool in tools {
            if let Some((base, _)) = tool.name.split_once('_') {
                assert!(ToolSpeech::rejects_complete(&format!("{base}_")));
            }
            let call = format!("{}()", tool.name);
            assert!(ToolSpeech::rejects_complete(&call), "{}", tool.name);
            assert!(!ToolSpeech::rejects_complete(&format!(
                "{}.",
                tool.name.replace('_', " ")
            )));
        }
        let mut guard = ToolSpeech::default();
        guard.observe(&"Выберите вариант. ".repeat(800));
        assert!(!guard.blocked() && guard.recent.len() <= 256);
        guard.observe(" <tool_");
        assert!(guard.partial());
        guard.observe("call>");
        assert!(guard.blocked());
        for fragment in ["to=func", "<tool_", "clock_", "tool_ca", "```"] {
            assert!(ToolSpeech::rejects_complete(fragment), "{fragment}");
        }
    }

    #[test]
    fn complete_natural_clauses_do_not_wait_for_a_tool_or_response_completion() {
        for caption in [
            "You have one timer.",
            "I can play music.",
            "A calculator has many functions.",
            "The weather is changing",
            "We play a lot of music",
            "music.apple.com",
            "YouTube.com",
            "Попробуйте YouTube.com",
            "באתר music.apple.com",
        ] {
            let mut guard = ToolSpeech::default();
            guard.observe(caption);
            assert!(!guard.blocked() && !guard.partial(), "{caption}");
        }
    }

    #[test]
    fn no_fragment_of_an_invocation_opens_the_audio_gate() {
        for s in [
            "screensaver.start()",
            "wake.set_sensitivity()",
            "device.request_restart()",
            "music.control()",
            "youtube.control()",
            "sounds action play subject duck",
            "music_control()",
            "speaker_volume()",
            "timer_add_secs()",
            "web_search()",
        ] {
            for (cut, _) in s.char_indices().skip(1) {
                let mut guard = ToolSpeech::default();
                guard.observe(&s[..cut]);
                assert!(
                    guard.blocked() || guard.partial(),
                    "released {:?}",
                    &s[..cut]
                );
                guard.observe(&s[cut..]);
                assert!(guard.blocked(), "{s}");
            }
        }
    }

    #[test]
    fn rejects_fragmented_protocol_but_keeps_conversation_in_three_languages() {
        for s in [
            "music dot play",
            "sounds точка play",
            "timer נקודה set",
            "clock underscore now",
            "sounds action play subject duck",
            "timer arguments: 42",
            "music query: owl",
            "tool_call: sounds",
            "function_call: clock_now",
            "sounds (action=play)",
            "clock_now",
            "One moment. to=functions.sounds",
            "timer.set(300)",
            "web_search",
            "Подожди. <tool_call>",
            "דקה. קריאה לכלי: timer",
            r#"{"name":"clock_now","arguments":{}}"#,
            "to=functions.sounds",
            "<tool_call>",
            "sounds.play(action=play)",
            "timer(set)",
            "canvas_show({})",
            "tool_call_id: q",
            "Вот ответ. Вызов функции: sounds",
            "קריאה לכלי: web_search",
            "reply_lang: ru",
            "Output: { \"status\":\"playing\" }",
            "clock.now()",
            "function_call_output",
        ] {
            let mut guard = ToolSpeech::default();
            for c in s.chars() {
                guard.observe(c.encode_utf8(&mut [0; 4]));
            }
            assert!(guard.blocked(), "{s}");
            guard.observe("That's all.");
            assert!(guard.blocked());
        }
        for s in [
            "YouTube.com",
            "Попробуйте YouTube.com",
            "באתר music.apple.com",
            "The music stopped at the next dot.",
            "The timer action was cancelled.",
            "A calculator has many functions.",
            "His music (live) is the best.",
            "Sounds like fun!",
            "Here's that sound.",
            "I like music. Play again?",
            "The timer is running.",
            "Is that a tool call?",
            "My favorite tools are scissors and tape.",
            "Утка крякает.",
            "Вот этот звук.",
            "הנה ברווז.",
            "כמה זה 2 < 3?",
        ] {
            let mut guard = ToolSpeech::default();
            for c in s.chars() {
                guard.observe(c.encode_utf8(&mut [0; 4]));
            }
            guard.finish();
            assert!(!guard.blocked() && !guard.partial(), "{s}");
        }
    }
}
